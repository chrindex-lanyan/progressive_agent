import test from 'node:test';
import assert from 'node:assert/strict';
import {Node,descendants} from './fake-dom.mjs';
import {createState,TEAM_CAPABILITIES} from '../../static/state.mjs';
import {
  createTeamView, TEAM_COMPLETION_WAKE_CAPABILITY,
  teamCompletionWakeStatus,
} from '../../static/views/team.mjs';
import {messageNode} from '../../static/renderers/messages.mjs';
import {inputOrigin, inputNode} from '../../static/views/workspace.mjs';

const CAP = TEAM_COMPLETION_WAKE_CAPABILITY;
const BASE = [...TEAM_CAPABILITIES, 'team.completion.list', 'team.completion.report'];
const LEADER = {id:'leader', team_id:'team-1', name:'Lead', role:'leader', status:'active', context:'', revision:1};
const MEMBER = {id:'member-1', team_id:'team-1', name:'Worker', role:'member', status:'active', context:'', revision:1};

function row(overrides = {}) {
  return {id:'comp-1', member_id:'member-1', run_id:'run-1', task_id:'task-1', status:'completed',
    summary:'finished', error_kind:null, error_code:null, created_at:'2026-11-05T00:00:00Z', ...overrides};
}
function docForTest() {
  return {createElement:tag => new Node(tag), createElementNS:(_ns,tag) => new Node(tag),
    createTextNode:value => new Node('#text', String(value))};
}

function fixture(t, {systemWake = true, teamWake = true, dropTeamWake = false,
  recent = [], list = null, completionListCap = true} = {}) {
  const nodes = new Map();
  const node = id => {
    if (!nodes.has(id)) {
      const created = new Node('div');
      Object.assign(created, {value:'', disabled:false, hidden:false, checked:false, open:false, maxLength:0});
      nodes.set(id, created);
    }
    return nodes.get(id);
  };
  const original = Object.getOwnPropertyDescriptor(globalThis, 'document');
  Object.defineProperty(globalThis, 'document', {configurable:true, value:{
    createElement:tag => new Node(tag), createElementNS:(_ns,tag) => new Node(tag),
    createTextNode:value => new Node('#text', String(value)),
    getElementById:id => node(id), activeElement:null,
  }});
  t.after(() => { if (original) Object.defineProperty(globalThis, 'document', original); else delete globalThis.document; });

  const state = createState();
  state.authenticated = true;
  state.session = {id:'session-1'};
  state.capabilities = new Set(BASE);
  if (systemWake) state.capabilities.add(CAP);
  if (!completionListCap) state.capabilities.delete('team.completion.list');
  let completionRows = list === null ? recent.map(item => ({...item})) : list;
  const calls = [], statuses = [];
  const teamView = () => ({
    session_id:'session-1', team:{id:'team-1', name:'Team'}, leader:LEADER,
    members:[LEADER, MEMBER], tasks:[], board:{entries:[],locks:[]},
    plan:{session_id:'session-1', revision:1, items:[]},
    capabilities:{single_turn:true, tools:false, auto_dispatch:false, queue_stealing:false,
      await:false, auto_wake:false, ...(dropTeamWake ? {} : {completion_wake:teamWake})},
    activity:{members:[], active_dispatches:[], active_runs:[], recent_completions:recent.map(item => ({...item}))},
  });
  const rpc = {async call(method, params) {
    calls.push({method, params});
    if (method === 'team.get') return teamView();
    if (method === 'team.message.list') return [];
    if (method === 'team.completion.list') return completionRows.map(item => ({...item}));
    if (method === 'team.completion.report') {
      return {untrusted_report:'full report\n<img src=x onerror=alert(1)>'};
    }
    throw new Error('unexpected ' + method);
  }};
  const view = createTeamView(state, {rpc, onStatus:(value, kind) => statuses.push({value, kind})});
  return {state, view, calls, statuses, node,
    setList(rows) { completionRows = rows; },
    setRecent(rows) { recent.splice(0, recent.length, ...rows); }};
}
async function until(predicate, label = 'condition') {
  for (let i = 0; i < 100; i++) { if (predicate()) return; await new Promise(resolve => setTimeout(resolve, 0)); }
  assert.fail('timed out waiting for ' + label);
}
async function settle(n = 40) { for (let i = 0; i < n; i++) await new Promise(resolve => setTimeout(resolve, 0)); }

