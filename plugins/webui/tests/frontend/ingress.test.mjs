import test from 'node:test';
import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
import {createState,INGRESS_CAPABILITIES,ingressSupported,ingressOperationSupported} from '../../static/state.mjs';
import {
  fromIngressResponse, ingressDraftFrom, ingressEnvFromText,
  ingressPayload, validateIngressPayload, createIngressView,
} from '../../static/views/harness-settings.mjs';
import {Node, descendants} from './fake-dom.mjs';

const getResult = {
  effective: {name: 'plugin', command: '/usr/bin/plugin', args: ['--port', '8080'], cwd: '/srv/plugin',
    env_allowlist: ['PATH', 'HOME'], startup_timeout_ms: 5000, shutdown_timeout_ms: 3000,
    restart_attempts: 2, config: {mode: 'safe', nested: {enabled: true}}},
  source: 'config', revision: 0, restart_required: true, warnings: [],
  current: {name: 'running', command: '/old/plugin', args_count: 3, cwd: '/old', env_allowlist: ['PATH'], source: 'config'},
};
const clone = value => JSON.parse(JSON.stringify(value));

function fixture(t, {capabilities = [...INGRESS_CAPABILITIES], handler = method => clone(getResult), authenticated = true} = {}) {
  const nodes = new Map();
  const node = id => {
    if (!nodes.has(id)) {
      const created = new Node(id === 'settings-ingress-args' || id === 'settings-ingress-env'
        || id === 'settings-ingress-config' || id === 'settings-ingress-command' ? 'input' : 'div');
      Object.assign(created, {value: '', disabled: false, hidden: false, textContent: ''});
      nodes.set(id, created);
    }
    return nodes.get(id);
  };
  const originalDocument = Object.getOwnPropertyDescriptor(globalThis, 'document');
  const originalConfirm = Object.getOwnPropertyDescriptor(globalThis, 'confirm');
  Object.defineProperty(globalThis, 'document', {configurable: true, value: {
    createElement: tag => new Node(tag), createTextNode: value => new Node('#text', String(value)),
    getElementById: id => node(id),
  }});
  Object.defineProperty(globalThis, 'confirm', {configurable: true, writable: true, value: () => true});
  t.after(() => {
    if (originalDocument) Object.defineProperty(globalThis, 'document', originalDocument);
    else delete globalThis.document;
    if (originalConfirm) Object.defineProperty(globalThis, 'confirm', originalConfirm);
    else delete globalThis.confirm;
  });
  const state = createState(); state.authenticated = authenticated;
  state.capabilities = new Set(capabilities);
  const calls = [], statuses = [], errors = [], dirty = [];
  const rpc = {async call(method, params) { calls.push({method, params}); return handler(method, params); }};
  const view = createIngressView(state, {rpc,
    onError(error) { errors.push(error); },
    onStatus(text, kind) { statuses.push({text, kind}); },
    onDirty(value) { dirty.push(value); }, onBusyChange() {},
  });
  return {state, view, calls, statuses, errors, dirty, node};
}

test('ingress panel folds startup editing and keeps the default view compact', () => {
  const html=readFileSync(new URL('../../static/index.html', import.meta.url),'utf8');
  const start=html.indexOf('<details id="settings-ingress-legacy-details"');
  const end=html.indexOf('<section id="settings-panel-archive"',start);
  assert.ok(start>0&&end>start);
  const section=html.slice(start,end);
  assert.match(section,/^<details id="settings-ingress-legacy-details"[^>]*><summary>高级：内置 WebUI 启动设置<\/summary>/);
  assert.match(section,/改动在重启 Core 后生效/);
  assert.doesNotMatch(section,/通常无需修改|仅配置可信程序/);
  assert.doesNotMatch(section,/启动设置在重启 Core 后生效|当前编辑来源：|状态只读；重启会断开旧连接|settings-ingress-restart-note/);
  assert.match(section,/<details id="settings-ingress-readonly-details"[^>]*><summary>状态与诊断<\/summary>/);
  assert.doesNotMatch(section,/状态与诊断（只读）/);
  const editStart=section.indexOf('<details id="settings-ingress-edit-details"');
  assert.ok(editStart>0);
  const edit=section.slice(editStart);
  assert.match(edit,/^<details id="settings-ingress-edit-details" class="settings-advanced"><summary>编辑启动配置<\/summary>/);
  for(const id of ['settings-ingress-name','settings-ingress-command','settings-ingress-args','settings-ingress-cwd',
    'settings-ingress-startup-timeout-ms','settings-ingress-shutdown-timeout-ms','settings-ingress-restart-attempts',
    'settings-ingress-env','settings-ingress-config']) assert.ok(edit.includes('id="'+id+'"'),id);
  assert.match(edit,/高级：进程参数/);
  assert.doesNotMatch(edit,/每项必须是字符串|每行一个变量名|原样传给插件/);
});

