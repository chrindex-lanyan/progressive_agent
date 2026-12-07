import test from 'node:test';
import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
import {Node,descendants} from './fake-dom.mjs';
import {createState} from '../../static/state.mjs';
import {createKbView as createKbViewBase,KB_CAPABILITIES,KB_AUDIT_QUERY,AUDIT_MAX_OFFSET,AUDIT_PAGE_SIZES,auditNextBoundary}
  from '../../static/views/kb.mjs';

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
function audit(index, overrides = {}) {
  return {id:uuid(10000 + index), operation_id:uuid(20000 + index), item_id:ROOT,
    action:'relation.create', actor:'actor-' + index, created_at:'2026-11-04T05:00:00Z', ...overrides};
}
function ordered(rows) {
  return rows.slice().sort((a, b) => a.created_at === b.created_at
    ? (a.id.toLowerCase() > b.id.toLowerCase() ? -1 : 1)
    : (a.created_at > b.created_at ? -1 : 1));
}
function makeItem(id, overrides = {}) {
  return {id, category_id:'cat-1', title:'Item ' + id.slice(0, 8), body:'body',
    process:'p', structure:'s', relation_summary:'r', status:'active', confidence:0.5,
    revision:1, tags:[], related_labels:[], created_at:'2026-11-04T00:00:00Z',
    updated_at:'2026-11-04T00:00:00Z', evidence:[], relations:[], ...overrides};
}
function summaryOf(item) {
  return {id:item.id, category_id:item.category_id, title:item.title, status:item.status,
    confidence:item.confidence, revision:item.revision, tags:[], related_labels:[],
    created_at:item.created_at, updated_at:item.updated_at};
}
function auditResponse(params, rows, total = rows.length) {
  return {scope:params.scope, total, offset:params.offset, limit:params.limit, audits:rows};
}
function fixture(t, {items, capability = true, auditHandler, grantHandler} = {}) {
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
  if (capability) state.capabilities.add(KB_AUDIT_QUERY);
  const calls = [], statuses = [];
  const itemList = items ?? [makeItem(ROOT)];
  const rpc = {async call(method, params) {
    calls.push({method, params});
    if (method === 'grant.list') return grantHandler ? grantHandler() : {grants:[]};
    if (method === 'kb.observe.summary') return {scope:params.scope, schema_version:6,
      limits:{}, usage:{used_bytes:1,limit_bytes:100,percent:1,warning:false,full:false},
      counts:{categories:1,tags:0,items:itemList.length,active_items:itemList.length,draft_items:0,
        evidence:0,relations:0,revisions:0},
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
    if (method === KB_AUDIT_QUERY) {
      if (!auditHandler) throw new Error('missing audit handler');
      return auditHandler(params);
    }
    if (method === 'kb.relation.list') throw new Error('audit UI must not call kb.relation.list');
    throw new Error('unexpected RPC ' + method);
  }};
  const view = createKbView(state, {rpc, onStatus:(message, kind) => statuses.push({message, kind})});
  return {state, calls, statuses, node, view, items:itemList};
}
async function ready(f, id = ROOT) {
  assert.equal(await f.view.load(), true);
  assert.equal(await f.view.selectItem(id), true);
}
async function waitFor(predicate, turns = 160) {
  for (let index = 0; index < turns; index++) {
    if (predicate()) return true;
    await new Promise(resolve => setTimeout(resolve, 0));
  }
  return false;
}
function section(f) { return f.node('settings-kb-audit-details'); }
function rows(f) {
  return f.node('settings-kb-audits').children.filter(row => row.getAttribute('data-audit-id'));
}
function allRows(f) { return f.node('settings-kb-audits').children; }
function statusText(f) { return f.node('settings-kb-audit-status').textContent; }
function pageInfo(f) { return f.node('settings-kb-audit-page-info').textContent; }
function summaryText(f) { return f.node('settings-kb-audit-summary').textContent; }
function auditCalls(f) { return f.calls.filter(call => call.method === KB_AUDIT_QUERY); }
function setInputs(f, {itemId = '', action = ''} = {}) {
  f.node('settings-kb-audit-item-id').value = itemId;
  f.node('settings-kb-audit-action').value = action;
  f.node('settings-kb-audit-item-id').onchange();
  f.node('settings-kb-audit-action').onchange();
}
async function read(f) {
  f.node('settings-kb-audit-read').onclick();
  return waitFor(() => auditCalls(f).length > 0);
}
function sortedKeys(value) { return Object.keys(value).sort(); }

test('old Core without kb.audit.list hides the whole section and sends zero audit RPC', async t => {
  const f = fixture(t, {capability:false});
  await ready(f);
  assert.equal(section(f).hidden, true);
  assert.equal(section(f).getAttribute('data-audit-mode'), 'hidden');
  assert.equal(section(f).getAttribute('data-audit-source'), KB_AUDIT_QUERY);
  assert.equal(auditCalls(f).length, 0);
  assert.match(summaryText(f), /未声明 kb\.audit\.list/);
  for (const id of ['settings-kb-audit-read','settings-kb-audit-refresh','settings-kb-audit-prev',
    'settings-kb-audit-next','settings-kb-audit-page-size','settings-kb-audit-item-id',
    'settings-kb-audit-action']) {
    f.node(id).onclick?.();
    f.node(id).onchange?.();
  }
  for (let index = 0; index < 20; index++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(auditCalls(f).length, 0, 'hidden/unsupported section must never send audit RPC');
});

test('explicit read sends exactly scope/item/action/offset/limit and renders only six whitelisted fields', async t => {
  const rowsA = ordered([audit(1), audit(2)]);
  const f = fixture(t, {auditHandler: params => auditResponse(params, rowsA)});
  await ready(f);
  assert.equal(section(f).hidden, false);
  assert.equal(auditCalls(f).length, 0, 'selection and render must not auto-query');
  assert.equal(f.node('settings-kb-audit-read').disabled, false);
  assert.equal(f.node('settings-kb-audit-refresh').disabled, true);
  const itemGets = f.calls.filter(call => call.method === 'kb.item.get').length;
  setInputs(f, {itemId:ROOT, action:'relation.create'});
  assert.equal(auditCalls(f).length, 0, 'filter editing must not auto-query');
  assert.equal(section(f).getAttribute('data-audit-mode'), 'idle');
  assert.equal(await read(f), true);
  assert.equal(await waitFor(() => rows(f).length === 2), true);
  const call = auditCalls(f)[0];
  assert.deepEqual(sortedKeys(call.params), ['action','item_id','limit','offset','scope']);
  assert.equal(call.params.scope, 'workspace');
  assert.equal(call.params.item_id, ROOT);
  assert.equal(call.params.action, 'relation.create');
  assert.equal(call.params.offset, 0);
  assert.equal(call.params.limit, 20);
  assert.equal(f.calls.filter(call => call.method === 'kb.item.get').length, itemGets,
    'audit query must not re-read items');
  assert.equal(section(f).getAttribute('data-audit-mode'), 'paged');
  assert.equal(section(f).getAttribute('data-audit-source'), KB_AUDIT_QUERY);
  assert.equal(section(f).getAttribute('data-audit-returned'), '2');
  assert.equal(section(f).getAttribute('data-audit-total'), '2');
  assert.equal(section(f).getAttribute('data-audit-offset'), '0');
  assert.equal(section(f).getAttribute('data-audit-limit'), '20');
  assert.equal(section(f).getAttribute('data-audit-complete'), 'paged');
  assert.equal(section(f).getAttribute('data-audit-filter-item-id'), ROOT);
  assert.equal(section(f).getAttribute('data-audit-filter-action'), 'relation.create');
  assert.match(summaryText(f), /审计来源 kb\.audit\.list/);
  assert.match(summaryText(f), /共 2 条/);
  assert.match(summaryText(f), /只读六字段/);
  assert.match(summaryText(f), /item_id=/);
  assert.match(summaryText(f), /action=relation\.create/);
  assert.match(pageInfo(f), /第 1–2 \/ 共 2 条/);
  assert.match(pageInfo(f), /第 1\/1 页/);
  assert.equal(f.node('settings-kb-audit-refresh').disabled, false);
  assert.equal(f.node('settings-kb-audit-prev').disabled, true);
  assert.equal(f.node('settings-kb-audit-next').disabled, true);
  for (const row of rows(f)) {
    const text = row.textContent;
    assert.match(text, /created_at：/);
    assert.match(text, /actor：/);
    assert.match(text, /id：/);
    assert.match(text, /operation_id：/);
    assert.match(text, /item_id：/);
    assert.equal(/\{.*\}/.test(text), false, 'six-field rows must not embed raw JSON objects');
    assert.equal(text.includes('scope_id'), false);
    assert.equal(text.includes('digest'), false);
    assert.equal(text.includes('result_json'), false);
  }
  assert.equal(rows(f)[0].getAttribute('data-audit-id'), rowsA[0].id);
  assert.equal(rows(f)[0].getAttribute('data-audit-action'), 'relation.create');
  assert.equal(rows(f)[0].getAttribute('data-audit-item-id'), ROOT);
  assert.equal(rows(f)[0].getAttribute('data-audit-operation-id'), rowsA[0].operation_id);
  assert.equal(f.calls.some(call => call.method === 'kb.relation.list'), false);
});

test('unfiltered read sends only scope/offset/limit and renders nullable operation_id/item_id explicitly', async t => {
  const row = audit(3, {operation_id:null, item_id:null});
  const f = fixture(t, {auditHandler: params => auditResponse(params, [row])});
  await ready(f);
  assert.equal(await read(f), true);
  assert.equal(await waitFor(() => rows(f).length === 1), true);
  assert.deepEqual(sortedKeys(auditCalls(f)[0].params), ['limit','offset','scope']);
  assert.equal(auditCalls(f)[0].params.offset, 0);
  assert.equal(auditCalls(f)[0].params.limit, 20);
  assert.match(rows(f)[0].textContent, /operation_id：null（可空）/);
  assert.match(rows(f)[0].textContent, /item_id：null/);
  assert.equal(rows(f)[0].getAttribute('data-audit-operation-id'), null);
  assert.equal(rows(f)[0].getAttribute('data-audit-item-id'), null);
});

test('invalid item UUID or action is rejected locally without RPC and without echoing the input', async t => {
  const f = fixture(t, {auditHandler: () => { throw new Error('must not be called'); }});
  await ready(f);
  setInputs(f, {itemId:'not-a-uuid', action:''});
  f.node('settings-kb-audit-read').onclick();
  for (let index = 0; index < 10; index++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(auditCalls(f).length, 0);
  assert.match(statusText(f), /item_id 过滤必须是 UUID/);
  assert.equal(statusText(f).includes('not-a-uuid'), false);
  assert.equal(section(f).getAttribute('data-audit-mode'), 'error');
  assert.equal(section(f).getAttribute('data-audit-complete'), 'degraded');

  setInputs(f, {itemId:'', action:'Bad-Upper'});
  f.node('settings-kb-audit-read').onclick();
  for (let index = 0; index < 10; index++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(auditCalls(f).length, 0);
  assert.match(statusText(f), /action 过滤仅允许/);
  assert.equal(statusText(f).includes('Bad-Upper'), false);

  const longAction = 'a'.repeat(129);
  setInputs(f, {itemId:'', action:longAction});
  f.node('settings-kb-audit-read').onclick();
  for (let index = 0; index < 10; index++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(auditCalls(f).length, 0);
  assert.equal(statusText(f).includes(longAction), false);
});

test('strict validation fails closed for secret/unknown fields, bad totals, short pages, duplicates and bad order', async t => {
  const good = ordered([audit(1), audit(2)]);
  const baseRow = audit(1);
  const malformed = [
    ['unknown top-level digest', params => ({...auditResponse(params, good), digest:'SECRET-DIGEST-MARKER'})],
    ['unknown top-level result_json', params => ({...auditResponse(params, good), result_json:'SECRET-RESULT-MARKER'})],
    ['unknown top-level scope_id', params => ({...auditResponse(params, good), scope_id:'SECRET-SCOPE-MARKER'})],
    ['row count exceeds total', params => auditResponse(params, good, 1)],
    ['missing top-level scope', params => {
      const page = auditResponse(params, good); delete page.scope; return page;
    }],
    ['unknown row field', params => auditResponse(params,
      [{...baseRow, result_json:'SECRET-ROW-MARKER'}])],
    ['unknown row field evidence', params => auditResponse(params,
      [{...baseRow, evidence:'SECRET-EVIDENCE-MARKER'}])],
    ['short final page', params => auditResponse(params, good, 3)],
    ['short non-final page', params => auditResponse(params, ordered(
      Array.from({length:49}, (_, index) => audit(100 + index))), 100)],
    ['more rows than limit', params => auditResponse(params,
      ordered(Array.from({length:21}, (_, index) => audit(200 + index))), 21)],
    ['duplicate id', params => auditResponse(params, [baseRow, {...baseRow, item_id:A}])],
    ['created_at ascending', params => auditResponse(params, [
      audit(2, {created_at:'2026-11-04T05:00:01Z'}), audit(3, {created_at:'2026-11-04T05:00:02Z'})])],
    ['id ascending at equal created_at', params => auditResponse(params, [audit(1), audit(2)])],
    ['invalid nullable operation_id', params => auditResponse(params,
      [audit(4, {operation_id:'not-a-uuid'})])],
    ['invalid nullable item_id', params => auditResponse(params,
      [audit(5, {item_id:'not-a-uuid'})])],
    ['created_at not a string', params => auditResponse(params, [audit(6, {created_at:null})])],
    ['action outside allowed alphabet', params => auditResponse(params, [audit(7, {action:'RELATION.CREATE'})])],
    ['total not a safe integer', params => auditResponse(params, [audit(8)], 1.5)],
    ['offset echo differs from request', params => ({...auditResponse(params, [audit(9)]), offset:20})],
    ['limit echo differs from request', params => ({...auditResponse(params, [audit(10)]), limit:50})],
    ['scope differs from request', params => ({...auditResponse(params, [audit(11)]), scope:'global'})],
    ['audits not an array', params => ({...auditResponse(params, []), audits:'nope'})],
  ];
  for (const [label, handler] of malformed) {
    const f = fixture(t, {auditHandler:handler});
    await ready(f);
    f.node('settings-kb-audit-read').onclick();
    assert.equal(await waitFor(() => statusText(f).includes('校验')), true, label);
    assert.equal(rows(f).length, 0, label);
    assert.equal(section(f).getAttribute('data-audit-mode'), 'error', label);
    assert.equal(section(f).getAttribute('data-audit-complete'), 'degraded', label);
    const text = [f.node('settings-kb-audits').textContent, statusText(f), summaryText(f), pageInfo(f)].join('\n');
    for (const marker of ['SECRET-DIGEST-MARKER','SECRET-RESULT-MARKER','SECRET-ROW-MARKER',
      'SECRET-EVIDENCE-MARKER','SECRET-SCOPE-MARKER']) {
      assert.equal(text.includes(marker), false, label + ' must not render ' + marker);
    }
    assert.equal(auditCalls(f).length, 1, label + ' must not auto-retry');
  }
});

test('filtered reads reject rows that disagree with the requested item_id or action', async t => {
  const cases = [
    ['item_id mismatch', audit(1, {item_id:A})],
    ['action mismatch', audit(1, {action:'relation.delete'})],
  ];
  for (const [label, row] of cases) {
    const f = fixture(t, {auditHandler:params => auditResponse(params, [row], 1)});
    await ready(f);
    setInputs(f, {itemId:ROOT, action:'relation.create'});
    f.node('settings-kb-audit-read').onclick();
    assert.equal(await waitFor(() => statusText(f).includes('校验')), true, label);
    assert.equal(rows(f).length, 0, label + ' must fail closed without rendering');
    assert.equal(auditCalls(f).length, 1, label + ' must not retry');
    assert.equal(section(f).getAttribute('data-audit-mode'), 'error', label);
  }
});

test('legal full page with exact total/order is accepted; refresh keeps offset/limit', async t => {
  const all = ordered(Array.from({length:100}, (_, index) => audit(300 + index)));
  const f = fixture(t, {auditHandler: params =>
    auditResponse(params, all.slice(params.offset, params.offset + params.limit), all.length)});
  await ready(f);
  f.node('settings-kb-audit-read').onclick();
  assert.equal(await waitFor(() => auditCalls(f).length === 1 && rows(f).length === 20), true);
  assert.match(pageInfo(f), /第 1–20 \/ 共 100 条/);
  assert.equal(f.node('settings-kb-audit-prev').disabled, true);
  assert.equal(f.node('settings-kb-audit-next').disabled, false);
  const beforeRefresh = auditCalls(f).length;
  f.node('settings-kb-audit-refresh').onclick();
  assert.equal(await waitFor(() => auditCalls(f).length === beforeRefresh + 1), true);
  assert.deepEqual(sortedKeys(auditCalls(f).at(-1).params), ['limit','offset','scope']);
  assert.equal(auditCalls(f).at(-1).params.offset, 0);
  assert.equal(auditCalls(f).at(-1).params.limit, 20);
  f.node('settings-kb-audit-next').onclick();
  assert.equal(await waitFor(() => auditCalls(f).length === beforeRefresh + 2 && rows(f).length === 20), true);
  assert.equal(auditCalls(f).at(-1).params.offset, 20);
  assert.match(pageInfo(f), /第 21–40 \/ 共 100 条/);
  f.node('settings-kb-audit-prev').onclick();
  assert.equal(await waitFor(() => auditCalls(f).length === beforeRefresh + 3), true);
  assert.equal(auditCalls(f).at(-1).params.offset, 0);
});

test('page sizes 20/50/100 are explicit; changing page size returns to offset 0 without a query', async t => {
  assert.deepEqual([...AUDIT_PAGE_SIZES], [20, 50, 100]);
  const all = ordered(Array.from({length:55}, (_, index) => audit(400 + index)));
  const f = fixture(t, {auditHandler: params =>
    auditResponse(params, all.slice(params.offset, params.offset + params.limit), all.length)});
  await ready(f);
  assert.equal(await read(f), true);
  assert.equal(await waitFor(() => rows(f).length === 20), true);
  f.node('settings-kb-audit-next').onclick();
  assert.equal(await waitFor(() => auditCalls(f).length === 2 && rows(f).length === 20), true);
  assert.equal(auditCalls(f).at(-1).params.offset, 20);
  const beforeSize = auditCalls(f).length;
  f.node('settings-kb-audit-page-size').value = '50';
  f.node('settings-kb-audit-page-size').onchange();
  for (let index = 0; index < 10; index++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(auditCalls(f).length, beforeSize, 'page-size change must not auto-query');
  assert.equal(rows(f).length, 0, 'page-size change clears the stale page');
  assert.equal(section(f).getAttribute('data-audit-mode'), 'idle');
  assert.match(summaryText(f), /offset 0/);
  f.node('settings-kb-audit-read').onclick();
  assert.equal(await waitFor(() => auditCalls(f).length === beforeSize + 1 && rows(f).length === 50), true);
  assert.equal(auditCalls(f).at(-1).params.offset, 0);
  assert.equal(auditCalls(f).at(-1).params.limit, 50);
  assert.match(pageInfo(f), /第 1–50 \/ 共 55 条/);
  f.node('settings-kb-audit-page-size').value = '100';
  f.node('settings-kb-audit-page-size').onchange();
  assert.equal(auditCalls(f).length, beforeSize + 1);
  f.node('settings-kb-audit-read').onclick();
  assert.equal(await waitFor(() => auditCalls(f).length === beforeSize + 2 && rows(f).length === 55), true);
  assert.equal(auditCalls(f).at(-1).params.offset, 0);
  assert.equal(auditCalls(f).at(-1).params.limit, 100);

  const size = f.node('settings-kb-audit-page-size');
  size.value = '999';
  size.onchange();
  assert.equal(size.value, '100', 'invalid page size restores the prior value');
  assert.equal(auditCalls(f).length, beforeSize + 2);
});

test('changing item/action filters clears the old page and the next read starts at offset 0', async t => {
  const all = ordered(Array.from({length:45}, (_, index) => audit(500 + index)));
  const f = fixture(t, {auditHandler: params => {
    const filtered = all.filter(row => (!params.item_id || row.item_id === params.item_id)
      && (!params.action || row.action === params.action));
    return auditResponse(params, filtered.slice(params.offset, params.offset + params.limit), filtered.length);
  }});
  await ready(f);
  f.node('settings-kb-audit-page-size').value = '20';
  f.node('settings-kb-audit-page-size').onchange();
  assert.equal(await read(f), true);
  assert.equal(await waitFor(() => rows(f).length === 20), true);
  f.node('settings-kb-audit-next').onclick();
  assert.equal(await waitFor(() => auditCalls(f).length === 2 && rows(f).length === 20), true);
  assert.equal(auditCalls(f).at(-1).params.offset, 20);
  const before = auditCalls(f).length;
  setInputs(f, {itemId:A, action:'relation.delete'});
  assert.equal(auditCalls(f).length, before);
  assert.equal(rows(f).length, 0);
  assert.equal(section(f).getAttribute('data-audit-filter-item-id'), '');
  assert.match(summaryText(f), /过滤条件已变更/);
  f.node('settings-kb-audit-read').onclick();
  assert.equal(await waitFor(() => auditCalls(f).length === before + 1), true);
  const params = auditCalls(f).at(-1).params;
  assert.deepEqual(sortedKeys(params), ['action','item_id','limit','offset','scope']);
  assert.equal(params.offset, 0, 'filter change must restart at offset 0');
  assert.equal(params.limit, 20);
  assert.equal(params.item_id, A);
  assert.equal(params.action, 'relation.delete');
  assert.equal(rows(f).length, 0, 'no matching rows is an explicit empty page');
  assert.match(pageInfo(f), /共 0 条/);
});

test('pager prev/next/refresh preserve explicit filters', async t => {
  const all = ordered(Array.from({length:35}, (_, index) => audit(600 + index, {item_id:A})));
  const f = fixture(t, {auditHandler: params =>
    auditResponse(params, all.slice(params.offset, params.offset + params.limit), all.length)});
  await ready(f);
  setInputs(f, {itemId:A, action:'relation.create'});
  f.node('settings-kb-audit-read').onclick();
  assert.equal(await waitFor(() => auditCalls(f).length === 1), true);
  f.node('settings-kb-audit-next').onclick();
  assert.equal(await waitFor(() => auditCalls(f).length === 2), true);
  f.node('settings-kb-audit-refresh').onclick();
  assert.equal(await waitFor(() => auditCalls(f).length === 3), true);
  f.node('settings-kb-audit-prev').onclick();
  assert.equal(await waitFor(() => auditCalls(f).length === 4), true);
  const expected = [
    {offset:0, limit:20},
    {offset:20, limit:20},
    {offset:20, limit:20},
    {offset:0, limit:20},
  ];
  auditCalls(f).forEach((call, index) => {
    assert.deepEqual(sortedKeys(call.params), ['action','item_id','limit','offset','scope'], 'call ' + index);
    assert.equal(call.params.item_id, A);
    assert.equal(call.params.action, 'relation.create');
    assert.equal(call.params.offset, expected[index].offset);
    assert.equal(call.params.limit, expected[index].limit);
  });
});

test('an empty total and an out-of-range page are explicit and never auto jump', async t => {
  const empty = fixture(t, {auditHandler: params => auditResponse(params, [], 0)});
  await ready(empty);
  assert.equal(await read(empty), true);
  assert.equal(await waitFor(() => section(empty).getAttribute('data-audit-mode') === 'paged'), true);
  assert.equal(rows(empty).length, 0);
  assert.match(pageInfo(empty), /共 0 条/);
  assert.match(summaryText(empty), /共 0 条/);
  assert.equal(empty.node('settings-kb-audit-next').disabled, true);
  assert.equal(await empty.view.loadAuditPage({offset:20, limit:20}), true);
  assert.match(empty.node('settings-kb-audit-warning').textContent, /超出/);
  assert.match(pageInfo(empty), /offset 20.*total 0/);
  assert.equal(empty.node('settings-kb-audit-next').disabled, true);
  assert.equal(empty.node('settings-kb-audit-prev').disabled, false);
  assert.equal(auditCalls(empty).length, 2, 'zero-total out-of-range page must not auto jump');

  const changed = fixture(t, {auditHandler: params => params.offset === 0
    ? auditResponse(params, ordered(Array.from({length:20}, (_, index) => audit(700 + index))), 25)
    : auditResponse(params, [], 18)});
  await ready(changed);
  changed.node('settings-kb-audit-read').onclick();
  assert.equal(await waitFor(() => auditCalls(changed).length === 1 && rows(changed).length === 20), true);
  assert.equal(changed.node('settings-kb-audit-next').disabled, false);
  changed.node('settings-kb-audit-next').onclick();
  assert.equal(await waitFor(() => auditCalls(changed).length === 2), true);
  assert.equal(auditCalls(changed).at(-1).params.offset, 20);
  assert.equal(rows(changed).length, 0);
  assert.match(changed.node('settings-kb-audit-warning').textContent, /超出/);
  assert.match(pageInfo(changed), /offset 20.*total 18/);
  assert.equal(changed.node('settings-kb-audit-next').disabled, true);
  assert.equal(changed.node('settings-kb-audit-prev').disabled, false);
  assert.equal(auditCalls(changed).length, 2, 'out-of-range page must not auto jump');
});

test('offset 1,000,000 boundary is explicit and blocks next without an RPC', async t => {
  assert.equal(AUDIT_MAX_OFFSET, 1000000);
  assert.match(auditNextBoundary({offset:AUDIT_MAX_OFFSET, limit:50, total:AUDIT_MAX_OFFSET + 100}),
    /1000050/);
  assert.match(auditNextBoundary({offset:AUDIT_MAX_OFFSET, limit:50, total:AUDIT_MAX_OFFSET + 100}),
    /1000000/);
  assert.equal(auditNextBoundary({offset:AUDIT_MAX_OFFSET - 50, limit:50,
    total:AUDIT_MAX_OFFSET + 100}), '');
  assert.equal(auditNextBoundary({offset:0, limit:50, total:100}), '');
  const pageRows = ordered(Array.from({length:50}, (_, index) => audit(9000 + index)));
  const total = 1000100;
  const fixtureAtBoundary = fixture(t, {auditHandler: params => auditResponse(params, pageRows, total)});
  await ready(fixtureAtBoundary);
  assert.equal(await fixtureAtBoundary.view.loadAuditPage({offset:AUDIT_MAX_OFFSET, limit:50}), true);
  assert.equal(auditCalls(fixtureAtBoundary).length, 1);
  assert.equal(auditCalls(fixtureAtBoundary)[0].params.offset, AUDIT_MAX_OFFSET);
  assert.equal(rows(fixtureAtBoundary).length, 50);
  assert.equal(fixtureAtBoundary.node('settings-kb-audit-next').disabled, true);
  assert.match(pageInfo(fixtureAtBoundary), /1000001–1000050/);
  assert.match(pageInfo(fixtureAtBoundary), /1000050 超过 1000000 分页上限/);
  const callsBefore = auditCalls(fixtureAtBoundary).length;
  assert.equal(await fixtureAtBoundary.view.loadAuditPage({offset:AUDIT_MAX_OFFSET + 1, limit:50}), false,
    'offset above the hard maximum must be rejected locally');
  assert.equal(await fixtureAtBoundary.view.loadAuditPage({offset:0, limit:101}), false,
    'limit above 100 must be rejected locally');
  assert.equal(auditCalls(fixtureAtBoundary).length, callsBefore);
  assert.equal(fixtureAtBoundary.view.auditPageNext(), false);
  assert.equal(auditCalls(fixtureAtBoundary).length, callsBefore);
  assert.match(statusText(fixtureAtBoundary), /1000050 超过 1000000 分页上限/);
});

test('more than 200 rows paginate explicitly through 100-row pages without auto jumps', async t => {
  const all = ordered(Array.from({length:250}, (_, index) => audit(12000 + index)));
  const f250 = fixture(t, {auditHandler: params =>
    auditResponse(params, all.slice(params.offset, params.offset + params.limit), all.length)});
  await ready(f250);
  f250.node('settings-kb-audit-page-size').value = '100';
  f250.node('settings-kb-audit-page-size').onchange();
  f250.node('settings-kb-audit-read').onclick();
  assert.equal(await waitFor(() => rows(f250).length === 100), true);
  f250.node('settings-kb-audit-next').onclick();
  assert.equal(await waitFor(() => auditCalls(f250).length === 2), true);
  assert.equal(auditCalls(f250).at(-1).params.offset, 100);
  f250.node('settings-kb-audit-next').onclick();
  assert.equal(await waitFor(() => auditCalls(f250).length === 3), true);
  assert.equal(auditCalls(f250).at(-1).params.offset, 200);
  assert.equal(rows(f250).length, 50);
  assert.match(pageInfo(f250), /第 201–250 \/ 共 250 条/);
  assert.equal(f250.node('settings-kb-audit-next').disabled, true);
  assert.equal(auditCalls(f250).length, 3);
});

test('RPC/Grant errors clear the page and never auto grant, retry or fallback', async t => {
  const f = fixture(t, {auditHandler: () => { throw new Error('kb_grant_required: read grant missing'); }});
  await ready(f);
  const readsBefore = f.calls.filter(call => call.method === 'kb.audit.list').length;
  f.node('settings-kb-audit-read').onclick();
  assert.equal(await waitFor(() => statusText(f).includes('读取失败')), true);
  assert.equal(auditCalls(f).length, 1);
  assert.equal(rows(f).length, 0);
  assert.equal(section(f).getAttribute('data-audit-mode'), 'error');
  assert.equal(section(f).getAttribute('data-audit-complete'), 'degraded');
  assert.match(statusText(f), /没有自动重试、自动授权或自动回退/);
  assert.equal(f.calls.some(call => call.method.startsWith('grant.') && call.method !== 'grant.list'), false);
  for (let index = 0; index < 10; index++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(auditCalls(f).length, 1, 'error must not auto-retry');
  assert.equal(f.calls.filter(call => call.method === 'kb.audit.list').length, readsBefore + 1);
  f.node('settings-kb-audit-refresh').onclick();
  assert.equal(await waitFor(() => auditCalls(f).length === 2), true,
    'a user-initiated refresh is the only retry path');
});

test('deferred reload busy token disables audit controls and rejects audit RPC', async t => {
  let grantCalls = 0, release = null;
  const f = fixture(t, {auditHandler: params => auditResponse(params, [audit(1)]),
    grantHandler: () => {
      grantCalls++;
      if (grantCalls === 1) return {grants:[]};
      return new Promise(resolve => { release = () => resolve({grants:[]}); });
    }});
  await ready(f);
  const loading = f.view.load();
  assert.equal(f.view.isBusy(), true);
  for (const id of ['settings-kb-audit-read','settings-kb-audit-refresh','settings-kb-audit-prev',
    'settings-kb-audit-next','settings-kb-audit-page-size','settings-kb-audit-item-id',
    'settings-kb-audit-action']) {
    assert.equal(f.node(id).disabled, true, id + ' must be disabled while KB busy');
  }
  f.node('settings-kb-audit-read').onclick();
  for (let index = 0; index < 10; index++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(auditCalls(f).length, 0);
  assert.equal(typeof release, 'function');
  release();
  assert.equal(await loading, true);
  assert.equal(f.node('settings-kb-audit-read').disabled, false);
});

test('in-flight audit read disables controls; handlers and page-size change issue no extra RPC', async t => {
  let release = null;
  const f = fixture(t, {auditHandler: params => new Promise(resolve => {
    release = () => resolve(auditResponse(params, [audit(1)], 1));
  })});
  await ready(f);
  f.node('settings-kb-audit-read').onclick();
  assert.equal(await waitFor(() => typeof release === 'function'), true);
  for (const id of ['settings-kb-audit-read','settings-kb-audit-refresh','settings-kb-audit-prev',
    'settings-kb-audit-next','settings-kb-audit-page-size','settings-kb-audit-item-id',
    'settings-kb-audit-action']) {
    assert.equal(f.node(id).disabled, true, id + ' must be disabled while audit read is in flight');
  }
  const calls = auditCalls(f).length;
  f.node('settings-kb-audit-read').onclick();
  f.node('settings-kb-audit-refresh').onclick();
  f.node('settings-kb-audit-prev').onclick();
  f.node('settings-kb-audit-next').onclick();
  f.node('settings-kb-audit-page-size').value = '50';
  f.node('settings-kb-audit-page-size').onchange();
  for (let index = 0; index < 10; index++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(auditCalls(f).length, calls);
  assert.equal(f.node('settings-kb-audit-page-size').value, '20');
  release();
  assert.equal(await waitFor(() => rows(f).length === 1), true);
  assert.equal(auditCalls(f).length, calls);
  f.node('settings-kb-audit-refresh').onclick();
  assert.equal(await waitFor(() => auditCalls(f).length === calls + 1), true);
});

test('late audit responses are dropped after session, scope and capability changes', async t => {
  let release = null;
  const session = fixture(t, {auditHandler: params => new Promise(resolve => {
    release = () => resolve(auditResponse(params, [audit(1)], 1));
  })});
  await ready(session);
  session.node('settings-kb-audit-read').onclick();
  assert.equal(await waitFor(() => typeof release === 'function'), true);
  session.state.session = {id:'session-2'};
  session.view.syncSession(false);
  release();
  for (let index = 0; index < 40; index++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(rows(session).length, 0);
  assert.equal(session.view.auditState().page, null);
  assert.equal(section(session).getAttribute('data-audit-mode'), 'idle');
  assert.match(summaryText(session), /会话已变化/);
  assert.equal(auditCalls(session).length, 1);

  const scopeFixture = fixture(t, {auditHandler: params => new Promise(resolve => {
    release = () => resolve(auditResponse(params, [audit(2)], 1));
  })});
  await ready(scopeFixture);
  scopeFixture.node('settings-kb-audit-read').onclick();
  assert.equal(await waitFor(() => typeof release === 'function'), true);
  scopeFixture.node('settings-kb-scope').value = 'global';
  scopeFixture.node('settings-kb-scope').onchange();
  release();
  for (let index = 0; index < 40; index++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(rows(scopeFixture).length, 0);
  assert.equal(scopeFixture.view.auditState().page, null);
  assert.match(summaryText(scopeFixture), /scope 已变化/);
  assert.equal(auditCalls(scopeFixture).length, 1);

  const lost = fixture(t, {auditHandler: params => new Promise(resolve => {
    release = () => resolve(auditResponse(params, [audit(3)], 1));
  })});
  await ready(lost);
  lost.node('settings-kb-audit-read').onclick();
  assert.equal(await waitFor(() => typeof release === 'function'), true);
  lost.state.capabilities.delete(KB_AUDIT_QUERY);
  lost.view.render();
  release();
  for (let index = 0; index < 40; index++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(section(lost).hidden, true);
  assert.equal(rows(lost).length, 0);
  assert.equal(lost.view.auditState().page, null);
  assert.equal(lost.view.auditState().busy, false);
  assert.equal(auditCalls(lost).length, 1);
});

test('selecting another item neither changes audit filters nor triggers an audit query', async t => {
  const items = [makeItem(ROOT), makeItem(A)];
  const f = fixture(t, {items, auditHandler: params => auditResponse(params, [audit(1)], 1)});
  await ready(f);
  setInputs(f, {itemId:ROOT, action:'relation.create'});
  f.node('settings-kb-audit-read').onclick();
  assert.equal(await waitFor(() => rows(f).length === 1), true);
  const calls = auditCalls(f).length;
  assert.equal(await f.view.selectItem(A), true);
  assert.equal(auditCalls(f).length, calls, 'selection must never trigger audit query');
  assert.equal(f.node('settings-kb-audit-item-id').value, ROOT);
  assert.equal(f.node('settings-kb-audit-action').value, 'relation.create');
  assert.equal(rows(f).length, 1, 'independent audit page remains until an explicit action');
});

test('hostile actor/created_at are rendered as text and never create HTML nodes', async t => {
  const hostile = audit(1, {actor:'<img src=x onerror=alert(1)>' + '长'.repeat(400),
    created_at:'<script>window.smokeInjected=1</script>'});
  const f = fixture(t, {auditHandler: params => auditResponse(params, [hostile])});
  await ready(f);
  assert.equal(await read(f), true);
  assert.equal(await waitFor(() => rows(f).length === 1), true);
  const text = f.node('settings-kb-audits').textContent;
  assert.match(text, /<img src=x onerror=alert\(1\)>/);
  assert.match(text, /<script>window\.smokeInjected=1<\/script>/);
  assert.equal(descendants(f.node('settings-kb-audits')).some(node => node.tagName === 'IMG'), false);
  assert.equal(descendants(f.node('settings-kb-audits')).some(node => node.tagName === 'SCRIPT'), false);
  assert.ok(text.length < 4000);
});

test('index.html ordering/markup, capability independence and CSS hooks are present', async t => {
  const html = readFileSync(new URL('../../static/index.html', import.meta.url), 'utf8');
  const css = readFileSync(new URL('../../static/styles.css', import.meta.url), 'utf8');
  const review = html.indexOf('id="settings-kb-review-details"');
  const auditSection = html.indexOf('id="settings-kb-audit-details"');
  const search = html.indexOf('id="settings-kb-search-details"');
  assert.ok(review > 0 && auditSection > review && search > auditSection,
    'audit details must sit after proposal review and before search');
  assert.match(html, /kb\.audit\.list/);
  assert.match(html, /不展示 result_json、digest/);
  assert.equal(html.includes('settings-kb-audit-tab'), false, 'audit must not add a tab');
  for (const id of ['settings-kb-audit-details','settings-kb-audit-item-id','settings-kb-audit-action',
    'settings-kb-audit-page-size','settings-kb-audit-read','settings-kb-audit-refresh',
    'settings-kb-audit-prev','settings-kb-audit-next','settings-kb-audit-page-info',
    'settings-kb-audit-status','settings-kb-audit-warning','settings-kb-audit-summary',
    'settings-kb-audits']) {
    assert.match(html, new RegExp('id="' + id + '"'), id);
  }
  assert.equal(KB_CAPABILITIES.includes(KB_AUDIT_QUERY), false,
    'kb.audit.list is an independent capability and must not join KB_CAPABILITIES');
  assert.match(css, /\.settings-kb-audit-actions\{flex-wrap:wrap/);
});