test('completion wake is a tri-state additive capability and TEAM_CAPABILITIES stays unchanged', () => {
  assert.equal(TEAM_CAPABILITIES.includes(CAP), false);
  const sys = {capabilities:new Set([...BASE, CAP])};
  const old = {capabilities:new Set(BASE)};
  assert.equal(teamCompletionWakeStatus(sys, {capabilities:{completion_wake:true}}), 'ready');
  assert.equal(teamCompletionWakeStatus(old, {capabilities:{completion_wake:false}}), 'legacy');
  assert.equal(teamCompletionWakeStatus(old, {capabilities:{}}), 'legacy');
  assert.equal(teamCompletionWakeStatus(sys, {capabilities:{completion_wake:false}}), 'mismatch');
  assert.equal(teamCompletionWakeStatus(sys, {capabilities:{}}), 'mismatch');
  assert.equal(teamCompletionWakeStatus(old, {capabilities:{completion_wake:true}}), 'mismatch');
});

test('ready capability qualifies generic auto_wake and performs no automatic completion RPC', async t => {
  const f = fixture(t);
  assert.equal(await f.view.load(), true);
  const caps = f.node('settings-team-capabilities').textContent;
  assert.doesNotMatch(caps, /自动唤醒/);
  assert.match(caps, /完成通知唤醒/);
  assert.equal(f.calls.some(call => call.method === 'team.completion.list'), false);
  assert.equal(f.calls.some(call => ['team.member.invoke','team.task.claim_next','team.task.save','team.message.send'].includes(call.method)), false);
});

test('legacy and mismatch capability states never claim completion wake', async t => {
  const legacy = fixture(t, {systemWake:false, teamWake:false, dropTeamWake:true});
  assert.equal(await legacy.view.load(), true);
  const legacyCaps = legacy.node('settings-team-capabilities').textContent;
  assert.doesNotMatch(legacyCaps, /完成通知唤醒/);
  assert.doesNotMatch(legacyCaps, /完成唤醒不一致/);

  for (const [label, options, expected] of [
    ['system=true/team=false', {systemWake:true, teamWake:false}, /完成唤醒不一致\(支持\/未启用\)/],
    ['system=false/team=true', {systemWake:false, teamWake:true}, /完成唤醒不一致\(未启用\/支持\)/],
    ['system=true/team=missing', {systemWake:true, dropTeamWake:true}, /完成唤醒不一致\(支持\/—\)/],
  ]) {
    const f = fixture(t, options);
    assert.equal(await f.view.load(), true, label);
    const caps = f.node('settings-team-capabilities').textContent;
    assert.match(caps, /完成唤醒不一致/, label);
    assert.match(caps, expected, label);
    assert.doesNotMatch(caps, /已启用：[^｜]*完成通知唤醒/, label);
  }
});

