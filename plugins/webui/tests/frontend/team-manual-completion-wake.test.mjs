import test from 'node:test';
import assert from 'node:assert/strict';
import {Node} from './fake-dom.mjs';
import {createState} from '../../static/state.mjs';
import {
  createTeamView, TEAM_CAPABILITIES, TEAM_MANUAL_COMPLETION_WAKE_CAPABILITY,
  TEAM_TASK_INVOKE_CAPABILITY, TEAM_COMPLETION_WAKE_CAPABILITY,
  teamManualCompletionWakeStatus, teamManualCompletionWakeSupported,
} from '../../static/views/team.mjs';

const MANUAL = TEAM_MANUAL_COMPLETION_WAKE_CAPABILITY;
const TASK = TEAM_TASK_INVOKE_CAPABILITY;
const AUTO = TEAM_COMPLETION_WAKE_CAPABILITY;
const BASE = [...TEAM_CAPABILITIES];
const MEMBER = {id:'member-1', team_id:'team-1', name:'Worker', role:'member', status:'active', context:'', revision:1};
const LEADER = {id:'leader', team_id:'team-1', name:'Lead', role:'leader', status:'active', context:'', revision:1};

function fixture(t, {systemManual = true, teamManual = true, dropTeamManual = false,
  systemTask = true, teamTask = true, systemAuto = false, teamAuto = false, withTask = false} = {}) {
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
  if (systemManual) state.capabilities.add(MANUAL);
  if (systemTask) state.capabilities.add(TASK);
  if (systemAuto) state.capabilities.add(AUTO);
  const calls = [];
  const rpc = {async call(method, params) {
    calls.push({method, params});
    if (method === 'team.get') return {
      session_id:'session-1', team:{id:'team-1', name:'Team'}, leader:LEADER, members:[LEADER, MEMBER],
      tasks:withTask ? [{id:'task-1', team_id:'team-1', subject:'Subject', description:'canonical',
        status:'in_progress', assignment_mode:'manual', tools:false, owner_member_id:'member-1',
        blocked_by:[], write_scopes:[], priority:0, revision:3, created_at:'now', updated_at:'now'}] : [],
      board:{entries:[],locks:[]}, plan:{session_id:'session-1', revision:1, items:[]},
      capabilities:{single_turn:true, tools:false, auto_dispatch:false, queue_stealing:false,
        await:false, auto_wake:false, task_invoke:teamTask,
        ...(dropTeamManual ? {} : {manual_completion_wake:teamManual}),
        completion_wake:teamAuto},
    };
    if (method === 'team.message.list') return [];
    throw new Error('unexpected ' + method);
  }};
  const view = createTeamView(state, {rpc, onStatus:() => {}});
  return {state, view, calls, node, caps:() => node('settings-team-capabilities').textContent};
}
async function load(f) { assert.equal(await f.view.load(), true); return f.caps(); }

test('manual completion wake is independent tri-state and not in base TEAM_CAPABILITIES', () => {
  assert.equal(TEAM_CAPABILITIES.includes(MANUAL), false);
  const sys = {capabilities:new Set([...BASE, MANUAL])};
  const old = {capabilities:new Set(BASE)};
  assert.equal(teamManualCompletionWakeStatus(sys, {capabilities:{manual_completion_wake:true}}), 'ready');
  assert.equal(teamManualCompletionWakeStatus(old, {capabilities:{}}), 'legacy');
  assert.equal(teamManualCompletionWakeStatus(old, {capabilities:{manual_completion_wake:false}}), 'legacy');
  assert.equal(teamManualCompletionWakeStatus(sys, {capabilities:{manual_completion_wake:false}}), 'mismatch');
  assert.equal(teamManualCompletionWakeStatus(sys, {capabilities:{}}), 'mismatch');
  assert.equal(teamManualCompletionWakeStatus(old, {capabilities:{manual_completion_wake:true}}), 'mismatch');
  assert.equal(teamManualCompletionWakeSupported(sys, {capabilities:{manual_completion_wake:true}}), true);
  assert.equal(teamManualCompletionWakeSupported(sys, {capabilities:{manual_completion_wake:false}}), false);
  assert.equal(teamManualCompletionWakeSupported(old, {capabilities:{manual_completion_wake:true}}), false);
});
