import test from 'node:test';
import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
import {Node,descendants} from './fake-dom.mjs';
import {createState} from '../../static/state.mjs';
import {createKbView as createKbViewBase,KB_CAPABILITIES,KB_AUDIT_QUERY,KB_AUDIT_GET} from '../../static/views/kb.mjs';

// These KB suites exercise workspace operations; request that scope explicitly now that the UI defaults to global.
const createKbView = (state, options) => {
  const view = createKbViewBase(state, options);
  view.selectScope('workspace');
  return view;
};

const AUDIT_ID = '11111111-1111-4111-8111-111111111111';
const OPERATION_ID = '22222222-2222-4222-8222-222222222222';
const PROPOSAL_ID = '33333333-3333-4333-8333-333333333333';
const TARGET_ID = '44444444-4444-4444-8444-444444444444';
const OTHER_ID = '55555555-5555-4555-8555-555555555555';
const DIGEST = 'a'.repeat(64);
const COVERAGE = ['action','scope_id','item_id','actor','result','scope'];
const UNSUPPORTED = {id:OTHER_ID, operation_id:null, item_id:null,
  action:'kb.export', actor:'exporter', created_at:'2026-11-05T00:00:00Z'};

function row(action = 'proposal.create', overrides = {}) {
  return {id:AUDIT_ID, operation_id:OPERATION_ID, item_id:TARGET_ID,
    action, actor:'reviewer', created_at:'2026-11-05T00:00:00Z', ...overrides};
}
function resultFor(action) {
  if (action === 'proposal.create') return {proposal_id:PROPOSAL_ID, target_item_id:TARGET_ID,
    base_revision:4, candidate_digest:'b'.repeat(64), status:'pending_review'};
  if (action === 'proposal.approve') return {proposal_id:PROPOSAL_ID, target_item_id:TARGET_ID,
    proposal_revision:2, applied_revision:5};
  if (action === 'proposal.reject') return {proposal_id:PROPOSAL_ID, target_item_id:TARGET_ID, revision:2};
  if (action === 'scope.archive') return {archived:true, changed:true};
  if (action === 'scope.restore') return {archived:false, changed:true};
  return {export_id:OPERATION_ID, archive:{sha256:'c'.repeat(64), bytes:123}, sensitive:true};
}
function detailFor(auditRow, overrides = {}) {
  return {scope:'workspace', audit:auditRow, result:resultFor(auditRow.action), digest:DIGEST,
    integrity:'verified', digest_coverage:[...COVERAGE], ...overrides};
}
function listFor(params, rows) {
  return {scope:params.scope, total:rows.length, offset:params.offset, limit:params.limit, audits:rows};
}
function fixture(t, {list = true, get = true, auditRow = row(), detailHandler, listHandler} = {}) {
  const nodes = new Map();
  const node = id => {
    if (!nodes.has(id)) {
      const created = new Node('div');
      Object.assign(created, {value:'', disabled:false, hidden:false, checked:false, open:false, maxLength:0});
      nodes.set(id, created);
    }
    return nodes.get(id);
  };
  const original = Object.getOwnPropertyDescriptor(globalThis, 'document');
  Object.defineProperty(globalThis, 'document', {configurable:true, value:{
    createElement:tag => new Node(tag), createElementNS:(_ns, tag) => new Node(tag),
    createTextNode:value => new Node('#text', String(value)),
    getElementById:id => node(id), activeElement:null,
  }});
  t.after(() => { if (original) Object.defineProperty(globalThis, 'document', original); else delete globalThis.document; });
  const state = createState();
  state.authenticated = true; state.session = {id:'session-1'};
  state.capabilities = new Set(KB_CAPABILITIES);
  if (list) state.capabilities.add(KB_AUDIT_QUERY);
  if (get) state.capabilities.add(KB_AUDIT_GET);
  const calls = [];
  const item = {id:TARGET_ID, category_id:'cat-1', title:'Item', body:'body', process:'p', structure:'s',
    relation_summary:'r', status:'active', confidence:0.5, revision:4, tags:[], related_labels:[],
    created_at:'2026-11-05T00:00:00Z', updated_at:'2026-11-05T00:00:00Z', evidence:[], relations:[]};
  const rpc = {async call(method, params) {
    calls.push({method, params});
    if (method === 'grant.list') return {grants:[]};
    if (method === 'kb.observe.summary') return {scope:params.scope, schema_version:6,
      limits:{}, usage:{used_bytes:1,limit_bytes:100,percent:1,warning:false,full:false},
      counts:{categories:1,tags:0,items:1,active_items:1,draft_items:0,evidence:0,relations:0,revisions:0},
      warnings:[], capabilities:[...state.capabilities]};
    if (method === 'kb.category.list') return {scope:params.scope, categories:[{id:'cat-1',parent_id:null,name:'Cat',depth:1,revision:1}]};
    if (method === 'kb.tag.list') return {scope:params.scope,tags:[]};
    if (method === 'kb.item.list') return {scope:params.scope,total:1,offset:0,limit:50,items:[item]};
    if (method === KB_AUDIT_QUERY) return listHandler ? listHandler(params) : listFor(params, [UNSUPPORTED, auditRow]);
    if (method === KB_AUDIT_GET) {
      if (!detailHandler) return detailFor(auditRow);
      return detailHandler(params, auditRow);
    }
    throw new Error('unexpected RPC ' + method);
  }};
  const view = createKbView(state, {rpc, onStatus:() => {}});
  return {state, view, calls, node, auditRow};
}
async function until(predicate, label = 'condition') {
  for (let index = 0; index < 100; index++) {
    if (predicate()) return true;
    await new Promise(resolve => setTimeout(resolve, 0));
  }
  assert.fail('timed out: ' + label);
}
function listCalls(f) { return f.calls.filter(call => call.method === KB_AUDIT_QUERY); }
function getCalls(f) { return f.calls.filter(call => call.method === KB_AUDIT_GET); }
async function read(f) {
  assert.equal(await f.view.load(), true);
  f.node('settings-kb-audit-read').onclick();
  await until(() => listCalls(f).length === 1, 'audit list');
  await until(() => f.node('settings-kb-audits').children.some(row => row.getAttribute('data-audit-id')), 'audit rows');
}
function openButton(f, id = AUDIT_ID) {
  const rowNode = f.node('settings-kb-audits').children.find(row => row.getAttribute('data-audit-id') === id);
  return descendants(rowNode).find(node => node.tagName === 'BUTTON' && node.textContent === '打开审核记录');
}

