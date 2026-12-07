import test from 'node:test';
import assert from 'node:assert/strict';
import {Node,descendants} from './fake-dom.mjs';
import {readFileSync} from 'node:fs';
import {createState,TEAM_CAPABILITIES,teamSupported} from '../../static/state.mjs';
import {createTeamView,teamToolsEnabled,TEAM_MEMBER_TOOLS_CAPABILITY} from '../../static/views/team.mjs';

const COMPLETION = 'team.completion.list';
const BASE_CAPS = [...TEAM_CAPABILITIES, 'team.member.tools', COMPLETION];

function fixture(t, caps, handler) {
  const nodes = new Map();
  const node = id => {
    if (!nodes.has(id)) {
      const created = new Node('div');
      Object.assign(created, {value:'', disabled:false, hidden:false, checked:false, open:false, maxLength:0});
      nodes.set(id, created);
    }
    return nodes.get(id);
  };
  const originalDocument = Object.getOwnPropertyDescriptor(globalThis, 'document');
  const originalConfirm = Object.getOwnPropertyDescriptor(globalThis, 'confirm');
  Object.defineProperty(globalThis, 'document', {configurable:true, value:{
    createElement: tag => new Node(tag), createElementNS: (_namespace, tag) => new Node(tag),
    createTextNode: value => new Node('#text', String(value)),
    getElementById: id => node(id), activeElement: null,
  }});
  globalThis.confirm = () => true;
  t.after(() => {
    if (originalDocument) Object.defineProperty(globalThis, 'document', originalDocument); else delete globalThis.document;
    if (originalConfirm) Object.defineProperty(globalThis, 'confirm', originalConfirm); else delete globalThis.confirm;
  });
  const state = createState();
  state.authenticated = true;
  state.session = {id:'session-1'};
  state.capabilities = new Set(caps);
  const calls = [];
  const rpc = {async call(method, params) { calls.push({method, params}); return handler(method, params, calls); }};
  return {state, rpc, calls, node, nodes};
}

async function until(predicate, label = 'condition') {
  for (let i = 0; i < 80; i++) {
    if (predicate()) return;
    await new Promise(resolve => setTimeout(resolve, 0));
  }
  assert.fail('timed out waiting for ' + label);
}

function member(id = 'm1', name = 'Worker') {
  return {id, team_id:'team-1', name, role:'member', status:'active', context:'', revision:1};
}

function activity(overrides = {}) {
  return {
    members:[{member_id:'m1', name:'Worker', state:'idle', active_dispatch_id:null, active_run_id:null, lease_deadline:null}],
    active_dispatches:[],
    active_runs:[],
    recent_completions:[],
    ...overrides,
  };
}

function viewData({tools = true, tasks = [], activity: activityData = activity(), ...overrides} = {}) {
  return {
    session_id:'session-1', team:{id:'team-1'}, leader:{id:'leader-1', name:'Lead', role:'leader', status:'active'},
    members:[member()], tasks, board:{entries:[], locks:[]},
    plan:{session_id:'session-1', revision:1, items:[]},
    capabilities:{single_turn:true, tools, auto_dispatch:false, queue_stealing:false, await:false, auto_wake:false},
    activity:activityData,
    ...overrides,
  };
}

function makeHandler(dataFn, extra = {}) {
  return (method, params, calls) => {
    if (method === 'team.get') return dataFn();
    if (method === 'team.message.list') return [];
    if (extra[method]) return extra[method](params, calls);
    throw new Error('unexpected ' + method);
  };
}

function editButton(f) {
  return descendants(f.node('settings-team-tasks')).find(node => node.tagName === 'BUTTON' && node.textContent === '编辑任务');
}
function lastEditButton(f) {
  const buttons = descendants(f.node('settings-team-tasks')).filter(node => node.tagName === 'BUTTON' && node.textContent === '编辑任务');
  return buttons[buttons.length - 1];
}


test('missing Stage1 fields degrade independently without breaking member/task views', async t => {
  const data = viewData({
    tasks:[{id:'legacy-task', subject:'Legacy', status:'pending', priority:0, revision:1, blocked_by:[], write_scopes:[]}],
    activity:activity({
      active_runs:[{id:'legacy-run', member_id:'m1', status:'running', created_at:'now'}],
    }),
  });
  const f = fixture(t, BASE_CAPS, makeHandler(() => data, {
    'team.member.invoke': () => ({output:'legacy'}),
  }));
  const view = createTeamView(f.state, {rpc:f.rpc, onStatus:() => {}});
  await view.load();
  assert.equal(view.toolsEnabled(), true);
  assert.match(f.node('settings-team-members').textContent, /Worker/);
  assert.match(f.node('settings-team-tasks').textContent, /Legacy/);
  const runText = f.node('settings-team-activity-runs').textContent;
  assert.equal(runText.includes('steps_used='), false);
  assert.equal(runText.includes('工具循环'), false);

  assert.equal(f.node('settings-team-invoke').onclick, undefined);
});


