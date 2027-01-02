import test from 'node:test';
import assert from 'node:assert/strict';
import {createRpc} from '../../static/rpc.mjs';
import {createState,HARNESS_CAPABILITIES} from '../../static/state.mjs';
import {createSettingsView, SETTINGS_CAPABILITIES} from '../../static/views/settings.mjs';
import {Node} from './fake-dom.mjs';

const get = 'workbench.settings.get', save = 'workbench.settings.save';
const settings = (revision, team_enabled_by_default, ai_approval = false) => ({revision, team_enabled_by_default, ai_approval});
const failure = (code, data) => ({error: {code, data, message: 'Server rejected the request'}});
const defaults = {
  clock_notice_enabled:true, clock_notice_interval_minutes:30,
  progress_reminder_enabled:true, progress_reminder_minutes:30, progress_reminder_rounds:10, progress_reminder_steps:100,
};
const reminder_bounds = {
  clock_notice_interval_minutes:{min:10,max:120}, progress_reminder_minutes:{min:10,max:120},
  progress_reminder_rounds:{min:1,max:10000}, progress_reminder_steps:{min:1,max:100000},
};
const withReminders = (revision, reminders_source = 'runtime', reminders = defaults, team = true, ai = false) =>
  ({...settings(revision, team, ai), reminders_source, reminders, reminder_bounds});
function editReminder(f, control, value) {
  const node = f.node('global-settings-' + control);
  if (typeof value === 'boolean') { node.checked = value; node.onchange(); }
  else { node.value = value; node.oninput(); }
}
function fixture(t, responder, {authenticated = true, workbench = true} = {}) {
  const nodes = new Map();
  const node = id => {
    if (!nodes.has(id)) nodes.set(id, new Node('div'));
    return nodes.get(id);
  };
  const dialog = node('settings-dialog');
  dialog.showModal = () => { dialog.open = true; };
  dialog.close = () => { dialog.open = false; };
  const original = Object.getOwnPropertyDescriptor(globalThis, 'document');
  Object.defineProperty(globalThis, 'document', {configurable: true, value: {
    getElementById: node, createElement: tag => new Node(tag), createTextNode: value => new Node('#text', value),
  }});
  t.after(() => {
    if (original) Object.defineProperty(globalThis, 'document', original);
    else delete globalThis.document;
  });
  const state = Object.assign(createState(), {authenticated, workbench});
  const requests = [], authErrors = [];
  const rpc = createRpc(async (url, request) => {
    assert.equal(url, '/rpc');
    assert.equal(request.credentials, 'same-origin');
    assert.equal(Object.hasOwn(request.headers, 'X-PA-Workspace'), false);
    const {id, method, params} = JSON.parse(request.body);
    requests.push({method, params});
    const response = await responder(method, params);
    if (response?.http) return {ok: false, status: response.http};
    return {ok: true, async json() {return {id, jsonrpc: '2.0', ...response};}};
  }, {workspace: () => state.workspaceId});
  const view = createSettingsView(state, {rpc, onError: error => authErrors.push(error.status), listWorkbenchArchives: async () => []});
  view.sync();
  const field = node('global-settings-team-default'), approval = node('global-settings-ai-approval');
  return {
    node, dialog, requests, authErrors, state, view, field, approval,
    entry: node('settings-btn'), submit: node('global-settings-save'),
    reload: node('global-settings-reload'), message: node('global-settings-status'),
    change(checked) {field.checked = checked; field.onchange();},
    changeApproval(checked) {approval.checked = checked; approval.onchange();},
  };
}

test('none of the global endpoints are contacted before auth or in legacy mode', async t => {
  const f = fixture(t, () => assert.fail('must not call RPC'), {authenticated: false});
  assert.equal(f.entry.hidden, true);
  await f.view.open();
  f.state.authenticated = true;
  f.state.workbench = false;
  f.view.sync();
  assert.equal(f.entry.hidden, true);
  await f.view.open();
  assert.equal(await f.submit.onclick(), false);
  assert.deepEqual(f.requests, []);
});

test('AI approval loads and saves via host with no selected workspace, preserving the team default', async t => {
  const f = fixture(t, method => ({result: method === get ? settings(0, true) : settings(1, true, true)}));
  f.state.capabilities = new Set([...SETTINGS_CAPABILITIES, ...HARNESS_CAPABILITIES]);
  f.view.sync();
  assert.equal(f.entry.hidden, false);
  assert.equal(f.field.disabled, true);
  assert.equal(f.approval.disabled, true);
  assert.equal(await f.view.open(), true);
  assert.equal(f.view.activeTab(), 'global');
  assert.equal(f.node('settings-panel-global').hidden, false);
  assert.equal(f.node('settings-no-workspace').hidden, false);
  for (const tab of ['provider', 'runtime', 'prompts', 'tools', 'ingress', 'system']) {
    assert.equal(f.node('settings-tab-' + tab).disabled, true);
    assert.equal(f.node('settings-tab-' + tab).hidden, false);
    await f.view.selectTab(tab);
    assert.equal(f.view.activeTab(), 'global');
  }
  assert.equal(f.node('settings-save').hidden, true);
  assert.equal(f.field.checked, true);
  assert.equal(f.approval.disabled, false);
  assert.equal(f.approval.checked, false);
  assert.equal(f.message.textContent, '', 'clean switch state must not repeat as status copy');
  assert.equal(f.submit.disabled, true);
  f.changeApproval(true);
  assert.equal(f.view.hasDirty(), true);
  assert.equal(f.node('settings-tab-global').getAttribute('data-dirty'), 'true');
  assert.equal(await f.submit.onclick(), true);
  assert.equal(f.field.checked, true);
  assert.equal(f.approval.checked, true);
  assert.equal(f.view.hasDirty(), false);
  assert.equal(f.state.workspaceId, null);
  assert.deepEqual(f.requests, [
    {method: get, params: {}},
    {method: save, params: {expected_revision: 0, ai_approval: true}},
  ]);
});

