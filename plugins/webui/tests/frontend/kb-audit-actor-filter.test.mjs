import test from 'node:test';
import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
import {Node} from './fake-dom.mjs';
import {createState} from '../../static/state.mjs';
import {
  createKbView as createKbViewBase, KB_CAPABILITIES, KB_AUDIT_QUERY, KB_AUDIT_GET, KB_AUDIT_ACTOR_FILTER,
} from '../../static/views/kb.mjs';

// These KB suites exercise workspace operations; request that scope explicitly now that the UI defaults to global.
const createKbView = (state, options) => {
  const view = createKbViewBase(state, options);
  view.selectScope('workspace');
  return view;
};

const ROOT = '11111111-1111-4111-8111-111111111111';
const OTHER = '22222222-2222-4222-8222-222222222222';
const DIGEST = 'a'.repeat(64);
function uuid(index) { return '00000000-0000-4000-8000-' + String(index).padStart(12, '0'); }
function audit(index, overrides = {}) {
  return {id:uuid(10000 + index), operation_id:uuid(20000 + index), item_id:ROOT,
    action:'relation.create', actor:'operator', created_at:'2026-11-05T05:00:00Z', ...overrides};
}
function item() {
  return {id:ROOT, category_id:'cat-1', title:'Item', body:'body', process:'p', structure:'s',
    relation_summary:'r', status:'active', confidence:0.5, revision:2, tags:[], related_labels:[],
    created_at:'2026-11-05T00:00:00Z', updated_at:'2026-11-05T00:00:00Z', evidence:[], relations:[]};
}
function detailFor(row) {
  return {scope:'workspace', audit:row,
    result:{proposal_id:OTHER, target_item_id:ROOT, base_revision:1,
      candidate_digest:'b'.repeat(64), status:'pending_review'},
    digest:DIGEST, integrity:'verified',
    digest_coverage:['action','scope_id','item_id','actor','result','scope']};
}
function fixture(t, {list = true, get = true, actorFilter = true, rows = null,
  listHandler = null, detailHandler = null} = {}) {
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
  if (actorFilter) state.capabilities.add(KB_AUDIT_ACTOR_FILTER);
  const itemValue = item();
  const allRows = (rows ?? Array.from({length:25}, (_, index) => audit(index, {
    action:index === 24 ? 'proposal.create' : 'relation.create', actor:index === 24 ? 'reviewer' : 'operator'})))
    .slice().sort((a, b) => a.created_at === b.created_at
      ? (a.id.toLowerCase() > b.id.toLowerCase() ? -1 : 1)
      : (a.created_at > b.created_at ? -1 : 1));
  const calls = [];
  const rpc = {async call(method, params) {
    calls.push({method, params});
    if (method === 'grant.list') return {grants:[]};
    if (method === 'kb.observe.summary') return {scope:params.scope, schema_version:16,
      limits:{}, usage:{used_bytes:1,limit_bytes:100,percent:1,warning:false,full:false},
      counts:{categories:1,tags:0,items:1,active_items:1,draft_items:0,evidence:0,relations:0,revisions:0},
      warnings:[], capabilities:[...state.capabilities]};
    if (method === 'kb.category.list') return {scope:params.scope,tags:[],
      categories:[{id:'cat-1',parent_id:null,name:'Cat',depth:1,revision:1}]};
    if (method === 'kb.tag.list') return {scope:params.scope,tags:[]};
    if (method === 'kb.item.list') return {scope:params.scope,total:1,offset:0,limit:50,items:[itemValue]};
    if (method === KB_AUDIT_QUERY) {
      if (listHandler) return listHandler(params, allRows);
      const filtered = allRows.filter(row => (!params.item_id || row.item_id === params.item_id)
        && (!params.action || row.action === params.action)
        && (!params.actor || row.actor === params.actor));
      return {scope:params.scope,total:filtered.length,offset:params.offset,limit:params.limit,
        audits:filtered.slice(params.offset, params.offset + params.limit)};
    }
    if (method === KB_AUDIT_GET) {
      const target = allRows.find(row => row.id === params.id) || allRows[0];
      return detailHandler ? detailHandler(params, target) : detailFor(target);
    }
    throw new Error('unexpected RPC ' + method);
  }};
  const view = createKbView(state, {rpc, onStatus:() => {}});
  return {state, view, calls, node, rows:allRows};
}
async function until(predicate, label = 'condition') {
  for (let i = 0; i < 120; i++) {
    if (predicate()) return;
    await new Promise(resolve => setTimeout(resolve, 0));
  }
  assert.fail('timed out: ' + label);
}
function listCalls(f) { return f.calls.filter(call => call.method === KB_AUDIT_QUERY); }
function getCalls(f) { return f.calls.filter(call => call.method === KB_AUDIT_GET); }
function actorField(f) { return f.node('settings-kb-audit-actor-field'); }
function actorInput(f) { return f.node('settings-kb-audit-actor'); }
function rowNodes(f) { return f.node('settings-kb-audits').children.filter(node => node.getAttribute('data-audit-id')); }
function setActor(f, value, {event = true} = {}) {
  actorInput(f).value = value;
  if (event) actorInput(f).oninput?.();
}
async function read(f) {
  const before = listCalls(f).length;
  f.node('settings-kb-audit-read').onclick();
  await until(() => listCalls(f).length === before + 1, 'audit list');
  await until(() => !f.view.auditState().busy && f.node('settings-kb-audit-details').getAttribute('data-audit-mode') !== 'loading', 'audit settle');
}

