import test from 'node:test';
import {browserDependency, notifyBrowserDependency} from '../../static/browser-dependency.mjs';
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
  assert.equal(doc.getElementById('pm-status').textContent, '');
  const cards = descendants(doc.getElementById('pm-list'));
  const presetCard = cards.find(node => node.dataset?.pluginId === 'ssh');
  const localCard = cards.find(node => node.dataset?.pluginId === 'demo');
  assert.ok(presetCard && localCard);
  assert.doesNotMatch(presetCard.textContent, /版本与管理/);
  assert.ok(descendants(presetCard).some(node => node.className === 'pm-version'));
  assert.equal(descendants(presetCard).some(node => node.dataset?.pluginUninstall), false);
  const presetToggle = descendants(presetCard).find(node => node.dataset?.pluginToggle === 'ssh');
  assert.equal(presetToggle.disabled, false);
  assert.equal(presetToggle.checked, true);
  assert.equal(await view.openDetail('ssh'), true);
  const selected = descendants(doc.getElementById('pm-list')).find(node => node.dataset?.pluginId === 'ssh');
  assert.ok(selected.contains(doc.getElementById('pm-detail')));
  assert.ok(descendants(selected).some(node => node.dataset?.pluginUninstall === 'ssh'));
  const meta = descendants(doc.getElementById('pm-detail-meta'));
  assert.ok(meta.some(node => node.textContent === '来源'));
  assert.ok(meta.some(node => node.textContent === '内置预置'));
  assert.ok(!meta.some(node => node.textContent === '本地目录'));
  assert.equal(await view.openDetail('demo'), true);
  assert.match(doc.getElementById('pm-detail-meta').textContent, /本地目录/);
  doc.getElementById('pm-detail-close-btn').onclick();
  assert.equal(doc.getElementById('pm-detail').hidden, true);
  assert.equal(descendants(doc.getElementById('pm-list')).some(node => node.dataset?.pluginUninstall), false);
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

test('workbench manages on-demand tools per workspace without exposing host process controls', async () => {
  const browser = {
    id:'browser', name:'browser', kind:'tool', lifecycle:'daemon', autostart:false, enabled:true,
    runtime_state:'stopped', generation:3, last_error:'host-only', origin:'preset', version:'1.0',
  };
  const running = {...browser, id:'another', runtime_state:'running', pid:4212};
  const managed = {...running, id:'host', autostart:true};
  const {doc, view, calls} = setup({workbench:true, handler:async (method, params) => {
    if (method === 'workbench.plugin.list') return {revision:1, plugins:[browser,running,managed]};
    if (method === 'workbench.plugin.config.get') {
      return {id:params.id,revision:1,schema:{type:'object',properties:{headless:{type:'boolean'}}},values:{headless:false}};
    }
    if (method === 'workbench.plugin.disable') return {plugin:{...browser,enabled:false},revision:2};
    throw Error('unexpected ' + method);
  }});
  assert.equal(await view.load(),true);
  const find = (key,id) => descendants(doc.getElementById('pm-list')).find(n=>n.dataset?.[key]===id);
  await view.openDetail('browser');
  assert.equal(find('pluginStart','browser'),undefined);
  await view.openDetail('host');
  assert.ok(find('pluginStop','host'));
  assert.ok(find('pluginRestart','host'));
  assert.equal(doc.getElementById('pm-reload-all-btn').textContent,'重载宿主插件');
  assert.match(find('pluginId','browser').textContent,/已启用/);
  assert.doesNotMatch(find('pluginId','browser').textContent,/未运行/);
  assert.equal(await view.openDetail('another'),true);
  assert.equal(find('pluginStop','another'),undefined);
  assert.equal(find('pluginRestart','another'),undefined);
  assert.equal(doc.getElementById('pm-logs-details').hidden,true);
  const meta = doc.getElementById('pm-detail-meta').textContent;
  assert.match(meta,/按工作区调用，首次使用时启动/);
  assert.doesNotMatch(meta,/4212|host-only|代际|运行中/);
  assert.match(doc.getElementById('pm-config-form').textContent,/headless/);
  const toggle = find('pluginToggle','browser');
  assert.equal(toggle.disabled,false);
  toggle.checked = false;
  assert.equal(await toggle.onchange(),true);
  assert.match(find('pluginId','browser').textContent,/已禁用/);
  assert.deepEqual(calls.map(c=>c.method),[
    'workbench.plugin.list',
    'workbench.plugin.config.get', 'workbench.plugin.config.get', 'workbench.plugin.config.get',
    'workbench.plugin.disable',
  ]);
});

