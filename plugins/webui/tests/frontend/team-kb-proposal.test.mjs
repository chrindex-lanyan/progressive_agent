import test from 'node:test';
import assert from 'node:assert/strict';
import {Node} from './fake-dom.mjs';
import {createState} from '../../static/state.mjs';
import {
  createTeamView, TEAM_CAPABILITIES, TEAM_MEMBER_TOOLS_CAPABILITY,
  TEAM_MEMBER_KB_PROPOSAL_CAPABILITY, TEAM_TASK_INVOKE_CAPABILITY,
  teamMemberKbProposalStatus, teamMemberKbProposalEnabled,
} from '../../static/views/team.mjs';

const TOOLS = TEAM_MEMBER_TOOLS_CAPABILITY;
const PROPOSAL = TEAM_MEMBER_KB_PROPOSAL_CAPABILITY;
const TASK = TEAM_TASK_INVOKE_CAPABILITY;
const MEMBER = {id:'member-1', team_id:'team-1', name:'Worker', role:'member', status:'active', context:'', revision:1};
const LEADER = {id:'leader', team_id:'team-1', name:'Lead', role:'leader', status:'active', context:'', revision:1};

function fixture(t, {systemProposal = true, teamProposal = true, dropTeamProposal = false,
  systemTools = true, teamTools = true, taskTools = true} = {}) {
  const nodes = new Map();
  const node = id => {
    if (!nodes.has(id)) {
      const created = new Node('div');
      Object.assign(created, {value:'', disabled:false, hidden:false, checked:false, open:false, maxLength:0});
      nodes.set(id, created);
    }
    return nodes.get(id);
  };
  const selectors = new Map([
    ['#settings-team-notice', node('team-notice')],
    ['label[for="settings-team-invoke-tools"]', node('invoke-tools-label')],
    ['label[for="settings-team-task-tools"]', node('task-tools-label')],
    ['#settings-team-activity-tools-section > h4', node('activity-tools-heading')],
    ['label[for="settings-team-invoke-member"]', node('invoke-member-label')],
    ['label[for="settings-team-invoke-input"]', node('invoke-input-label')],
    ['#settings-team-members-details > summary', node('members-summary')],
  ]);
  const originalDocument = Object.getOwnPropertyDescriptor(globalThis, 'document');
  Object.defineProperty(globalThis, 'document', {configurable:true, value:{
    createElement:tag => new Node(tag), createElementNS:(_ns, tag) => new Node(tag),
    createTextNode:value => new Node('#text', String(value)),
    getElementById:id => node(id), activeElement:null,
    querySelector:selector => selectors.get(selector) ?? null,
  }});
  t.after(() => { if (originalDocument) Object.defineProperty(globalThis, 'document', originalDocument); else delete globalThis.document; });
  const state = createState();
  state.authenticated = true;
  state.session = {id:'session-1'};
  state.capabilities = new Set([...TEAM_CAPABILITIES, TASK]);
  if (systemTools) state.capabilities.add(TOOLS);
  if (systemProposal) state.capabilities.add(PROPOSAL);
  const calls = [];
  const rpc = {async call(method, params) {
    calls.push({method, params});
    if (method === 'team.get') return {
      session_id:'session-1', team:{id:'team-1', name:'Team'}, leader:LEADER, members:[LEADER, MEMBER],
      tasks:[{id:'task-1', team_id:'team-1', subject:'Subject', description:'canonical',
        status:'in_progress', assignment_mode:'manual', tools:taskTools, owner_member_id:'member-1',
        blocked_by:[], write_scopes:[], priority:0, revision:3, created_at:'now', updated_at:'now'}],
      board:{entries:[],locks:[]}, plan:{session_id:'session-1', revision:1, items:[]},
      capabilities:{single_turn:true, tools:teamTools, auto_dispatch:false, queue_stealing:false,
        await:false, auto_wake:false, task_invoke:true,
        ...(dropTeamProposal ? {} : {kb_proposal:teamProposal})},
      activity:{members:[], active_dispatches:[], active_runs:[], recent_completions:[], recent_tools:[]},
    };
    if (method === 'team.message.list') return [];
    if (method === 'team.member.invoke') return {mode:'tool_loop', tools:true, output:'done'};
    throw new Error('unexpected ' + method);
  }};
  const view = createTeamView(state, {rpc, onStatus:() => {}});
  return {state, view, calls, node, caps:() => node('settings-team-capabilities').textContent};
}
async function load(f) { assert.equal(await f.view.load(), true); return f; }

test('member KB proposal capability is independent tri-state and requires the existing tools gate', () => {
  assert.equal(TEAM_CAPABILITIES.includes(PROPOSAL), false);
  const ready = {capabilities:new Set([TOOLS, PROPOSAL])};
  const old = {capabilities:new Set([TOOLS])};
  assert.equal(teamMemberKbProposalStatus(ready, {capabilities:{tools:true,kb_proposal:true}}), 'ready');
  assert.equal(teamMemberKbProposalStatus(old, {capabilities:{tools:true}}), 'legacy');
  assert.equal(teamMemberKbProposalStatus(old, {capabilities:{tools:true,kb_proposal:false}}), 'legacy');
  for (const [state, data] of [
    [ready, {capabilities:{tools:true}}],
    [ready, {capabilities:{tools:true,kb_proposal:false}}],
    [old, {capabilities:{tools:true,kb_proposal:true}}],
  ]) assert.equal(teamMemberKbProposalStatus(state, data), 'mismatch');
  assert.equal(teamMemberKbProposalEnabled(ready, {capabilities:{tools:true,kb_proposal:true}}), true);
  assert.equal(teamMemberKbProposalEnabled(ready, {capabilities:{tools:false,kb_proposal:true}}), false);
  assert.equal(teamMemberKbProposalEnabled(old, {capabilities:{tools:true,kb_proposal:true}}), false);
});