test('host reminder inputs work without a workspace, validate integer bounds and save only their typed group', async t => {
  const desired = {...defaults, clock_notice_enabled:false, clock_notice_interval_minutes:45,
    progress_reminder_minutes:40, progress_reminder_rounds:12, progress_reminder_steps:125};
  const f = fixture(t, method => ({result: method === get ? withReminders(4) : withReminders(5, 'global', desired)}));
  await f.view.open();
  assert.equal(f.state.workspaceId, null);
  assert.equal(f.node('global-settings-reminders').hidden, false);
  assert.equal(f.node('settings-tab-runtime').disabled, true);
  assert.equal(f.node('global-settings-clock-notice-enabled').checked, true);
  assert.equal(f.node('global-settings-clock-notice-minutes').value, '30');
  assert.equal(f.node('global-settings-progress-reminder-minutes').value, '30');
  assert.equal(f.node('global-settings-progress-reminder-rounds').value, '10');
  assert.equal(f.node('global-settings-progress-reminder-steps').value, '100');
  assert.equal(f.node('global-settings-progress-reminder-steps').max, '100000');
  assert.equal(f.submit.disabled, true);
  assert.match(f.node('global-settings-reminder-source').textContent, /工作区继续使用原有运行参数/);
  editReminder(f, 'clock-notice-enabled', false);
  for (const bad of ['', '0', '121', '30.5', '3e1']) {
    editReminder(f, 'clock-notice-minutes', bad);
    assert.equal(f.submit.disabled, true);
    assert.equal(await f.submit.onclick(), false);
    assert.match(f.node('global-settings-reminder-validation').textContent, /10–120/);
    assert.equal(f.requests.length, 1);
  }
  editReminder(f, 'clock-notice-minutes', '45');
  editReminder(f, 'progress-reminder-minutes', '40');
  editReminder(f, 'progress-reminder-rounds', '12');
  editReminder(f, 'progress-reminder-steps', '125');
  assert.equal(await f.submit.onclick(), true);
  assert.deepEqual(f.requests, [{method:get,params:{}}, {method:save,params:{expected_revision:4,reminders:desired}}]);
  assert.equal(f.node('global-settings-clock-notice-enabled').checked, false);
  assert.equal(f.node('global-settings-clock-notice-minutes').value, '45');
  assert.equal(f.node('global-settings-apply-reminders-field').hidden, true);
  assert.match(f.node('global-settings-reminder-source').textContent, /已统一应用/);
  assert.match(f.message.textContent, /下一次尚未准备的主模型请求/);
  assert.equal(f.view.hasDirty(), false);
});

test('adopting unchanged reminder values is explicit and cancelling close preserves the choice', async t => {
  const f = fixture(t, method => ({result: method === get ? withReminders(1) : withReminders(2, 'global')}));
  await f.view.open();
  assert.equal(f.node('global-settings-apply-reminders-field').hidden, false);
  editReminder(f, 'apply-reminders', true);
  assert.equal(f.view.hasDirty(), true);
  assert.equal(f.submit.disabled, false);
  globalThis.confirm=()=>false;
  t.after(()=>{delete globalThis.confirm;});
  assert.equal(f.view.close(),false);
  assert.equal(f.node('global-settings-apply-reminders').checked, true);
  assert.deepEqual(f.requests, [{method:get,params:{}}]);
  assert.equal(await f.submit.onclick(), true);
  assert.deepEqual(f.requests.at(-1), {method:save,params:{expected_revision:1,reminders:defaults}});
  assert.equal(f.view.hasDirty(), false);
  assert.equal(f.node('global-settings-apply-reminders-field').hidden, true);
  assert.equal(f.view.close(),true);
});

test('confirming close discards global edits without saving or blocking a workspace switch', async t => {
  const f=fixture(t,()=>({result:withReminders(1)}));
  await f.view.open();
  editReminder(f,'apply-reminders',true);
  globalThis.confirm=()=>true;
  t.after(()=>{delete globalThis.confirm;});
  assert.equal(f.view.close(),true);
  assert.equal(f.view.hasDirty(),false);
  assert.equal(f.node('settings-dialog').open,false);
  assert.deepEqual(f.requests,[{method:get,params:{}}]);
});

test('a conflicting host save merges only edited reminder fields after explicit reread', async t => {
  let authoritative = withReminders(1, 'runtime', defaults, false), attempts = 0;
  const changedElsewhere = {...defaults, clock_notice_interval_minutes:55, progress_reminder_minutes:66};
  const desired = {...changedElsewhere, progress_reminder_enabled:false, progress_reminder_steps:220};
  const f = fixture(t, (method, params) => {
    if (method === get) return {result:authoritative};
    attempts++;
    if (attempts === 1) {
      authoritative = withReminders(3, 'global', changedElsewhere);
      return failure(-32009, {code:'settings_revision_mismatch',current_revision:3});
    }
    authoritative = withReminders(4, 'global', desired, true, true);
    return {result:authoritative};
  });
  f.state.workspaceId = 'selected-workspace';
  await f.view.open();
  f.changeApproval(true);
  editReminder(f, 'progress-reminder-enabled', false);
  editReminder(f, 'progress-reminder-steps', '220');
  assert.equal(await f.submit.onclick(), false);
  assert.equal(await f.submit.onclick(), false);
  assert.deepEqual(f.requests.map(request => request.method), [get,save]);
  assert.equal(await f.reload.onclick(), true);
  assert.equal(f.node('global-settings-clock-notice-minutes').value, '55');
  assert.equal(f.node('global-settings-progress-reminder-minutes').value, '66');
  assert.equal(f.node('global-settings-progress-reminder-steps').value, '220');
  assert.equal(f.field.checked, true);
  assert.equal(await f.submit.onclick(), true);
  assert.deepEqual(f.requests.at(-1), {method:save,params:{expected_revision:3,ai_approval:true,reminders:desired}});
  assert.equal(f.view.hasDirty(), false);
});

