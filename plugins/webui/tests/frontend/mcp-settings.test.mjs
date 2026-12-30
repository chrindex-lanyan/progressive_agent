import test from 'node:test';
import assert from 'node:assert/strict';
import {Node, descendants} from './fake-dom.mjs';
import {
  createState,
  MCP_CAPABILITIES,
  MCP_REFRESH_CAPABILITY,
  mcpSupported,
  mcpRefreshSupported,
} from '../../static/state.mjs';
import {
  parseArgsText,
  formatArgsText,
  parseKeyValueLines,
  formatKeyValueLines,
  createMcpSettingsView,
} from '../../static/views/mcp-settings.mjs';
import {toolTitle} from '../../static/renderers/messages.mjs';

function makeDoc() {
  const nodes = new Map();
  const make = tag => {
    const n = new Node(tag);
    n.focus = () => {};
    return n;
  };
  const origSet = (id, tag = 'div') => {
    const n = make(tag);
    n.id = id;
    nodes.set(id, n);
    return n;
  };
  origSet('mcp-add-btn', 'button');
  origSet('mcp-warning', 'p');
  origSet('mcp-empty', 'p');
  origSet('mcp-servers', 'div');

  const findById = (root, id) => {
    if (!root) return null;
    if (root.id === id) return root;
    for (const child of root.children ?? []) {
      const hit = findById(child, id);
      if (hit) return hit;
    }
    return null;
  };

  return {
    getElementById: id => nodes.get(id) ?? findById(nodes.get('mcp-servers'), id),
    createElement: make,
    createTextNode: text => new Node('#text', String(text ?? '')),
    nodes,
  };
}

function setup(t, {workbench = false, handler, confirm = () => true} = {}) {
  const doc = makeDoc();
  const prevDoc = globalThis.document;
  const prevConfirm = Object.getOwnPropertyDescriptor(globalThis, 'confirm');
  globalThis.document = doc;
  Object.defineProperty(globalThis, 'confirm', {configurable: true, writable: true, value: confirm});
  t.after(() => {
    if (prevDoc === undefined) delete globalThis.document;
    else globalThis.document = prevDoc;
    if (prevConfirm) Object.defineProperty(globalThis, 'confirm', prevConfirm);
    else delete globalThis.confirm;
  });

  const state = createState();
  state.authenticated = true;
  state.workbench = workbench;
  for (const cap of [...MCP_CAPABILITIES, MCP_REFRESH_CAPABILITY]) {
    if (workbench) state.hostCapabilities.add('workbench.' + cap);
    else state.capabilities.add(cap);
  }
  const calls = [];
  const rpc = {
    call: async (method, params) => {
      calls.push({scope: 'scoped', method, params});
      return handler(method, params);
    },
    host: async (method, params) => {
      calls.push({scope: 'host', method, params});
      return handler(method, params);
    },
  };
  const statuses = [];
  let dirtyCount = 0;
  let busyCount = 0;
  const view = createMcpSettingsView(state, {
    rpc,
    onStatus: (text, kind) => statuses.push({text, kind}),
    onDirty: () => { dirtyCount += 1; },
    onBusyChange: () => { busyCount += 1; },
  });
  return {doc, state, calls, statuses, view, counts: () => ({dirtyCount, busyCount})};
}

test('args and key-value helpers parse and format cleanly', () => {
  const parsed = parseArgsText('-y "@scope/pkg name" \'a b\' plain');
  assert.deepEqual(parsed, {ok: true, args: ['-y', '@scope/pkg name', 'a b', 'plain']});
  assert.equal(formatArgsText(['-y', 'hello world']), '-y "hello world"');
  assert.equal(parseArgsText('"unterminated').ok, false);

  const env = parseKeyValueLines('FOO=bar\n\nBAZ=1=2', '=', '环境变量');
  assert.deepEqual(env, {ok: true, map: {FOO: 'bar', BAZ: '1=2'}});
  assert.equal(formatKeyValueLines({B: '2', A: '1'}, '='), 'A=1\nB=2');
  assert.equal(parseKeyValueLines('bad line', '=', '环境变量').ok, false);

  const hdrs = parseKeyValueLines('X-Tenant: devbox\nX-Extra: a:b', ':', '请求头');
  assert.deepEqual(hdrs, {ok: true, map: {'X-Tenant': 'devbox', 'X-Extra': 'a:b'}});
  assert.equal(formatKeyValueLines({'X-A': '1'}, ':'), 'X-A: 1');
});