test('actor filter is list+filter only and does not infer list/detail', async t => {
  const full = fixture(t);
  assert.equal(await full.view.load(), true);
  assert.equal(actorField(full).hidden, false);

  const listOnly = fixture(t, {actorFilter:false});
  assert.equal(await listOnly.view.load(), true);
  assert.equal(actorField(listOnly).hidden, true);
  setActor(listOnly, 'operator');
  await read(listOnly);
  assert.deepEqual(listCalls(listOnly)[0].params, {scope:'workspace',offset:0,limit:20});
  assert.equal(Object.hasOwn(listCalls(listOnly)[0].params, 'actor'), false);

  const filterOnly = fixture(t, {list:false, get:true});
  assert.equal(await filterOnly.view.load(), true);
  assert.equal(filterOnly.node('settings-kb-audit-details').hidden, true);
  assert.equal(actorField(filterOnly).hidden, true);
  filterOnly.node('settings-kb-audit-read').onclick();
  assert.equal(listCalls(filterOnly).length, 0);

  const neither = fixture(t, {list:false, get:false, actorFilter:false});
  assert.equal(await neither.view.load(), true);
  assert.equal(neither.node('settings-kb-audit-details').hidden, true);
  neither.node('settings-kb-audit-read').onclick();
  assert.equal(listCalls(neither).length + getCalls(neither).length, 0);

  const detailWithFilter = fixture(t, {actorFilter:true});
  assert.equal(await detailWithFilter.view.load(), true);
  assert.equal(await detailWithFilter.view.openAuditDetail(detailWithFilter.rows.find(row => row.action === 'proposal.create')), true);
  assert.equal(getCalls(detailWithFilter).length, 1);
  const detailNoFilter = fixture(t, {actorFilter:false});
  assert.equal(await detailNoFilter.view.load(), true);
  assert.equal(await detailNoFilter.view.openAuditDetail(detailNoFilter.rows.find(row => row.action === 'proposal.create')), true);
  assert.equal(getCalls(detailNoFilter).length, 1);
});

test('actor exact request preserves raw whitespace, percent and Unicode with no automatic query', async t => {
  const f = fixture(t);
  assert.equal(await f.view.load(), true);
  setActor(f, ' Operator ');
  assert.equal(listCalls(f).length, 0, 'input change must not query');
  await read(f);
  assert.equal(listCalls(f)[0].params.actor, ' Operator ');
  assert.equal(f.node('settings-kb-audit-details').getAttribute('data-audit-filter-actor'), ' Operator ');
  assert.match(f.node('settings-kb-audit-summary').textContent, /actor= Operator /);
  assert.match(f.node('settings-kb-audit-summary').textContent, /精确相等、区分大小写、不 trim/);

  setActor(f, '');
  await read(f);
  assert.equal(Object.hasOwn(listCalls(f)[1].params, 'actor'), false);
  assert.equal(f.node('settings-kb-audit-details').getAttribute('data-audit-filter-actor'), '');

  setActor(f, '50%_*? 模拟');
  await read(f);
  assert.equal(listCalls(f)[2].params.actor, '50%_*? 模拟');
  assert.equal(rowNodes(f).length, 0);
});