test('daemon lifecycle controls start, stop, reload, fetch logs, and oneshot hides daemon buttons', async () => {
  let daemon = {
    id: 'svc', name: 'svc', title: 'Service', version: '1.0.0', kind: 'tool', lifecycle: 'daemon',
    origin: 'local', installed: true, enabled: true, protected: false, autostart: false, runtime_state: 'stopped',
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
  assert.equal(findBtn('pluginStart', 'svc'), undefined, 'life cycle controls stay in details');
  await view.openDetail('pdf');
  assert.equal(findBtn('pluginStart', 'pdf'), undefined, 'oneshot hides start button');
  assert.equal(findBtn('pluginStop', 'pdf'), undefined, 'oneshot hides stop button');

  await view.openDetail('svc');
  assert.ok(findBtn('pluginStart', 'svc'));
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
test('concurrent log loading does not deadlock busy operations or drop openDetail config, and failed save preserves edits', async () => {
  const daemon = {
    id: 'svc', name: 'svc', title: 'Daemon Service', version: '1.0.0', kind: 'tool',
    enabled: true, protected: false, origin: 'local', installed: true, restart_required: false,
    lifecycle: 'daemon', runtime_state: 'running', pid: 101, generation: 1,
  };
  let resolveConfigGet, resolveConfigSet;
  const {doc, view} = setup({
    workbench: false,
    handler: async (method) => {
      if (method === 'plugin.list') return {revision: 1, plugins: [WEBUI, daemon], bundled: [], warnings: [], restart_required: false};
      if (method === 'plugin.config.get') {
        return new Promise(resolve => { resolveConfigGet = resolve; });
      }
      if (method === 'plugin.logs') {
        return {id: 'svc', dropped: 0, entries: [{seq: 1, stream: 'stdout', at: '2026-12-18T00:00:00Z', text: 'ready', truncated: false}]};
      }
      if (method === 'plugin.config.set') {
        return new Promise((_, reject) => { resolveConfigSet = () => reject(new Error('save failed')); });
      }
      throw new Error('unexpected ' + method);
    },
  });

  await view.load();
  const detailPromise = view.openDetail('svc');
  // Opening logs while config.get is in flight must not cancel config.get.
  await view.loadLogs('svc');
  resolveConfigGet({
    id: 'svc',
    revision: 1,
    values: {endpoint: 'http://old'},
    defaults: {endpoint: 'http://default'},
    configured_secrets: [],
    schema: {type: 'object', properties: {endpoint: {type: 'string', title: 'Endpoint'}}},
  });
  assert.equal(await detailPromise, true);
  const input = descendants(doc.getElementById('pm-config-form')).find(n => n.id === 'pm-cfg-endpoint');
  assert.ok(input);
  assert.equal(input.value, 'http://old');

  // Edit value, start saving, load logs concurrently, then fail save:
  // busy must still clear (no deadlock) and unsaved user edit must remain intact.
  input.value = 'http://edited-by-user';
  const savePromise = view.saveConfig('svc');
  await view.loadLogs('svc');
  resolveConfigSet();
  assert.equal(await savePromise, false);
  const inputAfter = descendants(doc.getElementById('pm-config-form')).find(n => n.id === 'pm-cfg-endpoint');
  assert.equal(inputAfter, input, 'failed save must keep existing form controls intact');
  assert.equal(inputAfter.value, 'http://edited-by-user', 'unsaved edits must survive failed save');
  assert.equal(inputAfter.disabled, false, 'busy flag must clear even when loadLogs ran during saveConfig');
});

test('unsaved plugin fields survive a cancelled collapse or plugin switch',async()=>{
  let discard=false, confirmations=0;
  const plugin={id:'example',name:'example',kind:'tool',enabled:true};
  const {view,doc}=setup({confirm:()=>{confirmations++;return discard;},handler:async method=>{
    if(method==='plugin.list')return {plugins:[WEBUI,plugin]};
    if(method==='plugin.config.get')return {id:plugin.id,revision:1,values:{endpoint:'saved'},schema:{type:'object',properties:{endpoint:{type:'string'}}}};
    throw Error(method);
  }});
  await view.load();await view.openDetail('example');
  const input=()=>descendants(doc.getElementById('pm-config-form')).find(n=>n.id==='pm-cfg-endpoint');
  input().value='edited';
  const toggle=descendants(doc.getElementById('pm-list')).find(n=>n.dataset.pluginDetail==='example');
  toggle.onclick();
  assert.equal(doc.getElementById('pm-detail').hidden,false);
  assert.equal(await view.openDetail('webui'),false);
  assert.equal(input().value,'edited');
  assert.equal(view.isDirty(),true);
  input().value='saved';
  assert.equal(view.isDirty(),false);
  input().value='edited';
  discard=true;
  assert.equal(await view.openDetail('webui'),true);
  assert.equal(view.isDirty(),false);
  assert.equal(confirmations,3);
});

test('standard-protocol provider plugins delegate credentials to Model Providers while custom-protocol provider plugins keep their own schema form', async () => {
  let deepseek = {
    id: 'deepseek', name: 'deepseek', title: 'DeepSeek 预置插件', version: '0.2.5',
    kind: 'provider', lifecycle: 'oneshot', origin: 'preset', installed: true, enabled: true, protected: false,
    runtime_state: 'ready', restart_required: false, command: 'pa-provider-deepseek', args: [], env_allowlist: [],
    capabilities: ['provider.chat', 'web.search'], has_config_schema: false, config_managed_by: 'provider.settings',
    provides: {display_aware: false, tools: [], media_types: [], providers: [{id: 'deepseek', protocol: 'deep_seek'}]},
  };
  const customProto = {
    id: 'custom-proto', name: 'custom-proto', title: 'Custom Protocol Provider', version: '0.1.0',
    kind: 'provider', lifecycle: 'oneshot', origin: 'local', installed: true, enabled: true, protected: false,
    runtime_state: 'ready', restart_required: false, command: 'python3', args: ['run.py'], env_allowlist: ['PATH'],
    capabilities: ['provider.chat'], has_config_schema: true,
    provides: {display_aware: false, tools: [], media_types: [], providers: [{id: 'custom-gw', protocol: 'custom'}]},
  };
  const sample = {...deepseek,id:'python-deepseek',config_managed_by:undefined};
  let openedProviders = 0;
  const changedEvents = [];
  const doc = makeDoc();
  const state = {
    authenticated: true,
    capabilities: new Set(['plugin.list', 'plugin.enable', 'plugin.disable', 'plugin.config.get', 'plugin.config.set']),
    hostCapabilities: new Set(),
  };
  const rpc = {
    async call(method, params) {
      if (method === 'plugin.list') return {revision: 1, plugins: [WEBUI, deepseek, customProto, sample], bundled: [], warnings: [], restart_required: false};
      if (method === 'plugin.disable' && params.id === 'deepseek') {
        deepseek = {...deepseek, enabled: false, runtime_state: 'stopped'};
        return {revision: 2, plugin: deepseek, restart_required: true};
      }
      if (method === 'plugin.config.get' && params.id === sample.id) return {id:sample.id,values:{},schema:null};
      if (method === 'plugin.config.get' && params.id === 'custom-proto') {
        return {
          id: 'custom-proto', revision: 0, values: {}, defaults: {}, configured_secrets: [],
          schema: {type: 'object', properties: {custom_token: {type: 'string', title: '自定义令牌', secret: true}}},
        };
      }
      throw new Error('unexpected ' + method);
    },
  };
  const view = createPluginManagerView(state, {
    rpc, document: doc,
    onOpenProviderSettings: () => { openedProviders += 1; },
    onPluginsChanged: ids => changedEvents.push(ids),
  });

  await view.load();
  assert.deepEqual(changedEvents.at(-1), ['deepseek']);

  await view.openDetail(sample.id);
  const sampleForm = doc.getElementById('pm-config-form');
  assert.match(descendants(sampleForm).map(n => n.textContent).join(' '), /未接入模型调用/);
  assert.equal(descendants(sampleForm).some(n => n.textContent === '前往模型服务商'),false);

  // Standard-protocol provider plugin delegates endpoint & credentials to Provider Settings.
  await view.openDetail('deepseek');
  const dsForm = doc.getElementById('pm-config-form');
  assert.match(descendants(dsForm).map(n => n.textContent).join(' '), /模型服务商/);
  assert.equal(descendants(dsForm).find(n => n.id === 'pm-cfg-raw'), undefined);
  const gotoBtn = descendants(dsForm).find(n => n.tagName === 'BUTTON' && n.textContent === '前往模型服务商');
  assert.ok(gotoBtn);
  gotoBtn.onclick();
  assert.equal(openedProviders, 1);

  // Custom-protocol provider plugin still exposes its own config_schema inputs.
  await view.openDetail('custom-proto');
  assert.ok(descendants(doc.getElementById('pm-config-form')).find(n => n.id === 'pm-cfg-custom_token'));

  // Disabling deepseek notifies Settings immediately with updated enabled provider IDs.
  const toggle = descendants(doc.getElementById('pm-list')).find(n => n.tagName === 'INPUT' && n.type === 'checkbox' && !n.disabled);
  toggle.checked = false;
  await toggle.onchange();
  assert.deepEqual(changedEvents.at(-1), []);
});

const browserPlugin = {
  id:'browser', name:'browser', title:'浏览器', version:'0.2.5', origin:'preset', kind:'tool',
  installed:true, enabled:true, lifecycle:'daemon', autostart:false,
  browser_dependency:{platform:'linux', distribution:'debian', browser:null},
};

test('browser hints distinguish disabled, desktop WebView2 and external engines', () => {
  assert.equal(browserDependency({...browserPlugin, enabled:false}), null);
  assert.equal(browserDependency({...browserPlugin, origin:'local'}), null);
  assert.equal(browserDependency({...browserPlugin, browser_dependency:undefined}), null);
  assert.equal(browserDependency(browserPlugin, true).native, true);
  const external = browser_dependency => browserDependency({...browserPlugin, browser_dependency});
  assert.equal(browserDependency({...browserPlugin, browser_dependency:{headless:false, browser:null}}, true).missing, true);
  assert.match(external({browser:null, platform:'linux', distribution:'ubuntu'}).hint, /Snap/);
  assert.match(external({browser:null, platform:'linux', distribution:'rpm'}).hint, /yum info chromium/);
  assert.match(external({browser:'Chromium', platform:'linux', verified:false}).hint, /Snap/);
  assert.equal(external({browser:'Edge', platform:'windows'}).hint, undefined);
});

test('startup checks only PA host metadata and shows a non-focusing five-second notice', async () => {
  const {state, doc} = setup({workbench:true});
  state.workspaceId = 'ssh-workspace';
  const calls = [];
  const app = new Node('main');
  doc.nodes.set('app-view', app);
  let plugin = browserPlugin;
  const rpc = {host: async (method, params) => { calls.push([method, params]); return {plugin}; }};
  const timers = [];
  const notify = () => notifyBrowserDependency(state, rpc, {}, doc, {setTimeout:(fn, delay) => timers.push({fn, delay})});
  await notify();
  assert.deepEqual(calls, [['workbench.plugin.get', {id:'browser'}]]);
  assert.equal(app.children.length, 1);
  assert.equal(app.children[0].getAttribute('role'), 'status');
  assert.equal(app.children[0].children[0].focused, undefined);
  assert.equal(timers[0].delay, 5000);
  timers[0].fn();
  assert.equal(app.children[0].removed, true);
  plugin = {...browserPlugin, enabled:false};
  await notify();
  plugin = {...browserPlugin, browser_dependency:{browser:'Chromium'}};
  await notify();
  assert.equal(timers.length, 1);
  state.hostCapabilities.delete('workbench.plugin.check');
  await notify();
  assert.equal(calls.length, 3);
});

test('only explicit browser recheck requests a host CDP connection', async () => {
  const {view, calls, doc} = setup({workbench:true, handler:async method => {
    if (method === 'workbench.plugin.list') return {plugins:[{...browserPlugin}]};
    if (method === 'workbench.plugin.check') return {browser:'Chromium', verified:true};
    throw new Error(method);
  }});
  await view.load();
  const list = doc.getElementById('pm-list');
  assert.match(list.textContent, /apt-cache policy chromium/);
  assert.equal(calls.length, 1);
  await descendants(list).find(node => node.tagName === 'BUTTON' && node.textContent === '检测连接').onclick();
  assert.deepEqual(calls[1], {method:'workbench.plugin.check', scope:'host', params:{id:'browser'}});
  assert.match(list.textContent, /CDP 验证通过/);
  assert.doesNotMatch(list.textContent, /apt-cache/);
});
