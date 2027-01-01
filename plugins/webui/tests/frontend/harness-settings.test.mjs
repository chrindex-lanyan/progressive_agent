import test from 'node:test';
import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
import {createState,HARNESS_CAPABILITIES,harnessSupported,selectSession} from '../../static/state.mjs';
import {createRpc} from '../../static/rpc.mjs';
import {compactionThresholdPreview, createHarnessView, fromHarnessResponse,
  toHarnessSettings, toolsChanged, validateHarness} from '../../static/views/harness-settings.mjs';
import {Node,descendants} from './fake-dom.mjs';

const clone = value => JSON.parse(JSON.stringify(value));
test('document Python setting survives GUI edits and participates in restart comparison', () => {
  const response = clone(getResult);
  response.effective.tools.document_python = '/opt/documents/bin/python';
  const draft = fromHarnessResponse(response);
  draft.tools.preview_bytes = 2048;
  assert.equal(toHarnessSettings(draft).tools.document_python, '/opt/documents/bin/python');
  const saved = clone(response);
  saved.effective.tools.preview_bytes = 2048;
  assert.equal(toolsChanged(draft, saved), false);
  saved.effective.tools.document_python = '/opt/other/bin/python';
  assert.equal(toolsChanged(draft, saved), true);
});
const effective = {
  runtime: {context_budget_tokens: 65536, empty_reply_limit: 2, model_retry_limit: 3,
    approval_timeout_seconds: 600,
    compaction: {enabled: true, l1_enabled: true, l2_enabled: true, l1_keep_recent_messages: 10,
      l1_min_result_bytes: 4096, l1_preview_bytes: 1024, l1_head_ratio_pct: 70,
      l1_max_transforms: 20, l1_min_savings_bytes: 512}},
  prompts: {global: null, workspace: 'Workspace instructions'},
  tools: {executors: {runner: {program: '/usr/bin/runner', env_allowlist: ['HOME']}},
    timeout_ms: 20000, preview_bytes: 4096, max_output_bytes: 65536, max_file_bytes: 1048576},
};
const getResult = {source: 'settings', file: 'harness-settings.json', version: 1, revision: 7,
  effective: clone(effective), editable: ['runtime', 'prompts', 'tools'],
  apply: {runtime: 'next_step', prompts: 'next_step', tools: 'restart_required'},
  restart_required: ['tools'], read_only: {data_dir: '/var/lib/pa', workspace_dir: '/srv/ws',
    max_clients: 4, ingress: {name: 'loopback'}}, warnings: ['legacy_harness_budget']};

getResult.defaults = {
  runtime: {context_budget_tokens: 32768, empty_reply_limit: 3, model_retry_limit: 2,
    approval_timeout_seconds: 86400,
    compaction: {enabled: false, l1_enabled: true, l2_enabled: true,
      l1_keep_recent_messages: 8, l1_min_result_bytes: 2048, l1_preview_bytes: 2048,
      l1_head_ratio_pct: 75, l1_max_transforms: 64, l1_min_savings_bytes: 1024}},
  prompts: {global: null, workspace: null},
  tools: {executors: {}, timeout_ms: 30000, preview_bytes: 16384,
    max_output_bytes: 1048576, max_file_bytes: 8388608},
};
const integer = (min, max) => ({type: 'integer', min, max});
getResult.schema = {version: 1, fields: {
  'runtime.context_budget_tokens': {...integer(1, 16777216), nullable: true}, 'runtime.empty_reply_limit': {...integer(1, 100), unit: 'replies'},
  'runtime.model_retry_limit': integer(0, 10), 'runtime.approval_timeout_seconds': integer(1, 2592000),
  'runtime.compaction.l2_enabled': {type: 'boolean'},
  'runtime.compaction.l1_keep_recent_messages': integer(2, 64),
  'runtime.compaction.l1_min_result_bytes': integer(512, 16777216),
  'runtime.compaction.l1_preview_bytes': integer(256, 65536),
  'runtime.compaction.l1_head_ratio_pct': integer(50, 90),
  'runtime.compaction.l1_max_transforms': integer(1, 64),
  'runtime.compaction.l1_min_savings_bytes': integer(1, 1048576),
  'prompts.global': {type: ['string','null'], max_bytes: 131072, nullable: true},
  'prompts.workspace': {type: ['string','null'], max_bytes: 131072, nullable: true},
  'tools.timeout_ms': integer(1, 300000), 'tools.preview_bytes': integer(1, 16777216),
  'tools.max_output_bytes': integer(1, 16777216), 'tools.max_file_bytes': integer(1, 67108864),
  'tools.executors': {type: 'object', max_entries: 64},
  'tools.executors.*.env_allowlist': {type: 'array', max_items: 64},
}};
function fixture(t, handler = defaultHandler, {capabilities = [...HARNESS_CAPABILITIES], authenticated = true} = {}) {
  const nodes = new Map();
  const node = id => {
    if (!nodes.has(id)) {
      const created = new Node('div');
      Object.assign(created, {value: '', disabled: false, hidden: false, checked: false, open: false, style: {}});
      nodes.set(id, created);
    }
    return nodes.get(id);
  };
  const originalDocument = Object.getOwnPropertyDescriptor(globalThis, 'document');
  Object.defineProperty(globalThis, 'document', {configurable: true, value: {
    createElement: tag => new Node(tag), createTextNode: value => new Node('#text', String(value)),
    getElementById: id => node(id),
  }});
  t.after(() => {
    if (originalDocument) Object.defineProperty(globalThis, 'document', originalDocument);
    else delete globalThis.document;
  });
  const state = createState(); state.authenticated = authenticated;
  state.capabilities = new Set(capabilities);
  const calls = [], errors = [], dirty = [], busy = [];
  const rpc = {async call(method, params) { calls.push({method, params}); return handler(method, params, calls); }};
  const view = createHarnessView(state, {rpc,
    onError(error) { errors.push(error); },
    onStatus(text, kind) { node('settings-status').textContent = text; node('settings-status').className = 'status ' + (kind ?? ''); },
    onDirty(value) { dirty.push(value); }, onBusyChange() { busy.push(view?.isBusy?.() ?? null); },
  });
  return {state, view, calls, errors, dirty, busy, node, nodes};
}
function defaultHandler(method) {
  if (method === 'harness.settings.get') return clone(getResult);
  if (method === 'harness.settings.save') return {...clone(getResult), source: 'settings', saved: true, revision: 8};
  if (method === 'harness.settings.reset') return {...clone(getResult), source: 'config', restart_required: [], revision: 0};
  throw new Error('Unexpected RPC ' + method);
}

function policyResponse() {
  const response = clone(getResult);
  response.effective.runtime.context_policy = {scenario:'document', explain_read_scope:true, inspection_reasoning_bytes:null};
  Object.assign(response.schema.fields, {
    'runtime.context_policy.scenario': {type:'string',enum:['off','coding','document']},
    'runtime.context_policy.explain_read_scope': {type:'boolean'},
    'runtime.context_policy.inspection_reasoning_bytes': {...integer(1024,16777216),nullable:true},
  });
  return response;
}

test('Harness editing does not round-trip host-owned settings', async t => {
  assert.equal(Object.hasOwn(toHarnessSettings(fromHarnessResponse(getResult)).runtime, 'team_enabled_by_default'), false);
  const response = clone(getResult);
  response.effective.runtime.team_enabled_by_default = true;
  response.effective.runtime.ai_approval = true;
  response.effective.runtime.auto_approve = true;
  response.effective.runtime.approval_model = {provider_id: 'retired', model_id: 'retired'};
  response.schema.fields['runtime.team_enabled_by_default'] = {type: 'boolean'};
  const {view, node, calls} = fixture(t, (method, params) => {
    if (method === 'harness.settings.get') return clone(response);
    assert.equal(method, 'harness.settings.save');
    assert.equal(params.settings.runtime.empty_reply_limit, 3);
    assert.equal(Object.hasOwn(params.settings.runtime, 'team_enabled_by_default'), false);
    assert.equal(Object.hasOwn(params.settings.runtime, 'ai_approval'), false);
    assert.equal(Object.hasOwn(params.settings.runtime, 'auto_approve'), false);
    assert.equal(Object.hasOwn(params.settings.runtime, 'approval_model'), false);
    return {...clone(response), saved: true, revision: 8};
  }, {capabilities: [...HARNESS_CAPABILITIES, 'team.mode.set']});
  await view.load();
  assert.equal(Object.hasOwn(view.draft().runtime, 'team_enabled_by_default'), false);
  assert.equal(Object.hasOwn(view.draft().runtime, 'ai_approval'), false);
  const steps = node('settings-runtime-empty-reply-limit');
  steps.value = '3';
  steps.oninput();
  await view.save();
  assert.deepEqual(calls.map(call => call.method), ['harness.settings.get', 'harness.settings.save']);
});

test('tool failure help threshold follows schema and stays absent for older Core', () => {
  const old = fromHarnessResponse(clone(getResult));
  assert.equal(Object.hasOwn(toHarnessSettings(old).runtime, 'tool_failure_help_threshold'), false);
  const response = clone(getResult);
  response.effective.runtime.tool_failure_help_threshold = 5;
  response.schema.fields['runtime.tool_failure_help_threshold'] = integer(1,100);
  const draft = fromHarnessResponse(response);
  assert.equal(draft.runtime.tool_failure_help_threshold, '5');
  draft.runtime.tool_failure_help_threshold = '2';
  assert.deepEqual(validateHarness(draft, {schema:response.schema}), []);
  assert.equal(toHarnessSettings(draft).runtime.tool_failure_help_threshold, 2);
  for (const value of ['0','101','1.5','']) {
    draft.runtime.tool_failure_help_threshold = value;
    assert.ok(validateHarness(draft, {schema:response.schema}).length);
  }
});

