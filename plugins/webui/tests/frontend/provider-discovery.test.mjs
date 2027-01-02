import test from 'node:test';
import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
import {createState} from '../../static/state.mjs';
import {createSettingsView, SETTINGS_CAPABILITIES, MODEL_DISCOVERY_CAPABILITY,
  normalizeDiscoveryResult} from '../../static/views/settings.mjs';
import {Node, descendants} from './fake-dom.mjs';

const clone = value => JSON.parse(JSON.stringify(value));
const providerLimits = {max_providers: 128, max_models: 1024, max_id_bytes: 128,
  max_label_bytes: 512, max_base_url_bytes: 4096, max_api_key_file_bytes: 4096,
  max_timeout_ms: 86400000, max_tokens: 16777216, max_levels: 32};
const providerDefaults = {
  provider: {name: '', enabled: true, profile: 'open_ai', base_url: 'https://api.example.com/v1',
    api_key_env: 'PA_PROVIDER_API_KEY', api_key_file: '', connect_timeout_ms: 10000,
    idle_timeout_ms: 30000, total_timeout_ms: 120000, headers: {}, proxy: null},
  model: {wire_model: 'template-wire', label: '', enabled: true, context_window: 32768,
    max_output_tokens: 4096, vision: false, thinking: false, thinking_levels: [],
    default_thinking_level: null, thinking_level_map: {}, tools: true},
};
const editable = {
  default: {provider_id: 'legacy', model_id: 'default'},
  providers: {
    legacy: {name: 'Legacy provider', enabled: true, profile: 'open_ai',
      base_url: 'https://api.example.com/v1', api_key_env: 'PA_PROVIDER_API_KEY',
      api_key_file: '', connect_timeout_ms: 10000, idle_timeout_ms: 30000, total_timeout_ms: 120000,
      headers: {}, proxy: null,
      models: {default: {wire_model: 'deepseek-chat', label: 'DeepSeek Chat', enabled: true,
        context_window: 65536, max_output_tokens: 8192, vision: false, vision_enabled: false,
        thinking: false, thinking_levels: [], default_thinking_level: null,
        thinking_level_map: {}, tools: true}}},
  },
};
const oneTimeSecret = 'sk-discovery-one-time-only';
const row = (wire, display, suggested) => ({wire_model: wire,
  display_name: display ?? wire, suggested_id: suggested ?? wire});
function success(providerId = 'legacy', models = [row('fresh-model', 'Fresh Model')]) {
  return {provider_id: providerId, profile: 'open_ai', models, truncated: false, pages: 1};
}
function deferred() {
  let resolve, reject;
  const promise = new Promise((done, fail) => { resolve = done; reject = fail; });
  return {promise, resolve, reject};
}
const flush = () => new Promise(resolve => setImmediate(resolve));

function fixture(t, {
  capabilities = [...SETTINGS_CAPABILITIES, MODEL_DISCOVERY_CAPABILITY],
  discover = () => success(),
  auth = null,
  onOAuthChanged,
  adapters = null,
  host = null,
  getResult = null,
  saveResult = null,
  resetResult = null,
  catalog = null,
  defaults = providerDefaults,
  limits = providerLimits,
  authenticated = true,
} = {}) {
  const nodes = new Map();
  const node = id => {
    if (!nodes.has(id)) {
      const created = new Node('div');
      Object.assign(created, {value: '', disabled: false, hidden: false, checked: false, open: false});
      if (id === 'settings-dialog' || id === 'settings-discovery-dialog') {
        created.showModal = function () { this.open = true; };
        created.close = function () { this.open = false; this.dispatch('close', {}); };
      }
      nodes.set(id, created);
    }
    return nodes.get(id);
  };
  const originalDocument = Object.getOwnPropertyDescriptor(globalThis, 'document');
  const originalConfirm = Object.getOwnPropertyDescriptor(globalThis, 'confirm');
  const findById = (root, id) => {
    if (root.id === id) return root;
    for (const child of root.childNodes ?? []) {
      const found = findById(child, id);
      if (found) return found;
    }
    return null;
  };
  Object.defineProperty(globalThis, 'document', {configurable: true, value: {
    createElement: tag => {
      const created = new Node(tag);
      if (tag === 'option') {
        let label = '';
        Object.defineProperty(created, 'textContent', {configurable: true,
          get: () => label, set: value => { label = String(value); created.childNodes = []; }});
      }
      return created;
    },
    createTextNode: value => new Node('#text', String(value)),
    getElementById: id => {
      if (nodes.has(id)) return nodes.get(id);
      for (const root of nodes.values()) {
        const found = findById(root, id);
        if (found) return found;
      }
      return node(id);
    },
  }});
  delete globalThis.confirm;
  t.after(() => {
    if (originalDocument) Object.defineProperty(globalThis, 'document', originalDocument);
    else delete globalThis.document;
    if (originalConfirm) Object.defineProperty(globalThis, 'confirm', originalConfirm);
    else delete globalThis.confirm;
  });
  const state = createState();
  state.authenticated = authenticated;
  state.capabilities = new Set(capabilities);
  const baseCatalog = clone(catalog ?? editable);
  let currentCatalog = clone(baseCatalog);
  let revision = 'a'.repeat(64);
  const calls = [], errors = [], refreshed = [];
  const rpc = {host, async call(method, params) {
    calls.push({method, params: clone(params)});
    if (method === 'provider.settings.get') {
      if (getResult) return getResult({calls, revision});
      const result = {catalog: clone(currentCatalog), source: 'config', settings_file: 'provider-catalog.json',
        revision};
      if (adapters) result.adapter_capabilities = clone(adapters);
      if (defaults) result.defaults = clone(defaults);
      if (limits) result.limits = clone(limits);
      return result;
    }
    if (method === 'provider.settings.save') {
      if (saveResult) return saveResult({calls, revision});
      currentCatalog = clone(params.catalog);
      revision = 'b'.repeat(64);
      const result = {catalog: clone(currentCatalog), source: 'settings', revision};
      if (defaults) result.defaults = clone(defaults);
      if (limits) result.limits = clone(limits);
      return result;
    }
    if (method === 'provider.settings.reset') {
      if (resetResult) return resetResult({calls, revision});
      currentCatalog = clone(baseCatalog);
      revision = 'config:' + 'c'.repeat(64);
      const result = {catalog: clone(currentCatalog), source: 'config', revision};
      if (defaults) result.defaults = clone(defaults);
      if (limits) result.limits = clone(limits);
      return result;
    }
    if (method === 'provider.models.discover') return discover(params, calls);
    if (method === 'provider.auth' && auth) return auth(params);
    if (method === 'provider.test') throw new Error('provider.test must never be used for discovery');
    throw new Error('Unexpected RPC ' + method);
  }};
  const view = createSettingsView(state, {
    rpc,
    onOAuthChanged,
    refreshCatalog: value => refreshed.push(value),
    onError(error, target) {
      errors.push(error);
      const targetNode = node(target);
      targetNode.textContent = String(error?.message ?? error);
      targetNode.className = 'status is-error';
    },
  });
  return {state, view, calls, errors, refreshed, node, nodes};
}
function providerKey(f, index = 0) { return f.view.draft().providers[index].key; }
function providerButton(f, key) {
  return descendants(f.node('settings-providers'))
    .find(item => item.id === 'settings-provider-' + key + '-discover')
    ?? f.node('settings-provider-' + key + '-discover');
}
function discoveryNodes(f) {
  return {dialog: f.node('settings-discovery-dialog'),
    keyWrap: f.node('settings-discovery-key-wrap'), keyInput: f.node('settings-discovery-key'),
    start: f.node('settings-discovery-start'), cancel: f.node('settings-discovery-cancel'),
    add: f.node('settings-discovery-add'), list: f.node('settings-discovery-list'),
    status: f.node('settings-discovery-status'), meta: f.node('settings-discovery-meta'),
    empty: f.node('settings-discovery-empty'), truncated: f.node('settings-discovery-truncated'),
    targetNote: f.node('settings-discovery-target-note'), addNote: f.node('settings-discovery-add-note')};
}
function discoverCalls(f) { return f.calls.filter(call => call.method === 'provider.models.discover'); }
function boxes(f) { return descendants(f.node('settings-discovery-list')).filter(item => item.tagName === 'INPUT'); }
function select(box) { box.checked = true; box.onchange?.({target: box}); }
function allDomText(f) {
  const roots = new Set(f.nodes.values());
  let text = '';
  for (const root of roots) {
    for (const item of descendants(root)) text += ' ' + String(item.textContent ?? '') + ' ' + String(item.value ?? '');
  }
  return text;
}

const oauthAdapter = {version:1, scope:'adapter_implementation', profiles:[], plugins:[{
  id:'openai-oauth', profile:'open_ai', default_base_url:'https://chatgpt.com/backend-api/codex',
  image_input:true, thinking:{mode:'chat_effort', efforts:['low','high'], mapping:{implicit_efforts:['low']}},
}]};
function codingPlanFixture(t, catalog = editable, discover) {
  const manifest = JSON.parse(readFileSync(new URL('../../../coding-plans/plugin.json', import.meta.url)));
  const {id, plans, thinking_levels:efforts} = manifest.provides.providers[0];
  const adapters = {...oauthAdapter, plugins:[{id, plans, profile:'open_ai', image_input:true,
    thinking:{mode:'chat_effort', efforts, mapping:{implicit_efforts:efforts}}}]};
  const f = fixture(t, {catalog, adapters, discover, capabilities:[...SETTINGS_CAPABILITIES,
    MODEL_DISCOVERY_CAPABILITY, 'provider.settings.credentials']});
  return {f, id, plans};
}

