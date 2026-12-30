import test from 'node:test';
import assert from 'node:assert/strict';
import {createState, selectSession, eligibility, SESSION_PERMISSION_SET, LIVE_SESSION_SETTINGS} from '../../static/state.mjs';
import {createActions} from '../../static/actions.mjs';
import {createEvents} from '../../static/events.mjs';
import {RpcError} from '../../static/rpc.mjs';
import {createPermissionControls, createWorkspaceView} from '../../static/views/workspace.mjs';
import {Node, doc} from './fake-dom.mjs';

const first = {id:'first'}, second = {id:'second'};
const mode = {read:'read-only', write:'workspace-write', full:'danger-full-access'};
const configuration = (permission_mode, revision) => ({permission_mode, revision});
function projection(session, storedMode = mode.write, revision = 7) {
  // The UI reads the top-level configuration view, not generic metadata.
  return {session, metadata:{lifecycle:'active', revision:1}, controls:{},
    configuration:{...configuration(storedMode, revision), configured:true, ready:true}};
}
function deferred() {
  let resolve, reject;
  const promise = new Promise((pass, fail) => {resolve = pass; reject = fail;});
  return {promise, resolve, reject};
}
function fixture(t) {
  const nodes = new Map();
  const node = id => {
    if (!nodes.has(id)) nodes.set(id, new Node('div'));
    return nodes.get(id);
  };
  const original = Object.getOwnPropertyDescriptor(globalThis, 'document');
  Object.defineProperty(globalThis, 'document', {configurable:true, value:{...doc,getElementById:node,querySelectorAll:()=>[]}});
  t.after(() => { if(original) Object.defineProperty(globalThis, 'document', original); else delete globalThis.document; });
  const state = createState();
  state.authenticated = true;
  state.capabilities = new Set([SESSION_PERMISSION_SET,'session.submit','session.resume','session.stop']);
  selectSession(state, first);
  state.data = projection(first);
  const calls = [], confirms = [], errors = [];
  let respond = (_, {mode, expected_revision}) => configuration(mode, expected_revision + 1);
  let confirm = () => false, refreshes = 0;
  const select = node('composer-permission-mode');
  select.append(...Object.values(mode).map(value => new Node('option',value)));
  const workspace = createWorkspaceView(state,()=>{});
  const rpc = {call(name,params) {calls.push({name,params});return name===SESSION_PERMISSION_SET?respond(name,params):{};}};
  const onError = (error,target) => {errors.push(error);node(target).textContent=error.message;};
  const refresh = () => refreshes++;
  const render = () => {view.sync();workspace.render();};
  const view = createPermissionControls(state,{rpc,render,refresh,onError,
    confirm(message) {confirms.push(message);return confirm();}});
  const actions = createActions({state,rpc,render,refresh,onError});
  const choose = value => {select.value = value; return view.change();};
  render();
  return {state, node, actions, calls, confirms, errors, select, choose, sync:render, refreshes:() => refreshes,
    warning:node('composer-permission-warning'), note:node('composer-permission-note'), feedback:node('composer-permission-status'),
    respond:fn => { respond = fn; }, confirm:fn => { confirm = fn; }};
}

test('only a committed mode and revision drive the combobox; normal changes send no danger flag', async t => {
  const f = fixture(t);
  assert.equal(f.select.value, mode.write);
  assert.equal(f.select.disabled, false);
  assert.equal(f.warning.hidden, true);
  f.state.data.configuration = {settings:{permission_mode:mode.full}, revision:7};
  f.sync();
  assert.equal(f.select.disabled, true);
  await f.choose(mode.read);
  assert.deepEqual(f.calls, []);
  f.state.data = projection(first); f.sync();

  const save = deferred(); f.respond(() => save.promise);
  const pending = f.choose(mode.read);
  assert.equal(f.select.disabled, true);
  assert.equal(f.select.value, mode.read, 'the chosen mode stays visible while the write is in flight');
  assert.equal(f.select.dataset.mode, mode.read);
  assert.deepEqual(f.select.children.map(option=>option.value), Object.values(mode));
  assert.equal(f.note.textContent, '', 'no placeholder confirmation text is shown during a normal write');
  assert.equal(f.feedback.textContent, '', 'normal permission changes stay quiet');
  assert.equal(f.node('composer-blocked-note').hidden, true, 'an in-flight permission change does not flash a warning');
  await f.choose(mode.full);
  assert.deepEqual(f.confirms, []);
  assert.equal(f.calls.length, 1);
  const {operation_id} = f.calls[0].params;
  assert.match(operation_id, /^[0-9a-f-]{36}$/);
  assert.deepEqual(f.calls[0], {name:SESSION_PERMISSION_SET, params:{session_id:first.id, operation_id, expected_revision:7, mode:mode.read}});
  save.resolve(configuration(mode.read, 8)); await pending;
  assert.equal(f.select.value, mode.read);
  assert.equal(f.select.disabled, false);
  assert.deepEqual(f.select.children.map(option=>option.value), Object.values(mode));
  assert.equal(f.feedback.textContent, '', 'successful permission changes do not show a redundant notice');
  assert.doesNotMatch(f.feedback.className, /is-ok/);
  assert.equal(f.node('composer-blocked-note').hidden, true);
  assert.equal(f.refreshes(), 1);
  f.state.data = projection(first); f.sync();
  assert.equal(f.select.value, mode.read, 'late state read does not rewind the confirmed mode');
});