test('completion cards show notice_input_id as enqueue evidence only and preserve old/NULL rows honestly', async t => {
  const oldRow = row({id:'comp-old', summary:'old row'});
  delete oldRow.notice_input_id;
  const recent = [
    row({id:'comp-valid', notice_input_id:'notice-1', summary:'completed <img src=x onerror=alert(1)>'}),
    row({id:'comp-null', status:'failed', notice_input_id:null, summary:'failed'}),
    row({id:'comp-stopped', status:'stopped', notice_input_id:null, summary:'stopped'}),
    row({id:'comp-orphan', status:'orphaned', notice_input_id:null, summary:'orphan'}),
    row({id:'comp-manual', status:'completed', notice_input_id:null, summary:'manual completed'}),
    oldRow,
  ];
  const f = fixture(t, {recent});
  assert.equal(await f.view.load(), true);
  const activity = f.node('settings-team-activity-completions');
  const cards = [...activity.children];
  assert.equal(cards.length, 6);
  const valid = cards.find(card => card.getAttribute('data-notice-input-id') === 'notice-1');
  assert.ok(valid);
  assert.match(valid.textContent, /notice-1/);
  assert.match(valid.textContent, /通知 notice-1/);
  assert.doesNotMatch(valid.textContent, /不代表已注入/);
  assert.equal(valid.getAttribute('data-notice-input-id'), 'notice-1');
  assert.equal(descendants(activity).some(node => ['IMG','SCRIPT'].includes(node.tagName)), false);

  const stopped = cards.find(card => card.textContent.includes('已停止'));
  const orphan = cards.find(card => card.textContent.includes('失联（孤儿）'));
  assert.match(stopped.textContent, /通知：未登记/);
  assert.match(orphan.textContent, /通知：未登记/);
  assert.equal(stopped.getAttribute('data-notice-input-id'), null);
  const old = cards.find(card => card.textContent.includes('old row'));
  assert.match(old.textContent, /通知：—/);
  const manual = cards.find(card => card.textContent.includes('manual completed'));
  assert.match(manual.textContent, /通知：未登记/);

  const failed = cards.find(card => card.textContent.includes('失败'));
  assert.match(failed.textContent, /通知：未登记/);
});


test('old Core completion rows remain readable without inventing wake or a notice reason', async t => {
  const old = row({id:'comp-old', summary:'old completion'});
  delete old.notice_input_id;
  const f = fixture(t, {systemWake:false, teamWake:false, dropTeamWake:true, recent:[old]});
  assert.equal(await f.view.load(), true);
  assert.doesNotMatch(f.node('settings-team-capabilities').textContent, /完成通知唤醒/);
  
  const activity = f.node('settings-team-activity-completions');
  assert.match(activity.textContent, /old completion/);
  assert.match(activity.textContent, /通知：—/);
  assert.doesNotMatch(activity.textContent, /不把 notice_input_id/);
  assert.doesNotMatch(activity.textContent, /已注入成功|已被消费|服务商已执行成功/);
  assert.equal(f.calls.some(call => call.method === 'team.completion.list'), false);
});

test('team_completion transcript and queue provenance is explicit, read-only, and XSS-safe', () => {
  const doc = docForTest();
  const article = messageNode(doc, {event_id:'event-1', seq:1,
    message:{role:'user', content:'completion <img src=x onerror=alert(1)>'},
    injection:{origin:'team_completion'}});
  assert.equal(article.getAttribute('data-input-origin'), 'team_completion');
  assert.match(article.className, /msg-system/);
  assert.match(article.textContent, /团队完成通知/);
  assert.match(article.textContent, /系统通知/);
  assert.doesNotMatch(article.textContent, /用户/);
  assert.doesNotMatch(article.textContent, /不证明模型已消费/);
  const completionFold = descendants(article).find(node => node.tagName === 'DETAILS' && node.className === 'system-notice-fold');
  assert.ok(completionFold);
  assert.ok(!completionFold.open);
  assert.equal(completionFold.children[0].tagName, 'SUMMARY');
  assert.equal(completionFold.children[0].children.at(-1).className, 'system-notice-chevron');
  assert.doesNotMatch(completionFold.children[0].textContent, /字符/);
  assert.equal(descendants(article).some(node => ['IMG','SCRIPT'].includes(node.tagName)), false);

  assert.equal(inputOrigin('team_completion'), '团队完成通知');
  const queue = inputNode(doc, {id:'input-1', operation_id:'input-1', origin:'team_completion',
    content:'completion <img src=x onerror=alert(1)>', created_at:'now', consumed_by:null});
  assert.equal(queue.getAttribute('data-input-origin'), 'team_completion');
  assert.match(queue.textContent, /团队完成通知/);
  assert.doesNotMatch(queue.textContent, /不证明模型已消费/);
  assert.equal(descendants(queue).some(node => ['IMG','SCRIPT'].includes(node.tagName)), false);

  assert.equal(inputOrigin('team_manual_completion'), '团队手动完成通知');
  const manual = messageNode(doc, {event_id:'event-2', seq:2,
    message:{role:'user', content:'manual completion'}, injection:{origin:'team_manual_completion'}});
  assert.match(manual.className, /msg-system/);
  assert.match(manual.textContent, /团队手动完成通知/);
  assert.doesNotMatch(manual.textContent, /用户/);
  const manualFold = descendants(manual).find(node => node.tagName === 'DETAILS' && node.className === 'system-notice-fold');
  assert.ok(manualFold);
  assert.ok(!manualFold.open);
  const manualQueue = inputNode(doc, {id:'input-2', operation_id:'input-2', origin:'team_manual_completion',
    content:'manual completion', created_at:'now', consumed_by:null});
  assert.match(manualQueue.textContent, /团队手动完成通知/);
});