test('MiniMax explicitly discovers with the draft key and only adds selected new models', async t => {
  const {f, plans} = codingPlanFixture(t, editable, params =>
    success(params.provider_id, [row('MiniMax-M4'), row('another-model')]));
  const plan = plans.find(item => item.id === 'minimax-m-plan');
  await f.view.load();
  f.view.open();
  f.view.addProviderPreset('plugin:' + plan.id);
  const input = oauthControl(f, 'api-key');
  input.value = oneTimeSecret;
  input.oninput({target:input, inputType:'insertFromPaste'});
  oauthControl(f, 'discover').onclick();
  assert.equal(discoveryNodes(f).keyWrap.hidden, true);
  assert.equal(discoverCalls(f).length, 0);
  assert.equal(await f.view.startDiscovery(), true);
  assert.deepEqual(discoverCalls(f)[0].params, {provider_id:plan.id, plugin:'coding-plans',
    profile:'open_ai', base_url:plan.base_url, api_key:oneTimeSecret});
  assert.equal(boxes(f)[0].disabled, true);
  select(boxes(f)[1]);
  assert.equal(f.view.addDiscoverySelection(), true);
  assert.deepEqual(f.view.draft().providers.at(-1).models.map(m => m.wire_model), [plan.model, 'another-model']);
  assert.ok(!f.calls.some(call => call.method === 'provider.settings.save'));
});

test('Kimi and Qianwen use explicit subscription discovery without changing inference URLs', async t => {
  const {f, plans} = codingPlanFixture(t, editable, params => success(params.provider_id, [
    {...row('k3.1-pro'), context_window:262144, supports_image_input:true},
  ]));
  await f.view.load();
  f.view.open();
  for (const id of ['kimi-code','qianwen-token-plan']) {
    f.view.addProviderPreset('plugin:' + id);
    oauthControl(f, 'discover').onclick();
    const ui = discoveryNodes(f);
    assert.equal(ui.keyWrap.hidden, false);
    ui.keyInput.value = oneTimeSecret;
    assert.equal(await f.view.startDiscovery(), true);
    assert.equal(discoverCalls(f).at(-1).params.base_url, plans.find(p => p.id === id).base_url);
    assert.equal(ui.keyInput.value, '');
    select(boxes(f)[0]);
    assert.equal(f.view.addDiscoverySelection(), true);
    const added = f.view.draft().providers.at(-1).models.at(-1);
    assert.equal(added.context_window, '262144');
    assert.equal(added.vision, true);
    assert.equal(added.thinking, id === 'kimi-code');
  }
});

test('Go public discovery never includes the pending subscription key', async t => {
  const {f} = codingPlanFixture(t, editable, params => success(params.provider_id, [
    {...row('qwen4-max', 'Qwen4 Max'), context_window:1000000, supports_image_input:true},
  ]));
  await f.view.load();
  f.view.open();
  f.view.addProviderPreset('plugin:opencode-go');
  const provider = f.view.draft().providers.at(-1);
  assert.equal(provider.models[0].wire_model, 'minimax-m4');
  assert.equal(provider.models[0].context_window, '1000000');
  const input = oauthControl(f, 'api-key');
  input.value = oneTimeSecret;
  input.oninput({target:input});
  oauthControl(f, 'discover').onclick();
  assert.equal(discoveryNodes(f).keyWrap.hidden, true);
  assert.equal(await f.view.startDiscovery(), true);
  assert.deepEqual(discoverCalls(f)[0].params, {provider_id:'opencode-go', plugin:'coding-plans',
    profile:'open_ai', base_url:provider.base_url});
  select(boxes(f)[0]);
  assert.equal(f.view.addDiscoverySelection(), true);
  const added = f.view.draft().providers.at(-1).models.at(-1);
  assert.equal(added.context_window, '1000000');
  assert.equal(added.vision, true);
  assert.equal(added.thinking, false);
});

test('saved Kimi discovery distinguishes provider authentication from PA login and other failures', async t => {
  const provider = {...editable.providers.legacy, plugin:'coding-plans', provider_version:2,
    base_url:'https://api.kimi.com/coding/v1', api_key_env:'PLAN_KEY', models:{}};
  let data;
  const {f} = codingPlanFixture(t, {default:null, providers:{legacy:provider}}, () => {
    throw Object.assign(new Error('provider model discovery failed'), {status:data ? 0 : 401, data});
  });
  await f.view.load();
  f.view.open();
  oauthControl(f, 'discover').onclick();
  const ui = discoveryNodes(f);
  const cases = [
    [401, /API Key 无效或已失效/], [403, /访问权限/], [404, /接口地址/],
    [408, /超时/], [429, /频繁/], [503, /服务商暂时不可用/],
  ];
  for (const [http_status, hint] of cases) {
    data = {kind:'http', code:'http_status', http_status};
    assert.equal(await f.view.startDiscovery(), false);
    assert.match(ui.status.textContent, hint);
    assert.ok(ui.status.textContent.includes('HTTP ' + http_status));
    assert.doesNotMatch(ui.status.textContent, /登录已失效|provider model discovery failed/);
  }
  for (const [kind, hint] of [['transport', /网络/], ['timeout', /超时/], ['protocol', /格式/]]) {
    data = {kind, http_status:null};
    await f.view.startDiscovery();
    assert.match(ui.status.textContent, hint);
  }
  assert.equal(f.errors.length, 0);
  assert.equal(f.state.authenticated, true);
  data = null;
  await f.view.startDiscovery();
  assert.match(ui.status.textContent, /PA 登录已失效/);
  assert.doesNotMatch(ui.status.textContent, /API Key/);
  assert.equal(ui.start.disabled, false);
  assert.equal(ui.add.disabled, true);
});

test('saved MiniMax discovery uses only provider id until a replacement key is entered', async t => {
  const provider = {...editable.providers.legacy, profile:'open_ai', plugin:'coding-plans', provider_version:2,
    base_url:'https://api.minimax.cn/anthropic/v1', api_key_env:'PLAN_KEY', models:{}};
  const {f} = codingPlanFixture(t, {default:null, providers:{legacy:provider}});
  await f.view.load();
  f.view.open();
  oauthControl(f, 'discover').onclick();
  assert.equal(await f.view.startDiscovery(), true);
  assert.deepEqual(discoverCalls(f)[0].params, {provider_id:'legacy'});
  f.view.cancelDiscovery();
  const input = oauthControl(f, 'api-key');
  input.value = oneTimeSecret;
  input.oninput({target:input});
  oauthControl(f, 'discover').onclick();
  assert.equal(await f.view.startDiscovery(), true);
  assert.equal(discoverCalls(f)[1].params.api_key, oneTimeSecret);
});

test('coding plan effort choices follow the wire model and only seed declared levels', async t => {
  const {f, plans} = codingPlanFixture(t);
  const plan = plans.find(row => row.id === 'minimax-m-plan');
  await f.view.load();
  f.view.open();
  f.view.addProviderPreset('plugin:' + plan.id);
  const provider = f.view.draft().providers.at(-1);
  const model = provider.models[0];
  const field = name => descendants(f.node('settings-providers')).find(
    item => item.id === 'settings-model-' + model.key + '-reasoning-' + name);
  const options = () => field('preset').childNodes.map(item => item.value).filter(Boolean);
  assert.deepEqual(options(), []);
  f.view.updateModelField(provider.key, model.key, 'id', 'local-alias');
  assert.deepEqual(options(), []);
  f.view.updateModelField(provider.key, model.key, 'wire_model', 'other-model');
  assert.deepEqual(options(), ['none']);
  field('preset').value = 'none';
  field('add-preset').onclick();
  f.view.updateModelField(provider.key, model.key, 'wire_model', plan.model);
  assert.ok(!field('effort-high').childNodes.some(item => item.value === 'none'));
  await f.view.save();
  assert.match(f.node('settings-status').textContent, /none/);
  assert.ok(!f.calls.some(call => call.method === 'provider.settings.save'));

  f.view.addModel(provider.key);
  const added = f.view.draft().providers.at(-1).models.at(-1);
  const toggle = () => descendants(f.node('settings-providers')).find(
    item => item.id === 'settings-model-' + added.key + '-reasoning-thinking');
  const levels = () => f.view.draft().providers.at(-1).models.at(-1).thinking_levels;
  toggle().onchange({target:{checked:true}});
  assert.equal(levels(), '');
  toggle().onchange({target:{checked:false}});
  f.view.updateModelField(provider.key, added.key, 'wire_model', plan.model);
  toggle().onchange({target:{checked:true}});
  assert.deepEqual(levels().split(', ').sort(), [...plan.thinking_levels].sort());
});

test('Kimi Pro models share the preset efforts without restricting other wire models', async t => {
  const {f} = codingPlanFixture(t);
  await f.view.load();
  f.view.open();
  f.view.addProviderPreset('plugin:kimi-code');
  const provider = f.view.draft().providers.at(-1);
  const model = provider.models[0];
  const allowsOff = () => descendants(f.node('settings-providers')).find(
    item => item.id === 'settings-model-' + model.key + '-reasoning-effort-high'
  ).childNodes.some(item => item.value === 'none');
  for (const id of ['k3.1-pro', 'k3.1-pro-highspeed']) {
    f.view.updateModelField(provider.key, model.key, 'wire_model', id);
    assert.equal(allowsOff(), false);
  }
  f.view.updateModelField(provider.key, model.key, 'wire_model', 'other-model');
  assert.equal(allowsOff(), true);
});

