import test from 'node:test';
import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
import {filterSessions, createWorkspaceView} from '../../static/views/workspace.mjs';
import {context, createState, current, ingressSupported, selectSession, sessionHash, sessionFromHash} from '../../static/state.mjs';
import {createRpc} from '../../static/rpc.mjs';
import {installFakeDocument} from './fake-document.mjs';

const sessions = [
  {id: 'aaaaaaaa-1111-2222-3333-444444444444', title: 'Alpha release'},
  {id: 'bbbbbbbb-2222-3333-4444-555555555555', title: 'Beta triage'},
  {id: 'cccccccc-3333-4444-5555-666666666666', title: '日常维护'},
];

test('session hash helper only accepts UUID session ids and never secrets', () => {
  const id = sessions[0].id;
  assert.equal(sessionHash(id), '#session=' + id);
  assert.equal(sessionHash(id.toUpperCase()), '#session=' + id);
  assert.equal(sessionHash('not-a-uuid'), '');
  assert.equal(sessionHash('token=secret'), '');
  assert.equal(sessionFromHash('#session=' + id, sessions)?.id, sessions[0].id);
  assert.equal(sessionFromHash('#session=' + id.toUpperCase(), sessions)?.id, sessions[0].id);
  assert.equal(sessionFromHash('#session=' + id + '&token=secret', sessions), null);
  assert.equal(sessionFromHash('#session=bbbbbbbb-2222-3333-4444-000000000000', sessions)?.id, undefined);
  assert.equal(sessionFromHash('', sessions), null);
  assert.equal(sessionFromHash('#session=' + id, null), null);
});
test('model pickers keep every Core-allowed provider and model', t => {
  const node = installFakeDocument(t);
  const state = createState();
  const providers = {};
  for (let p = 0; p < 101; p++) {
    const models = {};
    for (let m = 0; m < 4; m++) models['m' + m] = {label: 'Model ' + m};
    providers['p' + p] = {name: 'Provider ' + p, models};
  }
  state.catalog = {providers};
  state.authenticated = true;
  state.capabilities = new Set(['session.model.select']);
  state.session = sessions[0];
  state.data = {session:sessions[0], metadata:{lifecycle:'active'}, configuration:{configured:true,ready:true}, controls:{}};
  const view = createWorkspaceView(state, () => {});
  view.catalog();
  assert.equal(node('model-provider').children.length, 101 + 1, 'placeholder plus all providers');
  assert.equal(node('create-selection').children.length, 101 * 4 + 1, 'placeholder plus all models');
  node('model-provider').value = 'p100';
  view.models();
  assert.equal(node('model-select').children.length, 4 + 1);
});
test('session filter matches title or id, case-insensitively and with blank query', () => {
  assert.deepEqual(filterSessions(sessions, '').map(item => item.id), sessions.map(item => item.id));
  assert.deepEqual(filterSessions(sessions, '  ALPHA ').map(item => item.title), ['Alpha release']);
  assert.deepEqual(filterSessions(sessions, 'cccc').map(item => item.title), ['日常维护']);
  assert.deepEqual(filterSessions(sessions, 'bbbbbbbb').map(item => item.title), ['Beta triage']);
  assert.deepEqual(filterSessions(sessions, 'missing'), []);
  assert.deepEqual(filterSessions(null, 'x'), []);
});
test('workspace search filters the rendered list and explains an empty result', t => {
  const node = installFakeDocument(t);
  const state = createState(); state.sessions = sessions; state.session = sessions[1];
  const view = createWorkspaceView(state, () => {});
  view.search('alpha');
  assert.equal(node('session-list').childNodes.length, 1);
  assert.match(node('session-list').textContent, /Alpha release/);
  assert.equal(node('sessions-empty').hidden, true);
  view.search('no-match');
  assert.equal(node('session-list').childNodes.length, 0);
  assert.equal(node('sessions-empty').hidden, false);
  assert.equal(node('sessions-empty').textContent, '无匹配');
  view.search('');
  assert.equal(node('session-list').childNodes.length, 3);

  state.authenticated = true;
  state.capabilities = new Set(['session.model.select','session.prompt.set','session.archive','session.restore','session.delete','session.resume','session.submit']);
  state.data = {metadata:{lifecycle:'active',selection:{provider_id:'p',model_id:'m'}},configuration:{configured:true,ready:true},controls:{}};
  const checkSwitch = (disabled, message) => {
    view.render();
    for (const id of ['model-provider','model-select','model-save-btn']) assert.equal(node(id).disabled, disabled, id);
    assert.match(node('model-switch-note').textContent, message);
  };
  checkSwitch(false, /^$/);
  assert.equal(node('archive-btn').hidden, false);
  assert.equal(node('restore-btn').hidden, true);
  assert.equal(node('delete-btn').hidden, false);
  state.data.metadata.lifecycle = 'archived';
  view.render();
  assert.equal(node('archive-btn').hidden, true);
  assert.equal(node('restore-btn').hidden, false);
  assert.equal(node('delete-btn').hidden, false);
  node('delete-confirm').hidden = false;
  state.data.metadata.lifecycle = 'deleted';
  view.render();
  assert.equal(node('delete-btn').hidden, true);
  assert.equal(node('delete-confirm').hidden, true);
  assert.equal(node('restore-btn').hidden, false);
  state.data.metadata.lifecycle = 'active';
  state.data.active_run_id = 'running';
  checkSwitch(true, /运行期间不能切换模型/);
  state.capabilities.add('session.settings.live');
  checkSwitch(false, /下一步生效.*当前请求不受影响/);
  assert.equal(node('model-binding').textContent, '后续步骤模型：m');
  assert.match(node('model-binding').title, /服务商：p/);
  assert.match(node('model-binding').title, /模型 ID：m/);
  assert.match(node('model-binding').title, /不代表当前步骤已冻结的模型/);
  for (const id of ['prompt-save-btn','prompt-clear-btn','archive-btn','restore-btn','delete-btn','resume-btn']) {
    assert.equal(node(id).disabled, true, id);
  }
  state.data.control_persistence_pending = true;
  checkSwitch(true, /会话尚不可接受/);
  state.data.control_persistence_pending = false;
  state.data.controls.needs_review = true;
  checkSwitch(true, /先处理未确认/);
  state.data.active_run_id = null;
  assert.equal(node('tool-outcome-notice').hidden, false);
  assert.equal(node('composer-blocked-note').hidden, true);
  assert.match(node('send-btn').title,/核对工具结果/);
  assert.match(node('tool-outcome-message').textContent, /不要直接重复操作.*新建会话/);
  assert.equal(node('tool-outcome-acknowledge-btn').hidden, true);
  state.capabilities.add('tool.verification.list');
  state.capabilities.add('tool.verification.acknowledge');
  view.render();
  assert.match(node('tool-outcome-message').textContent, /继续使用原会话/);
  assert.equal(node('tool-outcome-acknowledge-btn').hidden, false);
  assert.equal(node('tool-outcome-acknowledge-btn').disabled, false);
  assert.equal(node('send-btn').disabled, true);
  assert.equal(node('resume-btn').disabled, true);
  state.data.controls.needs_review = false;
  checkSwitch(false, /^$/);
  for (const busy of ['model','thinking']) {
    state.busy.add(busy);
    checkSwitch(true, /^$/);
    state.busy.delete(busy);
  }
  assert.equal(node('tool-outcome-notice').hidden, true);
  state.capabilities.delete('session.model.select');
  checkSwitch(true, /当前 Core 不支持/);
});