test('ingress capability gate uses get only and old cores send no ingress RPC', async t => {
  assert.equal(ingressSupported({authenticated: true, capabilities: new Set(['ingress.settings.get'])}), true);
  assert.equal(ingressSupported({authenticated: true, capabilities: new Set()}), false);
  assert.equal(ingressOperationSupported({authenticated: true, capabilities: new Set(['ingress.settings.get'])}, 'save'), false);
  const f = fixture(t, {capabilities: []});
  await f.view.load();
  await f.view.save();
  await f.view.reset();
  assert.equal(f.calls.length, 0);
  assert.equal(f.view.isLoaded(), false);
});

test('ingress response projection and full save payload', async t => {
  const response = fromIngressResponse(clone(getResult));
  assert.equal(response.effective.args[1], '8080');
  assert.equal(response.effective.command, '/usr/bin/plugin');
  assert.equal(response.source, 'config');
  assert.equal(response.current.args_count, 3);
  assert.equal(Object.hasOwn(response.current, 'args'), false);
  const draft = ingressDraftFrom(response);
  assert.deepEqual(JSON.parse(draft.argsJson), ['--port', '8080']);
  assert.equal(draft.configText.includes('"mode": "safe"'), true);
  assert.deepEqual(ingressEnvFromText('PATH\nHOME, PATH\n'), ['PATH', 'HOME']);
  const payload = ingressPayload({...draft, command: '', cwd: '', envText: 'PATH\nPATH'});
  assert.deepEqual(payload, {ingress: {
    name: 'plugin', command: null, args: ['--port', '8080'], cwd: null,
    env_allowlist: ['PATH'], startup_timeout_ms: 5000, shutdown_timeout_ms: 3000,
    restart_attempts: 2, config: {mode: 'safe', nested: {enabled: true}},
  }});
  const lossless = ingressPayload({...draft, argsJson: JSON.stringify(['', 'line1\nline2', 'cr\r', '  spaces  '])});
  assert.deepEqual(lossless.ingress.args, ['', 'line1\nline2', 'cr\r', '  spaces  ']);
  assert.deepEqual(validateIngressPayload(payload), []);
});

test('ingress transport is shown as startup-only and excluded from saves', async t => {
  const payload = clone(getResult);
  payload.effective.transport = 'loopback';
  const f = fixture(t, {handler: () => payload});
  await f.view.load();
  assert.match(f.node('settings-ingress-source').textContent, /来源：服务端启动配置/);
  assert.match(f.node('settings-ingress-source').title, /loopback（仅由启动 TOML 决定）/);
  assert.equal(Object.hasOwn(ingressPayload(ingressDraftFrom(fromIngressResponse(payload))).ingress, 'transport'), false);
});

test('ingress validation rejects unsafe paths, env injection and non-object config', () => {
  const base = ingressPayload({name: 'p', command: '/bin/p', argsJson: '[]', cwd: '',
    envText: 'PATH', startup_timeout_ms: '1', shutdown_timeout_ms: '1',
    restart_attempts: '0', configText: '{}'});
  for (const mutate of [
    value => { value.ingress.command = 'relative'; },
    value => { value.ingress.cwd = 'relative'; },
    value => { value.ingress.command = '/bin/p\n'; },
    value => { value.ingress.startup_timeout_ms = 0; },
    value => { value.ingress.restart_attempts = -1; },
  ]) {
    const value = clone(base); mutate(value);
    assert.ok(validateIngressPayload(value).length > 0);
  }
  assert.throws(() => ingressPayload({...base.ingress, configText: '[]'}), /JSON 对象/);
  assert.throws(() => ingressPayload({...base.ingress, configText: '{bad'}), /JSON/);
  assert.throws(() => ingressPayload({...base.ingress, argsJson: '{bad'}), /JSON 字符串数组/);
  assert.throws(() => ingressPayload({...base.ingress, argsJson: '["ok", 1]'}), /JSON 字符串数组/);
  assert.throws(() => ingressPayload({...base.ingress, argsJson: '"not-array"'}), /JSON 字符串数组/);
  const accepted = clone(base);
  accepted.ingress.env_allowlist = ['LD_PRELOAD', 'PYTHONPATH', 'bad-name'];
  accepted.ingress.args = ['', 'line\nvalue', 'cr\r', 'x'.repeat(20000)];
  accepted.ingress.config = {large: 'x'.repeat(300 * 1024)};
  assert.deepEqual(validateIngressPayload(accepted), [], 'ingress limits/unsafe env lists are Core-owned, not UI-owned');
});