test('automatic default skips an unkeyed subscription and recognizes a pending key', async t => {
  const {f} = codingPlanFixture(t, {default:null, providers:{}});
  await f.view.load();
  f.view.open();
  f.view.addProviderPreset('plugin:minimax-m-plan');
  f.view.addProviderPreset('plugin:kimi-code');
  const input = oauthControl(f, 'api-key');
  input.value = 'synthetic-test';
  input.oninput({target:input});
  await f.view.save();
  const saved = f.calls.find(call => call.method === 'provider.settings.save')?.params.catalog;
  assert.ok(saved?.providers['minimax-m-plan'], f.node('settings-status').textContent);
  assert.equal(saved.default.provider_id, 'kimi-code');
});

test('coding plan presets keep subscription keys isolated and never auto-discover on paste', async t => {
  const {f, id, plans} = codingPlanFixture(t);
  await f.view.load();
  f.view.open();
  assert.equal(plans.length, 4);
  for (const plan of plans) {
    f.view.addProviderPreset('plugin:' + plan.id);
    assert.equal(!!oauthControl(f, 'discover'), !!plan.model_discovery);
    for (const field of ['base_url', 'profile', 'plugin', 'headersText', 'proxyText']) {
      assert.equal(oauthControl(f, field), undefined, field);
    }
    const input = oauthControl(f, 'api-key');
    assert.equal(input.value, '');
    input.value = 'test-secret-' + plan.id;
    input.oninput({target:input, inputType:'insertFromPaste'});
    await flush();
  }
  assert.equal(discoverCalls(f).length, 0);
  await f.view.save();
  const params = f.calls.find(call => call.method === 'provider.settings.save')?.params;
  assert.ok(params, f.node('settings-status').textContent);
  assert.deepEqual(params.catalog.default, editable.default);
  assert.deepEqual(params.catalog.providers.legacy, editable.providers.legacy);
  assert.doesNotMatch(JSON.stringify(params.catalog), /test-secret/);
  for (const plan of plans) {
    const saved = params.catalog.providers[plan.id];
    assert.equal(saved.provider_version, 2);
    assert.equal(saved.plugin, id);
    assert.equal(saved.base_url, plan.base_url);
    assert.equal(saved.api_key_env, '');
    assert.equal(params.credentials[plan.id], 'test-secret-' + plan.id);
    assert.deepEqual(saved.models[plan.model].thinking_levels, plan.thinking_levels);
    assert.equal(saved.models[plan.model].context_window, plan.context_window);
  }
});

const pendingLogin = {state:'pending', login_id:'c'.repeat(32), user_code:'ABCD-1234',
  interval_seconds:1, verification_url:'https://auth.openai.com/codex/device'};
const loggedIn = {state:'connected', account_ref:'oa-' + 'e'.repeat(32)};
const loggedOut = {state:'disconnected'};
function oauthControl(f, action) {
  const id = 'settings-provider-' + f.view.draft().providers.at(-1).key + '-' + action;
  return descendants(f.node('settings-providers')).find(node => node.id === id);
}
async function openOAuth(t, auth, options = {}) {
  const f = fixture(t, {capabilities:[...SETTINGS_CAPABILITIES, 'provider.auth'], adapters:oauthAdapter, auth, ...options});
  await f.view.load();
  f.view.open();
  f.view.addProviderPreset('plugin:openai-oauth');
  await flush();
  return f;
}

test('OAuth discovery leaves automatic output unset for small models with a 128K template', async t => {
  const defaults = clone(providerDefaults);
  Object.assign(defaults.model, {context_window:1000000, max_output_tokens:128000, output_tokens:null});
  const f = await openOAuth(t, ({action}) => {
    if (action === 'status') return loggedIn;
    if (action === 'models') return {models:[{id:'gpt-small', context_window:65536, thinking_levels:[]}]};
    throw new Error('unexpected auth action');
  }, {defaults, limits:{...providerLimits, default_output_tokens:131072}});
  oauthControl(f,'bind').onclick();
  oauthControl(f,'discover').onclick();
  await f.view.startDiscovery();
  select(boxes(f)[0]);
  assert.equal(f.view.addDiscoverySelection(), true);
  const draft = f.view.draft().providers.at(-1).models[0];
  const input = descendants(f.node('settings-providers')).find(node => node.id === 'settings-model-' + draft.key + '-output_tokens');
  assert.equal(input.placeholder, '16384');
  await f.view.save();
  const params = f.calls.find(call => call.method === 'provider.settings.save')?.params;
  assert.ok(params, f.node('settings-status').textContent);
  const model = params.catalog.providers['openai-oauth'].models['gpt-small'];
  assert.equal(Object.hasOwn(params, 'explicit_output_limits'), false, 'old Core has no support signal');
  assert.equal(model.context_window, 65536);
  assert.equal(Object.hasOwn(model, 'max_output_tokens'), false);
  assert.equal(model.output_tokens, null);
  assert.equal(params.catalog.providers.legacy.models.default.max_output_tokens, 8192);
});

test('OpenAI device code errors describe the HTTP failure without assuming account settings', async t => {
  let status,code='oauth_device_unavailable';
  const f = await openOAuth(t, ({action}) => {
    if (action === 'status') return loggedOut;
    assert.equal(action, 'begin');
    throw Object.assign(new Error('raw private message'), {data:{code,http_status:status}});
  });
  for (const {http,expected} of [
    {http:403,expected:/HTTP 403.*访问被拒绝/},
    {http:404,expected:/HTTP 404.*不提供设备码/},
    {http:429,expected:/HTTP 429.*频繁/},
    {http:502,expected:/HTTP 502.*暂时不可用/},
    {http:undefined,expected:/设备码申请失败/},
  ]) {
    status = http;
    oauthControl(f,'login').onclick();
    await flush();
    assert.match(allDomText(f),expected);
    assert.doesNotMatch(allDomText(f),/raw private message|设备码登录设置/);
  }
  code='oauth_unsupported_region';
  oauthControl(f,'login').onclick();
  await flush();
  assert.match(allDomText(f),/HTTP 403.*地区不受支持/);
});

test('OpenAI OAuth device login, discovery and save preserve legacy API models and never save device credentials', async t => {
  let account = loggedOut;
  const poll = deferred();
  const f = await openOAuth(t, args => {
    switch (args.action) {
    case 'status': return account;
    case 'begin': return pendingLogin;
    case 'poll': poll.resolve(args); return account = loggedIn;
    case 'models': return {models:[{id:'gpt-test', context_window:192000,
      thinking_levels:['low','high','other'], supports_image_input:true}]};
    case 'logout': return account = loggedOut;
    }
    throw new Error('unexpected auth action');
  });
  const provider = f.view.draft().providers.at(-1);
  for (const id of ['base_url','api-key','api_key_env','api_key_file','profile','plugin','headersText','proxyText','discover']) {
    assert.equal(oauthControl(f,id), undefined, id);
  }
  assert.equal(f.view.openDiscovery(provider.key), false);
  await f.view.save();
  assert.match(f.node('settings-status').textContent,/登录 ChatGPT/);
  assert.ok(!f.calls.some(call => call.method === 'provider.settings.save'));
  oauthControl(f,'login').onclick();
  await flush();
  assert.match(allDomText(f), /ABCD-1234/);
  assert.ok(descendants(f.node('settings-providers')).some(node => node.href === pendingLogin.verification_url));
  assert.deepEqual(await poll.promise, {plugin:'openai-oauth', action:'poll', login_id:pendingLogin.login_id});
  await flush();
  assert.doesNotMatch(allDomText(f), /ABCD-1234/);
  oauthControl(f,'discover').onclick();
  assert.ok(discoveryNodes(f).keyWrap.hidden);
  await f.view.startDiscovery();
  assert.equal(discoverCalls(f).length, 0);
  select(boxes(f)[0]);
  assert.equal(f.view.addDiscoverySelection(), true);
  await f.view.save();
  const params = f.calls.find(call => call.method === 'provider.settings.save')?.params;
  assert.ok(params, f.node('settings-status').textContent);
  assert.doesNotMatch(JSON.stringify(params), /login_id|user_code|ABCD-1234|access_token|refresh_token/);
  assert.deepEqual(params.catalog.default, editable.default);
  assert.deepEqual(params.catalog.providers.legacy, editable.providers.legacy);
  const saved = params.catalog.providers['openai-oauth'];
  assert.equal(saved.provider_version, 2);
  assert.equal(saved.account_ref, loggedIn.account_ref);
  assert.equal(saved.api_key_env, '');
  assert.equal(saved.base_url, oauthAdapter.plugins[0].default_base_url);
  const model = saved.models['gpt-test'];
  assert.deepEqual(model.thinking_levels, ['low','high']);
  assert.deepEqual(model.thinking_level_map, {high:{reasoning_effort:'high'}});
  assert.equal(model.context_window,192000);
  assert.equal(model.vision,true);
  await flush();
  globalThis.confirm = () => true;
  oauthControl(f,'logout').onclick();
  await flush();
  assert.deepEqual(f.calls.at(-1).params, {plugin:'openai-oauth', action:'logout', account_ref:loggedIn.account_ref});
  assert.equal(oauthControl(f,'discover'), undefined);
  assert.equal(oauthControl(f,'login').textContent, '重新登录');
  assert.equal(f.view.draft().providers.at(-1).account_ref, loggedIn.account_ref);
});

