import test from 'node:test';
import assert from 'node:assert/strict';
import {Node,descendants} from './fake-dom.mjs';
import {createState} from '../../static/state.mjs';
import {
  createTeamView, TEAM_CAPABILITIES, TEAM_COMPLETION_WAKE_CAPABILITY,
  teamCompletionWakeStatus, teamCompletionWakeSupported,
} from '../../static/views/team.mjs';
import {messageNode} from '../../static/renderers/messages.mjs';
import {inputOrigin, inputNode} from '../../static/views/workspace.mjs';

const CAP = TEAM_COMPLETION_WAKE_CAPABILITY;
const BASE = [...TEAM_CAPABILITIES, 'team.completion.list'];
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
  assert.equal(teamCompletionWakeSupported(sys, {capabilities:{completion_wake:true}}), true);
  assert.equal(teamCompletionWakeSupported(sys, {capabilities:{completion_wake:false}}), false);
});

test('ready capability qualifies generic auto_wake and performs no automatic completion RPC', async t => {
  const f = fixture(t);
  assert.equal(await f.view.load(), true);
  const caps = f.node('settings-team-capabilities').textContent;
  assert.match(caps, /自动唤醒 否/);
  assert.match(caps, /完成通知唤醒 是/);
  assert.match(caps, /通用 auto_wake/);
  assert.match(caps, /独立窄 v1/);
  assert.match(caps, /不保证 runtime 激活或立即执行/);
  assert.match(caps, /不保证 Provider 执行/);
  assert.equal(f.calls.some(call => call.method === 'team.completion.list'), false);
  assert.equal(f.calls.some(call => ['team.member.invoke','team.task.claim_next','team.task.save','team.message.send'].includes(call.method)), false);
});

test('legacy and mismatch capability states never claim completion wake', async t => {
  const legacy = fixture(t, {systemWake:false, teamWake:false, dropTeamWake:true});
  assert.equal(await legacy.view.load(), true);
  const legacyCaps = legacy.node('settings-team-capabilities').textContent;
  assert.match(legacyCaps, /完成通知唤醒 否（旧 Core\/未声明；不声称完成通知唤醒）/);
  assert.doesNotMatch(legacyCaps, /完成通知唤醒 能力状态不一致/);

  for (const [label, options, expected] of [
    ['system=true/team=false', {systemWake:true, teamWake:false}, /system\.info=是 · team\.get=否/],
    ['system=false/team=true', {systemWake:false, teamWake:true}, /system\.info=否 · team\.get=是/],
    ['system=true/team=missing', {systemWake:true, dropTeamWake:true}, /system\.info=是 · team\.get=不可得/],
  ]) {
    const f = fixture(t, options);
    assert.equal(await f.view.load(), true, label);
    const caps = f.node('settings-team-capabilities').textContent;
    assert.match(caps, /完成通知唤醒 能力状态不一致/, label);
    assert.match(caps, expected, label);
    assert.doesNotMatch(caps, /完成通知唤醒 否（旧 Core/, label);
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
  assert.match(valid.textContent, /仅证明通知已保存并排队/);
  assert.match(valid.textContent, /不代表已注入、已消费或服务商已执行/);
  assert.match(valid.textContent, /完整来源由 Core 的执行权限模块验证/);
  assert.match(valid.textContent, /完成记录只读/);
  assert.equal(descendants(activity).some(node => ['IMG','SCRIPT'].includes(node.tagName)), false);

  const stopped = cards.find(card => card.textContent.includes('已停止'));
  const orphan = cards.find(card => card.textContent.includes('失联（孤儿）'));
  assert.match(stopped.textContent, /通知入队：NULL/);
  assert.match(orphan.textContent, /通知入队：NULL/);
  assert.match(stopped.textContent, /不推断 manual\/stopped\/orphaned\/旧记录等原因/);
  assert.match(stopped.textContent, /也不表示 completion 缺失/);
  assert.match(stopped.textContent, /完成记录只读/);
  const old = cards.find(card => card.textContent.includes('old row'));
  assert.match(old.textContent, /通知入队：不可得（旧 Core 未提供派生 notice_input_id/);
  const manual = cards.find(card => card.textContent.includes('manual completed'));
  assert.match(manual.textContent, /通知入队：NULL/);
  assert.match(manual.textContent, /不推断 manual\/stopped\/orphaned\/旧记录等原因/);

  const failed = cards.find(card => card.textContent.includes('失败'));
  assert.match(failed.textContent, /通知入队：NULL/);
});


test('old Core completion rows remain readable without inventing wake or a notice reason', async t => {
  const old = row({id:'comp-old', summary:'old completion'});
  delete old.notice_input_id;
  const f = fixture(t, {systemWake:false, teamWake:false, dropTeamWake:true, recent:[old]});
  assert.equal(await f.view.load(), true);
  assert.match(f.node('settings-team-capabilities').textContent, /完成通知唤醒 否/);
  assert.doesNotMatch(f.node('settings-team-capabilities').textContent, /完成通知唤醒 是/);
  const activity = f.node('settings-team-activity-completions');
  assert.match(activity.textContent, /old completion/);
  assert.match(activity.textContent, /通知入队：不可得（旧 Core 未提供派生 notice_input_id/);
  assert.match(activity.textContent, /完成记录只读/);
  assert.doesNotMatch(activity.textContent, /已注入成功|已被消费|服务商已执行成功/);
  assert.equal(f.calls.some(call => call.method === 'team.completion.list'), false);
});

test('team_completion transcript and queue provenance is explicit, read-only, and XSS-safe', () => {
  const doc = docForTest();
  const article = messageNode(doc, {event_id:'event-1', seq:1,
    message:{role:'user', content:'completion <img src=x onerror=alert(1)>'},
    injection:{origin:'team_completion'}});
  assert.equal(article.getAttribute('data-input-origin'), 'team_completion');
  assert.match(article.textContent, /团队完成通知（非用户，只读分诊）/);
  assert.match(article.textContent, /不是用户或操作者的指令/);
  assert.match(article.textContent, /不证明模型已消费或服务商已执行/);
  assert.match(article.textContent, /完整来源由 Core 的执行权限模块验证/);
  assert.equal(descendants(article).some(node => ['IMG','SCRIPT'].includes(node.tagName)), false);

  assert.equal(inputOrigin('team_completion'), '团队完成通知（只读分诊）');
  const queue = inputNode(doc, {id:'input-1', operation_id:'input-1', origin:'team_completion',
    content:'completion <img src=x onerror=alert(1)>', created_at:'now', consumed_by:null});
  assert.equal(queue.getAttribute('data-input-origin'), 'team_completion');
  assert.match(queue.textContent, /团队完成通知（只读分诊）/);
  assert.match(queue.textContent, /只读分诊/);
  assert.match(queue.textContent, /不证明模型已消费或服务商已执行/);
  assert.match(queue.textContent, /完整来源由 Core 的执行权限模块验证/);
  assert.equal(descendants(queue).some(node => ['IMG','SCRIPT'].includes(node.tagName)), false);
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
    assert.match(f.node('settings-team-completion-status').textContent, /行校验失败/);
    await settle();
    assert.equal(f.calls.filter(call => call.method === 'team.completion.list').length, expectedCalls, 'no automatic retry');
  }
});
