import test from 'node:test';
import assert from 'node:assert/strict';
import {createState,HARNESS_CAPABILITIES} from '../../static/state.mjs';
import {createSettingsView, fromEditableCatalog, toEditableCatalog, validateDraft, emptyModelDraft,
  suggestedOutputTokens, SETTINGS_CAPABILITIES} from '../../static/views/settings.mjs';
import {isRevisionConflict} from '../../static/rpc.mjs';
import {Node, descendants} from './fake-dom.mjs';

const clone = value => JSON.parse(JSON.stringify(value));
const providerLimits = {max_providers: 128, max_models: 1024, max_id_bytes: 128,
  max_label_bytes: 512, max_base_url_bytes: 4096, max_api_key_file_bytes: 4096,
  max_timeout_ms: 86400000, max_tokens: 16777216, max_levels: 32};
const providerDefaults = {
  provider: {name: '', enabled: true, profile: 'deep_seek', base_url: 'https://api.deepseek.com',
    api_key_env: 'PA_PROVIDER_API_KEY', api_key_file: '', connect_timeout_ms: 10000,
    idle_timeout_ms: 30000, total_timeout_ms: 120000, headers: {}, proxy: null},
  model: {wire_model: 'deepseek-flash', label: '', enabled: true, context_window: 32768,
    max_output_tokens: 4096, output_tokens: null, vision: false, vision_enabled: false,
    thinking: false, thinking_levels: [], default_thinking_level: null, thinking_level_map: {}, tools: true},
};