test('OpenAI OAuth can reuse a recent account only after user selection and never displays raw errors', async t => {
  const f = await openOAuth(t, ({action}) => {
    if (action === 'status') return loggedIn;
    throw Object.assign(new Error('internal secret'), {data:{code:'oauth_session_expired'}});
  });
  const provider = f.view.draft().providers.at(-1);
  assert.equal(provider.account_ref, undefined);
  oauthControl(f,'bind').onclick();
  assert.equal(provider.account_ref, loggedIn.account_ref);
  oauthControl(f,'discover').onclick();
  await f.view.startDiscovery();
  assert.match(discoveryNodes(f).status.textContent,/重新登录/);
  assert.equal(oauthControl(f,'discover'), undefined);
  assert.equal(oauthControl(f,'login').textContent, '重新登录');
  assert.equal(provider.account_ref, loggedIn.account_ref);
  assert.equal(f.node('settings-discovery-start').disabled, true);
  assert.doesNotMatch(allDomText(f),/internal secret/);
});

test('OpenAI OAuth stops polling on an explicit region denial and clears the code', async t => {
  t.mock.timers.enable({apis:['setTimeout']});
  let polls = 0;
  const f = await openOAuth(t, ({action}) => {
    if (action === 'status') return loggedOut;
    if (action === 'begin') return pendingLogin;
    assert.equal(action,'poll');
    polls++;
    throw Object.assign(new Error('private'), {data:{code:'oauth_unsupported_region'}});
  });
  oauthControl(f,'login').onclick();
  await flush();
  t.mock.timers.tick(1000);
  await flush();
  assert.match(allDomText(f), /设备登录失败.*HTTP 403.*地区不受支持/);
  assert.doesNotMatch(allDomText(f), /private|ABCD-1234/);
  t.mock.timers.tick(10000);
  await flush();
  assert.equal(polls,1);
  assert.ok(oauthControl(f,'login'));
});

test('OpenAI OAuth retries interrupted device polls and refreshes other bindings of the same account', async t => {
  t.mock.timers.enable({apis:['setTimeout']});
  let account = loggedIn;
  let polls = 0;
  let accountChanges = 0;
  const f = await openOAuth(t, args => {
    if (args.action === 'status') return account;
    if (args.action === 'logout') return account = loggedOut;
    if (args.action === 'begin') return pendingLogin;
    assert.equal(args.action, 'poll');
    assert.equal(args.login_id, pendingLogin.login_id);
    if (polls >= 2) throw new Error('oauth_login_expired');
    if (++polls === 1) throw Object.assign(new Error('network'), {data:{code:'oauth_network'}});
    return account = loggedIn;
  }, {onOAuthChanged: () => accountChanges++});
  oauthControl(f, 'bind').onclick();
  const sibling = f.view.draft().providers.at(-1);
  const canDiscover = () => descendants(f.node('settings-providers')).some(
    node => node.id === 'settings-provider-' + sibling.key + '-discover');
  f.view.addProviderPreset('plugin:openai-oauth');
  await flush();
  oauthControl(f, 'bind').onclick();
  assert.equal(accountChanges, 0);
  globalThis.confirm = () => true;
  oauthControl(f, 'logout').onclick();
  await flush();
  assert.equal(canDiscover(), false);
  assert.equal(accountChanges, 1);
  oauthControl(f, 'login').onclick();
  await flush();
  t.mock.timers.tick(1000);
  await flush();
  assert.equal(polls, 1);
  assert.equal(accountChanges, 1);
  assert.match(allDomText(f), /ABCD-1234/);
  assert.ok(oauthControl(f, 'cancel-login'));
  t.mock.timers.tick(2000);
  await flush();
  assert.equal(polls, 2);
  assert.equal(accountChanges, 2);
  assert.ok(oauthControl(f, 'discover'));
  assert.ok(canDiscover());
  // A failed new login must not restore an account signed out from another card.
  const siblingLogin = descendants(f.node('settings-providers')).find(
    node => node.id === 'settings-provider-' + sibling.key + '-login');
  siblingLogin.onclick();
  await flush();
  oauthControl(f, 'logout').onclick();
  await flush();
  t.mock.timers.tick(1000);
  await flush();
  assert.match(allDomText(f), /设备码已过期/);
  assert.equal(canDiscover(), false);
  assert.equal(accountChanges, 3);
});

test('OpenAI OAuth cancel and close discard pending codes, including a late begin response', async t => {
  const late = deferred();
  let started = false;
  const f = await openOAuth(t, ({action}) => {
    if (action !== 'begin') return loggedOut;
    if (started) return late.promise;
    started = true;
    return pendingLogin;
  });
  oauthControl(f,'login').onclick();
  await flush();
  oauthControl(f,'cancel-login').onclick();
  await flush();
  assert.doesNotMatch(allDomText(f), /ABCD-1234/);
  oauthControl(f,'login').onclick();
  globalThis.confirm=()=>true;
  assert.equal(f.view.close(),true);
  late.resolve({...pendingLogin, login_id:'b'.repeat(32)});
  await flush();
  assert.deepEqual(f.calls.filter(call => call.params?.action === 'cancel').map(call => call.params.login_id),
    [pendingLogin.login_id, 'b'.repeat(32)]);
  assert.doesNotMatch(allDomText(f), /ABCD-1234/);
  assert.equal(f.view.hasDirty(),false);
});

test('old Core and ordinary API selector do not offer the OAuth adapter without auth capability', async t => {
  const f = fixture(t, {adapters:oauthAdapter});
  await f.view.load();
  f.view.addProviderPreset('plugin:openai-oauth');
  assert.equal(f.view.draft().providers.length,1);
  assert.doesNotMatch(allDomText(f), /openai-oauth|OpenAI OAuth/);
});

test('removing an unfinished OpenAI OAuth draft leaves unrelated edits saveable', async t => {
  const f = await openOAuth(t, ({action}) => action === 'begin' ? pendingLogin : loggedOut);
  f.view.updateProviderField(providerKey(f), 'name', 'Edited');
  oauthControl(f, 'login').onclick();
  await flush();
  assert.equal(f.node('settings-save').disabled, true);
  oauthControl(f, 'cancel').onclick();
  assert.equal(f.node('settings-save').disabled, false);
  assert.equal(f.calls.at(-1).params.action, 'cancel');
});

test('workbench uses host provider.auth and a connection change discards late login on the old Core', async t => {
  const seen = [], reply = deferred();
  const f = fixture(t, {adapters:oauthAdapter, host:async (method, args) => {
    seen.push({method, args});
    return args.action === 'status' ? loggedOut : reply.promise;
  }});
  f.state.workbench = true;
  f.state.workspaceId = 'workspace-1';
  f.state.hostCapabilities = new Set(['workbench.provider.auth']);
  f.state.connectionEpoch = 3;
  await f.view.load();
  f.view.open();
  f.view.addProviderPreset('plugin:openai-oauth');
  await flush();
  oauthControl(f,'login').onclick();
  f.state.connectionEpoch++;
  f.view.sync();
  reply.resolve(pendingLogin);
  await flush();
  assert.deepEqual(seen.map(call => call.args.action), ['status','begin']);
  assert.ok(seen.every(call => call.method === 'workbench.provider.auth'));
  assert.doesNotMatch(allDomText(f), /ABCD-1234/);
  assert.equal(f.view.draft().providers.at(-1).account_ref, undefined);
});

test('old Core disables only discovery; provider settings keep saving', async t => {
  const f = fixture(t, {capabilities: [...SETTINGS_CAPABILITIES]});
  await f.view.load();
  const key = providerKey(f);
  const button = providerButton(f, key);
  assert.ok(button, 'per-provider discovery button missing');
  assert.equal(button.disabled, true);
  assert.match(button.title, /不支持发现模型/);
  assert.match(button.textContent, /发现模型/);
  button.onclick();
  assert.equal(f.node('settings-discovery-dialog').open, false);
  assert.equal(discoverCalls(f).length, 0);
  f.view.updateProviderField(key, 'name', 'Still editable');
  await f.view.save();
  assert.equal(f.calls.filter(call => call.method === 'provider.settings.save').length, 1);
  f.state.capabilities.add(MODEL_DISCOVERY_CAPABILITY);
  f.view.sync();
  const refreshedKey = providerKey(f);
  assert.equal(providerButton(f, refreshedKey).disabled, false);
  assert.equal(discoverCalls(f).length, 0, 'capability refresh must not auto-discover');
});

test('provider load, dialog open, selection change, save and reset never auto-discover', async t => {
  const f = fixture(t);
  const discovers = () => discoverCalls(f).length;
  await f.view.load();
  f.view.open();
  f.view.defaultProviderChanged();
  f.view.defaultModelChanged();
  await f.view.save();
  await f.view.reset();
  assert.equal(discovers(), 0);
  assert.equal(f.calls.some(call => call.method === 'provider.test'), false);
  assert.ok(f.calls.some(call => call.method === 'provider.settings.save'));
  assert.ok(f.calls.some(call => call.method === 'provider.settings.reset'));
});

test('exact saved target reuses the saved credential and sends provider_id only', async t => {
  let seen = null;
  const f = fixture(t, {discover: params => { seen = clone(params); return success(); }});
  await f.view.load();
  const key = providerKey(f);
  providerButton(f, key).onclick();
  const ui = discoveryNodes(f);
  assert.equal(ui.dialog.open, true);
  assert.equal(ui.keyWrap.hidden, true, 'saved target must not show a one-time key field');
  assert.match(ui.targetNote.textContent, /复用已保存凭据/);
  assert.equal(ui.keyInput.value, '');
  assert.equal(discoverCalls(f).length, 0, 'opening the dialog must not discover');
  await f.view.startDiscovery();
  assert.deepEqual(seen, {provider_id: 'legacy'});
  assert.equal(discoverCalls(f).length, 1);
  assert.equal(boxes(f).length, 1);
  assert.match(ui.status.textContent, /发现 1 个候选模型/);
  assert.equal(ui.add.disabled, true);
  select(boxes(f)[0]);
  assert.equal(ui.add.disabled, false);
  assert.equal(ui.add.textContent, '加入草稿（1）');
  assert.equal(ui.keyInput.value, '');
  assert.equal(allDomText(f).includes(oneTimeSecret), false);
  f.view.cancelDiscovery();
});

