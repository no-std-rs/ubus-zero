//! Unix-stream transport for Linux, Android and macOS, adapted from Cellctl's ubus adapter.
//!
//! Enable `unix` to use this adapter with `no_std + alloc`. Reads stop at exact
//! ubus frame boundaries so `SCM_RIGHTS` descriptors attached to `STATUS` or
//! `INVOKE` frames cannot coalesce onto adjacent frames. Deadlines support both
//! `CLOCK_MONOTONIC` and suspend-aware `CLOCK_BOOTTIME` (falling back to
//! `CLOCK_MONOTONIC` on macOS and other Unix targets).

use alloc::{format, vec::Vec};
use core::{mem::MaybeUninit, time::Duration};
use rustix::{
    event::{poll, PollFd, PollFlags, Timespec},
    fd::{AsFd, BorrowedFd, OwnedFd},
    io::{Errno, IoSlice, IoSliceMut},
    net::{
        recvmsg, sendmsg, AddressFamily, RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags,
        ReturnFlags, SendAncillaryBuffer, SendAncillaryMessage, SocketAddrUnix, SocketType,
    },
    time::{clock_gettime, ClockId},
};

use crate::{
    wire::{Codec, Frame, MsgType, HEADER_SIZE, MAX_MSG_LEN},
    Transport, UbusError,
};

/// Wire frame header: 8-byte `ubus_msg_hdr` plus 4-byte outer `blob_attr` header.
const WIRE_HEADER_SIZE: usize = HEADER_SIZE + 4;
/// Idle poll slice in non-blocking mode.
const NONBLOCK_POLL_CAP_NS: u128 = 50_000_000;
/// Idle poll slice in blocking `wait_for_frame` mode.
const BLOCKING_POLL_CAP_NS: u128 = 500_000_000;
/// Fallback send timeout when no transport deadline is configured.
const DEFAULT_SEND_TIMEOUT_NS: u128 = 5_000_000_000;

/// Control buffer capacity for receiving `SCM_RIGHTS`.
///
/// Android kernels can accompany rights with credentials/security metadata, so
/// Linux/Android keep 512 bytes of headroom without relaxing the one-FD rule.
/// Darwin reports untruncated `cmsg_len` and rejects control data above
/// `MCLBYTES` (2048) at send time, so a 2048-byte buffer cannot truncate there.
#[cfg(not(target_os = "macos"))]
const RIGHTS_CONTROL: usize = 512;
#[cfg(target_os = "macos")]
const RIGHTS_CONTROL: usize = 2048;

/// Flags that receive `SCM_RIGHTS` descriptors close-on-exec.
#[cfg(not(target_os = "macos"))]
const RECV_CLOEXEC: RecvFlags = RecvFlags::CMSG_CLOEXEC;
#[cfg(target_os = "macos")]
const RECV_CLOEXEC: RecvFlags = RecvFlags::empty();

/// Mark a descriptor received with [`RECV_CLOEXEC`] close-on-exec.
#[cfg_attr(not(target_os = "macos"), allow(clippy::unnecessary_wraps))]
fn mark_received<Fd: AsFd>(fd: Fd) -> Result<(), Errno> {
    #[cfg(target_os = "macos")]
    {
        use rustix::io::{fcntl_getfd, fcntl_setfd, FdFlags};
        let flags = fcntl_getfd(&fd)?;
        fcntl_setfd(&fd, flags | FdFlags::CLOEXEC)?;
    }
    #[cfg(not(target_os = "macos"))]
    let _ = fd;
    Ok(())
}

/// Clock backing a transport deadline.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum DeadlineClock {
    /// `CLOCK_MONOTONIC`: steady time that does not advance during system suspend.
    #[default]
    Monotonic,
    /// `CLOCK_BOOTTIME` on Linux and Android (advances across system suspend);
    /// falls back to `CLOCK_MONOTONIC` on macOS and other Unix targets.
    Boottime,
}