test('unconfirmed reminder adoption needs readback and clears if the host already published it', async t => {
  let result = withReminders(8);
  const f = fixture(t, (method, params) => {
    if (method === get) return {result};
    result = withReminders(9, 'global', params.reminders);
    return {http:503};
  });
  await f.view.open();
  editReminder(f, 'progress-reminder-rounds', '15');
  assert.equal(await f.submit.onclick(), false);
  assert.equal(await f.submit.onclick(), false);
  assert.equal(f.node('global-settings-progress-reminder-rounds').value, '15');
  assert.equal(f.view.hasDirty(), true);
  assert.equal(await f.reload.onclick(), true);
  assert.equal(f.view.hasDirty(), false);
  assert.equal(f.node('global-settings-progress-reminder-rounds').value, '15');
  assert.deepEqual(f.requests.map(request => request.method), [get,save,get]);
});

test('legacy host snapshots omit reminder keys, even if hidden inputs are invoked', async t => {
  const f = fixture(t, method => ({result: method === get
    ? {revision:0,team_enabled_by_default:true} : {revision:1,team_enabled_by_default:false}}));
  assert.equal(await f.view.open(), true);
  assert.equal(f.node('global-settings-reminders').hidden, true);
  assert.equal(f.node('global-settings-reminders-unavailable').hidden, false);
  assert.equal(f.node('global-settings-blackboard-default-field').hidden, true);
  assert.equal(f.node('global-settings-ai-approval-field').hidden, true);
  editReminder(f, 'clock-notice-minutes', '60');
  editReminder(f, 'apply-reminders', true);
  f.changeApproval(true);
  assert.equal(f.view.hasDirty(), false);
  f.change(false);
  assert.equal(await f.submit.onclick(), true);
  assert.deepEqual(f.requests.at(-1), {method:save,params:{expected_revision:0,team_enabled_by_default:false}});
});

test('blackboard_enabled_by_default loads and saves independently via global settings', async t => {
  const f = fixture(t, method => ({result: method === get
    ? {revision:0,team_enabled_by_default:false,blackboard_enabled_by_default:true}
    : {revision:1,team_enabled_by_default:false,blackboard_enabled_by_default:false}}));
  assert.equal(await f.view.open(), true);
  const bb = f.node('global-settings-blackboard-default');
  assert.equal(f.node('global-settings-blackboard-default-field').hidden, false);
  assert.equal(bb.disabled, false);
  assert.equal(bb.checked, true);
  bb.checked = false;
  bb.onchange();
  assert.equal(f.view.hasDirty(), true);
  assert.equal(await f.submit.onclick(), true);
  assert.deepEqual(f.requests.at(-1), {method:save,params:{expected_revision:0,blackboard_enabled_by_default:false}});
  assert.equal(bb.checked, false);
  assert.match(f.message.textContent, /大黑板默认值仅对新会话生效/);
});

test('an incomplete reminder snapshot never enables writes', async t => {
  const f = fixture(t, () => ({result:{...withReminders(1),reminder_bounds:{}}}));
  assert.equal(await f.view.open(), false);
  assert.equal(f.node('global-settings-reminders').hidden, true);
  assert.equal(f.field.disabled, true);
  assert.equal(await f.submit.onclick(), false);
  assert.deepEqual(f.requests, [{method:get,params:{}}]);
});

test('switching tabs preserves global edits and confirmed Escape discards them and returns focus', async t => {
  const f = fixture(t, () => ({result: settings(7, false)}));
  f.state.workspaceId = 'selected-workspace';
  await f.view.open();
  f.change(true);
  f.changeApproval(true);
  await f.view.selectTab('archive');
  assert.equal(f.node('settings-panel-global').hidden, true);
  assert.equal(f.view.hasDirty(), true);
  await f.view.selectTab('global');
  assert.equal(f.field.checked, true);
  assert.equal(f.approval.checked, true);
  let prevented = false;
  globalThis.confirm=()=>true;
  t.after(()=>{delete globalThis.confirm;});
  f.dialog.dispatch('cancel', {preventDefault() {prevented = true;}});
  assert.equal(prevented, true);
  assert.equal(f.view.isOpen(), false);
  assert.equal(f.view.hasDirty(), false);
  assert.equal(f.node('app-menu-btn').focused, true);
  assert.deepEqual(f.requests, [{method: get, params: {}}]);
  await f.view.open();
  assert.equal(f.field.checked, false);
  f.change(true);
  f.node('global-settings-discard').onclick();
  assert.equal(f.view.hasDirty(), false);
  assert.equal(f.field.checked, false);
  assert.equal(f.approval.checked, false);
  assert.equal(f.submit.disabled, true);
});

