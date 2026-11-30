import test from 'node:test';
import assert from 'node:assert/strict';
import {createWorkspaceView, modelBindingDisplay} from '../../static/views/workspace.mjs';
import {createState} from '../../static/state.mjs';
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