/// Current reading of `clock` in nanoseconds.
pub fn clock_now_ns(clock: DeadlineClock) -> u128 {
    let id = match clock {
        DeadlineClock::Monotonic => ClockId::Monotonic,
        #[cfg(any(target_os = "linux", target_os = "android"))]
        DeadlineClock::Boottime => ClockId::Boottime,
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        DeadlineClock::Boottime => ClockId::Monotonic,
    };
    let time = clock_gettime(id);
    (time.tv_sec as u128)
        .saturating_mul(1_000_000_000)
        .saturating_add(time.tv_nsec as u128)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Deadline {
    clock: DeadlineClock,
    at_ns: u128,
}

/// A close-on-exec, nonblocking Unix stream socket. macOS cannot set both
/// atomically, so it applies them right after creating the socket.
fn stream_socket() -> Result<OwnedFd, Errno> {
    #[cfg(not(target_os = "macos"))]
    {
        rustix::net::socket_with(
            AddressFamily::UNIX,
            SocketType::STREAM,
            rustix::net::SocketFlags::CLOEXEC | rustix::net::SocketFlags::NONBLOCK,
            None,
        )
    }
    #[cfg(target_os = "macos")]
    {
        use rustix::io::{fcntl_getfd, fcntl_setfd, ioctl_fionbio, FdFlags};
        let fd = rustix::net::socket(AddressFamily::UNIX, SocketType::STREAM, None)?;
        fcntl_setfd(&fd, fcntl_getfd(&fd)? | FdFlags::CLOEXEC)?;
        ioctl_fionbio(&fd, true)?;
        rustix::net::sockopt::set_socket_nosigpipe(&fd, true)?;
        Ok(fd)
    }
}

/// An error after a partial send makes this transport unusable. Drop it and
/// reconnect: another frame cannot safely follow the unfinished wire frame.
pub struct UnixUbusTransport {
    fd: OwnedFd,
    rx_buf: Vec<u8>,
    deadline: Option<Deadline>,
    wait_for_frame: bool,
    abandoned_send: bool,
    outgoing_fd: Option<OwnedFd>,
    incoming_fd: Option<OwnedFd>,
    pending_rx_fd: Option<OwnedFd>,
    rx_truncated: bool,
    descriptor_truncated: bool,
}

impl UnixUbusTransport {
    /// Connect to a listening `AF_UNIX` stream socket at `path`.
    pub fn connect(path: &str) -> Result<Self, UbusError> {
        let fd = stream_socket().map_err(|e| io_error("socket", e))?;
        let address = SocketAddrUnix::new(path).map_err(|e| io_error("address", e))?;
        rustix::net::connect(&fd, &address).map_err(|e| io_error("connect", e))?;
        Ok(Self::new_unchecked(fd))
    }

    /// Adopt an already-connected `AF_UNIX` `SOCK_STREAM` descriptor (such as a
    /// pre-connected `socketpair` or inherited worker channel).
    ///
    /// Validates `AF_UNIX` domain (`SO_DOMAIN` on Linux/Android, `getsockname` on
    /// macOS) and `SOCK_STREAM` type (`SO_TYPE`), enables nonblocking I/O
    /// (`O_NONBLOCK`), and on macOS suppresses `SIGPIPE` via `SO_NOSIGPIPE`.
    pub fn from_fd(fd: OwnedFd) -> Result<Self, UbusError> {
        #[cfg(not(target_os = "macos"))]
        {
            let domain =
                rustix::net::sockopt::socket_domain(&fd).map_err(|e| io_error("SO_DOMAIN", e))?;
            if domain != AddressFamily::UNIX {
                return Err(UbusError::Malformed("expected AF_UNIX socket"));
            }
        }
        #[cfg(target_os = "macos")]
        {
            let addr = rustix::net::getsockname(&fd).map_err(|e| io_error("getsockname", e))?;
            if addr.address_family() != AddressFamily::UNIX {
                return Err(UbusError::Malformed("expected AF_UNIX socket"));
            }
        }
        let ty = rustix::net::sockopt::socket_type(&fd).map_err(|e| io_error("SO_TYPE", e))?;
        if ty != SocketType::STREAM {
            return Err(UbusError::Malformed("expected SOCK_STREAM socket"));
        }
        rustix::io::ioctl_fionbio(&fd, true).map_err(|e| io_error("O_NONBLOCK", e))?;
        #[cfg(target_os = "macos")]
        rustix::net::sockopt::set_socket_nosigpipe(&fd, true)
            .map_err(|e| io_error("SO_NOSIGPIPE", e))?;
        Ok(Self::new_unchecked(fd))
    }

    fn new_unchecked(fd: OwnedFd) -> Self {
        Self {
            fd,
            rx_buf: Vec::with_capacity(1024),
            deadline: None,
            wait_for_frame: false,
            abandoned_send: false,
            outgoing_fd: None,
            incoming_fd: None,
            pending_rx_fd: None,
            rx_truncated: false,
            descriptor_truncated: false,
        }
    }

    /// Configure whether [`Transport::recv`] blocks (parking in `poll(2)` up to
    /// the configured deadline) until a complete frame arrives, or returns
    /// `Ok(None)` immediately on `EAGAIN` (default: `false`).
    pub fn set_wait_for_frame(&mut self, wait: bool) {
        self.wait_for_frame = wait;
    }

    /// Builder form of [`Self::set_wait_for_frame`].
    pub fn with_wait_for_frame(mut self, wait: bool) -> Self {
        self.wait_for_frame = wait;
        self
    }

    /// Whether [`Transport::recv`] waits for a complete frame instead of
    /// returning `Ok(None)` when the socket has no readable bytes.
    pub fn wait_for_frame(&self) -> bool {
        self.wait_for_frame
    }

    /// Limit subsequent operations to a monotonic duration; `None` clears it.
    /// Reset this before each request when reusing a connection.
    pub fn set_deadline(&mut self, timeout: Option<Duration>) {
        self.set_deadline_with_clock(DeadlineClock::Monotonic, timeout);
    }

    /// Limit subsequent operations to `timeout` measured on `clock`; `None`
    /// clears the deadline.
    pub fn set_deadline_with_clock(&mut self, clock: DeadlineClock, timeout: Option<Duration>) {
        self.deadline = timeout.map(|timeout| Deadline {
            clock,
            at_ns: clock_now_ns(clock).saturating_add(timeout.as_nanos()),
        });
    }

    /// Limit subsequent operations to an absolute nanosecond timestamp on
    /// `clock` (obtained from [`clock_now_ns`]); `None` clears the deadline.
    pub fn set_deadline_at_ns(&mut self, clock: DeadlineClock, deadline_ns: Option<u128>) {
        self.deadline = deadline_ns.map(|at_ns| Deadline { clock, at_ns });
    }

    /// Stage a descriptor to send via `SCM_RIGHTS` with the next outbound
    /// [`MsgType::Status`] or [`MsgType::Invoke`] frame.
    ///
    /// Passing `None` clears any previously staged descriptor (closing it).
    /// Outbound frames of other types leave the staged descriptor untouched.
    pub fn set_outgoing_fd(&mut self, fd: Option<OwnedFd>) {
        self.outgoing_fd = fd;
    }

    /// Take the descriptor received via `SCM_RIGHTS` on the most recent
    /// [`MsgType::Status`] or [`MsgType::Invoke`] frame, if any.
    pub fn take_incoming_fd(&mut self) -> Option<OwnedFd> {
        self.incoming_fd.take()
    }

    /// Whether an unclaimed descriptor was received with a prior frame.
    pub fn has_incoming_fd(&self) -> bool {
        self.incoming_fd.is_some()
    }

    /// Return whether the kernel reported `MSG_CTRUNC` (truncated ancillary
    /// rights) on a received frame since the last call, clearing the flag.
    pub fn take_descriptor_truncated(&mut self) -> bool {
        core::mem::replace(&mut self.descriptor_truncated, false)
    }

    fn check_deadline(&self) -> Result<(), UbusError> {
        if self
            .deadline
            .is_some_and(|deadline| clock_now_ns(deadline.clock) >= deadline.at_ns)
        {
            return Err(UbusError::Timeout("transport"));
        }
        Ok(())
    }

    fn park(&self, flags: PollFlags) {
        let cap_ns = if self.wait_for_frame {
            BLOCKING_POLL_CAP_NS
        } else {
            NONBLOCK_POLL_CAP_NS
        };
        let remaining = self
            .deadline
            .map(|deadline| deadline.at_ns.saturating_sub(clock_now_ns(deadline.clock)))
            .unwrap_or(cap_ns)
            .min(cap_ns);
        let timeout = Timespec {
            tv_sec: 0,
            tv_nsec: remaining as _,
        };
        let mut fds = [PollFd::new(&self.fd, flags)];
        let _ = poll(&mut fds, Some(&timeout));
    }

    #[cfg(test)]
    fn mark_rx_truncated(&mut self) {
        self.rx_truncated = true;
    }
}

impl AsFd for UnixUbusTransport {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }
}