test('capability gating supports standalone and workbench host modes', () => {
  const s = createState();
  assert.equal(mcpSupported(s), false);
  s.authenticated = true;
  for (const cap of MCP_CAPABILITIES) s.capabilities.add(cap);
  assert.equal(mcpSupported(s), true);
  assert.equal(mcpRefreshSupported(s), false);
  s.capabilities.add(MCP_REFRESH_CAPABILITY);
  assert.equal(mcpRefreshSupported(s), true);

  const w = createState();
  w.authenticated = true;
  w.workbench = true;
  for (const cap of MCP_CAPABILITIES) w.hostCapabilities.add('workbench.' + cap);
  assert.equal(mcpSupported(w), true);
});

test('minimal card keeps advanced and tools collapsed, clears write-only secrets on close, and probes/saves via RPC', async t => {
  let savedServers = [
    {
      id: 'devbox',
      transport: 'http',
      enabled: true,
      url: 'http://127.0.0.1:8080/mcp',
      headers: {},
      bearer_token_env: null,
      bearer_token_source: 'file',
      has_bearer_token: true,
      timeout_ms: 30000,
      status: 'ready',
      last_error: null,
      tool_count: 2,
      tools: [
        {name: 'list_bins', wire_name: 'mcp__devbox__list_bins', description: 'List tools', read_only: true},
        {name: 'exec_sh', wire_name: 'mcp__devbox__exec_sh', description: 'Run command', read_only: false},
      ],
    },
  ];
  let rev = 1;
  const f = setup(t, {
    workbench: true,
    handler: (method, params) => {
      if (method === 'workbench.mcp.settings.get') {
        return {source: 'overlay', revision: rev, warning: null, servers: structuredClone(savedServers)};
      }
      if (method === 'workbench.mcp.server.refresh') {
        if (params.server_id) {
          return {ok: true, server: {...savedServers[0], status: 'ready'}};
        }
        return {
          ok: true,
          id: params.draft.id,
          status: 'ready',
          tool_count: 1,
          tools: [{name: 'probe_ok', wire_name: 'mcp__new__probe_ok', description: 'Probed', read_only: true}],
        };
      }
      if (method === 'workbench.mcp.settings.save') {
        if (params.expected_revision !== rev) {
          const err = new Error('conflict');
          err.data = {code: 'mcp_settings_revision_mismatch'};
          throw err;
        }
        rev += 1;
        savedServers = params.servers.map(s => ({
          ...s,
          status: s.enabled ? 'ready' : 'disabled',
          last_error: null,
          has_bearer_token: !!s.bearer_token,
          bearer_token_source: s.bearer_token ? 'file' : 'none',
          tool_count: 0,
          tools: [],
        }));
        return {source: 'overlay', revision: rev, warning: null, servers: structuredClone(savedServers)};
      }
      if (method === 'workbench.mcp.settings.reset') {
        rev = 0;
        savedServers = [];
        return {source: 'toml', revision: 0, warning: null, servers: []};
      }
      throw new Error('unexpected rpc ' + method);
    },
  });

  assert.equal(await f.view.load(), true);
  assert.equal(f.view.isDirty(), false);
  const host = f.doc.getElementById('mcp-servers');
  const details = descendants(host).filter(n => n.tagName === 'DETAILS');
  assert.equal(details.length, 2, 'advanced + discovered tools details');
  assert.equal(details.every(d => d.open === false), true, 'advanced and tools must stay collapsed by default');

  // Saved clean server probe uses server_id
  assert.equal(await f.view.probeServer(f.view.draft()[0]), true);
  assert.deepEqual(f.calls.at(-1).params, {server_id: 'devbox'});

  // Add a new server, enter a write-only bearer token, then clearSecrets() on close
  const added = f.view.addServer();
  assert.equal(f.view.isDirty(), true);
  const idInput = f.doc.getElementById(`${added.key}-id`);
  idInput.value = 'remote_box';
  idInput.oninput();
  const urlInput = f.doc.getElementById(`${added.key}-url`);
  urlInput.value = 'https://mcp.example.test/v1';
  urlInput.oninput();
  const tokenInput = f.doc.getElementById(`${added.key}-token`);
  tokenInput.value = 'ephemeral-secret';
  tokenInput.oninput();

  // Unsaved draft probe sends draft payload including one-time token
  assert.equal(await f.view.probeServer(added), true);
  assert.equal(f.calls.at(-1).params.draft.id, 'remote_box');
  assert.equal(f.calls.at(-1).params.draft.bearer_token, 'ephemeral-secret');

  // Dialog close wipes pending write-only token from DOM & memory
  f.view.clearSecrets();
  assert.equal(f.doc.getElementById(`${added.key}-token`).value, '');

  // Save commits both servers and resets dirty flag
  assert.equal(await f.view.save(), true);
  assert.equal(f.view.isDirty(), false);
  assert.equal(f.calls.at(-1).method, 'workbench.mcp.settings.save');
  assert.equal(f.calls.at(-1).params.servers.length, 2);
  assert.equal(f.calls.at(-1).params.servers[1].bearer_token, undefined);

  // Revision conflict detection
  rev = 99;
  f.view.addServer();
  const draft2 = f.view.draft().at(-1);
  draft2.id = 'third';
  draft2.url = 'http://127.0.0.1:7777/mcp';
  assert.equal(await f.view.save(), false);
  assert.equal(f.view.hasRevisionConflict(), true);
  assert.match(f.statuses.at(-1).text, /重新读取/);

  // Reload + Reset
  assert.equal(await f.view.load(), true);
  assert.equal(await f.view.reset(), true);
  assert.equal(f.view.draft().length, 0);
  assert.equal(f.doc.getElementById('mcp-empty').hidden, false);
});

