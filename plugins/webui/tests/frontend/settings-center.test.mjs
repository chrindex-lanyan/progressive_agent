import test from 'node:test';
import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
import {createState,HARNESS_CAPABILITIES,harnessSupported,INGRESS_CAPABILITIES,ingressSupported,ingressOperationSupported} from '../../static/state.mjs';
import {createSettingsView, settingsSupported, SETTINGS_CAPABILITIES} from '../../static/views/settings.mjs';
import {KB_CAPABILITIES,KB_REVIEW_READ,KB_REVIEW_WRITE} from '../../static/views/kb.mjs';
import {Node, descendants} from './fake-dom.mjs';

const providerCatalog = {default: null, providers: {legacy: {name: 'Legacy', enabled: true,
  profile: 'deep_seek', base_url: 'https://api.deepseek.com', api_key_env: '', api_key_file: '',
  connect_timeout_ms: 1000, idle_timeout_ms: 1000, total_timeout_ms: 1000, headers: {}, proxy: null,
  models: {default: {wire_model: 'deepseek-chat', label: 'Chat', enabled: true}}}}};
const harnessEffective = {
  runtime: {max_steps: 32, max_tool_calls: 64, max_requests: 96, max_turn_seconds: 1800,
    context_budget_tokens: 32768, empty_reply_limit: 3, model_retry_limit: 2,
    approval_timeout_seconds: 86400,
    compaction: {enabled: false, l1_enabled: true, l1_keep_recent_messages: 8,
      l1_min_result_bytes: 2048, l1_preview_bytes: 2048, l1_head_ratio_pct: 75,
      l1_max_transforms: 64, l1_min_savings_bytes: 1024}},
  prompts: {global: null, workspace: null},
  tools: {executors: {}, timeout_ms: 30000, preview_bytes: 16384,
    max_output_bytes: 1048576, max_file_bytes: 8388608},
};
const harnessGet = {source: 'config', file: 'harness-settings.json', version: 1, revision: 0,
  effective: JSON.parse(JSON.stringify(harnessEffective)), editable: ['runtime', 'prompts', 'tools'],
  apply: {runtime: 'next_step', prompts: 'next_step', tools: 'restart_required'},
  restart_required: [], read_only: {data_dir: '/data', workspace_dir: '/work', max_clients: 4,
    ingress: {name: 'loopback'}}, warnings: [],
  defaults: JSON.parse(JSON.stringify(harnessEffective)),
  schema: {fields: Object.fromEntries([
    ['runtime.max_steps', [1,10000]], ['runtime.max_tool_calls', [1,100000]],
    ['runtime.max_requests', [1,100000]], ['runtime.max_turn_seconds', [1,604800]],
    ['runtime.context_budget_tokens', [1,16777216]], ['runtime.empty_reply_limit', [1,100]],
    ['runtime.model_retry_limit', [0,10]], ['runtime.approval_timeout_seconds', [1,2592000]],
    ['runtime.compaction.l1_keep_recent_messages', [2,64]],
    ['runtime.compaction.l1_min_result_bytes', [512,16777216]],
    ['runtime.compaction.l1_preview_bytes', [256,65536]],
    ['runtime.compaction.l1_head_ratio_pct', [50,90]],
    ['runtime.compaction.l1_max_transforms', [1,64]],
    ['runtime.compaction.l1_min_savings_bytes', [1,1048576]],
    ['tools.timeout_ms', [1,300000]], ['tools.preview_bytes', [1,16777216]],
    ['tools.max_output_bytes', [1,16777216]], ['tools.max_file_bytes', [1,67108864]],
  ].map(([key, [min, max]]) => [key, {type: 'integer', min, max}]))}};
harnessGet.schema.fields['prompts.global'] = {type: ['string','null'], max_bytes: 131072};
harnessGet.schema.fields['prompts.workspace'] = {type: ['string','null'], max_bytes: 131072};
harnessGet.schema.fields['tools.executors'] = {type: 'object', max_entries: 64};
harnessGet.schema.fields['tools.executors.*.env_allowlist'] = {type: 'array', max_items: 64};

function settle() { return new Promise(resolve => setTimeout(resolve, 0)); }
function fixture(t, capabilities, override = null) {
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
  Object.defineProperty(globalThis, 'document', {configurable: true, value: {
    createElement: tag => new Node(tag), createElementNS: (_namespace, tag) => new Node(tag),
    createTextNode: value => new Node('#text', String(value)),
    getElementById: id => node(id),
  }});
  t.after(() => {
    if (originalDocument) Object.defineProperty(globalThis, 'document', originalDocument);
    else delete globalThis.document;
  });
  const state = createState(); state.authenticated = true;
  state.capabilities = new Set(capabilities); state.catalog = providerCatalog;
  const calls = [], errors = [];
  const rpc = {async call(method, params) {
    calls.push({method, params});
    if (override) { const result = override(method, params); if (result !== undefined) return result; }
    if (method === 'workspace.settings.get') return {effective:{workspace_dir:'/old'},current:{workspace_dir:'/old'},revision:1};
    if (method === 'provider.settings.get') return {catalog: JSON.parse(JSON.stringify(providerCatalog)), source: 'config', settings_file: 'provider-catalog.json'};
    if (method === 'provider.settings.save' || method === 'provider.settings.reset') return {catalog: JSON.parse(JSON.stringify(providerCatalog)), source: 'config'};
    if (method === 'harness.settings.get') return JSON.parse(JSON.stringify(harnessGet));
    if (method === 'harness.settings.save') return {...JSON.parse(JSON.stringify(harnessGet)), saved: true, source: 'settings'};
    if (method === 'harness.settings.reset') return {...JSON.parse(JSON.stringify(harnessGet)), source: 'config'};
    if (method === 'grant.list') return {grants:[]};
    if (method === 'kb.observe.summary') return {scope:params.scope,schema_version:6,limits:{},usage:{used_bytes:1,limit_bytes:100,percent:1,warning:false,full:false},counts:{categories:1,tags:1,items:1,active_items:1,draft_items:0,evidence:0,relations:0,revisions:0},warnings:[],capabilities:[...KB_CAPABILITIES,KB_REVIEW_READ,KB_REVIEW_WRITE]};
    if (method === 'kb.category.list') return {scope:params.scope,categories:[{id:'cat-1',parent_id:null,name:'Cat',depth:1,revision:1}]};
    if (method === 'kb.tag.list') return {scope:params.scope,tags:[{id:'tag-1',name:'Tag One',revision:1}]};
    if (method === 'kb.item.list') return {scope:params.scope,total:1,offset:0,limit:50,items:[{id:'item-1',category_id:'cat-1',title:'KB item',body:'body',process:'p',structure:'s',relation_summary:'r',status:'active',confidence:0.5,revision:2,tags:['Tag One'],related_labels:[]}]};
    if (method === 'kb.item.get') return {scope:params.scope,item:{id:'item-1',category_id:'cat-1',title:'KB item',body:'body',process:'p',structure:'s',relation_summary:'r',status:'active',confidence:0.5,revision:2,tags:['Tag One'],related_labels:[],evidence:[],relations:[],revisions:[]}};
    if (method === 'kb.proposal.list') return {scope:params.scope,total:1,offset:0,limit:20,proposals:[{scope:'workspace',id:'prop-1',target_item_id:'item-1',base_revision:2,candidate:{title:'KB candidate'},candidate_digest:'d',reason:'review',status:'pending_review',revision:1,created_by:'u',created_at:'now',reviewed_by:null,reviewed_at:null,review_note:null,applied_revision:null,result:null,error:null,operation_id:null}]};
    throw new Error('Unexpected RPC ' + method);
  }};
  const view = createSettingsView(state, {rpc, refreshCatalog() {},
    onError(error) { errors.push(error); node('settings-status').textContent = String(error.message ?? error); }});
  return {state, view, calls, errors, node, nodes, rpc};
}

test('settings reopen visibly after close then logout cleanup and a fresh login', async t => {
  const f=fixture(t,SETTINGS_CAPABILITIES);
  f.view.sync();f.view.open();await settle();f.view.close();
  f.state.authenticated=false;f.view.clear();
  f.state.authenticated=true;f.view.sync();f.view.open();await settle();
  assert.equal(f.node('settings-dialog').open,true);
  assert.equal(f.node('settings-dialog').hidden,false);
  assert.equal(f.node('settings-panel-provider').hidden,false);
});

