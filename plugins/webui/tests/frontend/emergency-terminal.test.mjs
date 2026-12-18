import test from 'node:test';
import assert from 'node:assert/strict';
import {
  ACCOUNT_SHELL_WARNING,
  createEmergencyTerminalView,
  isRemoteTerminalAvailable,
} from '../../static/views/emergency-terminal.mjs';

function makeEl(id) {
  const listeners = new Map();
  const classes = new Set();
  return {
    id,
    hidden: false,
    disabled: false,
    checked: false,
    value: '',
    textContent: '',
    scrollTop: 0,
    scrollHeight: 120,
    classList: {
      toggle(name, flag) {
        if (flag) classes.add(name);
        else classes.delete(name);
      },
      contains: name => classes.has(name),
    },
    addEventListener(type, fn) { listeners.set(type, fn); },
    dispatch(type, evt) { listeners.get(type)?.(evt); },
  };
}

function makeDoc() {
  const ids = [
    'inspector-space-terminal', 'et-unavailable', 'et-gate', 'et-live',
    'et-warning', 'et-confirm-check', 'et-open-btn', 'et-output',
    'et-lossy', 'et-input', 'et-send-btn', 'et-ctrlc-btn',
    'et-clear-btn', 'et-close-btn', 'et-status',
  ];
  const map = new Map(ids.map(id => [id, makeEl(id)]));
  return { getElementById: id => map.get(id) ?? null, map };
}

test('emergency terminal stays hidden on local workspaces and unauthenticated state', () => {
  const doc = makeDoc();
  const state = { authenticated: true, workspaceLifecycle: { location: 'local' } };
  assert.equal(isRemoteTerminalAvailable(state), false);
  assert.equal(
    isRemoteTerminalAvailable({ authenticated: false, workspaceLifecycle: { location: 'remote' } }),
    false,
  );
  const view = createEmergencyTerminalView(state, { rpc: { call: async () => ({}) }, document: doc });
  view.bind();
  assert.equal(doc.getElementById('inspector-space-terminal').hidden, true);
  assert.equal(doc.getElementById('et-unavailable').hidden, false);
  assert.equal(doc.getElementById('et-gate').hidden, true);
});

test('emergency terminal enforces explicit confirmation, polls output, and stops without auto-reconnect', async () => {
  const doc = makeDoc();
  const state = { authenticated: true, workspaceLifecycle: { location: 'remote' } };
  const calls = [];
  let intervalCb = null;
  let cleared = 0;

  let pollCount = 0;
  const rpc = {
    async call(method, params) {
      calls.push({ method, params });
      if (method === 'workspace.terminal.open') {
        return { shell_id: 'sh-1', cols: 100, rows: 28, warning: ACCOUNT_SHELL_WARNING };
      }
      if (method === 'workspace.terminal.output') {
        pollCount += 1;
        if (pollCount === 1) {
          return { output: 'hello\n', next_offset: 6, lossy: false, closed: false };
        }
        return { output: 'bye\n', next_offset: 10, lossy: true, closed: true, note: 'shell exited' };
      }
      if (method === 'workspace.terminal.input') {
        return { shell_id: 'sh-1', bytes_written: params.data.length };
      }
      if (method === 'workspace.terminal.close') {
        return { shell_id: 'sh-1', closed: true };
      }
      throw new Error(`unexpected ${method}`);
    },
  };

  const view = createEmergencyTerminalView(state, {
    rpc,
    document: doc,
    setIntervalFn: fn => { intervalCb = fn; return 77; },
    clearIntervalFn: id => { if (id === 77) cleared += 1; },
  });
  view.bind();

  assert.equal(doc.getElementById('inspector-space-terminal').hidden, false);
  assert.equal(doc.getElementById('et-warning').textContent, ACCOUNT_SHELL_WARNING);
  assert.equal(doc.getElementById('et-open-btn').disabled, true);

  // Unconfirmed open is rejected client-side before any RPC.
  assert.equal(await view.open(), false);
  assert.equal(calls.length, 0);

  // Check confirmation box and open.
  doc.getElementById('et-confirm-check').checked = true;
  doc.getElementById('et-confirm-check').onchange();
  assert.equal(doc.getElementById('et-open-btn').disabled, false);

  assert.equal(await view.open(), true);
  assert.equal(calls[0].method, 'workspace.terminal.open');
  assert.equal(calls[0].params.confirm_account_shell, true);
  assert.equal(typeof intervalCb, 'function');

  // Input sends keystrokes immediately.
  doc.getElementById('et-input').value = 'ls';
  await view.sendInputLine();
  assert.ok(calls.some(c => c.method === 'workspace.terminal.input' && c.params.data === 'ls\n'));

  // Closed poll stops polling with NO auto-reconnect.
  await view.pollOnce();
  assert.ok(doc.getElementById('et-output').textContent.includes('bye'));
  assert.equal(doc.getElementById('et-lossy').hidden, false);
  assert.ok(cleared >= 1);
  assert.equal(view.isOpen(), false);
  assert.ok(doc.getElementById('et-status').textContent.includes('不会自动重连'));

  await view.close();
  assert.ok(calls.some(c => c.method === 'workspace.terminal.close'));
});