test('an explicit inference suffix and trailing slash remain the same saved target', async t => {
  let seen = null;
  const f = fixture(t, {discover: params => { seen = clone(params); return success(); }});
  await f.view.load();
  const key = providerKey(f);
  f.view.updateProviderField(key, 'base_url', 'https://api.example.com/v1/chat/completions/');
  f.view.openDiscovery(key);
  const ui = discoveryNodes(f);
  assert.equal(ui.keyWrap.hidden, true, 'normalized-equivalent target must reuse the saved credential');
  await f.view.startDiscovery();
  assert.deepEqual(seen, {provider_id: 'legacy'});
});

test('a saved provider with zero catalog models can still discover', async t => {
  const noModels = clone(editable);
  noModels.providers.legacy.models = {};
  let seen = null;
  const f = fixture(t, {catalog: noModels,
    discover: params => { seen = clone(params); return success('legacy', [row('zero-model', 'Zero Model')]); }});
  await f.view.load();
  assert.equal(f.view.draft().providers[0].models.length, 0);
  f.view.openDiscovery(providerKey(f));
  await f.view.startDiscovery();
  assert.deepEqual(seen, {provider_id: 'legacy'});
  assert.equal(boxes(f).length, 1);
  select(boxes(f)[0]);
  assert.equal(f.view.addDiscoverySelection(), true);
  assert.equal(f.view.draft().providers[0].models.length, 1);
  assert.equal(f.view.draft().providers[0].models[0].wire_model, 'zero-model');
});

test('changed target requires a request-only one-time key that is cleared and never persisted', async t => {
  let seen = null;
  const f = fixture(t, {discover: params => { seen = clone(params); return success('legacy', [row('changed-model', 'Changed Model')]); }});
  await f.view.load();
  const key = providerKey(f);
  f.view.updateProviderField(key, 'base_url', 'https://api.example.com/v2');
  f.view.openDiscovery(key);
  const ui = discoveryNodes(f);
  assert.equal(ui.keyWrap.hidden, false);
  assert.match(ui.targetNote.textContent, /一次性 API 密钥/);
  assert.match(ui.targetNote.textContent, /不会保存/);
  ui.keyInput.value = oneTimeSecret;
  const logs = [];
  const originalLog = console.log, originalError = console.error, originalWarn = console.warn;
  console.log = console.error = console.warn = (...args) => { logs.push(args.map(String).join(' ')); };
  t.after(() => { console.log = originalLog; console.error = originalError; console.warn = originalWarn; });
  await f.view.startDiscovery();
  assert.deepEqual(seen, {provider_id: 'legacy', profile: 'open_ai',
    base_url: 'https://api.example.com/v2', api_key: oneTimeSecret});
  assert.equal(ui.keyInput.value, '', 'one-time key must be cleared after the request');
  assert.equal(JSON.stringify(f.view.draft()).includes(oneTimeSecret), false);
  assert.equal(JSON.stringify(f.view.discoveryState()).includes(oneTimeSecret), false);
  assert.equal(allDomText(f).includes(oneTimeSecret), false);
  assert.equal(f.view.discoveryState().needsKey, true);
  assert.equal(f.view.draft().providers[0].models.length, 1,
    'selecting a candidate alone must not merge it into the draft');
  select(boxes(f)[0]);
  f.view.addDiscoverySelection();
  const added = f.view.draft().providers[0].models.at(-1);
  assert.equal(added.wire_model, 'changed-model');
  await f.view.save();
  const save = f.calls.filter(call => call.method === 'provider.settings.save').at(-1);
  assert.equal(JSON.stringify(save.params).includes(oneTimeSecret), false);
  assert.equal(Object.hasOwn(save.params, 'credentials'), false);
  assert.equal(Object.hasOwn(save.params, 'clear_credentials'), false);
  assert.equal(save.params.expected_revision, 'a'.repeat(64));
  assert.equal(logs.join(' ').includes(oneTimeSecret), false, 'one-time key must not reach console logs');
});

test('discovery errors never echo the one-time key into readable status', async t => {
  const f = fixture(t, {discover: params => {
    throw new Error('upstream rejected credential ' + params.api_key);
  }});
  await f.view.load();
  const key = providerKey(f);
  f.view.updateProviderField(key, 'base_url', 'https://api.example.com/v2');
  f.view.openDiscovery(key);
  const ui = discoveryNodes(f);
  ui.keyInput.value = oneTimeSecret;
  await f.view.startDiscovery();
  assert.match(ui.status.textContent, /模型发现失败/);
  assert.doesNotMatch(ui.status.textContent, /upstream rejected credential/);
  assert.equal(ui.status.textContent.includes(oneTimeSecret), false);
  assert.equal(ui.keyInput.value, '');
  assert.equal(JSON.stringify(f.view.draft()).includes(oneTimeSecret), false);
});

test('a new unsaved provider requires an explicit key and works without saved models', async t => {
  let seen = null;
  const f = fixture(t, {discover: params => { seen = clone(params);
    return success(params.provider_id, [row('new-target-model', 'New Target Model')]); }});
  await f.view.load();
  f.view.addProvider();
  const added = f.view.draft().providers[1];
  f.view.updateProviderField(added.key, 'base_url', 'https://api.example.com/v1');
  f.view.openDiscovery(added.key);
  const ui = discoveryNodes(f);
  assert.equal(ui.keyWrap.hidden, false);
  ui.keyInput.value = '';
  await f.view.startDiscovery();
  assert.equal(discoverCalls(f).length, 0, 'missing one-time key must not send RPC');
  assert.match(ui.status.textContent, /一次性 API 密钥/);
  assert.equal(ui.status.className, 'status is-error');
  ui.keyInput.value = oneTimeSecret;
  await f.view.startDiscovery();
  assert.deepEqual(seen, {provider_id: 'provider-1', profile: 'open_ai',
    base_url: 'https://api.example.com/v1', api_key: oneTimeSecret});
  assert.equal(ui.keyInput.value, '');
  select(boxes(f)[0]);
  assert.equal(f.view.addDiscoverySelection(), true);
  const model = f.view.draft().providers[1].models.at(-1);
  assert.equal(model.wire_model, 'new-target-model');
  assert.equal(f.view.draft().providers[1].models.length, 1);
  assert.equal(f.calls.some(call => call.method === 'provider.settings.save'), false);
});

test('pasting an API key into a 0-model provider auto-discovers and adds only the first model without saving', async t => {
  let seen = null;
  const f = fixture(t, {
    capabilities: [...SETTINGS_CAPABILITIES, MODEL_DISCOVERY_CAPABILITY, 'provider.settings.credentials'],
    discover: params => {
      seen = clone(params);
      return success(params.provider_id, [
        row('first-detected', 'First Detected'),
        row('second-detected', 'Second Detected'),
      ]);
    },
  });
  await f.view.load();
  f.view.addProvider();
  const added = f.view.draft().providers[1];
  assert.equal(added.models.length, 0);
  const apiKeyInput = descendants(f.node('settings-providers'))
    .find(item => item.id === 'settings-provider-' + added.key + '-api-key');
  assert.ok(apiKeyInput);

  // Security: custom provider must not send pasted secrets to Core's default base_url
  // before the user explicitly confirms/edits base_url.
  apiKeyInput.dispatch('paste', {clipboardData: {getData: () => oneTimeSecret}});
  apiKeyInput.value = oneTimeSecret;
  apiKeyInput.oninput({target: apiKeyInput});
  await flush();
  assert.equal(discoverCalls(f).length, 0);
  assert.match(f.node('settings-status').textContent, /先确认接口地址/);

  // Confirm base_url; manual typing (without paste) must still not trigger auto-discovery.
  f.view.updateProviderField(added.key, 'base_url', 'https://gateway.example.com/v1');
  apiKeyInput.value = 'sk-typed-only';
  apiKeyInput.oninput({target: apiKeyInput});
  await flush();
  assert.equal(discoverCalls(f).length, 0);

  // Pasting after confirming base_url triggers auto-discovery and patches models in-place
  // without rebuilding/wiping the password input element.
  apiKeyInput.dispatch('paste', {clipboardData: {getData: () => oneTimeSecret}});
  apiKeyInput.value = oneTimeSecret;
  apiKeyInput.oninput({target: apiKeyInput});
  await flush();
  assert.equal(discoverCalls(f).length, 1);
  assert.deepEqual(seen, {
    provider_id: 'provider-1',
    profile: 'open_ai',
    base_url: 'https://gateway.example.com/v1',
    api_key: oneTimeSecret,
  });
  assert.equal(added.models.length, 1);
  assert.equal(added.models[0].wire_model, 'first-detected');
  assert.equal(added.models[0].label, 'First Detected');
  assert.match(f.node('settings-status').textContent, /自动检测到 2 个模型.*First Detected/);
  assert.equal(JSON.stringify(f.view.draft()).includes(oneTimeSecret), false);
  assert.equal(f.calls.some(call => call.method === 'provider.settings.save'), false);
  const sameInput = descendants(f.node('settings-providers'))
    .find(item => item.id === 'settings-provider-' + added.key + '-api-key');
  assert.equal(sameInput, apiKeyInput, 'auto-discovery patches models in-place without rebuilding card');
  assert.equal(sameInput.value, oneTimeSecret, 'pasted password bullets remain visible');

  // Pasting again once a model already exists must not re-run auto-discovery.
  sameInput.dispatch('paste', {clipboardData: {getData: () => 'sk-second-key'}});
  sameInput.value = 'sk-second-key';
  sameInput.oninput({target: sameInput});
  await flush();
  assert.equal(discoverCalls(f).length, 1);
});