test('closing during first runtime activation does not read settings until reopened', async t => {
  const f = fixture(t, HARNESS_CAPABILITIES);
  f.view.sync();
  const opening = f.view.open('runtime');
  assert.equal(f.node('settings-panel-runtime').hidden, true);
  assert.equal(f.node('settings-save').disabled, true);
  assert.match(f.node('settings-status').textContent, /正在加载运行参数/);
  f.view.close();
  assert.equal(await opening, false);
  assert.equal(f.view.harnessDraft(), null);
  assert.equal(f.view.hasDirty(), false);
  assert.deepEqual(f.calls, []);
  await f.view.open('runtime');
  assert.equal(f.node('settings-panel-runtime').hidden, false);
  assert.equal(f.node('settings-runtime-max-steps').readOnly, true);
  assert.deepEqual(f.calls.map(call => call.method), ['harness.settings.get']);
});

test('both capability groups expose tabs and route provider/harness operations', async t => {
  const f = fixture(t, [...SETTINGS_CAPABILITIES, ...HARNESS_CAPABILITIES]);
  f.view.sync();
  assert.equal(f.node('settings-btn').hidden, false);
  assert.equal(f.node('settings-tabs').hidden, false);
  f.view.open();
  await settle();
  assert.equal(f.calls.length, 1);
  assert.equal(f.calls[0].method, 'provider.settings.get');
  assert.equal(f.node('settings-panel-provider').hidden, false);
  assert.equal(f.node('settings-panel-runtime').hidden, true);
  await f.view.selectTab('runtime');
  assert.equal(f.view.activeTab(), 'runtime');
  assert.equal(f.calls.length, 2);
  assert.equal(f.calls[1].method, 'harness.settings.get');
  assert.equal(f.node('settings-panel-provider').hidden, true);
  assert.equal(f.node('settings-panel-runtime').hidden, false);
  assert.equal(f.node('settings-tab-runtime').getAttribute('aria-selected'), 'true');
  f.node('settings-runtime-edit-toggle').onclick();
  const save = f.node('settings-save'), steps = f.node('settings-runtime-max-steps');
  assert.equal(save.disabled, true, 'unlocking is not an edit');
  steps.value = '33'; steps.oninput();
  assert.equal(save.disabled, false);
  steps.value = '32'; steps.oninput();
  assert.equal(save.disabled, true, 'restoring the loaded value removes the edit');
  steps.value = '33'; steps.oninput();
  await f.view.save();
  assert.equal(save.disabled, true);
  assert.equal(f.calls.length, 3);
  assert.equal(f.calls[2].method, 'harness.settings.save');
  assert.equal(f.calls[2].params.settings.runtime.max_steps, 33);
  assert.equal(Object.hasOwn(f.calls[2].params.settings.runtime, 'ai_approval'), false);
  assert.equal(f.calls[2].params.settings.runtime.approval_timeout_seconds, 86400);
  assert.equal(Object.hasOwn(f.calls[2].params.settings, 'provider'), false);
  assert.match(f.node('settings-status').textContent, /已保存 Harness 设置/);
});
const reminderFields = [
  ['clock_notice_interval_minutes', 'settings-clock-notice-minutes', 30, 10, 120],
  ['progress_reminder_rounds', 'settings-progress-reminder-rounds', 10, 1, 10000],
  ['progress_reminder_steps', 'settings-progress-reminder-steps', 100, 1, 100000],
  ['progress_reminder_minutes', 'settings-progress-reminder-minutes', 30, 10, 120],
];

test('Harness reminder controls use schema bounds and save and reset with CAS', async t => {
  const initial = structuredClone(harnessGet);
  initial.revision = 7;
  for (const [key, , value, min, max] of reminderFields) {
    initial.effective.runtime[key] = value;
    initial.defaults.runtime[key] = value;
    initial.schema.fields['runtime.' + key] = {type:'integer', min, max};
  }
  const f = fixture(t, HARNESS_CAPABILITIES, (method, params) => {
    if (method === 'harness.settings.get') return initial;
    if (method === 'harness.settings.save') return {...initial, effective: params.settings, revision: 8};
    if (method === 'harness.settings.reset') return {...initial, revision: 9};
  });
  f.view.sync(); f.view.open(); await settle();
  assert.equal(f.node('settings-clock-notice').hidden, false);
  assert.equal(f.node('settings-progress-reminders').hidden, false);
  assert.equal(f.node('settings-clock-notice-enabled-field').hidden, true);
  assert.equal(f.node('settings-progress-reminder-enabled-field').hidden, true);
  for (const [, id] of reminderFields) assert.equal(f.node(id).readOnly, true);
  f.node('settings-runtime-edit-toggle').onclick();
  for (const [, id, value, min, max] of reminderFields) {
    const input = f.node(id);
    assert.equal(input.readOnly, false);
    assert.equal(input.value, String(value));
    assert.equal(input.min, String(min));
    assert.equal(input.max, String(max));
    input.value = String(max + 1);
    input.oninput();
    await f.view.save();
    assert.equal(f.calls.length, 1);
    assert.ok(f.node('settings-status').textContent.includes(min + '–' + max));
    input.value = String(max);
    input.oninput();
  }
  await f.view.save();
  assert.equal(f.calls[1].params.expected_revision, 7);
  assert.equal(Object.hasOwn(f.calls[1].params.settings.runtime, 'clock_notice_enabled'), false);
  assert.equal(Object.hasOwn(f.calls[1].params.settings.runtime, 'progress_reminder_enabled'), false);
  for (const [key, id, , , max] of reminderFields) {
    assert.equal(f.calls[1].params.settings.runtime[key], max);
    assert.equal(f.node(id).value, String(max));
  }
  await f.view.reset();
  assert.deepEqual(f.calls[2], {method:'harness.settings.reset', params:{expected_revision:8}});
  for (const [, id, value] of reminderFields) assert.equal(f.node(id).value, String(value));
  assert.deepEqual(f.errors, []);
});

test('Harness omits reminder keys that old Core does not advertise', async t => {
  const f = fixture(t, HARNESS_CAPABILITIES);
  f.view.sync(); f.view.open(); await settle();
  assert.equal(f.node('settings-clock-notice').hidden, true);
  assert.equal(f.node('settings-progress-reminders').hidden, true);
  f.node('settings-runtime-edit-toggle').onclick();
  for (const [, id] of reminderFields) {
    assert.equal(f.node(id).disabled, true);
    f.node(id).value = '999999';
    f.node(id).oninput();
  }
  await f.view.save();
  assert.equal(f.calls[1].method, 'harness.settings.save');
  for (const [key] of reminderFields) assert.equal(Object.hasOwn(f.calls[1].params.settings.runtime, key), false);
});

function reminderHarness(managed = false) {
  const result = structuredClone(harnessGet);
  result.revision = 3;
  if (managed) result.reminders_managed = true;
  for (const [key, , value, min, max] of reminderFields) {
    result.effective.runtime[key] = value;
    result.schema.fields['runtime.' + key] = {type:'integer', min, max};
  }
  for (const key of ['clock_notice_enabled','progress_reminder_enabled']) {
    result.effective.runtime[key] = true;
    result.schema.fields['runtime.' + key] = {type:'boolean'};
  }
  return result;
}

test('a standalone Runtime advertises separately editable reminder switches', async t => {
  const initial = reminderHarness();
  const f = fixture(t, HARNESS_CAPABILITIES, (method, params) => {
    if (method === 'harness.settings.get') return initial;
    if (method === 'harness.settings.save') return {...initial, effective:params.settings, revision:4};
  });
  await f.view.open('runtime');
  const clock = f.node('settings-clock-notice-enabled'), progress = f.node('settings-progress-reminder-enabled');
  assert.equal(f.node('settings-reminders-managed').hidden, true);
  assert.equal(f.node('settings-clock-notice-enabled-field').hidden, false);
  assert.equal(f.node('settings-progress-reminder-enabled-field').hidden, false);
  assert.ok(clock.checked && progress.checked && clock.disabled && progress.disabled);
  f.node('settings-runtime-edit-toggle').onclick();
  assert.ok(!clock.disabled && !progress.disabled);
  clock.checked = false; clock.onchange();
  await f.view.save();
  const {runtime} = f.calls[1].params.settings;
  assert.equal(runtime.clock_notice_enabled, false);
  assert.equal(runtime.progress_reminder_enabled, true);
  assert.equal(runtime.clock_notice_interval_minutes, 30);
  assert.equal(runtime.progress_reminder_steps, 100);
  assert.equal(f.node('settings-tab-global').hidden, true);
  assert.deepEqual(f.errors, []);
});