test('AI conflict re-reads host, preserving the edit without overwriting the new team default', async t => {
  let latest = settings(1, false);
  let conflicted = false;
  const f = fixture(t, (method, params) => {
    if (method === get) return {result: latest};
    if (!conflicted) {
      conflicted = true;
      assert.deepEqual(params, {expected_revision:1,ai_approval:true});
      latest = settings(3, true);
      return failure(-32009, {code: 'settings_revision_mismatch', current_revision: 3});
    }
    assert.deepEqual(params, {expected_revision:3,ai_approval:true});
    return {result: settings(4, true, true)};
  });
  f.state.workspaceId = 'selected-workspace';
  await f.view.open();
  f.changeApproval(true);
  assert.equal(await f.submit.onclick(), false);
  assert.equal(f.view.hasDirty(), true);
  assert.equal(f.submit.disabled, true);
  assert.match(f.message.textContent, /其他窗口更新.*重新读取/);
  assert.equal(await f.submit.onclick(), false);
  assert.equal(f.requests.length, 2);
  assert.equal(await f.reload.onclick(), true);
  assert.equal(f.field.checked, true);
  assert.equal(f.approval.checked, true);
  assert.match(f.message.textContent, /服务端当前：.*AI 自动审批：关闭.*草稿已保留/);
  assert.equal(await f.submit.onclick(), true);
  assert.deepEqual(f.requests.map(r => r.method), [get, save, get, save]);
});

test('an uncertain save is reconciled explicitly: a persisted desired value clears the draft without replay', async t => {
  let latest = settings(1, false);
  const f = fixture(t, method => {
    if (method === get) return {result: latest};
    latest = settings(2, false, true);
    return {http: 503};
  });
  await f.view.open();
  f.changeApproval(true);
  assert.equal(await f.submit.onclick(), false);
  assert.match(f.message.textContent, /未能确认.*没有自动重试/);
  assert.equal(f.view.hasDirty(), true);
  assert.equal(f.submit.disabled, true);
  assert.equal(await f.reload.onclick(), true);
  assert.equal(f.field.checked, false);
  assert.equal(f.approval.checked, true);
  assert.equal(f.view.hasDirty(), false);
  assert.deepEqual(f.requests.map(r => r.method), [get, save, get]);
});

test('an old workbench disables global controls without a worker fallback', async t => {
  const f = fixture(t, () => failure(-32601));
  assert.equal(await f.view.open(), false);
  assert.match(f.message.textContent, /尚未提供通用设置/);
  assert.equal(f.field.disabled, true);
  assert.equal(f.reload.disabled, true);
  assert.equal(await f.submit.onclick(), false);
  assert.deepEqual(f.requests, [{method: get, params: {}}]);
});

test('invalid settings are never editable; expired auth is delegated to the login lifecycle', async t => {
  let response = {result: settings(Number.MAX_SAFE_INTEGER + 1, true)};
  const f = fixture(t, () => response);
  assert.equal(await f.view.open(), false);
  assert.equal(f.field.disabled, true);
  response = {result: settings(2, 'false')};
  assert.equal(await f.reload.onclick(), false);
  assert.equal(f.field.disabled, true);
  response = {result: settings(2, false, 'false')};
  assert.equal(await f.reload.onclick(), false);
  assert.equal(f.approval.disabled, true);
  response = {http: 401};
  assert.equal(await f.reload.onclick(), false);
  assert.deepEqual(f.authErrors, [401]);
});

test('logout and a new login ignore a late response from the previous global settings request', async t => {
  let resolveOld;
  const oldRequest = new Promise(resolve => {resolveOld = resolve;});
  let response = oldRequest;
  const f = fixture(t, () => response);
  const pending = f.view.open();
  assert.equal(f.reload.disabled, true);
  assert.equal(await f.reload.onclick(), false);
  f.state.authenticated = false;
  f.view.clear();
  assert.equal(f.view.isOpen(), false);
  assert.equal(f.entry.hidden, true);
  f.state.authenticated = true;
  f.view.sync();
  response = {result: settings(15, false)};
  assert.equal(await f.view.open(), true);
  resolveOld({result: settings(14, true, true)});
  assert.equal(await pending, false);
  assert.equal(f.field.checked, false);
  assert.equal(f.approval.checked, false);
  assert.equal(f.message.textContent, '', 'switches show their own clean state without status copy');
});