test('ingress view loads, tracks dirty, saves full object/CAS and keeps draft on conflict', async t => {
  const f = fixture(t);
  await f.view.load();
  assert.equal(f.calls[0].method, 'ingress.settings.get');
  assert.equal(f.node('settings-ingress-name').value, 'plugin');
  assert.equal(f.node('settings-ingress-current-name').textContent, 'running');
  assert.equal(f.node('settings-ingress-current-args-count').textContent, '3');
  assert.equal(f.node('settings-ingress-current-env').textContent, 'PATH');
  const name = f.node('settings-ingress-name');
  name.value = 'renamed'; name.oninput({target: name});
  assert.equal(f.view.isDirty(), true);
  await f.view.save();
  assert.equal(f.calls[1].method, 'ingress.settings.save');
  assert.equal(f.calls[1].params.expected_revision, 0);
  assert.equal(f.calls[1].params.ingress.name, 'renamed');
  assert.equal(f.calls[1].params.ingress.config.mode, 'safe');
  assert.equal(f.view.isDirty(), false);
  assert.ok(f.statuses.some(entry => /必须重启 Core/.test(entry.text)));
  const conflict = new Error('revision mismatch');
  conflict.code = -32020; conflict.data = {code: 'ingress_settings_revision_mismatch', current_revision: 4};
  const g = fixture(t, {handler(method) {
    if (method === 'ingress.settings.get') return clone(getResult);
    if (method === 'ingress.settings.save') throw conflict;
    throw new Error('unexpected');
  }});
  await g.view.load();
  const conflictName = g.node('settings-ingress-name');
  conflictName.value = 'keep'; conflictName.oninput({target: conflictName});
  await g.view.save();
  assert.equal(g.view.isDirty(), true);
  assert.match(g.statuses.at(-1).text, /已在其他窗口更新/);
});

test('ingress reset confirms, sends CAS and reports restart-only', async t => {
  const f = fixture(t);
  await f.view.load();
  await f.view.reset();
  assert.equal(f.calls.at(-1).method, 'ingress.settings.reset');
  assert.equal(f.calls.at(-1).params.expected_revision, 0);
  assert.match(f.statuses.at(-1).text, /需重启 Core/);
});

test('rejected ingress overlay shows startup settings and saves with the rejected revision', async t => {
  const legacy = {...clone(getResult), rejected_revision: '41',
    warnings: ['ingress_settings_file_reserved_environment']};
  const saved = {...clone(getResult), source: 'settings', revision: 42, rejected_revision: null,
    warnings: legacy.warnings};
  saved.effective.name = 'new-plugin';
  const f = fixture(t, {handler: method => clone(method === 'ingress.settings.get' ? legacy : saved)});
  await f.view.load();
  assert.equal(f.node('settings-ingress-name').value, 'plugin');
  assert.match(f.node('settings-ingress-warnings').textContent, /保留环境变量名/);
  const name = f.node('settings-ingress-name');
  name.value = 'new-plugin'; name.oninput({target: name});
  await f.view.save();
  assert.equal(f.calls[1].method, 'ingress.settings.save');
  assert.deepEqual(f.calls[1].params.expected_revision, {rejected: '41'});
  assert.equal(f.calls[1].params.ingress.name, 'new-plugin');
  assert.equal(f.view.response().source, 'settings');
  assert.equal(f.view.isDirty(), false);
  await f.view.save();
  assert.equal(f.calls[2].params.expected_revision, 42);
});

test('rejected ingress reset confirms and does not retry a conflict without CAS', async t => {
  const rejected = '9007199254740993'; // Not exactly representable as a JavaScript Number.
  const legacy = {...clone(getResult), rejected_revision: rejected,
    warnings: ['ingress_settings_file_reserved_environment']};
  const conflict = Object.assign(new Error('revision mismatch'), {code: -32020,
    data: {code: 'ingress_settings_revision_mismatch', current_revision: 1}});
  const f = fixture(t, {handler(method) {
    if (method === 'ingress.settings.get') return clone(legacy);
    throw conflict;
  }});
  await f.view.load();
  globalThis.confirm = () => false;
  await f.view.reset();
  assert.equal(f.calls.length, 1);
  globalThis.confirm = () => true;
  await f.view.reset();
  assert.deepEqual(f.calls.slice(1), [{method: 'ingress.settings.reset', params: {expected_revision: {rejected}}}]);
  assert.match(f.statuses.at(-1).text, /重新读取后再恢复/);
});

