import test from 'node:test';
import assert from 'node:assert/strict';
import {Node,descendants} from './fake-dom.mjs';
import {createState,TEAM_CAPABILITIES} from '../../static/state.mjs';
import {createTeamView} from '../../static/views/team.mjs';

function deferred() {
  let resolve;
  const promise = new Promise(done => { resolve = done; });
  return {promise, resolve};
}
const settle = () => new Promise(resolve => setImmediate(resolve));
const snapshot = label => ({session_id:'A',
  members:[{id:'m1', name:label, role:'member', status:'active'}],
  tasks:[{id:'t1', subject:'Task', status:'completed'}],
  activity:{members:[], active_dispatches:[], active_runs:[], recent_completions:[]},
  capabilities:{single_turn:true},
});

function fixture(t, fn, modern = true) {
  const nodes = new Map();
  const node = id => {
    if (!nodes.has(id)) nodes.set(id, Object.assign(new Node('div'), {value:'', open:false}));
    return nodes.get(id);
  };
  const document = globalThis.document;
  globalThis.document = {getElementById:node, createElement:tag => new Node(tag)};
  t.after(() => { if (document) globalThis.document = document; else delete globalThis.document; });
  const state = createState();
  state.authenticated = true;
  state.session = {id:'A'};
  state.data = {session:state.session, metadata:{lifecycle:'active'}, configuration:{ready:true}, controls:{}};
  state.capabilities = new Set(TEAM_CAPABILITIES);
  if (modern) state.capabilities.add('team.completion.list');
  const timers = new Map();
  let lastTimer = 0;
  const clock = {setTimeout(callback) { timers.set(++lastTimer, callback); return lastTimer; }, clearTimeout(id) { timers.delete(id); }};
  const calls = [];
  const rawCalls = [];
  const rpc = {async call(method, params) { calls.push(method); rawCalls.push({method, params}); return fn(method, params); }};
  return {state, view:createTeamView(state,{rpc,clock}), node, calls, rawCalls, timers,
    tick() { for (const [id,fn] of [...timers]) { timers.delete(id); fn(); } }};
}

test('team first opens read-only, renders metrics before the messages request settles, and refreshes stale data only when open', async t => {
  const messages = deferred();
  const f = fixture(t, method => method === 'team.get' ? snapshot('Member') : messages.promise);
  f.view.syncSession(false);
  assert.deepEqual(f.calls, []);
  f.view.syncSession(true);
  f.view.syncSession(true);
  await settle();
  assert.deepEqual(f.calls, ['team.get','team.message.list']);
  assert.match(f.node('session-team-metrics').textContent, /在用成员 1.*运行中 0.*最近结果 0 条/);
  messages.resolve([]);
  await settle();
  f.view.syncSession(false);
  assert.equal(f.view.noteActivity({session_id:'A', kind:'run'}), true);
  assert.equal(f.timers.size, 0);
  f.view.syncSession(true);
  assert.equal(f.timers.size, 1);
  f.tick();
  await settle();
  assert.deepEqual(f.calls, ['team.get','team.message.list','team.get','team.message.list']);
});

test('same session ID after a connection epoch change clears drafts and rejects a delayed snapshot', async t => {
  const old = deferred();
  let loads = 0;
  const f = fixture(t, method => method === 'team.get' ? (++loads === 1 ? old.promise : snapshot('New')) : []);
  f.view.syncSession(true);
  f.state.connectionEpoch++;
  f.view.syncSession(true);
  await settle();
  old.resolve(snapshot('Old'));
  await settle();
  assert.equal(f.view.data().members[0].name, 'New');
  assert.deepEqual(f.calls, ['team.get','team.get','team.message.list']);
});

test('the roster marks only explicitly read-only members', async t => {
  const team = snapshot('Inherited');
  team.members.push({id:'m2', name:'Reviewer', role:'member', status:'active', read_only:true});
  const f = fixture(t, method => method === 'team.get' ? team : []);
  f.view.syncSession(true);
  await settle();
  const rows = descendants(f.node('settings-team-members')).filter(n => n.dataset?.memberId && n.tagName === 'DETAILS');
  assert.equal(rows.length, 2);
  assert.doesNotMatch(rows.find(n => n.dataset.memberId === 'm1').textContent, /只读/);
  assert.match(rows.find(n => n.dataset.memberId === 'm2').textContent, /只读/);
});

test('old Core renders members and tasks without interpreting unavailable metrics as zero', async t => {
  const f = fixture(t, method => method === 'team.get' ? snapshot('Old Core') : [], false);
  f.view.syncSession(true);
  await settle();
  assert.match(f.node('session-team-metrics').textContent, /在用成员 1.*运行中 —.*最近结果 —/);
  assert.equal(f.node('settings-team-activity-details').hidden, true);
  assert.deepEqual(f.calls, ['team.get','team.message.list']);
});