impl Transport for UnixUbusTransport {
    fn send(&mut self, frame: &Frame) -> Result<(), UbusError> {
        if self.abandoned_send {
            return Err(UbusError::Closed);
        }
        let bytes = Codec::write_frame(frame);
        if bytes.len() > MAX_MSG_LEN + HEADER_SIZE {
            return Err(UbusError::Malformed(
                "outbound frame exceeds maximum length",
            ));
        }
        let attach_fd = matches!(frame.hdr.ty, MsgType::Status | MsgType::Invoke);
        let fallback_deadline =
            clock_now_ns(DeadlineClock::Monotonic).saturating_add(DEFAULT_SEND_TIMEOUT_NS);
        let mut sent = 0;
        let result = (|| {
            while sent < bytes.len() {
                self.check_deadline()?;
                let write_res = if sent == 0 && attach_fd {
                    if let Some(fd) = self.outgoing_fd.as_ref() {
                        let mut storage =
                            [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
                        let mut control = SendAncillaryBuffer::new(&mut storage);
                        let rights = [fd.as_fd()];
                        if !control.push(SendAncillaryMessage::ScmRights(&rights)) {
                            return Err(UbusError::Malformed("FD control buffer"));
                        }
                        sendmsg(
                            &self.fd,
                            &[IoSlice::new(&bytes[sent..])],
                            &mut control,
                            super::NO_SIGPIPE,
                        )
                    } else {
                        rustix::net::send(&self.fd, &bytes[sent..], super::NO_SIGPIPE)
                    }
                } else {
                    rustix::net::send(&self.fd, &bytes[sent..], super::NO_SIGPIPE)
                };
                match write_res {
                    Ok(0) => return Err(UbusError::Closed),
                    Ok(n) => {
                        if sent == 0 && attach_fd {
                            self.outgoing_fd = None;
                        }
                        sent += n;
                    }
                    Err(Errno::INTR) => continue,
                    Err(Errno::AGAIN) => {
                        if self.deadline.is_none()
                            && clock_now_ns(DeadlineClock::Monotonic) >= fallback_deadline
                        {
                            return Err(UbusError::Timeout("send"));
                        }
                        self.park(PollFlags::OUT);
                    }
                    Err(e) => return Err(io_error("send", e)),
                }
            }
            Ok(())
        })();
        self.abandoned_send = result.is_err() && sent != 0;
        result
    }

    fn recv(&mut self) -> Result<Option<Frame>, UbusError> {
        if self.abandoned_send {
            return Err(UbusError::Closed);
        }
        loop {
            self.check_deadline()?;
            // Receive each frame's first byte alone. A stream read may coalesce
            // an earlier rights-free write with a later rights-bearing one; a
            // one-byte read binds any SCM_RIGHTS to byte 0 of its own frame and
            // ensures later rights arrive with a non-empty `rx_buf`.
            let needed = if self.rx_buf.is_empty() {
                1
            } else if self.rx_buf.len() < WIRE_HEADER_SIZE {
                WIRE_HEADER_SIZE - self.rx_buf.len()
            } else {
                match Codec::read_frame(&self.rx_buf) {
                    Ok((frame, used)) => {
                        if used != self.rx_buf.len() {
                            self.rx_buf.clear();
                            self.pending_rx_fd = None;
                            return Err(UbusError::Malformed("frame boundary"));
                        }
                        self.rx_buf.clear();
                        if core::mem::take(&mut self.rx_truncated) {
                            self.pending_rx_fd = None;
                            self.descriptor_truncated = true;
                        }
                        if let Some(fd) = self.pending_rx_fd.take() {
                            if !matches!(frame.hdr.ty, MsgType::Status | MsgType::Invoke)
                                || self.incoming_fd.is_some()
                            {
                                // `fd` closes on drop; it never reaches a caller.
                                return Err(UbusError::Malformed("unexpected ubus FD"));
                            }
                            self.incoming_fd = Some(fd);
                        }
                        return Ok(Some(frame));
                    }
                    Err(UbusError::Short { need, have }) => need.saturating_sub(have),
                    Err(error) => {
                        self.rx_buf.clear();
                        self.pending_rx_fd = None;
                        return Err(error);
                    }
                }
            };
            if needed == 0 {
                self.rx_buf.clear();
                self.pending_rx_fd = None;
                return Err(UbusError::Malformed("incomplete ubus frame"));
            }

            let mut chunk = [0u8; 4096];
            let size = needed.min(chunk.len());
            let mut storage = [MaybeUninit::uninit(); RIGHTS_CONTROL];
            let mut control = RecvAncillaryBuffer::new(&mut storage);
            match recvmsg(
                &self.fd,
                &mut [IoSliceMut::new(&mut chunk[..size])],
                &mut control,
                RECV_CLOEXEC,
            ) {
                Ok(msg) => {
                    let ctrunc = msg.flags.contains(ReturnFlags::CTRUNC);
                    // Take ownership of every delivered descriptor before any
                    // early return so extras close on drop instead of leaking.
                    let mut misplaced = false;
                    let mut cloexec_err = None;
                    for message in control.drain() {
                        let RecvAncillaryMessage::ScmRights(fds) = message else {
                            continue;
                        };
                        for fd in fds {
                            if ctrunc {
                                drop(fd);
                                continue;
                            }
                            if let Err(err) = mark_received(&fd) {
                                cloexec_err.get_or_insert(err);
                                drop(fd);
                                continue;
                            }
                            if !self.rx_buf.is_empty() || self.pending_rx_fd.is_some() {
                                misplaced = true;
                                drop(fd);
                            } else {
                                self.pending_rx_fd = Some(fd);
                            }
                        }
                    }
                    if ctrunc {
                        // Consume the complete frame before surfacing truncation
                        // so its payload never becomes the next frame header,
                        // even when the kernel also delivered partial rights.
                        self.pending_rx_fd = None;
                        self.rx_truncated = true;
                    } else {
                        if let Some(err) = cloexec_err {
                            self.pending_rx_fd = None;
                            self.rx_buf.clear();
                            return Err(io_error("fcntl", err));
                        }
                        if misplaced {
                            self.pending_rx_fd = None;
                            self.rx_buf.clear();
                            return Err(UbusError::Malformed("misplaced ubus FD"));
                        }
                    }
                    if msg.bytes == 0 {
                        self.pending_rx_fd = None;
                        self.rx_buf.clear();
                        return Err(UbusError::Closed);
                    }
                    if self.rx_buf.len().saturating_add(msg.bytes) > MAX_MSG_LEN + HEADER_SIZE {
                        self.pending_rx_fd = None;
                        self.rx_buf.clear();
                        return Err(UbusError::Malformed("rx buffer exceeded cap"));
                    }
                    self.rx_buf.extend_from_slice(&chunk[..msg.bytes]);
                }
                Err(Errno::AGAIN) if self.wait_for_frame => self.wait_recv(),
                Err(Errno::AGAIN) => return Ok(None),
                Err(Errno::INTR) => {}
                Err(e) => {
                    self.pending_rx_fd = None;
                    self.rx_buf.clear();
                    return Err(io_error("recv", e));
                }
            }
        }
    }

    fn wait_recv(&mut self) {
        self.park(PollFlags::IN);
    }
}

fn io_error(operation: &str, error: Errno) -> UbusError {
    UbusError::Io(format!("{operation}: errno {}", error.raw_os_error()))
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use crate::{envelope::EnvBuilder, wire::MsgType};
    use rustix::fd::FromRawFd;
    use std::{
        io::{Read, Write},
        net::TcpListener,
        os::{
            fd::IntoRawFd,
            unix::net::{UnixDatagram, UnixStream},
        },
        thread,
    };

    fn owned<T: IntoRawFd>(fd: T) -> OwnedFd {
        // SAFETY: ownership is transferred from `fd` exactly once.
        unsafe { OwnedFd::from_raw_fd(fd.into_raw_fd()) }
    }

    fn pair() -> (UnixStream, UnixUbusTransport) {
        let (peer, stream) = UnixStream::pair().unwrap();
        let transport = UnixUbusTransport::from_fd(owned(stream)).unwrap();
        (peer, transport)
    }

    fn transport_pair(wait_for_frame: bool) -> (UnixUbusTransport, UnixUbusTransport) {
        let (a, b) = UnixStream::pair().unwrap();
        (
            UnixUbusTransport::from_fd(owned(a))
                .unwrap()
                .with_wait_for_frame(wait_for_frame),
            UnixUbusTransport::from_fd(owned(b))
                .unwrap()
                .with_wait_for_frame(wait_for_frame),
        )
    }

    fn pipe() -> (OwnedFd, OwnedFd) {
        let (reader, writer) = std::io::pipe().unwrap();
        let reader = owned(reader);
        let writer = owned(writer);
        rustix::io::ioctl_fionbio(&reader, true).unwrap();
        rustix::io::ioctl_fionbio(&writer, true).unwrap();
        (reader, writer)
    }

    fn writers_closed(reader: &OwnedFd) -> bool {
        let mut buf = [0u8; 1];
        for _ in 0..200 {
            match rustix::io::read(reader, &mut buf) {
                Ok(0) => return true,
                Ok(_) | Err(Errno::AGAIN) | Err(Errno::INTR) => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(e) => panic!("unexpected pipe read error: {e:?}"),
            }
        }
        false
    }

    fn send_raw(socket: BorrowedFd<'_>, bytes: &[u8], rights: &[BorrowedFd<'_>]) {
        let mut storage = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(8))];
        let mut control = SendAncillaryBuffer::new(&mut storage);
        if !rights.is_empty() {
            assert!(control.push(SendAncillaryMessage::ScmRights(rights)));
        }
        let sent = sendmsg(
            socket,
            &[IoSlice::new(bytes)],
            &mut control,
            super::super::NO_SIGPIPE,
        )
        .unwrap();
        assert_eq!(sent, bytes.len());
    }

    fn status(seq: u16) -> Frame {
        Frame::to_peer(MsgType::Status, seq, 1, EnvBuilder::new().finish())
    }

    fn invoke(seq: u16) -> Frame {
        Frame::to_peer(MsgType::Invoke, seq, 1, EnvBuilder::new().finish())
    }

    #[test]
    fn from_fd_adopts_unix_stream_and_rejects_non_stream_or_non_unix_fds() {
        let (reader, _writer) = pipe();
        assert!(matches!(
            UnixUbusTransport::from_fd(reader),
            Err(UbusError::Io(_))
        ));

        let (datagram, _peer) = UnixDatagram::pair().unwrap();
        assert!(matches!(
            UnixUbusTransport::from_fd(owned(datagram)),
            Err(UbusError::Malformed(_))
        ));

        let tcp_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = tcp_listener.local_addr().unwrap();
        let tcp_client = std::net::TcpStream::connect(addr).unwrap();
        let _tcp_server = tcp_listener.accept().unwrap();
        assert!(matches!(
            UnixUbusTransport::from_fd(owned(tcp_client)),
            Err(UbusError::Malformed(_))
        ));

        let (mut a, mut b) = transport_pair(false);
        let frame = Frame::to_broker(MsgType::Ping, 7, EnvBuilder::new().finish());
        a.send(&frame).unwrap();
        assert_eq!(b.recv().unwrap(), Some(frame));
    }

    #[test]
    fn partial_and_queued_frames_survive_close() {
        let frame = Frame::to_broker(MsgType::Ping, 42, EnvBuilder::new().finish());
        let bytes = Codec::write_frame(&frame);
        for split in 1..bytes.len() {
            let (mut peer, mut transport) = pair();
            peer.write_all(&bytes[..split]).unwrap();
            assert!(transport.recv().unwrap().is_none(), "split at {split}");
            peer.write_all(&bytes[split..]).unwrap();
            peer.write_all(&bytes).unwrap();
            drop(peer);
            assert_eq!(
                transport.recv().unwrap(),
                Some(frame.clone()),
                "split at {split}"
            );
            assert_eq!(
                transport.recv().unwrap(),
                Some(frame.clone()),
                "split at {split}"
            );
            assert!(matches!(transport.recv(), Err(UbusError::Closed)));
        }
    }

    #[test]
    fn truncated_wire_header_never_becomes_a_header_only_reply() {
        let frame = Frame::to_broker(MsgType::Hello, 0, EnvBuilder::new().finish());
        let bytes = Codec::write_frame(&frame);
        for split in 1..bytes.len() {
            let (mut peer, mut transport) = pair();
            peer.write_all(&bytes[..split]).unwrap();
            drop(peer);
            assert!(
                matches!(transport.recv(), Err(UbusError::Closed)),
                "EOF at {split} bytes"
            );
        }
    }

    #[test]
    fn silent_peer_obeys_deadline() {
        let (_peer, mut transport) = pair();
        transport.set_deadline(Some(Duration::ZERO));
        assert!(matches!(
            transport.recv(),
            Err(UbusError::Timeout("transport"))
        ));
    }

    #[test]
    fn nonblocking_recv_returns_none_while_wait_for_frame_blocks_until_deadline() {
        let (_peer, mut nonblocking) = pair();
        assert!(!nonblocking.wait_for_frame());
        assert_eq!(nonblocking.recv().unwrap(), None);

        let (_peer2, mut blocking) = transport_pair(true);
        assert!(blocking.wait_for_frame());
        blocking.set_deadline(Some(Duration::from_millis(40)));
        let started = std::time::Instant::now();
        assert!(matches!(
            blocking.recv(),
            Err(UbusError::Timeout("transport"))
        ));
        assert!(started.elapsed() >= Duration::from_millis(30));
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn wait_for_frame_wakes_immediately_when_frame_arrives() {
        let (mut sender, mut receiver) = transport_pair(true);
        receiver.set_deadline(Some(Duration::from_secs(2)));
        let writer = thread::spawn(move || {
            thread::sleep(Duration::from_millis(30));
            sender.send(&status(9)).unwrap();
        });
        let started = std::time::Instant::now();
        let frame = receiver.recv().unwrap().expect("blocking recv gets frame");
        assert_eq!(frame.hdr.seq, 9);
        assert!(started.elapsed() < Duration::from_secs(1));
        writer.join().unwrap();
    }

    #[test]
    fn boottime_deadline_expires_and_accepts_absolute_timestamp() {
        let (_peer, mut transport) = transport_pair(true);
        transport.set_deadline_at_ns(DeadlineClock::Boottime, Some(0));
        assert!(matches!(
            transport.recv(),
            Err(UbusError::Timeout("transport"))
        ));

        let now = clock_now_ns(DeadlineClock::Boottime);
        assert!(now > 0);
        transport.set_deadline_with_clock(DeadlineClock::Boottime, Some(Duration::from_millis(30)));
        let started = std::time::Instant::now();
        assert!(matches!(
            transport.recv(),
            Err(UbusError::Timeout("transport"))
        ));
        assert!(started.elapsed() >= Duration::from_millis(20));
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn status_and_invoke_descriptors_transfer_with_cloexec_and_ownership() {
        let (mut sender, mut receiver) = transport_pair(true);

        for (frame, payload) in [(status(1), b"status-fd"), (invoke(2), b"invoke-fd")] {
            let (reader, writer) = pipe();
            sender.set_outgoing_fd(Some(writer));
            sender.send(&frame).unwrap();
            let got = receiver.recv().unwrap().unwrap();
            assert_eq!(got.hdr.ty, frame.hdr.ty);
            assert_eq!(got.hdr.seq, frame.hdr.seq);
            assert!(receiver.has_incoming_fd());
            let delivered = receiver.take_incoming_fd().expect("delivered fd");
            assert!(!receiver.has_incoming_fd());
            let flags = rustix::io::fcntl_getfd(&delivered).unwrap();
            assert!(flags.contains(rustix::io::FdFlags::CLOEXEC));

            rustix::io::write(&delivered, payload).unwrap();
            let mut buf = [0u8; 16];
            let n = rustix::io::read(&reader, &mut buf).unwrap();
            assert_eq!(&buf[..n], payload);
            assert!(!writers_closed(&reader));
            drop(delivered);
            assert!(writers_closed(&reader));
        }
    }

    #[test]
    fn coalesced_back_to_back_frames_bind_scm_rights_to_its_own_frame() {
        let (mut sender, mut receiver) = transport_pair(true);
        let (reader_a, writer_a) = pipe();
        let (reader_b, writer_b) = pipe();

        // Queue plain frame 1, FD-bearing frame 2, and FD-bearing frame 3
        // before receiver starts reading.
        sender.send(&status(1)).unwrap();
        sender.set_outgoing_fd(Some(writer_a));
        sender.send(&status(2)).unwrap();
        sender.set_outgoing_fd(Some(writer_b));
        sender.send(&invoke(3)).unwrap();

        assert_eq!(receiver.recv().unwrap().unwrap().hdr.seq, 1);
        assert!(
            receiver.take_incoming_fd().is_none(),
            "frame 2's fd must not coalesce onto frame 1"
        );

        assert_eq!(receiver.recv().unwrap().unwrap().hdr.seq, 2);
        let fd_a = receiver.take_incoming_fd().expect("frame 2 fd");
        assert!(!writers_closed(&reader_a));
        drop(fd_a);
        assert!(writers_closed(&reader_a));

        assert_eq!(receiver.recv().unwrap().unwrap().hdr.seq, 3);
        let fd_b = receiver.take_incoming_fd().expect("frame 3 fd");
        assert!(!writers_closed(&reader_b));
        drop(fd_b);
        assert!(writers_closed(&reader_b));
    }

    #[test]
    fn descriptors_on_non_status_or_invoke_frames_are_rejected_and_closed() {
        let (sender, mut receiver) = transport_pair(true);
        let (reader, writer) = pipe();
        let frame = Codec::write_frame(&Frame::to_peer(
            MsgType::Data,
            1,
            1,
            EnvBuilder::new().finish(),
        ));
        send_raw(sender.as_fd(), &frame, &[writer.as_fd()]);
        drop(writer);
        assert!(matches!(
            receiver.recv(),
            Err(UbusError::Malformed("unexpected ubus FD"))
        ));
        assert!(!receiver.has_incoming_fd());
        assert!(writers_closed(&reader), "rejected descriptor leaked");
    }

    #[test]
    fn multiple_descriptors_in_one_frame_are_all_drained_and_closed() {
        let (sender, mut receiver) = transport_pair(true);
        let (first_reader, first) = pipe();
        let (second_reader, second) = pipe();
        let frame = Codec::write_frame(&status(1));
        send_raw(sender.as_fd(), &frame, &[first.as_fd(), second.as_fd()]);
        drop((first, second));
        assert!(matches!(
            receiver.recv(),
            Err(UbusError::Malformed("misplaced ubus FD"))
        ));
        assert!(!receiver.has_incoming_fd());
        assert!(writers_closed(&first_reader) && writers_closed(&second_reader));
    }

    #[test]
    fn descriptor_attached_after_frame_start_is_rejected_and_closed() {
        let (sender, mut receiver) = transport_pair(true);
        let (reader, writer) = pipe();
        let frame = Codec::write_frame(&status(1));
        send_raw(sender.as_fd(), &frame[..6], &[]);
        send_raw(sender.as_fd(), &frame[6..], &[writer.as_fd()]);
        drop(writer);
        assert!(matches!(
            receiver.recv(),
            Err(UbusError::Malformed("misplaced ubus FD"))
        ));
        assert!(writers_closed(&reader));
    }

    #[test]
    fn second_descriptor_cannot_overwrite_unclaimed_incoming_fd() {
        let (mut sender, mut receiver) = transport_pair(true);
        let (first_reader, first) = pipe();
        let (second_reader, second) = pipe();
        sender.set_outgoing_fd(Some(first));
        sender.send(&status(1)).unwrap();
        sender.set_outgoing_fd(Some(second));
        sender.send(&status(2)).unwrap();

        assert_eq!(receiver.recv().unwrap().unwrap().hdr.seq, 1);
        assert!(matches!(
            receiver.recv(),
            Err(UbusError::Malformed("unexpected ubus FD"))
        ));
        assert!(writers_closed(&second_reader), "late descriptor leaked");
        assert!(!writers_closed(&first_reader), "first fd stays owned");
        drop(receiver.take_incoming_fd());
        assert!(writers_closed(&first_reader));
    }

    #[test]
    fn truncated_rights_consumes_full_frame_before_next_header() {
        let (mut sender, mut receiver) = transport_pair(true);
        receiver.mark_rx_truncated();
        sender.send(&status(1)).unwrap();
        sender.send(&status(2)).unwrap();

        assert_eq!(receiver.recv().unwrap().unwrap().hdr.seq, 1);
        assert!(receiver.take_descriptor_truncated());
        assert_eq!(receiver.recv().unwrap().unwrap().hdr.seq, 2);
        assert!(!receiver.take_descriptor_truncated());
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn kernel_ctrunc_with_many_fds_closes_all_and_preserves_frame_boundary() {
        let (mut sender, mut receiver) = transport_pair(true);
        let (reader, writer) = pipe();
        let rights = alloc::vec![writer.as_fd(); 160];
        let mut storage = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(160))];
        let mut control = SendAncillaryBuffer::new(&mut storage);
        assert!(control.push(SendAncillaryMessage::ScmRights(&rights)));
        let frame1 = Codec::write_frame(&status(1));
        let sent = sendmsg(
            sender.as_fd(),
            &[IoSlice::new(&frame1)],
            &mut control,
            super::super::NO_SIGPIPE,
        )
        .unwrap();
        assert_eq!(sent, frame1.len());
        drop(writer);
        sender.send(&status(2)).unwrap();

        assert_eq!(receiver.recv().unwrap().unwrap().hdr.seq, 1);
        assert!(receiver.take_descriptor_truncated());
        assert!(!receiver.has_incoming_fd());
        assert!(
            writers_closed(&reader),
            "truncated descriptors must all be closed"
        );
        assert_eq!(receiver.recv().unwrap().unwrap().hdr.seq, 2);
        assert!(!receiver.take_descriptor_truncated());
    }

    #[test]
    fn oversized_declared_frames_are_rejected_without_buffering_them() {
        let (sender, mut receiver) = transport_pair(true);
        let mut header = Codec::write_frame(&status(1))[..WIRE_HEADER_SIZE].to_vec();
        header[9..12].copy_from_slice(&[0xff, 0xff, 0xff]);
        send_raw(sender.as_fd(), &header, &[]);
        receiver.set_deadline(Some(Duration::from_secs(5)));
        let started = std::time::Instant::now();
        assert!(matches!(receiver.recv(), Err(UbusError::Malformed(_))));
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn descriptor_reply_tolerates_kernel_credentials_without_truncating_rights() {
        let (mut sender, mut receiver) = transport_pair(true);
        rustix::net::sockopt::set_socket_passcred(&receiver, true).unwrap();
        let (reader, writer) = pipe();
        sender.set_outgoing_fd(Some(writer));
        sender.send(&status(1)).unwrap();
        assert_eq!(receiver.recv().unwrap().unwrap().hdr.ty, MsgType::Status);
        assert!(!receiver.take_descriptor_truncated());
        let delivered = receiver.take_incoming_fd().expect("delivered fd");
        assert!(!writers_closed(&reader));
        drop(delivered);
        assert!(writers_closed(&reader));
    }

    #[test]
    fn partial_send_timeout_blocks_further_io_after_deadline_reset() {
        let (mut peer, mut transport) = pair();
        rustix::net::sockopt::set_socket_send_buffer_size(&transport.fd, 4096).unwrap();
        peer.set_nonblocking(true).unwrap();
        let mut env = EnvBuilder::new();
        env.push_data(&alloc::vec![0x55; 128 * 1024]);
        let frame = Frame::to_broker(MsgType::Ping, 42, env.finish());
        transport.set_deadline(Some(Duration::from_millis(50)));
        assert!(matches!(transport.send(&frame), Err(UbusError::Timeout(_))));

        let mut prefix = Vec::new();
        assert_eq!(
            peer.read_to_end(&mut prefix).unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        assert!(!prefix.is_empty());
        assert!(prefix.len() < Codec::write_frame(&frame).len());

        transport.set_deadline(None);
        let next = Frame::to_broker(MsgType::Ping, 43, EnvBuilder::new().finish());
        assert!(matches!(transport.send(&next), Err(UbusError::Closed)));
        assert!(matches!(transport.recv(), Err(UbusError::Closed)));
        assert_eq!(
            peer.read(&mut [0; 32]).unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock,
            "a later frame must never be appended to the abandoned prefix"
        );
    }

    #[test]
    fn zero_byte_send_timeout_preserves_connection_for_retry() {
        let (mut peer, mut transport) = pair();
        let frame = Frame::to_broker(MsgType::Ping, 42, EnvBuilder::new().finish());
        transport.set_deadline(Some(Duration::ZERO));
        assert!(matches!(
            transport.send(&frame),
            Err(UbusError::Timeout("transport"))
        ));
        transport.set_deadline(None);
        transport.send(&frame).unwrap();
        let expected = Codec::write_frame(&frame);
        let mut actual = alloc::vec![0; expected.len()];
        peer.read_exact(&mut actual).unwrap();
        assert_eq!(actual, expected);
        peer.write_all(&expected).unwrap();
        assert_eq!(transport.recv().unwrap(), Some(frame));
    }

    #[test]
    fn zero_byte_send_timeout_preserves_staged_descriptor_for_retry() {
        let (mut sender, mut receiver) = transport_pair(true);
        let (reader, writer) = pipe();
        sender.set_outgoing_fd(Some(writer));
        sender.set_deadline(Some(Duration::ZERO));
        assert!(matches!(
            sender.send(&status(11)),
            Err(UbusError::Timeout("transport"))
        ));

        sender.set_deadline(None);
        sender.send(&status(11)).unwrap();
        let frame = receiver.recv().unwrap().unwrap();
        assert_eq!(frame.hdr.seq, 11);
        let delivered = receiver
            .take_incoming_fd()
            .expect("staged fd survives zero-byte timeout");
        assert!(!writers_closed(&reader));
        drop(delivered);
        assert!(writers_closed(&reader));
    }
}