test('recent tools are bounded, sanitized and never show arguments/results/paths', async t => {
  const rows = Array.from({length:25}, (_, index) => ({
    member_id:'m1', run_id:'run-' + index, step_index:index, call_id:'call-' + index,
    tool_name:'<img src=x onerror=alert(1)>', status:'weird-status', effect:'<script>alert(1)</script>',
    created_at:'2026-01-01T00:00:0' + (index % 10),
    arguments:'SECRET-ARGS', result:'SECRET-RESULT', path:'/secret/path', command:'SECRET-CMD',
  }));
  const data = viewData({activity:activity({
    active_runs:[{id:'run-active', member_id:'m1', status:'running', created_at:'now', tools:true,
      steps_used:3, requests_used:4, tools_used:2, active_ms:77}],
    recent_tools:[null, {}, {member_id:'m1'}, {member_id:'m1', run_id:'bad', tool_name:''}, ...rows],
  })});
  const f = fixture(t, BASE_CAPS, makeHandler(() => data));
  const view = createTeamView(f.state, {rpc:f.rpc, onStatus:() => {}});
  await view.load();
  const list = f.node('settings-team-activity-tools');
  const items = descendants(list).filter(node => node.tagName === 'LI');
  assert.equal(items.length, 20);
  const text = list.textContent;
  assert.match(text, /weird-status/);
  assert.match(text, /<img src=x/);
  assert.match(text, /<script>/);
  assert.equal(descendants(list).some(node => node.tagName === 'IMG' || node.tagName === 'SCRIPT'), false);
  assert.equal(text.includes('SECRET-ARGS'), false);
  assert.equal(text.includes('SECRET-RESULT'), false);
  assert.equal(text.includes('SECRET-CMD'), false);
  assert.equal(text.includes('/secret/path'), false);
  const runText = f.node('settings-team-activity-runs').textContent;
  assert.match(runText, /steps_used=3/);
  assert.match(runText, /requests_used=4/);
  assert.match(runText, /tools_used=2/);
  assert.match(runText, /active_ms=77/);
  assert.equal(f.node('settings-team-activity-details').hidden, false);
  const originalWidth = Object.getOwnPropertyDescriptor(globalThis, 'innerWidth');
  globalThis.innerWidth = 438;
  try {
    await view.load();
    assert.equal(f.node('settings-team-invoke-tools-field').hidden, false);
    assert.equal(f.node('settings-team-activity-tools').children.length > 0, true);
    const css = readFileSync(new URL('../../static/styles.css', import.meta.url), 'utf8');
    assert.match(css, /@media\(max-width:700px\)/);
    assert.match(css, /#session-team-panel \.settings-field[^}]*min-width:0/);
  } finally {
    if (originalWidth) Object.defineProperty(globalThis, 'innerWidth', originalWidth);
    else delete globalThis.innerWidth;
  }
});

test('a skip notification refreshes the read-only snapshot without dispatching', async t => {
  let timer;
  const clock = {setTimeout(fn) { timer = fn; return 1; }, clearTimeout() {}};
  const skip = {task_id:'task-1', member_id:'m1', reason:'configuration/unknown_provider', arguments:'SECRET'};
  let skips = [];
  const f = fixture(t, BASE_CAPS, makeHandler(() => viewData({activity:activity({recent_dispatch_skips:skips})})));
  const view = createTeamView(f.state, {rpc:f.rpc, onStatus:() => {}, clock});
  await view.load();
  view.syncSession(true);
  const requests = f.calls.length;
  skips = [skip];
  assert.equal(view.noteActivity({session_id:'unrelated', kind:'dispatch_skip'}, {active:true}), false);
  assert.equal(view.noteActivity({session_id:'session-1', kind:'dispatch_skip'}, {active:true}), true);
  assert.equal(f.calls.length, requests);
  timer();
  const list = f.node('settings-team-dispatch-skip-list');
  await until(() => list.textContent.includes('unknown_provider'), 'candidate skip readback');
  assert.match(list.textContent, /task-1.*Worker.*configuration\/unknown_provider/);
  assert.equal(list.textContent.includes('SECRET'), false);
  assert.equal(f.calls.slice(requests).filter(call => call.method === 'team.get').length, 1);
  assert.ok(f.calls.slice(requests).every(call => ['team.get','team.message.list'].includes(call.method)));
});

test('tool activity events only invalidate through the existing 150ms refresh path', async t => {
  let timer = null;
  const clock = {setTimeout(fn, ms) { timer = {fn, ms}; return 1; }, clearTimeout() {}};
  const f = fixture(t, BASE_CAPS, makeHandler(() => viewData()));
  const view = createTeamView(f.state, {rpc:f.rpc, onStatus:() => {}, clock});
  await view.load();
  view.syncSession(true);
  const before = f.calls.filter(call => call.method === 'team.get').length;
  const accepted = view.noteActivity({session_id:'session-1', kind:'tool', status:'completed',
    tool_name:'file.read', run_id:'run-secret', step_index:2, arguments:'SECRET-ARGS', result:'SECRET-RESULT'}, {active:true});
  assert.equal(accepted, true);
  assert.ok(timer);
  assert.equal(timer.ms, 150);
  assert.equal(f.calls.filter(call => call.method === 'team.get').length, before);
  assert.match(f.node('settings-team-activity-event').textContent, /kind=tool/);
  assert.equal(f.node('settings-team-activity-event').textContent.includes('SECRET-ARGS'), false);
  timer.fn();
  await until(() => f.calls.filter(call => call.method === 'team.get').length === before + 1, 'activity refresh');
});