test('managed Runtime shows the global-settings route, not editable duplicate controls or modified fallbacks', async t => {
  const initial = reminderHarness(true);
  const f = fixture(t, HARNESS_CAPABILITIES, (method, params) => {
    if (method === 'harness.settings.get') return initial;
    if (method === 'harness.settings.save') return {...initial, effective:params.settings, revision:4};
  });
  f.state.workbench = true; f.state.workspaceId = 'workspace-1';
  const hostCalls = [];
  f.rpc.host = async (method, params) => {hostCalls.push({method,params}); return {revision:0,team_enabled_by_default:false,ai_approval:false};};
  await f.view.open('runtime');
  assert.deepEqual(hostCalls, []);
  assert.equal(f.node('settings-reminders-managed').hidden, false);
  assert.equal(f.node('settings-clock-notice').hidden, true);
  assert.equal(f.node('settings-progress-reminders').hidden, true);
  f.node('settings-runtime-edit-toggle').onclick();
  const clock = f.node('settings-clock-notice-enabled'), minutes = f.node('settings-clock-notice-minutes');
  assert.ok(clock.disabled && minutes.disabled);
  clock.checked = false; clock.onchange();
  minutes.value = '80'; minutes.oninput();
  const steps = f.node('settings-runtime-max-steps'); steps.value = '88'; steps.oninput();
  await f.view.save();
  assert.equal(f.calls[1].params.settings.runtime.clock_notice_enabled, true);
  assert.equal(f.calls[1].params.settings.runtime.clock_notice_interval_minutes, 30);
  assert.equal(f.calls[1].params.settings.runtime.max_steps, 88);
  assert.deepEqual(hostCalls, []);
  await f.node('settings-open-global-reminders').onclick();
  assert.equal(f.view.activeTab(), 'global');
  assert.equal(f.node('settings-tab-global').focused, true);
  assert.deepEqual(hostCalls, [{method:'workbench.settings.get',params:{}}]);
});

test('runtime is read-only by default but still reads settings and session skills', async t => {
  const initial = structuredClone(harnessGet);
  Object.assign(initial.effective.runtime, {
    cumulative:{max_requests:null,max_tokens:null,prices:[]},
    context_policy:{scenario:'off',explain_read_scope:true,inspection_reasoning_bytes:null},
    skills:{extra_dirs:{team:'/fixture/skills'},disabled:['user:old']},
  });
  for (const field of ['cumulative.max_requests','cumulative.max_tokens','context_policy.scenario',
    'context_policy.explain_read_scope','context_policy.inspection_reasoning_bytes','skills.extra_dirs','skills.disabled']) {
    initial.schema.fields['runtime.' + field] = {};
  }
  const f = fixture(t, [...HARNESS_CAPABILITIES, 'session.skills'], method => {
    if (method === 'harness.settings.get') return initial;
    if (method === 'session.skills') return {catalog:{entries:[]}};
  });
  f.state.session = {id:'fixture-session'};
  await f.view.open('runtime');
  const node = f.node, toggle = node('settings-runtime-edit-toggle');
  const [alias, path] = descendants(node('settings-skills-extra-list')).filter(n => n.tagName === 'INPUT');
  const remove = descendants(node('settings-skills-extra-list')).find(n => n.tagName === 'BUTTON');
  assert.equal(toggle.textContent, '解锁编辑');
  assert.equal(toggle.disabled, false);
  assert.match(node('settings-runtime-edit-status').textContent, /已锁定/);
  assert.equal(node('settings-runtime-max-steps').value, '32');
  assert.equal(node('settings-cumulative-prices').value, '[]');
  assert.equal(path.value, '/fixture/skills');
  for (const input of [node('settings-runtime-max-steps'), node('settings-cumulative-prices'),
    node('settings-skills-disabled'), alias, path]) assert.equal(input.readOnly, true);
  for (const control of [node('settings-compaction-enabled'), node('settings-policy-scenario'),
    node('settings-add-skill-extra'), remove, node('settings-save'), node('settings-reset')]) assert.equal(control.disabled, true);
  assert.equal(node('settings-reload').disabled, false);
  assert.equal(node('settings-skills-loaded-refresh').disabled, false);
  const before = structuredClone(f.view.harnessDraft().runtime);
  node('settings-runtime-max-steps').value = '99'; node('settings-runtime-max-steps').oninput();
  node('settings-compaction-enabled').checked = true; node('settings-compaction-enabled').onchange();
  node('settings-policy-scenario').value = 'coding'; node('settings-policy-scenario').onchange();
  node('settings-cumulative-prices').value = 'not JSON'; node('settings-cumulative-prices').oninput();
  node('settings-skills-disabled').value = ''; node('settings-skills-disabled').oninput();
  alias.value = 'renamed'; alias.oninput();
  node('settings-add-skill-extra').onclick(); remove.onclick();
  await f.view.save(); await f.view.reset();
  assert.deepEqual(f.view.harnessDraft().runtime, before);
  assert.equal(f.view.hasDirty(), false);
  node('settings-skills-loaded-refresh').onclick(); await settle();
  await f.view.load();
  assert.deepEqual(f.calls.map(({method}) => method), ['harness.settings.get','session.skills','harness.settings.get']);
  assert.equal(node('settings-runtime-max-steps').value, '32');
  toggle.onclick();
  assert.equal(toggle.textContent, '锁定编辑');
  assert.equal(node('settings-runtime-max-steps').readOnly, false);
  assert.equal(node('settings-cumulative-prices').readOnly, false);
  assert.equal(node('settings-policy-scenario').disabled, false);
  assert.equal(node('settings-save').disabled, true);
  assert.equal(node('settings-reset').disabled, false);
  assert.equal(node('settings-add-skill-extra').disabled, false);
  const [unlockedAlias] = descendants(node('settings-skills-extra-list')).filter(n => n.tagName === 'INPUT');
  assert.equal(unlockedAlias.readOnly, false);
  unlockedAlias.value = 'renamed'; unlockedAlias.oninput();
  assert.equal(f.view.harnessDraft().runtime.skills.extra[0].alias, 'renamed');
  assert.equal(node('settings-save').disabled, false);
  toggle.onclick();
  assert.equal(unlockedAlias.readOnly, true);
  assert.equal(node('settings-save').disabled, true);
  assert.match(node('settings-runtime-edit-status').textContent, /未保存的草稿/);
});

test('known rejected Harness and ingress files retain their recovery save', async t => {
  const f = fixture(t, [...HARNESS_CAPABILITIES, ...INGRESS_CAPABILITIES], method => {
    if (method === 'harness.settings.get') return {...structuredClone(harnessGet), warnings:['settings_file_invalid']};
    if (method === 'ingress.settings.get') return {effective:{}, source:'config', revision_token:{rejected:'2'}};
  });
  await f.view.open('runtime');
  const save = f.node('settings-save');
  assert.equal(save.disabled, true, 'the runtime lock still applies');
  f.node('settings-runtime-edit-toggle').onclick();
  assert.equal(f.view.hasDirty(), false);
  assert.equal(save.disabled, false);
  await f.view.selectTab('ingress');
  assert.equal(f.view.hasDirty(), false);
  assert.equal(save.disabled, false);
});