test('host global capabilities unlock provider, harness, ingress and system without a workspace while keeping only kb workspace-gated', async t => {
  const hostCaps = [
    'workbench.settings.get', 'workbench.settings.save',
    'workbench.provider.settings.get', 'workbench.provider.settings.save', 'workbench.provider.settings.reset',
    'workbench.provider.models.discover',
    'workbench.harness.settings.get', 'workbench.harness.settings.save', 'workbench.harness.settings.reset',
    'workbench.tool.executors.discover',
    'workbench.ingress.settings.get', 'workbench.ingress.settings.save', 'workbench.ingress.settings.reset',
  ];
  const providerCatalog = {
    default: {provider_id: 'openai', model_id: 'gpt'},
    providers: {
      openai: {
        name: 'OpenAI', enabled: true, profile: 'open_ai', base_url: 'https://api.example.com/v1',
        api_key_env: 'OPENAI_API_KEY', api_key_file: '', connect_timeout_ms: 5000, idle_timeout_ms: 30000, total_timeout_ms: 60000,
        headers: {}, proxy: null,
        models: {gpt: {wire_model: 'gpt-4o', label: 'GPT', enabled: true, context_window: 128000, max_output_tokens: 4096, vision: false, thinking: false, thinking_levels: [], default_thinking_level: null, thinking_level_map: {}, tools: true}},
      },
    },
  };
  const harnessEffective = {
    runtime: {
      context_budget_tokens: null, empty_reply_limit: 3, model_retry_limit: 2, approval_timeout_seconds: 86400,
      compaction: {enabled: true, l1_enabled: true, l1_keep_recent_messages: 8, l1_min_result_bytes: 2048, l1_preview_bytes: 2048, l1_head_ratio_pct: 75, l1_max_transforms: 64, l1_min_savings_bytes: 1024},
      skills: {extra_dirs: {}, disabled: []},
    },
    prompts: {global: null, workspace: null},
    tools: {executors: {}, timeout_ms: 30000, preview_bytes: 16384, max_output_bytes: 1048576, max_file_bytes: 8388608},
  };
  const harnessSchema = {fields: {
    ...Object.fromEntries([
      ['runtime.context_budget_tokens', [1, 16777216]], ['runtime.empty_reply_limit', [1, 100]],
      ['runtime.model_retry_limit', [0, 10]], ['runtime.approval_timeout_seconds', [1, 2592000]],
      ['runtime.compaction.l1_keep_recent_messages', [2, 64]], ['runtime.compaction.l1_min_result_bytes', [512, 16777216]],
      ['runtime.compaction.l1_preview_bytes', [256, 65536]], ['runtime.compaction.l1_head_ratio_pct', [50, 90]],
      ['runtime.compaction.l1_max_transforms', [1, 64]], ['runtime.compaction.l1_min_savings_bytes', [1, 1048576]],
      ['tools.timeout_ms', [1, 300000]], ['tools.preview_bytes', [1, 16777216]],
      ['tools.max_output_bytes', [1, 16777216]], ['tools.max_file_bytes', [1, 67108864]],
    ].map(([k, [min, max]]) => [k, {type: 'integer', min, max, nullable: k === 'runtime.context_budget_tokens'}])),
    'runtime.skills.extra_dirs': {type: 'object', max_items: 8},
    'runtime.skills.disabled': {type: 'array', max_items: 256},
    'prompts.global': {type: ['string', 'null'], max_bytes: 131072},
    'prompts.workspace': {type: ['string', 'null'], max_bytes: 131072},
    'tools.executors': {type: 'object', max_entries: 64},
    'tools.executors.*.env_allowlist': {type: 'array', max_items: 64},
  }};
  const harnessGet = {
    source: 'config', file: 'harness-settings.json', version: 1, revision: 2,
    effective: harnessEffective, defaults: harnessEffective, editable: ['runtime', 'prompts', 'tools'],
    apply: {runtime: 'next_step', prompts: 'next_step', tools: 'restart_required'},
    restart_required: [], read_only: {data_dir: '/data', workspace_dir: null, max_clients: 4, ingress: {name: 'webui'}},
    warnings: [], schema: harnessSchema,
  };
  const ingressGet = {
    effective: {name: 'webui', command: null, args: [], cwd: null, env_allowlist: ['PATH'], startup_timeout_ms: 5000, shutdown_timeout_ms: 3000, restart_attempts: 2, config: {}},
    source: 'config', revision: 5, restart_required: true, warnings: [], current: null,
  };
  const originalConfirm = Object.getOwnPropertyDescriptor(globalThis, 'confirm');
  Object.defineProperty(globalThis, 'confirm', {configurable: true, writable: true, value: () => true});
  t.after(() => {
    if (originalConfirm) Object.defineProperty(globalThis, 'confirm', originalConfirm);
    else delete globalThis.confirm;
  });
  let providerRev = 'rev-1';
  const f = fixture(t, (method, params) => {
    if (method === 'workbench.settings.get') return {result: settings(0, false, false)};
    if (method === 'workbench.settings.save') return {result: settings(1, true, false)};
    if (method === 'workbench.provider.settings.get') return {result: {catalog: structuredClone(providerCatalog), revision: providerRev, source: 'settings', settings_file: 'provider-catalog.json', credentials_supported: true}};
    if (method === 'workbench.provider.settings.save') { providerRev = 'rev-2'; return {result: {catalog: params.catalog, revision: providerRev, source: 'settings'}}; }
    if (method === 'workbench.harness.settings.get') return {result: structuredClone(harnessGet)};
    if (method === 'workbench.harness.settings.save') return {result: {...structuredClone(harnessGet), effective: params.settings, revision: 3}};
    if (method === 'workbench.tool.executors.discover') return {result: {executors: [{name: 'python3', program: '/usr/bin/python3', source: 'detected'}]}};
    if (method === 'workbench.ingress.settings.get') return {result: structuredClone(ingressGet)};
    if (method === 'workbench.ingress.settings.save') return {result: {...structuredClone(ingressGet), effective: params.ingress, revision: 6}};
    throw new Error('unexpected host RPC ' + method);
  });
  f.state.hostCapabilities = new Set(hostCaps);
  f.state.workspaceId = null;
  f.view.sync();
  for (const tab of ['global', 'provider', 'ingress', 'runtime', 'prompts', 'tools', 'archive', 'system']) {
    assert.equal(f.node('settings-tab-' + tab).disabled, false, tab + ' must be enabled via hostCapabilities');
    assert.equal(f.node('settings-tab-' + tab).hidden, false, tab + ' must be visible');
  }
  assert.equal(f.node('settings-no-workspace').hidden, true);
  assert.equal(f.node('settings-no-workspace').textContent, '');
  // Open settings on general tab and check "通用设置" title + save copy.
  await f.view.open('global');
  assert.equal(f.node('settings-title').textContent, '设置中心 · 通用设置');
  f.change(true);
  assert.equal(await f.submit.onclick(), true);
  assert.match(f.message.textContent, /通用设置已保存/);
  // Provider tab reads & saves via workbench.provider.settings.* with CAS revision.
  f.view.selectTab('provider');
  await new Promise(resolve => setTimeout(resolve, 0));
  const key = f.view.draft().providers[0].key;
  f.view.updateProviderField(key, 'name', 'OpenAI Global');
  await f.view.save();
  assert.ok(f.requests.some(r => r.method === 'workbench.provider.settings.get'));
  const providerSave = f.requests.find(r => r.method === 'workbench.provider.settings.save');
  assert.equal(providerSave?.params?.expected_revision, 'rev-1');
  assert.equal(providerSave?.params?.catalog?.providers?.openai?.name, 'OpenAI Global');
  // Runtime tab loads & saves via workbench.harness.settings.*; session skills button stays disabled with calm hint.
  await f.view.selectTab('runtime');
  assert.equal(f.node('settings-skills-loaded-refresh').disabled, true);
  assert.match(f.node('settings-skills-loaded-note').textContent, /先在左侧打开工作区/);
  f.node('settings-runtime-edit-toggle').onclick();
  f.node('settings-runtime-empty-reply-limit').value = '4';
  f.node('settings-runtime-empty-reply-limit').oninput();
  await f.view.save();
  const harnessSave = f.requests.find(r => r.method === 'workbench.harness.settings.save');
  assert.equal(harnessSave?.params?.expected_revision, 2);
  assert.equal(harnessSave?.params?.settings?.runtime?.empty_reply_limit, 4);
  // System tab displays "未打开工作区" when workspace_dir is null.
  await f.view.selectTab('system');
  assert.equal(f.node('settings-system-workspace-dir').textContent, '未打开工作区');
  // Tools tab discovers executors via workbench.tool.executors.discover.
  await f.view.selectTab('tools');
  assert.ok(f.requests.some(r => r.method === 'workbench.tool.executors.discover'));
  // Ingress tab loads & saves via workbench.ingress.settings.* while keeping live restart hidden/disabled.
  await f.view.selectTab('ingress');
  assert.equal(f.node('settings-plugin-status-restart').hidden, true);
  assert.equal(f.node('settings-plugin-status-restart').disabled, true);
  assert.equal(f.node('settings-plugin-status-note').textContent, '工作台模式下仅管理全局插件启动配置；实时插件状态与热重启仅在独立 Core 模式提供。');
  f.node('settings-ingress-name').value = 'webui-custom';
  f.node('settings-ingress-name').oninput();
  await f.view.save();
  const ingressSave = f.requests.find(r => r.method === 'workbench.ingress.settings.save');
  assert.equal(ingressSave?.params?.expected_revision, 5);
  assert.equal(ingressSave?.params?.ingress?.name, 'webui-custom');
});