test('a locked tool list or a busy session leaves the team toggle unchanged', async t => {
  let code = 'team_tools_protected_continuation';
  const f = fixture(t, method => {
    if (method === 'team.get') return {...snapshot('Existing member'), enabled:false};
    if (method === 'team.mode.set') throw Object.assign(new Error('conflict'), {data:{code}});
    return [];
  });
  f.state.capabilities.add('team.mode.set');
  f.state.capabilities.add('session.settings.live');
  f.state.data.active_run_id = 'r';
  f.view.syncSession(true);
  await settle();
  const mode = f.node('settings-team-mode');
  for (const [reason, message] of [
    ['team_tools_protected_continuation', /开关未更改；请新建会话/],
    ['team_mode_busy', /请等待结束后再切换/],
  ]) {
    code = reason;
    mode.checked = true;
    mode.onchange();
    await settle();
    assert.equal(mode.checked, false);
    assert.equal(mode.disabled, false);
    assert.match(f.node('settings-team-status').textContent, message);
    assert.doesNotMatch(f.node('settings-team-status').textContent, /已保存/);
  }
});

test('team mode is explicit, server-sourced and leaves existing members readable', async t => {
  let enabled = false;
  const writes = [];
  const f = fixture(t, (method, params) => {
    if (method === 'team.get') return {...snapshot('Existing member'), enabled};
    if (method === 'team.mode.set') {
      writes.push(params);
      enabled = params.enabled;
      return {session_id:params.session_id, enabled, ...(enabled ? {notice_queued:true} : {})};
    }
    return [];
  });
  f.state.capabilities.add('team.mode.set');
  f.view.syncSession(true);
  await settle();
  const mode = f.node('settings-team-mode');
  assert.equal(mode.checked, false);
  assert.equal(mode.disabled, false);
  assert.equal(f.node('settings-team-mode-field').hidden, false);
  mode.checked = true;
  mode.onchange();
  assert.equal(mode.disabled, true);
  assert.equal(mode.checked, false, 'do not present an optimistic selection');
  await settle();
  assert.equal(mode.checked, true);
  assert.match(f.node('settings-team-status').textContent, /已启用团队（下轮生效）/);
  mode.checked = false;
  mode.onchange();
  await settle();
  assert.equal(mode.checked, false);
  assert.equal(f.node('settings-team-status').textContent, '已关闭团队');
  assert.deepEqual(writes, [{session_id:'A', enabled:true}, {session_id:'A', enabled:false}]);
  assert.equal(f.view.data().members[0].name, 'Existing member');
  assert.equal(f.node('settings-team-member-create').onclick, undefined);
  assert.equal(f.node('settings-team-task-save').onclick, undefined);
  assert.equal(f.node('settings-team-message-send').onclick, undefined);
});

test('the team toggle tracks run and control changes without changing the legacy request or hiding admitted work', async t => {
  let enabled = true;
  const writes = [];
  const f = fixture(t, (method, params) => {
    if (method === 'team.get') return {...snapshot('Existing member'), enabled, tasks:[{id:'admitted',subject:'Admitted work',status:'in_progress'}]};
    if (method === 'team.mode.set') {
      writes.push(params); enabled = params.enabled;
      return {session_id:params.session_id, enabled, changed:true, notice_queued:false};
    }
    return [];
  });
  f.state.capabilities.add('team.mode.set');
  f.view.syncSession(true);await settle();
  const mode = f.node('settings-team-mode');
  assert.equal(mode.disabled, false);
  f.state.data.active_run_id = 'r';f.view.syncSession(true);
  assert.equal(mode.disabled, true);
  assert.match(f.node('settings-team-mode-note').textContent, /运行期间不可切换/);
  mode.checked = false;mode.onchange();assert.deepEqual(writes, []);
  f.state.capabilities.add('session.settings.live');f.view.syncSession(true);
  assert.equal(mode.disabled, false);
  for (const flag of ['control_persistence_pending','management_pending']) {
    f.state.data[flag] = true;f.view.syncSession(true);
    assert.equal(mode.disabled, true);
    mode.checked = false;mode.onchange();assert.deepEqual(writes, []);
    f.state.data[flag] = false;
  }
  f.state.data.controls.needs_review = true;f.view.syncSession(true);
  assert.equal(mode.disabled, false, 'unknown-outcome protection is for model and thinking, not team mode');
  mode.checked = false;mode.onchange();await settle();
  assert.deepEqual(writes, [{session_id:'A', enabled:false}]);
  assert.equal(mode.checked, false);
  assert.equal(f.node('settings-team-status').textContent, '已关闭团队');
  assert.deepEqual(f.calls, ['team.get','team.message.list','team.mode.set','team.get','team.message.list']);
  assert.equal(f.view.data().members[0].name, 'Existing member');
  assert.equal(f.view.data().tasks[0].status, 'in_progress');
});

