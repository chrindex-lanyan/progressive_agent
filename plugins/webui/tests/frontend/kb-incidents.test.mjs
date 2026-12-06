import test from 'node:test';
import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
import {Node,descendants} from './fake-dom.mjs';
import {createState} from '../../static/state.mjs';
import {createKbView as createKbViewBase,KB_CAPABILITIES} from '../../static/views/kb.mjs';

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
const D = '55555555-5555-4555-8555-555555555555';
const E = '66666666-6666-4666-8666-666666666666';
const CURRENT_EVIDENCE = '77777777-7777-4777-8777-777777777777';
const OTHER_EVIDENCE = '88888888-8888-4888-8888-888888888888';

function uuid(index) {
  return '00000000-0000-4000-8000-' + String(index).padStart(12, '0');
}
function makeRelation(index, from, to, direction = 'forward', type = 'causal', overrides = {}) {
  return {id:uuid(index), from_item_id:from, to_item_id:to, relation_type:type,
    direction, process_note:'process ' + index, structure_note:'structure ' + index,
    confidence:0.5, evidence_ids:[], created_at:'2026-11-04T00:00:00Z',
    updated_at:'2026-11-04T00:00:00Z', ...overrides};
}
function makeItem(id, relations, evidence = [], overrides = {}) {
  return {id, category_id:'cat-1', title:'Item ' + id.slice(0, 8), body:'body',
    process:'process', structure:'structure', relation_summary:'summary', status:'active',
    confidence:0.5, revision:1, tags:[], related_labels:[], created_at:'2026-11-04T00:00:00Z',
    updated_at:'2026-11-04T00:00:00Z', evidence, relations, ...overrides};
}
function summaryOf(item) {
  return {id:item.id, category_id:item.category_id, title:item.title, status:item.status,
    confidence:item.confidence, revision:item.revision, tags:[...item.tags],
    related_labels:[...item.related_labels], created_at:item.created_at, updated_at:item.updated_at};
}
function fixture(t, items, options = {}) {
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
  const calls = [], statuses = [];
  const byId = new Map(items.map(item => [item.id, item]));
  const rpc = {async call(method, params) {
    calls.push({method, params});
    if (method === 'grant.list') {
      const result = options.grantHandler?.(params);
      if (result !== undefined) return result;
      return {grants:[]};
    }
    if (method === 'kb.observe.summary') return {scope:params.scope, schema_version:6,
      limits:{}, usage:{used_bytes:1,limit_bytes:100,percent:1,warning:false,full:false},
      counts:{categories:1,tags:0,items:items.length,active_items:items.length,draft_items:0,
        evidence:items.reduce((sum, item) => sum + (Array.isArray(item.evidence) ? item.evidence.length : 0), 0),
        relations:items.reduce((sum, item) => sum + (Array.isArray(item.relations) ? item.relations.length : 0), 0),revisions:0},
      warnings:[], capabilities:KB_CAPABILITIES};
    if (method === 'kb.category.list') return {scope:params.scope,
      categories:[{id:'cat-1',parent_id:null,name:'Cat',depth:1,revision:1}]};
    if (method === 'kb.tag.list') return {scope:params.scope,tags:[]};
    if (method === 'kb.item.list') return {scope:params.scope,total:items.length,offset:0,
      limit:50,items:items.map(summaryOf)};
    if (method === 'kb.item.get') {
      const item = byId.get(params.id);
      if (!item) throw new Error('missing item');
      if (options.getHandler) {
        const result = options.getHandler(params, item);
        if (result !== undefined) return result;
      }
      return {scope:params.scope,item};
    }
    if (method === 'kb.relation.delete') {
      if (options.deleteHandler) return options.deleteHandler(params);
      const item = items.find(entry => Array.isArray(entry.relations)
        && entry.relations.some(rel => rel.id === params.relation_id));
      if (item) item.relations = item.relations.filter(rel => rel.id !== params.relation_id);
      return {scope:params.scope,deleted:true,relation_id:params.relation_id};
    }
    if (method === 'kb.item.delete') return {scope:params.scope,deleted:true,id:params.id};
    if (method === 'kb.relation.list') throw new Error('incident list must not call kb.relation.list');
    throw new Error('unexpected RPC ' + method);
  }};
  const view = createKbView(state, {rpc, onStatus:(message, kind) => statuses.push({message, kind})});
  return {state, calls, statuses, node, view};
}
async function ready(f, id = ROOT) {
  assert.equal(await f.view.load(), true);
  assert.equal(await f.view.selectItem(id), true);
}
function rows(f) { return f.node('settings-kb-relations').children; }
function dataRows(f) {
  return rows(f).filter(row => row.getAttribute('data-logical-role'));
}
function buttons(f) {
  return descendants(f.node('settings-kb-relations')).filter(node => node.tagName === 'BUTTON');
}
function summary(f) { return f.node('settings-kb-incident-summary').textContent; }
function warning(f) { return f.node('settings-kb-incident-warning'); }
function incident(f) { return f.node('settings-kb-incidents'); }
async function waitFor(predicate, turns = 120) {
  for (let index = 0; index < turns; index++) {
    if (predicate()) return true;
    await new Promise(resolve => setTimeout(resolve, 0));
  }
  return false;
}
function setConfirm(t, value = true) {
  const original = globalThis.confirm;
  globalThis.confirm = () => value;
  t.after(() => {
    if (original === undefined) delete globalThis.confirm;
    else globalThis.confirm = original;
  });
}