test('saving prompts carries the saved runtime values, not a locked runtime draft', async t => {
  const initial = {...structuredClone(harnessGet), revision:7};
  const f = fixture(t, HARNESS_CAPABILITIES, (method, params) => {
    if (method === 'harness.settings.get') return initial;
    if (method === 'harness.settings.save') return {...initial, effective:params.settings, revision:params.expected_revision + 1};
  });
  await f.view.open('runtime');
  const node = f.node, steps = node('settings-runtime-max-steps'), toggle = node('settings-runtime-edit-toggle');
  toggle.onclick();
  steps.value = ''; steps.oninput(); // The unsaved Runtime draft is invalid on purpose.
  f.view.selectTab('prompts');
  assert.equal(node('settings-save').disabled, true, 'a locked runtime draft alone cannot be submitted');
  node('settings-prompt-global-mode').value = 'empty'; node('settings-prompt-global-mode').onchange();
  assert.equal(node('settings-save').disabled, false);
  await f.view.save();
  assert.equal(node('settings-save').disabled, true, 'the retained runtime draft is still locked');
  assert.equal(f.calls[1].method, 'harness.settings.save');
  assert.equal(f.calls[1].params.expected_revision, 7);
  assert.equal(f.calls[1].params.settings.runtime.max_steps, 32);
  assert.equal(f.calls[1].params.settings.prompts.global, '');
  assert.equal(f.view.hasDirty(), true);
  f.view.selectTab('runtime');
  assert.equal(steps.value, '');
  assert.equal(steps.readOnly, true);
  assert.equal(node('settings-save').disabled, true);
  assert.equal(toggle.textContent, '解锁编辑');
  toggle.onclick();
  steps.value = '53'; steps.oninput();
  await f.view.save();
  assert.equal(f.calls[2].params.expected_revision, 8);
  assert.equal(f.calls[2].params.settings.runtime.max_steps, 53);
  assert.equal(f.calls[2].params.settings.prompts.global, '');
  assert.equal(f.view.hasDirty(), false);
  f.state.connectionEpoch++;
  f.view.sync();
  assert.equal(steps.readOnly, true);
  assert.equal(node('settings-save').disabled, true);
});

test('provider-only capabilities hide every harness panel and never call harness RPC', async t => {
  const f = fixture(t, [...SETTINGS_CAPABILITIES]);
  f.view.sync();
  assert.equal(f.node('settings-btn').hidden, false);
  assert.equal(f.node('settings-tabs').hidden, true);
  for (const id of ['settings-tab-runtime', 'settings-tab-prompts',
    'settings-tab-tools', 'settings-tab-system']) assert.equal(f.node(id).hidden, true);
  f.view.open();
  await settle();
  assert.deepEqual(f.calls.map(call => call.method), ['provider.settings.get']);
  assert.equal(f.node('settings-panel-provider').hidden, false);
  await f.view.selectTab('runtime');
  assert.equal(f.view.activeTab(), 'provider');
  assert.equal(f.calls.length, 1);
});
test('harness-only capabilities keep the entry, hide Provider and load harness on open', async t => {
  const f = fixture(t, [...HARNESS_CAPABILITIES]);
  f.view.sync();
  assert.equal(f.node('settings-btn').hidden, false);
  assert.equal(f.node('settings-tab-provider').hidden, true);
  await f.view.open();
  assert.deepEqual(f.calls.map(call => call.method), ['harness.settings.get']);
  assert.equal(f.view.activeTab(), 'runtime');
  assert.equal(f.node('settings-panel-provider').hidden, true);
  assert.equal(f.node('settings-panel-runtime').hidden, false);
  assert.equal(f.node('settings-add-provider').disabled, true);
});
test('no settings capabilities hide the entry and refuse to open', async t => {
  const f = fixture(t, []);
  f.view.sync();
  assert.equal(f.node('settings-btn').hidden, true);
  f.view.open();
  assert.equal(f.calls.length, 0);
  assert.match(f.node('settings-status').textContent, /未声明/);
});
test('tab switch clears shared status but keeps the real dirty draft', async t => {
  const f = fixture(t, [...SETTINGS_CAPABILITIES, ...HARNESS_CAPABILITIES]);
  f.view.open();
  await settle();
  assert.match(f.node('settings-status').textContent, /已读取服务商/);
  await f.view.selectTab('prompts');
  assert.doesNotMatch(f.node('settings-status').textContent, /已读取服务商/);
  f.node('settings-prompt-global-mode').value = 'empty';
  f.node('settings-prompt-global-mode').onchange();
  assert.match(f.node('settings-dirty').textContent, /未保存的 Harness/);
  await f.view.selectTab('system');
  assert.doesNotMatch(f.node('settings-status').textContent, /已读取服务商/);
  assert.match(f.node('settings-dirty').textContent, /未保存的 Harness/);
});

test('dirty line tracks the active tab and clear resets both drafts', async t => {
  const f = fixture(t, [...SETTINGS_CAPABILITIES, ...HARNESS_CAPABILITIES]);
  f.view.open();
  await settle();
  await f.view.selectTab('prompts');
  assert.match(f.node('settings-dirty').textContent, /Harness 设置与最近/);
  f.node('settings-prompt-global-mode').value = 'empty';
  f.node('settings-prompt-global-mode').onchange();
  assert.match(f.node('settings-dirty').textContent, /未保存的 Harness/);
  f.view.clear();
  assert.equal(f.node('settings-dirty').textContent, '');
  assert.equal(f.view.harnessDraft(), null);
  assert.equal(f.view.draft(), null);
});

test('closing preserves Provider drafts; explicit discard can be cancelled', async t => {
  const original = Object.getOwnPropertyDescriptor(globalThis, 'confirm');
  let answer = false, asks = 0;
  Object.defineProperty(globalThis, 'confirm', {configurable: true, value: () => { asks++; return answer; }});
  t.after(() => {
    if (original) Object.defineProperty(globalThis, 'confirm', original);
    else delete globalThis.confirm;
  });
  const f = fixture(t, [...SETTINGS_CAPABILITIES]);
  f.view.open();
  await settle();
  const key = f.view.draft().providers[0].key;
  f.view.updateProviderField(key, 'name', 'Changed provider');
  assert.equal(f.view.hasDirty(), true);
  assert.equal(f.view.close(), true);
  assert.equal(f.node('settings-dialog').open, false);
  assert.equal(asks, 0);
  assert.equal(f.view.draft().providers[0].name, 'Changed provider');
  f.view.open(); await settle();
  assert.equal(f.view.discardChanges(), false);
  assert.equal(f.node('settings-dialog').open, true);
  assert.equal(f.view.draft().providers[0].name, 'Changed provider');
  answer = true;
  assert.equal(f.view.discardChanges(), true);
  assert.equal(f.view.hasDirty(), false);
  assert.equal(f.view.draft(), null);
  assert.equal(f.node('settings-dialog').open, false);
  assert.equal(f.calls.filter(call => /\.(save|reset)$/.test(call.method)).length, 0);
});
test('closing preserves Harness drafts and explicit discard removes them', async t => {
  const original = Object.getOwnPropertyDescriptor(globalThis, 'confirm');
  let answer = false, asks = 0;
  Object.defineProperty(globalThis, 'confirm', {configurable: true, value: () => { asks++; return answer; }});
  t.after(() => {
    if (original) Object.defineProperty(globalThis, 'confirm', original);
    else delete globalThis.confirm;
  });
  const f = fixture(t, [...HARNESS_CAPABILITIES]);
  await f.view.open();
  f.node('settings-runtime-edit-toggle').onclick();
  f.node('settings-runtime-max-steps').value = '44';
  f.node('settings-runtime-max-steps').oninput();
  assert.equal(f.view.hasDirty(), true);
  assert.equal(f.view.close(), true);
  assert.equal(f.node('settings-dialog').open, false);
  assert.equal(asks, 0);
  assert.equal(f.view.harnessDraft().runtime.max_steps, '44');
  f.view.open(); await settle();
  assert.equal(f.node('settings-runtime-max-steps').readOnly, true);
  assert.equal(f.node('settings-runtime-edit-toggle').textContent, '解锁编辑');
  await f.view.save(); await f.view.reset();
  assert.equal(asks, 0);
  assert.equal(f.view.discardChanges(), false);
  assert.equal(f.view.harnessDraft().runtime.max_steps, '44');
  answer = true;
  assert.equal(f.view.discardChanges(), true);
  assert.equal(f.view.hasDirty(), false);
  assert.equal(f.node('settings-dialog').open, false);
  assert.equal(f.calls.filter(call => /\.(save|reset)$/.test(call.method)).length, 0);
});