test('disconnect during output poll stops timer immediately without reconnecting', async () => {
  const doc = makeDoc();
  const state = { authenticated: true, workspaceLifecycle: { location: 'remote' } };
  let cleared = 0;
  let outputCalls = 0;
  const rpc = {
    async call(method) {
      if (method === 'workspace.terminal.open') return { shell_id: 'sh-2', warning: ACCOUNT_SHELL_WARNING };
      if (method === 'workspace.terminal.output') {
        outputCalls += 1;
        throw new Error('disconnected');
      }
      return {};
    },
  };
  const view = createEmergencyTerminalView(state, {
    rpc,
    document: doc,
    setIntervalFn: () => 88,
    clearIntervalFn: id => { if (id === 88) cleared += 1; },
  });
  view.bind();
  doc.getElementById('et-confirm-check').checked = true;
  await view.open();
  await new Promise(r => setTimeout(r, 10));
  assert.equal(outputCalls, 1);
  assert.ok(cleared >= 1);
  assert.equal(view.isOpen(), false);
  assert.ok(doc.getElementById('et-status').textContent.includes('不会自动重连'));
});

test('workspace reset during in-flight open discards stale shell and closes it remotely', async () => {
  const doc = makeDoc();
  const state = { authenticated: true, workspaceLifecycle: { location: 'remote' } };
  let resolveOpen = null;
  const closedIds = [];
  const rpc = {
    call(method, params) {
      if (method === 'workspace.terminal.open') {
        return new Promise(resolve => { resolveOpen = resolve; });
      }
      if (method === 'workspace.terminal.close') {
        closedIds.push(params.shell_id);
        return Promise.resolve({ closed: true });
      }
      return Promise.resolve({});
    },
  };
  let startedTimers = 0;
  const view = createEmergencyTerminalView(state, {
    rpc,
    document: doc,
    setIntervalFn: () => { startedTimers += 1; return 99; },
    clearIntervalFn: () => {},
  });
  view.bind();
  doc.getElementById('et-confirm-check').checked = true;
  const pending = view.open();
  view.reset();
  resolveOpen({ shell_id: 'stale-sh-9', warning: ACCOUNT_SHELL_WARNING });
  assert.equal(await pending, false);
  assert.equal(startedTimers, 0);
  assert.equal(view.isOpen(), false);
  assert.deepEqual(closedIds, ['stale-sh-9']);
});