test('incident list exposes the full storage/logical matrix without ambiguous arrows or duplicate rows', async t => {
  const relations = [
    makeRelation(1, ROOT, A, 'forward', 'causal'),
    makeRelation(2, B, ROOT, 'forward', 'composition'),
    makeRelation(3, C, ROOT, 'reverse', 'dependency'),
    makeRelation(4, ROOT, D, 'reverse', 'association'),
    makeRelation(5, E, ROOT, 'bidirectional', 'evolution'),
  ];
  const before = JSON.stringify(relations);
  const item = makeItem(ROOT, relations);
  const f = fixture(t, [item]);
  await ready(f);
  assert.equal(dataRows(f).length, 5);
  assert.equal(JSON.stringify(relations), before, 'selected.relations must not be sorted or mutated');
  assert.equal(rows(f).filter(row => row.getAttribute('data-relation-id')).length, 5);
  const get = id => rows(f).find(row => row.getAttribute('data-relation-id') === uuid(id));
  assert.equal(get(1).getAttribute('data-storage-role'), 'outgoing');
  assert.equal(get(1).getAttribute('data-logical-role'), 'outgoing');
  assert.equal(get(1).getAttribute('data-other-item-id'), A);
  assert.equal(get(2).getAttribute('data-storage-role'), 'incoming');
  assert.equal(get(2).getAttribute('data-logical-role'), 'incoming');
  assert.equal(get(2).getAttribute('data-other-item-id'), B);
  assert.equal(get(3).getAttribute('data-storage-role'), 'incoming');
  assert.equal(get(3).getAttribute('data-logical-role'), 'outgoing');
  assert.equal(get(3).getAttribute('data-other-item-id'), C);
  assert.equal(get(4).getAttribute('data-storage-role'), 'outgoing');
  assert.equal(get(4).getAttribute('data-logical-role'), 'incoming');
  assert.equal(get(4).getAttribute('data-other-item-id'), D);
  assert.equal(get(5).getAttribute('data-storage-role'), 'incoming');
  assert.equal(get(5).getAttribute('data-logical-role'), 'bidirectional');
  assert.equal(get(5).getAttribute('data-other-item-id'), E);
  assert.match(get(3).textContent, /逻辑方向：.*→/);
  assert.match(get(5).textContent, /↔/);
  assert.equal(incident(f).getAttribute('data-incident-source'), 'kb.item.get');
  assert.equal(incident(f).getAttribute('data-incident-returned'), '5');
  assert.equal(incident(f).getAttribute('data-incident-complete'), 'snapshot');
  assert.match(summary(f), /5 条关系/);
  assert.match(summary(f), /存储：出边 2 · 入边 3/);
  assert.match(summary(f), /逻辑：出边 2 · 入边 2 · 双向 1/);
  assert.match(summary(f), /未达 200 条上限/);
  assert.equal(warning(f).hidden, true);
  assert.equal(f.calls.some(call => call.method === 'kb.relation.list'), false);
  assert.deepEqual(rows(f).map(row => row.getAttribute('data-relation-id')),
    [uuid(1),uuid(2),uuid(3),uuid(4),uuid(5)], 'server order is preserved');
});

