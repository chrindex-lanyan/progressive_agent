import test from 'node:test';
import assert from 'node:assert/strict';
import {createWorkbenchClient, createWorkbenchView} from '../../static/workbench.mjs';

function makeFakeElement(tag, id = '') {
  const listeners = new Map();
  const classes = new Set();
  const attrs = new Map();
  const el = {
    tagName: tag.toUpperCase(),
    id,
    value: '',
    textContent: '',
    hidden: false,
    disabled: false,
    open: false,
    dataset: {},
    style: {},
    children: [],
    classList: {
      add: (...xs) => xs.forEach(x => classes.add(x)),
      remove: (...xs) => xs.forEach(x => classes.delete(x)),
      toggle: (x, f) => (f === undefined ? (classes.has(x) ? classes.delete(x) : classes.add(x)) : (f ? classes.add(x) : classes.delete(x))),
      contains: x => classes.has(x),
    },
    setAttribute: (k, v) => attrs.set(k, String(v)),
    getAttribute: k => attrs.get(k) ?? null,
    removeAttribute: k => attrs.delete(k),
    addEventListener: (t, fn) => { if (!listeners.has(t)) listeners.set(t, []); listeners.get(t).push(fn); },
    removeEventListener: (t, fn) => { const a = listeners.get(t); if (a) listeners.set(t, a.filter(x => x !== fn)); },
    dispatch(t, ev = {}) { (listeners.get(t) ?? []).forEach(fn => fn(ev)); },
    append(...nodes) { this.children.push(...nodes); },
    replaceChildren(...nodes) { this.children = [...nodes]; },
    querySelectorAll: () => [],
    contains: () => false,
    getBoundingClientRect: () => ({left: 0, top: 0, right: 100, bottom: 20, width: 100, height: 20}),
    focus() {},
    remove() {},
    showModal() { this.open = true; },
    close() { this.open = false; this.dispatch('close'); },
  };
  return el;
}

function makeFakeDoc() {
  const byId = new Map();
  const ids = [
    'workbench-directory-dialog', 'workbench-directory-path', 'workbench-directory-confirm',
    'workbench-directory-go', 'workbench-directory-up', 'workbench-directory-cancel',
    'workbench-directory-list', 'workbench-directory-form', 'workbench-directory-status',
    'workbench-directory-current', 'workbench-add', 'workbench-status', 'workbench-current',
    'workbench-list', 'workbench-empty', 'workbench-search', 'workbench-managed',
    'workbench-legacy-note', 'workbench-sessions', 'workbench-main-empty',
    'workbench-mode-local', 'workbench-mode-ssh', 'workbench-local-pane', 'workbench-ssh-pane',
    'workbench-ssh-host', 'workbench-ssh-port', 'workbench-ssh-user', 'workbench-ssh-id',
    'workbench-ssh-root', 'workbench-ssh-auth-kind', 'workbench-ssh-key-wrap', 'workbench-ssh-key-path',
    'workbench-ssh-pass-env-wrap', 'workbench-ssh-pass-env', 'workbench-ssh-password-env-wrap',
    'workbench-ssh-password-env', 'workbench-ssh-probe-card', 'workbench-ssh-probe-summary',
    'workbench-ssh-probe-fp', 'workbench-ssh-trust', 'workbench-ssh-install',
    'workbench-ssh-probe', 'workbench-ssh-confirm',
  ];
  for (const id of ids) byId.set(id, makeFakeElement('div', id));
  byId.get('workbench-ssh-port').value = '22';
  byId.get('workbench-ssh-auth-kind').value = 'key_file';
  byId.get('workbench-ssh-probe-card').hidden = true;
  byId.get('workbench-ssh-trust').hidden = true;
  byId.get('workbench-ssh-install').hidden = true;
  byId.get('workbench-ssh-pane').hidden = true;

  const doc = {
    body: makeFakeElement('body'),
    activeElement: null,
    visibilityState: 'visible',
    getElementById: id => byId.get(id) ?? null,
    createElement: tag => makeFakeElement(tag),
    defaultView: {addEventListener: () => {}, removeEventListener: () => {}, innerWidth: 1280, innerHeight: 800},
    addEventListener: () => {},
    removeEventListener: () => {},
  };
  return {doc, $: id => byId.get(id)};
}

