import test from 'node:test';
import assert from 'node:assert/strict';
import {Node, descendants} from './fake-dom.mjs';
import {createState, PLUGIN_REGISTRY_CAPABILITIES, pluginRegistrySupported} from '../../static/state.mjs';
import {collectSchemaFormValues, createPluginManagerView} from '../../static/views/plugin-manager.mjs';

function makeDoc() {
  const nodes = new Map();
  const ids = [
    'settings-plugin-manager', 'pm-refresh-btn', 'pm-install-toggle-btn', 'pm-restart-banner',
    'pm-warnings', 'pm-status', 'pm-install-panel', 'pm-install-path', 'pm-inspect-btn',
    'pm-inspect-preview', 'pm-bundled-section', 'pm-bundled-list', 'pm-list', 'pm-detail',
    'pm-detail-title', 'pm-detail-close-btn', 'pm-detail-meta', 'pm-config-form', 'pm-config-status',
    'pm-reload-all-btn', 'pm-logs-details', 'pm-logs-meta', 'pm-logs-refresh-btn', 'pm-logs-output',
    'settings-ingress-legacy-details', 'settings-ingress-readonly-details',
  ];
  const make = tag => {
    const n = new Node(tag);
    n.focus = () => {};
    return n;
  };
  for (const id of ids) {
    const n = make(id.includes('details') ? 'details' : id.includes('btn') ? 'button' : id.includes('path') ? 'input' : 'div');
    n.id = id;
    nodes.set(id, n);
  }
  return {
    getElementById: id => nodes.get(id) ?? null,
    createElement: make,
    nodes,
  };
}

function setup({workbench = false, handler, confirm = () => true} = {}) {
  const state = createState();
  state.authenticated = true;
  state.workbench = workbench;
  for (const cap of PLUGIN_REGISTRY_CAPABILITIES) {
    if (workbench) state.hostCapabilities.add('workbench.' + cap);
    else state.capabilities.add(cap);
  }
  const calls = [];
  const rpc = {
    call: async (method, params) => { calls.push({scope: 'scoped', method, params}); return handler(method, params); },
    host: async (method, params) => { calls.push({scope: 'host', method, params}); return handler(method, params); },
  };
  const doc = makeDoc();
  const view = createPluginManagerView(state, {rpc, document: doc, confirm});
  return {state, calls, doc, view};
}

const WEBUI = {
  id: 'webui', name: 'webui', title: 'WebUI 接入插件', version: '0.1.0', kind: 'ingress',
  origin: 'builtin', installed: true, enabled: true, protected: true, runtime_state: 'running',
  restart_required: false, command: 'webui', args_count: 0, env_allowlist: [], capabilities: ['http.webui'],
  config_managed_by: 'ingress.settings',
};

const DEMO_SCHEMA = {
  type: 'object',
  required: ['endpoint'],
  properties: {
    endpoint: {type: 'string', title: '地址', default: 'https://example.test'},
    retries: {type: 'integer', title: '重试', minimum: 0, maximum: 5, default: 2},
    cache: {type: 'boolean', title: '缓存', default: true, description: '保留最近一次结果。'},
    mode: {type: 'string', title: '模式', enum: ['fast', 'safe'], default: 'fast'},
    tags: {type: 'array', title: '标签', items: {type: 'string'}},
    api_key: {type: 'string', title: '密钥', description: '用于鉴权', secret: true},
  },
};

test('falls back to legacy ingress accordion when Core lacks plugin.list', () => {
  const state = createState();
  state.authenticated = true;
  assert.equal(pluginRegistrySupported(state), false);
  const doc = makeDoc();
  const view = createPluginManagerView(state, {rpc: {call: async () => { throw new Error('unexpected'); }}, document: doc});
  view.render();
  assert.equal(doc.getElementById('settings-plugin-manager').hidden, true);
  assert.equal(doc.getElementById('settings-ingress-legacy-details').open, true);
});