test('empty array is a true empty snapshot while missing/non-array relations is degraded', async t => {
  const empty = fixture(t, [makeItem(ROOT, [])]);
  await ready(empty);
  assert.equal(dataRows(empty).length, 0);
  assert.equal(rows(empty).length, 1, 'empty snapshot gets one non-data empty row');
  assert.equal(incident(empty).getAttribute('data-incident-complete'), 'snapshot');
  assert.match(summary(empty), /0 条关系/);
  assert.match(summary(empty), /无直接关系/);
  assert.match(summary(empty), /未达 200 条上限/);

  const missingItem = makeItem(ROOT, []);
  delete missingItem.relations;
  const missing = fixture(t, [missingItem]);
  await ready(missing);
  assert.equal(dataRows(missing).length, 0);
  assert.equal(rows(missing).length, 0);
  assert.equal(incident(missing).getAttribute('data-incident-complete'), 'degraded');
  assert.match(summary(missing), /未提供 relations 数组|degraded/);
  assert.equal(warning(missing).hidden, false);
  assert.match(warning(missing).textContent, /不能声称没有关系|缺少 relations/);

  const nonArrayItem = makeItem(ROOT, []);
  nonArrayItem.relations = {not:'an array'};
  const nonArray = fixture(t, [nonArrayItem]);
  await ready(nonArray);
  assert.equal(rows(nonArray).length, 0);
  assert.equal(incident(nonArray).getAttribute('data-incident-complete'), 'degraded');
  assert.match(summary(nonArray), /未提供 relations 数组|degraded/);
});

test('self, wrong endpoint and unknown direction rows are unavailable with no normal hooks or delete', async t => {
  const relations = [
    makeRelation(1, ROOT, ROOT, 'forward', 'causal', {process_note:'self note'}),
    makeRelation(2, A, B, 'forward', 'causal'),
    makeRelation(3, ROOT, C, 'sideways', 'causal'),
    makeRelation(4, ROOT, D, 'forward', 'causal'),
  ];
  const f = fixture(t, [makeItem(ROOT, relations)]);
  await ready(f);
  assert.equal(rows(f).length, 4);
  assert.equal(rows(f).filter(row => row.getAttribute('data-storage-role')).length, 1,
    'only the valid outgoing row gets normal logical hooks');
  const unavailable = rows(f).filter(row => row.getAttribute('data-logical-role') === 'unavailable');
  assert.equal(unavailable.length, 3);
  for (const row of unavailable) {
    assert.equal(row.getAttribute('data-storage-role'), null);
    assert.equal(row.getAttribute('data-other-item-id'), null);
    assert.equal(row.getAttribute('data-stored-from'), null);
    assert.equal(descendants(row).some(node => node.tagName === 'BUTTON'), false);
    assert.match(row.textContent, /不可用/);
  }
  assert.match(unavailable[0].textContent, /自环/);
  assert.match(unavailable[1].textContent, /不是该关系的端点/);
  assert.match(unavailable[2].textContent, /direction 未知/);
  assert.equal(buttons(f).length, 1, 'only valid rows have delete');
  assert.match(summary(f), /不可用 3/);
  assert.equal(warning(f).hidden, false);
});

