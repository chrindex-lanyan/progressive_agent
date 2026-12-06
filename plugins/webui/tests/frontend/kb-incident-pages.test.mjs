import test from 'node:test';
import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
import {Node,descendants} from './fake-dom.mjs';
import {createState} from '../../static/state.mjs';
import {createKbView as createKbViewBase,KB_CAPABILITIES,KB_INCIDENT_QUERY,KB_RELATION_QUERY,INCIDENT_MAX_OFFSET,incidentNextBoundary} from '../../static/views/kb.mjs';

// These KB suites exercise workspace operations; request that scope explicitly now that the UI defaults to global.
const createKbView = (state, options) => {
  const view = createKbViewBase(state, options);
  view.selectScope('workspace');
  return view;
};

const ROOT = '11111111-1111-4111-8111-111111111111';
const A = '22222222-2222-4222-8222-222222222222';
const B = '33333333-3333-4333-8333-333333333333';
const C = '44444444-4444-4444-8444-444444444444';
function uuid(index) { return '00000000-0000-4000-8000-' + String(index).padStart(12, '0'); }
function relation(index, from = ROOT, to = uuid(1000 + index), overrides = {}) {
  return {id:uuid(index), from_item_id:from, to_item_id:to, relation_type:'causal',
    direction:'forward', process_note:'process ' + index, structure_note:'structure ' + index,
    confidence:0.5, evidence_ids:[], created_at:'2026-11-04T00:00:00Z',
    updated_at:'2026-11-04T00:00:00Z', ...overrides};
}
function makeItem(id, relations, overrides = {}) {
  return {id, category_id:'cat-1', title:'Item ' + id.slice(0, 8), body:'body',
    process:'p', structure:'s', relation_summary:'r', status:'active', confidence:0.5,
    revision:1, tags:[], related_labels:[], created_at:'2026-11-04T00:00:00Z',
    updated_at:'2026-11-04T00:00:00Z', evidence:[], relations, ...overrides};
}
function summaryOf(item) {
  return {id:item.id, category_id:item.category_id, title:item.title, status:item.status,
    confidence:item.confidence, revision:item.revision, tags:[], related_labels:[],
    created_at:item.created_at, updated_at:item.updated_at};
}
function pageFor(params, relations, total = relations.length) {
  return {scope:params.scope, item_id:params.item_id, offset:params.offset,
    limit:params.limit, total, relations};
}
function fixture(t, {items, capability = true, queryCapability = false, pageHandler, deleteHandler, grantHandler} = {}) {
  const nodes = new Map();
  const node = id => {
    if (!nodes.has(id)) {
      const created = new Node('div');
      Object.assign(created, {value:'', disabled:false, hidden:false, checked:false,
        open:false, maxLength:0});
      nodes.set(id, created);
    }
    return nodes.get(id);
  };
  const originalDocument = Object.getOwnPropertyDescriptor(globalThis, 'document');
  Object.defineProperty(globalThis, 'document', {configurable:true, value:{
    createElement: tag => new Node(tag), createElementNS: (_namespace, tag) => new Node(tag),
    createTextNode: value => new Node('#text', String(value)),
    getElementById: id => node(id), activeElement: null,
  }});
  t.after(() => {
    if (originalDocument) Object.defineProperty(globalThis, 'document', originalDocument);
    else delete globalThis.document;
  });
  const state = createState();
  state.authenticated = true;
  state.session = {id:'session-1'};
  state.capabilities = new Set(KB_CAPABILITIES);
  if (capability) state.capabilities.add(KB_INCIDENT_QUERY);
  if (queryCapability) state.capabilities.add(KB_RELATION_QUERY);
  const calls = [], statuses = [];
  const itemList = items ?? [makeItem(ROOT, [])];
  const rpc = {async call(method, params) {
    calls.push({method, params});
    if (method === 'grant.list') return grantHandler ? grantHandler() : {grants:[]};
    if (method === 'kb.observe.summary') return {scope:params.scope, schema_version:6,
      limits:{}, usage:{used_bytes:1,limit_bytes:100,percent:1,warning:false,full:false},
      counts:{categories:1,tags:0,items:itemList.length,active_items:itemList.length,draft_items:0,
        evidence:0,relations:itemList.reduce((sum, item) => sum + item.relations.length, 0),revisions:0},
      warnings:[], capabilities:[...state.capabilities]};
    if (method === 'kb.category.list') return {scope:params.scope,
      categories:[{id:'cat-1',parent_id:null,name:'Cat',depth:1,revision:1}]};
    if (method === 'kb.tag.list') return {scope:params.scope,tags:[]};
    if (method === 'kb.item.list') return {scope:params.scope,total:itemList.length,offset:0,
      limit:50,items:itemList.map(summaryOf)};
    if (method === 'kb.item.get') {
      const item = itemList.find(value => value.id === params.id);
      if (!item) throw new Error('missing item');
      return {scope:params.scope,item};
    }
    if (method === KB_INCIDENT_QUERY || method === KB_RELATION_QUERY) {
      if (!pageHandler) throw new Error('missing page handler');
      return pageHandler(params);
    }
    if (method === 'kb.relation.delete') {
      if (deleteHandler) return deleteHandler(params);
      const item = itemList.find(value => value.relations.some(rel => rel.id === params.relation_id));
      if (item) item.relations = item.relations.filter(rel => rel.id !== params.relation_id);
      return {scope:params.scope,deleted:true,relation_id:params.relation_id};
    }
    if (method === 'kb.relation.list') throw new Error('paged incidents must not call kb.relation.list');
    throw new Error('unexpected RPC ' + method);
  }};
  const view = createKbView(state, {rpc, onStatus:(message, kind) => statuses.push({message, kind})});
  return {state, calls, statuses, node, view, items:itemList};
}
async function ready(f, id = ROOT) {
  assert.equal(await f.view.load(), true);
  assert.equal(await f.view.selectItem(id), true);
}
async function waitFor(predicate, turns = 120) {
  for (let index = 0; index < turns; index++) {
    if (predicate()) return true;
    await new Promise(resolve => setTimeout(resolve, 0));
  }
  return false;
}