const hostIngress = ['get', 'save', 'reset'].map(operation => 'workbench.ingress.settings.' + operation);
const settleMenu = () => new Promise(resolve => setImmediate(resolve));

function reconnectFixture({workbench: managed, workspaceId = null}, reply) {
  const app = readFileSync(new URL('../../static/app.mjs', import.meta.url), 'utf8');
  const menu = app.match(/onReconnect\s*:\s*(\(\)\s*=>\s*\{[\s\S]*?\})\s*,\s*onLogout/);
  const hostInfo = app.match(/let hostInfoRequest\s*=\s*0;/);
  const authStart = app.indexOf('async function authenticated(', hostInfo?.index);
  const invalidateOnLogout = app.match(/function logoutLocal\(\)\s*\{\s*(hostInfoRequest[^;\n]*;)/);
  assert.ok(menu && hostInfo && authStart > hostInfo.index && invalidateOnLogout, 'app menu or host announcement helpers missing');
  const state = Object.assign(createState(), {authenticated:true, workbench:managed, workspaceId});
  const calls = [], requests = [];
  const rpc = createRpc(async (url, options) => {
    const {id, method, params} = JSON.parse(options.body);
    requests.push({url, method, params, workspace:options.headers['X-PA-Workspace']});
    const result = await reply(requests.length);
    if (typeof result === 'number') return new Response(null, {status:result});
    return new Response(JSON.stringify({jsonrpc:'2.0', id, result}));
  }, {workspace:() => state.workbench ? state.workspaceId : undefined});
  const settings = {
    clear: () => calls.push('settings.clear'),
    pluginStatusView: {clear: () => calls.push('pluginStatusView.clear')},
  };
  const events = {reconnect: () => calls.push('events.reconnect')};
  const workbench = {refresh: () => calls.push('workbench.refresh')};
  const functions = Function('settings', 'events', 'state', 'workbenchHydrating', 'workbench', 'rpc',
    'context', 'current', 'render', 'onError', app.slice(hostInfo.index, authStart)
    // Run only the real logout ticket invalidation; this fixture has no app DOM.
    + '\nreturn {reconnect:(' + menu[1] + '),fetchHostCapabilities,invalidateOnLogout:()=>{' + invalidateOnLogout[1] + '}};')(
    settings, events, state, false, workbench, rpc, context, current, () => {}, assert.fail);
  return {state, calls, requests, ...functions};
}

const hostInfoRead = {url:'/rpc', method:'workbench.info', params:{}, workspace:undefined};

test('standalone menu reconnect clears only plugin status and does not read a host announcement', async () => {
  const f = reconnectFixture({workbench:false}, () => assert.fail('standalone connection read host data'));
  f.reconnect();
  await settleMenu();
  assert.deepEqual(f.calls, ['pluginStatusView.clear', 'events.reconnect']);
  assert.deepEqual(f.requests, []);
});

for (const workspaceId of [null, sessions[0].id]) {
  test(`workbench menu reconnect recovers failed host ingress announcement ${workspaceId ? 'with' : 'without'} selection`, async () => {
    const f = reconnectFixture({workbench:true, workspaceId}, count => count === 1 ? 502 : {capabilities:hostIngress});
    f.state.hostCapabilities = (await f.fetchHostCapabilities()) ?? new Set();
    assert.equal(ingressSupported(f.state), false);
    f.reconnect();
    await settleMenu();
    assert.deepEqual(f.requests, [hostInfoRead, hostInfoRead], 'only unscoped host announcement reads are allowed');
    assert.equal(ingressSupported(f.state), true);
    assert.deepEqual(f.calls, workspaceId ? ['pluginStatusView.clear', 'events.reconnect'] : ['workbench.refresh']);
  });
}

test('workbench reconnect does not erase known ingress support on failure or malformed announcement', async () => {
  const replies = [{capabilities:hostIngress}, 502, {}, {capabilities:[]}];
  const f = reconnectFixture({workbench:true}, count => replies[count - 1]);
  f.state.hostCapabilities = (await f.fetchHostCapabilities()) ?? new Set();
  assert.equal(ingressSupported(f.state), true);
  for (const invalidReply of [502, 'missing capabilities']) {
    f.reconnect();
    await settleMenu();
    assert.equal(ingressSupported(f.state), true, `host capability was erased by ${invalidReply}`);
  }
  f.reconnect();
  await settleMenu();
  assert.equal(ingressSupported(f.state), false, 'a successful empty array is an announcement');
  assert.deepEqual(f.requests, Array.from({length:4}, () => hostInfoRead));
});

test('only the latest host announcement is used, even if the selected session changes while reading it', async () => {
  let finishOld, finishLatest;
  const old = new Promise(resolve => {finishOld = resolve;});
  const latest = new Promise(resolve => {finishLatest = resolve;});
  const f = reconnectFixture({workbench:true, workspaceId:sessions[0].id}, count => count === 1 ? old : latest);
  f.reconnect();
  f.reconnect();
  assert.deepEqual(f.requests, [hostInfoRead, hostInfoRead]);
  selectSession(f.state, sessions[1]);
  finishLatest({capabilities:hostIngress});
  await settleMenu();
  assert.equal(ingressSupported(f.state), true);
  finishOld({capabilities:[]});
  await settleMenu();
  assert.equal(ingressSupported(f.state), true, 'older successful reply overwrote the latest announcement');
});

test('an announcement started before logout cannot overwrite a new login', async () => {
  let finishOld;
  const old = new Promise(resolve => {finishOld = resolve;});
  const f = reconnectFixture({workbench:true}, count => count === 1 ? old : {capabilities:[]});
  f.reconnect();
  f.invalidateOnLogout();
  f.state.authenticated = false;
  f.state.hostCapabilities.clear();
  f.state.hostCapabilities = (await f.fetchHostCapabilities()) ?? new Set();
  f.state.authenticated = true;
  finishOld({capabilities:hostIngress});
  await settleMenu();
  assert.equal(ingressSupported(f.state), false, 'the prior login republished its ingress capability');
  assert.deepEqual(f.requests, [hostInfoRead, hostInfoRead]);
});


test('advanced session and runtime settings start collapsed', () => {
  const html = readFileSync(new URL('../../static/index.html', import.meta.url), 'utf8');
  for (const id of ['model-diagnostics', 'session-prompt-details', 'settings-runtime-advanced',
    'settings-compaction-advanced', 'settings-compaction-fine-tune', 'settings-skills-advanced']) {
    const tag = html.match(new RegExp('<details id="' + id + '"([^>]*)>'));
    assert.ok(tag, id + ' is missing');
    assert.doesNotMatch(tag[1], /\bopen\b/, id + ' must start collapsed');
  }
});