test('activation of full local access needs explicit acceptance and stays marked while disabled', async t => {
  const f = fixture(t);
  await f.choose(mode.full);
  assert.equal(f.confirms.length, 1);
  assert.match(f.confirms[0], /完全权限（本地）.*\n[\s\S]*工作区外.*远端和附加根授权不会扩大/);
  assert.deepEqual(f.calls, []);
  assert.equal(f.select.value, mode.write);
  assert.equal(f.warning.hidden, true);
  assert.match(f.feedback.textContent, /已取消/);
  f.confirm(() => 'truthy, not acceptance');
  await f.choose(mode.full);
  assert.deepEqual(f.calls, []);
  f.confirm(() => true);
  await f.choose(mode.full);
  assert.equal(f.calls[0].params.confirm_dangerous, true);
  assert.equal(f.select.value, mode.full);
  assert.equal(f.warning.hidden, false);
  f.state.data = {...projection(first, mode.full, 8), active_run_id:'run-1'}; f.sync();
  assert.equal(f.warning.hidden, false);
  assert.equal(f.select.disabled, true);
  f.state.data = projection(first, mode.full, 8); f.sync();
  await f.choose(mode.write);
  assert.equal(f.warning.hidden, true);
  assert.equal(f.calls[1].params.expected_revision, 8);
  assert.equal(Object.hasOwn(f.calls[1].params, 'confirm_dangerous'), false);
  assert.equal(f.confirms.length, 3);
});

test('workbench lifecycle, capabilities, running and pending approvals gate changes', async t => {
  const f = fixture(t);
  f.state.workbench = true;
  f.state.capabilities.add('workspace.get');
  f.state.capabilities.add(LIVE_SESSION_SETTINGS);
  f.sync(); assert.equal(f.select.disabled, true);
  f.state.workspaceId = 'workspace-1';
  f.state.data.session = {...first,workspace_id:f.state.workspaceId};
  f.state.workspaceLifecycle = {execution_available:true};
  f.state.data.active_run_id = 'run-1';
  f.sync(); assert.equal(f.select.disabled, true);
  assert.equal(f.note.textContent, '');
  assert.equal(f.note.hidden, true);
  assert.match(f.select.title, /运行或等待审批/);
  await f.choose(mode.full);
  f.state.data.active_run_id = null;
  f.state.data.pending_approval_id = 'approval-1';
  f.sync(); assert.equal(f.select.disabled, true);
  await f.choose(mode.read);
  f.state.data.pending_approval_id = null;
  f.state.capabilities.delete(SESSION_PERMISSION_SET);
  f.sync(); assert.equal(f.select.disabled, true);
  assert.equal(f.note.textContent, '');
  assert.match(f.select.title, /不支持切换权限/);
  await f.choose(mode.read);
  assert.deepEqual(f.calls, []); assert.deepEqual(f.confirms, []);
  f.state.capabilities.add(SESSION_PERMISSION_SET);
  f.sync(); assert.equal(f.select.disabled, false);
  f.confirm(() => {f.state.data.active_run_id = 'new-run'; return true;});
  await f.choose(mode.full);
  assert.deepEqual(f.calls, []);
  assert.match(f.feedback.textContent, /状态已变化/);
});

const conflict = revision => new RpcError('conflict',0,-32020,{code:'session_permission_revision_conflict',revision});