test('MCP edits retire stale results for just the changed card and preserve saved runtime status', async t => {
  const pending = [];
  const f = setup(t, {handler(method) {
    if (method === 'mcp.settings.get') return {revision: 1, servers: [{
      id: 'saved', transport: 'http', enabled: true, url: 'https://saved.test/',
      status: 'ready', tools: [{name: 'saved_tool'}],
    }]};
    assert.equal(method, 'mcp.server.refresh');
    return new Promise((resolve, reject) => pending.push({resolve, reject}));
  }});
  await f.view.load();
  const [first] = f.view.draft();
  const second = f.view.addServer();
  const input = (row, value) => {
    const node = f.doc.getElementById(row.key + '-url');
    node.value = value; node.oninput();
    return node;
  };
  const result = name => ({ok: true, status: 'ready', tools: [{name}]});
  const host = f.doc.getElementById('mcp-servers');
  input(second, 'https://other.test/');
  const other = f.view.probeServer(second);
  input(first, 'https://first.test/');
  const stale = f.view.probeServer(first);
  input(first, 'https://new.test/');
  pending[0].resolve(result('other_tool'));
  pending[1].resolve(result('stale_tool'));
  assert.equal(await other, true);
  assert.equal(await stale, false);
  assert.match(host.textContent, /other_tool/);
  assert.doesNotMatch(host.textContent, /stale_tool/);
  assert.match(host.textContent, /已保存配置：已连接/);
  const lateFailure = f.view.probeServer(first);
  input(first, 'https://another.test/');
  const fresh = f.view.probeServer(first);
  pending[2].reject(new Error('stale failure'));
  assert.equal(await lateFailure, false);
  pending[3].resolve(result('fresh_tool'));
  assert.equal(await fresh, true);
  assert.match(host.textContent, /fresh_tool/);
  assert.match(host.textContent, /saved_tool/);
  const url = input(first, 'https://after.test/');
  assert.equal(url, f.doc.getElementById(first.key + '-url'), 'typing must not replace the focused input');
  assert.doesNotMatch(host.textContent, /fresh_tool|stale failure/);
  assert.equal(first.probe, null);
  assert.match(host.textContent, /other_tool/);
  assert.match(host.textContent, /saved_tool/);
});