test('createWorkbenchClient sends sshProbe, sshInstallHelper(confirm_install=true), and addSsh', async () => {
  const calls = [];
  const wsId = '11111111-1111-4111-8111-111111111111';
  const rpc = {
    async host(method, params, timeout) {
      calls.push({method, params, timeout});
      if (method === 'workbench.ssh.probe') return {state: 'ready', os: 'linux', arch: 'x86_64'};
      if (method === 'workbench.ssh.install_helper') return {state: 'ready', helper_version: '0.1.0'};
      if (method === 'workbench.add_ssh') {
        return {workspace: {id: wsId, name: 'app (u@h)', path: 'ssh://u@h:22/srv/app', status: 'ready', location: 'remote'}};
      }
      throw new Error('unexpected ' + method);
    },
  };
  const client = createWorkbenchClient(rpc);
  const target = {
    connection_id: 'u@h:22',
    host: 'h',
    port: 22,
    username: 'u',
    remote_root: '/srv/app',
    auth: {kind: 'key_file', path: '/home/u/.ssh/id_ed25519'},
  };

  await client.sshProbe(target, 'SHA256:abc');
  await client.sshInstallHelper(target, 'SHA256:abc');
  const added = await client.addSsh(target);

  assert.equal(calls[0].method, 'workbench.ssh.probe');
  assert.equal(calls[0].params.trust_host_key_sha256, 'SHA256:abc');
  assert.equal(calls[1].method, 'workbench.ssh.install_helper');
  assert.equal(calls[1].params.confirm_install, true);
  assert.equal(calls[2].method, 'workbench.add_ssh');
  assert.equal(added.location, 'remote');
});

