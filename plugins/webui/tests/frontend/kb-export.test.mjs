import test from 'node:test';
import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
import {createHash} from 'node:crypto';
import {Node,descendants} from './fake-dom.mjs';
import {createState} from '../../static/state.mjs';
import {createKbView as createKbViewBase,kbSupported,KB_CAPABILITIES,createKbExportView,kbExportSupported,KB_EXPORT_CAPABILITY,KB_EXPORT_LIMIT} from '../../static/views/kb.mjs';

// These KB suites exercise workspace operations; request that scope explicitly now that the UI defaults to global.
const createKbView = (state, options) => {
  const view = createKbViewBase(state, options);
  view.selectScope('workspace');
  return view;
};

const SHA = 'a'.repeat(64);
function ticks(n = 8) {
  return new Promise(resolve => setTimeout(resolve, n));
}
function fixture(t, caps = [KB_EXPORT_CAPABILITY]) {
  const nodes = new Map();
  const node = id => {
    if (!nodes.has(id)) {
      const created = new Node('div');
      Object.assign(created, {value:'', disabled:false, hidden:false, checked:false, open:false, maxLength:0});
      nodes.set(id, created);
    }
    return nodes.get(id);
  };
  const originalDocument = Object.getOwnPropertyDescriptor(globalThis, 'document');
  const originalConfirm = Object.getOwnPropertyDescriptor(globalThis, 'confirm');
  Object.defineProperty(globalThis, 'document', {configurable:true, value:{
    createElement: tag => new Node(tag), createElementNS: (_namespace, tag) => new Node(tag),
    createTextNode: value => new Node('#text', String(value)),
    getElementById: id => node(id), activeElement: null,
  }});
  globalThis.confirm = () => true;
  t.after(() => {
    if (originalDocument) Object.defineProperty(globalThis, 'document', originalDocument); else delete globalThis.document;
    if (originalConfirm) Object.defineProperty(globalThis, 'confirm', originalConfirm); else delete globalThis.confirm;
  });
  const state = createState();
  state.authenticated = true;
  state.session = {id:'session-1'};
  state.capabilities = new Set(caps);
  const calls = [];
  const rpc = {async call(method, params) { calls.push({method, params}); return handler(method, params, calls); }};
  let handler = () => { throw new Error('unexpected RPC'); };
  const statuses = [];
  const setHandler = next => { handler = next; };
  const scope = {value:'workspace'};
  const view = createKbExportView(state, {rpc, getScope: () => scope.value, onStatus:(value, kind) => statuses.push({value, kind})});
  return {state, rpc, calls, node, nodes, statuses, setHandler, view, scope};
}
function optionsReply(scope = 'workspace') {
  return {scope, temporary:true, not_full_backup:true, sensitive:true,
    max_archive_bytes:1048576, max_expanded_bytes:4194304,
    settings:{ttl_seconds:1800, max_concurrent:2, max_cached_exports:4,
      max_cache_bytes:8388608, max_build_seconds:120},
    notice:'归档只包含当前 scope 的敏感原文，是临时导出，不是完整备份。'};
}
function statusBase(operation = 'op-1', overrides = {}) {
  return {scope:'workspace', export_id:operation, operation_id:operation, state:'building',
    temporary:true, not_full_backup:true, sensitive:true, ...overrides};
}
function readyReply(overrides = {}) {
  const operation = overrides.operation_id ?? 'op-1';
  return {...statusBase(operation, {state:'ready'}), archive:{sha256:SHA, bytes:3},
    filename:'kb-export.zip', expires_at:'2026-11-04T00:00:00Z', format:'kb-export-v1',
    counts:{items:1, categories:0, tags:0}, ...overrides};
}
function cancelReply(overrides = {}) {
  const operation = overrides.operation_id ?? 'op-1';
  return {scope:'workspace', export_id:operation, operation_id:operation, effective:true,
    state:'cancelled', cancellation_requested:true, temporary:true, ...overrides};
}
function kbBaseReply(method, params) {
  if (method === 'grant.list') return {grants:[]};
  if (method === 'kb.observe.summary') return {scope:params.scope,schema_version:6,limits:{},usage:{used_bytes:1,limit_bytes:100,percent:1,warning:false,full:false},counts:{categories:0,tags:0,items:0,active_items:0,draft_items:0,evidence:0,relations:0,revisions:0},warnings:[],capabilities:KB_CAPABILITIES};
  if (method === 'kb.category.list') return {scope:params.scope,categories:[]};
  if (method === 'kb.tag.list') return {scope:params.scope,tags:[]};
  if (method === 'kb.item.list') return {scope:params.scope,total:0,offset:0,limit:50,items:[]};
  throw new Error('unexpected ' + method);
}