test('emergency terminal idle polls preserve scrollback and only auto-scroll when pinned at bottom', async () => {
  const doc = makeDoc();
  const outEl = doc.getElementById('et-output');
  outEl.clientHeight = 100;
  outEl.scrollHeight = 500;
  const state = { authenticated: true, workspaceLifecycle: { location: 'remote' } };
  let intervalCb = null;
  let pollIndex = 0;
  const rpc = {
    async call(method) {
      if (method === 'workspace.terminal.open') {
        return { shell_id: 'sh-scroll', cols: 100, rows: 28, warning: ACCOUNT_SHELL_WARNING };
      }
      if (method === 'workspace.terminal.output') {
        pollIndex += 1;
        if (pollIndex === 1) return { output: 'line1\n', next_offset: 6, lossy: false, closed: false };
        if (pollIndex === 2) return { output: '', next_offset: 6, lossy: false, closed: false };
        return { output: 'line2\n', next_offset: 12, lossy: false, closed: false };
      }
      return {};
    },
  };
  const view = createEmergencyTerminalView(state, {
    rpc,
    document: doc,
    setIntervalFn: fn => { intervalCb = fn; return 1; },
    clearIntervalFn: () => {},
  });
  view.bind();
  doc.getElementById('et-confirm-check').checked = true;
  doc.getElementById('et-confirm-check').onchange();
  assert.equal(await view.open(), true);

  assert.equal(outEl.textContent, 'line1\n');
  // User scrolls up away from the bottom.
  outEl.scrollTop = 120;
  await view.pollOnce();
  assert.equal(outEl.scrollTop, 120, 'idle empty poll must not reset scrollTop');
  await view.pollOnce();
  assert.equal(outEl.textContent, 'line1\nline2\n');
  assert.equal(outEl.scrollTop, 120, 'new output while scrolled up must not yank viewport');
});
test('emergency terminal ignores Enter during IME composition and isolates polling across shell reset', async () => {
  const doc = makeDoc();
  const state = { authenticated: true, workspaceLifecycle: { location: 'remote' } };
  let openCount = 0;
  let sentInputs = [];
  let resolveFirstPoll;
  let pollCalls = 0;
  const rpc = {
    async call(method, params) {
      if (method === 'workspace.terminal.open') {
        openCount += 1;
        return { shell_id: `sh-${openCount}`, cols: 100, rows: 28, warning: ACCOUNT_SHELL_WARNING };
      }
      if (method === 'workspace.terminal.input') {
        sentInputs.push(params.data);
        return {};
      }
      if (method === 'workspace.terminal.output') {
        pollCalls += 1;
        if (pollCalls === 1) return { output: '', next_offset: 0, lossy: false, closed: false };
        if (pollCalls === 2) return new Promise(resolve => { resolveFirstPoll = resolve; });
        return { output: 'new-shell\n', next_offset: 10, lossy: false, closed: false };
      }
      return {};
    },
  };
  const view = createEmergencyTerminalView(state, {
    rpc,
    document: doc,
    setIntervalFn: () => 1,
    clearIntervalFn: () => {},
  });
  view.bind();
  doc.getElementById('et-confirm-check').checked = true;
  doc.getElementById('et-confirm-check').onchange();
  assert.equal(await view.open(), true);

  // IME composing Enter must NOT send input.
  const inputEl = doc.getElementById('et-input');
  inputEl.value = 'zhongwen';
  let prevented = false;
  inputEl.dispatch('keydown', { key: 'Enter', isComposing: true, preventDefault() { prevented = true; } });
  assert.equal(prevented, false);
  assert.deepEqual(sentInputs, []);

  // Start a slow poll on sh-1, then reset and open sh-2 before sh-1 poll settles.
  const stalePoll = view.pollOnce();
  view.reset();
  doc.getElementById('et-confirm-check').checked = true;
  doc.getElementById('et-confirm-check').onchange();
  assert.equal(await view.open(), true);
  resolveFirstPoll({ output: 'stale', next_offset: 5, lossy: false, closed: false });
  await stalePoll;
  assert.equal(doc.getElementById('et-output').textContent, 'new-shell\n');
});
