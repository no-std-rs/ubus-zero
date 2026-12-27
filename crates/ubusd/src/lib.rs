//! `ubusd` — pure-Rust reimplementation of OpenWrt's `ubusd` broker.
//!
//! Exposed as both lib and bin so a host process can run the broker
//! standalone (the `ubusd` bin) or embed it in-process by driving
//! [`broker::Broker::poll_once`] from the host's event loop without
//! spawning a separate `ubusd`.
//!
//! Disable the default `std` feature to build the embeddable library as
//! `#![no_std]` with `alloc`.

#![cfg_attr(not(feature = "std"), no_std)]

extern crate alloc;
#[cfg(test)]
extern crate std;

pub mod acl;
pub mod broker;
mod net;
pub mod peer;
#[cfg(any(target_os = "linux", target_os = "android"))]
mod poller;
pub mod registry;
pub mod reply;
pub mod routing;

#[cfg(feature = "testing")]
pub use broker::WriteGovernor;
pub use broker::{Broker, BrokerError, Config};

pub(crate) fn last_errno() -> rustix::io::Errno {
    // SAFETY: errno access returns a valid thread-local pointer on each target.
    let code = unsafe {
        #[cfg(target_os = "android")]
        {
            *libc::__errno()
        }
        #[cfg(target_os = "macos")]
        {
            *libc::__error()
        }
        #[cfg(not(any(target_os = "android", target_os = "macos")))]
        {
            *libc::__errno_location()
        }
    };
    rustix::io::Errno::from_raw_os_error(code)
}

pub(crate) fn format_errno(e: rustix::io::Errno) -> alloc::string::String {
    #[cfg(feature = "std")]
    {
        alloc::string::ToString::to_string(&std::io::Error::from_raw_os_error(e.raw_os_error()))
    }
    #[cfg(not(feature = "std"))]
    {
        alloc::format!("os error {}", e.raw_os_error())
    }
}