test('no-workspace banner accurately distinguishes full, partial and legacy host capabilities', async t => {
  const f = fixture(t, () => ({result: settings(0, false, false)}));
  f.state.workspaceId = null;
  // Legacy mock (no host global domains beyond settings.get/save)
  f.state.hostCapabilities = new Set(['workbench.settings.get', 'workbench.settings.save']);
  f.view.sync();
  assert.equal(f.node('settings-no-workspace').hidden, false);
  assert.equal(
    f.node('settings-no-workspace').textContent,
    '当前可修改通用设置；其余灰显页面需先打开对应工作区。',
  );
  // Partial host capabilities (provider enabled, harness/ingress/kb still disabled)
  f.state.hostCapabilities = new Set([
    'workbench.settings.get', 'workbench.settings.save',
    'workbench.provider.settings.get', 'workbench.provider.settings.save', 'workbench.provider.settings.reset',
  ]);
  f.view.sync();
  assert.equal(f.node('settings-tab-provider').disabled, false);
  assert.equal(f.node('settings-tab-runtime').disabled, true);
  assert.equal(
    f.node('settings-no-workspace').textContent,
    '当前可用的全局设置可直接修改；其余灰显页面需先打开对应工作区。',
  );
});

test('host settings read RPCs retry transient 503 once like scoped reads', async () => {
  for (const method of ['workbench.info', 'workbench.provider.settings.get', 'workbench.harness.settings.get']) {
    let calls = 0;
    const rpc = createRpc(async (_url, options) => {
      calls++;
      const request = JSON.parse(options.body);
      return calls === 1
        ? {ok: false, status: 503}
        : {ok: true, json: async () => ({jsonrpc: '2.0', id: request.id, result: {ok: true}})};
    });
    assert.deepEqual(await rpc.host(method, {}), {ok: true});
    assert.equal(calls, 2, method + ' must retry 503 once');
  }
});