test('context policy settings round trip and reject invalid thresholds and scenarios', () => {
  const response = policyResponse(), draft = fromHarnessResponse(response);
  assert.equal(draft.runtime.context_policy.supported, true);
  assert.equal(draft.runtime.context_policy.inspection_reasoning_bytes, '');
  assert.deepEqual(toHarnessSettings(draft).runtime.context_policy, response.effective.runtime.context_policy);
  draft.runtime.context_policy.scenario = 'coding';
  draft.runtime.context_policy.inspection_reasoning_bytes = '1024';
  assert.deepEqual(validateHarness(draft, {schema:response.schema}), []);
  assert.equal(toHarnessSettings(draft).runtime.context_policy.inspection_reasoning_bytes, 1024);
  for (const threshold of ['0','1023','1.5','16777217','NaN']) {
    draft.runtime.context_policy.inspection_reasoning_bytes = threshold;
    assert.ok(validateHarness(draft, {schema:response.schema}).length);
  }
  draft.runtime.context_policy.inspection_reasoning_bytes = '';
  draft.runtime.context_policy.scenario = 'unknown';
  assert.ok(validateHarness(draft, {schema:response.schema}).length);
});

test('old Core does not gain context policy fields and incomplete schema preserves values', () => {
  const draft = fromHarnessResponse(clone(getResult));
  assert.equal(draft.runtime.context_policy.supported, false);
  assert.equal(Object.hasOwn(toHarnessSettings(draft).runtime, 'context_policy'), false);
  const response = policyResponse();
  delete response.schema.fields['runtime.context_policy.scenario'];
  const partial = fromHarnessResponse(response);
  assert.equal(partial.runtime.context_policy.supported, false);
  assert.deepEqual(toHarnessSettings(partial).runtime.context_policy, response.effective.runtime.context_policy);
});

test('harness capabilities are all required', () => {
  assert.equal(harnessSupported({authenticated: true, capabilities: new Set(HARNESS_CAPABILITIES)}), true);
  for (const cap of HARNESS_CAPABILITIES) {
    const caps = HARNESS_CAPABILITIES.filter(item => item !== cap);
    assert.equal(harnessSupported({authenticated: true, capabilities: new Set(caps)}), false);
  }
  assert.equal(harnessSupported({authenticated: false, capabilities: new Set(HARNESS_CAPABILITIES)}), false);
});
test('response projection preserves runtime, prompt null/empty/custom and tools', () => {
  const draft = fromHarnessResponse(clone(getResult));
  assert.equal(draft.runtime.empty_reply_limit, '2');
  assert.equal(draft.runtime.compaction.l1_preview_bytes, '1024');
  assert.equal(draft.runtime.compaction.l2_enabled, true);
  assert.deepEqual(draft.prompts.global, {mode: 'inherit', text: ''});
  assert.deepEqual(draft.prompts.workspace, {mode: 'custom', text: 'Workspace instructions'});
  assert.equal(draft.tools.executors[0].name, 'runner');
  assert.equal(draft.tools.executors[0].envText, 'HOME');
  const empty = clone(getResult); empty.effective.prompts.global = ''; empty.effective.prompts.workspace = null;
  const other = fromHarnessResponse(empty);
  assert.deepEqual(other.prompts.global, {mode: 'empty', text: ''});
  assert.deepEqual(other.prompts.workspace, {mode: 'inherit', text: ''});
});
test('nullable context budget follows the model or saves an explicit numeric cap', () => {
  const automatic = clone(getResult);
  automatic.effective.runtime.context_budget_tokens = null;
  automatic.defaults.runtime.context_budget_tokens = null;
  const draft = fromHarnessResponse(automatic);
  assert.equal(draft.runtime.context_budget_tokens, '');
  assert.deepEqual(validateHarness(draft, {schema: automatic.schema}), []);
  assert.equal(toHarnessSettings(draft).runtime.context_budget_tokens, null);
  assert.notEqual(toHarnessSettings(draft).runtime.context_budget_tokens, 0);

  const missing = clone(automatic);
  delete missing.effective.runtime.context_budget_tokens;
  assert.equal(fromHarnessResponse(missing).runtime.context_budget_tokens, '');

  const manual = fromHarnessResponse(clone(getResult));
  assert.equal(manual.runtime.context_budget_tokens, '65536');
  assert.deepEqual(validateHarness(manual, {schema: getResult.schema}), []);
  assert.equal(toHarnessSettings(manual).runtime.context_budget_tokens, 65536);
  manual.runtime.context_budget_tokens = '';
  assert.equal(toHarnessSettings(manual).runtime.context_budget_tokens, null);
  for (const value of ['0', '16777217', '1.5', 'NaN']) {
    manual.runtime.context_budget_tokens = value;
    assert.ok(validateHarness(manual, {schema: getResult.schema})
      .some(error => error.includes('上下文词元预算')), value);
  }

  const requiredSchema = clone(getResult.schema);
  requiredSchema.fields['runtime.context_budget_tokens'].nullable = false;
  manual.runtime.context_budget_tokens = '';
  assert.ok(validateHarness(manual, {schema: requiredSchema})
    .some(error => error.includes('上下文词元预算')));
});

