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
    'workbench-legacy-note', 'workbench-sessions',
    'workbench-mode-local', 'workbench-mode-ssh', 'workbench-local-pane', 'workbench-ssh-pane',
    'workbench-ssh-presets', 'workbench-ssh-presets-empty', 'workbench-ssh-config-refresh',
    'workbench-ssh-host', 'workbench-ssh-port', 'workbench-ssh-user', 'workbench-ssh-id',
    'workbench-ssh-root', 'workbench-ssh-root-hint', 'workbench-ssh-browse-go',
    'workbench-ssh-auth-kind', 'workbench-ssh-key-wrap', 'workbench-ssh-key-path', 'workbench-ssh-key-select',
    'workbench-ssh-pass-env-wrap', 'workbench-ssh-pass-env', 'workbench-ssh-password-env-wrap',
    'workbench-ssh-password-env', 'workbench-ssh-password-hint',
    'workbench-ssh-probe-card', 'workbench-ssh-probe-summary',
    'workbench-ssh-probe-fp', 'workbench-ssh-trust', 'workbench-ssh-install',
    'workbench-ssh-browser', 'workbench-ssh-dir-up', 'workbench-ssh-dir-home',
    'workbench-ssh-dir-current', 'workbench-ssh-dir-list',
    'workbench-ssh-probe', 'workbench-ssh-confirm',
  ];
  for (const id of ids) byId.set(id, makeFakeElement('div', id));
  byId.get('workbench-ssh-port').value = '22';
  byId.get('workbench-ssh-auth-kind').value = 'key_file';
  byId.get('workbench-ssh-probe-card').hidden = true;
  byId.get('workbench-ssh-trust').hidden = true;
  byId.get('workbench-ssh-install').hidden = true;
  byId.get('workbench-ssh-pane').hidden = true;
  byId.get('workbench-ssh-browser').hidden = true;
  byId.get('workbench-ssh-browse-go').hidden = true;
  byId.get('workbench-ssh-key-select').hidden = true;
  byId.get('workbench-ssh-password-hint').hidden = true;
  byId.get('workbench-ssh-presets-empty').hidden = true;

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

test('createWorkbenchClient sends sshConfig and sshBrowse with validated response', async () => {
  const calls = [];
  const rpc = {
    async host(method, params, timeout) {
      calls.push({method, params, timeout});
      if (method === 'workbench.ssh.config') {
        return {
          config_path: '/home/u/.ssh/config',
          hosts: [{alias: 'vm1', host: '192.168.3.32', port: 22, username: 'lanyan', identity_file: '/home/u/.ssh/vm1'}],
          key_files: ['/home/u/.ssh/vm1'],
        };
      }
      if (method === 'workbench.ssh.browse') {
        return {
          current: '/home/lanyan/gitcode',
          parent: '/home/lanyan',
          home: '/home/lanyan',
          directories: [{name: 'andren', path: '/home/lanyan/gitcode/andren'}],
          truncated: false,
        };
      }
      throw new Error('unexpected ' + method);
    },
  };
  const client = createWorkbenchClient(rpc);
  const cfg = await client.sshConfig();
  assert.equal(cfg.hosts.length, 1);
  assert.equal(calls[0].method, 'workbench.ssh.config');

  const target = {
    connection_id: 'vm1',
    host: '192.168.3.32',
    port: 22,
    username: 'lanyan',
    remote_root: '/',
    auth: {kind: 'key_file', path: '/home/u/.ssh/vm1'},
  };
  const dir = await client.sshBrowse(target, '/home/lanyan/gitcode', 'SHA256:abc');
  assert.equal(calls[1].method, 'workbench.ssh.browse');
  assert.equal(calls[1].params.directory, '/home/lanyan/gitcode');
  assert.equal(calls[1].params.trust_host_key_sha256, 'SHA256:abc');
  assert.equal(dir.directories[0].path, '/home/lanyan/gitcode/andren');
});

