import test from 'node:test';
import assert from 'node:assert/strict';
import {teamSupported} from '../../static/state.mjs';
import {TEAM_TASK_REDISPATCH_CAPABILITY,taskRedispatchSupported} from '../../static/views/team.mjs';

test('a Core with basic team support can display the team without optional actions', () => {
  const state = {authenticated:true, capabilities:new Set(['team.get', 'team.message.list'])};
  assert.equal(teamSupported(state), true);
  assert.equal(taskRedispatchSupported(state), false);
  state.capabilities.add(TEAM_TASK_REDISPATCH_CAPABILITY);
  assert.equal(taskRedispatchSupported(state), true);
});