test('capability matrix preserves list-only behavior and never infers get or list', async t => {
  const listed = fixture(t, {get:false});
  await read(listed);
  assert.equal(listed.node('settings-kb-audit-details').hidden, false);
  assert.equal(openButton(listed), undefined);
  assert.equal(await listed.view.openAuditDetail(listed.auditRow), false);
  assert.equal(getCalls(listed).length, 0);

  const getOnly = fixture(t, {list:false, get:true});
  assert.equal(await getOnly.view.load(), true);
  assert.equal(getOnly.node('settings-kb-audit-details').hidden, true);
  getOnly.node('settings-kb-audit-read').onclick();
  assert.equal(await getOnly.view.openAuditDetail(getOnly.auditRow), false);
  assert.equal(listCalls(getOnly).length, 0);
  assert.equal(getCalls(getOnly).length, 0);

  const old = fixture(t, {list:false, get:false});
  assert.equal(await old.view.load(), true);
  assert.equal(old.node('settings-kb-audit-details').hidden, true);
  assert.equal(listCalls(old).length + getCalls(old).length, 0);
});

test('capability transitions distinguish list-only from list plus detail and scope the list notice', async t => {
  const f = fixture(t);
  assert.equal(await f.view.load(), true);
  f.state.capabilities.delete(KB_AUDIT_GET);
  f.view.syncSession(false);
  let summary = f.node('settings-kb-audit-summary').textContent;
  assert.match(summary, /未声明 kb\.audit\.get/);
  assert.match(summary, /详情隐藏且不会发送 get/);
  assert.doesNotMatch(summary, /列表与五类详情/);
  assert.equal(f.node('settings-kb-audit-details').hidden, false);
  assert.equal(f.node('settings-kb-audit-detail').hidden, true);

  f.state.capabilities.add(KB_AUDIT_GET);
  f.view.syncSession(false);
  summary = f.node('settings-kb-audit-summary').textContent;
  assert.match(summary, /列表与五类详情能力已恢复/);
  assert.equal(getCalls(f).length, 0, 'capability transitions must not query detail');

  const html = readFileSync(new URL('../../static/index.html', import.meta.url), 'utf8');
  assert.match(html, /列表不展示 result_json、digest、scope_id/);
  assert.match(html, /五类 proposal\/scope 详情仅在独立 kb\.audit\.get 能力下显式打开/);
});