test('a late discovery result updates its own provider without switching the active editor', async t => {
  const pending = deferred();
  const f = fixture(t, {
    capabilities: [...SETTINGS_CAPABILITIES, MODEL_DISCOVERY_CAPABILITY, 'provider.settings.credentials'],
    discover: () => pending.promise,
  });
  await f.view.load();
  f.view.addProviderPreset('openai');
  const [first, added] = f.view.draft().providers;
  const input = descendants(f.node('settings-providers'))
    .find(item => item.id === 'settings-provider-' + added.key + '-api-key');
  input.value = oneTimeSecret;
  input.oninput({target:input, inputType:'insertFromPaste'});
  assert.equal(discoverCalls(f).length, 1);
  const firstButton = () => descendants(f.node('settings-provider-rail')).find(n => n.dataset?.providerKey === first.key);
  firstButton().onclick();
  pending.resolve(success('openai', [row('new-model', 'New model')]));
  await flush();
  assert.equal(added.models.length, 1);
  assert.equal(firstButton().getAttribute('aria-pressed'), 'true');
});

test('paste auto-discovery redacts errors, ignores stale replies/401, and cleans up paste timers safely', async t => {
  const pending = deferred();
  const f = fixture(t, {
    capabilities: [...SETTINGS_CAPABILITIES, MODEL_DISCOVERY_CAPABILITY, 'provider.settings.credentials'],
    discover: () => pending.promise,
  });
  await f.view.load();
  f.view.addProviderPreset('openai');
  const added = f.view.draft().providers[1];
  const apiKeyInput = descendants(f.node('settings-providers'))
    .find(item => item.id === 'settings-provider-' + added.key + '-api-key');

  // Newline-only paste leaves password value empty and must never pollute pendingKeys.
  apiKeyInput.value = '';
  apiKeyInput.dispatch('paste', {clipboardData: {getData: () => '\r\n'}});
  await new Promise(resolve => setTimeout(resolve, 15));
  assert.equal(discoverCalls(f).length, 0);

  // Preset has explicit base_url, so pasting immediately starts auto-discovery.
  apiKeyInput.dispatch('paste', {clipboardData: {getData: () => oneTimeSecret}});
  apiKeyInput.value = oneTimeSecret;
  apiKeyInput.oninput({target: apiKeyInput});
  assert.equal(discoverCalls(f).length, 1);
  // Editing base_url invalidates the in-flight auto-discovery reply.
  f.view.updateProviderField(added.key, 'base_url', 'https://api.example.com/v2');
  pending.resolve(success('openai', [row('stale-model', 'Stale')]));
  await flush();
  assert.equal(added.models.length, 0);

  // Pending paste timer cancelled on close() cannot resurrect secrets or call discover.
  const apiKeyAfter = descendants(f.node('settings-providers'))
    .find(item => item.id === 'settings-provider-' + added.key + '-api-key');
  apiKeyAfter.value = 'sk-should-not-leak';
  apiKeyAfter.dispatch('paste', {clipboardData: {getData: () => 'sk-should-not-leak'}});
  f.view.close(true);
  await new Promise(resolve => setTimeout(resolve, 15));
  assert.equal(discoverCalls(f).length, 1);

  // Stale 401 from a previous connection epoch must not call onError / log out active session.
  const stale401 = deferred();
  const f401 = fixture(t, {
    capabilities: [...SETTINGS_CAPABILITIES, MODEL_DISCOVERY_CAPABILITY, 'provider.settings.credentials'],
    discover: () => stale401.promise,
  });
  await f401.view.load();
  f401.view.addProviderPreset('openai');
  const p401 = f401.view.draft().providers[1];
  const in401 = descendants(f401.node('settings-providers'))
    .find(item => item.id === 'settings-provider-' + p401.key + '-api-key');
  in401.value = oneTimeSecret;
  in401.oninput({target: in401, inputType: 'insertFromPaste'});
  f401.state.connectionEpoch += 1;
  const err401 = new Error('raw-secret-401-body'); err401.status = 401;
  stale401.reject(err401);
  await flush();
  assert.equal(f401.errors.length, 0, 'stale 401 must not trigger logout/onError');

  // Error redaction keeps the pasted key out of status text while leaving save available.
  const fErr = fixture(t, {
    capabilities: [...SETTINGS_CAPABILITIES, MODEL_DISCOVERY_CAPABILITY, 'provider.settings.credentials'],
    discover: params => { throw Object.assign(new Error('rejected ' + params.api_key),
      {status:0, data:{kind:'http', code:'http_status', http_status:401}}); },
  });
  await fErr.view.load();
  fErr.view.addProviderPreset('openai');
  const addedErr = fErr.view.draft().providers[1];
  const errInput = descendants(fErr.node('settings-providers'))
    .find(item => item.id === 'settings-provider-' + addedErr.key + '-api-key');
  errInput.dispatch('paste', {clipboardData: {getData: () => oneTimeSecret}});
  errInput.value = oneTimeSecret;
  errInput.oninput({target: errInput});
  await flush();
  assert.equal(addedErr.models.length, 0);
  assert.match(fErr.node('settings-status').textContent, /自动检测模型未成功.*API Key.*HTTP 401/);
  assert.equal(fErr.errors.length, 0);
  assert.equal(fErr.node('settings-status').textContent.includes(oneTimeSecret), false);
});

test('one-time key local validation rejects empty, blank, control and oversized values before RPC', async t => {
  const f = fixture(t);
  await f.view.load();
  const key = providerKey(f);
  f.view.updateProviderField(key, 'base_url', 'https://api.example.com/v2');
  f.view.openDiscovery(key);
  const ui = discoveryNodes(f);
  for (const [value, pattern] of [
    ['', /一次性 API 密钥/],
    ['   ', /一次性 API 密钥/],
    ['bad\u0001key', /控制字符/],
    ['x'.repeat(8186), /8185/],
  ]) {
    ui.keyInput.value = value;
    await f.view.startDiscovery();
    assert.equal(discoverCalls(f).length, 0, JSON.stringify(value.slice(0, 20)) + ' must not reach RPC');
    assert.match(ui.status.textContent, pattern);
    assert.equal(ui.status.className, 'status is-error');
    assert.equal(ui.keyInput.value, value, 'field remains editable for correction');
  }
  f.view.updateProviderField(key, 'base_url', 'not-a-url');
  f.view.openDiscovery(key);
  ui.keyInput.value = oneTimeSecret;
  await f.view.startDiscovery();
  assert.equal(discoverCalls(f).length, 0);
  assert.match(ui.status.textContent, /接口地址/);
});

test('busy state suppresses duplicate requests; failure is explicit and never auto-retried', async t => {
  const first = deferred();
  let attempt = 0;
  const f = fixture(t, {discover: () => { attempt += 1; return attempt === 1 ? first.promise : success(); }});
  await f.view.load();
  const key = providerKey(f);
  f.view.updateProviderField(key, 'base_url', 'https://api.example.com/v2');
  f.view.openDiscovery(key);
  const ui = discoveryNodes(f);
  ui.keyInput.value = oneTimeSecret;
  const pending = f.view.startDiscovery();
  await flush();
  assert.equal(discoverCalls(f).length, 1);
  assert.equal(ui.start.disabled, true);
  assert.equal(ui.start.ariaBusy, 'true');
  assert.equal(ui.start.textContent, '正在发现…');
  assert.equal(ui.keyInput.disabled, true);
  await f.view.startDiscovery();
  assert.equal(discoverCalls(f).length, 1, 'duplicate start must be suppressed while busy');
  first.reject(new Error('fixture upstream redacted'));
  await pending;
  assert.equal(discoverCalls(f).length, 1, 'failure must not auto-retry');
  assert.match(ui.status.textContent, /模型发现失败/);
  assert.match(ui.status.textContent, /没有自动重试/);
  assert.equal(ui.keyInput.value, '', 'one-time key is cleared even after failure');
  assert.equal(ui.start.disabled, false);
  assert.equal(ui.start.ariaBusy, 'false');
  assert.equal(ui.dialog.open, true);
  ui.keyInput.value = oneTimeSecret;
  await f.view.startDiscovery();
  assert.equal(discoverCalls(f).length, 2, 'only an explicit retry sends a new request');
  assert.equal(boxes(f).length, 1);
});

test('local cancel closes the dialog and ignores a late discovery response', async t => {
  const late = deferred();
  const f = fixture(t, {discover: () => late.promise});
  await f.view.load();
  const key = providerKey(f);
  f.view.updateProviderField(key, 'base_url', 'https://api.example.com/v2');
  f.view.openDiscovery(key);
  const ui = discoveryNodes(f);
  ui.keyInput.value = oneTimeSecret;
  const pending = f.view.startDiscovery();
  await flush();
  assert.equal(discoverCalls(f).length, 1);
  ui.cancel.onclick();
  assert.equal(ui.dialog.open, false);
  assert.equal(ui.keyInput.value, '');
  assert.match(f.node('settings-status').textContent, /已取消模型发现的本地等待/);
  late.resolve(success('legacy', [row('late-model', 'Late Model')]));
  await pending;
  assert.equal(ui.dialog.open, false);
  assert.equal(ui.list.childNodes.length, 0);
  assert.equal(f.view.discoveryState(), null);
  assert.equal(f.view.draft().providers[0].models.length, 1, 'late result must not change the draft');
  assert.equal(discoverCalls(f).length, 1, 'cancel must not retry');
});