test('199 rows are snapshot, 200 are possible truncation, 201 fail closed', async t => {
  const many = length => Array.from({length}, (_, index) => makeRelation(1000 + index, ROOT, uuid(100000 + index), 'forward', 'causal'));
  for (const [length, complete, rowCount] of [[199,'snapshot',199],[200,'possible_truncated',200],[201,'degraded',0]]) {
    const f = fixture(t, [makeItem(ROOT, many(length))]);
    await ready(f);
    assert.equal(incident(f).getAttribute('data-incident-returned'), String(length));
    assert.equal(incident(f).getAttribute('data-incident-complete'), complete, 'length ' + length);
    assert.equal(dataRows(f).length, rowCount, 'length ' + length);
    if (length === 200) {
      assert.equal(warning(f).hidden, false);
      assert.match(warning(f).textContent, /可能截断/);
      assert.match(summary(f), /可能截断/);
    }
    if (length === 201) {
      assert.equal(rows(f).length, 0);
      assert.match(summary(f), /fail closed/);
      assert.equal(buttons(f).length, 0);
    }
  }
});

test('duplicate relation IDs fail the projection closed with no rows or delete buttons', async t => {
  const f = fixture(t, [makeItem(ROOT, [
    makeRelation(1, ROOT, A), makeRelation(1, ROOT, B),
  ])]);
  await ready(f);
  assert.equal(incident(f).getAttribute('data-incident-returned'), '2');
  assert.equal(incident(f).getAttribute('data-incident-complete'), 'degraded');
  assert.equal(rows(f).length, 0);
  assert.equal(buttons(f).length, 0);
  assert.match(warning(f).textContent, /重复 relation id/);
  assert.match(summary(f), /fail closed/);
});

test('evidence mapping distinguishes empty, missing and non-array evidence_ids without inventing details', async t => {
  const relation = makeRelation(1, A, ROOT, 'forward', 'causal',
    {evidence_ids:[CURRENT_EVIDENCE, OTHER_EVIDENCE]});
  const empty = makeRelation(2, A, ROOT, 'forward', 'causal', {evidence_ids:[]});
  const missing = makeRelation(3, A, ROOT, 'forward', 'causal');
  delete missing.evidence_ids;
  const nonArray = makeRelation(4, A, ROOT, 'forward', 'causal', {evidence_ids:'not-an-array'});
  const evidence = [{id:CURRENT_EVIDENCE,item_id:ROOT,kind:'manual',locator:'current-locator',
    excerpt:'current excerpt',captured_at:'2026-11-04T00:00:00Z',created_at:'2026-11-04T00:00:00Z'}];
  const f = fixture(t, [makeItem(ROOT, [relation, empty, missing, nonArray], evidence)]);
  await ready(f);
  const rowById = id => rows(f).find(row => row.getAttribute('data-relation-id') === uuid(id));
  const text = rowById(1).textContent;
  assert.match(text, /current-locator/);
  assert.match(text, /current excerpt/);
  assert.match(text, new RegExp(OTHER_EVIDENCE + '.*未在当前条目 evidence 中内联'));
  assert.doesNotMatch(text, /other-locator|other excerpt/);
  assert.match(rowById(2).textContent, /无 evidence ID/);
  assert.doesNotMatch(rowById(2).textContent, /evidence IDs 不可得/);
  for (const id of [3, 4]) {
    assert.match(rowById(id).textContent, /evidence IDs 不可得/);
    assert.doesNotMatch(rowById(id).textContent, /无 evidence ID/);
  }
});