test('kb.export is capability-gated: old Core hides the section and sends zero export RPC', async t => {
  const f = fixture(t, []);
  assert.equal(kbExportSupported(f.state), false);
  assert.equal(f.node('settings-kb-export-details').hidden, true);
  assert.equal(await f.view.loadOptions(), false);
  assert.equal(await f.view.start(), false);
  assert.equal(f.calls.length, 0);
  assert.equal(f.node('settings-kb-export-details').hidden, true);

  const old = fixture(t, KB_CAPABILITIES);
  old.setHandler(kbBaseReply);
  const view = createKbView(old.state, {rpc:old.rpc, onStatus:(_value, _kind) => {}});
  assert.equal(await view.load(), true);
  assert.equal(old.node('settings-kb-export-details').hidden, true);
  assert.equal(old.calls.some(call => call.method.startsWith('kb.export.')), false);
  old.node('settings-kb-export-options').onclick();
  await ticks();
  assert.equal(old.calls.some(call => call.method.startsWith('kb.export.')), false);
});

test('options, explicit start confirm/cancel, and cancel confirmation send exactly the expected RPCs', async t => {
  let startParams = null, cancelCalls = 0, confirms = 0;
  const f = fixture(t);
  f.setHandler((method, params) => {
    if (method === 'kb.export.options') return {...optionsReply(params.scope), notice:'<img src=x onerror=alert(1)>'};
    if (method === 'kb.export') { startParams = params; return statusBase(params.operation_id); }
    if (method === 'kb.export.cancel') { cancelCalls++; return cancelReply({operation_id:startParams.operation_id,effective:false,state:'cancellation_requested'}); }
    throw new Error('unexpected ' + method);
  });
  assert.equal(f.node('settings-kb-export-start').disabled, false, 'start is usable without the optional options read');
  f.node('settings-kb-export-options').onclick();
  for (let i = 0; i < 20 && !f.calls.some(call => call.method === 'kb.export.options'); i++) await ticks(1);
  await ticks();
  assert.equal(f.calls.filter(call => call.method === 'kb.export.options').length, 1);
  assert.deepEqual(f.calls[0].params, {scope:'workspace'});
  assert.match(f.node('settings-kb-export-options-meta').textContent, /临时：是/);
  assert.match(f.node('settings-kb-export-options-meta').textContent, /非完整备份：是/);
  assert.match(f.node('settings-kb-export-options-meta').textContent, /敏感原文：是/);
  assert.match(f.node('settings-kb-export-options-notice').textContent, /<img src=x onerror=alert\(1\)>/);
  assert.equal(f.node('settings-kb-export-options-notice').children.length, 0, 'server notice is text, not HTML');
  assert.equal(f.node('settings-kb-export-start').disabled, false);

  globalThis.confirm = () => { confirms++; return false; };
  assert.equal(await f.view.start(), false);
  assert.equal(startParams, null);
  assert.equal(confirms, 1);
  assert.match(f.statuses.at(-1).value, /已取消导出/);
  assert.equal(f.node('settings-kb-export-start').disabled, false);

  globalThis.confirm = () => { confirms++; return true; };
  assert.equal(await f.view.start(), true);
  assert.equal(confirms, 2);
  assert.deepEqual(Object.keys(startParams).sort(), ['confirm','operation_id','scope']);
  assert.equal(startParams.scope, 'workspace');
  assert.equal(startParams.confirm, true);
  assert.match(startParams.operation_id, /^[0-9a-f-]{36}$/);
  assert.equal(f.view.context().state, 'building');
  assert.equal(f.node('settings-kb-export-refresh').disabled, false);
  assert.equal(f.node('settings-kb-export-cancel').disabled, false);
  assert.equal(f.node('settings-kb-export-download').disabled, true);
  assert.equal(f.node('settings-kb-export-start').disabled, true);
  assert.match(f.node('settings-kb-export-start').textContent, /确认导出当前范围/);
  const startCalls = f.calls.filter(call => call.method === 'kb.export').length;
  assert.equal(await f.view.start(), false, 'a start while an export is building is rejected locally');
  assert.equal(f.calls.filter(call => call.method === 'kb.export').length, startCalls);
  assert.equal(f.node('settings-kb-export-start').disabled, true);

  globalThis.confirm = () => false;
  assert.equal(await f.view.cancel(), false);
  assert.equal(cancelCalls, 0, 'cancel confirmation rejection sends zero RPC');
  assert.match(f.statuses.at(-1).value, /未发送任何请求/);
  globalThis.confirm = () => true;
  assert.equal(await f.view.cancel(), true);
  assert.equal(cancelCalls, 1);
  assert.deepEqual(f.calls.filter(call => call.method === 'kb.export.cancel')[0].params,
    {scope:'workspace', export_id:startParams.operation_id});
  assert.equal(f.view.context().state, 'cancellation_requested');
  assert.equal(f.node('settings-kb-export-cancel').disabled, true);
  assert.equal(f.node('settings-kb-export-download').disabled, true);
});