test('completion notice full report stays inert until the user expands it', () => {
  const doc = docForTest();
  const report = 'report line\n<img src=x onerror=alert(1)>';
  const payload = JSON.stringify({
    notice_version:1, completion_id:'11111111-1111-4111-8111-111111111111',
    team_id:'22222222-2222-4222-8222-222222222222', member_id:'33333333-3333-4333-8333-333333333333',
    run_id:'44444444-4444-4444-8444-444444444444', task_id:'55555555-5555-4555-8555-555555555555',
    status:'completed', created_at:'2026-01-01T00:00:00Z', summary:'done',
    error_kind:null, error_code:null, error_kind_truncated:false, error_code_truncated:false,
    untrusted_report:report,
  });
  const article = messageNode(doc, {event_id:'event-report', seq:5,
    message:{role:'user', content:payload}, injection:{origin:'team_completion'}});
  const pretty = descendants(article).find(node => node.className === 'tool-card-pretty system-notice-pretty');
  assert.ok(pretty);
  assert.match(pretty.textContent, /完整报告/);
  assert.match(pretty.textContent, /展开完整报告/);
  assert.doesNotMatch(pretty.textContent, /<img src=x/);
  assert.doesNotMatch(pretty.textContent, /untrusted_report/, 'the report is not an envelope row');
  const details = descendants(pretty).find(node => node.tagName === 'DETAILS'
    && node.className === 'system-notice-report');
  assert.ok(details);
  const body = descendants(details).find(node => node.tagName === 'PRE');
  assert.equal(body.textContent, '');
  details.open = true;
  details.dispatch('toggle');
  assert.match(body.textContent, /report line/);
  assert.match(body.textContent, /<img src=x/);
  assert.equal(descendants(details).some(node => node.tagName === 'IMG'), false);

  const truncatedPayload = JSON.stringify({
    notice_version:1, completion_id:'11111111-1111-4111-8111-111111111111',
    team_id:'22222222-2222-4222-8222-222222222222', member_id:'33333333-3333-4333-8333-333333333333',
    run_id:'44444444-4444-4444-8444-444444444444', task_id:'55555555-5555-4555-8555-555555555555',
    status:'completed', created_at:'2026-01-01T00:00:00Z', summary:'done',
    error_kind:null, error_code:null, error_kind_truncated:false, error_code_truncated:false,
    untrusted_report:'cut report\n[Harness: member report truncated]',
    untrusted_report_truncated:true,
  });
  const truncated = messageNode(doc, {event_id:'event-report-cut', seq:6,
    message:{role:'user', content:truncatedPayload}, injection:{origin:'team_completion'}});
  const truncatedPretty = descendants(truncated).find(node => node.className === 'tool-card-pretty system-notice-pretty');
  assert.match(truncatedPretty.textContent, /已截断/);
  assert.doesNotMatch(truncatedPretty.textContent, /untrusted_report_truncated/);

  const previewPayload = JSON.stringify({
    notice_version:1, completion_id:'11111111-1111-4111-8111-111111111111',
    team_id:'22222222-2222-4222-8222-222222222222', member_id:'33333333-3333-4333-8333-333333333333',
    run_id:'44444444-4444-4444-8444-444444444444', task_id:'55555555-5555-4555-8555-555555555555',
    status:'completed', created_at:'2026-01-01T00:00:00Z', summary:'done',
    error_kind:null, error_code:null, error_kind_truncated:false, error_code_truncated:false,
    untrusted_report:'preview body', untrusted_report_truncated:true, untrusted_report_preview:true,
  });
  const preview = messageNode(doc, {event_id:'event-report-preview', seq:7,
    message:{role:'user', content:previewPayload}, injection:{origin:'team_completion'}});
  const previewPretty = descendants(preview).find(node => node.className === 'tool-card-pretty system-notice-pretty');
  assert.match(previewPretty.textContent, /预览（完整报告见成员运行详情）/);
  assert.doesNotMatch(previewPretty.textContent, /untrusted_report_preview/);
});