test('bundled preset plugins show built-in origin while retaining user controls', async () => {
  const preset = {
    id: 'ssh', name: 'ssh', title: 'SSH 远程工作区插件', version: '0.1.0', kind: 'workspace',
    description: '提供 SSH 远程 Linux 工作区后端。', origin: 'preset', installed: true,
    enabled: true, protected: false, lifecycle: 'daemon', runtime_state: 'running',
    restart_required: false, command: 'pa-workspace-ssh', args: [], env_allowlist: ['PATH'], capabilities: [],
  };
  const local = {
    id: 'demo', name: 'demo', title: 'Demo', version: '1.0.0', kind: 'tool', origin: 'local',
    installed: true, enabled: true, protected: false, lifecycle: 'oneshot', runtime_state: 'ready',
    restart_required: false, command: 'python3', args: ['run.py'], env_allowlist: ['PATH'], capabilities: [],
  };
  const {doc, view} = setup({
    handler: async (method, params) => {
      if (method === 'plugin.list') {
        return {revision: 1, plugins: [WEBUI, preset, local], bundled: [], warnings: [], restart_required: false};
      }
      if (method === 'plugin.config.get') {
        return {id: params.id, revision: 0, schema: null, values: {}, defaults: {}, configured_secrets: []};
      }
      throw new Error('unexpected ' + method);
    },
  });
  await view.load();
  const cards = descendants(doc.getElementById('pm-list'));
  const presetCard = cards.find(node => node.dataset?.pluginId === 'ssh');
  const localCard = cards.find(node => node.dataset?.pluginId === 'demo');
  assert.ok(presetCard && localCard);
  assert.ok(descendants(presetCard).some(node => node.className?.includes('pm-badge-builtin') && node.textContent === '内置'));
  assert.ok(!descendants(localCard).some(node => node.className?.includes('pm-badge-builtin')));
  const presetToggle = descendants(presetCard).find(node => node.dataset?.pluginToggle === 'ssh');
  assert.equal(presetToggle.disabled, false);
  assert.equal(presetToggle.checked, true);
  assert.equal(await view.openDetail('ssh'), true);
  const meta = descendants(doc.getElementById('pm-detail-meta'));
  assert.ok(meta.some(node => node.textContent === '来源'));
  assert.ok(meta.some(node => node.textContent === '内置预置'));
  assert.ok(!meta.some(node => node.textContent === '本地目录'));
});

