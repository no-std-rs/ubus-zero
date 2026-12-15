import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { stripTypeScriptTypes } from 'node:module';
import test from 'node:test';
import vm from 'node:vm';

// Execute the actual program's routing with mocked host operations. Runnerless's
// proposed-program check independently compiles the AssemblyScript SDK calls.
const source = stripTypeScriptTypes(readFileSync(new URL('../.runnerless-ci.ts', import.meta.url), 'utf8'))
  .replace(/^import\s*\{[\s\S]*?\}\s*from\s*"runnerless\/v1";\s*/, '')
  .replace(/^export function /gm, 'function ');

const REVIEW_EVENTS = [
  'pull_request', 'pull_request_review', 'pull_request_review_comment',
  'pull_request_review_thread', 'issue_comment', 'check_run',
];

class Delivery {
  constructor(raw) {
    this.event = typeof raw.event === 'string' ? raw.event : '';
    this.action = typeof raw.action === 'string' ? raw.action : '';
    this.head = typeof raw.head === 'string' ? raw.head : '';
    this.base = typeof raw.base === 'string' ? raw.base : '';
    this.headRef = typeof raw.headRef === 'string' ? raw.headRef : '';
    this.baseRef = typeof raw.baseRef === 'string' ? raw.baseRef : '';
    this.pullNumber = raw.pullNumber == null ? 0 : raw.pullNumber;
    this.state = typeof raw.state === 'string' ? raw.state : '';
    this.workflowPath = typeof raw.workflowPath === 'string' ? raw.workflowPath : '';
    this.conclusion = typeof raw.conclusion === 'string' ? raw.conclusion : '';
  }
  is(event) { return this.event === event; }
  isPullRequest() { return this.pullNumber !== 0; }
  isOpenPullRequest() { return this.pullNumber !== 0 && this.state === 'open'; }
  isDefaultBranch() { return this.pullNumber === 0 && this.headRef.length > 0 && this.headRef === this.baseRef; }
  isCompletion() { return this.event === 'runnerless_completion'; }
  workflowRunSucceeded(workflowPath) {
    return this.event === 'workflow_run' && this.action === 'completed'
      && this.workflowPath === workflowPath && this.conclusion === 'success';
  }
}

function execute(details, version = '0.4.1', releasePublished = true) {
  const calls = [];
  const declarations = [];
  class OperationRequest {
    constructor(key) { this.key = key; this.dependencies = []; }
    after(reference) { this.dependencies.push(reference); return this; }
  }
  class RegistryPublishRequest {
    constructor(tag, version) { this.tag = tag; this.version = version; this.packages = []; }
    add(name, asset) { this.packages.push([name, asset]); return this; }
  }
  const checks = { report: (name, passed, summary) => calls.push({ operation: 'check', name, passed, summary }) };
  const reviews = { evaluate: () => ({ state: 'success', summary: 'clean' }) };
  const stage = (op, request) => {
    const reference = `op:${request.key}`;
    calls.push({ operation: op, key: request.key, dependencies: [...request.dependencies] });
    return reference;
  };
  const workflow = () => {
    const handlers = [];
    return {
      titlePolicy() { return this; },
      use(recipe) { recipe.apply(this); return this; },
      releasePlease() { return this; },
      codexReview(checkName = 'Codex review', id = 'codex-review') {
        handlers.push({
          id,
          events: REVIEW_EVENTS,
          fn: d => {
            if (!d.isOpenPullRequest()) return;
            const review = reviews.evaluate();
            checks.report(checkName, review.state === 'success', review.summary);
          },
        });
        return this;
      },
      on(id, events, fn) {
        handlers.push({ id, events: [...events], fn });
        return this;
      },
      configure() {
        for (const h of handlers) declarations.push({ id: h.id, events: [...h.events] });
      },
      run() {
        const delivery = new Delivery(details);
        for (const h of handlers) {
          if (h.events.includes(delivery.event)) h.fn(delivery);
        }
      },
    };
  };
  vm.runInNewContext(source + '\nconfigure(); run();', {
    workflow,
    release: { please: () => ({ apply(wf) { wf.releasePlease(); } }) },
    releases: {
      finalize: request => stage('finalize', request),
      propose: request => stage('propose', request),
    },
    operation: key => new OperationRequest(key),
    RegistryPublishRequest,
    jobs: { find: () => ({ found: false, status: '', succeeded: () => false, error: () => '', describe: () => '' }) },
    checks,
    repo: { readText: (path, ref) => {
      calls.push({ operation: 'read', path, ref });
      return path === 'version.txt' ? `${version}\n` : 'name = "ubusd"';
    } },
    packages: {
      releasePublished: () => releasePublished,
      crates: (op, request) => calls.push({ operation: 'crates', key: op.key,
        tag: request.tag, version: request.version, packages: request.packages }),
    },
  });
  return { calls, declarations };
}