test('MCP saving an unrelated edit preserves millisecond timeout values', async t => {
  const servers = [1250, 1001, 30000].map((timeout_ms, i) => ({
    id: 'service' + i, enabled: true, transport: 'http', url: 'https://example.test/', timeout_ms,
  }));
  const f = setup(t, {handler: () => ({revision: 1, servers})});
  await f.view.load();
  const [first] = f.view.draft();
  const timeout = f.doc.getElementById(first.key + '-timeout');
  assert.equal(timeout.value, '1.25');
  assert.equal(timeout.step, '0.001');
  const url = f.doc.getElementById(first.key + '-url');
  url.value = 'https://changed.test/'; url.oninput();
  assert.equal(await f.view.save(), true);
  assert.deepEqual(f.calls.at(-1).params.servers.map(s => s.timeout_ms), [1250, 1001, undefined]);
});

for (const value of ['LANGUAGE=zh', 'LANGUAGE=zh\nSTYLE=short', ' prefix ']) {
  test('MCP timeout edit preserves arguments and environment ' + JSON.stringify(value), async t => {
    const initial = {id:'notes', transport:'stdio', enabled:false, command:'notes-server',
      args:['--prefix', '', '--format', 'short'], env:{OPTIONS:value}, timeout_ms:30000};
    const f = setup(t, {handler: () => ({revision:1, servers:[initial]})});
    assert.equal(await f.view.load(), true);
    const [row] = f.view.draft();
    const input = f.doc.getElementById(row.key + '-timeout');
    input.value = '45';
    input.oninput();
    assert.equal(await f.view.save(), true);
    const saved = f.calls.at(-1).params.servers[0];
    assert.equal(saved.timeout_ms, 45000);
    assert.deepEqual(saved.args, initial.args);
    assert.deepEqual(saved.env, initial.env);
  });
}

test('MCP multiline values stay editable without silently splitting variables', async t => {
  const server = {id:'notes',transport:'stdio',command:'notes-server',env:{OPTIONS:'x\ny'}};
  const f = setup(t, {handler: () => ({revision:1, servers:[server]})});
  await f.view.load();
  const env = f.doc.getElementById(f.view.draft()[0].key + '-env');
  env.value = 'invalid';
  env.oninput();
  assert.equal(await f.view.save(), false);
  assert.equal(f.calls.length, 1);
  env.value = JSON.stringify({OPTIONS:'a\nb=c',OTHER:'1'});
  env.oninput();
  assert.equal(await f.view.save(), true);
  assert.deepEqual(f.calls.at(-1).params.servers[0].env, {OPTIONS:'a\nb=c',OTHER:'1'});
});