test('explicit status refresh presents ready without polling and internal invalid responses never fake ready', async t => {
  let statusCalls = 0, operation = '';
  const f = fixture(t);
  f.setHandler((method, params) => {
    if (method === 'kb.export.options') return optionsReply(params.scope);
    if (method === 'kb.export') { operation = params.operation_id; return statusBase(operation); }
    if (method === 'kb.export.status') {
      statusCalls++;
      return readyReply({operation_id:operation, archive:{sha256:'bad', bytes:3}});
    }
    throw new Error('unexpected ' + method);
  });
  await f.view.loadOptions();
  await f.view.start();
  assert.equal(await f.view.refresh(), false);
  assert.equal(statusCalls, 1);
  assert.equal(f.view.context().state, 'building', 'invalid ready response leaves the old building state');
  assert.equal(f.node('settings-kb-export-download').disabled, true);
  assert.match(f.statuses.at(-1).value, /不合法/);

  const ok = fixture(t);
  ok.setHandler((method, params) => {
    if (method === 'kb.export.options') return optionsReply(params.scope);
    if (method === 'kb.export') { operation = params.operation_id; return statusBase(operation); }
    if (method === 'kb.export.status') { statusCalls++; return readyReply({operation_id:operation}); }
    throw new Error('unexpected ' + method);
  });
  await ok.view.loadOptions();
  await ok.view.start();
  statusCalls = 0;
  assert.equal(await ok.view.refresh(), true);
  assert.equal(statusCalls, 1, 'refresh is explicit and does not poll');
  assert.equal(ok.view.context().state, 'ready');
  assert.equal(ok.node('settings-kb-export-download').disabled, false);
  assert.equal(ok.node('settings-kb-export-refresh').disabled, false);
  assert.match(ok.node('settings-kb-export-archive').textContent, /kb-export\.zip/);
  assert.match(ok.node('settings-kb-export-archive').textContent, /kb-export-v1/);
  assert.equal(ok.node('settings-kb-export-warning').hidden, false);
});