test('dirty tab navigation preserves drafts without prompting or saving', async t => {
  const original = Object.getOwnPropertyDescriptor(globalThis, 'confirm');
  let answer = false, asks = 0;
  Object.defineProperty(globalThis, 'confirm', {configurable: true, value: () => { asks++; return answer; }});
  t.after(() => {
    if (original) Object.defineProperty(globalThis, 'confirm', original);
    else delete globalThis.confirm;
  });
  const f = fixture(t, [...SETTINGS_CAPABILITIES, ...HARNESS_CAPABILITIES]);
  f.view.open();
  await settle();
  assert.equal(f.node('settings-save').textContent, '保存服务商');
  const key = f.view.draft().providers[0].key;
  f.view.updateProviderField(key, 'name', 'Changed provider');
  await f.view.selectTab('runtime');
  assert.equal(asks, 0);
  assert.equal(f.view.activeTab(), 'runtime');
  assert.equal(f.calls.filter(call => /\.(save|reset)$/.test(call.method)).length, 0);
  answer = true;
  await f.view.selectTab('runtime');
  assert.equal(f.view.activeTab(), 'runtime');
  assert.equal(f.node('settings-save').textContent, '保存运行参数');
  assert.equal(f.calls.filter(call => call.method === 'harness.settings.get').length, 1);
  assert.equal(f.view.draft().providers[0].name, 'Changed provider');
  await f.view.selectTab('system');
  assert.equal(f.view.activeTab(), 'system');
  assert.equal(f.node('settings-save').textContent, '系统只读');
  assert.equal(f.node('settings-save').disabled, true);
  assert.equal(f.node('settings-reset').disabled, true);
  assert.equal(f.node('settings-reload').disabled, false);
});



test('closing settings during the first KB import does not mount an inactive view or issue a read', async t => {
  const f=fixture(t,[...KB_CAPABILITIES]);
  f.view.sync();
  const pending=f.view.open('kb');
  assert.equal(f.node('settings-panel-kb').hidden,true);
  assert.match(f.node('settings-status').textContent,/正在加载资料库/);
  f.view.close();
  assert.equal(await pending,false);
  assert.equal(f.view.kbView,undefined);
  assert.deepEqual(f.calls,[]);
  assert.equal(await f.view.open('kb'),true);
  assert.equal(f.node('settings-panel-kb').hidden,false);
  assert.equal(f.calls.filter(call=>call.method==='kb.observe.summary').length,1);
});

test('KB authorization readback is skipped until loaded and still reconciles and revokes while closed', async t => {
  const grant={grant_id:'g-read',subject:'client',scope:'read',target:'global',created_at:'now'};
  const f=fixture(t,[...KB_CAPABILITIES],method=>method==='grant.list'?{grants:[grant]}:undefined);
  f.view.sync();
  assert.equal(f.view.onGrantRevoked(grant),false);
  assert.equal(await f.view.reconcileGrants(),false);
  assert.equal(f.view.kbView,undefined);
  assert.deepEqual(f.calls,[]);
  assert.equal(await f.view.open('kb'),true);
  f.view.close();
  assert.equal(await f.view.reconcileGrants(),true);
  assert.equal(f.calls.filter(call=>call.method==='grant.list').length,2);
  assert.deepEqual(f.view.kbView.data().grants,[grant]);
  assert.equal(f.view.onGrantRevoked(grant),true);
  assert.deepEqual(f.view.kbView.data().grants,[]);
});

test('production settings tab switch reloads the KB queue after session change and never leaves an empty queue', async t => {
  const f = fixture(t, [...SETTINGS_CAPABILITIES, ...KB_CAPABILITIES, KB_REVIEW_READ, KB_REVIEW_WRITE]);
  const listCalls = () => f.calls.filter(call => call.method === 'kb.proposal.list').length;
  f.view.sync();
  await f.view.open('kb');
  f.node('settings-kb-scope').value = 'workspace'; f.node('settings-kb-scope').onchange();
  for (let i = 0; i < 60 && (f.view.kbView.isBusy() || !f.view.kbView.isLoaded()); i++) await settle();
  for (let i = 0; i < 60 && (listCalls() < 1 || !f.node('settings-kb-review-list').textContent.includes('KB candidate')); i++) await settle();
  assert.equal(listCalls(), 1);
  assert.match(f.node('settings-kb-review-list').textContent, /KB candidate/);
  f.view.selectTab('provider');
  await settle();
  f.view.sync();
  await settle();
  f.state.session = {id:'session-2'};
  f.view.sync();
  await settle();
  assert.equal(f.node('settings-kb-review-list').textContent.includes('KB candidate'), false);
  f.view.selectTab('kb');
  for (let i = 0; i < 60 && (listCalls() < 2 || !f.node('settings-kb-review-list').textContent.includes('KB candidate')); i++) await settle();
  assert.equal(listCalls(), 2, 'returning to KB must reload the new session queue');
  assert.match(f.node('settings-kb-review-list').textContent, /KB candidate/);
  f.view.sync();
  for (let i = 0; i < 20; i++) await settle();
  assert.equal(listCalls(), 2, 'already active KB must not keep reloading');
});

test('legacy workspace directory capability alone exposes no writable settings', t => {
  const f=fixture(t,['workspace.settings.get','workspace.settings.save','workspace.settings.reset']);
  f.view.sync();
  assert.equal(f.node('settings-btn').hidden,true);
  f.view.open();
  assert.equal(f.view.isOpen(),false);
  assert.equal(f.view.hasDirty(),false);
  assert.equal(f.calls.length,0);
});

test('discarding configuration drafts preserves a pending KB export and its late operation handle', async t => {
  let resolveExport, params;
  const f=fixture(t,[...HARNESS_CAPABILITIES,...KB_CAPABILITIES,'kb.export'],(method,value)=>{
    if(method==='kb.export'){params=value;return new Promise(resolve=>resolveExport=resolve);}
  });
  const before=globalThis.confirm;globalThis.confirm=()=>true;t.after(()=>globalThis.confirm=before);
  await f.view.open();
  f.node('settings-runtime-edit-toggle').onclick();
  f.node('settings-runtime-max-steps').value='33';f.node('settings-runtime-max-steps').oninput();
  assert.equal(f.view.hasDirty(),true);
  await f.view.selectTab('kb');
  const pending=f.view.kbView.exportView().start();
  assert.equal(f.view.kbView.exportView().isBusy(),true);
  assert.equal(f.view.discardChanges(),true);
  resolveExport({scope:params.scope,export_id:params.operation_id,operation_id:params.operation_id,state:'building',temporary:true,not_full_backup:true,sensitive:true});
  assert.equal(await pending,true);
  assert.equal(f.view.kbView.exportView().context().export_id,params.operation_id);
  assert.equal(f.calls.some(call=>call.method==='kb.export.cancel'),false);
  assert.equal(f.view.hasDirty(),false);
});

test('session authorization capabilities alone do not expose global settings', async t => {
  const f=fixture(t,['grant.workspace_roots','grant.remote_ssh']);f.view.sync();f.view.open();await settle();
  assert.equal(f.node('settings-btn').hidden,true);assert.equal(f.view.isOpen(),false);
  await f.view.save();assert.equal(f.calls.length,0);
});

test('prearchive entry opens workspace merge choices without global access or creating a plan',async t=>{
  const workspace={workspace_id:'00000000-0000-4000-8000-000000000010',workspace_dir:'/project',path_utf8:true,lifecycle:'active',revision:1,execution_available:true};
  const caps=[...KB_CAPABILITIES,'kb.merge','workspace.get','workspace.list','workspace.archive','workspace.restore'];
  const f=fixture(t,caps,method=>method==='workspace.get'?{workspace}:undefined);
  f.view.sync();await f.view.workspaceLifecycle.refresh();
  const before=f.calls.length;
  assert.equal(f.view.workspaceLifecycle.openMerge(),true);
  assert.equal(f.view.isOpen(),true,'left sidebar merge opens the visible settings dialog');
  assert.equal(f.view.kbView,undefined);
  for(let n=0;n<30&&!f.view.kbView?.isLoaded();n++)await settle();
  assert.equal(f.node('settings-panel-kb').hidden,false);
  assert.equal(f.node('settings-kb-merge-details').dataset.tabActive,'true');
  assert.equal(f.calls.slice(before).some(c=>c.method.startsWith('kb.merge.')||c.method==='workspace.archive'||c.method==='grant.grant'||c.params?.scope==='global'),false);
  assert.equal(f.state.workspaceLifecycle.lifecycle,'active');
});