test('SSH modal handles TOFU trust, confirmed pa-helper install, host-change invalidation, and mismatch fail-closed', async () => {
  const {doc, $} = makeFakeDoc();
  const wsId = '22222222-2222-4222-8222-222222222222';
  const calls = [];
  let probeStep = 0;

  const client = {
    async browse() { return {current: '/home/u', parent: '/', directories: [], selectable: true}; },
    async add() { throw new Error('local add not expected'); },
    async sshProbe(target, trust) {
      calls.push({op: 'probe', target, trust});
      if (target.host === 'tampered.local') {
        return {
          state: 'host_key_mismatch',
          host_key: {
            host_id: 'tampered.local:22',
            algorithm: 'ssh-ed25519',
            sha256_fingerprint: 'SHA256:evil',
            expected_fingerprint: 'SHA256:old',
          },
        };
      }
      probeStep++;
      if (probeStep === 1) {
        return {
          state: 'host_key_untrusted',
          host_key: {
            host_id: 'box.local:22',
            algorithm: 'ssh-ed25519',
            sha256_fingerprint: 'SHA256:goodkey',
          },
        };
      }
      if (probeStep === 2) {
        assert.equal(trust, 'SHA256:goodkey');
        return {
          state: 'helper_version_mismatch',
          os: 'linux',
          arch: 'x86_64',
          expected_helper_version: '0.1.0',
          install_confirmation_required: true,
        };
      }
      return {
        state: 'ready',
        os: 'linux',
        arch: 'x86_64',
        expected_helper_version: '0.1.0',
        host_key: {
          host_id: 'box.local:22',
          algorithm: 'ssh-ed25519',
          sha256_fingerprint: 'SHA256:goodkey',
        },
      };
    },
    async sshInstallHelper(target, trust) {
      calls.push({op: 'install', target, trust});
      return {state: 'ready', helper_version: '0.1.0'};
    },
    async addSsh(target) {
      calls.push({op: 'addSsh', target});
      return {
        id: wsId,
        name: 'repo (dev@box.local)',
        path: `ssh://${target.username}@${target.host}:${target.port}${target.remote_root}`,
        status: 'ready',
        location: 'remote',
      };
    },
    async directorySessions() { return {sessions: [], has_more: false, next_cursor: null, workspace: {id: wsId, name: 'repo (dev@box.local)', path: 'ssh://dev@box.local:22/srv/repo', status: 'ready', location: 'remote'}}; },
    async sessions() { return {sessions: [], has_more: false, next_cursor: null}; },
  };

  const ctrl = createWorkbenchView({
    document: doc,
    client,
    live: () => true,
    onSelect: async () => {},
    onError: () => {},
    clock: {setInterval: () => 1, clearInterval: () => {}},
  });
  ctrl.bind();
  ctrl.initialize([], null);

  // Open add dialog and switch to SSH mode
  $('workbench-add').onclick();
  assert.equal($('workbench-directory-dialog').open, true);
  $('workbench-mode-ssh').onclick();
  assert.equal($('workbench-ssh-pane').hidden, false);
  assert.equal($('workbench-local-pane').hidden, true);

  // Fill form
  $('workbench-ssh-host').value = 'box.local';
  $('workbench-ssh-user').value = 'dev';
  $('workbench-ssh-root').value = '/srv/repo';
  $('workbench-ssh-key-path').value = '/home/dev/.ssh/id_ed25519';

  // Step 1: Probe -> TOFU untrusted
  $('workbench-ssh-probe').onclick();
  await new Promise(r => setTimeout(r, 15));
  assert.equal($('workbench-ssh-trust').hidden, false);
  assert.match($('workbench-ssh-probe-fp').textContent, /SHA256:goodkey/);

  // Step 2: Click trust -> re-probes with trust_host_key_sha256 -> helper_version_mismatch
  $('workbench-ssh-trust').onclick();
  await new Promise(r => setTimeout(r, 15));
  assert.equal($('workbench-ssh-trust').hidden, true);
  assert.equal($('workbench-ssh-install').hidden, false);
  assert.match($('workbench-ssh-probe-summary').textContent, /需升级 pa-helper/);

  // Step 3: Click confirm install -> installs helper -> re-probes -> ready
  $('workbench-ssh-install').onclick();
  await new Promise(r => setTimeout(r, 25));
  assert.equal(calls.some(c => c.op === 'install' && c.trust === 'SHA256:goodkey'), true);
  assert.equal($('workbench-ssh-install').hidden, true);
  assert.match($('workbench-ssh-probe-summary').textContent, /就绪/);

  // Step 4: Host change invalidates previous trust & mismatch fails closed with NO trust button
  $('workbench-ssh-host').value = 'tampered.local';
  $('workbench-ssh-host').oninput();
  assert.equal($('workbench-ssh-probe-card').hidden, true);
  $('workbench-ssh-probe').onclick();
  await new Promise(r => setTimeout(r, 15));
  assert.equal($('workbench-ssh-trust').hidden, true);
  assert.equal($('workbench-ssh-confirm').disabled, true);
  assert.match($('workbench-ssh-probe-summary').textContent, /不匹配/);
  assert.match($('workbench-ssh-probe-fp').textContent, /SHA256:old/);
  assert.match($('workbench-ssh-probe-fp').textContent, /SHA256:evil/);

  // Switch back to valid host and add SSH workspace
  $('workbench-ssh-host').value = 'box.local';
  $('workbench-ssh-host').oninput();
  assert.equal($('workbench-ssh-confirm').disabled, false);
  $('workbench-ssh-confirm').onclick();
  await new Promise(r => setTimeout(r, 25));
  assert.equal(calls.some(c => c.op === 'addSsh' && c.target.remote_root === '/srv/repo'), true);
  assert.equal($('workbench-directory-dialog').open, false);
  assert.equal(ctrl.chrome().total, 1);
  assert.equal(ctrl.chrome().names[0], 'repo (dev@box.local)');
});