const mainBuild = {
  event: 'workflow_run', action: 'completed',
  workflowPath: '.github/workflows/ci.yml', conclusion: 'success',
  pullNumber: null, headRef: 'main', baseRef: 'main',
};

test('a successful main CI completion retries the shared recipe operations in order', () => {
  const { calls, declarations } = execute(mainBuild);
  assert.deepEqual(calls, [
    { operation: 'finalize', key: 'release-finalize', dependencies: [] },
    { operation: 'propose', key: 'release-propose', dependencies: ['op:release-finalize'] },
  ]);
  assert(declarations.some(({ events }) => events.includes('workflow_run')));
  assert(declarations.some(({ events }) => events.includes('runnerless_completion')));
});

test('PR, tag, incomplete, failed and unrelated workflow runs do not recover releases', () => {
  for (const change of [
    { action: 'requested' }, { action: 'in_progress' },
    { conclusion: 'failure' }, { conclusion: 'cancelled' }, { conclusion: 'skipped' },
    { conclusion: null }, { pullNumber: 41 },
    { headRef: 'feature' }, { headRef: 'ubus-zero-v0.4.1' },
    { workflowPath: '.github/workflows/firmware.yml' },
    { workflowPath: '.github/workflows/unknown.yml' },
    { workflowPath: null }, { headRef: null }, { baseRef: null },
    { headRef: null, baseRef: null }, { headRef: '', baseRef: '' },
  ]) {
    assert.deepEqual(execute({ ...mainBuild, ...change }).calls, [], JSON.stringify(change));
  }
});

test('tagged asset completion still publishes all three packages from its pinned revision', () => {
  const { calls } = execute({ ...mainBuild, workflowPath: '.github/workflows/publish-release.yml',
    headRef: 'ubus-zero-v0.4.1' });
  assert.deepEqual(calls, [
    { operation: 'read', path: 'version.txt', ref: 'head' },
    { operation: 'read', path: 'crates/ubusd/Cargo.toml', ref: 'head' },
    { operation: 'crates', key: 'publish-ubus-zero', tag: 'ubus-zero-v0.4.1', version: '0.4.1',
      packages: [
        ['ubus-zero', 'ubus-zero-0.4.1.cargo-upload'],
        ['ubusd', 'ubusd-0.4.1.cargo-upload'],
        ['ubus-client', 'ubus-client-0.4.1.cargo-upload'],
      ] },
    { operation: 'check', name: 'Crate publishing trigger', passed: true,
      summary: 'Publication requested for ubus-zero-v0.4.1. See crates-ubus-zero for the registry outcome.' },
  ]);
});

test('asset completion with a mismatched tag never requests publication', () => {
  const { calls } = execute({ ...mainBuild, workflowPath: '.github/workflows/publish-release.yml',
    headRef: 'ubus-zero-v0.4.0' });
  assert.deepEqual(calls, [
    { operation: 'read', path: 'version.txt', ref: 'head' },
    { operation: 'check', name: 'Crate publishing trigger', passed: false,
      summary: 'The workflow tag does not match version.txt at its pinned revision.' },
  ]);
});

test('asset failures and invalid refs explain why publication was not requested', () => {
  const assets = { ...mainBuild, workflowPath: '.github/workflows/publish-release.yml',
    headRef: 'ubus-zero-v0.4.1' };
  for (const conclusion of ['failure', 'cancelled', 'skipped', null]) {
    assert.deepEqual(execute({ ...assets, conclusion }).calls, [
      { operation: 'check', name: 'Crate publishing trigger', passed: false,
        summary: 'The release-asset workflow did not succeed.' },
    ]);
  }
  for (const headRef of ['main', 'feature', '', null]) {
    assert.deepEqual(execute({ ...assets, headRef }).calls, [
      { operation: 'check', name: 'Crate publishing trigger', passed: false,
        summary: 'The release-asset workflow did not run on a ubus-zero release tag.' },
    ]);
  }
  const missingRelease = execute(assets, '0.4.1', false).calls;
  assert.deepEqual(missingRelease, [
    { operation: 'read', path: 'version.txt', ref: 'head' },
    { operation: 'check', name: 'Crate publishing trigger', passed: false,
      summary: 'No stable published release matches the workflow tag and commit.' },
  ]);
  for (const action of ['requested', 'in_progress']) {
    assert.deepEqual(execute({ ...assets, action }).calls, []);
  }
});

test('review and completion events never stage release recovery', () => {
  assert.deepEqual(execute({ event: 'runnerless_completion' }).calls, []);
  assert.deepEqual(execute({ event: 'issue_comment', pullNumber: 41, state: 'open' }).calls,
    [{ operation: 'check', name: 'Codex review', passed: true, summary: 'clean' }]);
});