test('ingress can reread, save repeatedly and reset after large rejected overlay recovery', async t => {
  const warnings = ['ingress_settings_file_reserved_environment'];
  const legacy = {...getResult, warnings, rejected_revision: '9007199254740991',
    revision_token: {rejected: '9007199254740991'}};
  const saved = ['9007199254740992', '9007199254740993', '9007199254740994'].map(revision => ({
    ...getResult, source: 'settings', warnings, rejected_revision: null,
    ...JSON.parse('{"revision":' + revision + ',"revision_token":{"effective":"' + revision + '"}}'),
  }));
  let stored = legacy, saves = 0;
  const f = fixture(t, {handler(method) {
    if (method === 'ingress.settings.save') stored = saved[saves++];
    if (method === 'ingress.settings.reset') stored = {...getResult, revision_token: {effective: '0'}};
    return clone(stored);
  }});

  await f.view.load();
  await f.view.save();
  await f.view.load();
  await f.view.save();
  assert.equal(saved[1].revision, 9007199254740992, 'JSON Number has rounded the legacy field');
  assert.match(f.node('settings-ingress-source').title, /版本 9007199254740993/);
  await f.view.save();
  await f.view.reset();
  assert.deepEqual(f.calls.map(({method, params}) => [method, params.expected_revision]), [
    ['ingress.settings.get', undefined],
    ['ingress.settings.save', {rejected: '9007199254740991'}],
    ['ingress.settings.get', undefined],
    ['ingress.settings.save', {effective: '9007199254740992'}],
    ['ingress.settings.save', {effective: '9007199254740993'}],
    ['ingress.settings.reset', {effective: '9007199254740994'}],
  ]);
  assert.deepEqual(f.errors, []);
  assert.deepEqual(f.view.response().expected_revision, {effective: '0'});
});

test('ingress can send an exact CAS reset for u64::MAX', async t => {
  const current = {...getResult, source: 'settings',
    ...JSON.parse('{"revision":18446744073709551615,"revision_token":{"effective":"18446744073709551615"}}')};
  const f = fixture(t, {handler: method => clone(method === 'ingress.settings.get' ? current : getResult)});
  await f.view.load();
  assert.match(f.node('settings-ingress-source').title, /版本 18446744073709551615/);
  await f.view.reset();
  assert.deepEqual(f.calls.at(-1), {method: 'ingress.settings.reset',
    params: {expected_revision: {effective: '18446744073709551615'}}});
});

test('ingress mutations refuse unavailable revisions instead of dropping CAS', async t => {
  let read;
  const f = fixture(t, {handler: () => clone(read)});
  const unavailable = [
    {revision: Number.MAX_SAFE_INTEGER + 1},
    {rejected_revision: '0'},
    {rejected_revision: '18446744073709551616'},
    {revision_token: null},
    {revision_token: {effective: 0}},
    {revision_token: {effective: '01'}},
    {revision_token: {effective: '18446744073709551616'}},
    {revision_token: {rejected: '0'}},
    {revision_token: {effective: '0', rejected: '1'}, rejected_revision: '1'},
  ];
  for (const fields of unavailable) {
    read = {...getResult, ...fields};
    await f.view.load();
    await f.view.save();
    assert.match(f.statuses.at(-1).text, /版本不可用/);
    await f.view.reset();
    assert.match(f.statuses.at(-1).text, /版本不可用/);
  }
  assert.deepEqual(f.calls.map(call => call.method), unavailable.map(() => 'ingress.settings.get'));
});

test('ingress save and reset require explicit restart/execution-surface confirmation', async t => {
  const f = fixture(t);
  await f.view.load();
  const messages = [];
  globalThis.confirm = message => { messages.push(String(message)); return false; };
  await f.view.save();
  await f.view.reset();
  assert.equal(f.calls.filter(call => call.method === 'ingress.settings.save').length, 0);
  assert.equal(f.calls.filter(call => call.method === 'ingress.settings.reset').length, 0);
  assert.match(messages[0], /扩大执行面/);
  assert.match(messages[0], /需重启 Core/);
  assert.match(messages[1], /重启 Core/);
});

test('a scoped reply cannot repopulate the ingress form after switching workspaces before render', async t => {
  const write = Promise.withResolvers();
  const f = fixture(t, {handler: method => method === 'ingress.settings.save' ? write.promise : clone(getResult)});
  f.state.workbench = true; f.state.workspaceId = 'workspace-a';
  await f.view.load();
  const pending = f.view.save();
  f.state.workspaceId = 'workspace-b';
  write.resolve({...getResult, revision: 11});
  await pending;
  assert.equal(f.view.response(), null);
  assert.equal(f.view.isBusy(), false);
  assert.equal(f.node('settings-ingress-name').value, '');
  await f.view.reset();
  assert.deepEqual(f.calls.map(call => call.method), ['ingress.settings.get', 'ingress.settings.save']);
  await f.view.load();
  assert.equal(f.view.response().expected_revision, 0);
  assert.deepEqual(f.errors, []);
});