test('loads list in workbench host mode, protects webui, installs via inspect, toggles, configures and uninstalls', async () => {
  let rev = 0;
  let installed = [];
  let cfgRev = 0;
  let savedCfg = {endpoint: 'https://example.test', retries: 2, cache: true, mode: 'fast'};
  let secrets = [];

  const {calls, doc, view} = setup({
    workbench: true,
    handler: async (method, params) => {
      if (method === 'workbench.plugin.list') {
        return {
          revision: rev,
          plugins: [WEBUI, ...installed],
          bundled: installed.length ? [] : [{id: 'demo', name: 'demo', title: 'Demo', version: '1.0.0', kind: 'tool', source_dir: '/opt/demo'}],
          warnings: [],
          restart_required: rev > 0,
        };
      }
      if (method === 'workbench.plugin.inspect') {
        return {
          manifest: {id: 'demo', name: 'demo', title: 'Demo', version: '1.0.0', kind: 'tool', command: 'python3', args: ['run.py'], capabilities: ['demo.run'], config_schema: DEMO_SCHEMA},
          manifest_digest: 'abcdef0123456789ffff',
          source_dir: params.path,
          already_installed: false,
          protected_conflict: false,
          can_install: true,
          can_update: false,
          warnings: [],
        };
      }
      if (method === 'workbench.plugin.install') {
        rev++;
        const row = {id: 'demo', name: 'demo', title: 'Demo', version: '1.0.0', kind: 'tool', origin: 'local', installed: true, enabled: true, protected: false, runtime_state: 'stopped', restart_required: true, source_path: params.path, manifest_digest: 'abcdef0123456789ffff', command: 'python3', args: ['run.py'], env_allowlist: ['PATH'], capabilities: ['demo.run'], config_schema: DEMO_SCHEMA};
        installed = [row];
        return {revision: rev, plugin: row, restart_required: true};
      }
      if (method === 'workbench.plugin.disable') {
        rev++;
        installed[0] = {...installed[0], enabled: false, restart_required: true};
        return {revision: rev, changed: true, plugin: installed[0], restart_required: true};
      }
      if (method === 'workbench.plugin.update') {
        rev++;
        installed[0] = {...installed[0], version: '1.1.0', restart_required: true};
        return {revision: rev, changed: true, plugin: installed[0], config_warnings: [], restart_required: true};
      }
      if (method === 'workbench.plugin.config.get') {
        return {id: 'demo', revision: cfgRev, schema: DEMO_SCHEMA, values: {...savedCfg, api_key: null}, defaults: {retries: 2}, configured_secrets: secrets};
      }
      if (method === 'workbench.plugin.config.set') {
        cfgRev++;
        savedCfg = {...params.values};
        if (params.values.api_key) secrets = ['api_key'];
        if (params.clear_secrets?.includes('api_key')) secrets = [];
        return {id: 'demo', revision: cfgRev, schema: DEMO_SCHEMA, values: {...savedCfg, api_key: null}, defaults: {retries: 2}, configured_secrets: secrets, restart_required: true};
      }
      if (method === 'workbench.plugin.uninstall') {
        rev++;
        installed = [];
        return {revision: rev, removed_id: params.id, restart_required: true};
      }
      throw new Error('unhandled ' + method);
    },
  });

  assert.equal(await view.load(), true);
  assert.equal(calls[0].scope, 'host');
  assert.equal(calls[0].method, 'workbench.plugin.list');

  // Protected webui switch is disabled and has no uninstall button.
  const listNodes = descendants(doc.getElementById('pm-list'));
  const webuiToggle = listNodes.find(n => n.dataset?.pluginToggle === 'webui');
  assert.ok(webuiToggle && webuiToggle.disabled === true);
  assert.equal(listNodes.find(n => n.dataset?.pluginUninstall === 'webui'), undefined);

  // Inspect & confirm install.
  assert.equal(await view.inspectPath('/opt/demo'), true);
  const confirmBtn = descendants(doc.getElementById('pm-inspect-preview')).find(n => n.id === 'pm-install-confirm-btn');
  assert.ok(confirmBtn);
  await confirmBtn.onclick();
  assert.equal(doc.getElementById('pm-restart-banner').hidden, false);

  // Toggle disable & update.
  const demoToggle = descendants(doc.getElementById('pm-list')).find(n => n.dataset?.pluginToggle === 'demo');
  assert.ok(demoToggle && demoToggle.disabled === false);
  demoToggle.checked = false;
  await demoToggle.onchange();
  assert.equal(installed[0].enabled, false);

  const updBtn = descendants(doc.getElementById('pm-list')).find(n => n.dataset?.pluginUpdate === 'demo');
  await updBtn.onclick();
  assert.equal(installed[0].version, '1.1.0');

  // Open detail & save schema-driven config with secret, plus verify inline ? help control.
  assert.equal(await view.openDetail('demo'), true);
  const formNodes = descendants(doc.getElementById('pm-config-form'));
  const helpBtn = formNodes.find(n => n.getAttribute?.('aria-controls') === 'pm-cfg-api_key-help');
  const helpNote = formNodes.find(n => n.id === 'pm-cfg-api_key-help');
  assert.ok(helpBtn && helpNote && helpNote.hidden === true);
  assert.equal(helpBtn.type, 'button');
  assert.equal(helpBtn.getAttribute('data-field-help'), '');
  assert.equal(helpBtn.getAttribute('aria-expanded'), 'false');
  assert.equal(helpNote.getAttribute('role'), 'note');
  assert.equal(helpNote.textContent, '用于鉴权');
  const booleanHelpBtn = formNodes.find(n => n.getAttribute?.('aria-controls') === 'pm-cfg-cache-help');
  const booleanHelpNote = formNodes.find(n => n.id === 'pm-cfg-cache-help');
  assert.ok(booleanHelpBtn && booleanHelpNote && booleanHelpNote.hidden === true);
  assert.equal(booleanHelpBtn.getAttribute('data-field-help'), '');
  assert.equal(booleanHelpNote.textContent, '保留最近一次结果。');
  assert.equal(formNodes.some(n => n.tagName === 'P' && n.textContent === '保留最近一次结果。'), false);

  formNodes.find(n => n.id === 'pm-cfg-retries').value = '4';
  formNodes.find(n => n.id === 'pm-cfg-api_key').value = 'sk-secret';
  assert.equal(await view.saveConfig('demo'), true);
  assert.equal(savedCfg.retries, 4);
  assert.deepEqual(secrets, ['api_key']);

  // Uninstall removes card.
  const rmBtn = descendants(doc.getElementById('pm-list')).find(n => n.dataset?.pluginUninstall === 'demo');
  await rmBtn.onclick();
  assert.equal(installed.length, 0);
});