test('asset pagination assembles the strict size-checked Blob and uses only a temporary object URL + download filename', async t => {
  const bytes = 130000;
  const chunks = [Buffer.alloc(65536, 0x41), Buffer.alloc(bytes - 65536, 0x42)];
  const downloadHash = createHash('sha256').update(Buffer.concat(chunks)).digest('hex');
  let assetCalls = 0, blob = null, anchor = null, revoked = null, exportId = '';
  const f = fixture(t);
  f.setHandler((method, params) => {
    if (method === 'kb.export.options') return optionsReply(params.scope);
    if (method === 'kb.export') { exportId = params.operation_id; return readyReply({operation_id:params.operation_id, archive:{sha256:downloadHash, bytes},
      filename:'kb-<img onerror=alert(1)>.zip'}); }
    if (method === 'kb.export.asset') {
      assetCalls++;
      assert.equal(params.scope, 'workspace');
      assert.equal(params.export_id, exportId);
      assert.deepEqual(params.reference, {sha256:downloadHash, bytes});
      assert.equal(params.limit, KB_EXPORT_LIMIT);
      const index = params.offset === 0 ? 0 : 1;
      assert.equal(params.offset, index === 0 ? 0 : 65536);
      return {data_base64:chunks[index].toString('base64'), next_offset:params.offset + chunks[index].length,
        eof:index === chunks.length - 1, bytes};
    }
    throw new Error('unexpected ' + method);
  });
  await f.view.loadOptions();
  await f.view.start();
  assert.equal(f.view.context().state, 'ready');
  const originalCreate = globalThis.document.createElement;
  const originalURL = globalThis.URL;
  const originalBody = globalThis.document.body;
  globalThis.document.createElement = tag => {
    if (tag !== 'a') return originalCreate(tag);
    anchor = {href:'',download:'',rel:'',clicked:0,removed:0,
      click() { this.clicked++; }, remove() { this.removed++; }};
    return anchor;
  };
  globalThis.document.body = {append() {}};
  globalThis.URL = {...originalURL,
    createObjectURL(value) { blob = value; return 'blob:kb-export-temp'; },
    revokeObjectURL(value) { revoked = value; }};
  t.after(() => {
    if (globalThis.document) {
      globalThis.document.createElement = originalCreate;
      if (originalBody === undefined) delete globalThis.document.body; else globalThis.document.body = originalBody;
    }
    globalThis.URL = originalURL;
  });
  assert.equal(await f.view.download(), true);
  assert.equal(assetCalls, 2);
  assert.ok(blob);
  assert.equal(blob.size, bytes);
  assert.equal(anchor.href, 'blob:kb-export-temp');
  assert.equal(anchor.download, 'kb-<img onerror=alert(1)>.zip');
  assert.equal(anchor.clicked, 1);
  assert.equal(anchor.removed, 1);
  assert.equal(f.calls.filter(call => call.method === 'kb.export.asset').length, 2);
  await new Promise(resolve => setTimeout(resolve, 1100));
  assert.equal(revoked, 'blob:kb-export-temp');
  assert.match(f.statuses.at(-1).value, /已生成下载/);
  assert.match(f.node('settings-kb-export-archive').textContent, /filename：kb-<img onerror=alert\(1\)>\.zip/);
  assert.equal(f.node('settings-kb-export-archive').children.length, 0, 'server filename is text, not HTML');
  assert.equal(f.node('settings-kb-export-download').disabled, false);
});

test('invalid asset offset/size/eof is rejected before any Blob or download', async t => {
  let downloadCalls = 0;
  const f = fixture(t);
  f.setHandler((method, params) => {
    if (method === 'kb.export.options') return optionsReply(params.scope);
    if (method === 'kb.export') return readyReply({operation_id:params.operation_id, archive:{sha256:SHA, bytes:3}});
    if (method === 'kb.export.asset') { downloadCalls++; return {data_base64:'QUFB', next_offset:2, eof:true, bytes:3}; }
    throw new Error('unexpected ' + method);
  });
  await f.view.loadOptions();
  await f.view.start();
  assert.equal(await f.view.download(), false);
  assert.equal(downloadCalls, 1);
  assert.match(f.statuses.at(-1).value, /下载失败/);
  assert.equal(f.node('settings-kb-export-download').disabled, false);
});