function setConfirmSpy(t) {
  let calls = 0;
  const original = globalThis.confirm;
  globalThis.confirm = () => { calls++; return true; };
  t.after(() => { if (original === undefined) delete globalThis.confirm; else globalThis.confirm = original; });
  return () => calls;
}

function setConfirm(t, value = true) {
  const original = globalThis.confirm;
  globalThis.confirm = () => value;
  t.after(() => { if (original === undefined) delete globalThis.confirm; else globalThis.confirm = original; });
}
function rows(f) { return f.node('settings-kb-relations').children; }
function pagedRows(f) {
  return rows(f).filter(row => row.getAttribute('data-relation-id'));
}
function incident(f) { return f.node('settings-kb-incidents'); }
function summary(f) { return f.node('settings-kb-incident-summary').textContent; }
function pager(f) { return f.node('settings-kb-incident-pager'); }
function pageInfo(f) { return f.node('settings-kb-incident-page-info').textContent; }
function pageCalls(f) { return f.calls.filter(call => call.method === KB_INCIDENT_QUERY); }

test('old Core keeps the selected.relations snapshot, hides pager controls and makes zero new RPC', async t => {
  const snapshot = [makeRelation(1, ROOT, A), makeRelation(2, B, ROOT, 'forward', 'dependency')];
  function makeRelation(index, from, to, direction = 'forward', type = 'causal') {
    return relation(index, from, to, {direction, relation_type:type});
  }
  const f = fixture(t, {items:[makeItem(ROOT, snapshot)], capability:false});
  await ready(f);
  assert.equal(pager(f).hidden, true);
  assert.equal(pageCalls(f).length, 0);
  assert.equal(incident(f).getAttribute('data-incident-mode'), 'snapshot');
  assert.equal(incident(f).getAttribute('data-incident-source'), 'kb.item.get');
  assert.equal(incident(f).getAttribute('data-incident-returned'), '2');
  assert.equal(rows(f).length, 2);
});

test('capability shows snapshot plus explicit read; clicking read sends exactly scope/item/offset/limit and switches to paged', async t => {
  const snapshot = [relation(1, ROOT, A), relation(2, B, ROOT, {direction:'reverse'})];
  const pageRelations = [relation(10, ROOT, A), relation(11, B, ROOT, {direction:'reverse'})];
  const f = fixture(t, {items:[makeItem(ROOT, snapshot)],
    pageHandler: params => pageFor(params, pageRelations, pageRelations.length)});
  await ready(f);
  assert.equal(pager(f).hidden, false);
  assert.equal(f.node('settings-kb-incident-read').disabled, false);
  assert.equal(pageCalls(f).length, 0, 'selection must not auto-query');
  assert.equal(incident(f).getAttribute('data-incident-mode'), 'snapshot');
  f.node('settings-kb-incident-read').onclick();
  assert.equal(await waitFor(() => pageCalls(f).length === 1 && pagedRows(f).length === 2), true);
  const call = pageCalls(f)[0];
  assert.deepEqual(Object.keys(call.params).sort(), ['item_id','limit','offset','scope']);
  assert.equal(call.params.scope, 'workspace');
  assert.equal(call.params.item_id, ROOT);
  assert.equal(call.params.offset, 0);
  assert.equal(call.params.limit, 50);
  assert.equal(f.node('settings-kb-incident-read').disabled, true);
  assert.equal(f.node('settings-kb-incident-refresh').disabled, false);
  assert.equal(f.node('settings-kb-incident-return').disabled, false);
  assert.equal(incident(f).getAttribute('data-incident-mode'), 'paged');
  assert.equal(incident(f).getAttribute('data-incident-source'), KB_INCIDENT_QUERY);
  assert.equal(incident(f).getAttribute('data-incident-returned'), '2');
  assert.equal(incident(f).getAttribute('data-incident-total'), '2');
  assert.equal(incident(f).getAttribute('data-incident-offset'), '0');
  assert.equal(incident(f).getAttribute('data-incident-limit'), '50');
  assert.equal(incident(f).getAttribute('data-incident-complete'), 'paged');
  assert.match(pageInfo(f), /第 1–2 \/ 共 2 条/);
  assert.match(summary(f), /分页来源 kb.relation.incidents/);
  assert.match(summary(f), /当前页返回 2 条 · 共 2 条/);
  assert.equal(f.calls.some(call => call.method === 'kb.relation.list'), false);
  const beforeReturn = pageCalls(f).length;
  f.node('settings-kb-incident-return').onclick();
  assert.equal(pageCalls(f).length, beforeReturn, 'returning to snapshot must not read the pager again');
  assert.equal(incident(f).getAttribute('data-incident-mode'), 'snapshot');
  assert.equal(incident(f).getAttribute('data-incident-source'), 'kb.item.get');
  assert.equal(incident(f).getAttribute('data-incident-returned'), '2');
  assert.equal(rows(f).length, 2);
  assert.equal(f.node('settings-kb-incident-read').disabled, false);
  assert.equal(f.node('settings-kb-incident-refresh').disabled, true);
  assert.match(pageInfo(f), /快照/);
});


test('snapshot page-size change updates the next read without an automatic RPC', async t => {
  const f = fixture(t, {items:[makeItem(ROOT, [relation(1, ROOT, A)])],
    pageHandler: params => pageFor(params, [relation(2, ROOT, B)], 1)});
  await ready(f);
  f.node('settings-kb-incident-page-size').value = '20';
  f.node('settings-kb-incident-page-size').onchange();
  await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(pageCalls(f).length, 0);
  assert.equal(incident(f).getAttribute('data-incident-mode'), 'snapshot');
  f.node('settings-kb-incident-read').onclick();
  assert.equal(await waitFor(() => pageCalls(f).length === 1), true);
  assert.equal(pageCalls(f)[0].params.limit, 20);
  assert.equal(pageCalls(f)[0].params.offset, 0);
});