test('editing the target invalidates an in-flight discovery and late results', async t => {
  const late = deferred();
  const f = fixture(t, {discover: () => late.promise});
  await f.view.load();
  const key = providerKey(f);
  f.view.updateProviderField(key, 'base_url', 'https://api.example.com/v2');
  f.view.openDiscovery(key);
  const ui = discoveryNodes(f);
  ui.keyInput.value = oneTimeSecret;
  const pending = f.view.startDiscovery();
  await flush();
  f.view.updateProviderField(key, 'base_url', 'https://api.example.com/v3');
  assert.equal(ui.dialog.open, false, 'target edit closes the discovery dialog');
  assert.match(f.node('settings-status').textContent, /目标已编辑/);
  late.resolve(success('legacy', [row('stale-model', 'Stale Model')]));
  await pending;
  assert.equal(ui.list.childNodes.length, 0);
  assert.equal(f.view.draft().providers[0].base_url, 'https://api.example.com/v3');
  assert.equal(f.view.draft().providers[0].models.length, 1);
});

test('reconnect epoch invalidates a pending discovery while already-rendered candidates stay', async t => {
  const late = deferred();
  const f = fixture(t, {discover: () => late.promise});
  await f.view.load();
  const key = providerKey(f);
  f.view.updateProviderField(key, 'base_url', 'https://api.example.com/v2');
  f.view.openDiscovery(key);
  const ui = discoveryNodes(f);
  ui.keyInput.value = oneTimeSecret;
  const pending = f.view.startDiscovery();
  await flush();
  f.state.connectionEpoch = (f.state.connectionEpoch ?? 0) + 1;
  f.view.sync();
  assert.equal(ui.dialog.open, true);
  assert.equal(ui.keyInput.value, '');
  assert.match(ui.status.textContent, /连接已重建/);
  late.resolve(success('legacy', [row('late-model', 'Late Model')]));
  await pending;
  assert.equal(ui.list.childNodes.length, 0);
  assert.equal(f.view.discoveryState().busy, false);
  assert.equal(ui.add.disabled, true);
  assert.equal(f.view.draft().providers[0].models.length, 1);
});

test('duplicate wire ids are disabled, local ids stay unique, default and revision are untouched', async t => {
  const rows = [row('deepseek-chat', 'Duplicate'), row('new-a', 'New A', 'default'),
    row('new-b', 'New B', 'default')];
  const f = fixture(t, {discover: () => success('legacy', rows)});
  await f.view.load();
  const beforeDefault = clone(f.view.draft().default);
  const key = providerKey(f);
  f.view.openDiscovery(key);
  await f.view.startDiscovery();
  const ui = discoveryNodes(f);
  const inputs = boxes(f);
  assert.equal(inputs.length, 3);
  assert.equal(inputs[0].disabled, true, 'existing wire_model must be disabled');
  assert.equal(inputs[1].disabled, false);
  assert.equal(inputs[2].disabled, false);
  select(inputs[0]);
  assert.equal(ui.add.disabled, true, 'disabled duplicate cannot be selected');
  select(inputs[1]);
  select(inputs[2]);
  assert.equal(ui.add.disabled, false);
  assert.equal(ui.add.textContent, '加入草稿（2）');
  assert.equal(f.view.addDiscoverySelection(), true);
  const provider = f.view.draft().providers[0];
  assert.equal(provider.models.length, 3);
  const ids = provider.models.map(model => model.id);
  assert.equal(new Set(ids).size, ids.length);
  assert.deepEqual(provider.models.slice(1).map(model => model.id), ['default-2', 'default-3']);
  assert.deepEqual(provider.models.slice(1).map(model => model.wire_model), ['new-a', 'new-b']);
  assert.deepEqual(f.view.draft().default, beforeDefault, 'default selection must not change');
  assert.equal(f.calls.some(call => call.method === 'provider.settings.save'), false,
    'discovery merge must not auto-save');
  await f.view.save();
  const save = f.calls.filter(call => call.method === 'provider.settings.save').at(-1);
  assert.equal(save.params.expected_revision, 'a'.repeat(64));
  assert.deepEqual(save.params.catalog.default, beforeDefault);
  assert.equal(Object.keys(Object.values(save.params.catalog.providers)[0].models).length, 3);
  const savedKey = providerKey(f);
  f.view.openDiscovery(savedKey);
  await f.view.startDiscovery();
  assert.deepEqual(boxes(f).map(box => box.disabled), [true, true, true],
    'all now-existing wire ids stay disabled after a fresh load');
});

test('a suggested id collision stays within the Core byte limit', async t => {
  const longId = 'm'.repeat(128);
  const f = fixture(t, {discover: () => success('legacy', [row('fresh-model', 'Fresh', longId)])});
  await f.view.load();
  const key = providerKey(f);
  const existing = f.view.draft().providers[0].models[0];
  f.view.updateModelField(key, existing.key, 'id', longId);
  const beforeDefault = clone(f.view.draft().default);
  f.view.openDiscovery(key);
  await f.view.startDiscovery();
  select(boxes(f)[0]);
  assert.equal(f.view.addDiscoverySelection(), true);
  const added = f.view.draft().providers[0].models[1];
  assert.equal(added.id.length, 128);
  assert.equal(added.id.endsWith('-2'), true);
  assert.notEqual(added.id, longId);
  assert.deepEqual(f.view.draft().default, beforeDefault);
});

test('merge uses the Core model template and never infers capabilities from names', async t => {
  const f = fixture(t, {discover: () => success('legacy', [row('o3-vision-thinking-1m', 'Vision 1M')])});
  await f.view.load();
  const key = providerKey(f);
  f.view.openDiscovery(key);
  await f.view.startDiscovery();
  select(boxes(f)[0]);
  assert.equal(f.view.addDiscoverySelection(), true);
  const model = f.view.draft().providers[0].models.at(-1);
  assert.equal(model.wire_model, 'o3-vision-thinking-1m');
  assert.equal(model.label, 'Vision 1M');
  assert.equal(model.vision, false);
  assert.equal(model.thinking, false);
  assert.equal(model.context_window, '32768');
  assert.equal(model.max_output_tokens, '');
  assert.equal(model.tools, true);
  assert.equal(Object.hasOwn(model.extra, 'vision_enabled'), false);
});

test('Anthropic discovery cannot opt a model into empty-signature replay', async t => {
  const field = 'anthropic_allow_empty_signature';
  const catalog = clone(editable);
  catalog.providers.legacy.profile = 'anthropic_messages';
  const defaults = {...providerDefaults, model: {...providerDefaults.model, [field]: true}};
  const candidate = {...row('fresh-model', 'Fresh Model'), [field]: true};
  const f = fixture(t, {catalog, defaults,
    discover: () => ({...success('legacy', [candidate]), profile: 'anthropic_messages'})});
  await f.view.load();
  f.view.openDiscovery(providerKey(f));
  await f.view.startDiscovery();
  select(boxes(f)[0]);
  assert.equal(f.view.addDiscoverySelection(), true);
  const added = f.view.draft().providers[0].models.at(-1);
  assert.equal(added.wire_model, 'fresh-model');
  assert.equal(added.extra[field], false);
  await f.view.save();
  const save = f.calls.find(call => call.method === 'provider.settings.save');
  assert.equal(save?.params.catalog.providers.legacy.models[added.id][field], false);
});

test('missing Core model template blocks merge without inventing local defaults', async t => {
  const f = fixture(t, {defaults: null, discover: () => success()});
  await f.view.load();
  const key = providerKey(f);
  f.view.openDiscovery(key);
  await f.view.startDiscovery();
  const ui = discoveryNodes(f);
  select(boxes(f)[0]);
  assert.equal(ui.add.disabled, true);
  assert.match(ui.addNote.textContent, /未提供默认模型模板/);
  assert.equal(f.view.addDiscoverySelection(), false);
  assert.equal(f.view.draft().providers[0].models.length, 1);
});

test('candidate labels are text-only and Core-suggested ids stay safe', async t => {
  const hostile = '<img src=x onerror=window.__discoveryXss=1>';
  const f = fixture(t, {discover: () => success('legacy', [
    row(hostile, '<script>alert(1)</script>', 'hostile-wire'),
    row('safe-wire', hostile, 'safe-wire'),
  ])});
  await f.view.load();
  const key = providerKey(f);
  f.view.openDiscovery(key);
  await f.view.startDiscovery();
  const list = f.node('settings-discovery-list');
  const tags = descendants(list).map(item => item.tagName);
  assert.equal(tags.includes('IMG'), false);
  assert.equal(tags.includes('SCRIPT'), false);
  assert.ok(list.textContent.includes('<script>alert(1)</script>'), 'hostile text stays literal text');
  const inputs = boxes(f);
  select(inputs[0]);
  assert.equal(f.view.addDiscoverySelection(), true);
  const models = f.view.draft().providers[0].models;
  const added = models.find(model => model.wire_model === hostile);
  assert.ok(added, 'exact wire_model is preserved as data');
  assert.match(added.id, /^[A-Za-z0-9_.-]+$/);
  assert.equal(added.id.includes('<'), false);
  assert.equal(added.label, '<script>alert(1)</script>');
  assert.equal(globalThis.__discoveryXss, undefined);
});