test('explicit open and reload bind exact request/result and limited integrity, without other RPC', async t => {
  const auditRow = row('proposal.create', {actor:'<img src=x onerror=alert(1)>'});
  const f = fixture(t, {auditRow});
  await read(f);
  const open = openButton(f);
  assert.ok(open);
  open.onclick();
  await until(() => getCalls(f).length === 1 && !!f.view.auditDetail(), 'detail open');
  assert.deepEqual(getCalls(f)[0].params, {scope:'workspace', id:AUDIT_ID});
  assert.equal(f.view.auditDetail().result.candidate_digest, 'b'.repeat(64));
  assert.equal(f.node('settings-kb-audit-detail-integrity').textContent.includes('id / operation_id / created_at 不在 digest 内'), true);
  assert.match(f.node('settings-kb-audit-detail-integrity').textContent, /不是防伪签名/);
  assert.doesNotMatch(f.node('settings-kb-audit-detail-integrity').textContent, /六字段.*verified|envelope.*verified/);
  assert.equal(descendants(f.node('settings-kb-audit-detail')).some(node => node.tagName === 'IMG' || node.tagName === 'SCRIPT'), false);
  assert.equal(f.calls.some(call => ['kb.item.get','kb.proposal.get','kb.export.asset'].includes(call.method)), false);
  f.node('settings-kb-audit-reload-detail').onclick();
  await until(() => getCalls(f).length === 2, 'detail reload');
  assert.deepEqual(getCalls(f)[1].params, {scope:'workspace', id:AUDIT_ID});
  assert.equal(listCalls(f).length, 1, 'detail open/reload must not refresh the list');

  const unsupportedOpen = openButton(f, OTHER_ID);
  assert.equal(unsupportedOpen, undefined);
  assert.equal(await f.view.openAuditDetail(UNSUPPORTED), false);
  assert.equal(getCalls(f).length, 2, 'export/unsupported action must not issue get');
});

test('all five action result whitelists are accepted independently', async t => {
  for (const action of ['proposal.create','proposal.approve','proposal.reject','scope.archive','scope.restore']) {
    const f = fixture(t, {auditRow:row(action)});
    await read(f);
    assert.equal(await f.view.openAuditDetail(f.auditRow), true, action);
    assert.deepEqual(f.view.auditDetail().result, resultFor(action), action);
  }
});