test('save payload has contract fields and prompt semantics', () => {
  const draft = fromHarnessResponse(clone(getResult));
  draft.prompts.global = {mode: 'empty', text: 'ignored'};
  draft.prompts.workspace = {mode: 'custom', text: 'ws'};
  const settings = toHarnessSettings(draft);
  assert.deepEqual(Object.keys(settings), ['runtime', 'prompts', 'tools']);
  assert.equal(settings.prompts.global, '');
  assert.equal(settings.prompts.workspace, 'ws');
  assert.equal(settings.runtime.approval_timeout_seconds, 600);
  assert.equal(Object.hasOwn(settings.runtime, 'auto_approve'), false);
  assert.equal(Object.hasOwn(settings.runtime, 'approval_model'), false);
  assert.equal(settings.runtime.compaction.l1_keep_recent_messages, 10);
  assert.equal(settings.runtime.compaction.l2_enabled, true);
  assert.deepEqual(settings.tools.executors.runner, {program: '/usr/bin/runner', env_allowlist: ['HOME']});
  assert.equal(Object.hasOwn(settings, 'provider'), false);
});
test('local validation rejects bounds, prompt size and malformed tools', () => {
  const draft = fromHarnessResponse(clone(getResult));
  assert.deepEqual(validateHarness(draft, {schema: getResult.schema}), []);
  draft.runtime.empty_reply_limit = '0';
  draft.prompts.global = {mode: 'custom', text: 'x'.repeat(128 * 1024 + 1)};
  draft.tools.preview_bytes = '999999';
  draft.tools.max_output_bytes = '100';
  draft.tools.executors[0].program = 'relative/path';
  draft.tools.executors[0].envText = 'BAD-NAME';
  const errors = validateHarness(draft, {schema: getResult.schema}).join(' ');
  for (const fragment of ['空回复上限（含首次）', '全局提示', '工具结果预览大小', '绝对路径', '环境变量']) {
    assert.ok(errors.includes(fragment), errors);
  }
});
test('prompt schema without max_bytes fails closed instead of using a local limit', () => {
  const response = clone(getResult);
  delete response.schema.fields['prompts.global'].max_bytes;
  const draft = fromHarnessResponse(response);
  const errors = validateHarness(draft, {schema: response.schema}).join(' ');
  assert.match(errors, /prompts\.global\.max_bytes/);
});
test('toolsChanged compares normalized executors, env lists and limits', () => {
  const draft = fromHarnessResponse(clone(getResult));
  const response = clone(getResult);
  assert.equal(toolsChanged(draft, response), false);
  draft.tools.executors[0].envText = 'PATH, HOME';
  assert.equal(toolsChanged(draft, response), true);
  draft.tools.executors[0].envText = 'HOME';
  assert.equal(toolsChanged(draft, response), false);
  draft.tools.timeout_ms = '30000';
  assert.equal(toolsChanged(draft, response), true);
  draft.tools.timeout_ms = '20000';
  assert.equal(toolsChanged(draft, response), false);
  draft.tools.executors.push({key: 'x', name: 'second', program: '/usr/bin/second', envText: ''});
  assert.equal(toolsChanged(draft, response), true);
});
test('tools save requires explicit confirmation and cancel keeps the draft', async t => {
  const original = Object.getOwnPropertyDescriptor(globalThis, 'confirm');
  let answer = false, asks = 0;
  Object.defineProperty(globalThis, 'confirm', {configurable: true, value: () => { asks++; return answer; }});
  t.after(() => {
    if (original) Object.defineProperty(globalThis, 'confirm', original);
    else delete globalThis.confirm;
  });
  const f = fixture(t);
  await f.view.load();
  const executor = f.view.draft().tools.executors[0];
  executor.program = '/usr/bin/changed';
  f.node('settings-tools-timeout-ms').value = '23000';
  f.node('settings-tools-timeout-ms').oninput();
  assert.equal(toolsChanged(f.view.draft(), f.view.response()), true);
  await f.view.save();
  assert.equal(f.calls.filter(call => call.method === 'harness.settings.save').length, 0);
  assert.equal(asks, 1);
  assert.match(f.node('settings-status').textContent, /已取消保存/);
  assert.equal(f.view.draft().tools.executors[0].program, '/usr/bin/changed');
  assert.equal(f.view.isDirty(), true);
  answer = true;
  await f.view.save();
  const saves = f.calls.filter(call => call.method === 'harness.settings.save');
  assert.equal(saves.length, 1);
  assert.equal(asks, 2);
  assert.equal(saves[0].params.settings.tools.executors.runner.program, '/usr/bin/changed');
  assert.equal(saves[0].params.settings.tools.timeout_ms, 23000);
});
test('unchanged tools save without a confirmation prompt', async t => {
  const original = Object.getOwnPropertyDescriptor(globalThis, 'confirm');
  let asks = 0;
  Object.defineProperty(globalThis, 'confirm', {configurable: true, value: () => { asks++; return true; }});
  t.after(() => {
    if (original) Object.defineProperty(globalThis, 'confirm', original);
    else delete globalThis.confirm;
  });
  const f = fixture(t);
  await f.view.load();
  await f.view.save();
  assert.equal(asks, 0);
  assert.equal(f.calls.filter(call => call.method === 'harness.settings.save').length, 1);
});
test('view loads, renders fields, save payload and restart hint', async t => {
  const f = fixture(t);
  await f.view.load();
  assert.equal(f.calls[0].method, 'harness.settings.get');
  assert.deepEqual(f.calls[0].params, {});
  assert.equal(f.view.isLoaded(), true);
  assert.equal(f.view.isDirty(), false);
  assert.equal(f.node('settings-status').textContent, '', 'successful load should not inflate the footer');
  assert.equal(f.node('settings-runtime-empty-reply-limit').value, '2');
  assert.equal(f.node('settings-runtime-empty-reply-limit').title, '允许范围：1–100 次');
  const capabilities = f.node('settings-system-capabilities');
  assert.deepEqual(capabilities.children.map(row => row.children.map(cell => cell.textContent)), [
    ['读取设置','harness.settings.get'], ['保存设置','harness.settings.save'], ['恢复启动配置','harness.settings.reset'],
  ]);
  assert.deepEqual(f.node('settings-system-apply').children.map(row => row.children.map(cell => cell.textContent)), [
    ['运行参数','—','下一步生效'], ['系统提示','—','下一步生效'], ['工具','—','待重启'],
  ]);
  assert.equal(f.node('settings-compaction-l2-enabled').checked, true);
  assert.equal(f.node('settings-prompt-global-mode').value, 'inherit');
  assert.equal(f.node('settings-prompt-workspace-mode').value, 'custom');
  assert.equal(f.node('settings-prompt-workspace').value, 'Workspace instructions');
  assert.equal(f.node('settings-prompt-global').disabled, true);
  assert.equal(f.node('settings-system-source').textContent, '本地设置文件');
  assert.equal(f.node('settings-system-revision').textContent, '7');
  assert.equal(f.node('settings-system-data-dir').textContent, '/var/lib/pa');
  assert.equal(f.node('settings-system-ingress').textContent, 'loopback');
  assert.equal(f.node('settings-system-restart').textContent, '工具');
  assert.equal(f.node('settings-tools-restart-note').hidden, true);
  assert.equal(f.node('settings-restart-banner').hidden, false);
  assert.match(f.node('settings-restart-banner').textContent, /重启应用后生效/);
  assert.doesNotMatch(f.node('settings-restart-banner').textContent, /Core/);
  f.view.toggleRuntimeEditing();
  f.node('settings-runtime-empty-reply-limit').value = '3';
  f.node('settings-runtime-empty-reply-limit').oninput();
  assert.equal(f.view.isDirty(), true);
  assert.equal(f.dirty.at(-1), true);
  await f.view.save();
  const saved = f.calls[1];
  assert.equal(saved.method, 'harness.settings.save');
  assert.equal(saved.params.expected_revision, 7);
  assert.equal(saved.params.settings.runtime.empty_reply_limit, 3);
  assert.equal(saved.params.settings.prompts.global, null);
  assert.equal(saved.params.settings.prompts.workspace, 'Workspace instructions');
  assert.equal(f.view.isDirty(), false);
  assert.equal(f.node('settings-system-revision').textContent, '8');
  assert.match(f.node('settings-status').textContent, /设置已保存/);
  assert.doesNotMatch(f.node('settings-status').textContent, /Core|Harness/);
  await f.view.save();
  assert.equal(f.calls[2].params.expected_revision, 8);
});
test('the system panel omits the warnings section when no settings need attention', async t => {
  const f = fixture(t, () => ({...clone(getResult), warnings: []}));
  await f.view.load();
  assert.equal(f.node('settings-system-alerts').hidden, true);
  assert.equal(f.node('settings-system-warnings').children.length, 0);
});
test('system warning reports a startup fallback without claiming file corruption', async t => {
  const f = fixture(t, () => ({...clone(getResult), source: 'config', warnings: ['settings_file_invalid']}));
  await f.view.load();
  const [warning] = f.node('settings-system-warnings').children;
  assert.equal(f.node('settings-system-alerts').hidden, false);
  assert.equal(warning.dataset.code, 'settings_file_invalid');
  assert.equal(warning.textContent, '启动时未能加载保存的设置，已回退到启动配置；原文件已保留，下次保存会覆盖。');
});
test('invalid draft does not save and reports field errors', async t => {
  const f = fixture(t);
  await f.view.load();
  f.view.draft().tools.preview_bytes = '99999999';
  f.view.draft().tools.max_output_bytes = '100';
  await f.view.save();
  assert.equal(f.calls.length, 1);
  assert.match(f.node('settings-status').textContent, /本地校验未通过/);
  assert.equal(f.node('settings-status').className.includes('is-error'), true);
});
test('save failure is shown without automatic retry', async t => {
  const f = fixture(t, (method) => {
    if (method === 'harness.settings.get') return clone(getResult);
    throw new Error('harness.settings.save failed safely');
  });
  await f.view.load();
  await f.view.save();
  assert.equal(f.errors.length, 1);
  assert.match(String(f.errors[0].message), /failed safely/);
});
test('revision conflict is reported, keeps the draft and never retries', async t => {
  let conflict = {code: -32020, data: {code: 'settings_revision_mismatch', current_revision: 9}};
  const f = fixture(t, (method) => {
    if (method === 'harness.settings.get') return clone(getResult);
    const error = new Error('harness settings revision mismatch');
    Object.assign(error, conflict);
    throw error;
  });
  await f.view.load();
  f.view.toggleRuntimeEditing();
  f.node('settings-runtime-empty-reply-limit').value = '99';
  f.node('settings-runtime-empty-reply-limit').oninput();
  await f.view.save();
  assert.equal(f.calls.filter(call => call.method === 'harness.settings.save').length, 1);
  assert.equal(f.errors.length, 0);
  assert.match(f.node('settings-status').textContent, /设置已在其他窗口更新，请重新读取后再保存/);
  assert.equal(f.node('settings-status').className.includes('is-error'), true);
  assert.equal(f.view.draft().runtime.empty_reply_limit, '99');
  assert.equal(f.view.isDirty(), true);
  conflict = {data: {code: 'settings_revision_mismatch', current_revision: 9}};
  await f.view.save();
  assert.equal(f.calls.filter(call => call.method === 'harness.settings.save').length, 2);
  assert.match(f.node('settings-status').textContent, /设置已在其他窗口更新/);
  assert.equal(f.view.isDirty(), true);
});
test('different startup values and pending restarts are independent per section', async t => {
  const f = fixture(t, () => ({
    ...clone(getResult), overridden: ['runtime','tools'], restart_required: [],
  }));
  await f.view.load();
  const rows = f.node('settings-system-apply').children;
  assert.deepEqual(rows.map(row => row.children.map(cell => cell.textContent)), [
    ['运行参数','已覆盖','下一步生效'], ['系统提示','一致','下一步生效'], ['工具','已覆盖','重启后生效'],
  ]);
  assert.ok(rows.every(row => row.children[2].className !== 'is-pending'));
});

test('save response restart note is cleared by a later get without changes', async t => {
  let getRestart = [];
  const f = fixture(t, (method) => {
    if (method === 'harness.settings.get') return {...clone(getResult), restart_required: getRestart};
    if (method === 'harness.settings.save') return {...clone(getResult), saved: true, restart_required: ['tools']};
    throw new Error('Unexpected RPC ' + method);
  });
  await f.view.load();
  assert.equal(f.node('settings-tools-restart-note').hidden, true);
  assert.equal(f.node('settings-restart-banner').hidden, true);
  await f.view.save();
  assert.equal(f.node('settings-tools-restart-note').hidden, true);
  assert.equal(f.node('settings-restart-banner').hidden, false);
  assert.match(f.node('settings-restart-banner').textContent, /重启应用后生效/);
  getRestart = [];
  await f.view.load();
  assert.equal(f.node('settings-tools-restart-note').hidden, true);
  assert.equal(f.node('settings-restart-banner').hidden, true);
  assert.equal(f.node('settings-system-restart').textContent, '无');
});
test('rpc preserves JSON-RPC code and data for conflict classification', async () => {
  const rpc = createRpc(async () => ({ok: true, json: async () => ({jsonrpc: '2.0', id: 1,
    error: {code: -32020, message: 'harness settings revision mismatch',
      data: {code: 'settings_revision_mismatch', current_revision: 4}}})}));
  await assert.rejects(() => rpc.call('harness.settings.save', {}),
    error => error.code === -32020 && error.data?.code === 'settings_revision_mismatch');
});
test('reset restores startup source and clears restart hint', async t => {
  const f = fixture(t);
  await f.view.load();
  f.view.toggleRuntimeEditing();
  await f.view.reset();
  assert.equal(f.calls[1].method, 'harness.settings.reset');
  assert.deepEqual(f.calls[1].params, {expected_revision: 7});
  assert.equal(f.view.response().source, 'config');
  assert.equal(f.node('settings-system-restart').textContent, '无');
  assert.equal(f.node('settings-system-revision').textContent, '0');
  assert.equal(f.node('settings-tools-restart-note').hidden, true);
  assert.equal(f.node('settings-restart-banner').hidden, true);
  assert.match(f.node('settings-status').textContent, /已恢复/);
});
test('reset requires runtime unlock and refuses locked whole-file reset without RPC', async t => {
  const f = fixture(t);
  await f.view.load();
  assert.equal(f.view.isRuntimeUnlocked(), false);
  await f.view.reset();
  assert.deepEqual(f.calls.map(call => call.method), ['harness.settings.get']);
  assert.match(f.node('settings-status').textContent, /解锁编辑/);
  assert.equal(f.node('settings-status').className, 'status is-error');
});
test('save and reset fail closed without RPC when server revision is missing or invalid', async t => {
  for (const badRevision of [undefined, null, -1, '7']) {
    const f = fixture(t, method => {
      if (method === 'harness.settings.get') {
        const copy = clone(getResult);
        if (badRevision === undefined) delete copy.revision;
        else copy.revision = badRevision;
        return copy;
      }
      throw new Error('unexpected mutation ' + method);
    });
    await f.view.load();
    f.view.toggleRuntimeEditing();
    await f.view.save();
    assert.match(f.node('settings-status').textContent, /版本不可用/);
    assert.equal(f.node('settings-status').className, 'status is-error');
    await f.view.reset();
    assert.match(f.node('settings-status').textContent, /版本不可用/);
    assert.deepEqual(f.calls.map(call => call.method), ['harness.settings.get']);
  }
});
test('partial capabilities never call RPC and clear loading state', async t => {
  const f = fixture(t, defaultHandler, {capabilities: HARNESS_CAPABILITIES.slice(0, 2)});
  assert.equal(harnessSupported(f.state), false);
  await f.view.load();
  await f.view.save();
  await f.view.reset();
  assert.equal(f.calls.length, 0);
  assert.equal(f.view.isLoaded(), false);
});
test('clear discards a loaded draft and increments guard', async t => {
  const f = fixture(t);
  await f.view.load();
  f.view.clear();
  assert.equal(f.view.isLoaded(), false);
  assert.equal(f.view.draft(), null);
  assert.equal(f.view.isDirty(), false);
});