test('empty results and truncated pages are rendered explicitly and add stays gated', async t => {
  const f = fixture(t, {discover: () => ({provider_id: 'legacy', profile: 'open_ai',
    models: [], truncated: false, pages: 1})});
  await f.view.load();
  const key = providerKey(f);
  f.view.openDiscovery(key);
  await f.view.startDiscovery();
  const ui = discoveryNodes(f);
  assert.equal(ui.empty.hidden, false);
  assert.equal(ui.empty.textContent, '未发现可用模型');
  assert.equal(ui.status.textContent, '');
  assert.equal(ui.add.disabled, true);
  assert.equal(ui.list.childNodes.length, 0);
  f.view.cancelDiscovery();

  const g = fixture(t, {discover: () => ({provider_id: 'legacy', profile: 'open_ai',
    models: [row('a-model', 'A Model'), row('b-model', 'B Model')], truncated: true, pages: 8})});
  await g.view.load();
  g.view.openDiscovery(providerKey(g));
  await g.view.startDiscovery();
  const ui2 = discoveryNodes(g);
  assert.equal(ui2.truncated.hidden, false);
  assert.match(ui2.truncated.textContent, /截断/);
  assert.equal(ui2.meta.textContent, '', 'do not repeat the truncation notice or show transport data');
  select(boxes(g)[0]);
  assert.equal(ui2.add.disabled, false);
});

test('malformed discovery responses are rejected with static errors and no candidates', async t => {
  const cases = [
    ['null', null, /必须是 JSON 对象/],
    ['missing models', {provider_id: 'legacy', profile: 'open_ai'}, /缺少 models/],
    ['missing provider id', {models: []}, /provider_id 不合法/],
    ['bad rows', {provider_id: 'legacy', models: [{wire_model: '', display_name: 'x', suggested_id: 'x'}]}, /模型条目不合法/],
    ['mismatched provider', {provider_id: 'other', profile: 'open_ai', models: []}, /provider_id\/profile/],
  ];
  for (const [label, result, pattern] of cases) {
    const f = fixture(t, {discover: () => result});
    await f.view.load();
    f.view.openDiscovery(providerKey(f));
    await f.view.startDiscovery();
    const ui = discoveryNodes(f);
    assert.match(ui.status.textContent, pattern, label);
    assert.equal(ui.status.className, 'status is-error', label);
    assert.equal(ui.list.childNodes.length, 0, label);
    assert.equal(ui.add.disabled, true, label);
    assert.equal(ui.keyInput.value, '', label);
    assert.equal(f.view.draft().providers[0].models.length, 1, label);
    assert.equal(f.calls.some(call => call.method === 'provider.settings.save'), false, label);
    f.view.clear();
  }
});

test('partially invalid rows are counted while valid candidates remain usable', async t => {
  const f = fixture(t, {discover: () => ({provider_id: 'legacy', profile: 'open_ai',
    models: [{wire_model: '', display_name: 'bad'},
      row('good-model', 'Good Model'),
      {wire_model: 'other\u0001bad', display_name: 'bad', suggested_id: 'x'}],
    truncated: false, pages: 1})});
  await f.view.load();
  f.view.openDiscovery(providerKey(f));
  await f.view.startDiscovery();
  const ui = discoveryNodes(f);
  assert.equal(boxes(f).length, 1);
  assert.match(ui.meta.textContent, /已忽略 2 条无效结果/);
  select(boxes(f)[0]);
  assert.equal(f.view.addDiscoverySelection(), true);
});

test('a discovery response with a mismatched profile fails closed', async t => {
  const f = fixture(t, {discover: () => ({...success(), profile: 'anthropic_messages'})});
  await f.view.load();
  f.view.openDiscovery(providerKey(f));
  const completed = await f.view.startDiscovery();
  const ui = discoveryNodes(f);
  assert.equal(completed, false);
  assert.equal(f.view.discoveryState().failed, true);
  assert.equal(f.view.discoveryState().models.length, 0);
  assert.match(ui.status.textContent, /provider_id\/profile/);
  assert.equal(ui.add.disabled, true);
});

test('discovery capability loss closes the dialog and cannot repopulate it late', async t => {
  const late = deferred();
  const f = fixture(t, {discover: () => late.promise});
  await f.view.load();
  const key = providerKey(f);
  f.view.updateProviderField(key, 'base_url', 'https://api.example.com/v2');
  f.view.openDiscovery(key);
  const ui = discoveryNodes(f);
  ui.keyInput.value = oneTimeSecret;
  const pending = f.view.startDiscovery();
  await flush();
  f.state.capabilities.delete(MODEL_DISCOVERY_CAPABILITY);
  f.view.sync();
  assert.equal(ui.dialog.open, false);
  assert.equal(f.node('settings-status').textContent.includes('不再声明 provider.models.discover'), true);
  assert.equal(providerButton(f, providerKey(f)).disabled, true);
  late.resolve(success('legacy', [row('late-model', 'Late Model')]));
  await pending;
  assert.equal(f.view.discoveryState(), null);
  assert.equal(ui.list.childNodes.length, 0);
  assert.equal(ui.keyInput.value, '');
  await f.view.save();
  assert.ok(f.calls.some(call => call.method === 'provider.settings.save'),
    'provider settings remain usable after discovery capability loss');
});

test('normalizeDiscoveryResult dedupes, bounds, truncates and sanitizes metadata', () => {
  const longId = 'm'.repeat(200);
  const result = {
    provider_id: 'legacy', profile: 'open_ai', truncated: false, pages: 7,
    models: [
      row('dup', 'First', 'dup-id'), row('dup', 'Second', 'other'),
      row(longId, 'Long', 'long-id'),
      {wire_model: 'ctrl\u0000', display_name: 'bad', suggested_id: 'x'},
      row('safe', 'x'.repeat(600), 'bad id!'),
      row('fallback', 'x'.repeat(600), 'fallback-id'),
    ],
  };
  const normalized = normalizeDiscoveryResult(result, {maxIdBytes: 128});
  assert.equal(normalized.provider_id, 'legacy');
  assert.deepEqual(normalized.models.map(model => model.wire_model), ['dup', longId, 'fallback']);
  assert.equal(normalized.models[0].display_name, 'First');
  assert.equal(normalized.models[1].suggested_id, 'long-id');
  assert.equal(normalized.models[2].display_name, 'fallback', 'oversized display name falls back to wire id');
  assert.equal(normalized.models[2].suggested_id, 'fallback-id');
  assert.equal(normalized.pages, 7);
  assert.equal(normalized.truncated, false);
  assert.equal(normalized.invalid_rows, 2);
  const many = {provider_id: 'legacy', models: Array.from({length: 1030},
    (_, index) => row('model-' + index)), truncated: false, pages: 2};
  const capped = normalizeDiscoveryResult(many, {maxIdBytes: 128});
  assert.equal(capped.models.length, 1024);
  assert.equal(capped.truncated, true);
});

test('static HTML and CSS expose the explicit discovery surface without inline script', () => {
  assert.equal(SETTINGS_CAPABILITIES.includes(MODEL_DISCOVERY_CAPABILITY), false,
    'discovery must remain independent from provider.settings.* capabilities');
  assert.equal(MODEL_DISCOVERY_CAPABILITY, 'provider.models.discover');
  const html = readFileSync(new URL('../../static/index.html', import.meta.url), 'utf8');
  for (const id of ['settings-discovery-dialog', 'settings-discovery-title', 'settings-discovery-key',
    'settings-discovery-start', 'settings-discovery-cancel', 'settings-discovery-add',
    'settings-discovery-list', 'settings-discovery-empty', 'settings-discovery-truncated',
    'settings-discovery-status']) {
    assert.match(html, new RegExp('id="' + id + '"'), 'missing ' + id);
  }
  for (const text of ['一次性 API 密钥', '不保存', '加入草稿', '保存服务商后生效']) {
    assert.ok(html.includes(text), 'missing discovery copy ' + text);
  }
  for (const id of ['settings-discovery-dialog', 'settings-discovery-key', 'settings-discovery-start',
    'settings-discovery-add', 'settings-discovery-list']) {
    assert.equal((html.match(new RegExp('id="' + id + '"', 'g')) ?? []).length, 1,
      'discovery id must be unique: ' + id);
  }
  assert.match(html, /id="settings-discovery-key"[^>]*type="password"/);
  assert.match(html, /id="settings-discovery-key"[^>]*autocomplete="new-password"/);
  assert.match(html, /id="settings-discovery-add"[^>]*disabled/);
  assert.doesNotMatch(html, /<dialog[^>]*id="settings-discovery-dialog"[^>]*onclick=/i);
  const css = readFileSync(new URL('../../static/styles.css', import.meta.url), 'utf8');
  for (const needle of ['.settings-discovery-dialog', '.settings-discovery-list',
    '.settings-discovery-item', '.settings-discovery-name', 'overflow-wrap:anywhere',
    '@media(max-width:700px)']) {
    assert.ok(css.includes(needle), 'missing discovery CSS ' + needle);
  }
  const source = readFileSync(new URL('../../static/views/settings.mjs', import.meta.url), 'utf8');
  assert.match(source, /不支持发现模型/);
  assert.match(source, /发现模型/);
  assert.doesNotMatch(source, /provider\.test/);
  const stateSource = readFileSync(new URL('../../static/state.mjs', import.meta.url), 'utf8');
  assert.match(stateSource, /connectionEpoch/);
  const eventsSource = readFileSync(new URL('../../static/events.mjs', import.meta.url), 'utf8');
  assert.match(eventsSource, /state\.connectionEpoch/);
});