test('a newer durable state wins over a late acknowledgement; a CAS conflict requires the hinted revision', async t => {
  const f = fixture(t);
  const save = deferred(); f.respond(() => save.promise);
  const pending = f.choose(mode.read);
  f.state.data = projection(first, mode.write, 10); f.sync();
  save.resolve(configuration(mode.read, 8)); await pending;
  assert.equal(f.select.value, mode.write);
  f.respond(() => {throw conflict(12);});
  await f.choose(mode.read);
  assert.equal(f.calls[1].params.expected_revision, 10);
  assert.equal(f.select.value, '');
  assert.equal(f.select.disabled, true);
  assert.equal(eligibility(f.state).send, false);
  assert.match(f.feedback.textContent, /核对最新模式后重选/);
  f.state.data = projection(first, mode.read, 11); f.sync();
  assert.equal(f.select.value, '');
  assert.equal(f.select.disabled, true);
  f.state.data = projection(first, mode.full, 12); f.sync();
  assert.equal(f.select.value, mode.full);
  assert.equal(f.select.disabled, false);
  assert.equal(f.warning.hidden, false);
  assert.equal(eligibility(f.state).send, true);
  assert.equal(f.refreshes(), 2);
  assert.equal(f.calls.length, 2, 'a revision error never retries the mutation');
});

test('an ambiguous result stays blocked across reconnect and switching back until the same scope advances', async t => {
  const f = fixture(t);
  f.state.workbench = true; f.state.workspaceId = 'w1';
  const home = {...first,workspace_id:'w1'}, away = {...first,workspace_id:'w2'};
  selectSession(f.state, home); f.state.data = projection(home, mode.full); f.sync();
  const loss = deferred(); f.respond(() => loss.promise);
  const writing = f.choose(mode.write);
  f.state.connectionEpoch++; f.sync();
  assert.equal(f.select.value, mode.write, 'an in-flight selection survives a notification reconnect');
  assert.equal(f.warning.hidden, true);
  assert.equal(f.select.disabled, true);
  assert.equal(f.note.textContent, '');
  selectSession(f.state, second); f.state.data = projection({...second,workspace_id:'w1'}, mode.read, 20); f.sync();
  assert.equal(f.select.value, mode.read);
  assert.equal(eligibility(f.state).send, true);
  loss.reject(new RpcError('timeout')); await writing;
  assert.equal(f.feedback.textContent, '');
  assert.deepEqual(f.errors, []);
  assert.equal(f.refreshes(), 0);
  f.state.workspaceId = 'w2'; selectSession(f.state, away); f.state.data = projection(away, mode.read, 21); f.sync();
  assert.equal(f.select.value, mode.read, 'another workspace with the same session ID is independent');
  f.state.workspaceId = 'w1'; selectSession(f.state, home);
  f.state.data = projection(away, mode.read, 22); f.sync();
  assert.equal(f.select.value, '');
  assert.equal(f.select.disabled, true, 'a mismatched projection is not a CAS baseline');
  assert.equal(eligibility(f.state).resume, false);
  f.state.data = projection(home, mode.full, 6); f.sync();
  assert.equal(f.select.disabled, true, 'an older revision is not a CAS baseline');
  f.state.data = projection(home, mode.full, 7); f.sync();
  assert.equal(f.select.value, '');
  assert.equal(f.select.disabled, false, 'the same revision permits explicit re-selection, not execution');
  assert.equal(f.warning.hidden, true);
  assert.equal(eligibility(f.state).send, false);
  assert.match(f.note.textContent, /待确认.*重新选择/);
  f.state.data = projection(home, mode.write, 8); f.sync();
  assert.equal(f.select.value, mode.write);
  assert.equal(eligibility(f.state).send, true);
  assert.equal(f.calls.length, 1);
});

test('a matching late receipt survives re-selection and reconnect, but never updates another session', async t => {
  const f = fixture(t);
  const save = deferred(); f.respond(() => save.promise);
  f.confirm(() => true);
  const pending = f.choose(mode.full);
  selectSession(f.state, second); f.state.data = projection(second, mode.read, 3); f.sync();
  save.resolve(configuration(mode.full, 8)); await pending;
  assert.equal(f.select.value, mode.read);
  assert.equal(f.warning.hidden, true);
  assert.equal(f.feedback.textContent, '');
  assert.equal(f.refreshes(), 0);
  selectSession(f.state, first); f.state.data = projection(first); f.sync();
  assert.equal(f.select.value, mode.full, 'a same-scope receipt survives the switch');
  assert.equal(f.warning.hidden, false);
  const change = deferred(); f.respond(() => change.promise);
  const writing = f.choose(mode.write);
  assert.equal(f.calls.at(-1).params.expected_revision, 8);
  f.state.connectionEpoch++; f.sync();
  change.resolve(configuration(mode.write, 9)); await writing;
  assert.equal(f.select.value, mode.write);
  assert.equal(f.warning.hidden, true);
  assert.equal(eligibility(f.state).resume, true);
  assert.equal(f.refreshes(), 1);
});