test('actor validation is scalar/UTF-8 bounded, rejects without RPC and does not echo', async t => {
  const f = fixture(t);
  assert.equal(await f.view.load(), true);
  const tooMany = 'x'.repeat(129);
  setActor(f, tooMany);
  f.node('settings-kb-audit-read').onclick();
  assert.equal(listCalls(f).length, 0);
  assert.match(f.node('settings-kb-audit-status').textContent, /最多 128 个 Unicode scalar/);
  assert.equal(f.node('settings-kb-audit-status').textContent.includes(tooMany), false);

  const emoji128 = '😀'.repeat(128);
  setActor(f, emoji128);
  await read(f);
  assert.equal(listCalls(f)[0].params.actor, emoji128);
  const emoji129 = '😀'.repeat(129);
  setActor(f, emoji129);
  f.node('settings-kb-audit-read').onclick();
  assert.equal(listCalls(f).length, 1);
  assert.match(f.node('settings-kb-audit-status').textContent, /最多 128 个 Unicode scalar/);
});

test('actor changes clear page/detail, and refresh/next/prev freeze the same actor', async t => {
  const f = fixture(t);
  assert.equal(await f.view.load(), true);
  setActor(f, 'operator');
  await read(f);
  assert.equal(rowNodes(f).length, 20);
  assert.equal(await f.view.openAuditDetail(f.rows.find(row => row.action === 'proposal.create')), true);
  f.node('settings-kb-audit-next').onclick();
  await until(() => listCalls(f).length === 2, 'next actor page');
  await until(() => !f.view.auditState().busy, 'next settle');
  assert.deepEqual(listCalls(f)[1].params, {scope:'workspace',offset:20,limit:20,actor:'operator'});
  f.node('settings-kb-audit-prev').onclick();
  await until(() => listCalls(f).length === 3, 'prev actor page');
  await until(() => !f.view.auditState().busy, 'prev settle');
  assert.equal(listCalls(f)[2].params.actor, 'operator');
  assert.equal(listCalls(f)[2].params.offset, 0);
  f.node('settings-kb-audit-refresh').onclick();
  await until(() => listCalls(f).length === 4, 'refresh actor page');
  await until(() => !f.view.auditState().busy, 'refresh settle');
  assert.equal(listCalls(f)[3].params.actor, 'operator');

  f.node('settings-kb-audit-detail').hidden = false;
  setActor(f, 'new actor');
  assert.equal(f.view.auditState().page, null);
  assert.equal(f.view.auditState().attempt, null);
  assert.equal(f.view.auditDetail(), null);
  assert.equal(listCalls(f).length, 4, 'actor edit must not query');
  await read(f);
  assert.equal(listCalls(f)[4].params.offset, 0);
  assert.equal(listCalls(f)[4].params.actor, 'new actor');
});


function deferred() {
  let resolve;
  const promise = new Promise(done => { resolve = done; });
  return {promise, resolve};
}
function responseFor(params, allRows) {
  const filtered = allRows.filter(row => (!params.item_id || row.item_id === params.item_id)
    && (!params.action || row.action === params.action)
    && (!params.actor || row.actor === params.actor));
  return {scope:params.scope,total:filtered.length,offset:params.offset,limit:params.limit,
    audits:filtered.slice(params.offset, params.offset + params.limit)};
}
test('late actor response after a new actor request is discarded', async t => {
  const first = deferred(), second = deferred();
  const f = fixture(t, {listHandler:(params, rows) => {
    if (params.actor === 'operator') return first.promise;
    if (params.actor === 'reviewer') return second.promise;
    return responseFor(params, rows);
  }});
  assert.equal(await f.view.load(), true);
  setActor(f, 'operator');
  f.node('settings-kb-audit-read').onclick();
  await until(() => listCalls(f).length === 1, 'first pending request');
  assert.equal(f.view.auditState().busy, true);

  setActor(f, 'reviewer');
  assert.equal(f.view.auditState().busy, false, 'actor change invalidates in-flight state');
  assert.equal(f.view.auditState().page, null);
  assert.equal(f.view.auditState().attempt, null);
  f.node('settings-kb-audit-read').onclick();
  await until(() => listCalls(f).length === 2, 'second actor request');
  const secondParams = listCalls(f)[1].params;
  second.resolve(responseFor(secondParams, f.rows));
  await until(() => f.view.auditState().page?.actor === 'reviewer', 'second response accepted');
  const secondPage = f.view.auditState().page;
  assert.equal(secondPage.actor, 'reviewer');
  assert.equal(rowNodes(f).every(row => row.getAttribute('data-audit-actor') === 'reviewer'), true);

  first.resolve(responseFor(listCalls(f)[0].params, f.rows));
  await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(f.view.auditState().page.actor, 'reviewer', 'late operator response must not replace reviewer page');
  assert.equal(f.view.auditState().page.total, secondPage.total);
  assert.equal(rowNodes(f).every(row => row.getAttribute('data-audit-actor') === 'reviewer'), true);
  assert.equal(listCalls(f).length, 2, 'late response must not trigger retry');
});