test('MCP display names are independent of service IDs, probes and upstream server names', async t => {
  const limits = {max_display_name_chars:80};
  let server = {id:'devbox', transport:'http', url:'https://example.test/mcp', server_name:'upstream'};
  const f = setup(t, {workbench:true, handler: async (method, params) => {
    if (method === 'workbench.mcp.server.refresh') return {ok:true, server};
    if (method === 'workbench.mcp.settings.save') server = {...server,...params.servers[0]};
    return {revision:1, limits, servers:[server]};
  }});
  await f.view.load();
  const row = () => f.view.draft()[0];
  const name = () => f.doc.getElementById(row().key + '-display-name');
  const edit = value => { name().value = value; name().oninput(); };
  assert.equal(name().placeholder, 'devbox');
  edit(' 项目文档 ');
  assert.equal(f.view.isDirty(), true);
  assert.equal(await f.view.probeServer(row()), true);
  assert.deepEqual(f.calls.at(-1).params, {server_id:'devbox'});
  assert.equal(await f.view.save(), true);
  assert.equal(server.display_name, '项目文档');
  assert.equal(server.id, 'devbox');
  assert.equal(server.server_name, 'upstream');
  await f.view.load();
  assert.equal(name().value, '项目文档');
  edit('名'.repeat(81));
  assert.equal(await f.view.save(), false);
  edit('');
  assert.equal(await f.view.save(), true);
  assert.equal(server.display_name, '');
  assert.equal(name().placeholder, 'devbox');
  assert.equal(f.view.isDirty(), false);
});

test('toolTitle formats mcp__<server>__<tool> cleanly', () => {
  assert.equal(toolTitle({function: {name: 'mcp__devbox__run_make'}}), 'MCP（devbox）：run_make');
  assert.equal(toolTitle({function: {name: 'mcp__ohos__list_devices'}}), 'MCP（ohos）：list_devices');
});

import fs from 'node:fs';
import {createSettingsView} from '../../static/views/settings.mjs';

test('index.html contains #settings-tab-mcp, #settings-panel-mcp and required MCP panel nodes', () => {
  const html = fs.readFileSync(new URL('../../static/index.html', import.meta.url), 'utf8');
  for (const id of ['settings-tab-mcp', 'settings-panel-mcp', 'mcp-add-btn', 'mcp-warning', 'mcp-empty', 'mcp-servers']) {
    assert.match(html, new RegExp(`id="${id}"`), `index.html must contain id="${id}"`);
  }
});

test('settings.mjs activates mcp tab via lazy import without touching harness, and clear-token checkbox stays synced', async t => {
  const doc = makeDoc();
  const extraIds = [
    'settings-dialog', 'settings-btn', 'settings-tabs', 'settings-title', 'settings-status',
    'settings-dirty', 'settings-discard', 'settings-cancel', 'settings-reload', 'settings-reset',
    'settings-save', 'settings-close', 'settings-collapse-all', 'settings-no-workspace',
    'settings-nav-host', 'settings-source', 'settings-providers', 'settings-provider-rail',
    'settings-tab-mcp', 'settings-panel-mcp', 'settings-tab-provider', 'settings-panel-provider',
  ];
  for (const id of extraIds) {
    const tag = id.includes('dialog') ? 'dialog' : id.includes('tab-') || id.includes('btn') || id.endsWith('-save') || id.endsWith('-reset') || id.endsWith('-reload') || id.endsWith('-cancel') || id.endsWith('-discard') || id.endsWith('-close') ? 'button' : 'div';
    const node = doc.createElement(tag);
    node.id = id;
    if (tag === 'dialog') {
      node.open = false;
      node.showModal = () => { node.open = true; node.hidden = false; };
      node.close = () => { node.open = false; node.hidden = true; };
    }
    doc.nodes.set(id, node);
  }
  doc.querySelectorAll = () => [];
  const prevDoc = globalThis.document;
  globalThis.document = doc;
  t.after(() => {
    if (prevDoc === undefined) delete globalThis.document;
    else globalThis.document = prevDoc;
  });

  const state = createState();
  state.authenticated = true;
  for (const cap of [...MCP_CAPABILITIES, MCP_REFRESH_CAPABILITY]) state.capabilities.add(cap);
  const rpcCalls = [];
  const rpc = {
    call: async (method, params) => {
      rpcCalls.push({method, params});
      if (method === 'mcp.settings.get') {
        return {
          source: 'settings',
          revision: 1,
          warning: null,
          servers: [{
            id: 'devbox',
            transport: 'http',
            enabled: true,
            url: 'http://127.0.0.1:8080/mcp',
            headers: {},
            bearer_token_env: null,
            bearer_token_source: 'file',
            has_bearer_token: true,
            timeout_ms: 30000,
            status: 'ready',
            last_error: null,
            tool_count: 0,
            tools: [],
          }],
        };
      }
      throw new Error('unexpected rpc ' + method);
    },
  };

  const settings = createSettingsView(state, {rpc});
  await settings.open('mcp');
  assert.equal(settings.activeTab(), 'mcp');
  assert.equal(doc.getElementById('settings-panel-mcp').hidden, false);
  assert.equal(rpcCalls.some(c => c.method === 'mcp.settings.get'), true);
  assert.equal(settings.mcpDraft().length, 1);

  // Verify Fix #10: typing a token unchecks the "clear saved token" checkbox in DOM
  const row = settings.mcpDraft()[0];
  const host = doc.getElementById('mcp-servers');
  const clearBox = descendants(host).find(n => n.tagName === 'INPUT' && n.type === 'checkbox' && n.getAttribute('role') !== 'switch');
  assert.ok(clearBox, 'clear saved token checkbox should exist');
  clearBox.checked = true;
  clearBox.onchange();
  assert.equal(row.clearBearerToken, true);

  const tokenInput = doc.getElementById(`${row.key}-token`);
  tokenInput.value = 'new-tok';
  tokenInput.oninput();
  assert.equal(row.clearBearerToken, false);
  assert.equal(clearBox.checked, false);

  tokenInput.value = '';
  tokenInput.oninput();
  assert.equal(row.clearBearerToken, false);
  assert.equal(clearBox.checked, false);
});

