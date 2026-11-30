import test from 'node:test';
import assert from 'node:assert/strict';
import {Node,descendants} from './fake-dom.mjs';
import {context,createState} from '../../static/state.mjs';
import {
  createTeamView, TEAM_CAPABILITIES, TEAM_TASK_INVOKE_CAPABILITY,
  canonicalTaskInput, teamTaskInvokeStatus, teamTaskInvokeSupported,
} from '../../static/views/team.mjs';

const CAP = TEAM_TASK_INVOKE_CAPABILITY;
const BASE = [...TEAM_CAPABILITIES];
const LEADER = {id:'leader', team_id:'team-1', name:'Lead', role:'leader', status:'active', context:'', revision:1};
const MEMBER = {id:'member-1', team_id:'team-1', name:'Worker', role:'member', status:'active', context:'', revision:1};
const OTHER = {id:'member-2', team_id:'team-1', name:'Other', role:'member', status:'active', context:'', revision:1};

function task(overrides = {}) {
  return {id:'task-1', team_id:'team-1', subject:' Subject ', description:' description\n',
    status:'in_progress', assignment_mode:'manual', tools:false, owner_member_id:'member-1',
    blocked_by:[], write_scopes:[], priority:0, revision:3, created_at:'now', updated_at:'now', ...overrides};
}
function initialTasks() {
  return [
    task(),
    task({id:'task-tools', subject:'Tools task', description:'', tools:true, revision:4}),
    task({id:'task-other', owner_member_id:'member-2'}),
    task({id:'task-auto', assignment_mode:'auto'}),
    task({id:'task-pending', status:'pending'}),
    task({id:'task-done', status:'completed'}),
    task({id:'task-no-mode', assignment_mode:undefined}),
    task({id:'task-no-revision', revision:undefined}),
    task({id:'task-negative-revision', revision:-1}),
  ];
}
function fixture(t, {systemTask = true, teamTask = true, dropTeamTask = false,
  toolsReady = true, completionList = false, clock, tasks = initialTasks()} = {}) {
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
    createElement:tag => new Node(tag), createElementNS:(_ns, tag) => new Node(tag),
    createTextNode:value => new Node('#text', String(value)),
    getElementById:id => node(id), activeElement:null,
  }});
  t.after(() => { if (original) Object.defineProperty(globalThis, 'document', original); else delete globalThis.document; });
  const state = createState();
  state.authenticated = true;
  state.session = {id:'session-1'};
  state.capabilities = new Set(BASE);
  if (systemTask) state.capabilities.add(CAP);
  if (toolsReady) state.capabilities.add('team.member.tools');
  if (completionList) state.capabilities.add('team.completion.list');
  state.capabilities.add('tasknode.reminder.configure');
  let currentTasks = tasks.map(item => ({...item}));
  const handlers = new Map();
  let freshPatch = null, getCalls = 0;
  const calls = [], invokeCalls = [];
  const renderView = () => ({
    session_id:'session-1', team:{id:'team-1', name:'Team'}, leader:LEADER,
    members:[LEADER, MEMBER, OTHER], tasks:currentTasks.map(item => ({...item})),
    board:{entries:[],locks:[]}, plan:{session_id:'session-1', revision:1, items:[], reminder_interval_sec:120},
    capabilities:{single_turn:true, tools:toolsReady, auto_dispatch:false, queue_stealing:false,
      await:false, auto_wake:false, ...(dropTeamTask ? {} : {task_invoke:teamTask})},
  });
  const rpc = {async call(method, params) {
    calls.push({method, params});
    if (handlers.has(method)) return handlers.get(method)(params);
    if (method === 'team.get') {
      getCalls++;
      const view = renderView();
      return freshPatch && getCalls >= 2 ? freshPatch(view) : view;
    }
    if (method === 'team.message.list') return [];
    if (method === 'team.member.invoke') {
      invokeCalls.push({...params});
      if (params.task_id) {
        currentTasks = currentTasks.map(item => item.id === params.task_id
          ? {...item, status:'completed', owner_member_id:null, revision:(Number(item.revision) || 0) + 1} : item);
      }
      return {mode:'single_turn', tools:params.tools === true,
        run:{id:'run-1', status:'running', tools:params.tools === true}};
    }
    if (method === 'team.member.stop') return {id:params.member_id, status:'stopped'};
    throw new Error('unexpected ' + method);
  }};
  const view = createTeamView(state, {rpc, clock, onStatus:(value, kind) => { node('status-capture').textContent = String(value); node('status-capture').dataset.kind = String(kind || ''); }});
  return {state, view, calls, invokeCalls, node, handlers,
    getCalls:() => getCalls,
    setTasks(next) { currentTasks = next.map(item => ({...item})); },
    setFreshPatch(next) { freshPatch = next; },
    status:() => node('status-capture').textContent,
  };
}
async function until(predicate, label = 'condition') {
  for (let i = 0; i < 120; i++) { if (predicate()) return; await new Promise(resolve => setTimeout(resolve, 0)); }
  assert.fail('timed out waiting for ' + label);
}
async function settle(n = 40) { for (let i = 0; i < n; i++) await new Promise(resolve => setTimeout(resolve, 0)); }
function chooseMember(f, id) {
  const select = f.node('settings-team-invoke-member');
  select.value = id;
  select.onchange?.();
}
function chooseTask(f, id) {
  const select = f.node('settings-team-task-invoke-select');
  assert.ok(select, 'task selector must exist');
  select.value = id;
  select.onchange?.();
}
function clickInvoke(f) { f.node('settings-team-invoke').onclick(); }
function taskValues(f) {
  return descendants(f.node('settings-team-task-invoke-select'))
    .filter(node => node.tagName === 'OPTION').map(node => node.value);
}

test('task invoke capability is independent, tri-state, and canonical task_input does not trim', () => {
  assert.equal(TEAM_CAPABILITIES.includes(CAP), false);
  const sys = {capabilities:new Set([...BASE, CAP])};
  const old = {capabilities:new Set(BASE)};
  assert.equal(teamTaskInvokeStatus(sys, {capabilities:{task_invoke:true}}), 'ready');
  assert.equal(teamTaskInvokeStatus(old, {capabilities:{}}), 'legacy');
  assert.equal(teamTaskInvokeStatus(old, {capabilities:{task_invoke:false}}), 'legacy');
  assert.equal(teamTaskInvokeStatus(sys, {capabilities:{task_invoke:false}}), 'mismatch');
  assert.equal(teamTaskInvokeStatus(sys, {capabilities:{}}), 'mismatch');
  assert.equal(teamTaskInvokeStatus(old, {capabilities:{task_invoke:true}}), 'mismatch');
  assert.equal(teamTaskInvokeSupported(sys, {capabilities:{task_invoke:true}}), true);
  assert.equal(teamTaskInvokeSupported(sys, {capabilities:{task_invoke:false}}), false);
  assert.equal(canonicalTaskInput(' Subject ', ''), ' Subject ');
  assert.equal(canonicalTaskInput(' Subject ', ' description\n'), ' Subject \n\n description\n');
  assert.equal(canonicalTaskInput('s', 'd'), 's\n\nd');
});



function manualClock() {
  let next = 0;
  const timers = new Map();
  return {
    setTimeout(callback) { timers.set(++next, callback); return next; },
    clearTimeout(id) { timers.delete(id); },
    flush() { const queued = [...timers.values()]; timers.clear(); queued.forEach(fn => fn()); },
    pending: () => timers.size,
  };
}
const activityEvent = {session_id:'session-1', kind:'run', status:'completed'};