test('prearchive entry preserves loaded KB drafts and never refreshes an existing global view',async t=>{
  for(const scope of ['workspace','global'])await t.test(scope,async t=>{
    const workspace={workspace_id:'00000000-0000-4000-8000-000000000010',workspace_dir:'/project',path_utf8:true,lifecycle:'active',revision:1,execution_available:true};
    const caps=[...KB_CAPABILITIES,'kb.merge','workspace.get','workspace.list','workspace.archive','workspace.restore'];
    const f=fixture(t,caps,method=>method==='workspace.get'?{workspace}:undefined);
    f.view.sync();await f.view.workspaceLifecycle.refresh();await f.view.open('kb');
    if(scope==='global') {
      f.node('settings-kb-scope').value='global';f.node('settings-kb-scope').onchange();
      for(let n=0;n<30&&f.view.kbView.isBusy();n++)await settle();
    } else {
      f.node('settings-kb-scope').value='workspace';f.node('settings-kb-scope').onchange();
      for(let n=0;n<30&&f.view.kbView.isBusy();n++)await settle();
    }
    await f.view.kbView.selectItem('item-1');
    f.node('settings-kb-item-body').value='unsaved '+scope;
    f.node('settings-kb-proposal-reason').value='preserved reason';
    const previous=JSON.stringify(f.view.kbView.data().merge),before=f.calls.length;
    f.view.close();
    assert.equal(f.view.workspaceLifecycle.openMerge(),true);await settle();
    assert.equal(f.node('settings-kb-item-body').value,'unsaved '+scope);
    assert.equal(f.node('settings-kb-proposal-reason').value,'preserved reason');
    assert.equal(f.view.kbView.scope(),scope);assert.equal(f.calls.length,before);
    assert.equal(JSON.stringify(f.view.kbView.data().merge),previous);
    f.state.capabilities.delete('kb.merge');assert.equal(f.view.workspaceLifecycle.openMerge(),false);
  });
});

test('settings KB opens global by default and preserves drafts across scope switches and reopen', async t => {
  const f = fixture(t, KB_CAPABILITIES);
  f.view.sync();
  await f.view.open('kb');
  assert.equal(f.view.activeTab(), 'kb');
  assert.equal(f.view.kbView.scope(), 'global');
  assert.equal(f.node('settings-kb-scope').value, 'global');
  const entry = f.node('workspace-lifecycle-kb');
  assert.equal(entry.hidden, false);
  const scopeField = f.node('settings-kb-scope');
  scopeField.value = 'workspace'; scopeField.onchange();
  for (let n = 0; n < 30 && (f.view.kbView.isBusy() || !f.view.kbView.isLoaded()); n++) await settle();
  assert.equal(f.view.kbView.scope(), 'workspace');
  await f.view.kbView.selectItem('item-1');
  f.node('settings-kb-item-body').value = 'unsaved edit';
  f.view.close();
  await entry.onclick();
  assert.equal(f.view.kbView.scope(), 'workspace');
  assert.equal(f.node('settings-kb-item-body').value, 'unsaved edit');
  scopeField.value = 'global'; scopeField.onchange();
  for (let n = 0; n < 30 && (f.view.kbView.isBusy() || !f.view.kbView.isLoaded()); n++) await settle();
  assert.equal(f.view.kbView.scope(), 'global');
  f.node('settings-kb-item-body').value = 'global draft';
  f.view.close();
  await f.view.open('kb');
  assert.equal(f.view.kbView.scope(), 'global');
  assert.equal(f.node('settings-kb-item-body').value, 'global draft');
  f.view.close();
  const previous = globalThis.confirm;
  t.after(() => { if (previous) globalThis.confirm = previous; else delete globalThis.confirm; });
  globalThis.confirm = () => false;
  await entry.onclick();
  assert.equal(f.view.kbView.scope(), 'global');
  assert.equal(f.node('settings-kb-item-body').value, 'global draft');
  assert.equal(f.view.isOpen(), false);
  globalThis.confirm = () => true;
  await entry.onclick();
  assert.equal(f.view.kbView.scope(), 'workspace');
  assert.equal(f.view.isOpen(), true);
});

test('settings body has no cross-page global KB entry', () => {
  const html = readFileSync(new URL('../../static/index.html', import.meta.url), 'utf8');
  assert.doesNotMatch(html, /id="settings-global-kb"/);
  assert.doesNotMatch(html, />打开全局资料库</);
});

test('prompts and tools tabs cannot bypass the runtime lock via whole-file harness reset', async t => {
  const f = fixture(t, HARNESS_CAPABILITIES);
  await f.view.open('runtime');
  assert.equal(f.node('settings-reset').disabled, true);
  assert.equal(
    f.node('settings-reset').title,
    '恢复启动配置会同时重置运行参数，请先解锁编辑后再执行恢复',
  );
  for (const tab of ['prompts', 'tools']) {
    f.view.selectTab(tab);
    await settle();
    const save = f.node('settings-save');
    assert.equal(save.disabled, true, tab + ' has no changes yet');
    const input = f.node(tab === 'prompts' ? 'settings-prompt-global-mode' : 'settings-tools-timeout-ms');
    const initial = input.value, change = tab === 'prompts' ? input.onchange : input.oninput;
    input.value = tab === 'prompts' ? 'custom' : '30001'; change();
    if (tab === 'prompts') {
      const prompt = f.node('settings-prompt-global');
      prompt.value = 'Local draft'; prompt.oninput();
    }
    assert.equal(save.disabled, false, tab + ' saves actual edits');
    input.value = initial; change();
    assert.equal(save.disabled, true, tab + ' is clean after reverting');
    assert.equal(f.node('settings-reset').disabled, true, tab + ' reset must require runtime unlock');
    assert.equal(
      f.node('settings-reset').title,
      '恢复启动配置会同时重置运行参数，请前往「运行参数」页解锁编辑后执行恢复',
      tab + ' reset tooltip must point to resetting on runtime tab without catch-22',
    );
    assert.equal(await f.view.reset(), false);
  }
  await f.view.selectTab('runtime');
  f.node('settings-runtime-edit-toggle').onclick();
  assert.equal(f.node('settings-reset').disabled, false);
  assert.equal(f.node('settings-reset').title, '');
  assert.deepEqual(f.calls.map(call => call.method), ['harness.settings.get']);
});

test('host capabilities route provider discovery and keep kb gated when no workspace is open', async t => {
  const f = fixture(t, []);
  f.state.workbench = true;
  f.state.workspaceId = null;
  f.state.hostCapabilities = new Set([
    'workbench.settings.get', 'workbench.settings.save',
    'workbench.provider.settings.get', 'workbench.provider.settings.save', 'workbench.provider.settings.reset',
    'workbench.provider.models.discover',
  ]);
  const hostCalls = [];
  f.rpc.host = async (method, params) => {
    hostCalls.push({method, params});
    if (method === 'workbench.provider.settings.get') {
      return {catalog: structuredClone(providerCatalog), revision: 'rev-host', source: 'config', settings_file: 'provider-catalog.json'};
    }
    if (method === 'workbench.provider.models.discover') {
      return {provider_id: params.provider_id, profile: 'deep_seek', models: [{wire_model: 'deepseek-reasoner', display_name: 'Reasoner', suggested_id: 'deepseek-reasoner'}], truncated: false, pages: 1};
    }
    throw new Error('Unexpected host RPC ' + method);
  };
  f.view.sync();
  assert.equal(f.node('settings-tab-provider').disabled, false);
  assert.equal(f.node('settings-tab-kb').disabled, true);
  assert.equal(f.node('settings-no-workspace').textContent, '尚未选择工作区。当前可用的全局设置可直接修改；其余灰显页面需要先打开工作区。');
  assert.equal(f.view.discoverySupported(), true);
  f.view.open('provider');
  await settle();
  const key = f.view.draft().providers[0].key;
  assert.equal(f.view.openDiscovery(key), true);
  assert.equal(await f.view.startDiscovery(), true);
  assert.deepEqual(hostCalls.map(call => call.method), ['workbench.provider.settings.get', 'workbench.provider.models.discover']);
  assert.equal(f.calls.length, 0);
});

