// Run directly with node --test. No PA service, user data or network needed.
import test from 'node:test';
import assert from 'node:assert/strict';
import {Node, doc} from './fake-dom.mjs';
import {createState, selectSession, acceptPreview, currentModelSelection}
  from '../../static/state.mjs';
import {createActions} from '../../static/actions.mjs';
import {createWorkspaceView} from '../../static/views/workspace.mjs';

function fixture(t, call) {
  const nodes = new Map();
  function node(id) {
    if (!nodes.has(id)) nodes.set(id, Object.assign(new Node('div'), {
      id, value: '', disabled: false, scrollTop: 0, scrollHeight: 0, clientHeight: 0,
    }));
    return nodes.get(id);
  }
  const previous = globalThis.document;
  globalThis.document = {...doc, getElementById: node, querySelectorAll: () => []};
  t.after(() => { globalThis.document = previous; });
  node('conversation-scroll').insertBefore = () => {};
  const state = createState();
  state.authenticated = true;
  selectSession(state, {id: 'a'});
  state.capabilities = new Set(['session.submit', 'session.command', 'session.settings.live',
    'session.model.select']);
  state.data = {
    session: {id: 'a'}, controls: {}, active_run_id: null, runs: [],
    metadata: {lifecycle: 'active', revision: 1, selection: {provider_id: 'legacy', model_id: 'default'}},
    configuration: {configured: true, ready: true},
  };
  state.catalog = {providers: {legacy: {models: {default: {}, removed: {}}}}};
  const rpc = {call};
  const view = createWorkspaceView(state, () => {});
  const render = () => view.render();
  const errors = [];
  const actions = createActions({state, rpc, render, refresh() {}, loadSessions() {},
    clock: {}, onError: error => errors.push(error.message)});
  render();
  return {state, actions, node, rpc, errors, render};
}

test('queued /compact keeps accepting the current stream', async t => {
  const calls = [];
  const {state, node, actions, errors, render} = fixture(t, async (method, params) => {
    calls.push([method, params.command]);
    return {command: '/compact', control_only: true, running: false, queued: true, pending: true};
  });
  state.data.active_run_id = 'r';
  const frame = content => acceptPreview(state, {session_id: 'a', run_id: 'r',
    step_id: 's', attempt_id: 'first', preview: {message: {content}}});
  assert.equal(frame('one'), true);
  assert.equal(frame('one two'), true);
  render();
  node('composer-input').value = '/compact';
  await actions.send();
  assert.deepEqual(errors, []);
  assert.deepEqual(calls, [['session.command', '/compact']]);
  const beforeNext = state.preview?.preview.message.content;
  const accepted = frame('one two three');
  assert.equal(beforeNext, 'one two');
  assert.equal(state.data.active_run_id, 'r');
  assert.equal(accepted, true);
});

test('/stop still retires late frames from the stopped attempt', async t => {
  const {state, node, actions, render} = fixture(t, async () => ({command:'/stop', control_only:true}));
  state.data.active_run_id = 'r';
  const frame = {session_id:'a', run_id:'r', step_id:'s', attempt_id:'a1',
    preview:{message:{content:'in progress'}}};
  assert.equal(acceptPreview(state, frame), true);
  render();
  node('composer-input').value = '/stop';
  await actions.send();
  assert.equal(acceptPreview(state, frame), false);
});

test('a confirmed model change permits a single send', async t => {
  const calls = [];
  const {actions, node, state, errors} = fixture(t, async (method, params) => {
    calls.push(method);
    if (method === 'session.model.select') {
      return {metadata:{selection:params.selection, revision:2, lifecycle:'active'}};
    }
    return {session_id:'a', queued:true, input:{session_id:'a', id:'i', operation_id:params.operation_id}};
  });
  node('model-select').value = 'removed';
  state.modelDirty = true;
  await actions.model();
  assert.equal(currentModelSelection(state).model_id, 'removed');
  node('composer-input').value = 'please run';
  await actions.send();
  assert.deepEqual(errors, []);
  assert.deepEqual(calls, ['session.model.select','session.submit']);
});

test('a message cannot overtake a pending model change that fails', async t => {
  let rejectChange;
  const change = new Promise((_, reject) => { rejectChange = reject; });
  const submitted = [];
  const {state, actions, node, errors} = fixture(t, async (method, params) => {
    if (method === 'session.model.select') return change;
    if (method === 'session.submit') {
      submitted.push(params.text);
      return {session_id:'a', queued:true, input:{session_id:'a', id:'i', operation_id:params.operation_id}};
    }
    throw Error('Unexpected RPC ' + method);
  });
  node('composer-input').value = 'please run';
  node('model-provider').value = 'legacy';
  node('model-select').value = 'removed';
  state.modelDirty = true;
  const saving = actions.model();
  const shown = currentModelSelection(state).model_id;
  assert.equal(node('send-btn').disabled, true);
  assert.equal(node('composer-input').disabled, false);
  const sending = actions.send();
  const beforeReject = submitted.length;
  rejectChange(Error('model selection is not supported'));
  await Promise.all([saving, sending]);
  assert.deepEqual(errors, ['model selection is not supported']);
  assert.equal(shown, 'removed');
  assert.equal(beforeReject, 0);
  assert.equal(currentModelSelection(state).model_id, 'default');
  assert.deepEqual(submitted, []);
  assert.equal(node('send-btn').disabled, false);
  assert.equal(node('composer-input').value, 'please run');
});