test('pagination exposes explicit total, page boundaries, page size and refresh without auto jumps', async t => {
  const all = Array.from({length:55}, (_, index) => relation(1000 + index, ROOT, uuid(2000 + index)));
  const f = fixture(t, {items:[makeItem(ROOT, all)],
    pageHandler: params => pageFor(params, all.slice(params.offset, params.offset + params.limit), all.length)});
  await ready(f);
  f.node('settings-kb-incident-read').onclick();
  assert.equal(await waitFor(() => pageCalls(f).length === 1 && pagedRows(f).length === 50), true);
  assert.match(pageInfo(f), /1–50/);
  assert.match(pageInfo(f), /共 55 条/);
  assert.match(pageInfo(f), /第 1\/2 页/);
  assert.equal(f.node('settings-kb-incident-prev').disabled, true);
  assert.equal(f.node('settings-kb-incident-next').disabled, false);
  f.node('settings-kb-incident-next').onclick();
  assert.equal(await waitFor(() => pageCalls(f).length === 2 && pagedRows(f).length === 5), true);
  assert.equal(pageCalls(f)[1].params.offset, 50);
  assert.match(pageInfo(f), /51–55/);
  assert.equal(f.node('settings-kb-incident-next').disabled, true);
  assert.equal(f.node('settings-kb-incident-prev').disabled, false);
  f.node('settings-kb-incident-prev').onclick();
  assert.equal(await waitFor(() => pageCalls(f).length === 3 && pageCalls(f)[2].params.offset === 0), true);
  f.node('settings-kb-incident-page-size').value = '20';
  f.node('settings-kb-incident-page-size').onchange();
  assert.equal(await waitFor(() => pageCalls(f).length === 4 && pageCalls(f)[3].params.limit === 20), true);
  assert.equal(pageCalls(f)[3].params.offset, 0);
  assert.match(pageInfo(f), /1–20/);
  const callsBeforeRefresh = pageCalls(f).length;
  f.node('settings-kb-incident-refresh').onclick();
  assert.equal(await waitFor(() => pageCalls(f).length === callsBeforeRefresh + 1), true);
  assert.equal(pageCalls(f).at(-1).params.offset, 0);
  assert.equal(pageCalls(f).at(-1).params.limit, 20);
});

test('empty, out-of-range and empty-page states are explicit and never auto-jump', async t => {
  const empty = fixture(t, {items:[makeItem(ROOT, [])],
    pageHandler: params => pageFor(params, [], 0)});
  await ready(empty);
  empty.node('settings-kb-incident-read').onclick();
  assert.equal(await waitFor(() => pageCalls(empty).length === 1 && incident(empty).getAttribute('data-incident-complete') === 'paged'), true);
  assert.match(summary(empty), /共 0 条/);
  assert.match(pageInfo(empty), /共 0 条/);
  assert.equal(pagedRows(empty).length, 0);

  const out = fixture(t, {items:[makeItem(ROOT, [])],
    pageHandler: params => params.offset === 0
      ? pageFor(params, Array.from({length:20}, (_, index) => relation(100 + index, ROOT, uuid(300 + index))), 25)
      : pageFor(params, [], 18)});
  await ready(out);
  out.node('settings-kb-incident-page-size').value = '20';
  out.node('settings-kb-incident-page-size').onchange();
  out.node('settings-kb-incident-read').onclick();
  assert.equal(await waitFor(() => pageCalls(out).length === 1 && pagedRows(out).length === 20), true);
  assert.equal(out.node('settings-kb-incident-next').disabled, false);
  out.node('settings-kb-incident-next').onclick();
  assert.equal(await waitFor(() => pageCalls(out).length === 2), true);
  assert.equal(pageCalls(out)[1].params.offset, 20);
  assert.equal(pagedRows(out).length, 0);
  assert.match(out.node('settings-kb-incident-warning').textContent, /超出/);
  assert.match(pageInfo(out), /offset 20.*total 18/);
  assert.equal(out.node('settings-kb-incident-next').disabled, true);
  assert.equal(out.node('settings-kb-incident-prev').disabled, false);
  assert.equal(pageCalls(out).length, 2, 'out-of-range page must not auto jump');

});



test('offset 1e6 boundary is explicit and only blocks a next page when more rows exist', async t => {
  assert.equal(INCIDENT_MAX_OFFSET, 1000000);
  const boundary = incidentNextBoundary({offset:INCIDENT_MAX_OFFSET, limit:50,
    total:INCIDENT_MAX_OFFSET + 100});
  assert.match(boundary, /1000050/);
  assert.match(boundary, /1000000/);
  assert.match(boundary, /没有自动跳页/);
  assert.equal(incidentNextBoundary({offset:INCIDENT_MAX_OFFSET - 50, limit:50,
    total:INCIDENT_MAX_OFFSET + 100}), '');
  assert.equal(incidentNextBoundary({offset:INCIDENT_MAX_OFFSET, limit:50,
    total:INCIDENT_MAX_OFFSET + 50}), '');
  assert.equal(incidentNextBoundary({offset:0, limit:50, total:100}), '');
});