test('an empty workbench opens the shared library through the host and a workspace defaults its KB tab to global', async t => {
  const f = fixture(t, []);
  f.state.workbench = true;
  f.view.sync();
  assert.equal(f.node('settings-tab-kb').disabled, true);
  f.state.hostCapabilities.add('workbench.kb.global');
  const hostCalls = [];
  f.rpc.host = (method, params) => {
    hostCalls.push({method, params});
    return f.rpc.call(method.slice('workbench.'.length), params);
  };
  f.view.sync();
  assert.equal(f.node('workspace-lifecycle-kb').hidden, true);
  await f.view.open('kb');
  assert.equal(f.view.kbView.scope(), 'global');
  assert.equal(f.node('settings-kb-scope').disabled, true);
  assert.equal(f.node('settings-kb-item-import-btn').disabled, true);
  assert.ok(hostCalls.some(row => row.method === 'workbench.kb.item.list' && row.params.scope === 'global'));
  assert.equal(hostCalls.some(row => row.method === 'workbench.grant.grant'), false);
  f.state.workspaceId = 'worker-a';
  f.state.capabilities = new Set(KB_CAPABILITIES);
  f.state.connectionEpoch++;
  f.view.clear();
  f.view.sync();
  await f.view.open('kb');
  assert.equal(f.view.kbView.scope(), 'global', 'a selected workspace still opens the KB tab at global scope');
  f.view.close();
  const count = hostCalls.length;
  const previous = globalThis.confirm;
  t.after(() => { if (previous) globalThis.confirm = previous; else delete globalThis.confirm; });
  globalThis.confirm = () => true;
  await f.node('workspace-lifecycle-kb').onclick();
  assert.equal(f.view.kbView.scope(), 'workspace');
  assert.equal(f.node('settings-kb-scope').disabled, false);
  assert.equal(hostCalls.length, count);
  assert.ok(f.calls.some(row => row.method === 'kb.item.list' && row.params.scope === 'workspace'));
});

test('ingress status note never stays stuck when plugin.status is unavailable in standalone or workbench mode', async t => {
  const ingressResponse = {
    effective: {name: 'webui', command: null, args: [], cwd: null, env_allowlist: ['PATH'],
      startup_timeout_ms: 5000, shutdown_timeout_ms: 3000, restart_attempts: 2, config: {}},
    source: 'config', revision: 1, restart_required: true, warnings: [], current: null,
  };
  const standalone = fixture(t, INGRESS_CAPABILITIES, method => method === 'ingress.settings.get' ? structuredClone(ingressResponse) : undefined);
  standalone.node('settings-plugin-status-note').textContent = '等待 Core 状态。';
  await standalone.view.open('ingress');
  assert.equal(standalone.node('settings-plugin-status-note').textContent, '当前 Core 未提供实时插件状态能力。');

  const workbenchOpen = fixture(t, INGRESS_CAPABILITIES, method => method === 'ingress.settings.get' ? structuredClone(ingressResponse) : undefined);
  workbenchOpen.state.workbench = true;
  workbenchOpen.state.workspaceId = 'ws-1';
  workbenchOpen.node('settings-plugin-status-note').textContent = '等待 Core 状态。';
  await workbenchOpen.view.open('ingress');
  assert.equal(
    workbenchOpen.node('settings-plugin-status-note').textContent,
    '工作台模式下仅管理全局插件启动配置；实时插件状态与热重启仅在独立 Core 模式提供。',
  );
});

test('revoking plugin.status invalidates snapshots while ingress settings keep the tab open', async t => {
  const snapshot = name => ({plugins: [{name, state: 'running'}]});
  let response = snapshot('old-plugin');
  const f = fixture(t, [...INGRESS_CAPABILITIES, 'plugin.status'], method => {
    if (method === 'plugin.status') return response;
    if (method === 'ingress.settings.get') return {effective: {name: 'webui'}, revision: 1};
  });
  await f.view.open('ingress');
  const list = f.node('settings-plugin-list');
  assert.match(list.textContent, /old-plugin/);

  let finish;
  response = new Promise(resolve => { finish = resolve; });
  const pending = f.view.pluginStatusView.load();
  f.state.capabilities.delete('plugin.status');
  f.view.sync();
  assert.equal(f.node('settings-panel-ingress').hidden, false);
  assert.doesNotMatch(list.textContent, /old-plugin/);

  f.state.capabilities.add('plugin.status');
  f.view.sync();
  finish(snapshot('late-plugin'));
  assert.equal(await pending, false);
  assert.doesNotMatch(list.textContent, /old-plugin|late-plugin/);
  response = snapshot('fresh-plugin');
  assert.equal(await f.view.pluginStatusView.load(), true);
  assert.match(list.textContent, /fresh-plugin/);
});

test('system tab distinguishes loading/unavailable/unopened workspace and preserves open protocol details across unrelated syncs', async t => {
  const withoutDir = structuredClone(harnessGet);
  withoutDir.read_only.workspace_dir = null;
  withoutDir.effective.runtime.skills = {extra_dirs: {}, disabled: []};
  withoutDir.schema.fields['runtime.skills.extra_dirs'] = {type: 'object', max_items: 8};
  withoutDir.schema.fields['runtime.skills.disabled'] = {type: 'array', max_items: 256};
  const f = fixture(t, [...HARNESS_CAPABILITIES, 'workspace.get'], method => method === 'harness.settings.get' ? structuredClone(withoutDir) : undefined);
  f.state.workspaceLifecycleLoading = true;
  await f.view.open('system');
  assert.equal(f.node('settings-system-workspace-dir').textContent, '正在读取…');
  const caps = f.node('settings-system-capabilities');
  const details = caps.children.find(child => child.tagName === 'DETAILS');
  assert.ok(details, 'protocol details disclosure must exist');
  details.open = true;
  // Unrelated WS render -> sync() must NOT rebuild or collapse the open <details>.
  f.view.sync();
  assert.strictEqual(caps.children.find(child => child.tagName === 'DETAILS'), details);
  assert.equal(details.open, true);
  // Lifecycle finishes without a workspace_dir in standalone mode -> shows 不可得, never 未打开工作区.
  f.state.workspaceLifecycleLoading = false;
  f.view.sync();
  assert.equal(f.node('settings-system-workspace-dir').textContent, '不可得');
  assert.equal(caps.children.find(child => child.tagName === 'DETAILS').open, true);
  // Arriving workspace_dir refreshes both system workspace-dir and skills diagnostic scope.
  f.state.workspaceLifecycle = {workspace_dir: '/repo/demo'};
  f.view.sync();
  assert.equal(f.node('settings-system-workspace-dir').textContent, '/repo/demo');
  assert.match(f.node('settings-skills-diagnostic-scope').textContent, /\/repo\/demo/);
  const afterDirDetails = caps.children.find(child => child.tagName === 'DETAILS');
  assert.equal(afterDirDetails.open, true);
  f.view.sync();
  assert.strictEqual(caps.children.find(child => child.tagName === 'DETAILS'), afterDirDetails);
});

test('system protocol details track only the displayed harness settings methods', async t => {
  const f = fixture(t, [...HARNESS_CAPABILITIES, ...SETTINGS_CAPABILITIES]);
  f.state.workbench = true;
  f.state.workspaceId = 'ws-1';
  await f.view.open('system');
  const details = () => f.node('settings-system-capabilities').children.find(child => child.tagName === 'DETAILS');
  const original = details();
  assert.equal(original.textContent, '协议明细harness.settings.get · harness.settings.save · harness.settings.reset');
  original.open = true;
  const syncUnchanged = () => {
    f.view.sync();
    assert.strictEqual(details(), original);
    assert.equal(original.open, true);
  };
  f.state.capabilities.add('harness.settings.export');
  syncUnchanged();
  f.state.capabilities.delete('harness.settings.export');
  syncUnchanged();
  // Same three methods now come from the host; changes in the unused scope do not matter.
  f.state.hostCapabilities = new Set(HARNESS_CAPABILITIES.map(cap => 'workbench.' + cap));
  syncUnchanged();
  f.state.capabilities.delete('harness.settings.reset');
  syncUnchanged();
  // Fall back to the scoped list without borrowing the host's remaining reset method.
  f.state.hostCapabilities = new Set(['workbench.harness.settings.reset']);
  f.view.sync();
  assert.equal(details().textContent, '协议明细harness.settings.get · harness.settings.save');
  assert.equal(details().open, true);
  assert.deepEqual(f.calls.map(call => call.method), ['harness.settings.get']);
});