test('malformed detail envelopes fail closed including coverage and export-shaped payloads', async t => {
  const auditRow = row();
  const variants = [
    ['unknown top-level', detailFor(auditRow, {extra:true})],
    ['missing coverage', (() => { const value = detailFor(auditRow); delete value.digest_coverage; return value; })()],
    ['broader coverage', detailFor(auditRow, {digest_coverage:[...COVERAGE,'created_at']})],
    ['reordered coverage', detailFor(auditRow, {digest_coverage:[...COVERAGE].reverse()})],
    ['wrong integrity', detailFor(auditRow, {integrity:'verified_all_fields'})],
    ['uppercase digest', detailFor(auditRow, {digest:'A'.repeat(64)})],
    ['wrong audit id', detailFor(auditRow, {audit:row('proposal.create', {id:OTHER_ID})})],
    ['wrong operation id', detailFor(auditRow, {audit:row('proposal.create', {operation_id:OTHER_ID})})],
    ['wrong created_at', detailFor(auditRow, {audit:row('proposal.create', {created_at:'tampered'})})],
    ['extra body', detailFor(auditRow, {result:{...resultFor('proposal.create'), body:'SECRET-BODY'}})],
    ['export handle', detailFor(auditRow, {result:resultFor('kb.export')})],
    ['null proposal id', detailFor(auditRow, {result:{...resultFor('proposal.create'), proposal_id:'00000000-0000-0000-0000-000000000000'}})],
  ];
  for (const [label, response] of variants) {
    const f = fixture(t, {auditRow, detailHandler:() => response});
    await read(f);
    assert.equal(await f.view.openAuditDetail(f.auditRow), false, label);
    assert.equal(f.view.auditDetail(), null, label);
    assert.equal(f.node('settings-kb-audit-detail-status').textContent.includes('exact row/result/digest_coverage'), true, label);
    assert.equal(f.node('settings-kb-audit-detail-result').textContent.includes('SECRET-BODY'), false, label);
  }
});

test('errors clear prior detail and list refresh invalidates a late response', async t => {
  let fail = false;
  const f = fixture(t, {detailHandler:() => { if (fail) throw new Error('detail failed'); return detailFor(row()); }});
  await read(f);
  assert.equal(await f.view.openAuditDetail(f.auditRow), true);
  fail = true;
  assert.equal(await f.view.reloadAuditDetail(), false);
  assert.equal(f.view.auditDetail(), null);
  assert.match(f.node('settings-kb-audit-detail-status').textContent, /detail failed/);
  assert.equal(f.node('settings-kb-audit-detail-result').textContent.includes('candidate_digest'), false);

  let resolveDetail;
  const pending = fixture(t, {detailHandler:() => new Promise(resolve => { resolveDetail = resolve; })});
  await read(pending);
  const opening = pending.view.openAuditDetail(pending.auditRow);
  await until(() => getCalls(pending).length === 1, 'pending detail');
  const refreshing = pending.view.refreshAuditPage();
  resolveDetail(detailFor(pending.auditRow));
  assert.equal(await opening, false);
  await refreshing;
  assert.equal(pending.view.auditDetail(), null);
  assert.equal(getCalls(pending).length, 1);
});

test('capability/session/scope loss invalidates pending detail without stale rendering', async t => {
  for (const kind of ['capability','session','scope']) {
    let resolveDetail;
    const f = fixture(t, {detailHandler:() => new Promise(resolve => { resolveDetail = resolve; })});
    await read(f);
    const opening = f.view.openAuditDetail(f.auditRow);
    await until(() => getCalls(f).length === 1, kind + ' pending');
    if (kind === 'capability') {
      f.state.capabilities.delete(KB_AUDIT_GET);
      f.view.syncSession(false);
    } else if (kind === 'session') {
      f.state.session = {id:'session-2'};
      f.view.syncSession(false);
    } else {
      f.node('settings-kb-scope').value = 'global';
      f.node('settings-kb-scope').onchange();
    }
    resolveDetail(detailFor(f.auditRow));
    assert.equal(await opening, false, kind);
    assert.equal(f.view.auditDetail(), null, kind);
    assert.equal(f.node('settings-kb-audit-detail').hidden, true, kind);
  }
});

test('source uses explicit 12000 clipping and does not expose export/download controls', () => {
  const source = readFileSync(new URL('../../static/views/kb.mjs', import.meta.url), 'utf8');
  assert.match(source, /clipped\(json\(auditDetail\.result\), 12000\)/);
  const detail = source.slice(source.indexOf('function renderAuditDetail'), source.indexOf('function renderAuditControls'));
  assert.doesNotMatch(detail, /export\.asset|approve|reject|scope_id value/);
});