test('independent L2 toggle defaults true, accepts false and is sent in save payload', async t => {
  const missing = clone(getResult);
  delete missing.effective.runtime.compaction.l2_enabled;
  delete missing.schema.fields['runtime.compaction.l2_enabled'];
  const defaulted = fromHarnessResponse(missing);
  assert.equal(defaulted.runtime.compaction.l2_enabled, true);
  assert.equal(defaulted.runtime.compaction.l2_enabled_supported, false);
  assert.equal(Object.hasOwn(toHarnessSettings(defaulted).runtime.compaction, 'l2_enabled'), false,
    'old Core must not receive an unknown field');
  const advertised = clone(missing);
  advertised.schema = {fields: {'runtime.compaction.l2_enabled': {type: 'boolean'}}};
  const advertisedDraft = fromHarnessResponse(advertised);
  assert.equal(advertisedDraft.runtime.compaction.l2_enabled, true);
  assert.equal(advertisedDraft.runtime.compaction.l2_enabled_supported, true);
  assert.equal(toHarnessSettings(advertisedDraft).runtime.compaction.l2_enabled, true);

  const off = clone(getResult);
  off.effective.runtime.compaction.l2_enabled = false;
  const disabled = fromHarnessResponse(off);
  assert.equal(disabled.runtime.compaction.l2_enabled, false);
  assert.equal(disabled.runtime.compaction.l2_enabled_supported, true);
  assert.equal(toHarnessSettings(disabled).runtime.compaction.l2_enabled, false);

  const f = fixture(t);
  await f.view.load();
  assert.equal(f.node('settings-compaction-l2-enabled').checked, true);
  assert.equal(f.node('settings-compaction-l2-enabled').disabled, true);
  f.view.toggleRuntimeEditing();
  assert.equal(f.node('settings-compaction-l2-enabled').disabled, false);
  f.node('settings-compaction-l2-enabled').checked = false;
  f.node('settings-compaction-l2-enabled').onchange();
  assert.equal(f.view.draft().runtime.compaction.l2_enabled, false);
  assert.equal(f.view.isDirty(), true);
  await f.view.save();
  const saved = f.calls.find(call => call.method === 'harness.settings.save');
  assert.equal(saved.params.settings.runtime.compaction.l2_enabled, false);
});

test('settings center markup has labels for every harness control and no password field', () => {
  const html = readFileSync(new URL('../../static/index.html', import.meta.url), 'utf8');
  const start=html.indexOf('<dialog id="settings-dialog"');
  const dialog=html.slice(start,html.indexOf('</dialog>',start)+9);
  assert.equal(/type="password"/.test(dialog), false);
  assert.equal(/api_key/i.test(dialog.slice(dialog.indexOf('settings-panel-runtime'))), false);
  const ids = [...dialog.matchAll(/<(?:input|select|textarea)[^>]*id="([^"]+)"/g)].map(match => match[1]);
  assert.ok(ids.length > 20);
  for (const id of ids) {
    const escaped = id.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
    assert.match(dialog, new RegExp('for="' + escaped + '"'), 'missing label for ' + id);
  }
  const foot = dialog.slice(dialog.indexOf('<footer class="settings-foot">'));
  assert.ok(foot.includes('id="settings-restart-banner"'), 'restart notice lives in footer feedback area');
  assert.ok(foot.includes('id="settings-dirty"'), 'dirty notice lives in footer feedback area');
  assert.equal(dialog.includes('id="settings-tools-restart-note"'), false, 'duplicate tools restart banner removed');
  assert.match(dialog, /id="settings-runtime-context-budget"[^>]*placeholder="跟随当前模型"/);
  assert.match(dialog, /留空跟随模型窗口；填写时取与窗口的较小值。/);
});

test('prompt help explains choices without changing wire values', () => {
  const html = readFileSync(new URL('../../static/index.html', import.meta.url), 'utf8');
  const panel = html.match(/<section id="settings-panel-prompts"[\s\S]*?<\/section>/)[0];
  const help = panel.match(/<div id="settings-prompt-help"[\s\S]*?<\/div>/)[0];
  assert.match(panel, /<button id="settings-prompt-help-trigger"[^>]*aria-controls="settings-prompt-help"[^>]*aria-expanded="false"/);
  assert.match(help, /<ul class="settings-prompt-help">/);
  assert.match(help, /^<div id="settings-prompt-help" class="field-help-panel" role="note" hidden>/);
  assert.doesNotMatch(help, /null|TOML|显式空串|空覆盖/);
  assert.match(help, /全局使用内置提示；工作区跟随全局提示/);
  assert.match(help, /替换默认提示，而不是追加/);
  assert.match(help, /工具规则和安全限制仍然生效/);
  for (const [level, defaultLabel] of [['global', '使用内置提示（默认）'], ['workspace', '跟随全局提示（默认）']]) {
    const select = panel.match(new RegExp('<select id="settings-prompt-' + level + '-mode"[^>]*>[\\s\\S]*?<\\/select>'))[0];
    assert.match(select, /aria-describedby="settings-prompt-help"/);
    assert.deepEqual([...select.matchAll(/<option value="([^"]+)">([^<]+)<\/option>/g)].map(match => match.slice(1)),
      [['inherit', defaultLabel], ['empty', '留空（不使用提示词前缀）'], ['custom', '自定义文本']]);
  }
  const advanced = panel.match(/<details id="settings-prompt-save-help"[^>]*>[\s\S]*?<\/details>/)[0];
  assert.doesNotMatch(advanced.slice(0, advanced.indexOf('>')), /\bopen\b/);
  assert.match(advanced, /不会重新读取 TOML/);
  assert.match(advanced, /也会重置其他运行设置/);
});

test('default prompt actions remain draft-only and save null rather than an empty string', async t => {
  const f = fixture(t, (method, params) => {
    const result = defaultHandler(method, params);
    if (method === 'harness.settings.get') result.effective.prompts = {global: 'Custom prompt', workspace: ''};
    return result;
  });
  await f.view.load();
  f.node('settings-prompt-global-builtin').onclick();
  assert.match(f.node('settings-status').textContent, /全局使用内置提示.*保存更改/);
  f.node('settings-prompt-workspace-builtin').onclick();
  assert.match(f.node('settings-status').textContent, /工作区跟随全局提示.*保存更改/);
  assert.equal(f.view.isDirty(), true);
  assert.equal(f.calls.length, 1, 'choosing defaults must not write settings');
  for (const level of ['global', 'workspace']) {
    assert.equal(f.node('settings-prompt-' + level + '-mode').value, 'inherit');
    assert.equal(f.node('settings-prompt-' + level).disabled, true);
    assert.equal(toHarnessSettings(f.view.draft()).prompts[level], null);
  }
  await f.view.save();
  assert.deepEqual(f.calls.find(call => call.method === 'harness.settings.save').params.settings.prompts,
    {global: null, workspace: null});
});


test('detected executors are read-only, capability-gated and never mutate explicit settings', async t => {
  const capabilities = [...HARNESS_CAPABILITIES, 'tool.executors.discover'];
  const f = fixture(t, (method) => {
    if (method === 'harness.settings.get') return clone(getResult);
    if (method === 'tool.executors.discover') return {executors: [
      {name: 'sh', program: '/bin/sh', source: 'detected'},
      {name: 'runner', program: '/usr/bin/runner', source: 'explicit'},
    ]};
    throw new Error('unexpected ' + method);
  }, {capabilities});
  await f.view.load();
  const before = JSON.stringify(f.view.draft());
  await f.view.refreshDetectedExecutors();
  assert.equal(f.calls.at(-1).method, 'tool.executors.discover');
  assert.deepEqual(f.calls.at(-1).params, {});
  assert.equal(f.node('settings-detected-executors').hidden, false);
  const rows = descendants(f.node('settings-detected-executors-list')).filter(node => node.className === 'settings-detected-item');
  assert.equal(rows.length, 2);
  assert.match(rows.map(node => node.textContent).join(' '), /sh.*\/bin\/sh.*运行时检测/);
  assert.match(rows.map(node => node.textContent).join(' '), /runner.*\/usr\/bin\/runner.*显式配置/);
  assert.equal(JSON.stringify(f.view.draft()), before, 'discovery must not mutate the explicit draft');

  const old = fixture(t);
  await old.view.load();
  await old.view.refreshDetectedExecutors();
  assert.equal(old.node('settings-detected-executors').hidden, true);
  assert.equal(old.calls.filter(call => call.method === 'tool.executors.discover').length, 0);
});