test('hostile and long incident text stays text, clips notes and has no HTML nodes', async t => {
  const notes = '<img src=x onerror=alert(1)>' + '长'.repeat(5000);
  const other = makeItem(A, [], [], {title:'<script>alert(2)</script>'});
  const relation = makeRelation(1, ROOT, A, 'forward', 'causal',
    {process_note:notes, structure_note:'</li><b>bad</b>'});
  const f = fixture(t, [makeItem(ROOT, [relation]), other]);
  await ready(f);
  const text = f.node('settings-kb-relations').textContent;
  assert.match(text, /<img src=x onerror=alert\(1\)>/);
  assert.match(text, /<script>alert\(2\)<\/script>/);
  assert.ok(text.length < 12000, 'long notes are clipped');
  assert.equal(descendants(f.node('settings-kb-relations')).some(node => ['IMG','SCRIPT','B'].includes(node.tagName)), false);
  const css = readFileSync(new URL('../../static/styles.css', import.meta.url), 'utf8');
  assert.match(css, /#settings-kb-incidents/);
  assert.match(css, /#settings-kb-relations \.settings-kb-incident-row\{[^}]*overflow-wrap:anywhere/);
});

test('rendering has no extra item.get/relation.list RPC and does not mutate selected.relations', async t => {
  const relations = [makeRelation(1, ROOT, A), makeRelation(2, B, ROOT)];
  const item = makeItem(ROOT, relations);
  const f = fixture(t, [item]);
  await ready(f);
  const before = f.calls.length;
  const beforeRelations = JSON.stringify(relations);
  f.view.render();
  assert.equal(f.calls.length, before, 'render must not call any RPC');
  assert.equal(JSON.stringify(relations), beforeRelations);
  assert.equal(item.relations, relations);
  assert.equal(f.calls.some(call => call.method === 'kb.relation.list'), false);
});

test('selection/scope/session/clear clear stale incident DOM and delayed item.get cannot install it', async t => {
  const itemA = makeItem(ROOT, [makeRelation(1, ROOT, A, 'forward', 'causal', {process_note:'A only'})]);
  const itemB = makeItem(A, [makeRelation(2, A, B, 'forward', 'causal', {process_note:'B only'})]);
  let releaseB;
  const f = fixture(t, [itemA, itemB], {
    getHandler: params => params.id === A ? new Promise(resolve => { releaseB = resolve; }) : undefined,
  });
  await ready(f, ROOT);
  assert.match(f.node('settings-kb-relations').textContent, /A only/);
  const pending = f.view.selectItem(A);
  await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(rows(f).length, 0, 'new selection clears old incident DOM before response');
  f.state.session = {id:'session-2'};
  f.view.syncSession(false);
  releaseB({scope:'workspace',item:{...itemB,tags:[],relatedLabels:[]}});
  assert.equal(await pending, false);
  assert.equal(rows(f).length, 0);
  assert.equal(incident(f).getAttribute('data-incident-complete'), 'degraded');

  f.state.session = {id:'session-1'};
  f.view.clear();
  assert.equal(rows(f).length, 0);
  assert.equal(incident(f).getAttribute('data-incident-complete'), 'degraded');

  assert.equal(await f.view.selectItem(ROOT), true);
  assert.match(f.node('settings-kb-relations').textContent, /A only/);
  f.node('settings-kb-scope').value = 'global';
  f.node('settings-kb-scope').onchange();
  await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(rows(f).length, 0, 'scope change clears the incident snapshot');
  assert.equal(incident(f).getAttribute('data-incident-complete'), 'degraded');
  assert.equal(f.calls.some(call => call.method === 'kb.relation.list'), false);

  const denied = fixture(t, [makeItem(ROOT, [makeRelation(9, ROOT, A)])], {
    getHandler: () => { throw Object.assign(new Error('denied'), {data:{scope:'workspace',code:'kb_grant_required'}}); },
  });
  assert.equal(await denied.view.load(), true);
  assert.equal(await denied.view.selectItem(ROOT), false);
  assert.equal(rows(denied).length, 0);
  assert.equal(incident(denied).getAttribute('data-incident-complete'), 'degraded');
});


test('valid row delete uses the existing button, correct wire params, fresh item.get and removes the row', async t => {
  const relation = makeRelation(1, ROOT, A, 'forward', 'causal');
  const item = makeItem(ROOT, [relation]);
  const f = fixture(t, [item]);
  setConfirm(t, true);
  await ready(f);
  const deleteButton = buttons(f).find(node => node.textContent === '删除关系');
  assert.ok(deleteButton);
  const itemGetsBefore = f.calls.filter(call => call.method === 'kb.item.get').length;
  deleteButton.onclick();
  assert.equal(await waitFor(() => f.calls.some(call => call.method === 'kb.relation.delete')), true);
  assert.equal(await waitFor(() => f.statuses.some(status => /关系已删除/.test(status.message))), true);
  const removal = f.calls.find(call => call.method === 'kb.relation.delete');
  assert.equal(removal.params.scope, 'workspace');
  assert.equal(removal.params.relation_id, relation.id);
  assert.equal(f.calls.filter(call => call.method === 'kb.item.get').length, itemGetsBefore + 1);
  assert.equal(f.calls.some(call => call.method === 'kb.relation.list'), false);
  assert.equal(f.statuses.some(status => /关系已删除/.test(status.message)), true);
  assert.equal(dataRows(f).length, 0);
});

test('deferred relation delete after session change does not refresh old detail, show success or install old rows', async t => {
  let releaseDelete = null;
  const relation = makeRelation(1, ROOT, A, 'forward', 'causal');
  const f = fixture(t, [makeItem(ROOT, [relation])], {
    deleteHandler: params => new Promise(resolve => {
      releaseDelete = () => resolve({scope:params.scope, deleted:true, relation_id:params.relation_id});
    }),
  });
  setConfirm(t, true);
  await ready(f);
  const itemGetsBefore = f.calls.filter(call => call.method === 'kb.item.get').length;
  buttons(f).find(node => node.textContent === '删除关系').onclick();
  assert.equal(await waitFor(() => typeof releaseDelete === 'function'), true);
  f.state.session = {id:'session-2'};
  f.view.syncSession(false);
  releaseDelete();
  for (let index = 0; index < 30; index++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(f.calls.filter(call => call.method === 'kb.item.get').length, itemGetsBefore,
    'stale delete must not refresh the old target');
  assert.equal(f.statuses.some(status => /关系已删除/.test(status.message)), false,
    'stale delete must not show success');
  assert.equal(dataRows(f).length, 0, 'old incident rows must stay cleared');
  assert.equal(f.view.isBusy(), false, 'stale delete releases its own busy token when no newer operation owns busy');
  assert.equal(f.calls.some(call => call.method === 'kb.relation.list'), false);
});

test('selected detail title wins over an older current-page summary for the same item', async t => {
  const relation = makeRelation(1, ROOT, A, 'forward', 'causal');
  const item = makeItem(ROOT, [relation], [], {title:'Stale summary title'});
  const f = fixture(t, [item], {
    getHandler: params => params.id === ROOT
      ? {scope:'workspace', item:{...item, title:'Fresh detail title'}}
      : undefined,
  });
  await ready(f);
  const text = rows(f)[0].textContent;
  assert.match(text, /Fresh detail title/);
  assert.doesNotMatch(text, /Stale summary title/);
});


test('deferred relation delete after scope change stays stale and preserves the new scope load busy owner', async t => {
  let releaseDelete = null, releaseLoad = null, holdLoad = false;
  const f = fixture(t, [makeItem(ROOT, [makeRelation(1, ROOT, A)])], {
    deleteHandler: params => new Promise(resolve => {
      releaseDelete = () => resolve({scope:params.scope, deleted:true, relation_id:params.relation_id});
    }),
    grantHandler: () => {
      if (!holdLoad) return undefined;
      return new Promise(resolve => { releaseLoad = () => resolve({grants:[]}); });
    },
  });
  setConfirm(t, true);
  await ready(f);
  const itemGetsBefore = f.calls.filter(call => call.method === 'kb.item.get').length;
  buttons(f).find(node => node.textContent === '删除关系').onclick();
  assert.equal(await waitFor(() => typeof releaseDelete === 'function'), true);
  holdLoad = true;
  f.node('settings-kb-scope').value = 'global';
  f.node('settings-kb-scope').onchange();
  assert.equal(await waitFor(() => typeof releaseLoad === 'function'), true,
    'scope change must start a fresh load instead of skipping it behind the old delete');
  releaseDelete();
  for (let index = 0; index < 5; index++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(f.view.isBusy(), true, 'stale delete must not clear the new scope load busy owner');
  assert.equal(f.calls.filter(call => call.method === 'kb.item.get').length, itemGetsBefore);
  assert.equal(f.statuses.some(status => /关系已删除/.test(status.message)), false);
  releaseLoad();
  assert.equal(await waitFor(() => !f.view.isBusy() && f.view.isLoaded()), true);
  assert.equal(f.calls.some(call => call.method === 'kb.observe.summary' && call.params.scope === 'global'), true,
    'the new scope must actually finish loading');
  assert.equal(dataRows(f).length, 0);
  assert.equal(f.calls.some(call => call.method === 'kb.relation.list'), false);
});

test('current-context relation delete error preserves the error and the still-active rows', async t => {
  const f = fixture(t, [makeItem(ROOT, [makeRelation(1, ROOT, A)])], {
    deleteHandler: () => { throw Object.assign(new Error('delete denied'), {data:{scope:'workspace',code:'kb_forbidden'}}); },
  });
  setConfirm(t, true);
  await ready(f);
  const itemGetsBefore = f.calls.filter(call => call.method === 'kb.item.get').length;
  buttons(f).find(node => node.textContent === '删除关系').onclick();
  assert.equal(await waitFor(() => f.statuses.some(status => /delete denied/.test(status.message))), true);
  assert.equal(f.statuses.some(status => /关系已删除/.test(status.message)), false);
  assert.equal(f.calls.filter(call => call.method === 'kb.item.get').length, itemGetsBefore);
  assert.equal(dataRows(f).length, 1);
  assert.equal(f.calls.some(call => call.method === 'kb.relation.list'), false);
});

test('item delete clears incident context and leaves no old incident rows', async t => {
  const item = makeItem(ROOT, [makeRelation(1, ROOT, A, 'forward', 'causal')]);
  const f = fixture(t, [item]);
  setConfirm(t, true);
  await ready(f);
  assert.equal(dataRows(f).length, 1);
  f.node('settings-kb-item-delete').onclick();
  assert.equal(await waitFor(() => f.calls.some(call => call.method === 'kb.item.delete')), true);
  assert.equal(await waitFor(() => dataRows(f).length === 0), true);
  assert.equal(incident(f).getAttribute('data-incident-complete'), 'degraded');
  assert.equal(f.node('settings-kb-item-detail').hidden, true);
});

test('HTML and CSS expose stable incident hooks, wrappers and 438-safe text layout', () => {
  const html = readFileSync(new URL('../../static/index.html', import.meta.url), 'utf8');
  for (const id of ['settings-kb-incidents','settings-kb-incident-summary','settings-kb-incident-warning','settings-kb-relations']) {
    assert.match(html, new RegExp('id="' + id + '"'));
  }
  assert.match(html, /data-incident-source="kb\.item\.get"/);
  assert.match(html, /data-incident-returned="0"/);
  assert.match(html, /data-incident-complete="degraded"/);
  assert.match(html, /<h5 id="settings-kb-incidents-title">直接关系<\/h5>/);
  const css = readFileSync(new URL('../../static/styles.css', import.meta.url), 'utf8');
  assert.match(css, /@media\(max-width:700px\)\{[\s\S]*settings-kb-incidents/);
});

test('a failed selection leaves no stale incident rows', async t => {
  const itemA = makeItem(ROOT, [makeRelation(1, ROOT, A, 'forward', 'causal', {process_note:'old A'})]);
  const itemB = makeItem(A, [makeRelation(2, A, B, 'forward', 'causal', {process_note:'new B'})]);
  const f = fixture(t, [itemA, itemB], {
    getHandler: params => {
      if (params.id === A) throw Object.assign(new Error('item.get failed'), {data:{scope:'workspace',code:'kb_item_not_found'}});
      return undefined;
    },
  });
  await ready(f, ROOT);
  assert.match(f.node('settings-kb-relations').textContent, /old A/);
  assert.equal(await f.view.selectItem(A), false);
  assert.equal(rows(f).length, 0);
  assert.equal(incident(f).getAttribute('data-incident-complete'), 'degraded');
  assert.match(summary(f), /读取失败|旧关系快照/);
});