test('member message completion notice renders its untrusted report section', () => {
  const doc = docForTest();
  const payload = JSON.stringify({
    kind:'member_message_completion', status:'completed',
    untrusted_summary:'member summary',
    untrusted_report:'full member report body',
    untrusted_report_truncated:true,
  });
  const article = messageNode(doc, {event_id:'event-member-report', seq:8,
    message:{role:'user', content:payload}, injection:{origin:'team_message'}});
  const pretty = descendants(article).find(node => node.className === 'tool-card-pretty system-notice-pretty');
  assert.ok(pretty);
  assert.match(pretty.textContent, /成员摘要/);
  assert.match(pretty.textContent, /完整报告/);
  assert.match(pretty.textContent, /已截断/);
  const reportDetails = descendants(pretty).find(node => node.tagName === 'DETAILS'
    && node.className === 'system-notice-report');
  assert.ok(reportDetails);
  reportDetails.open = true;
  reportDetails.dispatch('toggle');
  assert.match(pretty.textContent, /full member report body/);
  assert.doesNotMatch(pretty.textContent, /untrusted_report/);
});

test('a report without a duplicate summary stays readable when opening the notice', () => {
  const doc=docForTest();
  const view=report=>{
    const payload=JSON.stringify({kind:'member_message_completion',status:'completed',untrusted_report:report});
    const article=messageNode(doc,{event_id:'report-only',seq:1,message:{role:'user',content:payload},injection:{origin:'team_message'}});
    return descendants(article).find(node=>node.className==='tool-card-pretty system-notice-pretty');
  };
  const short=view('验证完成 <img src=x>');
  assert.equal(short.textContent.split('验证完成').length,2);
  assert.ok(!descendants(short).some(node=>['DETAILS','IMG'].includes(node.tagName)));
  const long=view('开始'+ '文'.repeat(1021)+'📌'.repeat(4)+'末尾');
  assert.match(long.textContent,/开始/);
  assert.doesNotMatch(long.textContent,/末尾|�/);
  const details=descendants(long).find(node=>node.className==='system-notice-report');
  const preview=descendants(long).find(node=>node.tagName==='PRE'&&node.textContent.startsWith('开始'));
  details.open=true;
  details.dispatch('toggle');
  assert.equal(preview.hidden,true);
  assert.match(long.textContent,/📌末尾/);
  details.open=false;
  details.dispatch('toggle');
  assert.equal(preview.hidden,false);
});