test('Windows Python discovery gives optional guidance and clears it when refreshed', async t => {
  let result = {executors: [], python_status: 'missing'};
  const f = fixture(t, method => {
    if (method === 'harness.settings.get') return clone(getResult);
    if (method === 'tool.executors.discover') return result;
    throw new Error('unexpected ' + method);
  }, {capabilities: [...HARNESS_CAPABILITIES, 'tool.executors.discover']});
  await f.view.load();
  const before = clone(f.view.draft());
  const note = f.node('settings-detected-executors-status');
  await f.view.refreshDetectedExecutors();
  assert.match(note.textContent, /如需使用.*python\.org.*PATH.*重启 PA/);
  result.python_status = 'launcher_only';
  await f.view.refreshDetectedExecutors();
  assert.match(note.textContent, /py 启动器.*配置 python3 执行路径/);
  result = {executors: [{name: 'python3', program: 'C:/Python/python.exe', source: 'explicit'}],
    python_status: 'path_missing'};
  for (const source of ['explicit', 'detected']) {
    result.executors[0].source = source;
    await f.view.refreshDetectedExecutors();
    assert.match(note.textContent, /路径已不可用.*检查执行路径/);
    assert.doesNotMatch(note.textContent, /安装/);
  }
  for (const status of ['configured', 'detected', undefined]) {
    result.python_status = status;
    await f.view.refreshDetectedExecutors();
    assert.doesNotMatch(note.textContent, /安装|启动器|重启/);
    assert.match(note.textContent, /未运行程序/);
  }
  assert.deepEqual(clone(f.view.draft()), before);
});

test('host Python guidance stays out of SSH workspaces, including while loading', async t => {
  const f = fixture(t, method => {
    assert.equal(method, 'tool.executors.discover');
    return {executors: [], python_status: 'missing'};
  }, {capabilities: [...HARNESS_CAPABILITIES, 'tool.executors.discover']});
  f.state.workbench = true;
  f.state.workspaceId = 'selected';
  const note = f.node('settings-detected-executors-status');
  for (const lifecycle of [null, {location: 'remote'}]) {
    f.state.workspaceLifecycle = lifecycle;
    await f.view.refreshDetectedExecutors();
    assert.match(note.textContent, /PA 主机.*SSH 工作区使用远端环境/);
    assert.doesNotMatch(note.textContent, /安装/);
  }
  f.state.workspaceLifecycle = {location: 'local'};
  await f.view.refreshDetectedExecutors();
  assert.match(note.textContent, /python\.org/);
});

test('executor cards default collapsed and a new executor auto-expands', async t => {
  const f = fixture(t);
  await f.view.load();
  const nodes = () => descendants(f.node('settings-tools-executors'));
  const executor = f.view.draft().tools.executors[0];
  const body = () => nodes().find(node => node.id === 'settings-executor-body-' + executor.key);
  assert.equal(body().hidden, true);
  const toggle = () => nodes().find(node => node.id === 'settings-executor-' + executor.key + '-toggle');
  assert.equal(toggle().getAttribute('aria-expanded'), 'false');
  toggle().onclick();
  assert.equal(body().hidden, false);
  assert.equal(toggle().getAttribute('aria-expanded'), 'true');
  f.node('settings-add-executor').onclick();
  const added = f.view.draft().tools.executors.at(-1);
  assert.equal(nodes().find(node => node.id === 'settings-executor-body-' + added.key).hidden, false);
  assert.equal(nodes().find(node => node.id === 'settings-executor-' + added.key + '-toggle').getAttribute('aria-expanded'), 'true');
});

test('new executor is built from tool.executors.discover, preferring python3', async t => {
  const capabilities = [...HARNESS_CAPABILITIES, 'tool.executors.discover'];
  const f = fixture(t, (method) => {
    if (method === 'harness.settings.get') return clone(getResult);
    if (method === 'tool.executors.discover') return {executors: [
      {name: 'sh', program: '/bin/sh', source: 'detected'},
      {name: 'python3', program: '/opt/python3', source: 'detected'},
    ]};
    throw new Error('unexpected ' + method);
  }, {capabilities});
  await f.view.load();
  f.node('settings-add-executor').onclick();
  await new Promise(setImmediate);
  const draft = f.view.draft();
  const executor = draft.tools.executors.at(-1);
  assert.equal(executor.name, 'python3');
  assert.equal(executor.program, '/opt/python3');
  assert.equal(executor.envText, '');
  f.node('settings-add-executor').onclick();
  await new Promise(setImmediate);
  assert.equal(draft.tools.executors.at(-1).name, 'python3-2');
  assert.equal(draft.tools.executors.at(-1).program, '/opt/python3');
});

test('new executor with no discovered item opens an empty form and does not hardcode Python', async t => {
  const capabilities = [...HARNESS_CAPABILITIES, 'tool.executors.discover'];
  const f = fixture(t, (method) => {
    if (method === 'harness.settings.get') return clone(getResult);
    if (method === 'tool.executors.discover') return {executors: []};
    throw new Error('unexpected ' + method);
  }, {capabilities});
  await f.view.load();
  f.node('settings-add-executor').onclick();
  await new Promise(setImmediate);
  const executor = f.view.draft().tools.executors.at(-1);
  assert.equal(executor.name, '');
  assert.equal(executor.program, '');
  assert.equal(executor.envText, '');
});

test('harness defaults fill only missing fields and schema bounds can widen', async t => {
  const missing = clone(getResult);
  delete missing.effective.runtime.empty_reply_limit;
  delete missing.effective.tools.timeout_ms;
  const draft = fromHarnessResponse(missing);
  assert.equal(draft.runtime.empty_reply_limit, String(getResult.defaults.runtime.empty_reply_limit));
  assert.equal(draft.tools.timeout_ms, String(getResult.defaults.tools.timeout_ms));

  const wide = clone(getResult.schema);
  wide.fields['runtime.empty_reply_limit'].max = 200;
  const changed = clone(draft);
  changed.runtime.empty_reply_limit = '150';
  assert.ok(validateHarness(changed, {schema: getResult.schema}).some(error => error.includes('空回复上限（含首次）')));
  assert.deepEqual(validateHarness(changed, {schema: wide}), []);

  const f = fixture(t, (method) => {
    if (method === 'harness.settings.get') { const copy = clone(getResult); delete copy.schema; return copy; }
    throw new Error('unexpected ' + method);
  });
  await f.view.load();
  await f.view.save();
  assert.match(f.node('settings-status').textContent, /未提供设置校验规则/);
  assert.equal(f.calls.some(call => call.method === 'harness.settings.save'), false);
});

const tick = () => new Promise(resolve => setTimeout(resolve, 0));
const skillSnapshot = {
  source: 'live_catalog',
  catalog: {selection: null, disabled: ['user:old'], diagnostics: [], entries: [
    {id: 'project:demo', source: 'project', name: 'demo', description: 'Project demo', bytes: 96},
    {id: 'user:helper', source: 'user', name: 'helper', description: 'User helper', bytes: 64},
  ]},
  selected_id: null,
  sources: [
    {source: 'user', label: 'user', path: '/home/dev/.agents/skills', state: 'available'},
    {source: 'project', label: 'project', path: '/srv/ws/.agents/skills', state: 'missing'},
  ],
};

test('skill snapshot lists sources, loaded skills and reads a body only on demand', async t => {
  const capabilities = [...HARNESS_CAPABILITIES, 'session.skills', 'session.skills.read'];
  let bodyReads = 0;
  const f = fixture(t, (method, params) => {
    if (method === 'harness.settings.get') return clone(getResult);
    if (method === 'session.skills') {
      assert.deepEqual(params, {session_id: 'session-1'});
      return clone(skillSnapshot);
    }
    if (method === 'session.skills.read') {
      bodyReads++;
      assert.deepEqual(params, {session_id: 'session-1', id: 'project:demo'});
      return {content: {id: 'project:demo', source: 'project', name: 'demo', path: 'SKILL.md',
        sha256: 'a'.repeat(64), bytes: 96, content: '# Demo\n\nBODY_TEXT'}};
    }
    throw new Error('Unexpected RPC ' + method);
  }, {capabilities});
  f.state.session = {id: 'session-1'};
  await f.view.load();
  await tick();
  assert.equal(f.calls.filter(call => call.method === 'session.skills').length, 0,
    'opening settings alone must not read the catalog');
  // The panel reads only when the user opens it or asks for a refresh.
  f.node('settings-skills-advanced').open = true;
  f.node('settings-skills-advanced').ontoggle();
  await tick();
  assert.equal(f.calls.filter(call => call.method === 'session.skills').length, 1);
  const sources = f.node('settings-skills-sources').textContent;
  assert.match(sources, /用户（user）/);
  assert.match(sources, /\/home\/dev\/\.agents\/skills/);
  assert.match(sources, /目录不存在/);
  assert.match(f.node('settings-skills-selection').textContent, /已加载 2 个技能/);
  assert.match(f.node('settings-skills-selection').textContent, /停用 1 个/);
  const entries = f.node('settings-skills-entries');
  assert.match(entries.textContent, /Project demo/);
  assert.match(entries.textContent, /User helper/);
  assert.equal(bodyReads, 0, 'bodies are never fetched eagerly');
  const button = descendants(entries).find(node => node.id === 'settings-skill-body-project:demo');
  assert.ok(button);
  assert.equal(button.disabled, false);
  button.onclick();
  await tick();
  assert.equal(bodyReads, 1);
  assert.match(f.node('settings-skills-entries').textContent, /BODY_TEXT/);
  // Collapsing drops the fetched text; no settings write happens either way.
  descendants(f.node('settings-skills-entries')).find(node => node.id === 'settings-skill-body-project:demo').onclick();
  assert.doesNotMatch(f.node('settings-skills-entries').textContent, /BODY_TEXT/);
  assert.equal(f.calls.filter(call => call.method === 'harness.settings.save').length, 0);
  descendants(entries).find(node => node.id === 'settings-skill-body-project:demo').onclick();
  await tick();
  assert.match(entries.textContent, /BODY_TEXT/);
  f.view.clear();
  assert.doesNotMatch(entries.textContent, /BODY_TEXT/, 'clear removes loaded text even from the hidden DOM');
  assert.equal(f.node('settings-skills-sources').textContent, '');
  assert.equal(f.node('settings-skills-selection').textContent, '');
});