test('proxy mode changes keep manual validation separate and never submit detected routes', async t => {
  let current={revision:0,team_enabled_by_default:true,web_read_proxy:null,proxy_mode:'direct',proxy_bypass:''};
  const f=fixture(t,(method,params)=>{
    if (method===save) {
      current={...current,revision:current.revision+1,proxy_mode:params.proxy_mode,
        proxy_bypass:params.proxy_bypass ?? current.proxy_bypass,
        web_read_proxy:params.web_read_proxy,proxy_status:params.proxy_mode==='auto'?'both':undefined};
    }
    return {result:current};
  });
  await f.view.open();
  const mode=f.node('global-settings-proxy-mode');
  const input=f.node('global-settings-web-read-proxy');
  const change=value=>{mode.value=value;mode.onchange();};
  assert.equal(mode.value,'direct');
  assert.equal(input.disabled,true);
  change('manual');
  assert.equal(input.disabled,false);
  assert.equal(f.submit.disabled,true);
  input.value='http://127.0.0.1:8008/';
  input.oninput();
  const bypass=f.node('global-settings-proxy-bypass');
  bypass.value='https://api.corp.example/path';
  bypass.oninput();
  assert.equal(f.submit.disabled,true);
  bypass.value='corp.example,*.internal.example';
  bypass.oninput();
  assert.equal(await f.submit.onclick(),true);
  assert.deepEqual(f.requests.at(-1).params,{expected_revision:0,proxy_mode:'manual',web_read_proxy:'http://127.0.0.1:8008',proxy_bypass:bypass.value});
  input.value='invalid';
  input.oninput();
  change('auto');
  assert.equal(input.disabled,true);
  assert.equal(f.node('global-settings-web-read-proxy-validation').hidden,true);
  assert.equal(await f.submit.onclick(),true);
  assert.deepEqual(f.requests.at(-1).params,{expected_revision:1,proxy_mode:'auto',web_read_proxy:null});
  assert.match(f.node('global-settings-proxy-hint').textContent,/环境变量.*HTTP 和 HTTPS/);
  change('system');
  assert.equal(bypass.value,'corp.example,*.internal.example');
  assert.equal(await f.submit.onclick(),true);
  assert.deepEqual(f.requests.at(-1).params,{expected_revision:2,proxy_mode:'system',web_read_proxy:null});
  change('direct');
  assert.equal(bypass.disabled,true);
  assert.equal(await f.submit.onclick(),true);
  assert.deepEqual(f.requests.at(-1).params,{expected_revision:3,proxy_mode:'direct',web_read_proxy:null});
});

test('web_read_proxy validates, normalizes, saves, clears, and stays hidden on legacy hosts', async t => {
  let current = {revision: 0, team_enabled_by_default: false, blackboard_enabled_by_default: true, web_read_proxy: null};
  const f = fixture(t, (method, params) => {
    if (method === get) return {result: current};
    current = {
      ...current,
      revision: current.revision + 1,
      web_read_proxy: params.web_read_proxy,
    };
    return {result: current};
  });
  assert.equal(await f.view.open(), true);
  const section = f.node('global-settings-web-read-proxy-field');
  const input = f.node('global-settings-web-read-proxy');
  const validation = f.node('global-settings-web-read-proxy-validation');
  assert.equal(f.node('global-settings-proxy-mode-field').hidden,true);
  assert.equal(section.hidden, false);
  assert.equal(input.disabled, false);
  assert.equal(input.value, '');

  for (const bad of ['socks5://127.0.0.1:1080', 'http://user:pass@127.0.0.1:7890', 'http://127.0.0.1:7890/path', 'bad-proxy']) {
    input.value = bad;
    input.oninput();
    assert.equal(f.submit.disabled, true, bad);
    assert.equal(validation.hidden, false, bad);
    assert.equal(await f.submit.onclick(), false, bad);
  }
  assert.equal(f.requests.length, 1);

  input.value = '  HTTP://127.0.0.1:7890/  ';
  input.oninput();
  assert.equal(validation.hidden, true);
  assert.equal(f.submit.disabled, false);
  assert.equal(await f.submit.onclick(), true);
  assert.deepEqual(f.requests.at(-1), {
    method: save,
    params: {expected_revision: 0, web_read_proxy: 'http://127.0.0.1:7890'},
  });
  assert.equal(input.value, 'http://127.0.0.1:7890');
  assert.match(f.message.textContent, /全局代理已更新，对新请求生效/);

  input.value = '   ';
  input.oninput();
  assert.equal(f.submit.disabled, false);
  assert.equal(await f.submit.onclick(), true);
  assert.deepEqual(f.requests.at(-1), {
    method: save,
    params: {expected_revision: 1, web_read_proxy: null},
  });
  assert.equal(input.value, '');
  assert.match(f.message.textContent, /全局代理已清除，默认直连/);

  const legacy = fixture(t, () => ({result: {revision: 0, team_enabled_by_default: false}}));
  assert.equal(await legacy.view.open(), true);
  assert.equal(legacy.node('global-settings-web-read-proxy-field').hidden, true);
  assert.equal(legacy.node('global-settings-web-read-proxy').disabled, true);
});

test('a host with only a memory budget hides mapping and allows inheriting cache defaults again', async t => {
  let current = {...settings(0, false), journal_cache_mib: null, journal_cache_base_bytes: 67108864,
    journal_cache_active_bytes: 67108864, journal_cache_env: false};
  const f = fixture(t, (method, params) => {
    if (method === save) current = {...current, revision: current.revision + 1, journal_cache_mib: params.journal_cache_mib};
    return {result: current};
  });
  await f.view.open();
  const input = f.node('global-settings-journal-cache');
  const change = value => { input.value = value; input.oninput(); };
  assert.equal(f.node('global-settings-performance').hidden, false);
  assert.equal(f.node('global-settings-map-field').hidden, true);
  assert.equal(f.node('global-settings-journal-map').disabled, true);
  assert.match(input.placeholder, /64 MB/);
  assert.equal(input.value, '');
  for (const invalid of ['15', '1025', '63.5', '1e2']) {
    change(invalid);
    assert.equal(f.submit.disabled, true);
    assert.equal(f.node('global-settings-cache-validation').hidden, false);
  }
  change('16');
  assert.equal(f.submit.disabled, false);
  f.node('global-settings-discard').onclick();
  assert.equal(input.value, '');
  change('1024');
  assert.equal(await f.submit.onclick(), true);
  assert.deepEqual(f.requests.at(-1).params, {expected_revision: 0, journal_cache_mib: 1024});
  assert.match(f.node('global-settings-cache-hint').textContent, /64 MB/);
  assert.match(f.message.textContent, /重启/);
  change('');
  assert.equal(await f.submit.onclick(), true);
  assert.deepEqual(f.requests.at(-1).params, {expected_revision: 1, journal_cache_mib: null});
});