test('completion notice JSON renders sections and switches between readable view and raw JSON', () => {
  const doc = docForTest();
  const payload = JSON.stringify({
    notice_version: 1, completion_id:'11111111-1111-4111-8111-111111111111',
    team_id:'22222222-2222-4222-8222-222222222222', member_id:'33333333-3333-4333-8333-333333333333',
    run_id:'44444444-4444-4444-8444-444444444444', task_id:'55555555-5555-4555-8555-555555555555',
    status:'failed', summary:'编译失败\n\n- 缺少依赖', error_code:'timeout', error_kind:'provider',
  });
  const article = messageNode(doc, {event_id:'event-json', seq:3,
    message:{role:'user', content:payload}, injection:{origin:'team_completion'}});
  const head = descendants(article).find(child => child.className === 'msg-head system-notice-head');
  assert.doesNotMatch(head.textContent, /序号 3/, 'collapsed notice hides seq/time');
  const toolbar = descendants(article).find(child => child.className.includes('system-notice-toolbar'));
  assert.match(toolbar.textContent, /通知记录 · 序号 3/);
  const pretty = descendants(article).find(child => child.className === 'tool-card-pretty system-notice-pretty');
  assert.ok(pretty);
  for (const value of ['通知', '结果', '失败', '错误', 'timeout', 'provider',
    '成员摘要', '编译失败', 'completion_id', '11111111-1111-4111-8111-111111111111']) {
    assert.ok(pretty.textContent.includes(value), value);
  }
  assert.doesNotMatch(pretty.textContent, /不可信/);
  assert.doesNotMatch(pretty.textContent, /notice_version|error_kind_truncated/);
  const toggle = descendants(article).find(child => child.className === 'tool-raw-toggle');
  const raw = descendants(article).find(child => child.className === 'tool-pretty-pre system-notice-raw');
  assert.ok(toggle && raw);
  assert.equal(raw.hidden, true);
  toggle.onclick({stopPropagation(){}});
  assert.equal(raw.hidden, false);
  assert.equal(pretty.hidden, true);
  assert.equal(toggle.textContent, '可读视图');
  assert.match(raw.textContent, /"notice_version":1/);
  assert.match(raw.textContent, /"error_code":"timeout"/);
});

test('structured notice cards are scoped to the injection origin', () => {
  const doc = docForTest();
  const completion = JSON.stringify({notice_version:1, status:'completed', summary:'x'});
  const job = messageNode(doc, {event_id:'job-json', seq:1,
    message:{role:'user', content:completion}, injection:{origin:'job_completion'}});
  assert.equal(descendants(job).some(child => child.className === 'tool-card-pretty system-notice-pretty'), false);
  assert.match(job.textContent, /notice_version/, 'foreign payload stays plain text');
  const forged = messageNode(doc, {event_id:'team-json', seq:2,
    message:{role:'user', content:completion}, injection:{origin:'team_message'}});
  assert.equal(descendants(forged).some(child => child.className === 'tool-card-pretty system-notice-pretty'), false);
  const manual = messageNode(doc, {event_id:'manual-json', seq:3,
    message:{role:'user', content:JSON.stringify({manual_notice_version:1, producer:'manual_member_invoke',
      status:'completed', summary:'x'})}, injection:{origin:'team_manual_completion'}});
  assert.ok(descendants(manual).some(child => child.className === 'tool-card-pretty system-notice-pretty'));
});

test('truncated error fields are marked in the readable view', () => {
  const doc = docForTest();
  const payload = JSON.stringify({notice_version:1, status:'failed', summary:'x',
    error_code:'x'.repeat(256), error_kind:'provider', error_code_truncated:true});
  const article = messageNode(doc, {event_id:'event-trunc', seq:1,
    message:{role:'user', content:payload}, injection:{origin:'team_completion'}});
  const pretty = descendants(article).find(child => child.className === 'tool-card-pretty system-notice-pretty');
  assert.ok(pretty);
  assert.match(pretty.textContent, /已截断/);
});

test('completion notice IDs are XSS-safe text and capability states never add automatic actions', async t => {
  const f = fixture(t, {recent:[row({id:'comp-xss', notice_input_id:'notice-1', summary:'<img src=x>'})]});
  assert.equal(await f.view.load(), true);
  assert.equal(f.calls.some(call => call.method === 'team.completion.list'), false);
  const card = f.node('settings-team-activity-completions').children[0];
  assert.match(card.textContent, /notice-1/);
  assert.equal(descendants(card).some(node => ['IMG','SCRIPT'].includes(node.tagName)), false);
  // Reading completion history needs an explicit click; the card itself has no
  // action and no auto-refresh path.
  assert.equal(descendants(card).some(node => node.tagName === 'BUTTON'), false);
});