for (const boundary of ['clear and reload', 'catalog refresh']) {
  for (const outcome of ['success', 'failure']) {
    test('late skill body ' + outcome + ' after ' + boundary + ' does not own the new read', async t => {
      const id = 'project:demo', reads = [];
      const f = fixture(t, (method, params) => {
        if (method === 'session.skills') return clone(skillSnapshot);
        if (method !== 'session.skills.read') return defaultHandler(method);
        assert.deepEqual(params, {session_id: 'session-1', id});
        return new Promise((resolve, reject) => reads.push({resolve, reject}));
      }, {capabilities: [...HARNESS_CAPABILITIES, 'session.skills', 'session.skills.read']});
      f.state.session = {id: 'session-1'};
      const entries = f.node('settings-skills-entries'), status = f.node('settings-skills-loaded-status');
      const button = () => descendants(entries).find(n => n.id === 'settings-skill-body-' + id);
      const refresh = async () => { f.node('settings-skills-loaded-refresh').onclick(); await tick(); };
      const result = content => ({content: {id, content}});
      await f.view.load();
      await refresh();
      button().onclick();
      assert.equal(button().disabled, true);
      if (boundary === 'clear and reload') { f.view.clear(); await f.view.load(); }
      await refresh(); // Same session and same skill in the replacement catalog.
      assert.equal(reads.length, 1, 'no automatic body reload');
      if (!button().disabled) button().onclick(); // Only an enabled control can start a new read.
      const busyButton = button();
      const before = [status.textContent, status.className];
      if (outcome === 'success') reads[0].resolve(result('STALE_BODY'));
      else reads[0].reject(new Error('STALE_FAILURE'));
      await tick();
      assert.deepEqual({reads: reads.length, busy: button().disabled, staleBody: entries.textContent.includes('STALE_BODY'),
        status: [status.textContent, status.className]}, {reads: 2, busy: true, staleBody: false, status: before});
      assert.equal(button(), busyButton, 'the old finally must not replace the new button');
      reads[1].resolve(result('CURRENT_BODY'));
      await tick();
      assert.match(entries.textContent, /CURRENT_BODY/);
      assert.equal(button().disabled, false);
    });
  }
}

test('reconnect enables skill catalog refresh while the old request is still pending', async t => {
  const catalogs = [];
  const f = fixture(t, (method, params) => {
    if (method !== 'session.skills') return defaultHandler(method);
    assert.deepEqual(params, {session_id: 'session-1'});
    return new Promise(resolve => catalogs.push(resolve));
  }, {capabilities: [...HARNESS_CAPABILITIES, 'session.skills']});
  f.state.session = {id: 'session-1'};
  const entries = f.node('settings-skills-entries'), refresh = f.node('settings-skills-loaded-refresh');
  const status = f.node('settings-skills-loaded-status');
  await f.view.load();
  refresh.onclick();
  assert.equal(catalogs.length, 1);
  assert.equal(refresh.disabled, true);

  f.state.connectionEpoch++;
  f.view.lockRuntime(); // Settings sync locks Runtime on connection changes.
  assert.equal(refresh.disabled, false, 'reconnect makes refresh available without waiting for the old reply');
  refresh.onclick();
  assert.equal(catalogs.length, 2);
  assert.equal(refresh.disabled, true);
  const reading = [status.textContent, status.className];

  catalogs[0](clone(skillSnapshot));
  await tick();
  assert.equal(entries.textContent, '', 'the old catalog must not appear');
  assert.deepEqual([status.textContent, status.className], reading);
  assert.equal(refresh.disabled, true, 'the old reply must not unlock the new refresh');

  catalogs[1](clone(skillSnapshot));
  await tick();
  assert.match(entries.textContent, /Project demo/);
  assert.equal(status.className, 'status is-ok');
  assert.equal(refresh.disabled, false);
});

test('an old skill body button sends no RPC after returning to the same session', async t => {
  const sessionA = {id: 'session-a'}, id = 'project:demo';
  const f = fixture(t, (method, params) => {
    if (method === 'session.skills') return clone(skillSnapshot);
    if (method === 'session.skills.read') return {content: {id: params.id, content: 'CURRENT_BODY'}};
    return defaultHandler(method);
  }, {capabilities: [...HARNESS_CAPABILITIES, 'session.skills', 'session.skills.read']});
  Object.assign(f.state, {workbench: true, workspaceId: 'workspace-1'});
  selectSession(f.state, sessionA);
  const entries = f.node('settings-skills-entries'), refresh = f.node('settings-skills-loaded-refresh');
  const button = () => descendants(entries).find(n => n.id === 'settings-skill-body-' + id);
  await f.view.load();
  refresh.onclick();
  await tick();
  const oldButton = button();
  assert.equal(oldButton?.disabled, false, 'the original catalog supplies an enabled body button');

  selectSession(f.state, {id: 'session-b'});
  selectSession(f.state, sessionA);
  const before = f.calls.length;
  // Click before any render or replacement catalog can mask a missing generation check.
  oldButton.onclick();
  await tick();
  assert.equal(f.calls.length, before, 'returning to A must not revive its old button');

  refresh.onclick();
  await tick();
  button().onclick();
  await tick();
  assert.deepEqual(f.calls.slice(before), [
    {method: 'session.skills', params: {session_id: sessionA.id}},
    {method: 'session.skills.read', params: {session_id: sessionA.id, id}},
  ]);
  assert.match(entries.textContent, /CURRENT_BODY/);
});

test('failed skill catalog refresh keeps the snapshot and pending body reads', async t => {
  const demo = 'project:demo', helper = 'user:helper', resolveBody = new Map();
  let catalogReads = 0;
  const f = fixture(t, (method, params) => {
    if (method === 'session.skills') {
      if (++catalogReads > 1) throw new Error('CATALOG_REFRESH_FAILED');
      return clone(skillSnapshot);
    }
    if (method === 'session.skills.read') return new Promise(resolve => resolveBody.set(params.id, resolve));
    return defaultHandler(method);
  }, {capabilities: [...HARNESS_CAPABILITIES, 'session.skills', 'session.skills.read']});
  f.state.session = {id: 'session-1'};
  const entries = f.node('settings-skills-entries'), refresh = f.node('settings-skills-loaded-refresh');
  const status = f.node('settings-skills-loaded-status');
  const button = id => descendants(entries).find(n => n.id === 'settings-skill-body-' + id);
  await f.view.load();
  refresh.onclick();
  await tick();
  assert.equal(button(demo)?.disabled, false, 'the original catalog supplies an enabled body button');
  button(demo).onclick();
  const helperButton = button(helper);
  assert.equal(helperButton.disabled, false, 'a read does not block another skill');
  helperButton.onclick();
  helperButton.onclick(); // The old enabled handler is still tied to the same snapshot.
  assert.deepEqual(f.calls.filter(call => call.method === 'session.skills.read').map(call => call.params.id),
    [demo, helper], 'different skills read concurrently, but a duplicate click does not send another RPC');
  resolveBody.get(demo)({content: {id: demo, content: 'CACHED_BODY'}});
  await tick();
  assert.match(entries.textContent, /CACHED_BODY/);

  refresh.onclick();
  await tick();
  assert.match(status.textContent, /CATALOG_REFRESH_FAILED/);
  assert.equal(status.className, 'status is-error');
  assert.equal(f.node('settings-skills-entries-section').hidden, false);
  assert.match(entries.textContent, /CACHED_BODY/);
  assert.equal(button(helper).disabled, true);
  resolveBody.get(helper)({content: {id: helper, content: 'PENDING_BODY'}});
  await tick();
  assert.match(entries.textContent, /PENDING_BODY/);
  assert.equal(button(helper).disabled, false);
});

test('loaded skills share display checks for one render, not for a later click', async t => {
  const catalog = 'session.skills', read = 'session.skills.read';
  const f = fixture(t, method => {
    if (method === 'harness.settings.get') return clone(getResult);
    if (method === catalog) return clone(skillSnapshot);
    throw new Error('Unexpected RPC ' + method);
  }, {capabilities: [...HARNESS_CAPABILITIES, catalog, read]});
  f.state.session = {id: 'session-1'};
  await f.view.load();
  f.node('settings-skills-loaded-refresh').onclick(); await tick();

  const caps = f.state.capabilities, checks = [];
  const has = caps.has.bind(caps);
  caps.has = method => {
    if (method === catalog || method === read) checks.push(method);
    return has(method);
  };
  f.view.render();
  assert.deepEqual(checks.sort(), [catalog, read]);
  const buttons = () => descendants(f.node('settings-skills-entries')).filter(n => n.id?.startsWith('settings-skill-body-'));
  assert.deepEqual(buttons().map(b => b.disabled), [false, false]);
  const calls = f.calls.length;
  caps.delete(read);
  buttons()[0].onclick(); // Still enabled in the old DOM; the action must recheck.
  await tick();
  assert.equal(f.calls.length, calls);
  f.view.render();
  assert.deepEqual(buttons().map(b => b.disabled), [true, true]);
  assert.equal(f.node('settings-skills-loaded-refresh').disabled, false);
});