test('strict page fails closed when a row actor differs from the exact request', async t => {
  const f = fixture(t, {listHandler:(params, rows) => ({scope:params.scope,total:1,offset:params.offset,
    limit:params.limit,audits:[{...rows[0],actor:'not-the-requested-actor'}]})});
  assert.equal(await f.view.load(), true);
  setActor(f, 'operator');
  await read(f);
  assert.equal(f.view.auditState().page, null);
  assert.equal(rowNodes(f).length, 0);
  assert.match(f.node('settings-kb-audit-status').textContent, /未通过 strict 校验/);
});

test('actor-filter capability loss clears page, attempt, detail and actor input', async t => {
  const f = fixture(t);
  assert.equal(await f.view.load(), true);
  setActor(f, 'operator');
  await read(f);
  assert.equal(await f.view.openAuditDetail(f.rows.find(row => row.action === 'proposal.create')), true);
  const before = listCalls(f).length;
  f.state.capabilities.delete(KB_AUDIT_ACTOR_FILTER);
  f.view.syncSession(false);
  assert.equal(f.view.auditState().page, null);
  assert.equal(f.view.auditState().attempt, null);
  assert.equal(f.view.auditDetail(), null);
  assert.equal(actorInput(f).value, '');
  assert.equal(actorField(f).hidden, true);
  assert.equal(listCalls(f).length, before, 'capability loss must not issue audit RPC');
});

test('actor-filter loss invalidates an unfiltered page once and preserves later list-only reads', async t => {
  const f = fixture(t);
  assert.equal(await f.view.load(), true);
  await read(f);
  assert.equal(f.view.auditState().page.actor, null);
  assert.equal(f.view.auditState().attempt.actor, null);
  const before = listCalls(f).length;
  f.state.capabilities.delete(KB_AUDIT_ACTOR_FILTER);
  f.view.render();
  assert.equal(f.view.auditState().page, null);
  assert.equal(f.view.auditState().attempt, null);
  assert.equal(f.view.auditDetail(), null);
  assert.equal(actorInput(f).value, '');
  assert.match(f.view.auditState().status, /actor 过滤能力已不可用/);
  assert.equal(listCalls(f).length + getCalls(f).length, before);

  await read(f);
  assert.equal(listCalls(f).length, before + 1);
  assert.equal(Object.hasOwn(listCalls(f).at(-1).params, 'actor'), false);
  assert.equal(f.view.auditState().page.actor, null);
  assert.equal(actorField(f).hidden, true);
});