test('collectSchemaFormValues rejects non-integer floats and enforces numeric bounds', () => {
  const controls = new Map([
    ['endpoint', {value: 'https://ok.test'}],
    ['retries', {value: '1.5'}],
    ['cache', {checked: true}],
    ['mode', {value: 'fast'}],
    ['tags', {value: 'alpha\nbeta'}],
    ['api_key', {value: ''}],
  ]);
  const badFloat = collectSchemaFormValues(DEMO_SCHEMA, controls, new Map());
  assert.match(badFloat.error, /整数/);
  controls.get('retries').value = '99';
  const badMax = collectSchemaFormValues(DEMO_SCHEMA, controls, new Map());
  assert.match(badMax.error, /不能大于 5/);
  controls.get('retries').value = '3';
  const ok = collectSchemaFormValues(DEMO_SCHEMA, controls, new Map());
  assert.equal(ok.error, undefined);
  assert.deepEqual(ok.values, {endpoint: 'https://ok.test', retries: 3, cache: true, mode: 'fast', tags: ['alpha', 'beta']});
});

test('daemon lifecycle controls start, stop, reload, fetch logs, and oneshot hides daemon buttons', async () => {
  let daemon = {
    id: 'svc', name: 'svc', title: 'Service', version: '1.0.0', kind: 'tool', lifecycle: 'daemon',
    origin: 'local', installed: true, enabled: true, protected: false, runtime_state: 'stopped',
    pid: null, generation: 0, restart_attempt: 0, restart_required: false, command: 'python3',
    args: ['run.py'], env_allowlist: ['PATH'], capabilities: [],
  };
  const oneshot = {
    id: 'pdf', name: 'pdf', title: 'PDF', version: '0.1.0', kind: 'preview', lifecycle: 'oneshot',
    origin: 'local', installed: true, enabled: true, protected: false, runtime_state: 'ready',
    restart_required: false, command: 'python3', args: ['run.py'], env_allowlist: ['PATH'], capabilities: [],
  };
  const seen = [];
  const {doc, view} = setup({
    workbench: false,
    handler: async (method, params) => {
      seen.push([method, params]);
      if (method === 'plugin.list') return {revision: 1, plugins: [WEBUI, daemon, oneshot], bundled: [], warnings: [], restart_required: false};
      if (method === 'plugin.start') {
        daemon = {...daemon, runtime_state: 'running', pid: 4242, generation: 1};
        return {started: true, already_running: false, plugin: daemon};
      }
      if (method === 'plugin.reload' && params.id === 'svc') {
        daemon = {...daemon, runtime_state: 'running', pid: 4343, generation: 2};
        return {id: 'svc', action: 'restarted', error: null, plugin: daemon, restart_required: false};
      }
      if (method === 'plugin.stop') {
        daemon = {...daemon, runtime_state: 'stopped', pid: null};
        return {stopped: true, plugin: daemon};
      }
      if (method === 'plugin.config.get') {
        return {id: params.id, revision: 0, schema: null, values: {}, defaults: {}, configured_secrets: []};
      }
      if (method === 'plugin.logs') {
        return {id: 'svc', dropped: 2, entries: [{seq: 1, stream: 'stdout', at: '2026-12-08T00:00:00Z', text: 'hello', truncated: false}]};
      }
      if (method === 'plugin.reload' && !params.id) {
        return {results: [{id: 'svc', action: 'unchanged', error: null}], plugins: [WEBUI, daemon, oneshot], revision: 1, restart_required: false};
      }
      throw new Error('unexpected ' + method);
    },
  });

  await view.load();
  const findBtn = (attr, val) => descendants(doc.getElementById('pm-list')).find(n => n.dataset?.[attr] === val);
  assert.ok(findBtn('pluginStart', 'svc'));
  assert.equal(findBtn('pluginStart', 'pdf'), undefined, 'oneshot hides start button');
  assert.equal(findBtn('pluginStop', 'pdf'), undefined, 'oneshot hides stop button');

  await findBtn('pluginStart', 'svc').onclick();
  assert.equal(daemon.pid, 4242);
  assert.ok(findBtn('pluginStop', 'svc'));
  await findBtn('pluginRestart', 'svc').onclick();
  assert.equal(daemon.generation, 2);

  await view.openDetail('svc');
  assert.equal(doc.getElementById('pm-logs-details').hidden, false);
  await view.loadLogs('svc');
  assert.match(doc.getElementById('pm-logs-output').textContent, /\[OUT\].*hello/);
  assert.match(doc.getElementById('pm-logs-meta').textContent, /已丢弃更早 2 行/);

  await findBtn('pluginStop', 'svc').onclick();
  assert.equal(daemon.runtime_state, 'stopped');

  await doc.getElementById('pm-reload-all-btn').onclick();
  assert.ok(seen.some(([m, p]) => m === 'plugin.reload' && p.force === false && !p.id));
});
