import test from 'node:test';
import assert from 'node:assert/strict';
import {createWorkspaceView, modelBindingDisplay} from '../../static/views/workspace.mjs';
import {createState,currentModelSelection,settleModelOptimistic} from '../../static/state.mjs';
import {installFakeDocument} from './fake-document.mjs';

function documentFixture(t) {
  return {node: installFakeDocument(t), state: createState()};
}

function renderBinding(t, {selection, catalog, activeRun = false}) {
  const {node, state} = documentFixture(t);
  const session = {id: 'aaaaaaaa-1111-2222-3333-444444444444', title: 'binding'};
  state.session = session;
  state.sessions = [session];
  state.catalog = catalog;
  state.data = {metadata: {lifecycle: 'active', selection},
    configuration: {configured: true, ready: true}, controls: {},
    active_run_id: activeRun ? 'run' : null};
  createWorkspaceView(state, () => {}).render();
  return node('model-binding');
}

test('ordinary events preserve the model options and a provider switch still replaces them', t => {
  const {node,state}=documentFixture(t);
  state.session={id:'a'};
  state.catalog={providers:{a:{models:{first:{}}},b:{models:{second:{}}}}};
  state.data={session:state.session,metadata:{lifecycle:'active',selection:{provider_id:'a',model_id:'first'}},
    configuration:{configured:true,ready:true},controls:{}};
  const view=createWorkspaceView(state,()=>{});
  view.catalog();
  view.render();
  const select=node('model-select'),first=select.children[1];
  assert.equal(first.value,'first');
  view.render();
  assert.equal(select.children[1],first);
  state.data.metadata.selection={provider_id:'b',model_id:'second'};
  view.render();
  assert.equal(select.children[1].value,'second');
  assert.equal(select.value,'second');
  state.catalog.providers.b.models.extra={};
  view.catalog();
  view.render();
  assert.equal(select.children[2].value,'extra');
});

test('model binding display prefers label, then wire model, then internal id', () => {
  const provider = {name: 'Legacy Gateway', models: {
    labelled: {wire_model: 'deepseek-chat', label: 'DeepSeek Chat'},
    bare: {wire_model: 'audit-loopback', label: ''},
    idonly: {wire_model: '   ', label: '   '},
  }};
  assert.deepEqual(modelBindingDisplay({provider_id: 'legacy', model_id: 'labelled'}, provider,
    provider.models.labelled), {text: 'DeepSeek Chat',
    title: '服务商：Legacy Gateway（legacy） · 请求模型：deepseek-chat · 模型 ID：labelled'});
  assert.equal(modelBindingDisplay({provider_id: 'legacy', model_id: 'bare'}, provider,
    provider.models.bare).text, 'audit-loopback');
  assert.equal(modelBindingDisplay({provider_id: 'legacy', model_id: 'idonly'}, provider,
    provider.models.idonly).text, 'idonly');
  assert.deepEqual(modelBindingDisplay({provider_id: 'p', model_id: 'm'}, null, null),
    {text: 'm', title: '服务商：p · 请求模型：未知 · 模型 ID：m'});
  assert.deepEqual(modelBindingDisplay(null, null, null),
    {text: '尚未绑定模型', title: '尚未绑定模型'});
});

test('model binding badge prefers label, then wire model, then internal id', t => {
  const catalog = {providers: {
    legacy: {name: 'Legacy Gateway', models: {
      labelled: {wire_model: 'deepseek-chat', label: 'DeepSeek Chat'},
      bare: {wire_model: 'audit-loopback', label: ''},
      idonly: {wire_model: '', label: '   '},
    }},
  }};
  const labelled = renderBinding(t, {selection: {provider_id: 'legacy', model_id: 'labelled'}, catalog});
  assert.equal(labelled.textContent, 'DeepSeek Chat');
  assert.equal(labelled.title,
    '服务商：Legacy Gateway（legacy） · 请求模型：deepseek-chat · 模型 ID：labelled');
  const bare = renderBinding(t, {selection: {provider_id: 'legacy', model_id: 'bare'}, catalog});
  assert.equal(bare.textContent, 'audit-loopback');
  assert.match(bare.title, /服务商：Legacy Gateway（legacy）/);
  assert.match(bare.title, /请求模型：audit-loopback/);
  assert.match(bare.title, /模型 ID：bare/);
  const idonly = renderBinding(t, {selection: {provider_id: 'legacy', model_id: 'idonly'}, catalog});
  assert.equal(idonly.textContent, 'idonly');
  assert.match(idonly.title, /请求模型：未知/);
  assert.match(idonly.title, /模型 ID：idonly/);
});

test('model binding badge degrades with the catalog and marks next-step bindings', t => {
  const missingProvider = renderBinding(t,
    {selection: {provider_id: 'p', model_id: 'm'}, catalog: {providers: {}}});
  assert.equal(missingProvider.textContent, 'm');
  assert.equal(missingProvider.title, '服务商：p · 请求模型：未知 · 模型 ID：m');
  const noCatalog = renderBinding(t, {selection: {provider_id: 'p', model_id: 'm'}, catalog: null});
  assert.equal(noCatalog.textContent, 'm');
  const running = renderBinding(t,
    {selection: {provider_id: 'p', model_id: 'm'}, catalog: null, activeRun: true});
  assert.equal(running.textContent, '后续步骤模型：m');
  assert.match(running.title, /不代表当前步骤已冻结的模型/);
  const unbound = renderBinding(t, {selection: null, catalog: null});
  assert.equal(unbound.textContent, '尚未绑定模型');
  assert.equal(unbound.title, '尚未绑定模型');
});

test('optimistic model binding drives the badge and form until the durable selection matches', t => {
  const {node, state} = documentFixture(t);
  const session = {id: 'aaaaaaaa-1111-2222-3333-444444444444', title: 'binding'};
  const old = {provider_id: 'p', model_id: 'old'}, next = {provider_id: 'p', model_id: 'new'};
  state.authenticated = true;
  state.session = session;
  state.sessions = [session];
  state.catalog = {providers: {p: {name: 'Provider', models: {old: {label: 'Old'}, new: {label: 'New'}}}}};
  state.data = {session, metadata: {lifecycle: 'active', revision: 4, selection: old},
    configuration: {configured: true, ready: true, selection: old}, controls: {}};
  const view = createWorkspaceView(state, () => {});
  view.render();
  assert.equal(node('model-provider').value, 'p');
  assert.equal(node('model-select').value, 'old');
  state.modelOptimistic = {selection: next};
  view.render();
  assert.equal(currentModelSelection(state).model_id, 'new');
  assert.equal(node('model-binding').textContent, 'New');
  assert.equal(node('model-select').value, 'new', 'the model form follows the optimistic binding without an old-value paint');
  state.data = {...state.data, metadata: {lifecycle: 'active', revision: 5, selection: next}};
  assert.equal(settleModelOptimistic(state), true);
  view.render();
  assert.equal(state.modelOptimistic, null);
  assert.equal(node('model-binding').textContent, 'New');
  assert.equal(node('model-select').value, 'new');
});