test('SSH modal loads ~/.ssh/config presets, supports key picker & password_env, probes without prefilled root, and browses remote directories', async () => {
  const {doc, $} = makeFakeDoc();
  const wsId = '33333333-3333-4333-8333-333333333333';
  const calls = [];
  const remoteTree = {
    '/home/lanyan': {
      current: '/home/lanyan',
      parent: '/home',
      home: '/home/lanyan',
      directories: [{name: 'gitcode', path: '/home/lanyan/gitcode'}],
      truncated: false,
    },
    '/home/lanyan/gitcode': {
      current: '/home/lanyan/gitcode',
      parent: '/home/lanyan',
      home: '/home/lanyan',
      directories: [{name: 'andren', path: '/home/lanyan/gitcode/andren'}],
      truncated: false,
    },
    '/home/lanyan/gitcode/andren': {
      current: '/home/lanyan/gitcode/andren',
      parent: '/home/lanyan/gitcode',
      home: '/home/lanyan',
      directories: [],
      truncated: false,
    },
  };

  const client = {
    async browse() { return {current: '/local', parent: '/', directories: [], selectable: true}; },
    async add() { throw new Error('local add not expected'); },
    async sshConfig() {
      calls.push({op: 'config'});
      return {
        config_path: 'C:\\Users\\chrin\\.ssh\\config',
        hosts: [
          {
            alias: 'debian_um790p_vm',
            host: '192.168.3.32',
            port: 22,
            username: 'lanyan',
            identity_file: 'C:\\Users\\chrin\\.ssh\\debian_um790p_vm',
          },
        ],
        key_files: [
          'C:\\Users\\chrin\\.ssh\\debian_um790p_vm',
          'C:\\Users\\chrin\\.ssh\\id_ed25519',
        ],
      };
    },
    async sshProbe(target, trust) {
      calls.push({op: 'probe', target, trust});
      return {
        state: 'ready',
        os: 'linux',
        arch: 'x86_64',
        remote_home: '/home/lanyan',
        expected_helper_version: '0.2.5',
      };
    },
    async sshBrowse(target, directory, trust) {
      calls.push({op: 'browse', target, directory, trust});
      return remoteTree[directory ?? '/home/lanyan'];
    },
    async sshInstallHelper() { throw new Error('install not expected'); },
    async addSsh(target) {
      calls.push({op: 'addSsh', target});
      return {
        id: wsId,
        name: 'andren (lanyan@192.168.3.32)',
        path: `ssh://${target.username}@${target.host}:${target.port}${target.remote_root}`,
        status: 'ready',
        location: 'remote',
      };
    },
    async directorySessions() { return {sessions: [], has_more: false, next_cursor: null, workspace: {id: wsId, name: 'andren (lanyan@192.168.3.32)', path: 'ssh://lanyan@192.168.3.32:22/home/lanyan/gitcode/andren', status: 'ready', location: 'remote'}}; },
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

  // Open add dialog and switch to SSH mode -> auto-loads ~/.ssh/config
  $('workbench-add').onclick();
  $('workbench-mode-ssh').onclick();
  await new Promise(r => setTimeout(r, 15));
  assert.equal(calls.some(c => c.op === 'config'), true);
  assert.equal($('workbench-ssh-presets').children.length, 1);
  assert.equal($('workbench-ssh-key-select').hidden, false);

  // Click preset -> populates host, port, user, id, key_path
  $('workbench-ssh-presets').children[0].onclick();
  assert.equal($('workbench-ssh-host').value, '192.168.3.32');
  assert.equal($('workbench-ssh-user').value, 'lanyan');
  assert.equal($('workbench-ssh-id').value, 'debian_um790p_vm');
  assert.equal($('workbench-ssh-key-path').value, 'C:\\Users\\chrin\\.ssh\\debian_um790p_vm');
  assert.equal($('workbench-ssh-key-select').value, 'C:\\Users\\chrin\\.ssh\\debian_um790p_vm');

  // Switch auth to password_env -> hides key fields, enforces env var name
  $('workbench-ssh-auth-kind').value = 'password_env';
  $('workbench-ssh-auth-kind').onchange();
  assert.equal($('workbench-ssh-key-wrap').hidden, true);
  assert.equal($('workbench-ssh-password-env-wrap').hidden, false);
  assert.equal($('workbench-ssh-password-hint').hidden, false);
  $('workbench-ssh-password-env').value = 'not valid env';
  $('workbench-ssh-probe').onclick();
  assert.match($('workbench-directory-status').textContent, /环境变量/);

  // Re-click preset (switches back to key_file) and probe with EMPTY remote_root
  $('workbench-ssh-presets').children[0].onclick();
  $('workbench-ssh-root').value = '';
  $('workbench-ssh-probe').onclick();
  await new Promise(r => setTimeout(r, 25));

  // Probe sent '/' as placeholder root and auto-opened remote browser at /home/lanyan
  const probeCall = calls.find(c => c.op === 'probe');
  assert.equal(probeCall.target.remote_root, '/');
  assert.equal($('workbench-ssh-browser').hidden, false);
  assert.equal($('workbench-ssh-root').value, '/home/lanyan');
  assert.equal($('workbench-ssh-dir-current').textContent, '/home/lanyan');

  // Drill into gitcode -> andren
  $('workbench-ssh-dir-list').children[0].children[0].onclick();
  await new Promise(r => setTimeout(r, 15));
  assert.equal($('workbench-ssh-root').value, '/home/lanyan/gitcode');
  $('workbench-ssh-dir-list').children[0].children[0].onclick();
  await new Promise(r => setTimeout(r, 15));
  assert.equal($('workbench-ssh-root').value, '/home/lanyan/gitcode/andren');

  // Confirm adds the browsed remote directory
  $('workbench-ssh-confirm').onclick();
  await new Promise(r => setTimeout(r, 25));
  assert.equal(calls.some(c => c.op === 'addSsh' && c.target.remote_root === '/home/lanyan/gitcode/andren'), true);
  assert.equal($('workbench-directory-dialog').open, false);
});

test('local directory form accepts Windows absolute and UNC paths', async () => {
  const {doc, $} = makeFakeDoc();
  const browsed = [];
  const client = {
    async list() { return {workspaces: []}; },
    async browse(dir) {
      browsed.push(dir);
      return {current: dir ?? 'C:\\Users\\alice', parent: 'C:\\Users', directories: [], selectable: true};
    },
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
  $('workbench-add').onclick();
  await new Promise(r => setTimeout(r, 10));

  for (const target of ['C:\\Users\\alice\\repo', 'D:/work/app', '\\\\fileserver\\share\\proj']) {
    $('workbench-directory-path').value = target;
    $('workbench-directory-form').onsubmit({preventDefault() {}});
    await new Promise(r => setTimeout(r, 10));
    assert.equal(browsed.includes(target), true, `expected Windows path to be accepted: ${target}`);
  }
});

test('SSH modal handles empty config, close mid-load, preset field reset, and browse fallback notice', async () => {
  const {doc, $} = makeFakeDoc();
  let resolveFirstCfg;
  let cfgCallCount = 0;
  const client = {
    async list() { return {workspaces: []}; },
    async browse() { return {current: '/', parent: null, directories: [], selectable: false}; },
    async sshConfig() {
      cfgCallCount++;
      if (cfgCallCount === 1) {
        return await new Promise(resolve => { resolveFirstCfg = resolve; });
      }
      if (cfgCallCount === 2) {
        return {config_path: null, ssh_dir: null, hosts: [], key_files: []};
      }
      return {
        config_path: '/home/u/.ssh/config',
        ssh_dir: '/home/u/.ssh',
        hosts: [
          {alias: 'prod', host: '10.0.0.1', port: 22, username: 'ops', identity_file: '/home/u/.ssh/prod_key'},
          {alias: 'staging', host: '10.0.0.2', port: 2222, username: 'dev', identity_file: null},
        ],
        key_files: ['/home/u/.ssh/prod_key'],
      };
    },
    async sshProbe() {
      return {state: 'ready', remote_os: 'linux', remote_arch: 'x86_64', remote_home: '/home/dev'};
    },
    async sshBrowse(_target, directory) {
      if (directory === '/missing/path') {
        const err = new Error('not a directory');
        err.code = -32602;
        err.data = {code: 'not_a_directory'};
        throw err;
      }
      return {current: '/home/dev', parent: '/home', home: '/home/dev', directories: [], truncated: false};
    },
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

  // Close modal while first sshConfig is still in flight -> must not deadlock on reopen
  $('workbench-add').onclick();
  $('workbench-mode-ssh').onclick();
  $('workbench-directory-dialog').close();
  resolveFirstCfg({hosts: [], key_files: []});
  await new Promise(r => setTimeout(r, 15));

  // Reopen -> empty sshConfig must NOT remain stuck on "正在读取"
  $('workbench-add').onclick();
  $('workbench-mode-ssh').onclick();
  await new Promise(r => setTimeout(r, 15));
  assert.equal($('workbench-ssh-config-refresh').disabled, false);
  assert.match($('workbench-ssh-presets-empty').textContent, /未在 ~\/\.ssh\/config 中发现/);

  // Refresh loads 2 presets; switching from prod to staging clears root/key/pass/passwordEnv
  $('workbench-ssh-config-refresh').onclick();
  await new Promise(r => setTimeout(r, 15));
  $('workbench-ssh-presets').children[0].onclick();
  $('workbench-ssh-root').value = '/srv/prod-app';
  $('workbench-ssh-pass-env').value = 'PROD_PASS';
  $('workbench-ssh-auth-kind').value = 'password_env';
  $('workbench-ssh-password-env').value = 'PROD_PW';
  $('workbench-ssh-presets').children[1].onclick();
  assert.equal($('workbench-ssh-root').value, '');
  assert.equal($('workbench-ssh-auth-kind').value, 'key_file');
  assert.equal($('workbench-ssh-key-path').value, '');
  assert.equal($('workbench-ssh-pass-env').value, '');
  assert.equal($('workbench-ssh-password-env').value, '');

  // Pre-filled nonexistent remote path falls back to remote home with visible notice
  $('workbench-ssh-key-path').value = '/home/u/.ssh/prod_key';
  $('workbench-ssh-root').value = '/missing/path';
  $('workbench-ssh-probe').onclick();
  await new Promise(r => setTimeout(r, 25));
  assert.equal($('workbench-ssh-root').value, '/home/dev');
  assert.match($('workbench-directory-status').textContent, /已定位到远端家目录/);
});

test('SSH probe renders bwrap sandbox warning detail even when helper state is ready', async () => {
  const {doc, $} = makeFakeDoc();
  const client = {
    async sshConfig() { return {hosts: [], key_files: []}; },
    async sshProbe() {
      return {
        state: 'ready',
        os: 'linux',
        arch: 'x86_64',
        remote_home: '/home/dev',
        expected_helper_version: '0.2.8',
        detail: 'remote bubblewrap (bwrap) sandbox self-check failed (bwrap: loopback: Failed RTM_NEWADDR: Operation not permitted); command execution will be disabled (file tools still work)',
      };
    },
    async sshBrowse() {
      return {current: '/home/dev', parent: '/home', home: '/home/dev', directories: [], truncated: false};
    },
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

  $('workbench-add').onclick();
  $('workbench-mode-ssh').onclick();
  $('workbench-ssh-host').value = '192.168.1.50';
  $('workbench-ssh-user').value = 'dev';
  $('workbench-ssh-key-path').value = '/home/dev/.ssh/id_ed25519';
  $('workbench-ssh-probe').onclick();
  await new Promise(r => setTimeout(r, 25));

  assert.equal($('workbench-ssh-probe-fp').hidden, false);
  assert.match($('workbench-ssh-probe-fp').textContent, /AppArmor/);
  assert.match($('workbench-ssh-probe-fp').textContent, /RTM_NEWADDR/);
});