const withBudgets = {
  journal_cache_mib: null, journal_cache_base_bytes: 64 * 1024 ** 2, journal_cache_active_bytes: 64 * 1024 ** 2, journal_cache_env: false,
  journal_map_mib: null, journal_map_base_bytes: 4096 * 1024 ** 2, journal_map_active_bytes: 4096 * 1024 ** 2, journal_map_env: false,
};

test('file mapping validates independently and saves only changed limits in MB', async t => {
  let current = {...settings(0, false), ...withBudgets};
  const f = fixture(t, (method, {expected_revision, ...patch}) => {
    if (method === save) current = {...current, ...patch, revision: expected_revision + 1};
    return {result: current};
  });
  await f.view.open();
  const input = f.node('global-settings-journal-map');
  const hint = f.node('global-settings-map-hint'), error = f.node('global-settings-map-validation');
  const change = value => {input.value = value; input.oninput();};
  assert.equal(f.node('global-settings-map-field').hidden, false);
  assert.equal(input.disabled, false);
  assert.match(input.placeholder, /4096 MB/);
  assert.match(hint.textContent, /按需/);
  f.change(true);
  for (const invalid of ['0', '255', '32769', '512.5', '4e3', '4096MB']) {
    change(invalid);
    assert.equal(f.submit.disabled, true);
    assert.equal(error.hidden, false);
    assert.match(error.textContent, /256–32768/);
    assert.equal(await f.submit.onclick(), false);
  }
  assert.equal(f.requests.length, 1);
  change('256');
  assert.equal(error.hidden, true);
  f.node('global-settings-discard').onclick();
  assert.equal(input.value, '');
  change('32768');
  assert.equal(await f.submit.onclick(), true);
  assert.deepEqual(f.requests.at(-1).params, {expected_revision: 0, journal_map_mib: 32768});
  assert.match(f.message.textContent, /重启/);
  assert.match(hint.textContent, /4096 MB/);
  change('256');
  const cache = f.node('global-settings-journal-cache');
  cache.value = '128';
  cache.oninput();
  assert.equal(await f.submit.onclick(), true);
  assert.deepEqual(f.requests.at(-1).params, {expected_revision: 1, journal_cache_mib: 128, journal_map_mib: 256});
  change('');
  assert.equal(await f.submit.onclick(), true);
  assert.deepEqual(f.requests.at(-1).params, {expected_revision: 2, journal_map_mib: null});
});

test('a conflicting mapping edit retains the draft and reads the new memory budget before saving', async t => {
  let current = {...settings(0, false), ...withBudgets};
  const f = fixture(t, (method, params) => {
    if (method === save && current.revision === 0) {
      current = {...current, revision: 1, journal_cache_mib: 512, journal_map_mib: 2048};
      return failure(-32009, {code:'settings_revision_mismatch', current_revision:1});
    }
    if (method === save) current = {...current, revision: 2, journal_map_mib: params.journal_map_mib};
    return {result: current};
  });
  await f.view.open();
  const input = f.node('global-settings-journal-map');
  input.value = '8192';
  input.oninput();
  assert.equal(await f.submit.onclick(), false);
  assert.equal(f.submit.disabled, true);
  assert.equal(await f.reload.onclick(), true);
  assert.equal(input.value, '8192');
  assert.equal(f.node('global-settings-journal-cache').value, '512');
  assert.match(f.message.textContent, /文件映射.*2048 MB/);
  assert.equal(await f.submit.onclick(), true);
  assert.deepEqual(f.requests.at(-1).params, {expected_revision: 1, journal_map_mib: 8192});
  assert.equal(f.view.hasDirty(), false);
});

test('an environment mapping limit locks only its own input', async t => {
  const f = fixture(t, method => ({result: {...settings(method === save ? 1 : 0, false), ...withBudgets,
    journal_map_mib: 256, journal_map_env: true, journal_cache_mib: method === save ? 32 : null}}));
  await f.view.open();
  const map = f.node('global-settings-journal-map');
  assert.equal(map.disabled, true);
  assert.equal(map.value, '');
  assert.match(map.placeholder, /4096 MB/);
  assert.match(f.node('global-settings-map-hint').textContent, /PA_STORAGE_JOURNAL_MAP_MAX_BYTES/);
  const cache = f.node('global-settings-journal-cache');
  cache.value = '32';
  cache.oninput();
  assert.equal(await f.submit.onclick(), true);
  assert.deepEqual(f.requests.at(-1).params, {expected_revision: 0, journal_cache_mib: 32});
});

test('an environment budget overrides the saved cache and unrelated saves leave it alone', async t => {
  const f = fixture(t, method => ({result: {...settings(method === save ? 1 : 0, method === save), ...withBudgets,
    journal_cache_mib: 64, journal_cache_active_bytes: 0, journal_cache_base_bytes: 0, journal_cache_env: true}}));
  await f.view.open();
  const input = f.node('global-settings-journal-cache');
  assert.equal(input.disabled, true);
  assert.match(input.placeholder, /已关闭/);
  assert.match(f.node('global-settings-map-hint').textContent, /暂不使用/);
  f.change(true);
  assert.equal(await f.submit.onclick(), true);
  assert.deepEqual(f.requests.at(-1).params, {expected_revision: 0, team_enabled_by_default: true});
});