test('a definite rejection restores the prior committed mode; malformed success and generic failure do not', async t => {
  const f = fixture(t);
  f.respond(() => {throw new RpcError('stop and drain the current run/control operation before session management',0,-32040);});
  await f.choose(mode.read);
  assert.equal(f.select.value, mode.write);
  assert.equal(eligibility(f.state).send, true);
  assert.match(f.feedback.textContent, /stop and drain/);
  f.respond(() => configuration(mode.read, 9));
  await f.choose(mode.read);
  assert.equal(f.select.value, '');
  assert.equal(eligibility(f.state).send, false);
  assert.match(f.feedback.textContent, /回执不匹配/);
  f.respond(() => {throw new RpcError('committed permission change lacks its audit event',0,-32020);});
  await f.choose(mode.write);
  assert.equal(f.select.value, '');
  assert.equal(eligibility(f.state).send, false);
  assert.equal(f.calls.length, 3);
  assert.equal(f.refreshes(), 3);
});

test('reselecting the original mode uses fresh CAS, and full access still needs confirmation', async t => {
  const f = fixture(t);
  f.state.data = projection(first, mode.full); f.sync();
  f.respond(() => {throw new RpcError('timeout');});
  await f.choose(mode.read);
  const original = f.calls[0].params;
  await f.choose(mode.full);
  assert.equal(f.calls.length, 1);
  assert.equal(f.confirms.length, 1);
  assert.equal(f.select.value, '');
  assert.match(f.feedback.textContent, /上次更新仍待确认/);
  f.confirm(() => true);
  f.respond(() => {throw new RpcError('permission rejected',0,-32602);});
  await f.choose(mode.full);
  assert.equal(f.select.value, '');
  assert.equal(eligibility(f.state).resume, false, 'rejecting the retry does not settle the first write');
  f.respond(() => configuration(mode.full, 8));
  await f.choose(mode.full);
  const recovered = f.calls.at(-1).params;
  assert.equal(f.confirms.length, 3);
  assert.notEqual(recovered.operation_id, original.operation_id);
  assert.notEqual(recovered.operation_id, f.calls[1].params.operation_id);
  assert.equal(recovered.expected_revision, original.expected_revision);
  assert.equal(recovered.confirm_dangerous, true);
  assert.equal(f.select.value, mode.full);
  assert.equal(f.warning.hidden, false);
  assert.equal(eligibility(f.state).resume, true);
});

test('a late conflict cannot clear a new CAS, but its newer revision prevents enabling stale execution', async t => {
  const f = fixture(t);
  const old = deferred(), next = deferred();
  f.respond(() => old.promise);
  const older = f.choose(mode.read);
  f.state.data = projection(first, mode.read, 8); f.sync();
  f.respond(() => next.promise);
  const newer = f.choose(mode.write);
  old.reject(conflict(10)); await older;
  assert.equal(f.select.value, '');
  next.resolve(configuration(mode.write, 9)); await newer;
  assert.equal(f.select.value, '');
  assert.equal(f.select.disabled, true);
  assert.equal(eligibility(f.state).send, false);
  f.state.data = projection(first, mode.read, 10); f.sync();
  assert.equal(f.select.value, mode.read);
  assert.equal(eligibility(f.state).send, true);
});