// 1,000,000-offset coverage is controller/DOM only; >200-row pagination remains Rust-only and no 10k-page browser run is claimed.
test('real controller loads offset 1,000,000 and refuses next at the DOM boundary', async t => {
  const rows = Array.from({length:50}, (_, index) => relation(9000 + index, ROOT, uuid(9500 + index)));
  const total = 1000100;
  const f = fixture(t, {items:[makeItem(ROOT, [relation(1, ROOT, A)])],
    pageHandler: params => pageFor(params, rows, total)});
  await ready(f);
  const itemGets = f.calls.filter(call => call.method === 'kb.item.get').length;
  const relationLists = f.calls.filter(call => call.method === 'kb.relation.list').length;
  assert.equal(await f.view.loadIncidentPage({offset:1000000, limit:50}), true);
  assert.equal(pageCalls(f).length, 1);
  assert.equal(pageCalls(f)[0].params.offset, 1000000);
  assert.equal(pageCalls(f)[0].params.limit, 50);
  assert.equal(incident(f).getAttribute('data-incident-mode'), 'paged');
  assert.equal(incident(f).getAttribute('data-incident-offset'), '1000000');
  assert.equal(incident(f).getAttribute('data-incident-limit'), '50');
  assert.equal(incident(f).getAttribute('data-incident-total'), '1000100');
  assert.equal(pagedRows(f).length, 50);
  assert.equal(f.node('settings-kb-incident-next').disabled, true);
  assert.match(pageInfo(f), /1000001–1000050/);
  assert.match(pageInfo(f), /1000050 超过 1000000 分页上限/);
  const callsBeforeNext = pageCalls(f).length;
  assert.equal(f.view.incidentPageNext(), false);
  assert.equal(pageCalls(f).length, callsBeforeNext);
  assert.equal(f.node('settings-kb-incident-next').disabled, true);
  assert.match(f.node('settings-kb-incident-page-status').textContent, /1000050 超过 1000000 分页上限/);
  assert.equal(f.calls.filter(call => call.method === 'kb.item.get').length, itemGets);
  assert.equal(f.calls.filter(call => call.method === 'kb.relation.list').length, relationLists);
});

test('strict pager rejects short pages and created_at/id order violations while accepting a legal full page', async t => {
  const malformed = [
    ['short final page', params => pageFor(params, [relation(1, ROOT, A), relation(2, ROOT, B)], 3)],
    ['short non-final page', params => pageFor(params,
      Array.from({length:49}, (_, index) => relation(100 + index, ROOT, uuid(600 + index))), 100)],
    ['created_at descending', params => pageFor(params, [
      relation(2, ROOT, A, {created_at:'2026-11-04T00:00:02Z'}),
      relation(1, ROOT, B, {created_at:'2026-11-04T00:00:01Z'}),
    ], 2)],
    ['id descending at equal created_at', params => pageFor(params, [
      relation(2, ROOT, A), relation(1, ROOT, B),
    ], 2)],
    ['created_at not a string', params => pageFor(params,
      [relation(1, ROOT, A, {created_at:null})], 1)],
  ];
  for (const [label, handler] of malformed) {
    const f = fixture(t, {items:[makeItem(ROOT, [relation(9, ROOT, C)])], pageHandler:handler});
    await ready(f);
    f.node('settings-kb-incident-read').onclick();
    assert.equal(await waitFor(() => f.node('settings-kb-incident-page-status').textContent.includes('校验')), true, label);
    assert.equal(pagedRows(f).length, 0, label);
    assert.equal(incident(f).getAttribute('data-incident-complete'), 'degraded', label);
  }

  const full = Array.from({length:50}, (_, index) => relation(700 + index, ROOT, uuid(800 + index)));
  const valid = fixture(t, {items:[makeItem(ROOT, [relation(1, ROOT, A)])],
    pageHandler: params => pageFor(params, full, 100)});
  await ready(valid);
  valid.node('settings-kb-incident-read').onclick();
  assert.equal(await waitFor(() => pageCalls(valid).length === 1 && pagedRows(valid).length === 50), true);
  assert.equal(incident(valid).getAttribute('data-incident-complete'), 'paged');
  assert.match(pageInfo(valid), /第 1–50 \/ 共 100 条/);
});

test('strict page validation fails closed for malformed pages without snapshot fallback', async t => {
  const malformed = [
    params => ({...pageFor(params, [relation(1, ROOT, A)], 2), offset:0, limit:49}),
    params => pageFor(params, [relation(1, ROOT, A), relation(1, ROOT, B)], 2),
    params => pageFor(params, [relation(1, ROOT, A)], 0),
    params => pageFor(params, [relation(1, A, B)], 1),
    params => pageFor(params, [relation(1, ROOT, A)], 2).offset === 0
      ? {...pageFor(params, [], 0), limit:101} : null,
  ];
  for (const handler of malformed) {
    const f = fixture(t, {items:[makeItem(ROOT, [relation(9, ROOT, C)])], pageHandler:handler});
    await ready(f);
    f.node('settings-kb-incident-read').onclick();
    assert.equal(await waitFor(() => f.node('settings-kb-incident-page-status').textContent.includes('校验')
      || f.node('settings-kb-incident-page-status').textContent.includes('失败')), true);
    assert.equal(pagedRows(f).length, 0);
    assert.equal(incident(f).getAttribute('data-incident-mode'), 'paged');
    assert.equal(incident(f).getAttribute('data-incident-complete'), 'degraded');
    assert.equal(incident(f).getAttribute('data-incident-source'), KB_INCIDENT_QUERY);
    assert.equal(f.calls.some(call => call.method === 'kb.relation.list'), false);
  }
});

test('RPC and Grant errors clear the current page and do not auto-fallback or retry', async t => {
  for (const error of [new Error('page read failed'), Object.assign(new Error('grant denied'), {data:{code:'kb_grant_required'}})]) {
    const f = fixture(t, {items:[makeItem(ROOT, [relation(1, ROOT, A)])],
      pageHandler: () => { throw error; }});
    await ready(f);
    f.node('settings-kb-incident-read').onclick();
    assert.equal(await waitFor(() => f.node('settings-kb-incident-page-status').textContent.includes('失败')), true);
    assert.equal(pagedRows(f).length, 0);
    assert.equal(incident(f).getAttribute('data-incident-mode'), 'paged');
    assert.equal(incident(f).getAttribute('data-incident-complete'), 'degraded');
    assert.equal(f.calls.some(call => call.method === 'kb.item.get' && call.params.id !== ROOT), false);
    assert.equal(pageCalls(f).length, 1);
  }
});