test('skill snapshot stays read-only without the capability, the session, or the body read', async t => {
  // No capability at all: the panel explains why and never calls RPC.
  const bare = fixture(t);
  bare.state.session = {id: 'session-1'};
  await bare.view.load();
  await tick();
  assert.equal(bare.node('settings-skills-loaded-refresh').disabled, true);
  assert.match(bare.node('settings-skills-loaded-note').textContent, /当前 Core 未声明/);
  assert.equal(bare.calls.filter(call => call.method === 'session.skills').length, 0);
  // Capability but no selected session: still disabled with an actionable hint.
  const noSession = fixture(t, defaultHandler, {capabilities: [...HARNESS_CAPABILITIES, 'session.skills']});
  noSession.state.session = null;
  await noSession.view.load();
  await tick();
  assert.equal(noSession.node('settings-skills-loaded-refresh').disabled, true);
  assert.match(noSession.node('settings-skills-loaded-note').textContent, /先在左侧选择一个会话/);
  // Session and catalog available, but this Core cannot return bodies.
  const noBody = fixture(t, (method) => {
    if (method === 'harness.settings.get') return clone(getResult);
    if (method === 'session.skills') return clone(skillSnapshot);
    throw new Error('Unexpected RPC ' + method);
  }, {capabilities: [...HARNESS_CAPABILITIES, 'session.skills']});
  noBody.state.session = {id: 'session-1'};
  await noBody.view.load();
  await tick();
  assert.equal(noBody.node('settings-skills-loaded-refresh').disabled, false);
  noBody.node('settings-skills-loaded-refresh').onclick();
  await tick();
  const entries = noBody.node('settings-skills-entries');
  assert.match(entries.textContent, /未声明 session\.skills\.read/);
  const button = descendants(entries).find(node => node.id === 'settings-skill-body-project:demo');
  assert.equal(button.disabled, true);
  assert.equal(noBody.calls.filter(call => call.method === 'session.skills.read').length, 0);
});

test('skill snapshot and body status apply semantic is-ok and is-error classes', async t => {
  const capabilities = [...HARNESS_CAPABILITIES, 'session.skills', 'session.skills.read'];
  let failRead = false;
  const f = fixture(t, method => {
    if (method === 'harness.settings.get') return clone(getResult);
    if (method === 'session.skills') return clone(skillSnapshot);
    if (method === 'session.skills.read') {
      if (failRead) throw new Error('skill read failed');
      return {content: {id: 'project:demo', source: 'project', name: 'demo', path: 'SKILL.md',
        sha256: 'a'.repeat(64), bytes: 12, content: 'BODY_TEXT'}};
    }
    throw new Error('Unexpected RPC ' + method);
  }, {capabilities});
  f.state.session = {id: 'session-1'};
  await f.view.load();
  f.node('settings-skills-loaded-refresh').onclick();
  await tick();
  assert.equal(f.node('settings-skills-loaded-status').className, 'status is-ok');
  const button = descendants(f.node('settings-skills-entries')).find(node => node.id === 'settings-skill-body-project:demo');
  button.onclick();
  await tick();
  assert.equal(f.node('settings-skills-loaded-status').className, 'status is-ok');
  // Collapse then re-open with failure to verify is-error class.
  descendants(f.node('settings-skills-entries')).find(node => node.id === 'settings-skill-body-project:demo').onclick();
  failRead = true;
  descendants(f.node('settings-skills-entries')).find(node => node.id === 'settings-skill-body-project:demo').onclick();
  await tick();
  assert.equal(f.node('settings-skills-loaded-status').className, 'status is-error');
  f.view.clear();
  assert.equal(f.node('settings-skills-loaded-status').textContent, '');
  assert.equal(f.node('settings-skills-loaded-status').className, 'status ');
});test('addExecutorRow returns safely without throwing when clear() runs during executor discovery', async t => {
  let resolveDetect;
  const f = fixture(t, method => {
    if (method === 'harness.settings.get') return clone(getResult);
    if (method === 'tool.executors.discover') {
      return new Promise(resolve => { resolveDetect = resolve; });
    }
    throw new Error('Unexpected RPC ' + method);
  }, {capabilities: [...HARNESS_CAPABILITIES, 'tool.executors.discover']});
  await f.view.load();
  const addPromise = f.node('settings-add-executor').onclick();
  assert.equal(typeof resolveDetect, 'function', 'executor discovery RPC should be in flight');
  f.view.clear();
  resolveDetect({executors: [{name: 'python3', program: '/usr/bin/python3'}]});
  await addPromise;
  assert.equal(f.node('settings-executors').children.length, 0);
});

test('compactionThresholdPreview mirrors Core soft/hard thresholds across windows and caps', () => {
  const auto1M = compactionThresholdPreview({
    softPct: null, contextBudget: '', modelWindow: 1_000_000, maxOutputTokens: 128_000, source: 'session',
  });
  assert.equal(auto1M.isAuto, true);
  assert.equal(auto1M.hardLimitTokens, 800_000);
  assert.equal(auto1M.softTokens, 500_000);
  assert.equal(auto1M.effectivePct, 50);
  assert.equal(auto1M.sendLimit, 871_744);
  assert.equal(auto1M.outputReserve, 128_000);
  assert.match(auto1M.windowLabel, /当前模型.*1M/);

  const focus1M = compactionThresholdPreview({
    softPct: '38', contextBudget: '', modelWindow: 1_000_000, maxOutputTokens: 128_000, source: 'session',
  });
  assert.equal(focus1M.isAuto, false);
  assert.equal(focus1M.softTokens, 380_000);
  assert.equal(focus1M.hardLimitTokens, 800_000);
  assert.equal(focus1M.sliderValue, 38);

  const auto200K = compactionThresholdPreview({
    softPct: '', contextBudget: '', modelWindow: 200_000, maxOutputTokens: 16_000, source: 'default',
  });
  assert.equal(auto200K.hardLimitTokens, 160_000);
  assert.equal(auto200K.softTokens, 136_000);
  assert.equal(auto200K.effectivePct, 68);
  assert.equal(auto200K.sendLimit, 183_744);

  const clampedHighOut = compactionThresholdPreview({
    softPct: 72, contextBudget: '', modelWindow: 256_000, maxOutputTokens: 64_000, source: 'session',
  });
  assert.equal(clampedHighOut.hardLimitTokens, 191_744);
  assert.equal(clampedHighOut.softTokens, 182_156);
  assert.equal(clampedHighOut.clampedByOutput, true);
  assert.equal(clampedHighOut.sliderValue, 72);
  assert.equal(clampedHighOut.effectivePct, 182156 * 100 / 256000);
  assert.match(clampedHighOut.summary, /95%/);

  const capped = compactionThresholdPreview({
    softPct: 40, contextBudget: '256000', modelWindow: 1_000_000, maxOutputTokens: 64_000, source: 'session',
  });
  assert.equal(capped.effectiveWindow, 256_000);
  assert.equal(capped.hardLimitTokens, 191_744);
  assert.equal(capped.softTokens, 102_400);
  assert.match(capped.windowLabel, /预算限制/);

  const disabled = compactionThresholdPreview({
    softPct: 38, modelWindow: 1_000_000, maxOutputTokens: 128_000, enabled: false,
  });
  assert.match(disabled.summary, /已关闭/);

  const noModel = compactionThresholdPreview({softPct: null, modelWindow: null});
  assert.equal(noModel.isAuto, true);
  assert.equal(noModel.sliderValue, 50);
  assert.equal(noModel.sendLimit, null);
  assert.match(noModel.summary, /配置模型后显示/);

  const exhausted = compactionThresholdPreview({
    softPct: null, contextBudget: '100000', modelWindow: 1_000_000, maxOutputTokens: 128_000, source: 'session',
  });
  assert.equal(exhausted.hardLimitTokens, 0);
  assert.equal(exhausted.softTokens, 0);
  assert.equal(exhausted.effectivePct, 0);
  assert.equal(exhausted.sendLimit, 0);
  assert.match(exhausted.summary, /没有可用/);
});

test('soft_trigger_pct stays absent on older Core and validates bounds when advertised', () => {
  const oldDraft = fromHarnessResponse(clone(getResult));
  assert.equal(oldDraft.runtime.compaction.soft_trigger_pct_supported, false);
  assert.equal(Object.hasOwn(toHarnessSettings(oldDraft).runtime.compaction, 'soft_trigger_pct'), false);

  const partial = clone(getResult);
  partial.effective.runtime.compaction.soft_trigger_pct = 42;
  const partialDraft = fromHarnessResponse(partial);
  assert.equal(partialDraft.runtime.compaction.soft_trigger_pct_supported, false);
  assert.deepEqual(validateHarness(partialDraft, {schema: partial.schema}), []);
  assert.equal(toHarnessSettings(partialDraft).runtime.compaction.soft_trigger_pct, 42);

  const response = clone(getResult);
  response.effective.runtime.compaction.soft_trigger_pct = null;
  response.defaults.runtime.compaction.soft_trigger_pct = null;
  response.schema.fields['runtime.compaction.soft_trigger_pct'] = {...integer(25, 72), nullable: true, unit: 'percent'};
  const draft = fromHarnessResponse(response);
  assert.equal(draft.runtime.compaction.soft_trigger_pct_supported, true);
  assert.equal(draft.runtime.compaction.soft_trigger_pct, '');
  assert.deepEqual(validateHarness(draft, {schema: response.schema}), []);
  assert.equal(toHarnessSettings(draft).runtime.compaction.soft_trigger_pct, null);

  draft.runtime.compaction.soft_trigger_pct = '38';
  assert.deepEqual(validateHarness(draft, {schema: response.schema}), []);
  assert.equal(toHarnessSettings(draft).runtime.compaction.soft_trigger_pct, 38);

  for (const invalid of ['24', '73', '38.5', '0']) {
    draft.runtime.compaction.soft_trigger_pct = invalid;
    assert.ok(
      validateHarness(draft, {schema: response.schema}).some(error => error.includes('软压缩触发阈值')),
      invalid,
    );
  }
});

