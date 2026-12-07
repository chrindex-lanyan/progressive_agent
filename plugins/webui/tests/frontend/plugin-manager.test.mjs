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
    cache: {type: 'boolean', title: '缓存', default: true},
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

  // Open detail & save schema-driven config with secret, plus verify inline ? help toggle.
  assert.equal(await view.openDetail('demo'), true);
  const formNodes = descendants(doc.getElementById('pm-config-form'));
  const helpBtn = formNodes.find(n => n.getAttribute?.('aria-controls') === 'pm-cfg-api_key-help');
  const helpNote = formNodes.find(n => n.id === 'pm-cfg-api_key-help');
  assert.ok(helpBtn && helpNote && helpNote.hidden === true);
  helpBtn.dispatch('click');
  assert.equal(helpNote.hidden, false);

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