import {validateHarness} from '../../static/views/harness-settings.mjs';

test('card controls are enabled after load/save/reset, non-401 errors stay out of chat-status, and stdio toggle clears pending token', async t => {
  const onErrors = [];
  const doc = makeDoc();
  const prevDoc = globalThis.document;
  globalThis.document = doc;
  t.after(() => {
    if (prevDoc === undefined) delete globalThis.document;
    else globalThis.document = prevDoc;
  });

  const state = createState();
  state.authenticated = true;
  for (const cap of [...MCP_CAPABILITIES, MCP_REFRESH_CAPABILITY]) state.capabilities.add(cap);
  let failMode = null;
  const rpc = {
    call: async (method, params) => {
      if (failMode === '500') {
        const err = new Error('boom');
        err.status = 500;
        throw err;
      }
      if (failMode === '401') {
        const err = new Error('unauth');
        err.status = 401;
        throw err;
      }
      if (method === 'mcp.settings.get') {
        return {
          source: 'settings',
          revision: 1,
          warning: null,
          servers: [{
            id: 'box',
            transport: 'http',
            enabled: true,
            url: 'http://127.0.0.1:8080/mcp',
            headers: {},
            bearer_token_env: null,
            bearer_token_source: 'none',
            has_bearer_token: false,
            timeout_ms: 30000,
            status: 'ready',
            last_error: null,
            tool_count: 0,
            tools: [],
          }],
        };
      }
      if (method === 'mcp.settings.save') {
        return {source: 'settings', revision: 2, warning: null, servers: params.servers.map(s => ({...s, status: 'ready', tools: [], tool_count: 0}))};
      }
      throw new Error('unexpected ' + method);
    },
  };

  const view = createMcpSettingsView(state, {
    rpc,
    onError: (err, target) => onErrors.push({status: err?.status, target}),
  });
  assert.equal(await view.load(), true);

  // B1: Every control inside #mcp-servers MUST be re-enabled (disabled === false) after load!
  const host = doc.getElementById('mcp-servers');
  const controls = descendants(host).filter(n => ['INPUT', 'SELECT', 'TEXTAREA', 'BUTTON'].includes(n.tagName));
  assert.ok(controls.length >= 6);
  for (const ctrl of controls) {
    assert.equal(ctrl.disabled, false, `control ${ctrl.tagName}#${ctrl.id} must not stay frozen disabled after load`);
  }

  // B4: Typing a bearer token on HTTP then switching to stdio clears pending token & phantom dirty
  const row = view.draft()[0];
  const tokInput = doc.getElementById(`${row.key}-token`);
  tokInput.value = 'temp-secret';
  tokInput.oninput();
  assert.equal(view.isDirty(), true);
  const trSelect = doc.getElementById(`${row.key}-transport`);
  trSelect.value = 'stdio';
  trSelect.onchange();
  trSelect.value = 'http';
  trSelect.onchange();
  assert.equal(view.isDirty(), false, 'switching http->stdio->http must not retain cleared pending token');

  // B2: Non-401 error does NOT invoke onError (no #chat-status pollution); 401 invokes onError with settings-status
  failMode = '500';
  assert.equal(await view.load(), false);
  assert.equal(onErrors.length, 0);
  failMode = '401';
  assert.equal(await view.probeServer(view.draft()[0]), false);
  assert.deepEqual(onErrors, [{status: 401, target: 'settings-status'}]);
});