test('budget chart uses effective tokens independently of the editable range', async t => {
  const response = clone(getResult);
  response.effective.runtime.context_budget_tokens = 500_000;
  response.schema.fields['runtime.compaction.soft_trigger_pct'] = {...integer(25, 72), nullable: true};
  const f = fixture(t, () => response);
  const node = suffix => f.node('settings-compaction-' + suffix);
  const widths = () => ['soft','hard','send','margin','output'].map(key => Number(node('bar-' + key).style.flexGrow));
  f.state.data = {configuration: {capabilities: {context_window: 1_000_000, max_output_tokens: 32_000}}};
  await f.view.load();
  assert.deepEqual(widths(), [397582, 70162, 0, 256, 32000]);
  assert.equal(node('soft-percent').textContent, '79.5%');
  assert.equal(node('hard-percent').textContent, '93.5%');
  assert.equal(node('hard-tokens').title, node('send-tokens').title);
  assert.equal(node('slider').hidden, true);
  assert.equal(f.view.isDirty(), false);
  assert.equal(toHarnessSettings(f.view.draft()).runtime.compaction.soft_trigger_pct, null);

  f.view.toggleRuntimeEditing();
  node('soft-custom').onclick();
  assert.equal(node('soft-pct').value, '72');
  assert.equal(node('slider').hidden, false);
  assert.equal(node('soft-percent').textContent, '72%');
  const budget = f.node('settings-runtime-context-budget');
  budget.value = ''; budget.oninput();
  f.state.data.configuration.capabilities = {context_window: 200_000, max_output_tokens: 65_536};
  f.view.renderCompactionThreshold();
  assert.deepEqual(widths(), [127497, 6711, 0, 256, 65536]);
  assert.equal(node('soft-percent').textContent, '63.7%');
  assert.equal(node('target').textContent, '72%');
  assert.equal(node('soft-summary').hidden, false);
  assert.equal(toHarnessSettings(f.view.draft()).runtime.compaction.soft_trigger_pct, 72);
  node('soft-auto').onclick();
  assert.deepEqual(widths(), [114076, 20132, 0, 256, 65536]);
  assert.equal(node('hard-percent').textContent, '67.1%');
  assert.equal(node('soft-summary').hidden, true);

  budget.value = '65536'; budget.oninput();
  assert.equal(node('meter').hidden, true);
  assert.match(node('soft-summary').textContent, /没有可用/);
  f.state.data = null;
  f.view.renderCompactionThreshold();
  assert.equal(node('meter').hidden, true);
  assert.match(node('soft-summary').textContent, /配置模型/);
});

test('soft compaction slider respects runtime lock, compaction toggle, live model readout and auto reset', async t => {
  const response = clone(getResult);
  response.effective.runtime.context_budget_tokens = null;
  response.effective.runtime.compaction.soft_trigger_pct = null;
  response.defaults.runtime.compaction.soft_trigger_pct = null;
  response.schema.fields['runtime.compaction.soft_trigger_pct'] = {...integer(25, 72), nullable: true, unit: 'percent'};
  const savedPayloads = [];
  const f = fixture(t, (method, params) => {
    if (method === 'harness.settings.get') return clone(response);
    if (method === 'harness.settings.save') {
      savedPayloads.push(params.settings.runtime.compaction.soft_trigger_pct);
      const next = clone(response);
      next.effective.runtime.compaction.soft_trigger_pct = params.settings.runtime.compaction.soft_trigger_pct;
      return {...next, saved: true, source: 'settings', revision: 8 + savedPayloads.length};
    }
    throw new Error('Unexpected RPC ' + method);
  });
  f.state.data = {configuration: {capabilities: {context_window: 1_000_000, max_output_tokens: 128_000}}};

  await f.view.load();
  const field = f.node('settings-compaction-threshold-field');
  const range = f.node('settings-compaction-soft-pct');
  const autoBtn = f.node('settings-compaction-soft-auto');
  const customBtn = f.node('settings-compaction-soft-custom');
  const slider = f.node('settings-compaction-slider');
  const soft = f.node('settings-compaction-soft-tokens');
  const meter = f.node('settings-compaction-meter');
  const summary = f.node('settings-compaction-soft-summary');

  // Visible when supported, locked until runtime editing is unlocked.
  assert.equal(field.hidden, false);
  assert.equal(range.disabled, true);
  assert.equal(autoBtn.disabled, true);
  assert.equal(range.value, '50');
  assert.equal(customBtn.disabled, true);
  assert.equal(slider.hidden, true);
  assert.equal(autoBtn.getAttribute('aria-pressed'), 'true');
  assert.equal(soft.textContent, '500K');
  assert.equal(f.node('settings-compaction-hard-tokens').textContent, '800K');
  assert.equal(f.node('settings-compaction-send-tokens').title, '871,744 tok');
  assert.equal(f.node('settings-compaction-output-tokens').textContent, '128K');
  range.value = '38';
  range.oninput();
  assert.equal(f.view.draft().runtime.compaction.soft_trigger_pct, '');

  // Unlock runtime editing, drag slider to 38%, verify live readout & save.
  f.view.toggleRuntimeEditing();
  assert.equal(range.disabled, true);
  assert.equal(customBtn.disabled, false);
  customBtn.onclick();
  assert.equal(range.disabled, false);
  assert.equal(slider.hidden, false);
  assert.equal(customBtn.getAttribute('aria-pressed'), 'true');
  range.value = '38';
  range.oninput();
  assert.equal(f.view.draft().runtime.compaction.soft_trigger_pct, '38');
  assert.equal(f.node('settings-compaction-target').textContent, '38%');
  assert.equal(soft.textContent, '380K');
  assert.equal(autoBtn.disabled, false);

  // Typing an explicit context budget immediately updates token conversion.
  const budget = f.node('settings-runtime-context-budget');
  budget.value = '400000';
  budget.oninput();
  assert.equal(soft.textContent, '152K');
  budget.value = '';
  budget.oninput();
  assert.equal(soft.textContent, '380K');

  await f.view.save();
  assert.deepEqual(savedPayloads, [38]);

  // Turning off compaction disables slider & auto button without wiping draft.
  const enabledCheck = f.node('settings-compaction-enabled');
  enabledCheck.checked = false;
  enabledCheck.onchange();
  assert.equal(range.disabled, true);
  assert.equal(autoBtn.disabled, true);
  assert.match(summary.textContent, /已关闭/);
  assert.equal(meter.hidden, true);
  assert.equal(f.view.draft().runtime.compaction.soft_trigger_pct, '38');

  enabledCheck.checked = true;
  enabledCheck.onchange();
  assert.equal(range.disabled, false);
  assert.equal(autoBtn.disabled, false);

  // One-click auto reset restores null and saves cleanly.
  autoBtn.onclick();
  assert.equal(f.view.draft().runtime.compaction.soft_trigger_pct, '');
  assert.equal(slider.hidden, true);
  assert.equal(autoBtn.getAttribute('aria-pressed'), 'true');
  assert.equal(soft.textContent, '500K');
  await f.view.save();
  assert.deepEqual(savedPayloads, [38, null]);
});

test('soft compaction slider stays hidden when older Core omits its schema', async t => {
  const f = fixture(t);
  await f.view.load();
  assert.equal(f.node('settings-compaction-threshold-field').hidden, true);
  assert.equal(f.node('settings-compaction-soft-pct').disabled, true);
});

test('soft compaction slider reads sanitized catalog capabilities and Core-equivalent output reserve', async t => {
  const response = clone(getResult);
  response.effective.runtime.context_budget_tokens = null;
  response.effective.runtime.compaction.soft_trigger_pct = null;
  response.defaults.runtime.compaction.soft_trigger_pct = null;
  response.schema.fields['runtime.compaction.soft_trigger_pct'] = {...integer(25, 72), nullable: true, unit: 'percent'};
  const f = fixture(t, method => {
    if (method === 'harness.settings.get') return clone(response);
    throw new Error('Unexpected RPC ' + method);
  });

  // 1) No active session: falls back to sanitized state.catalog.default,
  //    clamping default_fallback max_output_tokens (131072) to window/4 (32K) just like Core.
  f.state.catalog = {
    default: {provider_id: 'p1', model_id: 'fallback128k'},
    providers: {
      p1: {
        models: {
          fallback128k: {
            capabilities: {
              context_window: 128_000,
              max_output_tokens: 131_072,
              max_output_source: 'default_fallback',
            },
            output_tokens: null,
          },
          explicit200k: {
            capabilities: {
              context_window: 200_000,
              max_output_tokens: 64_000,
              max_output_source: 'declared',
            },
            output_tokens: 16_384,
          },
        },
      },
    },
  };
  await f.view.load();
  const range = f.node('settings-compaction-soft-pct');
  const summary = f.node('settings-compaction-soft-summary');
  assert.equal(range.min, '25');
  assert.equal(range.max, '72');
  assert.match(range.title, /自动/);
  assert.doesNotMatch(range.title, /可留空/);
  assert.match(f.node('settings-compaction-window').textContent, /默认模型.*128K/);
  assert.equal(f.node('settings-compaction-output-tokens').textContent, '32K');
  assert.equal(f.node('settings-compaction-soft-tokens').textContent, '81.4K');
  assert.equal(f.node('settings-compaction-hard-tokens').textContent, '95.7K');

  // 2) Active session with explicit output_tokens (16K < 64K ceiling):
  //    uses 16.4K output reserve and reflects renderCompactionThreshold() live refresh.
  f.state.data = {
    metadata: {selection: {provider_id: 'p1', model_id: 'explicit200k'}},
    configuration: {capabilities: {context_window: 200_000, max_output_tokens: 64_000, max_output_source: 'declared'}},
  };
  f.view.renderCompactionThreshold();
  assert.match(f.node('settings-compaction-window').textContent, /当前模型.*200K/);
  assert.equal(f.node('settings-compaction-output-tokens').textContent, '16.4K');
  assert.equal(f.node('settings-compaction-soft-tokens').textContent, '136K');
  assert.equal(f.node('settings-compaction-hard-tokens').textContent, '160K');
  assert.equal(summary.hidden, true);
});