test('scope/session/clear invalidate in-flight generations and late responses never install a snapshot', async t => {
  let resolveStart;
  const f = fixture(t);
  f.setHandler((method, params) => {
    if (method === 'kb.export.options') return optionsReply(params.scope);
    if (method === 'kb.export') return new Promise(resolve => { resolveStart = resolve; });
    throw new Error('unexpected ' + method);
  });
  await f.view.loadOptions();
  const pending = f.view.start();
  for (let i = 0; i < 20 && !resolveStart; i++) await ticks(1);
  f.scope.value = 'global';
  f.view.clear();
  resolveStart(statusBase('op-1'));
  assert.equal(await pending, false);
  assert.equal(f.view.context(), null, 'scope/clear generation rejects the late start');
  assert.equal(f.node('settings-kb-export-details').hidden, false);

  let resolveRefresh, operation = '';
  const g = fixture(t);
  g.setHandler((method, params) => {
    if (method === 'kb.export.options') return optionsReply(params.scope);
    if (method === 'kb.export') { operation = params.operation_id; return statusBase(operation); }
    if (method === 'kb.export.status') return new Promise(resolve => { resolveRefresh = resolve; });
    throw new Error('unexpected ' + method);
  });
  await g.view.loadOptions();
  await g.view.start();
  const refresh = g.view.refresh();
  for (let i = 0; i < 20 && !resolveRefresh; i++) await ticks(1);
  g.state.session = {id:'session-2'};
  g.view.render();
  resolveRefresh(readyReply({operation_id:operation}));
  assert.equal(await refresh, false);
  assert.equal(g.view.context(), null, 'session change rejects the late status');

  const h = fixture(t);
  h.setHandler((method, params) => {
    if (method === 'kb.export.options') return optionsReply(params.scope);
    if (method === 'kb.export') return readyReply({operation_id:params.operation_id});
    throw new Error('unexpected ' + method);
  });
  await h.view.loadOptions();
  assert.equal(await h.view.start(), true);
  const beforeClear = h.calls.length;
  h.view.clear();
  assert.equal(h.view.context(), null);
  assert.equal(h.view.options(), null);
  assert.equal(h.calls.length, beforeClear, 'clear is local and sends no RPC');
  assert.equal(h.node('settings-kb-export-start').disabled, false, 'clear leaves start usable without options');
  assert.equal(h.node('settings-kb-export-download').disabled, true);
});

test('global Grant errors are visible, malformed start/options cannot become ready, and repeat starts send one RPC', async t => {
  const denied = fixture(t);
  denied.setHandler(method => {
    if (method === 'kb.export.options') throw new Error('global grant denied');
    throw new Error('unexpected ' + method);
  });
  assert.equal(await denied.view.loadOptions(), false);
  assert.match(denied.statuses.at(-1).value, /global grant denied/);
  assert.equal(denied.view.context(), null);

  const malformed = fixture(t);
  malformed.setHandler(method => {
    if (method === 'kb.export.options') return optionsReply('workspace');
    if (method === 'kb.export') return {scope:'workspace', export_id:'export-1', state:'ready'};
    throw new Error('unexpected ' + method);
  });
  await malformed.view.loadOptions();
  assert.equal(await malformed.view.start(), false);
  assert.equal(malformed.view.context(), null);

  const mismatch = fixture(t);
  mismatch.setHandler((method, params) => {
    if (method === 'kb.export') return statusBase(params.operation_id, {export_id:'different-export'});
    throw new Error('unexpected ' + method);
  });
  globalThis.confirm = () => true;
  assert.equal(await mismatch.view.start(), false, 'start must reject export_id != operation_id');
  assert.equal(mismatch.view.context(), null);
  assert.match(mismatch.statuses.at(-1).value, /导出/);

  let resolveStart, starts = 0, confirms = 0, repeatOperation = '';
  const repeat = fixture(t);
  repeat.setHandler((method, params) => {
    if (method === 'kb.export.options') return optionsReply(params.scope);
    if (method === 'kb.export') { starts++; repeatOperation = params.operation_id;
      return new Promise(resolve => { resolveStart = resolve; }); }
    throw new Error('unexpected ' + method);
  });
  globalThis.confirm = () => { confirms++; return true; };
  await repeat.view.loadOptions();
  const first = repeat.view.start();
  for (let i = 0; i < 20 && !resolveStart; i++) await ticks(1);
  assert.equal(await repeat.view.start(), false);
  assert.equal(starts, 1);
  assert.equal(confirms, 1);
  resolveStart(statusBase(repeatOperation));
  assert.equal(await first, true);
});