test('late pager responses are dropped on session/scope/selection changes and capability loss restores snapshot', async t => {
  let release = null;
  let holder = null;
  const f = fixture(t, {items:[makeItem(ROOT, [relation(1, ROOT, A)])],
    pageHandler: params => new Promise(resolve => { holder = params; release = () => resolve(pageFor(params, [relation(2, ROOT, B)], 1)); })});
  await ready(f);
  f.node('settings-kb-incident-read').onclick();
  assert.equal(await waitFor(() => typeof release === 'function'), true);
  f.state.session = {id:'session-2'};
  f.view.syncSession(false);
  release();
  for (let index = 0; index < 30; index++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(pagedRows(f).length, 0);
  assert.equal(incident(f).getAttribute('data-incident-mode'), 'snapshot');
  assert.ok(holder);

  const page = fixture(t, {items:[makeItem(ROOT, [relation(1, ROOT, A)])],
    pageHandler: params => pageFor(params, [relation(3, ROOT, C)], 1)});
  await ready(page);
  page.node('settings-kb-incident-read').onclick();
  assert.equal(await waitFor(() => pageCalls(page).length === 1 && pagedRows(page).length === 1), true);
  page.state.capabilities.delete(KB_INCIDENT_QUERY);
  page.view.render();
  assert.equal(pager(page).hidden, true);
  assert.equal(incident(page).getAttribute('data-incident-mode'), 'snapshot');
  assert.equal(rows(page).length, 1, 'snapshot fallback remains available');
  assert.equal(pageCalls(page).length, 1);
});

test('paged deletion refreshes item.get first, then reloads the same pager page without auto jump', async t => {
  const item = makeItem(ROOT, [relation(1, ROOT, A), relation(2, ROOT, B)]);
  const f = fixture(t, {items:[item],
    pageHandler: params => pageFor(params, item.relations.slice(), item.relations.length)});
  setConfirm(t, true);
  await ready(f);
  f.node('settings-kb-incident-read').onclick();
  assert.equal(await waitFor(() => pageCalls(f).length === 1 && pagedRows(f).length === 2), true);
  const itemGetsBefore = f.calls.filter(call => call.method === 'kb.item.get').length;
  const deleteButton = descendants(f.node('settings-kb-relations')).find(node => node.tagName === 'BUTTON');
  deleteButton.onclick();
  assert.equal(await waitFor(() => f.statuses.some(status => /关系已删除/.test(status.message))), true);
  const deleteCall = f.calls.find(call => call.method === 'kb.relation.delete');
  assert.equal(deleteCall.params.scope, 'workspace');
  assert.equal(deleteCall.params.relation_id, relation(1, ROOT, A).id);
  assert.equal(f.calls.filter(call => call.method === 'kb.item.get').length, itemGetsBefore + 1);
  assert.equal(pageCalls(f).length, 2);
  assert.equal(pageCalls(f)[1].params.offset, 0);
  assert.equal(pageCalls(f)[1].params.limit, 50);
  assert.equal(pagedRows(f).length, 1);
  assert.equal(f.calls.some(call => call.method === 'kb.relation.list'), false);
});


test('late pager responses are dropped after scope and selection changes', async t => {
  const scopeRelease = [];
  const scopeFixture = fixture(t, {items:[makeItem(ROOT, [relation(1, ROOT, A)])],
    pageHandler: params => new Promise(resolve => scopeRelease.push(() => resolve(pageFor(params, [relation(2, ROOT, B)], 1))))});
  await ready(scopeFixture);
  scopeFixture.node('settings-kb-incident-read').onclick();
  assert.equal(await waitFor(() => scopeRelease.length === 1), true);
  scopeFixture.node('settings-kb-scope').value = 'global';
  scopeFixture.node('settings-kb-scope').onchange();
  scopeRelease[0]();
  for (let index = 0; index < 30; index++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(pagedRows(scopeFixture).length, 0);
  assert.equal(incident(scopeFixture).getAttribute('data-incident-mode'), 'snapshot');

  let release = null;
  const second = makeItem(A, [relation(20, A, C)]);
  const f = fixture(t, {items:[makeItem(ROOT, [relation(1, ROOT, B)]), second],
    pageHandler: params => new Promise(resolve => { release = () => resolve(pageFor(params, [relation(2, ROOT, C)], 1)); })});
  await ready(f);
  f.node('settings-kb-incident-read').onclick();
  assert.equal(await waitFor(() => typeof release === 'function'), true);
  assert.equal(await f.view.selectItem(A), true);
  release();
  for (let index = 0; index < 30; index++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(incident(f).getAttribute('data-incident-mode'), 'snapshot');
  assert.equal(incident(f).getAttribute('data-incident-returned'), '1');
  assert.equal(incident(f).getAttribute('data-incident-source'), 'kb.item.get');
  assert.equal(f.node('settings-kb-relations').textContent.includes(relation(2, ROOT, C).id), false);
  assert.match(f.node('settings-kb-relations').textContent, /Item 22222222/);
});

test('paged delete failure restores the current page and error without an extra pager call', async t => {
  const f = fixture(t, {items:[makeItem(ROOT, [relation(1, ROOT, A), relation(2, ROOT, B)])],
    pageHandler: params => pageFor(params, [relation(1, ROOT, A), relation(2, ROOT, B)], 2),
    deleteHandler: () => { throw new Error('delete failed'); }});
  setConfirm(t, true);
  await ready(f);
  f.node('settings-kb-incident-read').onclick();
  assert.equal(await waitFor(() => pagedRows(f).length === 2), true);
  const before = pageCalls(f).length;
  const button = descendants(f.node('settings-kb-relations')).find(node => node.tagName === 'BUTTON');
  button.onclick();
  assert.equal(await waitFor(() => f.statuses.some(status => /删除失败|delete failed/.test(status.message))), true);
  assert.equal(pagedRows(f).length, 2);
  assert.equal(incident(f).getAttribute('data-incident-mode'), 'paged');
  assert.equal(incident(f).getAttribute('data-incident-source'), KB_INCIDENT_QUERY);
  assert.equal(incident(f).getAttribute('data-incident-complete'), 'paged');
  assert.equal(pageCalls(f).length, before);
});

test('paged delete on an emptied page reloads the same offset without auto jump', async t => {
  const all = Array.from({length:21}, (_, index) => relation(400 + index, ROOT, uuid(500 + index)));
  const item = makeItem(ROOT, all);
  const f = fixture(t, {items:[item],
    pageHandler: params => pageFor(params, item.relations.slice(params.offset, params.offset + params.limit), item.relations.length)});
  setConfirm(t, true);
  await ready(f);
  f.node('settings-kb-incident-page-size').value = '20';
  f.node('settings-kb-incident-page-size').onchange();
  f.node('settings-kb-incident-read').onclick();
  assert.equal(await waitFor(() => pageCalls(f).length === 1 && pagedRows(f).length === 20), true);
  f.node('settings-kb-incident-next').onclick();
  assert.equal(await waitFor(() => pageCalls(f).length === 2 && pagedRows(f).length === 1), true);
  const button = descendants(f.node('settings-kb-relations')).find(node => node.tagName === 'BUTTON');
  button.onclick();
  assert.equal(await waitFor(() => f.statuses.some(status => /关系已删除/.test(status.message))), true);
  assert.equal(pageCalls(f).length, 3);
  assert.equal(pageCalls(f)[2].params.offset, 20);
  assert.equal(pageCalls(f)[2].params.limit, 20);
  assert.equal(pagedRows(f).length, 0);
  assert.match(f.node('settings-kb-incident-warning').textContent, /超出/);
  assert.equal(pageCalls(f).length, 3, 'emptied page must not auto jump or retry');
});



test('snapshot row delete is disabled and guarded while a deferred load holds global busy', async t => {
  let grantCalls = 0, release = null;
  const confirmCalls = setConfirmSpy(t);
  const f = fixture(t, {items:[makeItem(ROOT, [relation(1, ROOT, A)])],
    grantHandler: () => {
      grantCalls++;
      if (grantCalls === 1) return {grants:[]};
      return new Promise(resolve => { release = () => resolve({grants:[]}); });
    }});
  await ready(f);
  let button = descendants(f.node('settings-kb-relations')).find(node => node.tagName === 'BUTTON');
  assert.equal(button.disabled, false);
  const loading = f.view.load();
  assert.equal(f.view.isBusy(), true);
  button = descendants(f.node('settings-kb-relations')).find(node => node.tagName === 'BUTTON');
  assert.equal(button.disabled, true);
  button.onclick();
  for (let index = 0; index < 10; index++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(f.calls.filter(call => call.method === 'kb.relation.delete').length, 0);
  assert.equal(confirmCalls(), 0);
  assert.equal(typeof release, 'function');
  release();
  assert.equal(await loading, true);
  button = descendants(f.node('settings-kb-relations')).find(node => node.tagName === 'BUTTON');
  assert.equal(button.disabled, false);
  assert.equal(f.calls.filter(call => call.method === 'kb.relation.delete').length, 0);
});

test('paged row delete is disabled and guarded while a deferred load holds global busy', async t => {
  let grantCalls = 0, release = null;
  const confirmCalls = setConfirmSpy(t);
  const relationRow = relation(1, ROOT, A);
  const f = fixture(t, {items:[makeItem(ROOT, [relationRow])],
    pageHandler: params => pageFor(params, [relationRow], 1),
    grantHandler: () => {
      grantCalls++;
      if (grantCalls === 1) return {grants:[]};
      return new Promise(resolve => { release = () => resolve({grants:[]}); });
    }});
  await ready(f);
  f.node('settings-kb-incident-read').onclick();
  assert.equal(await waitFor(() => pagedRows(f).length === 1), true);
  let button = descendants(f.node('settings-kb-relations')).find(node => node.tagName === 'BUTTON');
  assert.equal(button.disabled, false);
  const loading = f.view.load();
  assert.equal(f.view.isBusy(), true);
  button = descendants(f.node('settings-kb-relations')).find(node => node.tagName === 'BUTTON');
  assert.equal(button.disabled, true);
  button.onclick();
  for (let index = 0; index < 10; index++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(f.calls.filter(call => call.method === 'kb.relation.delete').length, 0);
  assert.equal(confirmCalls(), 0);
  assert.equal(typeof release, 'function');
  release();
  assert.equal(await loading, true);
  button = descendants(f.node('settings-kb-relations')).find(node => node.tagName === 'BUTTON');
  assert.equal(button.disabled, false);
});

test('global KB write busy disables pager controls and pager function guards reject concurrent reads', async t => {
  let releaseDelete = null;
  const item = makeItem(ROOT, [relation(1, ROOT, A), relation(2, ROOT, B)]);
  const f = fixture(t, {items:[item],
    pageHandler: params => pageFor(params, item.relations.slice(), item.relations.length),
    deleteHandler: params => new Promise(resolve => {
      releaseDelete = () => resolve({scope:params.scope, deleted:true, relation_id:params.relation_id});
    })});
  setConfirm(t, true);
  await ready(f);
  f.node('settings-kb-incident-read').onclick();
  assert.equal(await waitFor(() => pageCalls(f).length === 1 && pagedRows(f).length === 2), true);
  const button = descendants(f.node('settings-kb-relations')).find(node => node.tagName === 'BUTTON');
  button.onclick();
  assert.equal(await waitFor(() => typeof releaseDelete === 'function'), true);
  for (const id of ['settings-kb-incident-read','settings-kb-incident-refresh',
    'settings-kb-incident-prev','settings-kb-incident-next','settings-kb-incident-return',
    'settings-kb-incident-page-size']) {
    assert.equal(f.node(id).disabled, true, id + ' must be disabled while KB write busy');
  }
  const calls = pageCalls(f).length;
  f.node('settings-kb-incident-read').onclick();
  f.node('settings-kb-incident-refresh').onclick();
  f.node('settings-kb-incident-prev').onclick();
  f.node('settings-kb-incident-next').onclick();
  f.node('settings-kb-incident-return').onclick();
  f.node('settings-kb-incident-page-size').value = '20';
  f.node('settings-kb-incident-page-size').onchange();
  for (let index = 0; index < 10; index++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(pageCalls(f).length, calls);
  assert.equal(f.node('settings-kb-incident-page-size').value, '50');
  releaseDelete();
  assert.equal(await waitFor(() => f.statuses.some(status => /关系已删除/.test(status.message))), true);
  assert.equal(pageCalls(f).length, 2, 'delete success reloads the pager exactly once after busy clears');
});

test('pager uses safe text, clips hostile notes, wraps controls and documents 438 hooks', async t => {
  const hostile = relation(1, ROOT, A, {process_note:'<img src=x onerror=alert(1)>' + '长'.repeat(5000),
    evidence_ids:['ev-1']});
  const evidence = {id:'ev-1', item_id:ROOT, kind:'manual', locator:'<b>locator</b>',
    excerpt:'<script>bad()</script>', captured_at:'2026-11-04T00:00:00Z'};
  const f = fixture(t, {items:[makeItem(ROOT, [hostile], {evidence:[evidence]})],
    pageHandler: params => pageFor(params, [hostile], 1)});
  await ready(f);
  f.node('settings-kb-incident-read').onclick();
  assert.equal(await waitFor(() => pagedRows(f).length === 1), true);
  const text = f.node('settings-kb-relations').textContent;
  assert.match(text, /<img src=x onerror=alert\(1\)>/);
  assert.ok(text.length < 12000);
  assert.match(text, /evidence：ev-1/);
  assert.match(text, /<b>locator<\/b>/);
  assert.equal(descendants(f.node('settings-kb-relations')).some(node => node.tagName === 'IMG'), false);
  assert.equal(descendants(f.node('settings-kb-relations')).some(node => node.tagName === 'SCRIPT'), false);
  const css = readFileSync(new URL('../../static/styles.css', import.meta.url), 'utf8');
  assert.match(css, /\.settings-kb-incident-pager-actions\{flex-wrap:wrap/);
  const html = readFileSync(new URL('../../static/index.html', import.meta.url), 'utf8');
  assert.match(html, /kb\.item\.get/);
  assert.match(html, /LIMIT 200/);
  assert.match(html, /kb\.relation\.incidents/);
  assert.match(html, /精确 total/);
  assert.match(html, /不受 200 上限限制/);
  for (const id of ['settings-kb-incident-pager','settings-kb-incident-read','settings-kb-incident-refresh',
    'settings-kb-incident-page-size','settings-kb-incident-prev','settings-kb-incident-next',
    'settings-kb-incident-return','settings-kb-incident-page-info','settings-kb-incident-page-status']) {
    assert.match(html, new RegExp('id="' + id + '"'));
  }
});

function queryCalls(f) { return f.calls.filter(call => call.method === KB_RELATION_QUERY); }
function queryPage(params, relations, total = relations.length, snapshot = params.snapshot ?? 'snapshot_1') {
  return {...pageFor(params, relations, total), relation_type:params.relation_type,
    direction:params.direction, consistency:'scope_revision', snapshot};
}
function changeQueryFilters(f, type, direction) {
  f.node('settings-kb-incident-type').value = type;
  f.node('settings-kb-incident-direction').value = direction;
  f.node('settings-kb-incident-type').onchange();
}

test('new relation query applies server filters explicitly and keeps bidirectional edges in either direction', async t => {
  const records = [relation(1, ROOT, A), relation(2, B, ROOT, {relation_type:'dependency'}),
    relation(3, ROOT, C, {direction:'bidirectional', relation_type:'dependency'})];
  const f = fixture(t, {queryCapability:true, pageHandler:params => {
    const matched = records.filter(r => (!params.relation_type || r.relation_type === params.relation_type)
      && (params.direction === 'all' || r.direction === 'bidirectional' || r.from_item_id !== ROOT));
    return queryPage(params, matched);
  }});
  await ready(f);
  assert.equal(f.node('settings-kb-incident-filters').hidden, false);
  assert.equal(queryCalls(f).length, 0);
  changeQueryFilters(f, 'dependency', 'incoming');
  assert.equal(queryCalls(f).length, 0);
  assert.equal(pagedRows(f).length, 0);
  assert.equal(await f.view.loadIncidentPage(), true);
  assert.deepEqual(queryCalls(f)[0].params, {scope:'workspace',item_id:ROOT,offset:0,limit:50,
    relation_type:'dependency',direction:'incoming'});
  assert.equal(pageCalls(f).length, 0);
  assert.equal(incident(f).getAttribute('data-incident-source'), KB_RELATION_QUERY);
  assert.equal(pagedRows(f).length, 2);
  assert.match(summary(f), /当前筛选共 2 条/);
  changeQueryFilters(f, '', 'all');
  assert.equal(pagedRows(f).length, 0);
  assert.equal(queryCalls(f).length, 1);
  assert.equal(await f.view.loadIncidentPage(), true);
  assert.equal(pagedRows(f).length, 3);
});

test('new relation pagination binds next and previous pages while refresh starts a new snapshot at page one', async t => {
  const records = Array.from({length:23}, (_, i) => relation(i + 1));
  let generation = 0;
  const f = fixture(t, {queryCapability:true, pageHandler:params => {
    const snapshot = params.snapshot ?? 'snapshot_' + ++generation;
    return queryPage(params, records.slice(params.offset, params.offset + params.limit), records.length, snapshot);
  }});
  await ready(f);
  assert.equal(await f.view.loadIncidentPage({limit:20}), true);
  assert.equal(await f.view.incidentPageNext(), true);
  assert.equal(queryCalls(f)[1].params.snapshot, 'snapshot_1');
  assert.equal(pagedRows(f).length, 3);
  f.node('settings-kb-incident-prev').onclick();
  assert.equal(await waitFor(() => queryCalls(f).length === 3 && pagedRows(f).length === 20), true);
  assert.equal(queryCalls(f)[2].params.snapshot, 'snapshot_1');
  await f.view.incidentPageNext();
  f.node('settings-kb-incident-refresh').onclick();
  assert.equal(await waitFor(() => queryCalls(f).length === 5 && pagedRows(f).length === 20), true);
  assert.equal(queryCalls(f)[4].params.offset, 0);
  assert.equal(Object.hasOwn(queryCalls(f)[4].params, 'snapshot'), false);
  assert.equal(generation, 2);
});

test('new relation response validation rejects wrong filters, snapshots, consistency and nonmatching rows', async t => {
  let alter = page => page;
  const f = fixture(t, {queryCapability:true, pageHandler:params => alter(queryPage(params, [relation(1)]))});
  await ready(f);
  for (const patch of [
    {relation_type:'causal'}, {direction:'incoming'}, {consistency:'unchecked'},
    {snapshot:''}, {snapshot:'?not_base64'}, {snapshot:'a'.repeat(2049)},
  ]) {
    alter = page => ({...page, ...patch});
    assert.equal(await f.view.loadIncidentPage(), false);
    assert.equal(pagedRows(f).length, 0);
  }
  changeQueryFilters(f, '', 'incoming');
  alter = page => page;
  assert.equal(await f.view.loadIncidentPage(), false, 'outgoing row must not satisfy incoming filter');
  assert.equal(pagedRows(f).length, 0);
  changeQueryFilters(f, '', 'all');
  assert.equal(await f.view.loadIncidentPage(), true);
});

test('a changed query snapshot clears old rows and only explicit refresh can restart it', async t => {
  const records = Array.from({length:21}, (_, i) => relation(i + 1));
  const f = fixture(t, {queryCapability:true, pageHandler:params => {
    if (params.snapshot) throw Object.assign(new Error('changed'), {data:{code:'kb_relation_snapshot_changed'}});
    return queryPage(params, records.slice(0, params.limit), records.length);
  }});
  await ready(f);
  await f.view.loadIncidentPage({limit:20});
  assert.equal(await f.view.incidentPageNext(), false);
  assert.equal(pagedRows(f).length, 0);
  assert.match(f.node('settings-kb-incident-page-status').textContent, /资料库已变化/);
  assert.equal(queryCalls(f).length, 2);
  f.node('settings-kb-incident-refresh').onclick();
  assert.equal(await waitFor(() => queryCalls(f).length === 3 && pagedRows(f).length === 20), true);
  assert.equal(queryCalls(f)[2].params.offset, 0);
  assert.equal(Object.hasOwn(queryCalls(f)[2].params, 'snapshot'), false);
});

test('new query capability loss drops an in-flight response and safely restores the legacy snapshot', async t => {
  let resolve, request;
  const f = fixture(t, {queryCapability:true, pageHandler:params => {
    request = params;
    return new Promise(done => { resolve = done; });
  }});
  await ready(f);
  const pending = f.view.loadIncidentPage();
  assert.equal(f.node('settings-kb-incident-type').disabled, true);
  changeQueryFilters(f, 'causal', 'incoming');
  assert.equal(f.node('settings-kb-incident-direction').value, 'all');
  f.state.capabilities.delete(KB_RELATION_QUERY);
  f.view.render();
  resolve(queryPage(request, [relation(1)]));
  assert.equal(await pending, false);
  assert.equal(f.node('settings-kb-incident-filters').hidden, true);
  assert.equal(incident(f).getAttribute('data-incident-mode'), 'snapshot');
  assert.equal(pagedRows(f).length, 0);
  assert.equal(pageCalls(f).length, 0);
});

test('deleting a filtered relation preserves filters and restarts the query instead of reusing its old snapshot', async t => {
  const item = makeItem(ROOT, [relation(1, ROOT, A), relation(2, ROOT, B),
    relation(3, ROOT, C, {relation_type:'evolution'})]);
  const f = fixture(t, {queryCapability:true, items:[item], pageHandler:params => {
    const matched = item.relations.filter(r => !params.relation_type || r.relation_type === params.relation_type);
    return queryPage(params, matched, matched.length, 'snapshot_' + item.relations.length);
  }});
  setConfirm(t, true);
  await ready(f);
  changeQueryFilters(f, 'causal', 'outgoing');
  await f.view.loadIncidentPage();
  const button = descendants(f.node('settings-kb-relations')).find(node => node.tagName === 'BUTTON');
  button.onclick();
  assert.equal(await waitFor(() => f.statuses.some(s => /关系已删除/.test(s.message))), true);
  assert.equal(queryCalls(f).length, 2);
  assert.equal(queryCalls(f)[1].params.relation_type, 'causal');
  assert.equal(queryCalls(f)[1].params.direction, 'outgoing');
  assert.equal(queryCalls(f)[1].params.offset, 0);
  assert.equal(Object.hasOwn(queryCalls(f)[1].params, 'snapshot'), false);
  assert.equal(pagedRows(f).length, 1);
});