test('actor-filter loss invalidates detail opened without an actor filter', async t => {
  const f = fixture(t);
  assert.equal(await f.view.load(), true);
  const action = f.node('settings-kb-audit-action');
  action.value = 'proposal.create';
  action.onchange();
  await read(f);
  assert.equal(f.view.auditState().page.actor, null);
  assert.equal(rowNodes(f).length, 1);
  const row = f.rows.find(candidate => candidate.id === rowNodes(f)[0].getAttribute('data-audit-id'));
  assert.equal(await f.view.openAuditDetail(row), true);
  assert.equal(f.view.auditDetail().row.action, 'proposal.create');
  const beforeLists = listCalls(f).length, beforeGets = getCalls(f).length;
  f.state.capabilities.delete(KB_AUDIT_ACTOR_FILTER);
  f.view.render();
  assert.equal(f.view.auditState().page, null);
  assert.equal(f.view.auditState().attempt, null);
  assert.equal(f.view.auditDetail(), null);
  assert.equal(actorInput(f).value, '');
  assert.match(f.view.auditState().status, /actor 过滤能力已不可用/);
  assert.equal(listCalls(f).length, beforeLists);
  assert.equal(getCalls(f).length, beforeGets);
});

test('direct render re-arms actor capability loss after restore and a new detail page', async t => {
  const f = fixture(t);
  assert.equal(await f.view.load(), true);
  f.state.capabilities.delete(KB_AUDIT_ACTOR_FILTER);
  f.view.render();
  assert.equal(f.view.auditState().page, null);

  f.state.capabilities.add(KB_AUDIT_ACTOR_FILTER);
  f.view.render();
  assert.equal(actorField(f).hidden, false);
  assert.match(f.view.auditState().status, /actor 过滤能力已恢复/);
  assert.equal(f.view.auditState().status.includes('已不可用'), false);
  assert.match(f.node('settings-kb-audit-summary').textContent, /actor 过滤能力已恢复/);
  assert.equal(f.node('settings-kb-audit-summary').textContent.includes('没有保留失效页面'), false);
  assert.equal(listCalls(f).length + getCalls(f).length, 0, 'restore alone must not query');
  setActor(f, 'operator');
  await read(f);
  assert.equal(f.view.auditState().page.actor, 'operator');
  const row = f.rows.find(candidate => candidate.action === 'proposal.create');
  assert.equal(await f.view.openAuditDetail(row), true);
  const beforeLists = listCalls(f).length, beforeGets = getCalls(f).length;

  f.state.capabilities.delete(KB_AUDIT_ACTOR_FILTER);
  f.view.render();
  assert.equal(f.view.auditState().page, null);
  assert.equal(f.view.auditState().attempt, null);
  assert.equal(f.view.auditDetail(), null);
  assert.equal(actorInput(f).value, '');
  assert.match(f.view.auditState().status, /actor 过滤能力已不可用/);
  assert.equal(listCalls(f).length, beforeLists);
  assert.equal(getCalls(f).length, beforeGets);
});

test('scope/session changes clear actor state and do not auto-query', async t => {
  const f = fixture(t);
  assert.equal(await f.view.load(), true);
  setActor(f, 'operator');
  await read(f);
  const before = listCalls(f).length;
  f.state.session = {id:'session-2'};
  f.view.syncSession(false);
  assert.equal(f.view.auditState().page, null);
  assert.equal(f.view.auditState().attempt, null);
  assert.equal(actorInput(f).value, '');
  assert.equal(listCalls(f).length, before);
});


test('actor input and summary remain safe text and do not inject HTML', async t => {
  const f = fixture(t);
  assert.equal(await f.view.load(), true);
  const actor = '<img src=x onerror=alert(1)>';
  setActor(f, actor);
  await read(f);
  assert.equal(listCalls(f)[0].params.actor, actor);
  const summary = f.node('settings-kb-audit-summary');
  assert.match(summary.textContent, /actor=<img src=x onerror=alert\(1\)>/);
  assert.equal(summary.children.length, 0, 'summary is textContent only');
  assert.equal(f.node('settings-kb-audit-details').getAttribute('data-audit-filter-actor'), actor);
  assert.equal(f.node('settings-kb-audits').textContent.includes('<img'), false);
});

test('actor summary/rows are safe text, input is bounded, and 438 layout copy remains', () => {
  const html = readFileSync(new URL('../../static/index.html', import.meta.url), 'utf8');
  assert.match(html, /id="settings-kb-audit-actor"[^>]*maxlength="256"/);
  assert.match(html, /原始值不去除首尾空白；空=未设置；最多 128 个 Unicode 标量值 \/ 512 UTF-8 字节/);
  assert.match(html, /actor 过滤仅在独立 kb\.audit\.actor_filter 声明且 kb\.audit\.list 可用时显示/);
});