test('team mode fails closed on archived sessions and rejects a delayed save from another session generation', async t => {
  const pending = deferred();
  const f = fixture(t, (method, params) => {
    if (method === 'team.mode.set') return pending.promise;
    if (method === 'team.get') return {...snapshot(params.session_id), session_id:params.session_id, enabled:false};
    return [];
  });
  f.state.capabilities.add('team.mode.set');
  f.view.syncSession(true);
  await settle();
  const mode = f.node('settings-team-mode');
  f.state.data.metadata.lifecycle = 'archived';
  f.view.render();
  assert.equal(mode.disabled, true);
  mode.checked = true;
  mode.onchange();
  assert.equal(f.calls.includes('team.mode.set'), false);
  f.state.data.metadata.lifecycle = 'active';
  f.view.render();
  mode.checked = true;
  mode.onchange();
  f.state.session = {id:'B'};
  f.view.syncSession(true);
  await settle();
  pending.resolve({session_id:'A', enabled:true});
  await settle();
  assert.equal(mode.checked, false);
  assert.equal(f.view.data().session_id, 'B');
  assert.equal(f.view.data().members[0].name, 'B');
});


test('member stop is confirmed, member-only, and refreshes the roster', async t => {
  let loads = 0;
  const f = fixture(t, method => {
    if (method === 'team.get') {
      loads++;
      const view = snapshot('Worker');
      view.leader = {id:'leader', name:'Lead', role:'leader', status:'active'};
      view.members = [view.leader, ...view.members];
      return view;
    }
    return [];
  });
  f.state.capabilities.add('team.member.stop');
  const confirms = [];
  const original = globalThis.confirm;
  globalThis.confirm = message => { confirms.push(message); return true; };
  t.after(() => { if (original) globalThis.confirm = original; else delete globalThis.confirm; });
  f.view.syncSession(true);
  await settle();
  const list = f.node('settings-team-members');
  const buttons = descendants(list).filter(node => node.tagName === 'BUTTON'
    && node.className === 'team-member-stop');
  assert.equal(buttons.length, 1, 'the leader must not get a stop button');
  buttons[0].click();
  for (let i = 0; i < 30 && (loads < 2 || !f.calls.includes('team.member.stop')); i++) await settle();
  assert.equal(confirms.length, 1);
  assert.match(confirms[0], /只停止该成员，不影响主会话和其他成员/);
  assert.ok(f.calls.includes('team.member.stop'));
  const stopCall = f.rawCalls.find(call => call.method === 'team.member.stop');
  assert.deepEqual(stopCall.params, {session_id:'A', member_id:'m1'});
  assert.ok(loads >= 2, 'a successful stop refreshes the roster');

  // A declined confirmation sends nothing.
  globalThis.confirm = message => { confirms.push(message); return false; };
  f.view.render();
  const next = descendants(f.node('settings-team-members')).find(node => node.tagName === 'BUTTON'
    && node.className === 'team-member-stop');
  next.click();
  await settle();
  assert.equal(f.calls.filter(call => call === 'team.member.stop').length, 1);
});

test('old Core without team.member.stop renders members without a stop action', async t => {
  const f = fixture(t, method => method === 'team.get' ? snapshot('Worker') : []);
  f.view.syncSession(true);
  await settle();
  const list = f.node('settings-team-members');
  assert.equal(descendants(list).some(node => node.tagName === 'BUTTON'
    && node.className === 'team-member-stop'), false);
  assert.equal(f.calls.includes('team.member.stop'), false);
});

test('read-only team view does not offer a stop action that would be dropped', async t => {
  const f = fixture(t, method => method === 'team.get' ? snapshot('Worker') : []);
  f.state.capabilities.add('team.member.stop');
  f.view.syncSession(true);
  await settle();
  assert.ok(descendants(f.node('settings-team-members')).some(node => node.className === 'team-member-stop'));
  f.state.data = {...f.state.data, metadata:{...f.state.data.metadata, lifecycle:'archived'}};
  f.view.render();
  assert.equal(descendants(f.node('settings-team-members')).some(node => node.className === 'team-member-stop'), false);
});

test('missing confirm and failed stop are fail-closed with an enabled retry', async t => {
  let fail = false;
  const f = fixture(t, (method) => {
    if (method === 'team.member.stop' && fail) return Promise.reject(new Error('stop failed'));
    if (method === 'team.get') {
      const view = snapshot('Worker');
      view.leader = {id:'leader', name:'Lead', role:'leader', status:'active'};
      view.members = [view.leader, ...view.members];
      return view;
    }
    return [];
  });
  f.state.capabilities.add('team.member.stop');
  const original = globalThis.confirm;
  t.after(() => { if (original) globalThis.confirm = original; else delete globalThis.confirm; });
  f.view.syncSession(true);
  await settle();
  const button = () => descendants(f.node('settings-team-members')).find(node => node.tagName === 'BUTTON'
    && node.className === 'team-member-stop');
  globalThis.confirm = undefined;
  button().click();
  await settle();
  assert.equal(f.calls.includes('team.member.stop'), false);
  assert.notEqual(button().disabled, true);

  globalThis.confirm = () => true;
  fail = true;
  button().click();
  for (let i = 0; i < 20 && !f.calls.includes('team.member.stop'); i++) await settle();
  assert.equal(f.calls.includes('team.member.stop'), true);
  for (let i = 0; i < 20 && button().disabled === true; i++) await settle();
  assert.equal(button().disabled, false);
  assert.match(f.node('settings-team-status').textContent, /操作未完成|stop failed/);
});