test('export HTML/CSS documents the frozen boundary and 438px wrapping', () => {
  const html = readFileSync(new URL('../../static/index.html', import.meta.url), 'utf8');
  const css = readFileSync(new URL('../../static/styles.css', import.meta.url), 'utf8');
  assert.match(html, /id="settings-kb-export-details"[^>]*hidden/);
  for (const id of ['settings-kb-export-options','settings-kb-export-start','settings-kb-export-refresh',
    'settings-kb-export-cancel','settings-kb-export-download','settings-kb-export-status']) {
    assert.match(html, new RegExp('id="' + id + '"'));
  }
  assert.match(html, /敏感原文/);
  assert.match(html, /不是完整备份/);
  assert.match(html, /Core 重启后失效/);
  assert.match(html, /不跨 workspace/);
  assert.match(css, /#settings-kb-export-details \.actions\{[^}]*flex-wrap:wrap/);
  assert.match(css, /#settings-kb-export-details \.actions button\{[^}]*white-space:normal/);
  assert.match(css, /#settings-kb-export-meta[^{]*\{[^}]*overflow-wrap:anywhere/);
});

test('complete KB view exposes export only when the independent kb.export capability exists', async t => {
  const f = fixture(t, [...KB_CAPABILITIES, KB_EXPORT_CAPABILITY]);
  f.setHandler((method, params) => {
    if (method === 'kb.export.options') return optionsReply(params.scope);
    if (method === 'kb.export') return readyReply({operation_id:params.operation_id});
    return kbBaseReply(method, params);
  });
  const view = createKbView(f.state, {rpc:f.rpc, onStatus:(_value, _kind) => {}});
  assert.equal(kbSupported(f.state), true);
  assert.equal(await view.load(), true);
  assert.equal(f.node('settings-kb-export-details').hidden, false);
  f.node('settings-kb-export-options').onclick();
  for (let i = 0; i < 20 && !f.calls.some(call => call.method === 'kb.export.options'); i++) await ticks(1);
  assert.equal(f.calls.filter(call => call.method === 'kb.export.options').length, 1);
  assert.deepEqual(f.calls.find(call => call.method === 'kb.export.options').params, {scope:'workspace'});
  for (let i = 0; i < 20 && !view.exportView().options(); i++) await ticks(1);
  assert.equal(await view.exportView().start(), true);
  assert.equal(view.exportView().context().state, 'ready');
  assert.match(f.node('settings-kb-export-status').textContent, /导出已就绪/);
  assert.doesNotMatch(f.node('settings-kb-status').textContent, /导出已就绪/,
    'export status must not overwrite the KB panel status');
  f.node('settings-kb-scope').value = 'global';
  f.node('settings-kb-scope').onchange();
  await ticks();
  assert.equal(view.exportView().context(), null, 'KB scope switch clears the export generation');
  assert.equal(f.node('settings-kb-export-details').hidden, false);
  assert.equal(f.calls.some(call => call.method === 'kb.export.status' || call.method === 'kb.export.cancel'), false);
});

test('forged archive sha256 blocks the download before any Blob or object URL', async t => {
  const f = fixture(t);
  f.setHandler((method, params) => {
    if (method === 'kb.export.options') return optionsReply(params.scope);
    if (method === 'kb.export') return readyReply({operation_id:params.operation_id,
      archive:{sha256:'0'.repeat(64), bytes:3}});
    if (method === 'kb.export.asset') return {data_base64:'QUFB', next_offset:3, eof:true, bytes:3};
    throw new Error('unexpected ' + method);
  });
  await f.view.loadOptions();
  await f.view.start();
  const originalCreate = globalThis.document.createElement;
  let created = false;
  globalThis.document.createElement = tag => { if (tag === 'a') created = true; return originalCreate(tag); };
  t.after(() => { globalThis.document.createElement = originalCreate; });
  assert.equal(await f.view.download(), false);
  assert.equal(created, false);
  assert.match(f.statuses.at(-1).value, /SHA-256/);
  assert.equal(f.node('settings-kb-export-download').disabled, false);
});

test('ready terminal allows a new export with a new operation while status/asset use only the new context', async t => {
  const bytes = Buffer.from('AAA');
  const reference = createHash('sha256').update(bytes).digest('hex');
  const starts = [], statuses = [], assets = [];
  let currentOperation = '';
  const f = fixture(t);
  f.setHandler((method, params) => {
    if (method === 'kb.export.options') return optionsReply(params.scope);
    if (method === 'kb.export') {
      starts.push(params);
      currentOperation = params.operation_id;
      return readyReply({scope:params.scope, export_id:params.operation_id,
        operation_id:params.operation_id, archive:{sha256:reference, bytes:bytes.length},
        filename:'kb-export-' + starts.length + '.zip'});
    }
    if (method === 'kb.export.status') {
      statuses.push(params);
      return readyReply({scope:params.scope, export_id:params.export_id,
        operation_id:currentOperation, archive:{sha256:reference, bytes:bytes.length},
        filename:'kb-export-new.zip'});
    }
    if (method === 'kb.export.asset') {
      assets.push(params);
      return {data_base64:bytes.toString('base64'), next_offset:bytes.length, eof:true, bytes:bytes.length};
    }
    throw new Error('unexpected ' + method);
  });
  await f.view.loadOptions();
  globalThis.confirm = () => true;
  assert.equal(await f.view.start(), true);
  assert.equal(f.view.context().state, 'ready');
  assert.equal(f.node('settings-kb-export-start').disabled, false);
  assert.match(f.node('settings-kb-export-start').textContent, /开始新导出/);
  const first = starts[0];
  const firstOptions = f.view.options();
  assert.ok(firstOptions);

  globalThis.confirm = () => false;
  assert.equal(await f.view.start(), false);
  assert.equal(starts.length, 1, 'cancelling the new-export confirm must not clear the old context');
  assert.equal(f.view.context().export_id, first.operation_id);
  assert.equal(f.view.options(), firstOptions);

  globalThis.confirm = () => true;
  assert.equal(await f.view.start(), true);
  assert.equal(starts.length, 2);
  assert.equal(starts[1].scope, 'workspace');
  assert.equal(starts[1].confirm, true);
  assert.notEqual(starts[1].operation_id, first.operation_id, 'a new export must generate a new operation_id');
  assert.equal(f.view.context().export_id, starts[1].operation_id);
  assert.equal(f.view.options(), firstOptions, 'new export preserves the options read');
  assert.equal(f.view.context().operation_id, starts[1].operation_id);

  assert.equal(await f.view.refresh(), true);
  assert.equal(statuses.length, 1);
  assert.equal(statuses[0].export_id, starts[1].operation_id, 'status must use the new export_id, not the old context');
  assert.equal(statuses[0].scope, 'workspace');

  const originalCreate = globalThis.document.createElement;
  const originalURL = globalThis.URL;
  let anchor = null;
  globalThis.document.createElement = tag => {
    if (tag !== 'a') return originalCreate(tag);
    anchor = {href:'',download:'',clicked:0,click(){this.clicked++;},remove(){}};
    return anchor;
  };
  globalThis.URL = {...originalURL, createObjectURL:() => 'blob:new-export', revokeObjectURL:() => {}};
  t.after(() => {
    if (globalThis.document) globalThis.document.createElement = originalCreate;
    globalThis.URL = originalURL;
  });
  assert.equal(await f.view.download(), true);
  assert.equal(assets.length, 1);
  assert.equal(assets[0].export_id, starts[1].operation_id, 'asset must use the new export_id');
  assert.deepEqual(assets[0].reference, {sha256:reference, bytes:bytes.length});
  assert.equal(anchor.download, 'kb-export-new.zip');
  assert.equal(f.calls.some(call => call.method === 'kb.export.cancel'), false,
    'starting a new export must not cancel or overwrite the server-side old task');
});

test('every terminal state exposes the explicit new-export entry point', async t => {
  for (const terminal of ['cancelled','timed_out','failed','expired']) {
    let starts = 0, operation = '';
    const f = fixture(t);
    f.setHandler((method, params) => {
      if (method === 'kb.export.options') return optionsReply(params.scope);
      if (method === 'kb.export') {
        starts++;
        if (starts === 1) { operation = params.operation_id; return statusBase(operation); }
        return readyReply({operation_id:params.operation_id});
      }
      if (method === 'kb.export.status') return statusBase(operation, {state:terminal});
      throw new Error('unexpected ' + method);
    });
    globalThis.confirm = () => true;
    await f.view.loadOptions();
    assert.equal(await f.view.start(), true);
    assert.equal(await f.view.refresh(), true);
    assert.equal(f.view.context().state, terminal);
    assert.equal(f.node('settings-kb-export-start').disabled, false, terminal + ' must allow a new export');
    assert.match(f.node('settings-kb-export-start').textContent, /开始新导出/);
    assert.equal(await f.view.start(), true);
    assert.equal(starts, 2);
    assert.equal(f.view.context().state, 'ready');
    assert.equal(f.calls.some(call => call.method === 'kb.export.cancel'), false);
  }
});