test('permission uncertainty blocks send, attachment retry and resume, not drafts, stop or reads', async t => {
  const f = fixture(t);
  f.node('composer-input').value = 'unsent draft';
  f.node('composer-images').value = 'images/example.png';
  const upload = {hasUploads:true, text:'attachment draft',params:{}};
  f.state.pendingSubmissions.set(first.id,upload);
  const save = deferred(); f.respond(() => save.promise);
  const pending = f.choose(mode.read);
  for (const phase of ['writing','ambiguous']) {
    if(phase==='ambiguous'){
      save.reject(new RpcError('timeout'));await pending;
      assert.equal(f.select.value,'','an ambiguous result returns to the unconfirmed placeholder');
      assert.equal(f.node('composer-blocked-note').hidden,false,'an ambiguous permission result keeps the durable warning');
      assert.match(f.node('composer-blocked-note').textContent,/权限确认尚未完成/);
    } else {
      assert.equal(f.select.value,mode.read,'the optimistic selection is visible during the normal in-flight write');
      assert.equal(f.note.textContent,'','normal permission switching does not show a confirmation placeholder');
      assert.equal(f.node('composer-blocked-note').hidden,true,'a normal in-flight permission write keeps the composer quiet');
    }
    assert.equal(f.node('send-btn').disabled, true);
    assert.equal(f.node('resume-btn').disabled, true);
    assert.equal(eligibility(f.state).retrySubmission, false);
    assert.equal(f.node('composer-input').disabled, false);
    assert.equal(f.node('composer-images').disabled, false);
    assert.equal(f.node('stop-boundary-btn').disabled, false);
    const before = f.calls.length;
    f.node('send-btn').disabled = false; // A stale render is not authority to dispatch.
    await f.actions.send(); await f.actions.retrySubmission(); await f.actions.resume();
    assert.equal(f.calls.length, before);
  }
  await f.actions.stop('boundary');
  assert.deepEqual(f.calls.map(call=>call.name), [SESSION_PERMISSION_SET,'session.stop']);
  assert.equal(f.node('composer-input').value, 'unsent draft');
  assert.equal(f.node('composer-images').value, 'images/example.png');
  assert.equal(f.state.pendingSubmissions.get(first.id), upload);
  assert.equal(f.select.value, '');
  f.state.data = projection(first, mode.read, 8); f.sync();
  assert.equal(eligibility(f.state).retrySubmission, true);
  assert.equal(f.node('resume-btn').disabled, false, 'resume works without resetting budget');
  assert.equal(f.node('failure-resume').hidden, false);
  await f.actions.resume();
  assert.equal(f.calls.at(-1).name, 'session.resume');
  assert.equal(f.calls.at(-1).params.reset_budget, false);
  f.node('reset-budget').checked = true;
  f.sync();
  assert.equal(f.node('resume-btn').disabled, false, 'resume stays available when resetting budget');
  assert.equal(f.node('failure-resume').hidden, true, 'budget reset must go through the explicit menu action');
  assert.equal(f.node('stop-boundary-btn').disabled, true, 'budget reset switch disables stop controls');
  assert.equal(f.node('stop-immediate-btn').disabled, true);
  await f.actions.resume();
  assert.equal(f.calls.at(-1).name, 'session.resume');
  assert.equal(f.calls.at(-1).params.reset_budget, true);
});

test('a late authentication rejection settles only its request, not the current login', async t => {
  const f = fixture(t);
  const save = deferred(); f.respond(() => save.promise);
  const pending = f.choose(mode.read);
  f.state.connectionEpoch++; f.sync();
  save.reject(new RpcError('unauthorized',401)); await pending;
  assert.equal(f.select.value, mode.write);
  assert.equal(eligibility(f.state).send, true);
  assert.deepEqual(f.errors, [], 'the old rejection cannot invoke the current login-expiration handler');
  assert.match(f.feedback.textContent, /未通过身份验证/);
});

test('reconnect and notifications only schedule reads; an advancing durable projection confirms the mode', async t => {
  const f = fixture(t);
  f.confirm(() => true);
  f.respond(() => {throw new RpcError('timed out');});
  await f.choose(mode.full);
  let socket, read = f.state.data, readState = 0;
  class Socket {constructor(){socket=this;} close(){}}
  const clock = {setTimeout(){return 1;},clearTimeout(){},setInterval(){return 2;},clearInterval(){}};
  const events = createEvents({state:f.state,onChange:f.sync,onConnection(){},onError:error=>assert.fail(error.message),clock,
    WebSocketClass:Socket,location:{protocol:'http:',host:'fixture'},rpc:{async call(method,params){
      assert.equal(params.session_id,first.id);
      if(method==='session.state'){readState++;return read;}
      if(method==='session.transcript')return {messages:[],next_seq:'0'};
      if(method==='session.events')return {events:[],next_seq:'0'};
      assert.fail('unexpected RPC: '+method);
    }},
  });
  t.after(events.stop);
  events.start(); socket.onopen();
  await events.reconcile();
  events.reconnect(); socket.onopen();
  socket.onmessage({data:JSON.stringify({method:'session.state',params:{session_id:first.id,configuration:configuration(mode.full,8)}})});
  assert.equal(f.select.value,'');
  assert.equal(eligibility(f.state).send,false);
  await events.reconcile();
  assert.equal(f.select.value,'', 'the same revision captured after reconnect is still not evidence');
  assert.equal(eligibility(f.state).send,false);
  read = projection(first,mode.full,8);
  await events.reconcile();
  assert.equal(f.select.value,mode.full);
  assert.equal(f.warning.hidden,false);
  assert.equal(f.feedback.textContent,'','reconciliation clears the stale failure status');
  assert.equal(eligibility(f.state).send,true);
  assert.equal(readState,3);
  assert.equal(f.calls.length,1, 'polling never resubmits the permission write');
});