test('harness-settings validateHarness accepts builtin:office in runtime.skills.disabled', () => {
  const draft = {
    runtime: {
      reminders: {},
      context_budget_tokens: '',
      cumulative: {supported: false, max_requests: '', max_tokens: '', pricesText: '[]'},
      empty_reply_limit: '3',
      model_retry_limit: '2',
      approval_timeout_seconds: '300',
      context_policy: {supported: false, scenario: 'off', explain_read_scope: true, inspection_reasoning_bytes: ''},
      compaction: {enabled: true, l1_enabled: true, l2_enabled: false, l1_keep_recent_messages: '8', l1_min_result_bytes: '2048', l1_preview_bytes: '2048', l1_head_ratio_pct: '75', l1_max_transforms: '64', l1_min_savings_bytes: '1024'},
      skills: {supported: true, extra: [], disabledText: 'builtin:office\nproject:demo'},
    },
    prompts: {global: {mode: 'inherit', text: ''}, workspace: {mode: 'inherit', text: ''}},
    tools: {timeout_ms: '30000', preview_bytes: '16384', max_output_bytes: '1048576', max_file_bytes: '8388608', executors: []},
  };
  const schema = {
    fields: {
      'runtime.context_budget_tokens': {type: 'integer', min: 1, max: 16777216, nullable: true},
      'runtime.empty_reply_limit': {type: 'integer', min: 1, max: 100},
      'runtime.model_retry_limit': {type: 'integer', min: 0, max: 10},
      'runtime.approval_timeout_seconds': {type: 'integer', min: 1, max: 2592000},
      'runtime.compaction.l1_keep_recent_messages': {type: 'integer', min: 2, max: 64},
      'runtime.compaction.l1_min_result_bytes': {type: 'integer', min: 512, max: 16777216},
      'runtime.compaction.l1_preview_bytes': {type: 'integer', min: 256, max: 65536},
      'runtime.compaction.l1_head_ratio_pct': {type: 'integer', min: 50, max: 90},
      'runtime.compaction.l1_max_transforms': {type: 'integer', min: 1, max: 64},
      'runtime.compaction.l1_min_savings_bytes': {type: 'integer', min: 1, max: 1048576},
      'runtime.skills.extra_dirs': {type: 'object', max_items: 8},
      'runtime.skills.disabled': {type: 'array', max_items: 256},
      'prompts.global': {type: ['string', 'null'], max_bytes: 131072},
      'prompts.workspace': {type: ['string', 'null'], max_bytes: 131072},
      'tools.timeout_ms': {type: 'integer', min: 1, max: 300000},
      'tools.preview_bytes': {type: 'integer', min: 1, max: 16777216},
      'tools.max_output_bytes': {type: 'integer', min: 1, max: 16777216},
      'tools.max_file_bytes': {type: 'integer', min: 1, max: 67108864},
      'tools.executors': {type: 'object', max_entries: 64},
    },
  };
  assert.deepEqual(validateHarness(draft, {schema}), []);
});