const editable = {
  default: {provider_id: 'legacy', model_id: 'default'},
  providers: {
    legacy: {name: 'Legacy provider', enabled: true, profile: 'deep_seek',
      base_url: 'https://api.deepseek.com', api_key_env: 'PA_PROVIDER_API_KEY',
      api_key_file: '/run/secrets/fake-provider.key',
      connect_timeout_ms: 10000, idle_timeout_ms: 30000, total_timeout_ms: 120000,
      headers: {'X-Org': {value_env: 'ORG_ENV'}, 'X-Trace': {value_env: 'TRACE_ENV'}},
      proxy: {url_env: 'HTTPS_PROXY'},
      models: {default: {wire_model: 'deepseek-chat', label: 'DeepSeek Chat', enabled: true,
        context_window: 65536, max_output_tokens: 8192, output_tokens: 4096,
        vision: false, vision_enabled: false, thinking: true,
        thinking_levels: ['none', 'low', 'high', 'max'], default_thinking_level: 'high',
        thinking_level_map: {high: {thinking: true, reasoning_effort: 'high'}}, tools: true}}},
  },
};
const sanitized = {
  default: {provider_id: 'legacy', model_id: 'default'},
  providers: {legacy: {name: 'Legacy provider', enabled: true, profile: 'deep_seek',
    base_url: '[redacted; use configured endpoint]', api_key_env: 'PA_PROVIDER_API_KEY',
    api_key_file_configured: true,
    connect_timeout_ms: 10000, idle_timeout_ms: 30000, total_timeout_ms: 120000,
    transport: {headers: {}, proxy: null},
    models: {default: {wire_model: 'deepseek-chat', label: 'DeepSeek Chat', enabled: true,
      capabilities: {context_window: 65536, max_output_tokens: 8192, vision: false,
        thinking: true, thinking_levels: ['none', 'low', 'high', 'max'],
        default_thinking_level: 'high', tools: true},
      output_tokens: 4096, vision_enabled: false, thinking_level_map: {}}}}},
};
let providerSavedState = false;
function defaultHandler(method) {
  if (method === 'provider.settings.get') return {catalog: clone(editable), source: providerSavedState ? 'settings' : 'config', settings_file: 'provider-catalog.json', defaults: clone(providerDefaults), limits: clone(providerLimits)};
  if (method === 'provider.settings.save') { providerSavedState = true; return {catalog: clone(sanitized), source: 'settings', defaults: clone(providerDefaults), limits: clone(providerLimits)}; }
  if (method === 'provider.settings.reset') { providerSavedState = false; return {catalog: clone(sanitized), source: 'config', defaults: clone(providerDefaults), limits: clone(providerLimits)}; }
  throw new Error('Unexpected RPC ' + method);
}
function fixture(t, handler = defaultHandler, {capabilities = [...SETTINGS_CAPABILITIES], authenticated = true, probeProvider = null, onProviderPluginsChanged} = {}) {
  if (handler === defaultHandler) providerSavedState = false;
  const nodes = new Map();
  const node = id => {
    if (!nodes.has(id)) {
      const created = new Node('div');
      Object.assign(created, {value: '', disabled: false, hidden: false, checked: false, open: false});
      if (id === 'settings-dialog') {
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
        // The fake Node stores text in `value`; retain the visible label after
        // option() overwrites `value` with the machine value.
        let label = '';
        Object.defineProperty(created, 'textContent', {configurable: true,
          get: () => label,
          set: value => { label = String(value); created.childNodes = []; }});
      }
      return created;
    },
    createTextNode: value => new Node('#text', String(value)),
    querySelector: selector => selector === '#settings-dialog > .settings-body' ? node('settings-body')
      : selector === '.settings-body' ? node('team-observer-body') : null,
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
  const calls = [], errors = [], refreshed = [];
  const rpc = {async call(method, params) { calls.push({method, params}); return handler(method, params, calls); }};
  const view = createSettingsView(state, {
    rpc,
    onProviderPluginsChanged,
    refreshCatalog: catalog => refreshed.push(catalog),
    probeProvider,
    canProbeProvider: () => Boolean(probeProvider),
    onError(error, target) {
      errors.push(error);
      const targetNode = node(target);
      targetNode.textContent = String(error?.message ?? error);
      targetNode.className = 'status is-error';
    },
  });
  return {state, view, calls, errors, refreshed, node, nodes};
}
function mutated(mutator) {
  const draft = fromEditableCatalog(clone(editable));
  mutator(draft);
  return validateDraft(draft, providerLimits);
}

test('adapter metadata follows selected protocol without changing declarations or save payload', async t => {
  let saved;
  const metadata={version:1,scope:'adapter_implementation',unsupported_behavior:'reject',profiles:[
    {profile:'deep_seek',text_input:true,function_tools:true,multiple_function_calls:true,image_input:false,
      structured_output:false,thinking:{mode:'deepseek',efforts:['none','low','high','max']},
      continuation:{state:'reasoning_content',instructions:'reproject',tools:'reproject',effort:'reproject',compaction:'text'}},
    {profile:'anthropic_messages',text_input:true,function_tools:true,multiple_function_calls:true,image_input:false,
      structured_output:false,thinking:{mode:'anthropic_thinking',efforts:['high']},
      continuation:{state:'signed_blocks',instructions:'blocked',tools:'blocked',effort:'blocked',compaction:'blocked'}},
  ]};
  const f=fixture(t,(method,params)=>{
    if(method==='provider.settings.get')return {...defaultHandler(method),adapter_capabilities:metadata};
    if(method==='provider.settings.save')saved=clone(params);
    return defaultHandler(method);
  });
  await f.view.load();
  const original=toEditableCatalog(f.view.draft()),provider=f.view.draft().providers[0];
  assert.ok(f.node('settings-providers').textContent.includes('显式开关与思考挡位'));
  f.view.updateProviderField(provider.key,'profile','anthropic_messages');
  assert.ok(f.node('settings-providers').textContent.includes('显式自适应或手动预算'));
  assert.ok(!f.node('settings-providers').textContent.includes('显式开关与思考挡位'));
  f.view.updateProviderField(provider.key,'profile','deep_seek');
  assert.deepEqual(toEditableCatalog(f.view.draft()),original);
  f.view.updateProviderField(provider.key,'name','Edited');
  await f.view.save();
  assert.deepEqual(saved.catalog,{...original,providers:{...original.providers,legacy:{...original.providers.legacy,name:'Edited'}}});
  assert.equal(Object.hasOwn(saved,'adapter_capabilities'),false);
  assert.ok(f.calls.every(call=>['provider.settings.get','provider.settings.save'].includes(call.method)));
});

test('reloading an older Core removes adapter metadata instead of retaining stale support', async t => {
  let include=true;
  const metadata={version:1,scope:'adapter_implementation',unsupported_behavior:'reject',profiles:[{
    profile:'deep_seek',text_input:true,function_tools:true,multiple_function_calls:true,image_input:false,
    structured_output:false,thinking:{mode:'deepseek',efforts:['high']},
    continuation:{state:'reasoning_content',instructions:'reproject',tools:'reproject',effort:'reproject',compaction:'text'},
  }]};
  const f=fixture(t,method=>({...defaultHandler(method),...(include?{adapter_capabilities:metadata}:{})}));
  await f.view.load();
  assert.ok(f.node('settings-providers').textContent.includes('接入能力与限制'));
  const before=toEditableCatalog(f.view.draft());include=false;
  await f.view.load();
  assert.ok(!f.node('settings-providers').textContent.includes('接入能力与限制'));
  assert.deepEqual(toEditableCatalog(f.view.draft()),before);
});

test('reconnection clears adapter support and ignores late settings reads from the old connection', async t => {
  let release,delay=false;
  const metadata={version:1,scope:'adapter_implementation',unsupported_behavior:'reject',profiles:[{
    profile:'deep_seek',text_input:true,function_tools:true,multiple_function_calls:true,image_input:false,
    structured_output:false,thinking:{mode:'deepseek',efforts:['high']},
    continuation:{state:'reasoning_content',instructions:'reproject',tools:'reproject',effort:'reproject',compaction:'text'},
  }]};
  const f=fixture(t,method=>{
    if(delay)return new Promise(resolve=>{release=()=>resolve({...defaultHandler(method),adapter_capabilities:metadata});});
    return {...defaultHandler(method),adapter_capabilities:metadata};
  });
  await f.view.load();f.view.sync();
  const before=toEditableCatalog(f.view.draft());
  assert.ok(f.node('settings-providers').textContent.includes('接入能力与限制'));
  delay=true;const pending=f.view.load();
  f.state.connectionEpoch=(f.state.connectionEpoch??0)+1;f.view.sync();
  assert.ok(!f.node('settings-providers').textContent.includes('接入能力与限制'));
  release();await pending;
  assert.ok(!f.node('settings-providers').textContent.includes('接入能力与限制'));
  assert.deepEqual(toEditableCatalog(f.view.draft()),before);
  const calls=f.calls.length;
  await f.view.save();
  assert.equal(f.calls.length,calls,'must refresh the connection revision before writing');
  delay=false;await f.view.load();
  assert.ok(f.node('settings-providers').textContent.includes('接入能力与限制'));
  assert.ok(f.calls.every(call=>call.method==='provider.settings.get'));
});

test('Provider save follows edits, reverts, and pending write-only credentials', async t => {
  const f = fixture(t, defaultHandler, {capabilities: [...SETTINGS_CAPABILITIES, 'provider.settings.credentials']});
  await f.view.open();
  const save = f.node('settings-save'), key = f.view.draft().providers[0].key;
  const fields = descendants(f.node('settings-providers'));
  const name = fields.find(node => node.id === 'settings-provider-' + key + '-name');
  const apiKey = fields.find(node => node.id === 'settings-provider-' + key + '-api-key');
  const original = name.value;
  assert.equal(save.disabled, true, 'an unchanged catalog cannot be saved');
  assert.equal(f.node('settings-reset').disabled, false, 'reset is a separate operation');
  name.value = 'Edited provider'; name.oninput({target:name});
  assert.equal(save.disabled, false);
  name.value = original; name.oninput({target:name});
  assert.equal(save.disabled, true);
  apiKey.value = 'synthetic-one-time-key'; apiKey.oninput({target:apiKey});
  assert.equal(save.disabled, false, 'credential-only changes still enable save');
  apiKey.value = ''; apiKey.oninput({target:apiKey});
  assert.equal(save.disabled, true);
  assert.equal(f.view.hasDirty(), false);
  assert.deepEqual(f.calls.map(call => call.method), ['provider.settings.get']);
});

test('provider settings show actionable cleanup warnings from Core', async t => {
  const f = fixture(t, method => ({...defaultHandler(method), warnings:['provider_key_cleanup_pending']}));
  await f.view.open();
  assert.equal(f.node('settings-provider-warnings').hidden, false);
  assert.match(f.node('settings-provider-warnings').textContent, /当前配置已生效/);
  assert.match(f.node('settings-provider-warnings').textContent, /再次保存或重置/);
  assert.equal(f.node('settings-save').disabled, false, 'the existing cleanup retry can save an unchanged catalog');
});

test('the fallback catalog can overwrite a known invalid settings file', async t => {
  const f = fixture(t, method => ({...defaultHandler(method), warnings:['provider_settings_file_invalid']}));
  await f.view.open();
  assert.equal(f.view.hasDirty(), false);
  assert.equal(f.node('settings-save').disabled, false, 'the warned recovery write is not a no-op');
});

test('committed cleanup warnings survive a failed settings refresh after save or reset', async t => {
  for (const action of ['save', 'reset']) {
    await t.test(action, async t => {
      let committed = false;
      const f = fixture(t, method => {
        if (method === 'provider.settings.get' && committed) throw new Error('refresh unavailable');
        const result = defaultHandler(method);
        if (method === 'provider.settings.' + action) {
          committed = true;
          return {...result, warnings:['provider_key_cleanup_pending']};
        }
        return result;
      });
      await f.view.open();
      await f.view[action]();
      assert.equal(committed, true);
      assert.equal(f.node('settings-provider-warnings').hidden, false);
      assert.match(f.node('settings-provider-warnings').textContent, /当前配置已生效/);
      assert.match(f.node('settings-provider-warnings').textContent, /再次保存或重置/);
      assert.match(f.node('settings-status').textContent, /回读失败|刷新失败/);
    });
  }
});
function profileSelect(f) {
  const key = f.view.draft().providers[0].key;
  const select = descendants(f.node('settings-providers'))
    .find(node => node.id === 'settings-provider-' + key + '-profile');
  assert.ok(select, 'profile select missing');
  const choices = select.childNodes.filter(node => node.tagName === 'OPTION');
  const options = choices.map(node => node.value);
  const labels = choices.map(node => node.textContent);
  return {select, options, labels};
}

test('editable catalog round trip preserves all contract and transport fields', () => {
  assert.deepEqual(toEditableCatalog(fromEditableCatalog(clone(editable))), editable);
});
test('editing a saved v2 provider retains its plugin route and account alias', () => {
  const catalog = clone(editable);
  Object.assign(catalog.providers.legacy, {profile:'open_ai', plugin:'fixture',
    provider_version:2, account_ref:'dev', api_key_env:'', api_key_file:''});
  const draft = fromEditableCatalog(catalog);
  draft.providers[0].name = 'Renamed';
  catalog.providers.legacy.name = 'Renamed';
  assert.deepEqual(toEditableCatalog(draft), catalog);
});
test('default catalog passes local validation', () => {
  assert.deepEqual(validateDraft(fromEditableCatalog(clone(editable)), providerLimits), []);
});

function dynamicCatalog(enabled = true) {
  const value = clone(editable);
  value.providers.legacy.profile = 'open_ai_responses';
  const model = value.providers.legacy.models.default;
  model.thinking_level_map = {high: {reasoning_effort: 'medium'}};
  model.responses_dynamic_tools = enabled;
  return value;
}
test('Responses dynamic tools preserve explicit opt-in and old-Core omission', () => {
  const value = dynamicCatalog();
  const draft = fromEditableCatalog(value);
  assert.deepEqual(toEditableCatalog(draft), value);
  assert.deepEqual(validateDraft(draft, providerLimits), []);
  draft.providers[0].profile = 'deep_seek';
  assert.ok(validateDraft(draft, providerLimits).some(error => error.includes('动态工具续接需要 open_ai_responses')));
  draft.providers[0].profile = 'open_ai_responses';
  draft.providers[0].models[0].default_thinking_level = '';
  assert.ok(validateDraft(draft, providerLimits).some(error => error.includes('映射了 reasoning_effort')));
  assert.equal(Object.hasOwn(toEditableCatalog(fromEditableCatalog(editable)).providers.legacy.models.default, 'responses_dynamic_tools'), false);
  assert.equal(Object.hasOwn(emptyModelDraft(providerDefaults.model).extra, 'responses_dynamic_tools'), false);
  assert.equal(emptyModelDraft({...providerDefaults.model, responses_dynamic_tools:true}).extra.responses_dynamic_tools, false);
});
test('Responses dynamic tool checkbox saves and reloads without model calls', async t => {
  let catalog = dynamicCatalog(false);
  catalog.providers.legacy.models.default.thinking_level_map.high.thinking = null;
  const defaults = clone(providerDefaults);
  defaults.model.responses_dynamic_tools = false;
  const f = fixture(t, (method, params) => {
    if (method === 'provider.settings.get') return {catalog:clone(catalog),source:'config',defaults,limits:providerLimits};
    if (method === 'provider.settings.save') { catalog=clone(params.catalog); return {catalog:clone(sanitized),source:'settings',defaults,limits:providerLimits}; }
    throw new Error('Unexpected RPC '+method);
  });
  await f.view.load();
  let provider = f.view.draft().providers[0];
  let model = provider.models[0];
  const checkbox = descendants(f.node('settings-providers')).find(node => node.id?.endsWith('-responses_dynamic_tools'));
  assert.ok(checkbox);
  assert.equal(checkbox.checked,false);
  f.view.updateModelField(provider.key,model.key,'responses_dynamic_tools',true);
  await f.view.save();
  assert.equal(catalog.providers.legacy.models.default.responses_dynamic_tools,true);
  assert.equal(f.view.draft().providers[0].models[0].extra.responses_dynamic_tools,true);
  provider=f.view.draft().providers[0]; model=provider.models[0];
  f.view.updateModelField(provider.key,model.key,'responses_dynamic_tools',false);
  await f.view.save();
  assert.equal(catalog.providers.legacy.models.default.responses_dynamic_tools,false);
  assert.ok(f.calls.every(call => ['provider.settings.get','provider.settings.save'].includes(call.method)));
});

const thinkingMatrix={version:1,scope:'adapter_implementation',profiles:[
  {profile:'open_ai_responses',thinking:{mode:'responses_effort',efforts:['low','medium','high','xhigh']}},
  {profile:'anthropic_messages',thinking:{mode:'anthropic_thinking',efforts:['low','high'],mapping:{modes:['adaptive','enabled'],budget_min_tokens:1024}}},
  {profile:'deep_seek',thinking:{mode:'deepseek',efforts:['none','low','high','max'],mapping:{implicit_efforts:['none','low','high','max']}}},
  {profile:'open_ai',thinking:{mode:'unsupported',efforts:[]}},
]};

function thinkingFixture(t, catalog, adapterCapabilities = thinkingMatrix) {
  const f=fixture(t,(method,params)=>{
    if(method==='provider.settings.get')return {catalog:clone(catalog),source:'config',defaults:providerDefaults,limits:providerLimits,adapter_capabilities:adapterCapabilities};
    if(method==='provider.settings.save'){catalog=clone(params.catalog);return {catalog:clone(sanitized),source:'settings',defaults:providerDefaults,limits:providerLimits};}
    throw Error('unexpected '+method);
  });
  const field=suffix=>descendants(f.node('settings-providers')).find(node=>node.id?.endsWith('-'+suffix));
  const select=(suffix,value)=>{const node=field(suffix);node.value=value;node.onchange({target:node});};
  return {f,field,select,model:()=>catalog.providers.legacy.models.default};
}

function manifestMatrix(levels = ['high', 'low']) {
  const profile = {...clone(thinkingMatrix.profiles[2]), text_input:true, function_tools:true, multiple_function_calls:true,
    structured_output:false, image_input:false,
    continuation:{state:'reasoning_content', instructions:'reproject', tools:'reproject', effort:'reproject', compaction:'text'}};
  const plugin = {...profile, id:'deepseek', web_search:true, web_extract:false,
    declared:{image_input:true, web_search:true, web_extract:true, thinking_levels:[...levels, 'future']},
    thinking:{mode:levels.length ? 'deepseek' : 'unsupported', efforts:levels, mapping:{implicit_efforts:levels}}};
  return {...thinkingMatrix, unsupported_behavior:'reject', profiles:[profile], plugins:[plugin]};
}

test('plugin account settings keep model editing but hide API credentials and HTTP actions', async t => {
  const catalog = clone(editable), matrix = clone(thinkingMatrix);
  matrix.plugins = [{id:'fixture',profile:'open_ai',web_search:true,web_extract:true,
    thinking:{mode:'unsupported',efforts:[]}}];
  Object.assign(catalog.providers.legacy, {profile:'open_ai', plugin:'fixture',
    provider_version:2, account_ref:'demo', api_key_env:'', api_key_file:''});
  const {f,field} = thinkingFixture(t,catalog,matrix);
  await f.view.load();
  assert.match(f.node('settings-providers').textContent,/插件账号 · demo/);
  assert.ok(field('wire_model'));
  for (const id of ['api-key','api_key_env','api_key_file','web_search','discover','test']) {
    assert.equal(field(id),undefined,id);
  }
});

test('a second semantic provider gets its own preset, search and effort choices', async t => {
  const matrix = clone(thinkingMatrix);
  matrix.plugins = [
    {id:'fixture',profile:'open_ai',default_base_url:'https://example.org/api',web_search:true,web_extract:true,
      thinking:{mode:'chat_effort',efforts:['medium'],mapping:{implicit_efforts:['medium']}}},
    {id:'plain',profile:'open_ai',web_search:false,web_extract:false,thinking:{mode:'unsupported',efforts:[]}},
  ];
  const {f,field} = thinkingFixture(t,editable,matrix);
  await f.view.load();
  f.view.addProviderPreset('plugin:fixture');
  const current = () => f.view.draft().providers.at(-1);
  assert.equal(current().base_url,'https://example.org/api');
  assert.equal(current().profile,'open_ai');
  assert.equal(current().plugin,'fixture');
  assert.match(field('web_search-label').textContent,/搜索与提取/);
  f.view.updateProviderField(current().key,'web_search',true);
  assert.equal(field('web_search_policy'),undefined);
  assert.equal(toEditableCatalog(f.view.draft()).providers.fixture.plugin,'fixture');
  f.view.updateProviderField(current().key,'plugin','plain');
  assert.equal(current().web_search,false);
  assert.equal(field('web_search'),undefined);
});

test('web extraction shares the selected search provider but never inherits its approval policy', async t => {
  const matrix = manifestMatrix(), catalog = clone(editable);
  matrix.plugins[0].web_extract = true;
  catalog.providers.legacy.web_search = true;
  const {f,field} = thinkingFixture(t,catalog,matrix);
  await f.view.load();
  assert.equal(field('web_extract'),undefined);
  assert.equal(field('web_search').checked,true);
  assert.match(field('web_search-label').textContent,/搜索与提取/);
  assert.match(field('web_search-help').textContent,/完整网址.*单独审批.*仅适用于搜索/);
  assert.match(f.node('settings-providers').textContent,/插件网页提取支持/);
  const provider = toEditableCatalog(f.view.draft()).providers.legacy;
  assert.equal(provider.web_search,true);
  assert.equal(Object.hasOwn(provider,'web_extract'),false);
});

test('switching plugin projects its actual capabilities and keeps the original model settings', async t => {
  const matrix = manifestMatrix(), catalog = clone(editable);
  matrix.profiles[0].image_input = true;
  catalog.providers.legacy.models.default.vision = true;
  const {f,field,select} = thinkingFixture(t, catalog, matrix);
  await f.view.load();
  const original = toEditableCatalog(f.view.draft());
  const efforts = () => field('effort-high').childNodes.map(option => option.value);
  assert.deepEqual(efforts(), ['', 'none', 'low', 'high', 'max']);
  assert.equal(field('vision_enabled').disabled, false);
  assert.ok(field('web_search'), 'independent of the selected chat plugin');
  assert.equal(field('web_extract'), undefined);
  select('plugin', 'deepseek');
  assert.deepEqual(efforts(), ['', 'high', 'low']);
  assert.equal(field('vision_enabled').disabled, true);
  assert.match(field('reasoning-status').textContent, /待补配置：none、max/);
  const table = descendants(f.node('settings-providers')).find(node => node.className?.includes('settings-adapter-capabilities'));
  assert.match(table.textContent, /图片输入插件已声明，当前未接入/);
  assert.match(table.textContent, /插件网页搜索支持插件网页提取插件已声明，当前未接入/);
  assert.match(table.textContent, /插件声明但未接入的挡位future/);
  await f.view.save();
  assert.match(f.node('settings-status').textContent, /挡位「none、max」/);
  select('plugin', '');
  assert.equal(field('vision_enabled').disabled, false);
  assert.deepEqual(toEditableCatalog(f.view.draft()), original);
});

test('an explicit empty manifest or a disabled plugin preserves saved fields on unrelated writes', async t => {
  for (const disabled of [false, true]) {
    const matrix = manifestMatrix([]), catalog = clone(editable);
    if (disabled) matrix.plugins = [];
    else matrix.plugins[0].web_search = false;
    Object.assign(catalog.providers.legacy, {plugin:'deepseek', web_search:true});
    const {f,field,model} = thinkingFixture(t, catalog, matrix);
    await f.view.load();
    const provider = f.view.draft().providers[0];
    assert.equal(field('plugin').value, 'deepseek');
    assert.equal(field('web_search').checked, true);
    assert.match(field('web_search-hint').textContent, /没有可用的搜索插件/);
    assert.equal(field('reasoning-thinking'), undefined);
    assert.match(field('reasoning-status').textContent, /已保留：none、low、high、max/);
    f.view.updateProviderField(provider.key, 'name', 'Unrelated edit');
    await f.view.save();
    const write = f.calls.find(call => call.method === 'provider.settings.save').params.catalog.providers.legacy;
    assert.equal(write.plugin, 'deepseek');
    assert.equal(write.web_search, true);
    assert.deepEqual(model().thinking_levels, catalog.providers.legacy.models.default.thinking_levels);
    assert.deepEqual(model().thinking_level_map, catalog.providers.legacy.models.default.thinking_level_map);
  }
});

test('activation checks actual plugin and search availability and validates only active model capabilities', () => {
  const matrix = manifestMatrix(), draft = fromEditableCatalog(clone(editable));
  const provider = draft.providers[0], model = provider.models[0];
  draft.default = null;
  provider.web_search = true;
  const errors = saved => validateDraft(draft, providerLimits, matrix, saved).join(' ');
  assert.equal(errors(), '', 'built-in chat stays independent of the search plugin');
  matrix.plugins[0].web_search = false;
  assert.match(errors(), /没有可用的网页搜索插件/);
  provider.web_search = false;
  provider.plugin = 'deepseek';
  model.vision = model.extra.vision_enabled = true;
  model.enabled = false;
  assert.equal(errors(), '');
  const saved = clone(draft);
  model.enabled = true;
  assert.match(errors(saved), /不支持图片输入/);
  assert.match(errors(saved), /挡位「none、max」/);
  assert.equal(errors(clone(draft)), '', 'unchanged existing model');
  matrix.plugins = [];
  model.extra.vision_enabled = false;
  assert.match(errors(saved), /预置插件未启用/, 'cannot activate a model on a missing plugin');
  assert.equal(errors(clone(draft)), '', 'an existing active model is preserved');
  provider.enabled = false;
  assert.equal(errors(), '');
  const paused = clone(draft);
  provider.enabled = true;
  assert.match(errors(paused), /预置插件未启用/);
});

test('new thinking levels inherit manifest order and use the effective effort of an alias', async t => {
  const matrix = manifestMatrix(), catalog = clone(editable);
  catalog.providers.legacy.plugin = 'deepseek';
  Object.assign(catalog.providers.legacy.models.default, {thinking:false, thinking_levels:[], thinking_level_map:{}, default_thinking_level:null});
  const {f,field} = thinkingFixture(t, catalog, matrix);
  await f.view.load();
  field('reasoning-thinking').onchange({target:{checked:true}});
  const draft = f.view.draft(), model = draft.providers[0].models[0];
  assert.equal(model.thinking_levels, 'high, low');
  assert.equal(model.default_thinking_level, 'high');
  model.thinking_levels = model.default_thinking_level = 'alias';
  model.thinking_level_mapText = JSON.stringify({alias:{reasoning_effort:'low'}});
  assert.deepEqual(validateDraft(draft, providerLimits, matrix), []);
  model.thinking_level_mapText = JSON.stringify({alias:{reasoning_effort:'future'}});
  assert.match(validateDraft(draft, providerLimits, matrix).join(' '), /挡位「alias」/);
  model.thinking_level_mapText = JSON.stringify({alias:{thinking:false}});
  assert.deepEqual(validateDraft(draft, providerLimits, manifestMatrix([])), []);
  model.thinking_level_mapText = JSON.stringify({alias:{thinking:true}});
  assert.match(validateDraft(draft, providerLimits, manifestMatrix(['none'])).join(' '), /挡位「alias」/);
  const off = thinkingFixture(t, catalog, manifestMatrix(['none']));
  await off.f.view.load();
  off.field('reasoning-thinking').onchange({target:{checked:true}});
  assert.deepEqual(off.field('mode-none').childNodes.map(option => option.value), ['', 'off']);
});

test('automatic default selection skips a saved model whose default effort is no longer available', async t => {
  const catalog = clone(editable);
  catalog.default = null;
  catalog.providers.legacy.plugin = 'deepseek';
  catalog.providers.legacy.models.second = {...catalog.providers.legacy.models.default, default_thinking_level:'low'};
  const {f} = thinkingFixture(t, catalog, manifestMatrix(['low']));
  await f.view.load();
  f.view.updateProviderField(f.view.draft().providers[0].key, 'name', 'Updated');
  await f.view.save();
  const write = f.calls.find(call => call.method === 'provider.settings.save');
  assert.equal(write.params.catalog.default.model_id, 'second');
});

test('an unavailable plugin cannot become the default, even without a default thinking level', () => {
  const saved = fromEditableCatalog(clone(editable)), matrix = {...manifestMatrix(), plugins:[]};
  const provider = saved.providers[0];
  provider.plugin = 'deepseek';
  provider.models[0].default_thinking_level = '';
  provider.models.push({...provider.models[0], id:'second'});
  const draft = clone(saved);
  assert.deepEqual(validateDraft(draft, providerLimits, matrix, saved), []);
  draft.default.model_id = 'second';
  assert.match(validateDraft(draft, providerLimits, matrix, saved).join(' '), /默认模型的预置插件未启用/);
});

test('a plugin change in another window gives actionable save errors and retains the draft', async t => {
  let code;
  const f = fixture(t, method => {
    if (method === 'provider.settings.save') throw Object.assign(Error('private details'), {code:-32020, data:{code}});
    return defaultHandler(method);
  });
  await f.view.load();
  f.view.updateProviderField(f.view.draft().providers[0].key, 'name', 'Keep these edits');
  for (const [reason, hint] of [['provider_plugin_unavailable', /启用插件/], ['provider_plugin_web_search', /网页搜索插件/],
    ['provider_plugin_thinking_level', /挡位映射/]]) {
    code = reason;
    await f.view.save();
    assert.match(f.node('settings-status').textContent, hint);
    assert.doesNotMatch(f.node('settings-status').textContent, /private details|provider_plugin/);
    assert.equal(f.view.draft().providers[0].name, 'Keep these edits');
  }
});

test('unavailable or narrowed plugins allow removing one stale level while retaining the others', () => {
  const saved = fromEditableCatalog(clone(editable));
  saved.providers[0].plugin = 'deepseek';
  saved.providers[0].models[0].vision = true;
  for (const matrix of [{...manifestMatrix(), plugins:[]}, manifestMatrix(['low'])]) {
    const draft = clone(saved), model = draft.providers[0].models[0];
    const errors = () => validateDraft(draft, providerLimits, matrix, saved).join(' ');
    model.thinking_levels = 'low, high, max';
    model.thinking_level_mapText = JSON.stringify({high:{reasoning_effort:'high', thinking:true}});
    assert.equal(errors(), '', 'removed none and reordered mapping keys');
    model.extra.vision_enabled = true;
    assert.match(errors(), /不支持图片输入/);
    model.extra.vision_enabled = false;
    model.default_thinking_level = 'max';
    assert.match(errors(), /挡位「max」/);
    model.default_thinking_level = '';
    assert.equal(errors(), '', 'clearing a stale default remains possible');
    model.thinking_levels += ', alias';
    model.thinking_level_mapText = JSON.stringify({high:{thinking:true, reasoning_effort:'high'}, alias:{reasoning_effort:'low'}});
    if (matrix.plugins.length) assert.equal(errors(), '', 'new valid mapping alongside stale levels');
    else assert.match(errors(), /挡位「alias」/);
    model.thinking_levels = 'low, high, max';
    model.thinking_level_mapText = JSON.stringify({high:{reasoning_effort:'max'}});
    assert.match(errors(), /挡位「high」/);
    model.thinking_level_mapText = '{}';
    assert.match(errors(), /挡位「high」/, 'switching to implicit mapping changes the effective effort');
    model.thinking_levels = 'low, max';
    assert.equal(errors(), '', 'removing the mapped level is allowed');
  }
});

test('provider plugin toggles refresh the active workspace even when provider settings were never loaded', async t => {
  let refreshes = 0;
  const plugin = {id:'deepseek', kind:'provider', name:'DeepSeek', enabled:true, installed:true,
    provides:{providers:[{id:'deepseek', protocol:'deep_seek'}]}};
  const f = fixture(t, method => {
    if (method === 'plugin.list') return {revision:1, plugins:[plugin]};
    if (method === 'plugin.disable') return {revision:2, plugin:{...plugin, enabled:false}};
    throw Error('unexpected ' + method);
  }, {capabilities:[...SETTINGS_CAPABILITIES, 'plugin.list', 'plugin.enable', 'plugin.disable'],
    onProviderPluginsChanged:() => { refreshes++; }});
  await f.view.open('ingress');
  const toggle = descendants(f.node('pm-list')).find(node => node.type === 'checkbox' && !node.disabled);
  assert.ok(toggle);
  refreshes = 0;
  toggle.checked = false;
  await toggle.onchange();
  assert.equal(refreshes, 1);
  assert.equal(f.view.draft(), null);
  assert.deepEqual(f.calls.map(row => row.method), ['plugin.list', 'plugin.disable']);
});

test('plugin refresh updates effective options without replacing the edited provider draft', async t => {
  const matrix = manifestMatrix(), catalog = clone(editable);
  catalog.providers.legacy.plugin = 'deepseek';
  let active = true, refreshes = 0;
  const f = fixture(t, method => {
    if (method === 'provider.settings.get') return {...defaultHandler(method), catalog:clone(catalog),
      adapter_capabilities:active ? matrix : {...matrix, plugins:[]}};
    if (method === 'plugin.list') return {revision:1, plugins:[], bundled:[], warnings:[]};
    throw Error('unexpected ' + method);
  }, {capabilities:[...SETTINGS_CAPABILITIES, 'plugin.list'], onProviderPluginsChanged:() => { refreshes++; }});
  f.view.open();
  await settle();
  const field = suffix => descendants(f.node('settings-providers')).find(node => node.id?.endsWith('-' + suffix));
  const provider = f.view.draft().providers[0];
  f.view.updateProviderField(provider.key, 'name', 'Unsaved');
  assert.ok(field('web_search'));
  active = false;
  await f.view.selectTab('ingress');
  await settle();
  assert.match(field('plugin').textContent, /未安装或未启用/);
  assert.equal(field('web_search'), undefined);
  active = true;
  await f.view.pluginManagerView.load();
  await settle();
  assert.ok(field('web_search'));
  assert.equal(f.view.draft().providers[0].name, 'Unsaved');
  assert.equal(refreshes, 2);
  assert.equal(f.view.hasDirty(), true);
  assert.deepEqual(f.errors, []);
});

test('manual model entry focuses the request name and only suggests IDs for untouched new models', async t => {
  const {f,field}=thinkingFixture(t,clone(editable)); await f.view.load();
  const provider=f.view.draft().providers[0], current=provider.models[0];
  const credential=field('api-key');
  f.view.addModel(provider.key);
  const added=provider.models.at(-1);
  const input=name=>field('model-'+added.key+'-'+name);
  function type(name,value) {
    const node=input(name); node.value=value; node.oninput({target:node});
  }
  assert.equal(field('api-key'),credential);
  assert.equal(input('wire_model').focused,true);
  assert.equal(input('vision_enabled').disabled,true);
  assert.equal(input('output_tokens').value,'');
  type('wire_model','default');
  assert.equal(added.id,'default-2');
  assert.equal(input('id').value,'default-2');
  type('wire_model','org/custom:latest');
  assert.equal(added.id,'org-custom-latest');
  assert.equal(added.wire_model,'org/custom:latest');
  type('id','pinned');
  type('wire_model','org/renamed');
  assert.equal(added.id,'pinned');
  type('label','本地名称');
  assert.match(input('summary').textContent,/本地名称.*pinned/);
  f.view.updateModelField(provider.key,current.key,'wire_model','other-server-name');
  assert.equal(current.id,'default');
  assert.equal(f.view.draft().default.model_id,'default');
  assert.equal(f.calls.length,1);
});

test('disabling thinking preserves aliases and manual budgets until saved, including across a provider redraw', async t => {
  const catalog=anthropicCatalog({type:'enabled',budget_tokens:1800});
  const model=catalog.providers.legacy.models.default;
  model.thinking_levels=['custom'];
  model.thinking_level_map={custom:model.thinking_level_map.high};
  model.default_thinking_level='custom';
  const a=thinkingFixture(t,catalog); await a.f.view.load();
  const setThinking=checked=>{
    const box=a.field('reasoning-thinking');box.checked=checked;box.onchange({target:box});
  };
  setThinking(false);
  const disabled=toEditableCatalog(a.f.view.draft()).providers.legacy.models.default;
  assert.equal(disabled.thinking,false);
  assert.deepEqual(disabled.thinking_level_map,{});
  assert.equal(disabled.default_thinking_level,null);
  a.select('profile','open_ai_responses');
  a.select('profile','anthropic_messages');
  setThinking(true);
  assert.deepEqual(toEditableCatalog(a.f.view.draft()).providers.legacy.models.default,model);
  assert.equal(a.field('budget-custom').value,'1800');
  assert.equal(a.f.view.hasDirty(),false);
});

test('a protocol change exposes model conflicts without rewriting mappings or enabling incompatible controls', async t => {
  const catalog=dynamicCatalog(true);
  const a=thinkingFixture(t,catalog); await a.f.view.load();
  const original=toEditableCatalog(a.f.view.draft()).providers.legacy.models.default;
  a.select('profile','anthropic_messages');
  assert.deepEqual(toEditableCatalog(a.f.view.draft()).providers.legacy.models.default,original);
  const issue=a.field('check-thinking');
  assert.equal(issue.hidden,false);
  issue.onclick();
  assert.equal(a.field('pane-thinking').getAttribute('aria-selected'),'true');
  a.field('check-advanced').onclick();
  assert.equal(a.field('pane-advanced').getAttribute('aria-selected'),'true');
  assert.equal(a.field('responses_dynamic_tools').checked,true);
  a.select('profile','open_ai_responses');
  assert.deepEqual(toEditableCatalog(a.f.view.draft()).providers.legacy.models.default,original);
  a.select('profile','open_ai');
  assert.match(a.field('check-thinking').textContent,/不支持/);
  a.field('reasoning-clear').onclick();
  assert.equal(a.field('check-thinking').hidden,true);
  a.field('reasoning-clear').onclick();
  assert.deepEqual(toEditableCatalog(a.f.view.draft()).providers.legacy.models.default,original);
  const flag=a.field('responses_dynamic_tools'); flag.checked=false; flag.onchange({target:flag});
  assert.equal(a.field('responses_dynamic_tools'),undefined);
  assert.equal(a.field('check-advanced'),undefined);
  assert.equal(a.f.calls.length,1);
});

test('editing the output budget immediately updates the thinking warning without rewriting the budget',async t=>{
  const a=thinkingFixture(t,anthropicCatalog({type:'enabled',budget_tokens:1800})); await a.f.view.load();
  const output=a.field('output_tokens');
  output.value='1800'; output.oninput({target:output});
  assert.match(a.field('reasoning-status').textContent,/小于当前输出预算 1800/);
  assert.equal(a.field('check-thinking').hidden,false);
  output.value='3000'; output.oninput({target:output});
  assert.equal(a.field('check-thinking').hidden,true);
  assert.equal(a.field('budget-high').value,'1800');
});

test('cancelling a protocol change preserves configured DeepSeek services',async t=>{
  const catalog=clone(editable);
  Object.assign(catalog.providers.legacy,{plugin:'deepseek',web_search:true});
  const a=thinkingFixture(t,catalog); await a.f.view.load();
  globalThis.confirm=()=>false;
  a.select('profile','open_ai_responses');
  assert.equal(a.field('profile').value,'deep_seek');
  assert.equal(a.f.view.draft().providers[0].web_search,true);
  assert.equal(a.f.view.draft().providers[0].plugin,'deepseek');
  assert.equal(a.f.view.hasDirty(),false);
});

test('Responses repairs invalid legacy booleans and adds same-name effort without editing JSON', async t => {
  const catalog=dynamicCatalog(false), original=catalog.providers.legacy.models.default;
  original.thinking_levels=['careful','high'];
  original.default_thinking_level='high';
  original.thinking_level_map={high:{thinking:true},careful:{reasoning_effort:'xhigh'}};
  assert.match(validateDraft(fromEditableCatalog(catalog),providerLimits).join('\n'),/挡位「high」缺少有效的 reasoning_effort/);
  const {f,field,select,model}=thinkingFixture(t,catalog);
  await f.view.load();
  assert.equal(field('thinking_level_mapText'),undefined);
  assert.match(field('reasoning-status').textContent,/已配为会话挡位：careful.*待补配置：high/);
  await f.view.save();
  assert.match(f.node('settings-status').textContent,/尚未配置有效的协议选项/);
  select('effort-high','high');
  field('reasoning-preset').value='low';field('reasoning-add-preset').onclick();
  select('default_thinking_level','low');
  assert.match(field('reasoning-status').textContent,/已配为会话挡位：careful、high、low/);
  assert.equal(f.calls.filter(row=>row.method!=='provider.settings.get').length,0);
  await f.view.save();
  assert.deepEqual(model().thinking_level_map,{careful:{reasoning_effort:'xhigh'},high:{reasoning_effort:'high'},low:{reasoning_effort:'low'}});
  assert.equal(model().default_thinking_level,'low');
});

test('typing a common ID prefills only an advertised effort and keeps saved aliases', async t => {
  const catalog=dynamicCatalog(false), original=catalog.providers.legacy.models.default;
  original.thinking_levels=['high','careful'];
  original.thinking_level_map={high:{reasoning_effort:'xhigh'},careful:{reasoning_effort:'medium'}};
  const {f,field}=thinkingFixture(t,catalog);
  await f.view.load();
  const draftModel=f.view.draft().providers[0].models[0];
  assert.equal(draftModel.thinking_levels,'high, careful');
  for (const id of ['high','low','max','new-alias']) {
    field('reasoning-alias').value=id;
    field('reasoning-add-alias').onclick();
  }
  assert.equal(field('effort-low').value,'low');
  assert.equal(field('effort-max').value,'');
  assert.equal(field('effort-new-alias').value,'');
  assert.equal(draftModel.thinking_levels,'high, careful, low, max, new-alias');
  assert.deepEqual(JSON.parse(draftModel.thinking_level_mapText),{
    high:{reasoning_effort:'xhigh'},careful:{reasoning_effort:'medium'},low:{reasoning_effort:'low'},
  });
  field('remove-max').onclick();
  assert.equal(field('effort-new-alias').focused,true);
  assert.equal(field('effort-max'),undefined);
});

const openAIEfforts = ['none','minimal','low','medium','high','xhigh','max'];
const openAIThinkingMatrix = {...thinkingMatrix, profiles: [
  {profile:'open_ai', thinking:{mode:'chat_effort',efforts:openAIEfforts,mapping:{implicit_efforts:openAIEfforts}}},
  {profile:'open_ai_responses', thinking:{mode:'responses_effort',efforts:openAIEfforts,mapping:{implicit_efforts:openAIEfforts}}},
]};

for (const profile of ['open_ai','open_ai_responses']) {
  test(profile+' saves declared standard levels by name and custom levels by explicit mapping', async t => {
    const catalog=dynamicCatalog(false), provider=catalog.providers.legacy;
    provider.profile=profile;
    Object.assign(provider.models.default, {thinking_levels:['medium'],default_thinking_level:null,thinking_level_map:{}});
    const {f,field,select,model}=thinkingFixture(t,catalog,openAIThinkingMatrix);
    await f.view.load();
    assert.equal(field('default_thinking_level').value,'');
    assert.equal(field('effort-medium').childNodes[0].textContent,'medium（协议默认）');
    if (profile==='open_ai_responses') assert.match(field('reasoning').textContent,/协议默认 none.*文本模式/);
    field('reasoning-preset').value='xhigh';field('reasoning-add-preset').onclick();
    field('reasoning-alias').value='careful';field('reasoning-add-alias').onclick();
    select('default_thinking_level','medium');
    await f.view.save();
    assert.equal(f.calls.some(call=>call.method==='provider.settings.save'),false);
    select('effort-careful','high');
    select('effort-medium','low');
    select('effort-medium','');
    assert.match(field('reasoning-status').textContent,/已配为会话挡位：medium、xhigh、careful/);
    await f.view.save();
    assert.deepEqual(model().thinking_level_map,{careful:{reasoning_effort:'high'}});
    assert.deepEqual(model().thinking_levels,['medium','xhigh','careful']);
    assert.equal(model().default_thinking_level,'medium');
  });
}

test('Responses with no advertised implicit efforts explains and keeps explicit mappings', async t => {
  const catalog=dynamicCatalog(false), model=catalog.providers.legacy.models.default;
  Object.assign(model,{thinking_levels:['high'],default_thinking_level:'high',thinking_level_map:{high:{reasoning_effort:'high'}}});
  const matrix={...thinkingMatrix,profiles:[{profile:'open_ai_responses',thinking:{
    mode:'responses_effort',efforts:['none','high'],mapping:{implicit_efforts:[]},
  }}]};
  const a=thinkingFixture(t,catalog,matrix); await a.f.view.load();
  const section=a.field('reasoning');
  assert.match(section.textContent,/每个挡位明确选择推理强度/);
  assert.doesNotMatch(section.textContent,/标准挡位默认同名映射|协议默认 none/);
  a.field('reasoning-preset').value='none'; a.field('reasoning-add-preset').onclick();
  assert.equal(a.field('effort-none').value,'none');
  a.select('default_thinking_level','none');
  await a.f.view.save();
  assert.deepEqual(a.model().thinking_level_map,{high:{reasoning_effort:'high'},none:{reasoning_effort:'none'}});
});

test('partial Responses capabilities do not advertise an implicit none', async t => {
  const catalog=dynamicCatalog(false);
  const matrix={...thinkingMatrix,profiles:[{profile:'open_ai_responses',thinking:{
    mode:'responses_effort',efforts:['none','high'],mapping:{implicit_efforts:['high']},
  }}]};
  const a=thinkingFixture(t,catalog,matrix); await a.f.view.load();
  const section=a.field('reasoning');
  assert.match(section.textContent,/可默认同名映射：high；/);
  assert.doesNotMatch(section.textContent,/协议默认 none/);
});

test('Responses implicit none cannot enable either protected continuation feature', () => {
  const catalog=dynamicCatalog(false), model=catalog.providers.legacy.models.default;
  Object.assign(model,{thinking_levels:['none','medium'],default_thinking_level:'none',thinking_level_map:{},responses_dynamic_tools:true,responses_configuration_updates:true});
  const validate=()=>validateDraft(fromEditableCatalog(catalog),providerLimits,openAIThinkingMatrix);
  assert.match(validate().join('\n'),/动态工具续接需要/);
  assert.match(validate().join('\n'),/思考挡位续接需要/);
  model.default_thinking_level='medium';
  assert.deepEqual(validate(),[]);
});

test('DeepSeek shows all four confirmed same-name efforts without overriding Core implicit switches', async t => {
  const catalog=clone(editable), model=catalog.providers.legacy.models.default;
  model.thinking_levels=[];model.thinking_level_map={};model.default_thinking_level=null;
  const {f,field}=thinkingFixture(t,catalog);
  await f.view.load();
  assert.equal(field('effort-high'),undefined);
  for (const id of ['none','low','high','max']) {
    const source=id==='max'?'preset':'alias';
    field('reasoning-'+source).value=id;field('reasoning-add-'+source).onclick();
    const effort=field('effort-'+id);
    assert.equal(effort.value,'');
    assert.equal(effort.childNodes[0].textContent,id+'（协议默认）');
  }
  const draftModel=f.view.draft().providers[0].models[0];
  assert.equal(draftModel.thinking_levels,'none, low, high, max');
  assert.deepEqual(JSON.parse(draftModel.thinking_level_mapText),{});
});

test('enabling thinking seeds four protocol-aware DeepSeek levels without implicit mappings', async t => {
  const catalog=clone(editable), model=catalog.providers.legacy.models.default;
  Object.assign(model,{thinking:false,thinking_levels:[],thinking_level_map:{},default_thinking_level:null});
  const a=thinkingFixture(t,catalog,thinkingMatrix); await a.f.view.load();
  const checkbox=a.field('reasoning-thinking');
  assert.equal(checkbox.checked,false);
  checkbox.checked=true; checkbox.onchange({target:checkbox});
  const draftModel=a.f.view.draft().providers[0].models[0];
  assert.equal(draftModel.thinking,true);
  assert.equal(draftModel.thinking_levels,'none, low, high, max');
  assert.deepEqual(JSON.parse(draftModel.thinking_level_mapText),{});
  assert.match(a.field('reasoning-status').textContent,/已配为会话挡位：none、low、high、max/);
  assert.doesNotMatch(a.field('reasoning-status').textContent,/待补配置/);
  assert.deepEqual(validateDraft(a.f.view.draft(),providerLimits,thinkingMatrix),[]);
  // Disabling still clears declarations; enabling again restores the same four defaults.
  const off=a.field('reasoning-thinking'); off.checked=false; off.onchange({target:off});
  assert.equal(a.f.view.draft().providers[0].models[0].thinking_levels,'');
  const on=a.field('reasoning-thinking'); on.checked=true; on.onchange({target:on});
  assert.equal(a.f.view.draft().providers[0].models[0].thinking_levels,'none, low, high, max');
  assert.equal(a.f.view.draft().providers[0].models[0].default_thinking_level,'high');
});

test('enabling thinking seeds advertised effort ladders and explicit mappings when implicit mapping is absent', async t => {
  for (const profile of ['open_ai','open_ai_responses']) {
    const catalog=dynamicCatalog(false), provider=catalog.providers.legacy, model=provider.models.default;
    provider.profile=profile;
    Object.assign(model,{thinking:false,thinking_levels:[],thinking_level_map:{},default_thinking_level:null});
    const a=thinkingFixture(t,catalog,openAIThinkingMatrix); await a.f.view.load();
    const checkbox=a.field('reasoning-thinking');
    checkbox.checked=true; checkbox.onchange({target:checkbox});
    const draftModel=a.f.view.draft().providers[0].models[0];
    assert.equal(draftModel.thinking_levels,'none, low, medium, high, max');
    assert.equal(draftModel.default_thinking_level,'high');
    assert.deepEqual(JSON.parse(draftModel.thinking_level_mapText),{});
    assert.doesNotMatch(a.field('reasoning-status').textContent,/待补配置/);
    assert.deepEqual(validateDraft(a.f.view.draft(),providerLimits,openAIThinkingMatrix),[]);
    await a.f.view.save();
    assert.deepEqual(a.model().thinking_level_map,{});
    assert.deepEqual(a.model().thinking_levels,['none','low','medium','high','max']);
    assert.equal(a.model().default_thinking_level,'high');
  }
  const catalog=dynamicCatalog(false), model=catalog.providers.legacy.models.default;
  Object.assign(model,{thinking:false,thinking_levels:[],thinking_level_map:{},default_thinking_level:null});
  const matrix={version:1,scope:'adapter_implementation',profiles:[{profile:'open_ai_responses',thinking:{
    mode:'responses_effort',efforts:['low','medium','high','xhigh'],mapping:{implicit_efforts:[]},
  }}]};
  const a=thinkingFixture(t,catalog,matrix); await a.f.view.load();
  const checkbox=a.field('reasoning-thinking'); checkbox.checked=true; checkbox.onchange({target:checkbox});
  const draftModel=a.f.view.draft().providers[0].models[0];
  assert.equal(draftModel.thinking_levels,'low, medium, high, xhigh');
  assert.deepEqual(JSON.parse(draftModel.thinking_level_mapText),{
    low:{reasoning_effort:'low'},medium:{reasoning_effort:'medium'},
    high:{reasoning_effort:'high'},xhigh:{reasoning_effort:'xhigh'},
  });
  assert.doesNotMatch(a.field('reasoning-status').textContent,/待补配置/);
});

test('enabling thinking seeds the available Anthropic ladder with adaptive effort mappings', async t => {
  const catalog=clone(editable), provider=catalog.providers.legacy, model=provider.models.default;
  provider.profile='anthropic_messages';
  Object.assign(model,{thinking:false,thinking_levels:[],thinking_level_map:{},default_thinking_level:null});
  const matrix={version:1,scope:'adapter_implementation',profiles:[{profile:'anthropic_messages',thinking:{
    mode:'anthropic_thinking',efforts:['low','medium','high','xhigh','max'],
    mapping:{modes:['adaptive','enabled'],budget_min_tokens:1024},
  }}]};
  const a=thinkingFixture(t,catalog,matrix); await a.f.view.load();
  const checkbox=a.field('reasoning-thinking'); checkbox.checked=true; checkbox.onchange({target:checkbox});
  const draftModel=a.f.view.draft().providers[0].models[0];
  assert.equal(draftModel.thinking_levels,'low, medium, high, max');
  assert.equal(draftModel.default_thinking_level,'high');
  assert.deepEqual(JSON.parse(draftModel.thinking_level_mapText),{
    low:{anthropic_thinking:{type:'adaptive'},reasoning_effort:'low'},
    medium:{anthropic_thinking:{type:'adaptive'},reasoning_effort:'medium'},
    high:{anthropic_thinking:{type:'adaptive'},reasoning_effort:'high'},
    max:{anthropic_thinking:{type:'adaptive'},reasoning_effort:'max'},
  });
  assert.match(a.field('reasoning-status').textContent,/已配为会话挡位：low、medium、high、max/);
  assert.doesNotMatch(a.field('reasoning-status').textContent,/待补配置/);
  assert.deepEqual(validateDraft(a.f.view.draft(),providerLimits,matrix),[]);
});

test('enabling Anthropic thinking without adaptive mode keeps mappings pending instead of writing invalid JSON', async t => {
  const catalog=clone(editable), provider=catalog.providers.legacy, model=provider.models.default;
  provider.profile='anthropic_messages';
  Object.assign(model,{thinking:false,thinking_levels:[],thinking_level_map:{},default_thinking_level:null});
  const matrix={version:1,scope:'adapter_implementation',profiles:[{profile:'anthropic_messages',thinking:{
    mode:'anthropic_thinking',efforts:['low','high'],
    mapping:{modes:['enabled'],budget_min_tokens:1024},
  }}]};
  const a=thinkingFixture(t,catalog,matrix); await a.f.view.load();
  const checkbox=a.field('reasoning-thinking'); checkbox.checked=true; checkbox.onchange({target:checkbox});
  const draftModel=a.f.view.draft().providers[0].models[0];
  assert.equal(draftModel.thinking_levels,'low, high');
  assert.deepEqual(JSON.parse(draftModel.thinking_level_mapText),{},'pending enabled levels must not serialize an invalid mapping');
  assert.equal(a.field('mode-low').value,'enabled');
  assert.equal(a.field('budget-low').value,'');
  assert.match(a.field('reasoning-status').textContent,/待补配置：low、high/);
  const pendingErrors=validateDraft(a.f.view.draft(),providerLimits,matrix);
  assert.ok(pendingErrors.some(error=>error.includes('尚未配置有效的协议选项')));
  assert.ok(!pendingErrors.some(error=>error.includes('思考挡位配置无效')));
  for (const id of ['low','high']) {
    const budget=a.field('budget-'+id); budget.value='2048'; budget.oninput({target:budget});
  }
  assert.deepEqual(validateDraft(a.f.view.draft(),providerLimits,matrix),[]);
  assert.deepEqual(JSON.parse(a.f.view.draft().providers[0].models[0].thinking_level_mapText),{
    low:{anthropic_thinking:{type:'enabled',budget_tokens:2048}},
    high:{anthropic_thinking:{type:'enabled',budget_tokens:2048}},
  });
});

test('enabling thinking does not overwrite existing levels or exceed advertised options', async t => {
  const catalog=dynamicCatalog(false), model=catalog.providers.legacy.models.default;
  Object.assign(model,{thinking:false,thinking_levels:['custom'],thinking_level_map:{},default_thinking_level:null});
  const a=thinkingFixture(t,catalog,openAIThinkingMatrix); await a.f.view.load();
  const checkbox=a.field('reasoning-thinking'); checkbox.checked=true; checkbox.onchange({target:checkbox});
  assert.equal(a.f.view.draft().providers[0].models[0].thinking_levels,'custom');
  const partial=dynamicCatalog(false), partialModel=partial.providers.legacy.models.default;
  Object.assign(partialModel,{thinking:false,thinking_levels:[],thinking_level_map:{},default_thinking_level:null});
  const matrix={version:1,scope:'adapter_implementation',profiles:[{profile:'open_ai_responses',thinking:{
    mode:'responses_effort',efforts:['none','high'],mapping:{implicit_efforts:[]},
  }}]};
  const b=thinkingFixture(t,partial,matrix); await b.f.view.load();
  const box=b.field('reasoning-thinking'); box.checked=true; box.onchange({target:box});
  const seeded=b.f.view.draft().providers[0].models[0];
  assert.equal(seeded.thinking_levels,'none, high');
  assert.deepEqual(JSON.parse(seeded.thinking_level_mapText),{
    none:{reasoning_effort:'none'},high:{reasoning_effort:'high'},
  });
});

test('single provider uses the header model picker to open the matching editor in place', async t => {
  const a=thinkingFixture(t,anthropicCatalog()); await a.f.view.load();
  assert.equal(a.f.node('settings-provider-rail').hidden,true);
  const provider=a.f.view.draft().providers[0], model=provider.models[0];
  const all=()=>descendants(a.f.node('settings-providers'));
  const jump=all().find(n=>n.className==='settings-model-jump');
  const body=all().find(n=>n.id==='settings-provider-body-'+provider.key);
  const modelBody=all().find(n=>n.id==='settings-model-body-'+model.key);
  const card=all().find(n=>n.className==='settings-model');
  const before=a.f.calls.length;
  assert.equal(body.hidden,true);
  assert.match(jump.children[0].textContent,/1\/1 模型/);
  assert.match(jump.children[1].textContent,/DeepSeek Chat/);
  let scrollOptions=null;
  card.scrollIntoView=options=>{scrollOptions=options;};
  jump.value=model.key;
  jump.onchange();
  assert.equal(jump.value,'');
  assert.equal(body.hidden,false);
  assert.equal(modelBody.hidden,false);
  assert.equal(a.field('provider-'+provider.key+'-toggle').getAttribute('aria-expanded'),'true');
  assert.equal(a.field('model-'+model.key+'-toggle').focused,true);
  assert.equal(scrollOptions?.block,'start');
  assert.equal(a.f.calls.length,before);
  assert.equal(a.f.view.hasDirty(),false);
  a.f.view.updateModelField(provider.key,model.key,'label','新名称');
  assert.equal(jump.children[1].textContent,'新名称');
});

test('inline provider buttons switch the active editor without changing defaults or losing edits', async t => {
  const f=fixture(t); await f.view.load();
  f.view.addProvider();
  const [first,second]=f.view.draft().providers;
  const cards=()=>descendants(f.node('settings-providers')).filter(n=>n.className.split(' ').includes('settings-provider'));
  const rail=()=>descendants(f.node('settings-provider-rail'));
  const activeCard=()=>cards().find(n=>n.className.includes('is-active'));
  assert.equal(activeCard().dataset.providerKey,second.key);
  const railItem=key=>rail().find(n=>n.className.split(' ').includes('settings-provider-rail-item') && n.dataset.providerKey===key);
  assert.equal(f.node('settings-provider-rail').hidden,false);
  const previous=clone(f.view.draft().default);
  const disabledBadge=()=>descendants(activeCard()).find(n=>n.textContent==='已停用');
  f.view.updateProviderField(second.key,'enabled',false);
  assert.equal(disabledBadge()?.hidden,false);
  assert.match(railItem(second.key).className,/is-disabled/);
  f.view.updateProviderField(second.key,'enabled',true);
  assert.equal(disabledBadge()?.hidden,true);
  assert.doesNotMatch(railItem(second.key).className,/is-disabled/);
  f.view.updateProviderField(second.key,'name',first.name);
  assert.notEqual(railItem(second.key).textContent,railItem(first.key).textContent);
  assert.equal(railItem(second.key).getAttribute('aria-pressed'),'true');
  const firstButton=railItem(first.key);
  f.view.sync();
  assert.equal(railItem(first.key),firstButton);
  railItem(first.key).onclick();
  assert.equal(railItem(second.key).getAttribute('aria-pressed'),'false');
  assert.equal(activeCard().dataset.providerKey,first.key);
  assert.equal(cards().find(n=>n.dataset.providerKey===second.key).className.includes('is-active'),false);
  assert.equal(descendants(activeCard()).find(n=>n.id==='settings-provider-body-'+first.key).hidden,false);
  const before=f.calls.length;
  railItem(second.key).onclick();
  assert.equal(activeCard().dataset.providerKey,second.key);
  assert.deepEqual(f.view.draft().default,previous);
  assert.equal(f.view.draft().providers[1].name,first.name);
  assert.equal(f.calls.length,before,'switching providers stays local');
  descendants(activeCard()).find(n=>n.id==='settings-provider-'+second.key+'-cancel').onclick();
  assert.equal(f.node('settings-provider-rail').hidden,true);
  assert.equal(activeCard().dataset.providerKey,first.key);
});

test('model tabs switch base, thinking and advanced panes and preserve the selected pane', async t => {
  const catalog=dynamicCatalog(true);
  const {f,field}=thinkingFixture(t,catalog);
  await f.view.load();
  const provider=f.view.draft().providers[0], model=provider.models[0];
  const card=()=>descendants(f.node('settings-providers')).find(n=>n.className==='settings-model');
  const tab=name=>descendants(card()).find(n=>n.className.split(' ').includes('settings-model-tab') && n.textContent===name);
  const panel=name=>descendants(card()).find(n=>n.id==='settings-model-'+model.key+'-pane-panel-'+name);
  assert.equal(tab('基础配置').getAttribute('aria-selected'),'true');
  assert.equal(panel('base').hidden,false);
  assert.equal(panel('thinking').hidden,true);
  assert.equal(panel('advanced').hidden,true);
  assert.equal(tab('高级').hidden,false);
  const tabsHost=descendants(card()).find(n=>n.className==='settings-model-tabs');
  let prevented=false;
  tabsHost.onkeydown({key:'ArrowRight',target:tab('基础配置'),preventDefault(){prevented=true;}});
  assert.equal(prevented,true);
  assert.equal(panel('base').hidden,true);
  assert.equal(panel('thinking').hidden,false);
  assert.equal(tab('思考挡位').focused,true);
  tabsHost.onkeydown({key:'End',target:tab('思考挡位'),preventDefault(){}});
  assert.equal(panel('advanced').hidden,false);
  assert.equal(tab('高级').focused,true);
  tabsHost.onkeydown({key:'Home',target:tab('高级'),preventDefault(){}});
  assert.equal(panel('base').hidden,false);
  assert.equal(tab('基础配置').focused,true);
  tabsHost.onkeydown({key:'ArrowLeft',target:tab('基础配置'),preventDefault(){}});
  assert.equal(panel('advanced').hidden,false,'ArrowLeft wraps to the last available tab');
  assert.equal(tab('高级').focused,true);
  tab('思考挡位').onclick();
  assert.equal(panel('base').hidden,true);
  assert.equal(panel('thinking').hidden,false);
  assert.equal(panel('advanced').hidden,true);
  assert.equal(tab('思考挡位').getAttribute('aria-selected'),'true');
  const toggle=field('model-'+model.key+'-toggle');
  toggle.onclick(); toggle.onclick();
  assert.equal(panel('thinking').hidden,false,'collapse/expand keeps the selected pane');
  f.view.updateProviderField(provider.key,'profile','open_ai_responses');
  assert.equal(panel('thinking').hidden,false,'provider re-render keeps the selected pane for the same model key');
  assert.equal(tab('思考挡位').getAttribute('aria-selected'),'true');
  tab('高级').onclick();
  assert.equal(panel('advanced').hidden,false);
  assert.equal(panel('thinking').hidden,true);
});

test('models without optional advanced fields hide the advanced tab', async t => {
  const catalog=clone(editable); catalog.providers.legacy.profile='open_ai_responses';
  const a=thinkingFixture(t,catalog,openAIThinkingMatrix); await a.f.view.load();
  const tabs=descendants(a.f.node('settings-providers')).filter(n=>n.className.split(' ').includes('settings-model-tab'));
  assert.deepEqual(tabs.filter(tab=>!tab.hidden).map(tab=>tab.textContent),['基础配置','思考挡位']);
  assert.equal(tabs.find(tab=>tab.textContent==='高级').hidden,true);
});

test('model fields keep numeric controls together and each checkbox with its clickable label', async t => {
  const a=thinkingFixture(t,anthropicCatalog()); await a.f.view.load();
  const card=descendants(a.f.node('settings-providers')).find(node=>node.className==='settings-model');
  const field=id=>descendants(card).find(node=>node.id?.endsWith('-'+id));
  const contains=(root,target)=>descendants(root).includes(target);
  const numeric=['context_window','max_output_tokens','output_tokens'].map(field);
  assert.ok(numeric.every(Boolean));
  // Model bodies are collapsed by default; the numeric grid is the closest
  // settings-grid that owns every numeric control.
  const grid=descendants(card).find(node=>node.className==='settings-grid'&&numeric.every(field=>contains(node,field)));
  assert.ok(grid);
  for (const id of ['enabled','vision','tools','vision_enabled','reasoning-thinking']) {
    const checkbox=field(id);
    assert.equal(checkbox?.type,'checkbox');
    assert.ok(!contains(grid,checkbox));
    const label=descendants(card).find(node=>node.tagName==='LABEL' && node.getAttribute('for')===checkbox.id);
    assert.ok(label?.textContent.trim());
    assert.ok(contains(label,checkbox));
  }
});

test('thinking add controls open in a full-width panel with the default level control', async t => {
  const a=thinkingFixture(t,anthropicCatalog()); await a.f.view.load();
  const toggle=a.field('reasoning-add-toggle'), panel=a.field('reasoning-add-panel');
  assert.equal(toggle.getAttribute('aria-expanded'),'false');
  assert.equal(panel.hidden,true);
  assert.equal(a.field('reasoning-add-preset').textContent,'添加');
  assert.equal(a.field('reasoning-add-alias').textContent,'添加');
  toggle.onclick();
  assert.equal(panel.hidden,false);
  assert.equal(toggle.getAttribute('aria-expanded'),'true');
  assert.equal(toggle.textContent,'收起');
  assert.ok(descendants(panel).find(node=>node.id?.endsWith('-preset')));
  assert.ok(descendants(panel).find(node=>node.id?.endsWith('-alias')));
  toggle.onclick();
  assert.equal(panel.hidden,true);
  assert.equal(toggle.getAttribute('aria-expanded'),'false');
  assert.equal(toggle.textContent,'添加挡位');
});

test('thinking add panel exhausts presets, validates inline, and submits custom levels with Enter', async t => {
  const catalog=dynamicCatalog(false), provider=catalog.providers.legacy, model=provider.models.default;
  provider.profile='open_ai_responses';
  model.thinking_levels=['low','high']; model.thinking_level_map={}; model.default_thinking_level=null;
  const a=thinkingFixture(t,catalog,openAIThinkingMatrix); await a.f.view.load();
  const toggle=a.field('reasoning-add-toggle'),panel=a.field('reasoning-add-panel');
  const preset=a.field('reasoning-preset'),addPreset=a.field('reasoning-add-preset');
  const alias=a.field('reasoning-alias'),addAlias=a.field('reasoning-add-alias'),note=a.field('reasoning-add-note');
  assert.equal(addPreset.disabled,true,'preset add starts disabled until a choice is selected');
  toggle.onclick();
  assert.equal(panel.hidden,false);
  for (const level of ['none','medium','minimal','xhigh','max']) {
    preset.value=level;preset.onchange();
    assert.equal(addPreset.disabled,false,'selected protocol level enables add');
    addPreset.onclick();
    assert.ok(a.field('effort-'+level),'added level renders its row');
  }
  assert.equal(a.field('reasoning-preset').value,'');
  assert.equal(a.field('reasoning-add-preset').disabled,true);
  const presetRow=descendants(panel).find(node=>node.className==='settings-thinking-add-row');
  assert.equal(a.field('reasoning-preset').disabled,true);
  assert.equal(a.field('reasoning-add-empty').hidden,false);
  assert.equal(a.field('reasoning-add-empty').textContent,'协议声明的挡位已全部添加。');
  // The preset row itself is hidden once every protocol level is in use,
  // while the custom row remains available.
  assert.ok(descendants(panel).filter(node=>node.className==='settings-thinking-add-row').some(row=>row.hidden));

  alias.value='bad name';alias.oninput();
  assert.equal(note.textContent,'挡位名只能包含字母、数字、点、下划线和连字符。');
  assert.match(note.className,/is-error/);
  assert.equal(addAlias.disabled,true);
  let prevented=false;alias.onkeydown({key:'Enter',preventDefault(){prevented=true;}});
  assert.equal(prevented,true);
  assert.equal(a.field('effort-bad name'),undefined,'invalid custom name is not added on Enter');
  alias.value='low';alias.oninput();
  assert.equal(note.textContent,'挡位「low」已存在。');
  assert.equal(addAlias.disabled,true);
  alias.value='careful';alias.oninput();
  assert.equal(note.textContent,'');
  assert.equal(addAlias.disabled,false);
  alias.onkeydown({key:'Enter',preventDefault(){prevented=true;}});
  assert.equal(alias.value,'');
  assert.ok(a.field('effort-careful'));
  assert.match(a.field('reasoning-status').textContent,/已配为会话挡位：.*careful/);
});

test('thinking add panel disables adding at the Core limit and recovers after removal', async t => {
  const catalog=dynamicCatalog(false), provider=catalog.providers.legacy, model=provider.models.default;
  provider.profile='open_ai_responses';
  model.thinking_levels=['none','low']; model.thinking_level_map={}; model.default_thinking_level=null;
  const limits={...providerLimits,max_levels:3};
  const f=fixture(t,(method,params)=>{
    if(method==='provider.settings.get')return {catalog:clone(catalog),source:'config',defaults:providerDefaults,limits,adapter_capabilities:openAIThinkingMatrix};
    if(method==='provider.settings.save')return {catalog:clone(sanitized),source:'settings',defaults:providerDefaults,limits,adapter_capabilities:openAIThinkingMatrix};
    throw Error('unexpected '+method);
  });
  await f.view.load();
  const field=suffix=>descendants(f.node('settings-providers')).find(node=>node.id?.endsWith('-'+suffix));
  const preset=field('reasoning-preset'),addPreset=field('reasoning-add-preset'),note=field('reasoning-add-note');
  field('reasoning-add-toggle').onclick();
  preset.value='medium';preset.onchange();addPreset.onclick();
  assert.ok(field('effort-medium'));
  assert.equal(field('reasoning-add-empty').hidden,false);
  assert.equal(field('reasoning-add-empty').textContent,'已达到挡位数量上限（3）。');
  assert.equal(field('reasoning-add-note').textContent,'移除已有挡位后可继续添加。');
  assert.equal(field('reasoning-preset').disabled,true);
  assert.equal(field('reasoning-alias').disabled,true);
  assert.equal(field('reasoning-add-toggle').title,'已达到挡位数量上限');
  field('remove-medium').onclick();
  assert.equal(field('effort-medium'),undefined);
  assert.equal(field('reasoning-alias').disabled,false);
  assert.equal(field('reasoning-preset').disabled,false);
  assert.equal(field('reasoning-add-note').textContent,'');
  assert.equal(field('reasoning-add-toggle').title,'');
  preset.value='high';preset.onchange();
  assert.equal(field('reasoning-add-preset').disabled,false);
  // A fresh probe node confirms the limit message clears once the panel is no longer maxed.
  assert.equal(field('reasoning-add-empty').hidden,true);
});

test('thinking rows keep level and remove action on one compact header row', async t => {
  const a=thinkingFixture(t,anthropicCatalog()); await a.f.view.load();
  const section=a.field('reasoning');
  const row=descendants(section).find(node=>node.tagName==='FIELDSET' && node.getAttribute('aria-label')==='思考挡位 high');
  assert.ok(row);
  assert.equal(descendants(row).some(node=>node.tagName==='LEGEND'),false);
  const head=descendants(row).find(node=>node.className==='settings-thinking-row-head');
  assert.ok(head);
  assert.equal(descendants(head).find(node=>node.className==='settings-thinking-level')?.textContent,'high');
  assert.ok(descendants(head).find(node=>node.id?.endsWith('-remove-high')));
  assert.ok(descendants(row).find(node=>node.className==='settings-thinking-controls'));
});

test('incomplete thinking rows flag the missing strength beside their level', async t => {
  const catalog=dynamicCatalog(false), model=catalog.providers.legacy.models.default;
  model.thinking_levels=['high']; model.thinking_level_map={};
  const matrix={...thinkingMatrix,profiles:[{profile:'open_ai_responses',thinking:{
    mode:'responses_effort',efforts:['none','high'],mapping:{implicit_efforts:[]},
  }}]};
  const a=thinkingFixture(t,catalog,matrix); await a.f.view.load();
  const head=()=>descendants(a.field('reasoning')).find(node=>node.className==='settings-thinking-row-head');
  assert.match(head().textContent,/high.*待补配置/);
  a.select('effort-high','high');
  assert.doesNotMatch(head().textContent,/待补配置/);
});

test('model cards start collapsed, toggle in place, and collapse-all closes them', async t => {
  const a=thinkingFixture(t,anthropicCatalog()); await a.f.view.load();
  const cards=()=>descendants(a.f.node('settings-providers')).filter(node=>node.className==='settings-model');
  const parts=card=>descendants(card);
  const body=card=>parts(card).find(node=>node.className==='settings-model-body');
  const toggle=card=>parts(card).find(node=>node.id?.endsWith('-toggle'));
  const [first]=cards();
  assert.equal(body(first).hidden,true,'models start collapsed');
  assert.equal(toggle(first).textContent,'展开');
  assert.equal(toggle(first).getAttribute('aria-expanded'),'false');
  // The collapsed header still identifies the model and its key settings.
  assert.match(first.textContent,/上下文/);
  assert.match(first.textContent,/思考/);
  // Field nodes stay addressable while collapsed; expansion only changes layout.
  assert.ok(parts(first).some(node=>node.id?.endsWith('-context_window')));
  toggle(first).onclick();
  assert.equal(body(first).hidden,false);
  assert.equal(toggle(first).textContent,'收起');
  assert.equal(toggle(first).getAttribute('aria-expanded'),'true');
  // Adding a model expands the new card so it can be filled in immediately.
  a.f.view.addModel(a.f.view.draft().providers[0].key);
  const added=cards().at(-1);
  assert.equal(body(added).hidden,false);
  assert.equal(toggle(added).textContent,'收起');
  // Collapse-all closes every model body as well as provider bodies.
  a.f.view.collapseAll({quiet:true});
  for (const card of cards()) {
    assert.equal(body(card).hidden,true);
    assert.equal(toggle(card).getAttribute('aria-expanded'),'false');
  }
});

test('saving re-reads the catalog without reopening collapsed model cards', async t => {
  const a=thinkingFixture(t,anthropicCatalog()); await a.f.view.load();
  const cards=()=>descendants(a.f.node('settings-providers')).filter(node=>node.className==='settings-model');
  const body=card=>descendants(card).find(node=>node.className==='settings-model-body');
  assert.equal(cards().length,1);
  assert.equal(body(cards()[0]).hidden,true,'the saved model starts collapsed');
  a.f.view.addModel(a.f.view.draft().providers[0].key);
  assert.equal(cards().length,2);
  assert.equal(body(cards()[0]).hidden,true,'adding a model leaves the others collapsed');
  assert.equal(body(cards()[1]).hidden,false,'the new model is expanded for editing');
  await a.f.view.save();
  const after=cards();
  assert.equal(after.length,2,'the save response was re-read');
  // Model keys are regenerated on read; the collapsed state must follow the
  // stable provider/model ids instead of the draft key.
  assert.equal(body(after[0]).hidden,true,'save+re-read keeps the old card collapsed');
  assert.equal(body(after[1]).hidden,false,'save+re-read keeps the new card expanded');
});

test('Anthropic manual preset requires an explicitly entered budget', async t => {
  const catalog=anthropicCatalog();
  const a=thinkingFixture(t,catalog); await a.f.view.load();
  a.field('reasoning-preset').value='enabled';a.field('reasoning-add-preset').onclick();
  const budget=a.field('budget-enabled');
  assert.equal(a.field('mode-enabled').value,'enabled');
  assert.equal(budget.value,'');
  assert.match(a.field('reasoning-status').textContent,/待补配置：enabled/);
  await a.f.view.save();
  assert.equal(a.f.calls.some(call=>call.method==='provider.settings.save'),false);
  budget.value='1500';budget.oninput({target:budget});
  await a.f.view.save();
  assert.deepEqual(a.model().thinking_level_map.enabled,{anthropic_thinking:{type:'enabled',budget_tokens:1500}});
});

test('Anthropic separates mode, manual budget and optional effort', async t => {
  const catalog=dynamicCatalog(false), provider=catalog.providers.legacy, model=provider.models.default;
  provider.profile='anthropic_messages';model.thinking_levels=[];model.default_thinking_level=null;model.thinking_level_map={};
  const a=thinkingFixture(t,catalog); await a.f.view.load();
  a.field('reasoning-alias').value='coding';a.field('reasoning-add-alias').onclick();
  a.select('mode-coding','enabled');
  const budget=a.field('budget-coding');budget.value='1600';budget.oninput({target:budget});
  a.select('effort-coding','high');a.select('default_thinking_level','coding');
  await a.f.view.save();
  assert.deepEqual(a.model().thinking_level_map,{coding:{anthropic_thinking:{type:'enabled',budget_tokens:1600},reasoning_effort:'high'}});
  assert.equal(a.model().default_thinking_level,'coding');
});

test('nullable Core thinking mappings round-trip without weakening non-null validation', () => {
  const catalog = dynamicCatalog();
  const mapping = catalog.providers.legacy.models.default.thinking_level_map;
  mapping.high.thinking = null;
  mapping.low = {thinking:null,reasoning_effort:null};
  const draft = fromEditableCatalog(catalog);
  assert.deepEqual(toEditableCatalog(draft),catalog);
  assert.deepEqual(validateDraft(draft,providerLimits),[]);
  const model = draft.providers[0].models[0];
  for (const invalid of [{thinking:'true'}, {reasoning_effort:1}, {unknown:null}]) {
    model.thinking_level_mapText = JSON.stringify({high:invalid});
    assert.ok(validateDraft(draft,providerLimits).some(error=>error.includes('JSON 不合法')));
  }
  model.thinking_level_mapText = JSON.stringify({high:{thinking:false,reasoning_effort:'medium'}});
  assert.ok(validateDraft(draft,providerLimits).some(error=>error.includes('映射了 reasoning_effort')));
  model.thinking_level_mapText = JSON.stringify({high:{thinking:null,reasoning_effort:null}});
  assert.ok(validateDraft(draft,providerLimits).some(error=>error.includes('映射了 reasoning_effort')));
});
test('Responses configuration updates stay independent and require explicit mapped effort', () => {
  const value=dynamicCatalog(false);
  const model=value.providers.legacy.models.default;
  model.responses_configuration_updates=true;
  model.thinking_level_map.high.thinking=null;
  const draft=fromEditableCatalog(value);
  assert.deepEqual(toEditableCatalog(draft),value);
  assert.deepEqual(validateDraft(draft,providerLimits),[]);
  draft.providers[0].profile='open_ai';
  assert.ok(validateDraft(draft,providerLimits).some(error=>error.includes('思考挡位续接需要 open_ai_responses')));
  draft.providers[0].profile='open_ai_responses';
  draft.providers[0].models[0].default_thinking_level='';
  assert.ok(validateDraft(draft,providerLimits).some(error=>error.includes('映射了 reasoning_effort')));
  assert.equal(Object.hasOwn(toEditableCatalog(fromEditableCatalog(editable)).providers.legacy.models.default,'responses_configuration_updates'),false);
  assert.equal(emptyModelDraft({...providerDefaults.model,responses_configuration_updates:true}).extra.responses_configuration_updates,false);
});

const unencryptedReplay = 'responses_unencrypted_reasoning_replay';

function replayBox(f) {
  return descendants(f.node('settings-providers')).find(node => node.id?.endsWith('-' + unencryptedReplay));
}

function toggleReplay(f, checked) {
  const box = replayBox(f);
  assert.equal(box?.type, 'checkbox');
  box.checked = checked;
  box.onchange({target: box});
}

test('older Core omits the Responses unencrypted replay option from the form and save', async t => {
  const catalog = dynamicCatalog(false);
  const f = thinkingFixture(t, catalog, null).f;
  await f.view.load();
  assert.equal(replayBox(f), undefined);
  assert.equal(Object.hasOwn(emptyModelDraft(providerDefaults.model).extra, unencryptedReplay), false);
  await f.view.save();
  const save = f.calls.find(call => call.method === 'provider.settings.save');
  assert.ok(save, f.node('settings-status').textContent);
  assert.equal(Object.hasOwn(save.params.catalog.providers.legacy.models.default, unencryptedReplay), false);
});

test('Responses replay round trips independently of the other continuation settings', () => {
  const catalog = dynamicCatalog(true);
  const model = catalog.providers.legacy.models.default;
  model.responses_configuration_updates = true;
  model[unencryptedReplay] = true;
  const draft = fromEditableCatalog(catalog);
  assert.deepEqual(validateDraft(draft, providerLimits), []);
  assert.deepEqual(toEditableCatalog(draft), catalog);
  draft.providers[0].models[0].extra[unencryptedReplay] = 'true';
  assert.match(validateDraft(draft, providerLimits).join('\n'), /未加密推理回放开关必须是布尔值/);
});

test('Responses replay checkbox saves and clears without forcing a reasoning level', async t => {
  const catalog = dynamicCatalog(false);
  Object.assign(catalog.providers.legacy.models.default, {
    thinking: false, thinking_levels: [], thinking_level_map: {}, default_thinking_level: null,
  });
  const defaults = clone(providerDefaults);
  defaults.model[unencryptedReplay] = false;
  defaults.model.responses_configuration_updates = false;
  const f = fixture(t, (method, params) => {
    if (method === 'provider.settings.get') return {catalog: clone(catalog), defaults, limits: providerLimits};
    if (method === 'provider.settings.save') {
      catalog.providers = clone(params.catalog.providers);
      return {catalog: clone(sanitized), defaults, limits: providerLimits};
    }
    throw new Error('Unexpected RPC ' + method);
  });
  await f.view.load();
  assert.equal(replayBox(f)?.checked, false);
  assert.equal(emptyModelDraft(defaults.model).extra[unencryptedReplay], false);
  const hintId = replayBox(f).getAttribute('aria-describedby');
  const hint = descendants(f.node('settings-providers')).find(node => node.id === hintId)?.textContent;
  assert.match(hint, /不是 none 的 Responses 推理请求.*未加密的推理原文.*不等同于加密续接状态.*新建会话/);
  toggleReplay(f, true);
  await f.view.save();
  const saved = () => catalog.providers.legacy.models.default;
  assert.equal(saved()[unencryptedReplay], true);
  assert.equal(saved().default_thinking_level, null);
  assert.equal(saved().responses_dynamic_tools, false);
  assert.equal(saved().responses_configuration_updates, false);
  assert.equal(replayBox(f)?.checked, true);
  toggleReplay(f, false);
  await f.view.save();
  assert.equal(saved()[unencryptedReplay], false);
  assert.equal(replayBox(f)?.checked, false);
});

test('Responses replay profile errors preserve an enabled checkbox so the user can clear it', async t => {
  let catalog = dynamicCatalog(false);
  Object.assign(catalog.providers.legacy.models.default, {
    thinking: false, thinking_levels: [], thinking_level_map: {}, default_thinking_level: null,
    [unencryptedReplay]: true,
  });
  let saves = 0;
  const f = fixture(t, (method, params) => {
    if (method === 'provider.settings.get') return {catalog: clone(catalog), defaults: providerDefaults, limits: providerLimits};
    if (method === 'provider.settings.save') {
      if (++saves === 1) throw Object.assign(new Error('invalid profile'), {
        code: -32020, data: {code: 'responses_unencrypted_reasoning_replay_configuration'},
      });
      catalog = clone(params.catalog);
      return {catalog: clone(sanitized), defaults: providerDefaults, limits: providerLimits};
    }
    throw new Error('Unexpected RPC ' + method);
  });
  await f.view.load();
  await f.view.save();
  assert.match(f.node('settings-status').textContent, /仅支持 OpenAI Responses 协议.*本地草稿保留/);
  assert.equal(replayBox(f)?.checked, true);
  f.view.updateProviderField(f.view.draft().providers[0].key, 'profile', 'open_ai');
  await f.view.save();
  assert.match(f.node('settings-status').textContent, /本地校验.*未加密推理回放需要 open_ai_responses 协议/);
  assert.equal(saves, 1);
  assert.equal(replayBox(f)?.checked, true);
  toggleReplay(f, false);
  await f.view.save();
  assert.equal(saves, 2);
  assert.equal(catalog.providers.legacy.models.default[unencryptedReplay], false);
  assert.equal(replayBox(f), undefined);
});

test('Responses configuration checkbox saves reloads and disables without enabling dynamic tools', async t => {
  let catalog=dynamicCatalog(false);
  catalog.providers.legacy.models.default.responses_configuration_updates=false;
  catalog.providers.legacy.models.default.thinking_level_map.high.thinking=null;
  const defaults=clone(providerDefaults);
  defaults.model.responses_dynamic_tools=false;
  defaults.model.responses_configuration_updates=false;
  const f=fixture(t,(method,params)=>{
    if(method==='provider.settings.get')return {catalog:clone(catalog),source:'config',defaults,limits:providerLimits};
    if(method==='provider.settings.save'){catalog=clone(params.catalog);return {catalog:clone(sanitized),source:'settings',defaults,limits:providerLimits};}
    throw new Error('Unexpected RPC '+method);
  });
  await f.view.load();
  let provider=f.view.draft().providers[0],model=provider.models[0];
  let box=descendants(f.node('settings-providers')).find(node=>node.id?.endsWith('-responses_configuration_updates'));
  assert.ok(box);assert.equal(box.checked,false);
  f.view.updateModelField(provider.key,model.key,'responses_configuration_updates',true);
  await f.view.save();
  assert.equal(catalog.providers.legacy.models.default.responses_configuration_updates,true);
  assert.equal(catalog.providers.legacy.models.default.responses_dynamic_tools,false);
  assert.equal(f.view.draft().providers[0].models[0].extra.responses_configuration_updates,true);
  provider=f.view.draft().providers[0];model=provider.models[0];
  f.view.updateModelField(provider.key,model.key,'responses_configuration_updates',false);
  await f.view.save();
  assert.equal(catalog.providers.legacy.models.default.responses_configuration_updates,false);
  assert.ok(f.calls.every(call=>['provider.settings.get','provider.settings.save'].includes(call.method)));
});

function anthropicCatalog(mode = {type:'adaptive'}) {
  const catalog=clone(editable);
  catalog.providers.legacy.profile='anthropic_messages';
  const model=catalog.providers.legacy.models.default;
  model.thinking_levels=['high'];
  model.thinking_level_map={high:{thinking:null,reasoning_effort:'high',anthropic_thinking:mode}};
  return catalog;
}

test('Anthropic modes round-trip with closed fields and the effective output budget', () => {
  for (const mode of [{type:'adaptive'},{type:'enabled',budget_tokens:1024}]) {
    const catalog=anthropicCatalog(mode), draft=fromEditableCatalog(catalog);
    assert.deepEqual(toEditableCatalog(draft),catalog);
    assert.deepEqual(validateDraft(draft,providerLimits),[]);
  }
  for (const mode of [{type:'disabled'},{type:'adaptive',budget_tokens:1024},{type:'adaptive',future:null},
    {type:'enabled'},{type:'enabled',budget_tokens:1023},{type:'enabled',budget_tokens:1024.5},
    {type:'enabled',budget_tokens:1024,future:null},{type:'enabled',budget_tokens:4294967296}]) {
    assert.ok(validateDraft(fromEditableCatalog(anthropicCatalog(mode)),providerLimits).some(error=>error.includes('JSON 不合法')));
  }
  const draft=fromEditableCatalog(anthropicCatalog({type:'enabled',budget_tokens:4096}));
  const model=draft.providers[0].models[0];
  assert.ok(validateDraft(draft,providerLimits).some(error=>error.includes('思考预算')));
  model.extra.output_tokens=null;
  assert.ok(validateDraft(draft,providerLimits).some(error=>error.includes('思考预算')),'older Core uses its 4096 default');
  const newLimits={...providerLimits,default_output_tokens:131072};
  assert.deepEqual(validateDraft(draft,newLimits),[]);
  model.thinking_level_mapText=JSON.stringify({high:{anthropic_thinking:{type:'enabled',budget_tokens:131072},thinking:null,reasoning_effort:'high'}});
  assert.ok(validateDraft(draft,newLimits).some(error=>error.includes('思考预算')));
  model.thinking_level_mapText=JSON.stringify({high:{anthropic_thinking:{type:'enabled',budget_tokens:4096},thinking:null,reasoning_effort:'high'}});
  model.extra.output_tokens=8192;
  assert.deepEqual(validateDraft(draft,providerLimits),[]);
  draft.providers[0].profile='open_ai_responses';
  assert.ok(validateDraft(draft,providerLimits).some(error=>error.includes('anthropic_messages')));
  draft.providers[0].profile='anthropic_messages';
  for (const mapping of [{anthropic_thinking:null,thinking:null,reasoning_effort:null},
      {anthropic_thinking:{type:'adaptive'},thinking:true},
      {anthropic_thinking:{type:'adaptive'},reasoning_effort:'none'}]) {
    model.thinking_level_mapText=JSON.stringify({high:mapping});
    assert.ok(validateDraft(draft,providerLimits).length);
  }
  const old=toEditableCatalog(fromEditableCatalog(editable));
  assert.equal(Object.hasOwn(old.providers.legacy.models.default.thinking_level_map.high,'anthropic_thinking'),false);
});

test('Anthropic advanced mode saves reloads and switches explicit modes without inference', async t => {
  let catalog=anthropicCatalog();
  const f=fixture(t,(method,params)=>{
    if(method==='provider.settings.get')return {catalog:clone(catalog),source:'config',defaults:clone(providerDefaults),limits:providerLimits};
    if(method==='provider.settings.save'){catalog=clone(params.catalog);return {catalog:clone(sanitized),source:'settings',defaults:clone(providerDefaults),limits:providerLimits};}
    throw new Error('Unexpected RPC '+method);
  });
  await f.view.load();
  for(const mode of [{type:'enabled',budget_tokens:1024},{type:'adaptive'}]){
    const provider=f.view.draft().providers[0], model=provider.models[0];
    f.view.updateModelField(provider.key,model.key,'thinking_level_mapText',JSON.stringify({high:{thinking:null,reasoning_effort:'high',anthropic_thinking:mode}}));
    await f.view.save();
    assert.deepEqual(catalog.providers.legacy.models.default.thinking_level_map.high.anthropic_thinking,mode);
    assert.deepEqual(JSON.parse(f.view.draft().providers[0].models[0].thinking_level_mapText).high.anthropic_thinking,mode);
  }
  assert.ok(f.calls.every(call=>['provider.settings.get','provider.settings.save'].includes(call.method)));
});

const emptySignature = 'anthropic_allow_empty_signature';
const signatureBox = (f, model = f.view.draft().providers[0].models[0]) =>
  descendants(f.node('settings-providers')).find(node => node.id === `settings-model-${model.key}-${emptySignature}`);

test('Anthropic empty-signature compatibility is gated by the latest Core model template', async t => {
  let catalog = anthropicCatalog();
  catalog.providers.legacy.models.default[emptySignature] = true;
  let defaults = {...providerDefaults, model: {...providerDefaults.model, [emptySignature]: false}};
  const f = fixture(t, (method, params) => {
    if (method === 'provider.settings.get') return {catalog: clone(catalog), defaults, limits: providerLimits};
    if (method === 'provider.settings.save') {
      catalog = clone(params.catalog);
      return {catalog: clone(sanitized), defaults, limits: providerLimits};
    }
    throw new Error('Unexpected RPC ' + method);
  });
  await f.view.load();
  assert.equal(signatureBox(f)?.checked, true);
  // Even a stale/foreign catalog field must not bypass the current Core's support signal.
  defaults = providerDefaults;
  await f.view.load();
  assert.equal(signatureBox(f), undefined);
  f.view.addModel(f.view.draft().providers[0].key);
  await f.view.save();
  assert.ok(f.calls.some(call => call.method === 'provider.settings.save'), f.node('settings-status').textContent);
  for (const model of Object.values(catalog.providers.legacy.models)) {
    assert.equal(Object.hasOwn(model, emptySignature), false);
  }
});

test('Anthropic empty-signature checkbox defaults off per model and survives unrelated edits', async t => {
  let catalog = anthropicCatalog();
  const defaults = {...providerDefaults, model: {...providerDefaults.model, [emptySignature]: true}};
  const f = fixture(t, (method, params) => {
    if (method === 'provider.settings.get') return {catalog: clone(catalog), defaults, limits: providerLimits};
    if (method === 'provider.settings.save') {
      catalog = clone(params.catalog);
      return {catalog: clone(sanitized), defaults, limits: providerLimits};
    }
    throw new Error('Unexpected RPC ' + method);
  });
  await f.view.load();
  const box = signatureBox(f);
  assert.equal(box?.checked, false);
  assert.equal(box.type, 'checkbox');
  const controls = descendants(f.node('settings-providers'));
  const label = controls.find(node => node.tagName === 'LABEL' && node.getAttribute('for') === box.id);
  assert.match(label?.textContent, /允许 Anthropic 回放空签名思考/);
  const hintId = box.getAttribute('aria-describedby');
  const hint = controls.find(node => node.id === hintId)?.textContent;
  assert.match(hint, /默认关闭.*严格.*已验证网关.*仍向网关发送 thinking.*空签名不是有效签名.*保存后新建会话/);
  box.checked = true;
  box.onchange({target: box});
  f.view.addModel(f.view.draft().providers[0].key);
  const added = f.view.draft().providers[0].models[1];
  assert.equal(signatureBox(f, added)?.checked, false);
  await f.view.save();
  const saved = () => catalog.providers.legacy.models;
  assert.equal(saved().default[emptySignature], true);
  assert.equal(saved()[added.id][emptySignature], false);
  assert.equal(signatureBox(f)?.checked, true);
  const provider = f.view.draft().providers[0];
  f.view.updateModelField(provider.key, provider.models[0].key, 'label', 'Edited label');
  await f.view.save();
  assert.equal(saved().default.label, 'Edited label');
  assert.equal(saved().default[emptySignature], true);
  const enabled = signatureBox(f);
  assert.equal(enabled?.checked, true);
  enabled.checked = false;
  enabled.onchange({target: enabled});
  await f.view.save();
  assert.equal(saved().default[emptySignature], false);
  assert.equal(signatureBox(f)?.checked, false);
});

test('Anthropic empty-signature profile errors block save and remain correctable', async t => {
  let catalog = anthropicCatalog();
  Object.assign(catalog.providers.legacy.models.default, {
    thinking: false, thinking_levels: [], thinking_level_map: {}, default_thinking_level: null,
    [emptySignature]: true,
  });
  const defaults = {...providerDefaults, model: {...providerDefaults.model, [emptySignature]: false}};
  const invalid = fromEditableCatalog(catalog, defaults);
  invalid.providers[0].models[0].extra[emptySignature] = 'true';
  assert.match(validateDraft(invalid, providerLimits).join('\n'), /空签名回放开关必须是布尔值/);
  let saves = 0;
  const f = fixture(t, (method, params) => {
    if (method === 'provider.settings.get') return {catalog: clone(catalog), defaults, limits: providerLimits};
    if (method === 'provider.settings.save') {
      if (++saves === 1) throw Object.assign(new Error('private upstream error'), {
        code: -32020, data: {code: 'anthropic_allow_empty_signature_configuration'},
      });
      catalog = clone(params.catalog);
      return {catalog: clone(sanitized), defaults, limits: providerLimits};
    }
    throw new Error('Unexpected RPC ' + method);
  });
  await f.view.load();
  await f.view.save();
  assert.match(f.node('settings-status').textContent, /空签名回放仅支持 Anthropic Messages 协议.*本地草稿保留/);
  assert.doesNotMatch(f.node('settings-status').textContent, /private upstream error/);
  const provider = f.view.draft().providers[0];
  f.view.updateProviderField(provider.key, 'profile', 'open_ai');
  await f.view.save();
  assert.match(f.node('settings-status').textContent, /本地校验.*空签名回放需要 anthropic_messages 协议/);
  assert.equal(saves, 1);
  const enabled = signatureBox(f);
  assert.equal(enabled?.checked, true);
  enabled.checked = false;
  enabled.onchange({target: enabled});
  assert.equal(signatureBox(f), undefined);
  f.view.updateModelField(provider.key, provider.models[0].key, emptySignature, true);
  await f.view.save();
  assert.equal(saves, 2);
  assert.equal(catalog.providers.legacy.models.default[emptySignature], false);
  f.view.updateProviderField(f.view.draft().providers[0].key, 'profile', 'anthropic_messages');
  assert.equal(signatureBox(f)?.checked, false);
});

test('api key file path stays a labeled text input while direct key is a password field', async t => {
  const f=fixture(t);
  await f.view.load();
  const key=f.view.draft().providers[0].key;
  const id='settings-provider-'+key+'-api_key_file';
  const nodes=descendants(f.node('settings-providers'));
  const input=nodes.find(n=>n.id===id);
  assert.ok(input, 'api key file input missing');
  assert.equal(input.type,'text');
  assert.equal(input.value,'/run/secrets/fake-provider.key');
  assert.ok(nodes.some(n=>n.tagName==='LABEL'&&n.getAttribute('for')===id), 'api key file label missing');
  const secret=nodes.find(n=>n.tagName==='INPUT'&&n.type==='password');
  assert.ok(secret, 'direct API key password input missing');
  assert.match(secret.id,/settings-provider-.*-api-key$/);
  assert.equal(secret.placeholder,'直接粘贴 API 密钥');
  assert.equal(secret.autocomplete,'new-password');
  assert.equal(secret.value,'');
  assert.ok(nodes.some(n=>n.tagName==='P'&&n.textContent.includes('直填密钥优先')), 'direct-key precedence hint missing');
  assert.ok(nodes.some(n=>n.tagName==='P'&&n.textContent.includes('0600')), 'file path hint missing');
  assert.ok(nodes.some(n=>n.tagName==='SUMMARY'&&n.textContent.includes('环境变量/文件来源')), 'advanced credential source section missing');
});
test('api key file path allows empty and absolute, rejects relative, blank, control and oversized values', () => {
  const base=fromEditableCatalog(clone(editable));
  base.providers[0].api_key_file='';
  assert.deepEqual(validateDraft(base, providerLimits), []);
  base.providers[0].api_key_file='/run/keys/provider.key';
  assert.deepEqual(validateDraft(base, providerLimits), []);
  for (const [value, pattern] of [
    ['keys/provider.key', /绝对路径/],
    ['   ', /空白|绝对路径/],
    ['/run/keys/\u0001.key', /控制字符/],
    ['/' + 'a'.repeat(providerLimits.max_api_key_file_bytes), /4096/],
  ]) {
    const draft=fromEditableCatalog(clone(editable));
    draft.providers[0].api_key_file=value;
    const errors=validateDraft(draft, providerLimits);
    assert.ok(errors.some(error=>pattern.test(error)), JSON.stringify(value)+': '+errors.join(' | '));
  }
});
test('api_key_env may be empty for file-only credentials and both empty remains saveable', () => {
  const fileOnly=fromEditableCatalog(clone(editable));
  fileOnly.providers[0].api_key_env='';
  assert.deepEqual(validateDraft(fileOnly), []);
  const neither=fromEditableCatalog(clone(editable));
  neither.providers[0].api_key_env='';
  neither.providers[0].api_key_file='';
  assert.deepEqual(validateDraft(neither), []);
});
test('provider credential dot exposes env/file state and missing state without visible text or the path', async t => {
  const f=fixture(t);
  await f.view.load();
  const key=f.view.draft().providers[0].key;
  const id='settings-provider-'+key+'-credential-summary';
  const dot=descendants(f.node('settings-providers')).find(n=>n.id===id);
  assert.ok(dot, 'credential dot missing');
  assert.equal(dot.textContent,'', 'credential details stay out of the visible card text');
  assert.equal(dot.className,'settings-credential-dot is-ok');
  assert.equal(dot.dataset.tone,'ok');
  assert.match(dot.title, /环境变量：PA_PROVIDER_API_KEY/);
  assert.match(dot.title, /凭据文件：已配置/);
  assert.equal(dot.getAttribute('aria-label'),dot.title);
  assert.equal(dot.title.includes('/run/secrets/fake-provider.key'), false);
  f.view.updateProviderField(key, 'api_key_env', '');
  assert.match(dot.title, /凭据文件：已配置/);
  assert.doesNotMatch(dot.title, /未配置/);
  assert.equal(dot.dataset.tone,'ok');
  f.view.updateProviderField(key, 'api_key_file', '');
  assert.match(dot.title, /凭据未配置/);
  assert.equal(dot.dataset.tone,'error');
  assert.equal(dot.className,'settings-credential-dot is-error');
});
test('provider credential dot turns red for a non-configured read-time state', async t => {
  const f=fixture(t, method => method==='provider.settings.get'
    ? {catalog:clone(editable), credential_state:{legacy:'unreadable'}, credentials_supported:true}
    : defaultHandler(method), {capabilities:[...SETTINGS_CAPABILITIES,'provider.settings.credentials']});
  await f.view.load();
  const key=f.view.draft().providers[0].key;
  const dot=descendants(f.node('settings-providers')).find(n=>n.id==='settings-provider-'+key+'-credential-summary');
  assert.ok(dot,'credential dot missing');
  assert.equal(dot.textContent,'');
  assert.equal(dot.dataset.tone,'error');
  assert.equal(dot.className,'settings-credential-dot is-error');
  assert.match(dot.title, /读取时凭据文件不可读\/权限不符/);
  assert.equal(dot.title,dot.getAttribute('aria-label'));
});
test('file-only credential saves an empty api_key_env with the api_key_file path', async t => {
  const f=fixture(t);
  await f.view.load();
  const key=f.view.draft().providers[0].key;
  f.view.updateProviderField(key, 'api_key_env', '');
  await f.view.save();
  const payload=f.calls.find(call=>call.method==='provider.settings.save').params.catalog;
  assert.equal(payload.providers.legacy.api_key_env, '');
  assert.equal(payload.providers.legacy.api_key_file, '/run/secrets/fake-provider.key');
});
test('no API key value can be accepted, stored, serialized or rendered as a field', () => {
  const draft = fromEditableCatalog(clone(editable));
  const provider = draft.providers[0];
  provider.api_key = 'sk-unit-secret';
  provider.apiKey = 'sk-unit-secret';
  provider.models[0].api_key = 'sk-unit-secret';
  provider.models[0].headers = {Authorization: 'sk-unit-secret'};
  const catalog = toEditableCatalog(draft);
  const serialized = JSON.stringify(catalog);
  assert.equal(serialized.includes('sk-unit-secret'), false);
  assert.equal(Object.hasOwn(catalog.providers.legacy, 'api_key'), false);
  assert.equal(Object.hasOwn(catalog.providers.legacy, 'apiKey'), false);
  assert.equal(Object.hasOwn(catalog.providers.legacy.models.default, 'api_key'), false);
  assert.equal(catalog.providers.legacy.api_key_env, 'PA_PROVIDER_API_KEY');
});
const invalidCases = [
  ['empty provider id', draft => {draft.providers[0].id = '';}, /服务商 ID 不能为空/],
  ['provider id charset', draft => {draft.providers[0].id = 'bad id';}, /服务商 ID 只能包含/],
  ['duplicate provider id', draft => {draft.providers.push({...clone(draft.providers[0]), key: 'p-dup'});}, /服务商 ID 重复/],
  ['base url query', draft => {draft.providers[0].base_url = 'https://api.deepseek.com?q=1';}, /接口地址/],
  ['api key env name', draft => {draft.providers[0].api_key_env = '1BAD';}, /环境变量名/],
  ['relative api key file', draft => {draft.providers[0].api_key_file = 'keys/provider.key';}, /绝对路径/],
  ['blank api key file', draft => {draft.providers[0].api_key_file = '   ';}, /空白|绝对路径/],
  ['control character api key file', draft => {draft.providers[0].api_key_file = '/run/keys/\u0001.key';}, /控制字符/],
  ['oversized api key file', draft => {draft.providers[0].api_key_file = '/' + 'a'.repeat(providerLimits.max_api_key_file_bytes);}, /4096/],
  ['zero timeout', draft => {draft.providers[0].connect_timeout_ms = '0';}, /connect_timeout_ms/],
  ['huge timeout', draft => {draft.providers[0].total_timeout_ms = '86400001';}, /total_timeout_ms/],
  ['zero context window', draft => {draft.providers[0].models[0].context_window = '0';}, /context_window/],
  ['huge context window', draft => {draft.providers[0].models[0].context_window = '16777217';}, /context_window/],
  ['zero max output', draft => {draft.providers[0].models[0].max_output_tokens = '0';}, /max_output_tokens/],
  ['huge max output', draft => {draft.providers[0].models[0].max_output_tokens = '16777217';}, /max_output_tokens/],
  ['empty wire model', draft => {draft.providers[0].models[0].wire_model = '';}, /wire_model/],
  ['output tokens above max', draft => {draft.providers[0].models[0].extra.output_tokens = 999999;}, /output_tokens/],
  ['thinking levels without thinking', draft => {draft.providers[0].models[0].thinking = false;}, /thinking/],
  ['default level not declared', draft => {
    draft.providers[0].models[0].thinking_levels = 'low, high';
    draft.providers[0].models[0].default_thinking_level = 'max';
    draft.providers[0].models[0].thinking_level_mapText = '{}';
  }, /default_thinking_level/],
  ['unknown thinking map level', draft => {draft.providers[0].models[0].thinking_level_mapText = '{"ultra":{"thinking":true}}';}, /未知挡位/],
  ['invalid thinking map effort', draft => {draft.providers[0].models[0].thinking_level_mapText = '{"high":{"reasoning_effort":"bad effort"}}';}, /reasoning_effort/],
  ['invalid thinking map json', draft => {draft.providers[0].models[0].thinking_level_mapText = 'not json';}, /thinking_level_map/],
  ['vision active without declaration', draft => {draft.providers[0].models[0].extra.vision_enabled = true;}, /vision/],
  ['unknown default model', draft => {draft.default = {provider_id: 'legacy', model_id: 'missing'};}, /默认模型引用/],
  ['default points at disabled provider', draft => {draft.providers[0].enabled = false;}, /默认模型必须指向启用/],
  ['default points at disabled model', draft => {draft.providers[0].models[0].enabled = false;}, /默认模型必须指向启用/],
  ['duplicate model id', draft => {
    draft.providers[0].models.push({...clone(draft.providers[0].models[0]), key: 'm-dup', id: 'default'});
  }, /模型 ID 重复/],
  ['invalid headers json', draft => {draft.providers[0].headersText = 'not json';}, /请求头 JSON/],
  ['invalid proxy json', draft => {draft.providers[0].proxyText = '{"url":1}';}, /代理 JSON/],
];
for (const [name, mutator, pattern] of invalidCases) {
  test('local validation rejects ' + name, () => {
    const errors = mutated(mutator);
    assert.ok(errors.some(error => pattern.test(error)), name + ': ' + errors.join(' | '));
  });
}
test('settings get loads editable catalog without overwriting provider.catalog', async t => {
  const f = fixture(t);
  await f.view.load();
  assert.deepEqual(f.calls.map(call => call.method), ['provider.settings.get']);
  assert.equal(f.state.catalog, null);
  assert.equal(f.node('settings-status').textContent, '');
  assert.match(f.node('settings-source').textContent, /provider-catalog\.json/);
  assert.equal(f.node('settings-default-provider').value, 'legacy');
  assert.ok(f.node('settings-providers').childNodes.length > 0);
  assert.equal(f.view.draft().providers[0].id, 'legacy');
});
test('save posts the exact editable catalog and refreshes selectors with the sanitized result', async t => {
  const f = fixture(t);
  await f.view.load();
  f.view.addProvider();
  assert.equal(f.view.draft().providers.length, 2);
  const added = f.view.draft().providers[1];
  assert.equal(added.enabled, true);
  assert.equal(added.models.length, 0);
  await f.view.save();
  const save = f.calls.find(call => call.method === 'provider.settings.save');
  assert.ok(save);
  assert.equal(Object.keys(save.params.catalog.providers).length, 2);
  assert.equal(Object.hasOwn(save.params.catalog.providers[added.id], 'api_key'), false);
  assert.equal(save.params.catalog.providers.legacy.api_key_file, '/run/secrets/fake-provider.key');
  assert.equal(save.params.catalog.providers[added.id].api_key_file, '');
  assert.equal(f.view.draft().providers[0].api_key_file, '/run/secrets/fake-provider.key');
  assert.equal(f.state.catalog, f.refreshed[0]);
  assert.equal(f.refreshed.length, 1);
  assert.equal(f.node('settings-status').className, 'status is-ok');
  assert.match(f.node('settings-status').textContent, /已保存/);
  assert.match(f.node('settings-source').textContent, /本地设置文件/);
  assert.equal(f.node('settings-dirty').textContent.includes('未保存'), false);
});
test('headers and proxy text round trip through a save payload', async t => {
  const f = fixture(t);
  await f.view.load();
  const key = f.view.draft().providers[0].key;
  f.view.updateProviderField(key, 'headersText', '{"X-Test":{"value_env":"TEST_ENV"}}');
  f.view.updateProviderField(key, 'proxyText', 'null');
  await f.view.save();
  const payload = f.calls.find(call => call.method === 'provider.settings.save').params.catalog;
  assert.deepEqual(payload.providers.legacy.headers, {'X-Test': {value_env: 'TEST_ENV'}});
  assert.equal(payload.providers.legacy.proxy, null);
});
test('local validation failure never calls provider.settings.save', async t => {
  const f = fixture(t);
  await f.view.load();
  f.view.updateProviderField(f.view.draft().providers[0].key, 'enabled', false);
  await f.view.save();
  assert.equal(f.calls.filter(call => call.method === 'provider.settings.save').length, 0);
  assert.equal(f.node('settings-status').className, 'status is-error');
  assert.match(f.node('settings-status').textContent, /本地校验未通过/);
});
test('duplicate save clicks are suppressed and the pending save is not retried', async t => {
  let release;
  const f = fixture(t, (method) => {
    if (method === 'provider.settings.get') return {catalog: clone(editable), source: 'config', settings_file: 'provider-catalog.json'};
    if (method === 'provider.settings.save') return new Promise(resolve => {release = () => resolve({catalog: clone(sanitized), source: 'settings'});});
    throw new Error('Unexpected RPC ' + method);
  });
  await f.view.open();
  const first = f.view.save();
  f.node('settings-dialog').dispatch('cancel', {preventDefault() {}});
  assert.equal(f.node('settings-dialog').open, true, 'Escape cannot hide an in-flight save');
  await f.view.save();
  assert.equal(f.calls.filter(call => call.method === 'provider.settings.save').length, 1);
  release();
  await first;
  f.node('settings-dialog').dispatch('cancel', {preventDefault() {}});
  assert.equal(f.node('settings-dialog').open, false, 'Escape works after the save settles');
});
test('RPC failure is a readable error and is not retried automatically', async t => {
  const f = fixture(t, method => { if (method === 'provider.settings.get') throw new Error('bridge unavailable'); });
  await f.view.load();
  assert.deepEqual(f.calls.map(call => call.method), ['provider.settings.get']);
  assert.equal(f.errors.length, 1);
  assert.equal(f.node('settings-status').className, 'status is-error');
  assert.match(f.node('settings-status').textContent, /bridge unavailable/);
  assert.equal(f.view.draft(), null);
});
test('stale settings load cannot repopulate a logged-out dialog', async t => {
  let release;
  const f = fixture(t, method => {
    if (method === 'provider.settings.get') return new Promise(resolve => {release = () => resolve({catalog: clone(editable), source: 'config'});});
    throw new Error('Unexpected RPC ' + method);
  });
  const pending = f.view.load();
  f.state.authenticated = false;
  f.view.clear();
  release();
  await pending;
  assert.equal(f.view.draft(), null);
  assert.equal(f.node('settings-providers').childNodes.length, 0);
});
test('reset calls reset then get, refreshes provider.catalog and reloads editable config', async t => {
  const f = fixture(t);
  await f.view.load();
  const providerKey = f.view.draft().providers[0].key;
  f.view.updateProviderField(providerKey, 'api_key_file', '/tmp/edited-provider.key');
  assert.equal(f.view.draft().providers[0].api_key_file, '/tmp/edited-provider.key');
  await f.view.reset();
  assert.deepEqual(f.calls.map(call => call.method),
    ['provider.settings.get', 'provider.settings.reset', 'provider.settings.get']);
  assert.equal(f.state.catalog, f.refreshed[0]);
  assert.equal(f.refreshed.length, 1);
  assert.deepEqual(f.refreshed[0], sanitized);
  assert.equal(f.node('settings-status').className, 'status is-ok');
  assert.match(f.node('settings-status').textContent, /已恢复服务端启动配置/);
  assert.match(f.node('settings-source').textContent, /启动配置/);
  assert.equal(f.view.draft().providers[0].id, 'legacy');
  assert.equal(f.view.draft().providers[0].api_key_file, '/run/secrets/fake-provider.key');
});
test('reset clears api key file when the restored config has none', async t => {
  const emptyConfig = clone(editable);
  delete emptyConfig.providers.legacy.api_key_file;
  const f = fixture(t, method => {
    if (method === 'provider.settings.get') return {catalog: clone(emptyConfig), source: 'config', settings_file: 'provider-catalog.json'};
    if (method === 'provider.settings.reset') return {catalog: clone(sanitized), source: 'config'};
    throw new Error('Unexpected RPC ' + method);
  });
  await f.view.load();
  assert.equal(f.view.draft().providers[0].api_key_file, '');
  const providerKey = f.view.draft().providers[0].key;
  f.view.updateProviderField(providerKey, 'api_key_file', '/tmp/edited-provider.key');
  await f.view.reset();
  assert.equal(f.view.draft().providers[0].api_key_file, '');
  assert.equal(f.calls.filter(call => call.method === 'provider.settings.get').length, 2);
});
test('reset keeps the sanitized catalog but disables saving when the editable reload fails', async t => {
  let gets = 0;
  const f = fixture(t, method => {
    if (method === 'provider.settings.get') {
      gets++;
      if (gets > 1) throw new Error('settings unavailable');
      return {catalog: clone(editable), source: 'config', settings_file: 'provider-catalog.json'};
    }
    if (method === 'provider.settings.reset') return {catalog: clone(sanitized), source: 'config'};
    throw new Error('Unexpected RPC ' + method);
  });
  await f.view.load();
  await f.view.reset();
  assert.deepEqual(f.state.catalog, sanitized);
  assert.equal(f.view.draft(), null);
  assert.equal(f.node('settings-status').className, 'status is-error');
  assert.equal(f.node('settings-save').disabled, true);
});
test('Provider reset requires a fresh editable snapshot after committed or uncertain results', async t => {
  for (const scenario of ['lost response', 'durability unknown', 'stale revision', 'malformed receipt', 'null get', 'failed get', 'missing revision get']) await t.test(scenario, async sub => {
    const callsAfterReset = [];
    let resetAttempted = false, allowRead = false;
    const f = fixture(sub, (method, params) => {
      if (method === 'provider.settings.get') {
        if (!resetAttempted || allowRead) return {catalog: clone(editable), revision: allowRead ? 'fresh' : 'original'};
        callsAfterReset.push(method);
        if (scenario === 'null get') return null;
        if (scenario === 'missing revision get') return {catalog: clone(editable)};
        throw new Error('fixture get unavailable');
      }
      if (method === 'provider.settings.save') {
        assert.deepEqual(params, {catalog: editable, expected_revision: 'fresh'});
        return {catalog: clone(sanitized), revision: 'receipt'};
      }
      assert.equal(method, 'provider.settings.reset');
      assert.equal(params.expected_revision, 'original');
      resetAttempted = true;
      if (scenario === 'lost response') throw new TypeError('private fixture data');
      if (scenario === 'durability unknown') throw Object.assign(new Error('private fixture data'), {code: -32030});
      if (scenario === 'stale revision') throw Object.assign(new Error('provider settings revision mismatch'),
        {code: -32020, data: {code: 'provider_settings_revision_mismatch', current_revision: 'fresh'}});
      if (scenario === 'malformed receipt') return {catalog: {}, revision: 'receipt'};
      return {catalog: clone(sanitized), revision: 'receipt'};
    }, {capabilities: [...SETTINGS_CAPABILITIES, 'provider.settings.credentials']});
    await f.view.load();
    const key = f.view.draft().providers[0].key;
    const input = descendants(f.node('settings-providers')).find(node => node.id === 'settings-provider-' + key + '-api-key');
    input.value = 'synthetic-one-time-key'; input.oninput({target:input});
    await f.view.reset();
    assert.equal(f.node('settings-save').disabled, true);
    assert.equal(f.node('settings-reset').disabled, true);
    assert.match(f.node('settings-dirty').textContent, /重新读取/);
    assert.doesNotMatch(f.node('settings-status').textContent, /private fixture data/);
    if (scenario.endsWith(' get')) {
      assert.deepEqual(callsAfterReset, ['provider.settings.get']);
      assert.equal(f.view.draft(), null);
      assert.equal(input.value, '');
    }
    await f.view.save();
    await f.view.reset();
    assert.deepEqual(f.calls.filter(call => call.method !== 'provider.settings.get').map(call => call.method), ['provider.settings.reset']);
    allowRead = true;
    await f.view.load();
    assert.equal(f.node('settings-save').disabled, true);
    assert.equal(f.node('settings-reset').disabled, false);
    f.view.updateProviderField(f.view.draft().providers[0].key, 'name', 'Next edit');
    assert.equal(f.node('settings-save').disabled, false);
    await f.view.save();
    const save = f.calls.findLast(call => call.method === 'provider.settings.save');
    assert.equal(save.params.expected_revision, 'fresh');
    assert.equal(Object.hasOwn(save.params, 'credentials'), false);
  });
});

test('settings entry is hidden until get, save and reset are all declared', t => {
  const f = fixture(t, defaultHandler, {capabilities: ['provider.catalog', 'provider.settings.get', 'provider.settings.save']});
  f.view.sync();
  assert.equal(f.node('settings-btn').hidden, true);
  f.state.capabilities.add('provider.settings.reset');
  f.view.sync();
  assert.equal(f.node('settings-btn').hidden, false);
  f.state.capabilities.delete('provider.settings.get');
  f.view.sync();
  assert.equal(f.node('settings-btn').hidden, true);
});
test('opening without the required capabilities is refused without RPC', t => {
  const f = fixture(t, defaultHandler, {capabilities: ['provider.catalog']});
  f.view.open();
  assert.equal(f.node('settings-dialog').open, false);
  assert.equal(f.calls.length, 0);
  assert.equal(f.node('settings-status').className, 'status is-error');
  assert.match(f.node('settings-status').textContent, /设置.*能力|能力.*设置/);
});
test('default selection handlers track renamed and deleted providers', async t => {
  const f = fixture(t);
  await f.view.load();
  f.view.addProvider();
  const draft = f.view.draft();
  const added = draft.providers[1];
  f.view.addModel(added.key);
  f.node('settings-default-provider').value = added.id;
  f.node('settings-default-model').value = added.models[0].id;
  f.view.defaultProviderChanged();
  assert.deepEqual(draft.default, {provider_id: added.id, model_id: added.models[0].id});
  f.view.deleteProvider(added.key);
  assert.equal(draft.default, null);
});

test('saving without a default model automatically selects the first enabled provider and model', async t => {
  let savedCatalog = null;
  const catalog = {
    default: null,
    providers: {
      disabled_first: {
        name: 'Disabled', enabled: false, profile: 'open_ai', base_url: 'https://disabled.example/v1',
        api_key_env: '', api_key_file: '', connect_timeout_ms: 10000, idle_timeout_ms: 30000, total_timeout_ms: 120000,
        headers: {}, proxy: null,
        models: {m0: {wire_model: 'disabled-m', label: 'Disabled M', enabled: true, context_window: 32768,
          max_output_tokens: 4096, vision: false, thinking: false, thinking_levels: [], default_thinking_level: null,
          thinking_level_map: {}, tools: true}},
      },
      primary: {
        name: 'Primary', enabled: true, profile: 'open_ai', base_url: 'https://primary.example/v1',
        api_key_env: 'PRIMARY_KEY', api_key_file: '', connect_timeout_ms: 10000, idle_timeout_ms: 30000, total_timeout_ms: 120000,
        headers: {}, proxy: null,
        models: {
          off: {wire_model: 'off-m', label: 'Off', enabled: false, context_window: 32768,
            max_output_tokens: 4096, vision: false, thinking: false, thinking_levels: [], default_thinking_level: null,
            thinking_level_map: {}, tools: true},
          first_on: {wire_model: 'gpt-4o', label: 'GPT-4o', enabled: true, context_window: 32768,
            max_output_tokens: 4096, vision: false, thinking: false, thinking_levels: [], default_thinking_level: null,
            thinking_level_map: {}, tools: true},
        },
      },
    },
  };
  let current = clone(catalog);
  const f = fixture(t, (method, params) => {
    if (method === 'provider.settings.get') {
      return {catalog: clone(current), source: 'settings', defaults: clone(providerDefaults), limits: clone(providerLimits)};
    }
    if (method === 'provider.settings.save') {
      savedCatalog = clone(params.catalog);
      current = clone(params.catalog);
      return {catalog: clone(sanitized), source: 'settings', defaults: clone(providerDefaults), limits: clone(providerLimits)};
    }
    throw new Error('unexpected ' + method);
  });
  await f.view.load();
  assert.equal(f.view.draft().default, null);
  f.view.updateProviderField(f.view.draft().providers[1].key, 'name', 'Primary Renamed');
  await f.view.save();
  assert.deepEqual(savedCatalog.default, {provider_id: 'primary', model_id: 'first_on'});
  assert.deepEqual(f.view.draft().default, {provider_id: 'primary', model_id: 'first_on'});
  assert.match(f.node('settings-status').textContent, /自动将「primary \/ first_on」设为默认模型/);

  // A catalog with zero models saves cleanly with default=null instead of blocking.
  let emptySaved = null;
  const emptyStart = {default: null, providers: {}};
  let emptyCurrent = clone(emptyStart);
  const fEmpty = fixture(t, (method, params) => {
    if (method === 'provider.settings.get') {
      return {catalog: clone(emptyCurrent), source: 'config', defaults: clone(providerDefaults), limits: clone(providerLimits)};
    }
    if (method === 'provider.settings.save') {
      emptySaved = clone(params.catalog);
      emptyCurrent = clone(params.catalog);
      return {catalog: clone(sanitized), source: 'settings', defaults: clone(providerDefaults), limits: clone(providerLimits)};
    }
    throw new Error('unexpected ' + method);
  });
  await fEmpty.view.load();
  fEmpty.view.addProvider();
  await fEmpty.view.save();
  assert.equal(emptySaved.default, null);
  assert.deepEqual(emptySaved.providers['provider-1'].models, {});

  // Auto-default skips an enabled-but-unrunnable deep_seek vision_enabled model and picks the next runnable one.
  let runnableSaved = null;
  let runnableCurrent = {
    default: null,
    providers: {
      ds_vision: {
        name: 'DS Vision', enabled: true, profile: 'deep_seek', base_url: 'https://api.deepseek.com',
        api_key_env: 'DS_KEY', api_key_file: '', connect_timeout_ms: 10000, idle_timeout_ms: 30000, total_timeout_ms: 120000,
        headers: {}, proxy: null,
        models: {
          bad_vision: {wire_model: 'deepseek-chat', label: 'Bad Vision', enabled: true, context_window: 32768,
            max_output_tokens: 4096, vision: true, vision_enabled: true, thinking: false, thinking_levels: [],
            default_thinking_level: null, thinking_level_map: {}, tools: true},
          good_chat: {wire_model: 'deepseek-chat', label: 'Good Chat', enabled: true, context_window: 32768,
            max_output_tokens: 4096, vision: false, vision_enabled: false, thinking: false, thinking_levels: [],
            default_thinking_level: null, thinking_level_map: {}, tools: true},
        },
      },
    },
  };
  const fRun = fixture(t, (method, params) => {
    if (method === 'provider.settings.get') {
      return {catalog: clone(runnableCurrent), source: 'settings', defaults: clone(providerDefaults), limits: clone(providerLimits)};
    }
    if (method === 'provider.settings.save') {
      runnableSaved = clone(params.catalog);
      runnableCurrent = clone(params.catalog);
      return {catalog: clone(sanitized), source: 'settings', defaults: clone(providerDefaults), limits: clone(providerLimits)};
    }
    throw new Error('unexpected ' + method);
  });
  await fRun.view.load();
  await fRun.view.save();
  assert.deepEqual(runnableSaved.default, {provider_id: 'ds_vision', model_id: 'good_chat'});
});

test('provider expected_revision is sent when the server supplies a content revision', async t => {
  const firstRevision = 'a'.repeat(64), secondRevision = 'b'.repeat(64);
  let revision = firstRevision;
  const f = fixture(t, (method) => {
    if (method === 'provider.settings.get') return {catalog: clone(editable), source: 'config', settings_file: 'provider-catalog.json', revision};
    if (method === 'provider.settings.save') { revision = secondRevision; return {catalog: clone(sanitized), source: 'settings', revision}; }
    if (method === 'provider.settings.reset') { revision = 'config:' + 'c'.repeat(64); return {catalog: clone(sanitized), source: 'config', revision}; }
    throw new Error('Unexpected RPC ' + method);
  });
  await f.view.load();
  const key = f.view.draft().providers[0].key;
  f.view.updateProviderField(key, 'name', 'Changed provider');
  await f.view.save();
  assert.equal(f.calls[1].method, 'provider.settings.save');
  assert.equal(f.calls[1].params.expected_revision, firstRevision);
  assert.equal(f.calls[1].params.catalog.providers.legacy.name, 'Changed provider');
  await f.view.save();
  const saves = f.calls.filter(call => call.method === 'provider.settings.save');
  assert.equal(saves[1].params.expected_revision, secondRevision);
});
test('an authoritative GET cannot silently drop Provider CAS after save', async t => {
  let written = false, getRevision = 'original';
  const f = fixture(t, (method, params) => {
    if (method === 'provider.settings.get') return {catalog: clone(editable), revision: getRevision};
    assert.equal(method, 'provider.settings.save');
    assert.equal(params.expected_revision, written ? 'fresh' : 'original');
    if (!written) getRevision = undefined;
    written = true;
    return {catalog: clone(sanitized)};
  });
  await f.view.load();
  await f.view.save();
  assert.equal(f.node('settings-save').disabled, true);
  assert.equal(f.node('settings-reset').disabled, true);
  await f.view.load();
  assert.equal(f.node('settings-save').disabled, true);
  assert.equal(f.node('settings-reset').disabled, true);
  getRevision = 'fresh';
  await f.view.load();
  await f.view.save();
  assert.deepEqual(f.calls.filter(call => call.method === 'provider.settings.save').map(call => call.params.expected_revision), ['original', 'fresh']);
});

test('provider revision conflict keeps the draft and asks for reload', async t => {
  const f = fixture(t, (method) => {
    if (method === 'provider.settings.get') return {catalog: clone(editable), source: 'config', settings_file: 'provider-catalog.json', revision: 'a'.repeat(64)};
    const error = new Error('provider settings revision mismatch');
    error.code = -32020;
    error.data = {code: 'provider_settings_revision_mismatch', current_revision: 'b'.repeat(64)};
    throw error;
  });
  await f.view.load();
  const key = f.view.draft().providers[0].key;
  f.view.updateProviderField(key, 'name', 'Changed provider');
  await f.view.save();
  assert.equal(f.calls.filter(call => call.method === 'provider.settings.save').length, 1);
  assert.match(f.node('settings-status').textContent, /设置已在其他窗口更新，请重新读取后再保存/);
  assert.equal(f.view.draft().providers[0].name, 'Changed provider');
});

test('revision classification does not confuse provider configuration conflicts with stale writes', () => {
  for (const code of ['selection_disabled', 'chat_vision_configuration', 'openai_reasoning_configuration']) {
    assert.equal(isRevisionConflict({code: -32020, data: {code}}), false, code);
  }
  assert.equal(isRevisionConflict({code: -32020}), false, 'bare CONFLICT is not revision evidence');
  assert.equal(isRevisionConflict({code: -32020, data: {code: 'provider_settings_revision_mismatch'}}), true);
  assert.equal(isRevisionConflict({code: -32020, data: {code: 'settings_revision_mismatch'}}), true);
});

test('default Responses thinking level requires an explicit mapping even with continuation disabled', async t => {
  const catalog = clone(editable);
  const provider = catalog.providers.legacy;
  provider.profile = 'open_ai_responses';
  provider.models.default.thinking_level_map = {};
  const f = fixture(t, (method, params) => {
    if (method === 'provider.settings.get') return {catalog: clone(catalog), source: 'config', limits: providerLimits};
    assert.equal(method, 'provider.settings.save');
    catalog.providers.legacy.models.default = clone(params.catalog.providers.legacy.models.default);
    return {catalog: clone(sanitized), source: 'settings'};
  });
  await f.view.load();
  await f.view.save();
  assert.match(f.node('settings-status').textContent, /本地校验.*reasoning_effort/);
  assert.equal(f.calls.filter(({method}) => method === 'provider.settings.save').length, 0);
  const draftProvider = f.view.draft().providers[0];
  f.view.updateModelField(draftProvider.key, draftProvider.models[0].key, 'thinking_level_mapText', '{"high":{"reasoning_effort":"high","anthropic_thinking":{"type":"adaptive"}}}');
  await f.view.save();
  assert.match(f.node('settings-status').textContent, /Responses 默认模型.*anthropic_thinking/);
  assert.equal(f.calls.filter(({method}) => method === 'provider.settings.save').length, 0);
  f.view.updateModelField(draftProvider.key, draftProvider.models[0].key, 'thinking_level_mapText', '{"high":{"reasoning_effort":"high"}}');
  await f.view.save();
  assert.equal(f.calls.filter(({method}) => method === 'provider.settings.save').length, 1);
  assert.equal(f.view.draft().providers[0].models[0].default_thinking_level, 'high');
});

test('explicit null default thinking level does not inherit a default from the template', () => {
  const catalog = clone(editable);
  const defaults = clone(providerDefaults);
  catalog.providers.legacy.models.default.default_thinking_level = null;
  defaults.model.default_thinking_level = 'high';
  const draft = fromEditableCatalog(catalog, defaults);
  assert.equal(toEditableCatalog(draft).providers.legacy.models.default.default_thinking_level, null);
});

test('provider save failure distinguishes bridge, network, parameter and storage outcomes without leaking errors', async t => {
  for (const [properties, hint] of [
    [{status: 503}, /Core Bridge.*无法确认是否已保存/],
    [{name: 'TypeError'}, /网络请求失败.*无法确认是否已保存/],
    [{code: -32602, data: {code: 'provider_credentials_invalid'}}, /检查 API 密钥格式.*本次未保存/],
    [{code: -32030}, /服务端存储.*无法确认是否已保存/],
    [{code: -32020, data: {code: 'fake-secret'}}, /拒绝保存服务商配置.*本次未保存/],
  ]) {
    await t.test(String(hint), async t => {
      const f = fixture(t, method => {
        if (method === 'provider.settings.get') return {catalog: clone(editable), source: 'config'};
        throw Object.assign(new Error('fake-secret'), properties);
      });
      await f.view.load();
      const key = f.view.draft().providers[0].key;
      f.view.updateProviderField(key, 'name', 'Unsaved name');
      await f.view.save();
      assert.deepEqual(f.calls.map(({method}) => method), ['provider.settings.get', 'provider.settings.save']);
      const message = f.node('settings-status').textContent;
      assert.match(message, hint);
      assert.doesNotMatch(message, /fake-secret/);
      assert.equal(f.view.draft().providers[0].name, 'Unsaved name');
    });
  }
});

test('provider configuration rejection shows a safe actionable reason without inventing a stale revision', async t => {
  let saves = 0;
  const revision = 'a'.repeat(64);
  const f = fixture(t, method => {
    if (method === 'provider.settings.get') return {catalog: clone(editable), source: 'config',
      settings_file: 'provider-catalog.json', revision};
    if (method === 'provider.settings.save') {
      saves += 1;
      const error = new Error('vision input is not supported for this default model');
      error.code = -32020;
      error.status = 0; // createRpc uses 0 for a JSON-RPC (not HTTP) rejection.
      error.data = {code: 'chat_vision_configuration'};
      throw error;
    }
    throw new Error('Unexpected RPC ' + method);
  });
  await f.view.load();
  const key = f.view.draft().providers[0].key;
  f.view.updateProviderField(key, 'name', 'Keep this edit');
  await f.view.save();
  assert.equal(saves, 1);
  assert.match(f.node('settings-status').textContent, /关闭视觉激活或更换默认模型/);
  assert.doesNotMatch(f.node('settings-status').textContent, /chat_vision_configuration/);
  assert.match(f.node('settings-status').textContent, /配置/);
  assert.doesNotMatch(f.node('settings-status').textContent, /其他窗口更新|缓存过期/);
  assert.equal(f.view.draft().providers[0].name, 'Keep this edit');
  assert.equal(f.view.hasDirty(), true);
  await f.view.save();
  assert.equal(saves, 2, 'only an explicit user action retries the rejected configuration');
  const attempts = f.calls.filter(call => call.method === 'provider.settings.save');
  assert.deepEqual(attempts.map(call => call.params.expected_revision), [revision, revision]);
  assert.equal(f.calls.filter(call => call.method === 'provider.settings.get').length, 1,
    'a configuration rejection does not trigger a reload');
});

test('local validation allows empty or all-disabled catalogs without a default', () => {
  const empty = {default: null, providers: []};
  assert.deepEqual(validateDraft(empty, providerLimits), []);
  const disabled = clone(editable);
  disabled.default = null;
  disabled.providers.legacy.enabled = false;
  for (const model of Object.values(disabled.providers.legacy.models)) model.enabled = false;
  assert.deepEqual(validateDraft(fromEditableCatalog(disabled), providerLimits), []);
});


test('provider and model labels use Chinese business names, not raw keys', async t => {
  const f = fixture(t);
  await f.view.load();
  const labels = descendants(f.node('settings-providers'))
    .filter(node => node.tagName === 'LABEL').map(node => node.textContent);
  for (const text of ['服务商 ID', '显示名称', '协议类型', '接口地址', 'API 密钥（直填）',
    '连接超时（毫秒）', '上下文窗口（输入与输出合计）', '最大输出词元数', '请求模型名']) {
    assert.ok(labels.some(label => label.includes(text)), 'missing label ' + text);
  }
  const draftModel = f.view.draft().providers[0].models[0];
  const modelName = descendants(f.node('settings-providers')).find(node => node.id === 'settings-model-' + draftModel.key + '-wire_model');
  assert.equal(modelName.value, editable.providers.legacy.models.default.wire_model);
  for (const raw of ['Provider ID', '协议 profile', 'Base URL', 'context_window（输入上限）', 'wire_model']) {
    assert.equal(labels.some(label => label.includes(raw)), false, 'raw key label remains: ' + raw);
  }

});

test('provider cards and scroll survive backdrop clicks and close/open', async t => {
  const f = fixture(t);
  await f.view.open();
  const key = f.view.draft().providers[0].key;
  const providerNodes = () => descendants(f.node('settings-providers'));
  const byProviderId = id => providerNodes().find(node => node.id === id);
  const bodyId = 'settings-provider-body-' + key;
  assert.equal(byProviderId(bodyId).hidden, true, 'providers default collapsed');
  assert.equal(byProviderId('settings-provider-' + key + '-toggle').getAttribute('aria-expanded'), 'false');
  byProviderId('settings-provider-' + key + '-toggle').onclick();
  assert.equal(byProviderId(bodyId).hidden, false);
  assert.equal(byProviderId('settings-provider-' + key + '-toggle').getAttribute('aria-expanded'), 'true');

  const dialog = f.node('settings-dialog');
  dialog.dispatch('click', {target: dialog, clientX: -20, clientY: -20});
  assert.equal(dialog.open, true, 'backdrop click must not close the complex editor');
  dialog.dispatch('click', {target: dialog, clientX: 1, clientY: 1});
  assert.equal(dialog.open, true, 'dialog border click must not close the editor');
  f.node('settings-body').scrollTop = 240;
  f.view.close();
  f.view.open();
  assert.equal(byProviderId(bodyId).hidden, false, 'close/open preserves the expanded card');
  assert.equal(f.node('settings-body').scrollTop, 240, 'close/open preserves scroll position');

  const beforeDefault = clone(f.view.draft().default);
  f.view.addProvider();
  const added = f.view.draft().providers.at(-1);
  assert.ok(byProviderId('settings-provider-' + added.key + '-cancel'));
  assert.equal(byProviderId('settings-provider-' + added.key + '-delete'), undefined);
  assert.equal(f.view.hasDirty(), true);
  byProviderId('settings-provider-' + added.key + '-cancel').onclick();
  assert.equal(f.view.draft().providers.length, 1);
  assert.deepEqual(f.view.draft().default, beforeDefault);
  assert.equal(f.view.hasDirty(), false);
});

test('discovery backdrop and cancel are isolated from the parent settings dialog', async t => {
  const f = fixture(t, defaultHandler, {capabilities:[...SETTINGS_CAPABILITIES, 'provider.models.discover']});
  await f.view.open();
  f.view.openDiscovery(f.view.draft().providers[0].key);
  const parent = f.node('settings-dialog'), discovery = f.node('settings-discovery-dialog');
  assert.equal(parent.open, true);
  assert.equal(discovery.open, true);
  discovery.dispatch('click', {target: discovery});
  assert.equal(discovery.open, true, 'discovery backdrop does not cancel discovery');
  assert.equal(parent.open, true);
  parent.dispatch('cancel', {preventDefault() {}});
  assert.equal(parent.open, true, 'parent Escape is suppressed while discovery is open');
  assert.equal(discovery.open, true);
  discovery.dispatch('cancel', {preventDefault() {}});
  assert.equal(discovery.open, false, 'Escape closes only discovery');
  assert.equal(parent.open, true);
  parent.dispatch('cancel', {preventDefault() {}});
  assert.equal(parent.open, false, 'a later Escape closes the parent normally');
});

test('provider save preserves expansion and scroll when catalog keys are rebuilt', async t => {
  const f = fixture(t);
  await f.view.open();
  const key = f.view.draft().providers[0].key;
  const nodes = () => descendants(f.node('settings-providers'));
  nodes().find(node => node.id === 'settings-provider-' + key + '-toggle').onclick();
  f.view.updateProviderField(key, 'name', 'Changed provider');
  const scroller = f.node('settings-body'), list = f.node('settings-providers');
  scroller.scrollTop = 180;
  const replaceChildren = list.replaceChildren;
  list.replaceChildren = function (...children) {
    replaceChildren.apply(this, children);
    // Replacing the cards can clamp the browser's scroll before layout returns.
    scroller.scrollTop = 0;
  };
  await f.view.save();
  list.replaceChildren = replaceChildren;
  const freshKey = f.view.draft().providers[0].key;
  assert.notEqual(freshKey, key, 'the post-save editable catalog rebuilds local keys');
  assert.equal(nodes().find(node => node.id === 'settings-provider-body-' + freshKey).hidden, false);
  assert.equal(f.node('settings-body').scrollTop, 180);
  assert.equal(f.node('settings-dialog').open, true);
  f.view.collapseAll({quiet: true});
  assert.equal(nodes().find(node => node.id === 'settings-provider-body-' + freshKey).hidden, true);
});

function credentialHandler(method, params) {
  if (method === 'provider.settings.get') return {catalog: clone(editable), source: 'config',
    settings_file: 'provider-catalog.json', credentials_supported: true,
    credential_state: {legacy: 'configured'}};
  if (method === 'provider.settings.save') return {catalog: clone(sanitized), source: 'settings',
    credentials_supported: true, credential_state: {legacy: 'configured'}};
  if (method === 'provider.settings.reset') return {catalog: clone(sanitized), source: 'config',
    credentials_supported: true, credential_state: {legacy: 'configured'}};
  throw new Error('Unexpected RPC ' + method);
}

test('direct API key is write-only, sent in credentials and cleared without DOM persistence', async t => {
  const f = fixture(t, credentialHandler, {capabilities: [...SETTINGS_CAPABILITIES, 'provider.settings.credentials']});
  await f.view.load();
  const key = f.view.draft().providers[0].key;
  const providerNodes = () => descendants(f.node('settings-providers'));
  const input = providerNodes().find(node => node.id === 'settings-provider-' + key + '-api-key');
  assert.ok(input, 'direct key input missing');
  assert.equal(input.type, 'password');
  assert.equal(input.disabled, false);
  assert.equal(input.autocomplete, 'new-password');
  assert.match(input.placeholder, /直接粘贴 API 密钥/);
  const secret = 'sk-test-only-not-real';
  input.value = secret;
  input.oninput({target: input});
  const pendingDot = providerNodes().find(node => node.id === 'settings-provider-' + key + '-credential-summary');
  assert.match(pendingDot.title, /已输入新密钥/);
  assert.equal(pendingDot.textContent, '');
  assert.equal(pendingDot.dataset.tone, 'ok');
  assert.equal(providerNodes().some(node => node !== input && node.value === secret), false);
  await f.view.save();
  const save = f.calls.filter(call => call.method === 'provider.settings.save').at(-1);
  assert.deepEqual(save.params.credentials, {legacy: secret});
  assert.equal(JSON.stringify(save.params.catalog).includes(secret), false);
  assert.equal(providerNodes().some(node => node.value === secret), false);
  const afterKey = f.view.draft().providers[0].key;
  const after = providerNodes().find(node => node.id === 'settings-provider-' + afterKey + '-api-key');
  assert.equal(after.value, '');
  const afterDot = providerNodes().find(node => node.id === 'settings-provider-' + afterKey + '-credential-summary');
  assert.match(afterDot.title, /读取时凭据可用/);
  assert.equal(afterDot.textContent, '');
  assert.equal(afterDot.dataset.tone, 'ok');
  const clear = providerNodes().find(node => node.id === 'settings-provider-' + afterKey + '-clear-credentials');
  assert.ok(clear);
  const keyField = providerNodes().find(node => node.className.includes('settings-field-wide') && node.contains(after));
  assert.ok(keyField.contains(clear), 'clearing a saved key belongs to the key field, not a separate grid cell');
  clear.onclick();
  await f.view.save();
  const cleared = f.calls.filter(call => call.method === 'provider.settings.save').at(-1);
  assert.deepEqual(cleared.params.clear_credentials, ['legacy']);
  assert.equal(Object.hasOwn(cleared.params, 'credentials'), false);
  assert.equal(JSON.stringify(cleared.params.catalog).includes(secret), false);
});

test('reconnect and discovery revocation redraw retained provider cards just once', async t => {
  const capability = 'provider.models.discover';
  const f = fixture(t, defaultHandler, {capabilities: [...SETTINGS_CAPABILITIES, capability]});
  await f.view.open();
  const key = f.view.draft().providers[0].key;
  f.view.updateProviderField(key, 'name', 'Unsaved edit');
  assert.equal(f.view.openDiscovery(key), true);
  const list = f.node('settings-providers');
  const replace = list.replaceChildren.bind(list);
  let redraws = 0;
  list.replaceChildren = (...children) => { redraws++; replace(...children); };

  f.state.connectionEpoch++;
  f.state.capabilities.delete(capability);
  f.view.sync();
  assert.equal(redraws, 1);
  assert.equal(f.view.draft().providers[0].name, 'Unsaved edit');
  assert.equal(f.view.hasDirty(), true);
  assert.equal(f.node('settings-save').disabled, true);
  assert.equal(f.view.discoveryOpen(), false);
  assert.match(f.node('settings-status').textContent, /发现功能已禁用/);
  assert.equal(descendants(list).find(n => n.id === 'settings-provider-' + key + '-discover').disabled, true);
  assert.deepEqual(f.calls.map(c => c.method), ['provider.settings.get']);
});

test('provider card actions recheck optional capabilities before the next render', async t => {
  const optional = ['provider.settings.credentials', 'provider.models.discover'];
  // The get response does not advertise credential support independently of capabilities.
  const f = fixture(t, defaultHandler, {capabilities: [...SETTINGS_CAPABILITIES, ...optional]});
  await f.view.open();
  const prefix = 'settings-provider-' + f.view.draft().providers[0].key + '-';
  const field = name => descendants(f.node('settings-providers')).find(node => node.id === prefix + name);
  const input = field('api-key'), clear = field('clear-credentials'), discover = field('discover');
  assert.equal(input.disabled, false);
  assert.equal(discover.disabled, false);
  discover.onclick();
  assert.equal(f.view.discoveryOpen(), true);

  for (const capability of optional) f.state.capabilities.delete(capability);
  assert.equal(await f.view.startDiscovery(), false);
  f.view.cancelDiscovery();
  discover.onclick();
  assert.equal(f.view.discoveryOpen(), false);
  input.value = 'synthetic-input'; input.oninput({target: input});
  clear.onclick();
  assert.equal(f.view.hasDirty(), false);
  assert.deepEqual(f.calls.map(call => call.method), ['provider.settings.get']);

  f.view.collapseAll({quiet: true}); // Rebuild cards without a capability sync or a fresh response.
  assert.equal(field('api-key').disabled, true);
  assert.equal(field('clear-credentials'), undefined);
  assert.equal(field('discover').disabled, true);
});

test('old Core disables direct key and never sends credentials fields', async t => {
  const f = fixture(t);
  await f.view.load();
  const key = f.view.draft().providers[0].key;
  const providerNodes = () => descendants(f.node('settings-providers'));
  const input = providerNodes().find(node => node.id === 'settings-provider-' + key + '-api-key');
  assert.equal(input.disabled, true);
  assert.ok(providerNodes().some(node => node.tagName === 'P' && node.textContent.includes('不支持托管密钥')));
  assert.equal(providerNodes().some(node => node.id === 'settings-provider-' + key + '-clear-credentials'), false);
  await f.view.save();
  const save = f.calls.find(call => call.method === 'provider.settings.save');
  assert.equal(save.params.credentials, undefined);
  assert.equal(save.params.clear_credentials, undefined);
  assert.equal(JSON.stringify(save.params.catalog).includes('settings-provider-' + key + '-api-key'), false);
});

test('plugin tab is capability-gated, loads full ingress, tracks dirty and save/reset routing', async t => {
  const ingressResult = {
    effective: {name: 'plugin', command: '/usr/bin/plugin', args: ['--flag'], cwd: '/srv/plugin',
      env_allowlist: ['PATH'], startup_timeout_ms: 1000, shutdown_timeout_ms: 2000,
      restart_attempts: 1, config: {safe: true}},
    source: 'config', revision: 0, restart_required: true, warnings: [],
    current: {name: 'running', command: '/old', args_count: 2, cwd: '/old', env_allowlist: ['PATH'], source: 'config'},
  };
  const caps = [...SETTINGS_CAPABILITIES, 'ingress.settings.get', 'ingress.settings.save', 'ingress.settings.reset'];
  const handler = (method) => {
    if (method === 'provider.settings.get') return {catalog: clone(editable), source: 'config', settings_file: 'provider-catalog.json'};
    if (method === 'ingress.settings.get') return clone(ingressResult);
    if (method === 'ingress.settings.save') return {...clone(ingressResult), source: 'settings', revision: 1};
    if (method === 'ingress.settings.reset') return {...clone(ingressResult), source: 'config', revision: 0};
    throw new Error('Unexpected RPC ' + method);
  };
  const f = fixture(t, handler, {capabilities: caps});
  f.view.open();
  assert.equal(f.node('settings-tab-ingress').hidden, false);
  await f.view.selectTab('ingress');
  assert.equal(f.view.activeTab(), 'ingress');
  assert.equal(f.node('settings-save').textContent, '保存插件');
  assert.equal(f.node('settings-reset').textContent, '恢复启动配置');
  assert.equal(f.node('settings-ingress-current-name').textContent, 'running');
  assert.equal(f.node('settings-ingress-current-args-count').textContent, '2');
  assert.equal(f.node('settings-ingress-current-env').textContent, 'PATH');
  const name = f.node('settings-ingress-name');
  name.value = 'renamed'; name.oninput({target: name});
  assert.equal(f.view.hasDirty(), true);
  const savedConfirm = globalThis.confirm;
  globalThis.confirm = () => false;
  f.view.selectTab('provider');
  assert.equal(f.view.activeTab(), 'provider', 'navigation preserves drafts without a confirmation');
  assert.equal(f.view.ingressDraft().name, 'renamed');
  assert.equal(f.calls.filter(call => call.method === 'ingress.settings.save').length, 0);
  f.view.selectTab('ingress');
  globalThis.confirm = savedConfirm;
  await f.view.save();
  const save = f.calls.find(call => call.method === 'ingress.settings.save');
  assert.ok(save);
  assert.equal(save.params.expected_revision, 0);
  assert.equal(save.params.ingress.name, 'renamed');
  assert.equal(save.params.ingress.config.safe, true);
  assert.equal(f.view.hasDirty(), false);
  await f.view.reset();
  assert.ok(f.calls.some(call => call.method === 'ingress.settings.reset' && call.params.expected_revision === 1));

  const old = fixture(t, handler, {capabilities: SETTINGS_CAPABILITIES});
  old.view.open();
  assert.equal(old.node('settings-tab-ingress').hidden, true);
  assert.equal(old.calls.some(call => call.method.startsWith('ingress.settings.')), false);
});

test('provider save re-reads the full catalog and clears stale credential sources', async t => {
  const fresh = clone(editable);
  fresh.providers.legacy.api_key_env = '';
  fresh.providers.legacy.api_key_file = '';
  fresh.providers.legacy.name = 'Fresh provider';
  let saved = false;
  const f = fixture(t, (method) => {
    if (method === 'provider.settings.get') {
      return saved
        ? {catalog: clone(fresh), source: 'settings', settings_file: 'provider-catalog.json', credentials_supported: true, credential_state: {legacy: 'configured'}}
        : {catalog: clone(editable), source: 'config', settings_file: 'provider-catalog.json', credentials_supported: true, credential_state: {legacy: 'configured'}};
    }
    if (method === 'provider.settings.save') {
      saved = true;
      return {catalog: clone(sanitized), source: 'settings', credentials_supported: true, credential_state: {legacy: 'configured'}};
    }
    throw new Error('Unexpected RPC ' + method);
  }, {capabilities: [...SETTINGS_CAPABILITIES, 'provider.settings.credentials']});
  await f.view.load();
  const key = f.view.draft().providers[0].key;
  const input = descendants(f.node('settings-providers')).find(node => node.id === 'settings-provider-' + key + '-api-key');
  input.value = 'sk-test-only-not-real'; input.oninput({target: input});
  await f.view.save();
  const methods = f.calls.map(call => call.method);
  assert.deepEqual(methods.slice(-2), ['provider.settings.save', 'provider.settings.get']);
  assert.equal(f.view.draft().providers[0].name, 'Fresh provider');
  assert.equal(f.view.draft().providers[0].api_key_env, '');
  assert.equal(f.view.draft().providers[0].api_key_file, '');
  const freshKey = f.view.draft().providers[0].key;
  const freshInput = descendants(f.node('settings-providers')).find(node => node.id === 'settings-provider-' + freshKey + '-api-key');
  assert.equal(freshInput.value, '');
  assert.match(f.node('settings-status').textContent, /已重新读取服务端目录/);
  assert.match(f.node('settings-source').textContent, /本地设置文件/);
});

test('provider save refresh failure keeps saved status and disables save until reload', async t => {
  let saved = false, getCount = 0;
  const f = fixture(t, (method) => {
    if (method === 'provider.settings.get') {
      getCount += 1;
      if (saved) throw new Error('get unavailable');
      return {catalog: clone(editable), source: 'config', settings_file: 'provider-catalog.json', credentials_supported: true, credential_state: {legacy: 'configured'}};
    }
    if (method === 'provider.settings.save') {
      saved = true;
      return {catalog: clone(sanitized), source: 'settings', credentials_supported: true, credential_state: {legacy: 'configured'}};
    }
    throw new Error('Unexpected RPC ' + method);
  }, {capabilities: [...SETTINGS_CAPABILITIES, 'provider.settings.credentials']});
  await f.view.load();
  const key = f.view.draft().providers[0].key;
  const input = descendants(f.node('settings-providers')).find(node => node.id === 'settings-provider-' + key + '-api-key');
  input.value = 'sk-test-only-not-real'; input.oninput({target: input});
  await f.view.save();
  assert.equal(getCount, 2);
  assert.equal(f.view.draft().providers[0].api_key_env, '');
  assert.equal(f.view.draft().providers[0].api_key_file, '');
  assert.match(f.node('settings-status').textContent, /已保存但回读失败，请重新读取/);
  assert.equal(f.node('settings-save').disabled, true);
  assert.match(f.node('settings-dirty').textContent, /重新读取/);
});

test('provider add/model templates come only from Core defaults and limits can widen', async t => {
  const f = fixture(t);
  await f.view.load();
  f.view.addProvider();
  const added = f.view.draft().providers.at(-1);
  assert.equal(added.name, providerDefaults.provider.name);
  assert.equal(added.profile, providerDefaults.provider.profile);
  assert.equal(added.base_url, providerDefaults.provider.base_url);
  assert.equal(added.models.length, 0);
  f.view.addModel(added.key);
  assert.equal(added.models[0].wire_model, providerDefaults.model.wire_model);
  assert.equal(added.models[0].context_window, String(providerDefaults.model.context_window));
  f.view.addModel(f.view.draft().providers[0].key);
  assert.equal(f.view.draft().providers[0].models.at(-1).wire_model, providerDefaults.model.wire_model);

  const old = fixture(t, (method) => {
    if (method === 'provider.settings.get') return {catalog: clone(editable), source: 'config', settings_file: 'provider-catalog.json'};
    throw new Error('unexpected ' + method);
  });
  await old.view.load();
  assert.equal(old.node('settings-add-provider').disabled, true);
  const before = old.view.draft().providers.length;
  old.view.addProvider();
  assert.equal(old.view.draft().providers.length, before);
  assert.match(old.node('settings-provider-template-note').textContent, /未提供默认模板/);

  const draft = fromEditableCatalog(clone(editable), {provider: providerDefaults.provider, model: providerDefaults.model});
  draft.providers[0].profile = 'custom_profile';
  draft.providers[0].name = '';
  assert.equal(validateDraft(draft, providerLimits).some(error => /profile/.test(error)), false);
  assert.equal(validateDraft(draft, providerLimits).some(error => /名称/.test(error)), false);
  assert.equal(toEditableCatalog(draft).providers.legacy.profile, 'custom_profile');
  const widened = {...providerLimits, max_id_bytes: 256, max_label_bytes: 1024, max_base_url_bytes: 8192,
    max_api_key_file_bytes: 8192, max_timeout_ms: 999999999, max_tokens: 999999999, max_levels: 99,
    max_providers: 200, max_models: 2000};
  draft.providers[0].id = 'p'.repeat(200);
  draft.providers[0].name = 'n'.repeat(700);
  draft.default = {provider_id: draft.providers[0].id, model_id: draft.providers[0].models[0].id};
  assert.equal(validateDraft(draft, providerLimits).length > 0, true);
  assert.deepEqual(validateDraft(draft, widened), []);
});

test('provider profile dropdown offers OpenAI Responses and saves it verbatim', async t => {
  const revision = 'a'.repeat(64);
  const f = fixture(t, method => {
    if (method === 'provider.settings.get') return {catalog: clone(editable), source: 'config',
      settings_file: 'provider-catalog.json', defaults: clone(providerDefaults), limits: clone(providerLimits), revision};
    if (method === 'provider.settings.save') return {catalog: clone(sanitized), source: 'settings',
      defaults: clone(providerDefaults), limits: clone(providerLimits), revision: 'b'.repeat(64)};
    throw new Error('Unexpected RPC ' + method);
  });
  await f.view.load();
  const {select, options} = profileSelect(f);
  assert.deepEqual(options, ['deep_seek', 'open_ai', 'open_ai_responses', 'anthropic_messages']);
  assert.equal(select.value, 'deep_seek');
  select.value = 'open_ai_responses';
  select.onchange({target: select});
  assert.equal(f.view.draft().providers[0].profile, 'open_ai_responses');
  assert.equal(f.view.hasDirty(), true);
  const provider = f.view.draft().providers[0];
  f.view.updateModelField(provider.key, provider.models[0].key, 'thinking_level_mapText', '{"high":{"reasoning_effort":"high"}}');
  await f.view.save();
  const save = f.calls.find(call => call.method === 'provider.settings.save');
  assert.ok(save, 'provider.settings.save not called');
  assert.equal(save.params.catalog.providers.legacy.profile, 'open_ai_responses');
  assert.equal(save.params.expected_revision, revision);
});

test('provider profile dropdown offers Anthropic Messages and saves it verbatim with expected_revision', async t => {
  const revision = 'c'.repeat(64);
  const textCatalog=clone(editable);
  Object.assign(textCatalog.providers.legacy.models.default,{thinking:false,thinking_levels:[],default_thinking_level:null,thinking_level_map:{}});
  const f = fixture(t, method => {
    if (method === 'provider.settings.get') return {catalog: clone(textCatalog), source: 'config',
      settings_file: 'provider-catalog.json', defaults: clone(providerDefaults), limits: clone(providerLimits), revision};
    if (method === 'provider.settings.save') return {catalog: clone(sanitized), source: 'settings',
      defaults: clone(providerDefaults), limits: clone(providerLimits), revision: 'd'.repeat(64)};
    throw new Error('Unexpected RPC ' + method);
  });
  await f.view.load();
  const {select, options, labels} = profileSelect(f);
  assert.deepEqual(options, ['deep_seek', 'open_ai', 'open_ai_responses', 'anthropic_messages']);
  assert.deepEqual(labels, ['DeepSeek 原生', 'OpenAI 兼容', 'OpenAI Responses', 'Anthropic Messages']);
  assert.equal(select.value, 'deep_seek');
  select.value = 'anthropic_messages';
  select.onchange({target: select});
  assert.equal(f.view.draft().providers[0].profile, 'anthropic_messages');
  assert.equal(f.view.hasDirty(), true);
  await f.view.save();
  const save = f.calls.find(call => call.method === 'provider.settings.save');
  assert.ok(save, 'provider.settings.save not called');
  assert.equal(save.params.catalog.providers.legacy.profile, 'anthropic_messages');
  assert.equal(save.params.expected_revision, revision);
});

test('provider profile dropdown keeps the existing open_ai option and save value', async t => {
  const openAi = clone(editable);
  openAi.providers.legacy.profile = 'open_ai';
  const f = fixture(t, method => {
    if (method === 'provider.settings.get') return {catalog: clone(openAi), source: 'config',
      settings_file: 'provider-catalog.json', defaults: clone(providerDefaults), limits: clone(providerLimits)};
    if (method === 'provider.settings.save') return {catalog: clone(sanitized), source: 'settings',
      defaults: clone(providerDefaults), limits: clone(providerLimits)};
    throw new Error('Unexpected RPC ' + method);
  });
  await f.view.load();
  const {select, options} = profileSelect(f);
  assert.equal(select.value, 'open_ai');
  assert.deepEqual(options, ['deep_seek', 'open_ai', 'open_ai_responses', 'anthropic_messages']);
  await f.view.save();
  assert.match(f.node('settings-status').textContent, /Chat Completions.*请清空默认思考挡位/);
  assert.equal(f.calls.filter(({method}) => method === 'provider.settings.save').length, 0);
  const provider = f.view.draft().providers[0];
  f.view.updateModelField(provider.key, provider.models[0].key, 'default_thinking_level', '');
  await f.view.save();
  const save = f.calls.find(call => call.method === 'provider.settings.save');
  assert.ok(save, 'provider.settings.save not called');
  assert.equal(save.params.catalog.providers.legacy.profile, 'open_ai');
});

test('provider profile dropdown keeps unknown profiles as the original value', async t => {
  const unknown = 'legacy_custom_profile';
  const custom = clone(editable);
  custom.providers.legacy.profile = unknown;
  const f = fixture(t, method => {
    if (method === 'provider.settings.get') return {catalog: clone(custom), source: 'config',
      settings_file: 'provider-catalog.json', defaults: clone(providerDefaults), limits: clone(providerLimits)};
    if (method === 'provider.settings.save') return {catalog: clone(sanitized), source: 'settings',
      defaults: clone(providerDefaults), limits: clone(providerLimits)};
    throw new Error('Unexpected RPC ' + method);
  });
  await f.view.load();
  const {select, options, labels} = profileSelect(f);
  assert.equal(select.value, unknown);
  assert.deepEqual(options, ['deep_seek', 'open_ai', 'open_ai_responses', 'anthropic_messages', unknown]);
  assert.deepEqual(labels, ['DeepSeek 原生', 'OpenAI 兼容', 'OpenAI Responses', 'Anthropic Messages',
    '未知协议（原值：' + unknown + '）']);
  await f.view.save();
  const save = f.calls.find(call => call.method === 'provider.settings.save');
  assert.ok(save, 'provider.settings.save not called');
  assert.equal(save.params.catalog.providers.legacy.profile, unknown);
});

test('provider-only capability loss invalidates an in-flight get', async t => {
  let resolveGet;
  const f = fixture(t, method => {
    if (method === 'provider.settings.get') {
      return new Promise(resolve => {
        resolveGet = () => resolve({catalog: clone(editable), source: 'config',
          defaults: clone(providerDefaults), limits: clone(providerLimits)});
      });
    }
    throw new Error('unexpected ' + method);
  }, {capabilities: [...SETTINGS_CAPABILITIES, ...HARNESS_CAPABILITIES]});
  const pending = f.view.load();
  assert.equal(typeof resolveGet, 'function');
  for (const cap of SETTINGS_CAPABILITIES) f.state.capabilities.delete(cap);
  f.view.sync();
  resolveGet();
  await pending;
  assert.equal(f.view.draft(), null);
  assert.equal(f.node('settings-add-provider').disabled, true);
});
test('provider-only capability loss clears the provider draft without hiding the dialog', async t => {
  const f = fixture(t, defaultHandler, {capabilities: [...SETTINGS_CAPABILITIES, ...HARNESS_CAPABILITIES]});
  await f.view.load();
  assert.ok(f.view.draft());
  for (const cap of SETTINGS_CAPABILITIES) f.state.capabilities.delete(cap);
  f.view.sync();
  assert.equal(f.view.draft(), null);
  assert.equal(f.node('settings-add-provider').disabled, true);
});
test('a later old-Core get clears defaults without a local clear', async t => {
  let withDefaults = true;
  const f = fixture(t, method => {
    if (method === 'provider.settings.get') {
      return {catalog: clone(editable), source: 'config', settings_file: 'provider-catalog.json',
        ...(withDefaults ? {defaults: clone(providerDefaults), limits: clone(providerLimits)} : {})};
    }
    throw new Error('unexpected ' + method);
  });
  await f.view.load();
  assert.equal(f.node('settings-add-provider').disabled, false);
  withDefaults = false;
  await f.view.load();
  assert.equal(f.node('settings-add-provider').disabled, true);
  const before = f.view.draft().providers.length;
  f.view.addProvider();
  assert.equal(f.view.draft().providers.length, before);
});

test('bottom provider collapse preserves DOM edits, active settings tab and focus', async t => {
  const catalog=clone(editable);
  const {f,field}=thinkingFixture(t,catalog);
  await f.view.open();
  const toggle=field('toggle'), collapse=field('collapse-bottom');
  const body=globalThis.document.getElementById(toggle.getAttribute('aria-controls'));
  assert.equal(collapse.getAttribute('aria-controls'),body.id);
  assert.equal(collapse.type,'button');
  toggle.onclick();
  const alias=field('reasoning-alias'), name=field('name');
  alias.value='unsubmitted-name';
  name.value='Unsaved provider name';name.oninput({target:name});
  const before=f.calls.length;
  collapse.onclick();
  assert.equal(body.hidden,true);
  assert.equal(toggle.getAttribute('aria-expanded'),'false');
  assert.equal(toggle.focused,true);
  assert.equal(f.node('settings-dialog').open,true);
  assert.equal(f.view.hasDirty(),true);
  assert.equal(f.calls.length,before);
  toggle.onclick();
  assert.equal(body.hidden,false);
  assert.equal(field('reasoning-alias'),alias);
  assert.equal(alias.value,'unsubmitted-name');
  assert.equal(f.view.draft().providers[0].name,'Unsaved provider name');
});

test('collapseAll closes a newly expanded provider without cluttering settings status', async t => {
  const f = fixture(t);
  await f.view.open();
  f.view.addProvider();
  const key = f.view.draft().providers.at(-1).key;
  const body = () => globalThis.document.getElementById('settings-provider-body-' + key);
  assert.equal(body().hidden, false);
  f.node('settings-body').scrollTop = 120;
  f.node('team-observer-body').scrollTop = 40;
  f.view.collapseAll();
  assert.equal(body().hidden, true);
  assert.equal(f.node('settings-body').scrollTop, 0);
  assert.equal(f.node('team-observer-body').scrollTop, 40);
  assert.equal(f.node('settings-status').textContent, '');
});


test('DeepSeek preset settings round-trip and reject multiple enabled search suppliers', () => {
  const catalog = clone(editable);
  catalog.providers.legacy.plugin = 'deepseek';
  catalog.providers.legacy.web_search = true;
  const draft = fromEditableCatalog(catalog);
  assert.deepEqual(toEditableCatalog(draft),catalog);
  assert.equal(validateDraft(draft).length,0);
  const other = {...draft.providers[0],id:'other',key:'other'};
  draft.providers.push(other);
  assert.ok(validateDraft(draft).some(message => message.includes('网页搜索只能')));
  other.enabled=false;
  assert.equal(validateDraft(draft).length,0);
  draft.providers[0].profile='open_ai';
  assert.ok(validateDraft(draft).some(message => message.includes('deep_seek')));
});


test('cancel keeps the editor intact and confirmed close drops settings including unsaved keys', async t => {
  const f=fixture(t,credentialHandler,{capabilities:[...SETTINGS_CAPABILITIES,'provider.settings.credentials']});
  await f.view.load();
  const key=f.view.draft().providers[0].key;
  f.view.updateProviderField(key,'name','Retained name');
  const input=descendants(f.node('settings-providers')).find(node=>node.id==='settings-provider-'+key+'-api-key');
  input.value='fake-unsaved-key'; input.oninput({target:input});
  globalThis.confirm=()=>false;
  assert.equal(f.view.close(),false);
  assert.equal(input.value,'fake-unsaved-key');
  assert.equal(f.view.draft().providers[0].name,'Retained name');
  globalThis.confirm=()=>true;
  assert.equal(f.view.close(),true);
  assert.equal(input.value,'');
  assert.equal(f.view.draft(),null);
  assert.equal(f.view.hasDirty(),false);
  assert.equal(f.calls.some(call=>call.method==='provider.settings.save'),false);
});


test('headers reject every static source rather than guessing secret-like names', () => {
  for (const value of [{value:'synthetic-secret'}, {value:'public',value_env:'ENV'}, {}, {value_env:''}, {value_env:'INVALID-NAME'}]) {
    assert.ok(mutated(draft => {draft.providers[0].headersText=JSON.stringify({'X-Tenant':value});}).some(error=>/请求头 JSON/.test(error)));
  }
  assert.deepEqual(mutated(draft => {draft.providers[0].headersText='{"X-Tenant":{"value_env":"TENANT_ENV"}}';}), []);
});

test('search Allow follows semantic transport identity and fails closed on malformed drafts', async t => {
  const originalHeaders={'X-Org':{value_env:'ORG_ENV'},'X-Trace':{value_env:'TRACE_ENV'}};
  for (const [label, field, value, clear] of [
    ['case/order/whitespace', 'headersText', JSON.stringify({'x-trace':{value_env:'TRACE_ENV'},'x-org':{value_env:'ORG_ENV'}},null,4), false],
    ['same proxy ENV', 'proxyText', ' { "url_env" : "HTTPS_PROXY" } ', false],
    ['new header', 'headersText', JSON.stringify({...originalHeaders,'X-New':{value_env:'NEW_ENV'}}), true],
    ['removed header', 'headersText', JSON.stringify({'X-Org':{value_env:'ORG_ENV'}}), true],
    ['changed header ENV', 'headersText', JSON.stringify({...originalHeaders,'X-Org':{value_env:'OTHER_ORG'}}), true],
    ['duplicate header case', 'headersText', JSON.stringify({...originalHeaders,'x-org':{value_env:'ORG_ENV'}}), true],
    ['static header', 'headersText', '{"X-Org":{"value":"synthetic-secret"}}', true],
    ['invalid header name', 'headersText', '{"bad header":{"value_env":"REF"}}', true],
    ['control in header name', 'headersText', JSON.stringify({'bad\u0000header':{value_env:'REF'}}), true],
    ['invalid header ENV', 'headersText', '{"X-Org":{"value_env":"INVALID-NAME"}}', true],
    ['bad JSON', 'headersText', '{', true],
    ['proxy reference', 'proxyText', '{"url_env":"OTHER_PROXY"}', true],
    ['proxy variant', 'proxyText', '{"url":"https://proxy.example/"}', true],
    ['proxy removed', 'proxyText', 'null', true],
    ['proxy invalid ENV', 'proxyText', '{"url_env":"INVALID-NAME"}', true],
    ['proxy invalid JSON', 'proxyText', '{', true],
    ['label', 'name', 'Another label', false],
    ['credential source', 'api_key_env', 'ROTATED_API_KEY', false],
    ['timeout', 'idle_timeout_ms', '31000', false],
  ]) await t.test(label, async sub => {
    const catalog=clone(editable);catalog.providers.legacy.web_search=true;
    catalog.providers.legacy.web_search_policy={mode:'allow',binding_sha256:'a'.repeat(64)};
    const f=fixture(sub,()=>({catalog,revision:'rev:1',search_policy_review:{provider_id:'legacy',profile:'deep_seek',endpoint:'https://api.deepseek.com/v1/tools/search',binding_sha256:'a'.repeat(64),transport:{headers:{'x-org':'ORG_ENV','x-trace':'TRACE_ENV'},proxy:{url_env:'HTTPS_PROXY'}}}}));
    await f.view.load();
    const key=f.view.draft().providers[0].key;
    f.view.updateProviderField(key,field,value);
    const choice=descendants(f.node('settings-providers')).find(node=>node.id==='settings-provider-'+key+'-web_search_policy');
    assert.equal(choice.checked,!clear);
    assert.equal(choice.disabled,clear);
    assert.equal(f.view.draft().providers[0].web_search_policy===null,clear);
    if(clear){choice.checked=true;choice.onchange({target:choice});assert.equal(choice.checked,false);}
    assert.deepEqual(f.calls.map(call=>call.method),['provider.settings.get']);
  });
});

test('canonical static proxies retain review but routing or invalid URL changes clear it', async t => {
  for(const [value, clear, label] of [['https://proxy.example/',false],['HTTPS://Proxy.Example:443',false],['http://proxy.example/',true],['https://other.example/',true],['https://proxy.example:8443/',true],['https://user:pass@proxy.example/',true],['https://proxy.example/?',true],['https://proxy.example/#',true],[' https://proxy.example/',true],['https://proxy.example/path',true],['https://proxy.example/\n',true],
    ['https://proxy.example/\u0085/..',true,'C1 control removed by URL normalization'],
    ['https://proxy.example/'+'é'.repeat(2048)+'/..',true,'UTF-8 byte cap before URL normalization'],
    ['https://proxy.example/\uD800/..',true,'unpaired surrogate removed by URL normalization'],
  ]) await t.test(label ?? JSON.stringify(value),async sub=>{
    const catalog=clone(editable),p=catalog.providers.legacy;
    p.web_search=true;p.proxy={url:'https://proxy.example:443'};p.web_search_policy={mode:'allow',binding_sha256:'a'.repeat(64)};
    const f=fixture(sub,()=>({catalog,revision:'rev:1',search_policy_review:{provider_id:'legacy',profile:p.profile,endpoint:p.base_url+'/v1/tools/search',binding_sha256:'a'.repeat(64),transport:{headers:{'x-org':'ORG_ENV','x-trace':'TRACE_ENV'},proxy:{url:'https://proxy.example/'}}}}));
    await f.view.load();
    f.view.updateProviderField(f.view.draft().providers[0].key,'proxyText',JSON.stringify({url:value}));
    assert.equal(f.view.draft().providers[0].web_search_policy===null,clear);
  });
});

test('missing, malformed or mismatched transport review cannot authorize Allow', async t => {
  for(const transport of [undefined,{}, {headers:{},proxy:null}, {headers:{'x-org':'OTHER','x-trace':'TRACE_ENV'},proxy:{url_env:'HTTPS_PROXY'}}, {headers:{'x-org':'ORG_ENV','x-trace':'TRACE_ENV'},proxy:{url_env:'OTHER'}}]) await t.test(JSON.stringify(transport)??'legacy review',async sub=>{
    const catalog=clone(editable);catalog.providers.legacy.web_search=true;
    const review={provider_id:'legacy',profile:'deep_seek',endpoint:'https://api.deepseek.com/v1/tools/search',binding_sha256:'a'.repeat(64)};
    if(transport!==undefined)review.transport=transport;
    const f=fixture(sub,()=>({catalog,revision:'rev:1',search_policy_review:review}));
    await f.view.load();
    const choice=descendants(f.node('settings-providers')).find(node=>node.id?.endsWith('-web_search_policy'));
    assert.equal(choice.disabled,true);choice.checked=true;choice.onchange({target:choice});assert.equal(choice.checked,false);
  });
});

test('search Allow can only be staged after reviewing the saved target', async t => {
  let saved = clone(editable), revision = 1;
  saved.providers.legacy.web_search = true;
  const writes = [];
  const f = fixture(t, (method, params) => {
    if (method === 'provider.settings.get') {
      const p = saved.providers.legacy;
      const first = p.base_url === 'https://api.deepseek.com';
      return {catalog: clone(saved), defaults: clone(providerDefaults), limits: clone(providerLimits),
        revision: 'rev:' + revision, search_policy_review: p.web_search
          ? {provider_id:'legacy', profile:p.profile, endpoint:p.base_url + '/v1/tools/search',
              transport:{headers:{'x-org':'ORG_ENV','x-trace':'TRACE_ENV'},proxy:{url_env:'HTTPS_PROXY'}},
              binding_sha256:(first ? 'a' : 'b').repeat(64)} : null};
    }
    assert.equal(method, 'provider.settings.save');
    assert.equal(params.expected_revision, 'rev:' + revision);
    writes.push(clone(params.catalog));
    saved = clone(params.catalog);
    revision++;
    return {catalog:clone(sanitized), revision:'rev:' + revision};
  });
  const field = name => {
    const key = f.view.draft().providers[0].key;
    return descendants(f.node('settings-providers')).find(node => node.id === 'settings-provider-' + key + '-' + name);
  };
  const pick = (choice, checked) => { choice.checked = checked; choice.onchange({target:choice}); };
  await f.view.load();
  const rows = descendants(f.node('settings-providers'))
    .filter(node => node.className?.includes('settings-toggle-row'));
  assert.deepEqual(rows.map(row => row.childNodes.find(node => node.id)?.id.split('-').at(-1)),
    ['enabled', 'web_search', 'web_search_policy']);
  assert.equal(field('web_search_policy').disabled, false);
  assert.equal(field('web_search_policy').checked, false);
  assert.equal(field('web_search_policy').className, 'settings-toggle-input');
  assert.equal(field('web_search_policy').getAttribute('role'), 'switch');
  const helpTrigger = field('web_search_policy-help-trigger');
  const helpNote = field('web_search_policy_hint');
  assert.ok(helpTrigger && helpNote);
  assert.equal(helpTrigger.type, 'button');
  assert.equal(helpTrigger.getAttribute('data-field-help'), '');
  assert.equal(helpTrigger.getAttribute('aria-controls'), helpNote.id);
  assert.equal(helpTrigger.getAttribute('aria-expanded'), 'false');
  assert.match(helpTrigger.getAttribute('aria-label'), /信任已核对的搜索端点与传输配置/);
  assert.equal(helpNote.hidden, true);
  assert.equal(helpNote.getAttribute('role'), 'note');
  assert.equal(field('web_search_policy').getAttribute('aria-describedby'), helpNote.id);
  const policyRow = rows.find(row => descendants(row).includes(helpTrigger));
  assert.ok(policyRow);
  assert.ok(descendants(policyRow).includes(helpNote), 'help panel stays inside the toggle row');
  assert.equal(descendants(policyRow).some(node => node.className?.includes('settings-toggle-hint')), false);
  assert.match(helpNote.textContent, /https:\/\/api\.deepseek\.com\/v1\/tools\/search/);
  assert.match(helpNote.textContent, /请求头 ENV 引用：x-org → ORG_ENV；x-trace → TRACE_ENV/);
  assert.match(helpNote.textContent, /代理：ENV HTTPS_PROXY/);
  assert.match(helpNote.textContent, /可跳过常规审批/);
  pick(field('web_search_policy'), true);
  await f.view.save();
  assert.deepEqual(writes[0].providers.legacy.web_search_policy, {mode:'allow',binding_sha256:'a'.repeat(64)});

  const key = f.view.draft().providers[0].key;
  f.view.updateProviderField(key, 'base_url', 'https://search.example.test');
  const choice = field('web_search_policy');
  assert.equal(choice.disabled, true);
  assert.equal(choice.checked, false);
  pick(choice, true);
  assert.equal(choice.checked, false);
  assert.match(field('web_search_policy_hint').textContent, /先以 Ask 保存/);
  await f.view.save();
  assert.equal(writes[1].providers.legacy.base_url, 'https://search.example.test');
  assert.equal(Object.hasOwn(writes[1].providers.legacy,'web_search_policy'), false);

  assert.equal(field('web_search_policy').disabled, false);
  assert.equal(field('web_search_policy').checked, false);
  assert.match(field('web_search_policy_hint').textContent, /search\.example\.test/);
  pick(field('web_search_policy'), true);
  await f.view.save();
  assert.deepEqual(writes[2].providers.legacy.web_search_policy, {mode:'allow',binding_sha256:'b'.repeat(64)});
});


test('reconnection and failed post-save refresh invalidate search Allow review', async t => {
  for (const event of ['reconnect','failed refresh']) {
    await t.test(event, async sub => {
      const catalog = clone(editable);
      catalog.providers.legacy.web_search = true;
      let failRead = false;
      const f = fixture(sub, method => {
        if (method === 'provider.settings.get') {
          if (failRead) throw new Error('fixture refresh failed');
          return {catalog:clone(catalog),defaults:clone(providerDefaults),limits:clone(providerLimits),
            revision:'rev:1',search_policy_review:{provider_id:'legacy',profile:'deep_seek',
              endpoint:'https://api.deepseek.com/v1/tools/search',binding_sha256:'a'.repeat(64),
              transport:{headers:{'x-org':'ORG_ENV','x-trace':'TRACE_ENV'},proxy:{url_env:'HTTPS_PROXY'}}}};
        }
        assert.equal(method,'provider.settings.save');
        failRead = true;
        return {catalog:clone(sanitized),revision:'rev:2'};
      });
      f.view.sync();
      await f.view.load();
      const key=f.view.draft().providers[0].key;
      const field=()=>descendants(f.node('settings-providers')).find(
        node=>node.id==='settings-provider-'+key+'-web_search_policy');
      assert.equal(field().disabled,false);
      if (event==='reconnect') {
        f.state.connectionEpoch++;
        f.view.sync();
      } else {
        f.view.updateProviderField(key,'name','fixture edit');
        await f.view.save();
      }
      const choice=field();
      assert.equal(choice.disabled,true);
      choice.checked=true;
      choice.onchange({target:choice});
      assert.equal(choice.checked,false);
      assert.equal(f.view.draft().providers[0].web_search_policy,null);
    });
  }
});

for (const error of [Object.assign(new Error('private'), {status: 503}), new TypeError('private')]) {
  test(`uncertain Provider save blocks save and reset until a successful read (${error.status ?? error.name})`, async t => {
    let revision = 'rev:1', blockRead = false;
    const f = fixture(t, method => {
      if (method === 'provider.settings.get' && !blockRead) return {catalog: clone(editable), revision};
      throw error;
    });
    await f.view.load();
    await f.view.save();
    assert.match(f.node('settings-status').textContent, /重新读取/);
    assert.doesNotMatch(f.node('settings-status').textContent, /private/);
    assert.equal(f.node('settings-save').disabled, true);
    assert.equal(f.node('settings-reset').disabled, true);
    blockRead = true;
    await f.view.load();
    await f.view.save();
    await f.view.reset();
    assert.deepEqual(f.calls.filter(call => call.method !== 'provider.settings.get').map(call => call.method), ['provider.settings.save']);
    blockRead = false; revision = 'rev:2';
    await f.view.load();
    assert.equal(f.node('settings-save').disabled, true);
    f.view.updateProviderField(f.view.draft().providers[0].key, 'name', 'Next edit');
    assert.equal(f.node('settings-save').disabled, false);
    await f.view.save();
    assert.equal(f.calls.at(-1).params.expected_revision, 'rev:2');
  });
}
for (const duringRefresh of [false, true]) {
  test(`Provider HTTP 401 reaches the shared error handler without exposing details (refresh: ${duringRefresh})`, async t => {
    const unauthorized = Object.assign(new Error('private key'), {status: 401, data: {secret:'private key'}});
    let loaded = false;
    const f = fixture(t, method => {
      if (method === 'provider.settings.get' && !loaded) {loaded = true; return {catalog: clone(editable)};}
      if (duringRefresh && method === 'provider.settings.save') return {catalog: clone(sanitized)};
      throw unauthorized;
    });
    await f.view.load();
    await f.view.save();
    assert.deepEqual(f.errors, [{status: 401, message: '登录已失效，请重新登录'}]);
    assert.doesNotMatch(f.node('settings-status').textContent, /private/);
  });
}

test('provider behavior switches render in one aligned group with stable field ids', async t => {
  const f = fixture(t, method => {
    if (method === 'provider.settings.get') return {catalog: clone(editable), defaults: clone(providerDefaults), limits: clone(providerLimits)};
    throw new Error('unexpected ' + method);
  });
  await f.view.load();
  const nodes = descendants(f.node('settings-providers'));
  const group = nodes.find(node => node.className?.includes('settings-toggle-group'));
  assert.ok(group, 'provider switches are grouped');
  const rows = descendants(group).filter(node => node.className?.includes('settings-toggle-row'));
  assert.equal(rows.length, 1, 'the enabled switch is always present');
  const key = f.view.draft().providers[0].key;
  const input = rows[0].childNodes.find(node => node.id === 'settings-provider-' + key + '-enabled');
  assert.ok(input, 'the stable provider field id is kept');
  assert.equal(input.className, 'settings-toggle-input');
  assert.equal(input.type, 'checkbox');
  assert.equal(input.getAttribute('role'), 'switch');
  assert.equal(rows[0].tagName, 'DIV');
  assert.ok(descendants(rows[0]).some(node => node.tagName === 'LABEL'
    && node.getAttribute('for') === 'settings-provider-' + key + '-enabled'));
  const enabledHelp = rows[0].childNodes.find(node => node.id === 'settings-provider-' + key + '-enabled-help');
  assert.ok(enabledHelp && enabledHelp.hidden === true, 'toggle help stays inside its row to preserve group separators');
  assert.equal(input.getAttribute('aria-describedby'), enabledHelp.id);
  assert.match(descendants(group).find(node => node.className?.includes('settings-toggle-group-title')).textContent, /行为与开关/);
});

// A committed provider write only proves persistence. Until the authoritative
// catalog GET has been reviewed, the footer must say so and every control must
// stay locked; a superseded, uncertain or malformed write must never look done.
function deferredHandle() {
  let resolve, reject;
  const promise = new Promise((res, rej) => { resolve = res; reject = rej; });
  return {promise, resolve, reject};
}
const settle = () => new Promise(resolve => setTimeout(resolve, 0));
const CREDENTIAL_CAPABILITIES = {capabilities: [...SETTINGS_CAPABILITIES, 'provider.settings.credentials']};
function typeOneTimeKey(f) {
  const key = f.view.draft().providers[0].key;
  const input = descendants(f.node('settings-providers')).find(node => node.id === 'settings-provider-' + key + '-api-key');
  input.value = 'synthetic-one-time-key'; input.oninput({target: input});
  return input;
}

const WRITE_METHOD = {save: 'provider.settings.save', reset: 'provider.settings.reset'};
const SUCCESS_COPY = {save: /已重新读取服务端目录/, reset: /已恢复服务端启动配置；模型选择器已刷新/};
const FAILURE_COPY = {save: /已保存但回读失败，请重新读取/, reset: /已恢复服务端启动配置，但回读失败/};
function committedWriteHandler(action, post, readBack, committed) {
  return method => {
    if (method === WRITE_METHOD[action]) { committed.value = true; return post.promise; }
    if (method === 'provider.settings.get') {
      return committed.value ? readBack.promise : {catalog: clone(editable), revision: 'rev:original'};
    }
    throw new Error('Unexpected RPC ' + method);
  };
}
function credentialSummaryNode(f) {
  const id = 'settings-provider-' + f.view.draft().providers[0].key + '-credential-summary';
  const found = descendants(f.node('settings-providers')).find(node => node.id === id);
  assert.ok(found, 'credential summary missing: ' + id);
  return found;
}
function assertNoPendingClaim(f, message) {
  const dot = credentialSummaryNode(f);
  assert.doesNotMatch(dot.title, /保存时写入|保存时将清除/, message);
  assert.equal(dot.title, dot.getAttribute('aria-label'), 'credential tooltip and label stay in sync');
  assert.equal(dot.textContent, '', 'credential status stays a dot without visible text');
}

test('provider save and reset report the committed read-back wait before the authoritative GET settles', async t => {
  for (const action of ['save', 'reset']) await t.test(action, async sub => {
    const fresh = clone(editable);
    fresh.providers.legacy.name = action === 'save' ? 'Fresh provider' : 'Restored provider';
    const post = deferredHandle(), readBack = deferredHandle(), committed = {value: false};
    const f = fixture(sub, committedWriteHandler(action, post, readBack, committed), CREDENTIAL_CAPABILITIES);
    await f.view.load();
    const input = typeOneTimeKey(f);
    assert.match(credentialSummaryNode(f).title, /已输入新密钥/, 'the pending write claim exists before the write');
    const pending = f.view[action]();
    assert.doesNotMatch(f.node('settings-status').textContent, /已提交/);
    post.resolve({catalog: clone(sanitized), revision: 'rev:receipt'});
    await settle();
    assert.match(f.node('settings-status').textContent, /已提交，正在刷新目录/);
    assert.equal(f.node('settings-status').className, 'status is-ok');
    assert.equal(input.value, '', 'the one-time key is cleared on the receipt, before the read-back');
    assertNoPendingClaim(f, 'the pending write claim is dropped for the read-back phase');
    assert.match(credentialSummaryNode(f).title, /正在等待服务端目录确认/);
    assert.equal(f.node('settings-save').disabled, true);
    assert.equal(f.node('settings-reset').disabled, true);
    assert.match(f.node('settings-dirty').textContent, /重新读取/);
    assert.equal(f.view.draft().providers[0].name, 'Legacy provider', 'the edited draft is not treated as the saved catalog');
    readBack.resolve({catalog: clone(fresh), revision: 'rev:fresh'});
    await pending;
    assert.equal(f.view.draft().providers[0].name, fresh.providers.legacy.name);
    assert.match(f.node('settings-status').textContent, SUCCESS_COPY[action]);
    assert.match(credentialSummaryNode(f).title, /环境变量：PA_PROVIDER_API_KEY/, 'the summary comes from the authoritative catalog');
    assertNoPendingClaim(f, 'the authoritative summary keeps no pending claim');
    assert.equal(f.node('settings-save').disabled, true);
    assert.equal(f.node('settings-reset').disabled, false);
    if (action === 'save') {
      f.view.updateProviderField(f.view.draft().providers[0].key, 'name', 'Next edit');
      assert.equal(f.node('settings-save').disabled, false);
      await f.view.save();
      assert.equal(f.calls.filter(call => call.method === 'provider.settings.save').at(-1).params.expected_revision, 'rev:fresh');
    }
  });
});

test('provider read-back failures keep the committed state distinct and locked for save and reset', async t => {
  const outcomes = {
    'rejected GET': () => ({reject: Object.assign(new Error('private get failure'), {status: 503})}),
    'empty GET': () => ({value: null}),
    'GET without revision': () => ({value: {catalog: clone(editable)}}),
    'blank revision GET': () => ({value: {catalog: clone(editable), revision: '   '}}),
    'unauthorized GET': () => ({reject: Object.assign(new Error('private key'), {status: 401})}),
  };
  for (const action of ['save', 'reset']) {
    for (const [name, outcome] of Object.entries(outcomes)) await t.test(action + ': ' + name, async sub => {
      const post = deferredHandle(), readBack = deferredHandle(), committed = {value: false};
      const f = fixture(sub, committedWriteHandler(action, post, readBack, committed), CREDENTIAL_CAPABILITIES);
      await f.view.load();
      typeOneTimeKey(f);
      const pending = f.view[action]();
      post.resolve({catalog: clone(sanitized), revision: 'rev:receipt'});
      await settle();
      assert.match(f.node('settings-status').textContent, /已提交，正在刷新目录/);
      assertNoPendingClaim(f, 'reading back never keeps the pending claim');
      const result = outcome();
      if (result.reject) readBack.reject(result.reject); else readBack.resolve(result.value);
      await pending;
      assert.doesNotMatch(f.node('settings-status').textContent, /已保存服务商设置|已重新读取服务端目录|模型选择器已刷新/);
      assert.doesNotMatch(f.node('settings-status').textContent, /private/);
      assert.equal(f.node('settings-save').disabled, true);
      assert.equal(f.node('settings-reset').disabled, true);
      if (name === 'unauthorized GET') {
        assert.deepEqual(f.errors, [{status: 401, message: '登录已失效，请重新登录'}]);
      } else {
        assert.match(f.node('settings-status').textContent, FAILURE_COPY[action]);
        assert.equal(f.node('settings-status').className, 'status is-error');
        assert.match(f.node('settings-dirty').textContent, /重新读取/);
      }
    });
  }
});

test('provider writes never report a committed state for superseded, malformed or uncertain results', async t => {
  for (const action of ['save', 'reset']) {
    await t.test(action + ': superseded generation', async sub => {
      const post = deferredHandle();
      const f = fixture(sub, method => {
        if (method === WRITE_METHOD[action]) return post.promise;
        if (method === 'provider.settings.get') return {catalog: clone(editable), revision: 'rev:original'};
        throw new Error('Unexpected RPC ' + method);
      }, CREDENTIAL_CAPABILITIES);
      await f.view.load();
      const input = typeOneTimeKey(f);
      const pending = f.view[action]();
      f.state.connectionEpoch += 1;
      post.resolve({catalog: clone(sanitized), revision: 'rev:receipt'});
      await pending;
      assert.doesNotMatch(f.node('settings-status').textContent, /已提交|已保存服务商设置|已恢复服务端启动配置；/);
      assert.equal(input.value, 'synthetic-one-time-key', 'a superseded write keeps the typed draft untouched');
      assert.match(credentialSummaryNode(f).title, /已输入新密钥/, 'the ignored write leaves its unchanged claim alone');
      assert.equal(f.node('settings-save').disabled, true);
      assert.equal(f.calls.filter(call => call.method === 'provider.settings.get').length, 1);
    });
    await t.test(action + ': malformed receipt', async sub => {
      const f = fixture(sub, method => {
        if (method === 'provider.settings.get') return {catalog: clone(editable), revision: 'rev:original'};
        if (method === WRITE_METHOD[action]) return Promise.resolve({catalog: {}, revision: 'rev:receipt'});
        throw new Error('Unexpected RPC ' + method);
      }, CREDENTIAL_CAPABILITIES);
      await f.view.load();
      typeOneTimeKey(f);
      await f.view[action]();
      assert.doesNotMatch(f.node('settings-status').textContent, /已提交|已保存服务商设置|已恢复服务端启动配置；|已重新读取服务端目录/);
      assert.equal(f.node('settings-status').className, 'status is-error');
      assert.equal(f.node('settings-save').disabled, true);
      assert.equal(f.node('settings-reset').disabled, true);
      assert.equal(f.calls.filter(call => call.method === 'provider.settings.get').length, 1);
    });
    await t.test(action + ': uncertain write rejection', async sub => {
      const f = fixture(sub, method => {
        if (method === 'provider.settings.get') return {catalog: clone(editable), revision: 'rev:original'};
        if (method === WRITE_METHOD[action]) return Promise.reject(new TypeError('private transport failure'));
        throw new Error('Unexpected RPC ' + method);
      }, CREDENTIAL_CAPABILITIES);
      await f.view.load();
      typeOneTimeKey(f);
      await f.view[action]();
      assert.doesNotMatch(f.node('settings-status').textContent, /已提交|已保存服务商设置|已恢复服务端启动配置；|private/);
      assert.match(f.node('settings-status').textContent, /重新读取/);
      assert.equal(f.node('settings-save').disabled, true);
      assert.equal(f.node('settings-reset').disabled, true);
    });
  }
});

test('a late read-back GET after a generation switch neither succeeds nor unlocks', async t => {
  for (const action of ['save', 'reset']) await t.test(action, async sub => {
    const post = deferredHandle(), readBack = deferredHandle(), committed = {value: false};
    const f = fixture(sub, committedWriteHandler(action, post, readBack, committed), CREDENTIAL_CAPABILITIES);
    await f.view.load();
    typeOneTimeKey(f);
    const pending = f.view[action]();
    post.resolve({catalog: clone(sanitized), revision: 'rev:receipt'});
    await settle();
    assert.match(f.node('settings-status').textContent, /已提交，正在刷新目录/);
    f.state.connectionEpoch += 1;
    const late = clone(editable);
    late.providers.legacy.name = 'Stale read-back must not appear';
    readBack.resolve({catalog: late, revision: 'rev:late'});
    await pending;
    assert.doesNotMatch(f.node('settings-status').textContent, /已保存服务商设置|已恢复服务端启动配置；|已重新读取服务端目录|模型选择器已刷新/);
    assert.equal(f.node('settings-save').disabled, true);
    assert.equal(f.node('settings-reset').disabled, true);
    assert.equal(f.view.draft().providers[0].name, 'Legacy provider', 'the late catalog is never applied');
    assert.match(credentialSummaryNode(f).title, /正在等待服务端目录确认/, 'no credential source is claimed from the stale draft');
    assert.equal(f.calls.filter(call => call.method === 'provider.settings.get').length, 2);
  });
});

test('credential removal drops its pending claim while save or reset read-back waits', async t => {
  for (const action of ['save', 'reset']) await t.test(action, async sub => {
    const post = deferredHandle(), readBack = deferredHandle(), committed = {value: false};
    const f = fixture(sub, committedWriteHandler(action, post, readBack, committed), CREDENTIAL_CAPABILITIES);
    await f.view.load();
    const key = f.view.draft().providers[0].key;
    const clear = descendants(f.node('settings-providers')).find(node => node.id === 'settings-provider-' + key + '-clear-credentials');
    assert.ok(clear); clear.onclick();
    assert.match(credentialSummaryNode(f).title, /保存时将清除/);
    const pending = f.view[action]();
    post.resolve({catalog: clone(sanitized), revision: 'rev:receipt'});
    await settle();
    assertNoPendingClaim(f, 'the accepted clear no longer promises a future write');
    assert.match(credentialSummaryNode(f).title, /正在等待服务端目录确认/);
    assert.equal(f.node('settings-save').disabled, true);
    assert.equal(f.node('settings-reset').disabled, true);
    if (action === 'save') {
      const params = f.calls.find(call => call.method === WRITE_METHOD[action]).params;
      assert.deepEqual(params.clear_credentials, ['legacy']);
      assert.equal(Object.hasOwn(params, 'credentials'), false);
    }
    const fresh = clone(editable);
    fresh.providers.legacy.api_key_env = ''; fresh.providers.legacy.api_key_file = '';
    readBack.resolve({catalog: fresh, revision: 'rev:fresh'});
    await pending;
    assertNoPendingClaim(f);
    assert.doesNotMatch(credentialSummaryNode(f).title, /等待服务端目录确认/);
    assert.equal(f.view.draft().providers[0].api_key_env, '');
    assert.equal(f.view.draft().providers[0].api_key_file, '');
  });
});

test('superseded read-back cannot replace a newer editable catalog or its CAS revision', async t => {
  for (const action of ['save', 'reset']) await t.test(action, async sub => {
    const post = deferredHandle(), readBack = deferredHandle();
    const fresh = clone(editable), stale = clone(editable);
    fresh.providers.legacy.name = 'New connection catalog';
    stale.providers.legacy.name = 'Obsolete connection catalog';
    let gets = 0, writes = 0;
    const f = fixture(sub, method => {
      if (method === 'provider.settings.get') {
        gets++;
        if (gets === 1) return {catalog: clone(editable), revision: 'rev:original'};
        if (gets === 2) return readBack.promise;
        return {catalog: clone(fresh), revision: 'rev:new-connection'};
      }
      if (method === 'provider.settings.save' || method === 'provider.settings.reset') {
        if (++writes === 1) return post.promise;
        return {catalog: clone(sanitized), revision: 'rev:next-receipt'};
      }
      throw new Error('Unexpected RPC ' + method);
    }, CREDENTIAL_CAPABILITIES);
    await f.view.load();
    typeOneTimeKey(f);
    const pending = f.view[action]();
    post.resolve({catalog: clone(sanitized), revision: 'rev:receipt'});
    await settle();
    f.state.connectionEpoch += 1; f.view.sync();
    assert.equal(f.node('settings-save').disabled, true);
    await f.view.load();
    const status = f.node('settings-status').textContent;
    const renderedCatalogs = f.refreshed.length;
    readBack.resolve({catalog: stale, revision: 'rev:stale'});
    await pending;
    assert.equal(f.view.draft().providers[0].name, 'New connection catalog');
    assert.equal(f.node('settings-status').textContent, status);
    assert.equal(f.refreshed.length, renderedCatalogs);
    await f.view.save();
    assert.equal(f.calls.filter(call => call.method === 'provider.settings.save').at(-1).params.expected_revision, 'rev:new-connection');
    assert.deepEqual(f.errors, []);
  });
});

test('model budgets distinguish omitted and declared ceilings without blocking unrelated legacy edits', () => {
  const limits = {...providerLimits, default_output_tokens:131072};
  const catalog = clone(editable);
  const model = catalog.providers.legacy.models.default;
  Object.assign(model,{context_window:65536,max_output_tokens:128000,output_tokens:null});
  const saved = fromEditableCatalog(catalog);
  const draft = clone(saved);
  draft.providers[0].name = 'Renamed';
  assert.deepEqual(validateDraft(draft, limits, null, saved), []);
  assert.equal(toEditableCatalog(draft).providers.legacy.models.default.max_output_tokens, 128000);
  const entry = draft.providers[0].models[0];
  assert.match(validateDraft(draft, limits).join(' '), /输入空间/);
  entry.context_window = '128256';
  assert.match(validateDraft(draft, limits, null, saved).join(' '), /输入空间/);
  entry.context_window = '128257';
  assert.deepEqual(validateDraft(draft, limits, null, saved), []);
  entry.context_window = '65536';
  entry.extra.output_tokens = 8192;
  assert.deepEqual(validateDraft(draft, limits), []);
  assert.equal(toEditableCatalog(draft).providers.legacy.models.default.output_tokens, 8192);
  const automatic = fromEditableCatalog(catalog, {automatic_output_models:{legacy:['default']}});
  assert.deepEqual(validateDraft(automatic, limits), []);
  assert.equal(Object.hasOwn(toEditableCatalog(automatic).providers.legacy.models.default,'max_output_tokens'), false);
});

test('output token placeholders track context_window without mutating unset values', async t => {
  assert.equal(suggestedOutputTokens(1000000, 128000), '128000');
  assert.equal(suggestedOutputTokens(500000, 128000), '125000');
  assert.equal(suggestedOutputTokens(256000, 128000), '64000');
  assert.equal(suggestedOutputTokens(262144, 128000), '65536');
  assert.equal(suggestedOutputTokens(131072, 128000), '32768');
  assert.equal(suggestedOutputTokens('', 128000), '128000');
  assert.equal(suggestedOutputTokens(0, 128000), '128000');
  assert.equal(suggestedOutputTokens(1, 128000), '1');
  assert.equal(suggestedOutputTokens(3, 128000), '1');
  assert.equal(suggestedOutputTokens(-1, 128000), '128000');
  assert.equal(suggestedOutputTokens(1.5, 128000), '128000');
  assert.equal(suggestedOutputTokens('1e6', 128000), '128000');
  assert.equal(suggestedOutputTokens('00256000', 128000), '128000');
  assert.equal(suggestedOutputTokens('9007199254740992', 128000), '128000');

  const coreLimits = {...clone(providerLimits), default_output_tokens: 131072};
  const coreDefaults = clone(providerDefaults);
  coreDefaults.model.context_window = 1000000;
  coreDefaults.model.max_output_tokens = 128000;
  coreDefaults.automatic_output_models = {legacy:['default']};
  const cat = clone(editable);
  cat.providers.legacy.profile = 'anthropic_messages';
  cat.providers.legacy.models.default.context_window = 1000000;
  cat.providers.legacy.models.default.max_output_tokens = 128000;
  cat.providers.legacy.models.default.output_tokens = null;
  cat.providers.legacy.models.default.thinking = false;
  cat.providers.legacy.models.default.thinking_levels = [];
  cat.providers.legacy.models.default.default_thinking_level = null;
  cat.providers.legacy.models.default.thinking_level_map = {};
  let savedCatalog = null;
  const f = fixture(t, (method, params) => {
    if (method === 'provider.settings.get') {
      return {catalog: clone(cat), source: 'config', settings_file: 'provider-catalog.json', defaults: clone(coreDefaults), limits: clone(coreLimits)};
    }
    if (method === 'provider.settings.save') {
      assert.equal(params.explicit_output_limits, true);
      savedCatalog = clone(params.catalog);
      return {catalog: clone(sanitized), source: 'settings', defaults: clone(coreDefaults), limits: clone(coreLimits)};
    }
    throw new Error('Unexpected RPC ' + method);
  });
  await f.view.load();
  const model = f.view.draft().providers[0].models[0];
  const byId = id => descendants(f.node('settings-providers')).find(n => n.id === id);
  const winInput = byId('settings-model-' + model.key + '-context_window');
  const maxInput = byId('settings-model-' + model.key + '-max_output_tokens');
  const outInput = byId('settings-model-' + model.key + '-output_tokens');
  assert.equal(maxInput.value, '');
  assert.equal(outInput.placeholder, '128000');
  assert.equal(outInput.value, '');

  winInput.value = '500000';
  winInput.oninput({target: winInput});
  assert.equal(outInput.placeholder, '125000');
  assert.equal(f.view.draft().providers[0].models[0].extra.output_tokens, null);

  winInput.value = '256000';
  winInput.oninput({target: winInput});
  assert.equal(outInput.placeholder, '64000');

  // A declared ceiling does not receive the automatic quarter-window cap.
  maxInput.value = '96000';
  maxInput.oninput({target:maxInput});
  assert.equal(outInput.placeholder, '96000');
  maxInput.value = '16000';
  maxInput.oninput({target: maxInput});
  assert.equal(outInput.placeholder, '16000');

  // Typing the previous automatic ceiling explicitly must survive the save.
  maxInput.value = '128000';
  maxInput.oninput({target:maxInput});
  assert.equal(outInput.placeholder, '128000');
  // Empty output_tokens must remain null on save (never serialize placeholder).
  await f.view.save();
  assert.equal(savedCatalog.providers.legacy.models.default.max_output_tokens, 128000);
  assert.equal(savedCatalog.providers.legacy.models.default.output_tokens, null);
  assert.deepEqual(f.errors, []);
});

test('quick-add presets prefill provider templates and deleting a saved provider supports undo', async t => {
  const f = fixture(t);
  await f.view.load();
  const beforeCount = f.view.draft().providers.length;
  f.view.addProviderPreset('deepseek');
  const added = f.view.draft().providers.at(-1);
  assert.equal(f.view.draft().providers.length, beforeCount + 1);
  assert.equal(added.profile, 'deep_seek');
  assert.equal(added.base_url, 'https://api.deepseek.com');
  assert.equal(added.models.length, 0);
  assert.match(f.node('settings-status').textContent, /DeepSeek/);

  const saved = f.view.draft().providers[0];
  const savedId = saved.id;
  f.view.deleteProvider(saved.key);
  assert.equal(f.view.draft().providers.some(p => p.id === savedId), false);
  assert.equal(f.node('settings-provider-undo').hidden, false);
  f.view.undoDeleteProvider();
  assert.equal(f.view.draft().providers[0].id, savedId);
  assert.equal(f.node('settings-provider-undo').hidden, true);
});

test('probeProvider failure renders humanized error without ReferenceError', async t => {
  const f = fixture(t, defaultHandler, {
    capabilities: [...SETTINGS_CAPABILITIES, 'model.probe'],
    probeProvider: async () => {
      const err = new Error('upstream connect failed');
      err.status = 502;
      throw err;
    },
  });
  await f.view.load();
  const buttons = descendants(f.node('settings-providers')).filter(
    el => el.tagName === 'BUTTON' && el.textContent.includes('测试连接'),
  );
  assert.ok(buttons.length >= 1, 'saved provider should expose a connection test button');
  buttons[0].onclick();
  await new Promise(resolve => setTimeout(resolve, 10));
  assert.match(f.node('settings-status').textContent, /连接测试失败/);
});

test('credential dot responds to draft edits when read-time credential_state exists and uses warn for local not_referenced', async t => {
  const f = fixture(t, method => method === 'provider.settings.get'
    ? {catalog: clone(editable), credential_state: {legacy: 'missing'}, credentials_supported: true}
    : defaultHandler(method), {capabilities: [...SETTINGS_CAPABILITIES, 'provider.settings.credentials']});
  await f.view.load();
  const key = f.view.draft().providers[0].key;
  const dot = descendants(f.node('settings-providers')).find(n => n.id === 'settings-provider-' + key + '-credential-summary');
  assert.equal(dot.dataset.tone, 'error');
  f.view.updateProviderField(key, 'api_key_env', 'NEW_API_KEY');
  assert.equal(dot.dataset.tone, 'ok');

  const f2 = fixture(t, method => method === 'provider.settings.get'
    ? {catalog: clone(editable), credential_state: {legacy: 'not_referenced'}, credentials_supported: true}
    : defaultHandler(method), {capabilities: [...SETTINGS_CAPABILITIES, 'provider.settings.credentials']});
  await f2.view.load();
  const key2 = f2.view.draft().providers[0].key;
  const dot2 = descendants(f2.node('settings-providers')).find(n => n.id === 'settings-provider-' + key2 + '-credential-summary');
  assert.equal(dot2.dataset.tone, 'warn');
});test('model thinking editor labels unconfigured default thinking level and stale probeProvider replies are ignored after clear', async t => {
  const catalog = dynamicCatalog(false), provider = catalog.providers.legacy, model = provider.models.default;
  provider.profile = 'open_ai_responses';
  model.thinking_levels = ['low', 'high'];
  model.thinking_level_map = {};
  model.default_thinking_level = 'ultra';
  const a = thinkingFixture(t, catalog, openAIThinkingMatrix);
  await a.f.view.load();
  const defaultSelect = a.field('reasoning-default_thinking_level');
  assert.ok(defaultSelect, 'default thinking level select should render');
  const invalidOption = defaultSelect.childNodes.find(opt => opt.value === 'ultra');
  assert.ok(invalidOption, 'unconfigured default option should be preserved');
  assert.equal(invalidOption.textContent, '原默认尚未配置：ultra');
  assert.equal(invalidOption.disabled, true);

  let resolveProbe;
  const f = fixture(t, defaultHandler, {
    capabilities: [...SETTINGS_CAPABILITIES, 'model.probe'],
    probeProvider: () => new Promise(resolve => { resolveProbe = resolve; }),
  });
  await f.view.load();
  const testBtn = descendants(f.node('settings-providers')).find(
    el => el.tagName === 'BUTTON' && el.textContent.includes('测试连接'),
  );
  assert.ok(testBtn);
  testBtn.onclick();
  f.view.clear();
  assert.equal(f.node('settings-status').textContent, '');
  resolveProbe({});
  await new Promise(resolve => setTimeout(resolve, 10));
  assert.equal(f.node('settings-status').textContent, '');
});

test('DeepSeek plugin selector and search toggle stay hidden unless deepseek provider plugin is installed and enabled (or already configured)', async t => {
  // 1) Not installed / not enabled (preset_plugins: []) -> hidden for ordinary deep_seek provider.
  const fOff = fixture(t, method => method === 'provider.settings.get'
    ? {...defaultHandler(method), defaults: {...clone(providerDefaults), preset_plugins: []}}
    : defaultHandler(method));
  await fOff.view.load();
  const keyOff = fOff.view.draft().providers[0].key;
  const nodesOff = descendants(fOff.node('settings-providers'));
  assert.equal(nodesOff.find(n => n.id === `settings-provider-${keyOff}-plugin`), undefined);
  assert.equal(nodesOff.find(n => n.id === `settings-provider-${keyOff}-web_search`), undefined);

  // 2) Installed & enabled (preset_plugins: ['deepseek']) -> shown.
  const fOn = fixture(t, method => method === 'provider.settings.get'
    ? {...defaultHandler(method), defaults: {...clone(providerDefaults), preset_plugins: ['deepseek']}}
    : defaultHandler(method));
  await fOn.view.load();
  const keyOn = fOn.view.draft().providers[0].key;
  const nodesOn = descendants(fOn.node('settings-providers'));
  const routeFields = nodesOn.filter(node => node.className.includes('settings-field') && node.children.some(child => child.id?.startsWith('settings-provider-' + keyOn + '-')));
  const fieldIndex = name => routeFields.findIndex(node => node.children.some(child => child.id === 'settings-provider-' + keyOn + '-' + name));
  assert.ok(fieldIndex('profile') >= 0);
  assert.equal(fieldIndex('plugin'), fieldIndex('profile') + 1);
  assert.equal(fieldIndex('base_url'), fieldIndex('plugin') + 1);
  assert.match(routeFields[fieldIndex('base_url')].className, /settings-field-wide/);
  assert.ok(nodesOn.find(n => n.id === `settings-provider-${keyOn}-web_search`));

  // 3) Previously saved plugin='deepseek' while plugin is now disabled -> still shown with inactive label so user can switch back.
  const legacyCatalog = clone(editable);
  legacyCatalog.providers.legacy.plugin = 'deepseek';
  const fLegacy = fixture(t, method => method === 'provider.settings.get'
    ? {...defaultHandler(method), catalog: legacyCatalog, defaults: {...clone(providerDefaults), preset_plugins: []}}
    : defaultHandler(method));
  await fLegacy.view.load();
  const keyLegacy = fLegacy.view.draft().providers[0].key;
  const pluginSelect = descendants(fLegacy.node('settings-providers')).find(n => n.id === `settings-provider-${keyLegacy}-plugin`);
  assert.ok(pluginSelect, 'existing saved plugin value must remain editable to allow switching back');
  const dsOpt = pluginSelect.childNodes.find(opt => opt.value === 'deepseek');
  assert.match(dsOpt.textContent, /未安装或未启用/);
});