test('multi-RPC domains never split host reads from scoped writes', async t => {
  // Partial host (get-only) + partial worker (save/reset-only) cannot form a combined domain.
  const split = createState();
  split.authenticated = true;
  split.workbench = true;
  split.workspaceId = 'ws-1';
  split.hostCapabilities = new Set(['workbench.provider.settings.get', 'workbench.harness.settings.get', 'workbench.ingress.settings.get']);
  split.capabilities = new Set([
    'provider.settings.save', 'provider.settings.reset',
    'harness.settings.save', 'harness.settings.reset',
    'ingress.settings.save', 'ingress.settings.reset',
  ]);
  assert.equal(settingsSupported(split), false);
  assert.equal(harnessSupported(split), false);
  assert.equal(ingressSupported(split), true);
  assert.equal(ingressOperationSupported(split, 'get'), true);
  assert.equal(ingressOperationSupported(split, 'save'), false);
  assert.equal(ingressOperationSupported(split, 'reset'), false);

  // Partial host (get-only) + full worker domain routes BOTH read and write to scoped worker.
  const ingressResponse = {
    effective: {name: 'webui', command: null, args: [], cwd: null, env_allowlist: ['PATH'],
      startup_timeout_ms: 5000, shutdown_timeout_ms: 3000, restart_attempts: 2, config: {}},
    source: 'config', revision: 1, restart_required: true, warnings: [], current: null,
  };
  const originalConfirm = Object.getOwnPropertyDescriptor(globalThis, 'confirm');
  Object.defineProperty(globalThis, 'confirm', {configurable: true, writable: true, value: () => true});
  t.after(() => {
    if (originalConfirm) Object.defineProperty(globalThis, 'confirm', originalConfirm);
    else delete globalThis.confirm;
  });
  const validCatalog = structuredClone(providerCatalog);
  validCatalog.providers.legacy.models.default.context_window = 65536;
  validCatalog.providers.legacy.models.default.max_output_tokens = 4096;
  const f = fixture(t, [...SETTINGS_CAPABILITIES, ...HARNESS_CAPABILITIES, ...INGRESS_CAPABILITIES], (method, params) => {
    if (method === 'provider.settings.get') return {catalog: structuredClone(validCatalog), source: 'config', settings_file: 'provider-catalog.json', revision: 'rev-1'};
    if (method === 'provider.settings.save') return {catalog: structuredClone(validCatalog), source: 'settings', revision: 'rev-2'};
    if (method === 'ingress.settings.get') return structuredClone(ingressResponse);
    if (method === 'ingress.settings.save') return {...structuredClone(ingressResponse), effective: params.ingress, revision: 2};
  });
  f.state.workbench = true;
  f.state.workspaceId = 'ws-1';
  f.state.hostCapabilities = new Set(['workbench.provider.settings.get', 'workbench.harness.settings.get', 'workbench.ingress.settings.get']);
  const hostCalls = [];
  f.rpc.host = async (method, params) => { hostCalls.push({method, params}); throw new Error('must not split host call ' + method); };
  f.view.sync();
  f.view.open('provider');
  await settle();
  const key = f.view.draft().providers[0].key;
  f.view.updateProviderField(key, 'name', 'Scoped Provider');
  await f.view.save();
  await f.view.selectTab('prompts');
  f.node('settings-prompt-global-mode').value = 'empty';
  f.node('settings-prompt-global-mode').onchange();
  await f.view.save();
  await f.view.selectTab('ingress');
  const save = f.node('settings-save'), name = f.node('settings-ingress-name');
  assert.equal(save.disabled, true);
  name.value = 'scoped-ingress'; name.oninput();
  assert.equal(save.disabled, false);
  name.value = 'webui'; name.oninput();
  assert.equal(save.disabled, true);
  name.value = 'scoped-ingress'; name.oninput();
  await f.view.save();
  assert.equal(save.disabled, true);
  assert.deepEqual(hostCalls, [], 'partial host capabilities must not intercept reads when worker owns full domain');
  assert.deepEqual(
    f.calls.map(call => call.method),
    [
      'provider.settings.get', 'provider.settings.save', 'provider.settings.get',
      'harness.settings.get', 'harness.settings.save',
      'ingress.settings.get', 'ingress.settings.save',
    ],
  );
});

function ingressSnapshot(name, revision) {
  return {effective: {name, command: null, args: [], cwd: null, env_allowlist: [],
    startup_timeout_ms: 5000, shutdown_timeout_ms: 3000, restart_attempts: 2, config: {}}, revision};
}

test('ingress read revocation clears the form and rejects a late get without dropping plugin status', async t => {
  let result = ingressSnapshot('old', 2);
  const f = fixture(t, [...INGRESS_CAPABILITIES, 'plugin.status'], method => {
    if (method === 'ingress.settings.get') return result;
    if (method === 'plugin.status') return {plugins: [{name: 'live-plugin', state: 'running'}]};
  });
  await f.view.open('ingress');
  const name = f.node('settings-ingress-name'), list = f.node('settings-plugin-list');
  assert.equal(name.value, 'old');
  const deferred = Promise.withResolvers();
  result = deferred.promise;
  const pending = f.view.load();
  await settle();
  const reads = () => f.calls.filter(c => c.method === 'ingress.settings.get').length;
  assert.equal(reads(), 2);
  f.state.capabilities.delete('ingress.settings.get'); f.view.sync();
  assert.equal(name.value, '');
  assert.equal(f.view.ingressDraft(), null);
  assert.equal(f.node('settings-panel-ingress').hidden, false);
  assert.match(list.textContent, /live-plugin/);
  f.state.capabilities.add('ingress.settings.get'); f.view.sync();
  deferred.resolve(ingressSnapshot('late', 3)); await pending;
  assert.equal(name.value, '');
  assert.equal(reads(), 2);
  result = ingressSnapshot('fresh', 4); await f.view.load();
  assert.equal(name.value, 'fresh');
  assert.equal(reads(), 3);
  assert.match(list.textContent, /live-plugin/);
  assert.equal(f.calls.filter(c => c.method === 'plugin.status').length, 1);
  name.value = 'same-source-draft'; name.oninput();
  f.state.capabilities.delete('ingress.settings.save'); f.view.sync();
  assert.equal(f.node('settings-save').disabled, true);
  f.state.capabilities.add('ingress.settings.save'); f.view.sync();
  assert.equal(f.node('settings-save').disabled, false);
  assert.equal(name.value, 'same-source-draft');
  assert.equal(reads(), 3);
});

test('ingress read source switch blocks stale workspace writes until explicit host get', async t => {
  const f = fixture(t, INGRESS_CAPABILITIES, method => {
    if (method === 'ingress.settings.get') return ingressSnapshot('worker', 7);
  });
  f.state.workbench = true; f.state.workspaceId = 'ws-1';
  f.state.hostCapabilities = new Set(['workbench.ingress.settings.get']);
  const host = [];
  f.rpc.host = async (method, params) => {
    host.push({method, params});
    return ingressSnapshot(params.ingress?.name ?? 'host', method.endsWith('.get') ? 17 : 18);
  };
  await f.view.open('ingress');
  const name = f.node('settings-ingress-name');
  assert.equal(name.value, 'worker');
  name.value = 'worker-draft'; name.oninput();
  assert.equal(f.view.hasDirty(), true);
  f.state.hostCapabilities = new Set(INGRESS_CAPABILITIES.map(cap => 'workbench.' + cap));
  f.view.sync(); await f.view.save(); await f.view.reset();
  assert.deepEqual(host, []);
  assert.deepEqual(f.calls.map(c => c.method), ['ingress.settings.get']);
  assert.equal(name.value, '');
  assert.equal(f.view.hasDirty(), false);
  await f.view.load(); assert.equal(name.value, 'host');
  name.value = 'host-draft'; name.oninput(); await f.view.save(); await f.view.reset();
  assert.deepEqual(host.map(c => c.method), ['workbench.ingress.settings.get', 'workbench.ingress.settings.save', 'workbench.ingress.settings.reset']);
  assert.equal(host[1].params.ingress.name, 'host-draft');
  assert.equal(host[1].params.expected_revision, 17);
  assert.equal(host[2].params.expected_revision, 18);
  assert.deepEqual(f.errors, []);
});