test('completion cards load the full report once only after explicit expansion', async t => {
  const modern = row({id:'comp-report', has_full_report:true});
  const legacy = row({id:'comp-legacy'});
  const f = fixture(t, {recent:[modern, legacy]});
  assert.equal(await f.view.load(), true);
  f.node('settings-team-completion-refresh').onclick();
  await until(() => f.calls.some(call => call.method === 'team.completion.list'), 'completion list');
  await until(() => !f.view.isCompletionBusy(), 'completion list settle');
  const list = f.node('settings-team-completion-list');
  const entries = descendants(list).filter(node => node.tagName === 'DETAILS'
    && node.className === 'settings-team-completion-report');
  assert.equal(entries.length, 1, 'legacy rows without a report expose no entry');
  const entry = entries[0];
  assert.equal(entry.open, undefined);
  assert.match(entry.children[0].textContent, /查看完整报告/);
  const body = descendants(entry).find(node => node.tagName === 'PRE');
  assert.equal(body.textContent, '');
  assert.equal(f.calls.some(call => call.method === 'team.completion.report'), false);
  entry.open = true;
  entry.dispatch('toggle');
  await until(() => f.calls.some(call => call.method === 'team.completion.report'), 'report fetch');
  await settle();
  assert.equal(f.calls.filter(call => call.method === 'team.completion.report').length, 1);
  const call = f.calls.find(item => item.method === 'team.completion.report');
  assert.deepEqual(call.params, {session_id:'session-1', completion_id:'comp-report'});
  assert.match(body.textContent, /full report/);
  assert.match(body.textContent, /<img src=x/);
  assert.equal(descendants(entry).some(node => node.tagName === 'IMG'), false);
  entry.dispatch('toggle');
  await settle();
  assert.equal(f.calls.filter(call => call.method === 'team.completion.report').length, 1,
    'reopening the same report must not fetch it again');
});

test('completion cards omit the report entry when the capability is absent', async t => {
  const f = fixture(t, {recent:[row({id:'comp-report', has_full_report:true})]});
  f.state.capabilities.delete('team.completion.report');
  assert.equal(await f.view.load(), true);
  f.node('settings-team-completion-refresh').onclick();
  await until(() => f.calls.some(call => call.method === 'team.completion.list'), 'completion list');
  await until(() => !f.view.isCompletionBusy(), 'completion list settle');
  const list = f.node('settings-team-completion-list');
  assert.equal(descendants(list).some(node => node.tagName === 'DETAILS'
    && node.className === 'settings-team-completion-report'), false);
  assert.equal(f.calls.some(call => call.method === 'team.completion.report'), false);
});

test('explicit completion list validates optional notice_input_id and never auto-retries', async t => {
  const good = [row({id:'comp-good', notice_input_id:'notice-good'})];
  const f = fixture(t, {recent:good});
  assert.equal(await f.view.load(), true);
  f.node('settings-team-completion-refresh').onclick();
  await until(() => f.calls.some(call => call.method === 'team.completion.list'), 'first list');
  await until(() => !f.view.isCompletionBusy(), 'first list settle');
  assert.match(f.node('settings-team-completion-list').textContent, /notice-good/);
  assert.equal(f.calls.filter(call => call.method === 'team.completion.list').length, 1);
  const beforeRows = f.view.completionRows().length;
  let expectedCalls = 1;
  for (const invalid of [42, {}, '', 'x'.repeat(257)]) {
    f.setList([row({id:'comp-invalid', notice_input_id:invalid})]);
    f.node('settings-team-completion-refresh').onclick();
    expectedCalls++;
    await until(() => f.calls.filter(call => call.method === 'team.completion.list').length === expectedCalls, 'invalid list');
    await until(() => !f.view.isCompletionBusy(), 'invalid list settle');
    assert.equal(f.view.completionRows().length, beforeRows, 'invalid rows must not replace valid rows');
    assert.match(f.node('settings-team-completion-status').textContent, /格式异常/);
    await settle();
    assert.equal(f.calls.filter(call => call.method === 'team.completion.list').length, expectedCalls, 'no automatic retry');
  }
});
