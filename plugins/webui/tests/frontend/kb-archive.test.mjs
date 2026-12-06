import test from 'node:test';
import assert from 'node:assert/strict';
import {Node,descendants} from './fake-dom.mjs';
import {createState} from '../../static/state.mjs';
import {createKbView as createKbViewBase,KB_CAPABILITIES,KB_SCOPE_ARCHIVE} from '../../static/views/kb.mjs';

// These KB suites exercise workspace operations; request that scope explicitly now that the UI defaults to global.
const createKbView = (state, options) => {
  const view = createKbViewBase(state, options);
  view.selectScope('workspace');
  return view;
};

const UUID = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;
const FULL_CAPS = [...KB_CAPABILITIES, 'kb.proposals', 'kb.review', 'kb.merge', 'kb.merge.apply',
  'kb.export', 'kb.audit.list', KB_SCOPE_ARCHIVE];

function fixture(t, caps = FULL_CAPS, {initialArchived = false, recordArchive = false} = {}) {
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
  let confirmed = true;
  globalThis.confirm = () => confirmed;
  t.after(() => {
    if (originalDocument) Object.defineProperty(globalThis, 'document', originalDocument); else delete globalThis.document;
    if (originalConfirm) Object.defineProperty(globalThis, 'confirm', originalConfirm); else delete globalThis.confirm;
  });
  const state = createState();
  state.authenticated = true;
  state.session = {id:'session-1'};
  state.capabilities = new Set(caps);
  const calls = [];
  const statuses = [];
  let archived = initialArchived;
  let operationArchived = initialArchived;
  let summaryError = null;
  let summaryAfterOperation = null;
  let archiveError = null;
  let archiveErrorAfterCommit = false;
  let archiveDeferred = null;
  let operationIdOverride = null;
  const item = {id:'item-1',category_id:'cat-1',title:'Item',body:'body',process:'p',structure:'s',
    relation_summary:'r',status:'active',confidence:0.5,revision:2,tags:['tag-1'],
    related_labels:[],evidence:[],relations:[],revisions:[]};
  const handler = (method, params) => {
    if (method === 'grant.list') return {grants:[]};
    if (method === 'kb.observe.summary') {
      if (summaryError) throw summaryError;
      return {
      scope:params.scope, schema_version:6, limits:{}, warnings:[],
      usage:{used_bytes:1,limit_bytes:100,percent:1,warning:false,full:false},
      counts:{categories:1,tags:1,items:1,active_items:1,draft_items:0,evidence:0,relations:0,revisions:0},
      capabilities:KB_CAPABILITIES, proposal_candidate_fields:['evidence','relations'],
      merge_update_modes:['conservative_v1'], archived, record_archive_v1:recordArchive,
      };
    }
    if (method === 'kb.category.list') return {scope:params.scope,categories:[{id:'cat-1',parent_id:null,name:'Cat',depth:1,revision:1}]};
    if (method === 'kb.tag.list') return {scope:params.scope,tags:[{id:'tag-1',name:'Tag',revision:1}]};
    if (method === 'kb.item.list') {
      const items = (params.archived_only ? item.archived : !item.archived || params.include_archived) ? [{...item}] : [];
      return {scope:params.scope,total:items.length,offset:0,limit:50,items};
    }
    if (method === 'kb.item.archive' && recordArchive) {
      item.archived = true; item.revision += 1;
      return {scope:params.scope,id:item.id,archived:true,revision:item.revision};
    }
    if (method === 'kb.item.get') return {scope:params.scope,item:{...item,tags:[...item.tags]}};
    if (method === 'kb.proposal.list') return {scope:params.scope,total:0,offset:0,limit:20,proposals:[]};
    if (method === 'kb.audit.list') return {scope:params.scope,total:2,offset:0,limit:20,audits:[
      {id:'00000000-0000-4000-8000-000000000001',operation_id:null,item_id:null,
       action:'scope.archive',actor:'ui',created_at:'2026-11-04T00:00:01Z'},
      {id:'00000000-0000-4000-8000-000000000002',operation_id:null,item_id:null,
       action:'scope.restore',actor:'ui',created_at:'2026-11-04T00:00:00Z'},
    ]};
    if (method === 'kb.scope.archive' || method === 'kb.scope.restore') {
      if (archiveDeferred) return archiveDeferred.promise;
      if (archiveError) throw archiveError;
      const next = method === 'kb.scope.archive';
      const changed = next !== operationArchived;
      operationArchived = next;
      archived = summaryAfterOperation === null ? next : summaryAfterOperation;
      if (archiveErrorAfterCommit) throw new Error('transport lost after commit');
      return {scope:'workspace', archived:next, changed,
        operation_id:operationIdOverride ?? params.operation_id ?? null};
    }
    const sourceScopeId = '00000000-0000-4000-8000-0000000000e1';
    const targetScopeId = '00000000-0000-4000-8000-0000000000e2';
    const jobId = '00000000-0000-4000-8000-0000000000e3';
    const job = {id:jobId, scope:'workspace', source_scope:'workspace', target_scope:'global',
      source_scope_id:sourceScopeId, target_scope_id:targetScopeId,
      plan_digest:'a'.repeat(64), source_digest:'b'.repeat(64), target_digest:'c'.repeat(64),
      status:'planned', revision:1, counts:{items:0}, selection:{active_only:true,item_ids:[]},
      conflicts:[], error:null};
    if (method === 'kb.merge.preview') return {scope:'workspace', source_scope:'workspace',
      target_scope:'global', source_scope_id:sourceScopeId, target_scope_id:targetScopeId,
      source_digest:'b'.repeat(64), source_snapshot:{}, counts:{items:0},
      excluded:{drafts:0,pending_proposals:0}, selection:{active_only:true,item_ids:[]},
      busy:{busy:false,authoritative:false,active_runs:0,unconsumed_inputs:0},
      capacity:{used_bytes:0,limit_bytes:1,percent:0}};
    if (method === 'kb.merge.list') return {scope:'workspace', source_scope:'workspace',
      target_scope:'global', source_scope_id:sourceScopeId, target_scope_id:targetScopeId,
      jobs:[job], total:1};
    if (method === 'kb.merge.get') return {scope:'workspace', source_scope:'workspace',
      target_scope:'global', source_scope_id:sourceScopeId, target_scope_id:targetScopeId,
      job:{...job,units:[],mappings:[]}};
    if (method === 'kb.merge.plan') return {scope:'workspace', source_scope:'workspace',
      target_scope:'global', source_scope_id:sourceScopeId, target_scope_id:targetScopeId,
      job:{...job,units:[],mappings:[]}, plan_digest:'a'.repeat(64),
      source_digest:'b'.repeat(64), target_digest:'c'.repeat(64),
      source_snapshot:{}, target_snapshot:{digest:'c'.repeat(64),counts:{items:0,relations:0}},
      counts:{items:0,categories:0,tags:0,evidence:0,relations:0,units:0,mappings:0},
      selection:{active_only:true,item_ids:[]}, excluded:{drafts:0,pending_proposals:0},
      busy:{busy:false,authoritative:false,active_runs:0,unconsumed_inputs:0},
      conflicts:[], units:[], mappings:[]};
    throw new Error('unexpected ' + method);
  };
  const rpc = {async call(method, params) { calls.push({method, params}); return handler(method, params); }};
  const view = createKbView(state, {rpc, onStatus:(value, kind) => statuses.push({value, kind})});
  return {
    state, rpc, calls, statuses, node, nodes, view,
    setConfirmed:value => { confirmed = value; },
    setArchived:value => { archived = value; operationArchived = value; },
    setSummaryArchived:value => { archived = value; },
    setSummaryAfterOperation:value => { summaryAfterOperation = value; },
    setSummaryError:value => { summaryError = value; },
    setArchiveError:value => { archiveError = value; },
    setArchiveErrorAfterCommit:value => { archiveErrorAfterCommit = value; },
    setOperationIdOverride:value => { operationIdOverride = value; },
    deferArchive:() => {
      let resolve, reject;
      const promise = new Promise((res, rej) => { resolve = res; reject = rej; });
      archiveDeferred = {promise, resolve, reject};
      return archiveDeferred;
    },
    releaseArchive:value => { if (archiveDeferred) archiveDeferred.resolve(value); archiveDeferred = null; },
    archiveCalls: () => calls.filter(call => call.method === 'kb.scope.archive' || call.method === 'kb.scope.restore'),
    archived: () => archived,
  };
}

async function settle() { for (let i = 0; i < 60; i++) await new Promise(resolve => setTimeout(resolve, 0)); }
async function until(predicate, label='condition') {
  for (let i = 0; i < 80; i++) { if (predicate()) return; await new Promise(resolve => setTimeout(resolve, 0)); }
  assert.fail('timed out waiting for ' + label);
}

function writeActionIds() {
  return ['settings-kb-category-create','settings-kb-category-rename','settings-kb-category-move',
    'settings-kb-tag-create','settings-kb-tag-rename','settings-kb-tag-delete',
    'settings-kb-item-create','settings-kb-item-import-btn','settings-kb-evidence-add',
    'settings-kb-relation-create','settings-kb-proposal-create'];
}
function readActionIds() {
  return ['settings-kb-refresh','settings-kb-item-filter-apply','settings-kb-search',
    'settings-kb-review-refresh','settings-kb-audit-read','settings-kb-export-options',
    'settings-kb-merge-preview','settings-kb-merge-refresh','settings-kb-merge-refresh-job'];
}

test('archive controls are gated by independent capability and absent on old Core', async t => {
  assert.equal(KB_CAPABILITIES.includes(KB_SCOPE_ARCHIVE), false);
  const old = fixture(t, KB_CAPABILITIES, {initialArchived:false});
  assert.equal(await old.view.load(), true);
  assert.equal(old.view.archiveState().capability, false);
  assert.equal(old.view.archiveState().archived, false);
  assert.equal(old.node('settings-kb-archive-actions').hidden, true);
  assert.equal(old.node('settings-kb-archive-banner').hidden, true);
  assert.equal(old.node('settings-kb-item-create').disabled, false);

  const f = fixture(t);
  assert.equal(await f.view.load(), true);
  assert.equal(f.view.archiveState().capability, true);
  assert.equal(f.view.archiveState().archived, false);
  assert.equal(f.node('settings-kb-archive-actions').hidden, false);
  assert.equal(f.node('settings-kb-archive-banner').hidden, true);
  assert.equal(f.node('settings-kb-archive').hidden, false);
  assert.equal(f.node('settings-kb-restore').hidden, true);
  f.setConfirmed(false);
  f.node('settings-kb-archive').onclick();
  await settle();
  assert.equal(f.archiveCalls().length, 0);
  assert.match(f.node('settings-kb-archive-status').textContent, /已取消/);

  f.node('settings-kb-scope').value = 'global';
  f.node('settings-kb-scope').onchange();
  await until(() => !f.view.isBusy(), 'global scope load');
  assert.equal(f.node('settings-kb-archive-actions').hidden, true);
  assert.equal(f.node('settings-kb-archive-banner').hidden, true);
  assert.equal(f.archiveCalls().length, 0);
});

test('archive then restore changes state, disables all writes, preserves read/export/audit and audits the transition', async t => {
  const f = fixture(t);
  assert.equal(await f.view.load(), true);
  f.setConfirmed(true);
  f.node('settings-kb-archive').onclick();
  await until(() => f.archiveCalls().length === 1, 'archive RPC');
  await until(() => !f.view.isBusy(), 'archive settle');
  let call = f.archiveCalls()[0];
  assert.equal(call.method, 'kb.scope.archive');
  assert.deepEqual(Object.keys(call.params).sort(), ['confirm','operation_id','scope']);
  assert.equal(call.params.scope, 'workspace');
  assert.equal(call.params.confirm, true);
  assert.match(call.params.operation_id, UUID);
  assert.equal(f.view.archiveState().archived, true);
  assert.equal(f.node('settings-kb-archive-banner').hidden, false);
  assert.match(f.node('settings-kb-archive-banner').textContent, /只读/);
  assert.match(f.node('settings-kb-summary').textContent, /已归档/);
  assert.equal(f.node('settings-kb-archive').hidden, true);
  assert.equal(f.node('settings-kb-restore').hidden, false);
  for (const id of writeActionIds()) assert.equal(f.node(id).disabled, true, id + ' must be disabled while archived');
  for (const id of ['settings-kb-review-approve','settings-kb-review-reject','settings-kb-merge-plan',
    'settings-kb-merge-apply','settings-kb-merge-cancel']) {
    assert.equal(f.node(id).disabled, true, id + ' must be disabled while archived');
  }
  for (const id of readActionIds()) {
    if (id === 'settings-kb-merge-refresh-job' && !f.view.data().merge.job) continue;
    assert.equal(f.node(id).disabled, false, id + ' must remain available');
  }
  for (const id of ['settings-kb-item-title','settings-kb-item-body','settings-kb-category-name',
    'settings-kb-tag-name','settings-kb-review-reject-reason']) {
    assert.equal(f.node(id).disabled, true, id + ' write field must be disabled while archived');
  }
  const before = f.calls.length;
  f.node('settings-kb-category-create').onclick();
  await settle();
  assert.equal(f.calls.length, before, 'archived write click must not send an RPC');
  assert.match(f.statuses.at(-1)?.value ?? '', /归档/);

  f.node('settings-kb-restore').onclick();
  await until(() => f.archiveCalls().length === 2, 'restore RPC');
  await until(() => !f.view.isBusy(), 'restore settle');
  call = f.archiveCalls()[1];
  assert.equal(call.method, 'kb.scope.restore');
  assert.match(call.params.operation_id, UUID);
  assert.equal(f.view.archiveState().archived, false);
  assert.equal(f.node('settings-kb-archive-banner').hidden, true);
  assert.equal(f.node('settings-kb-archive').hidden, false);
  assert.equal(f.node('settings-kb-restore').hidden, true);
  for (const id of writeActionIds()) assert.equal(f.node(id).disabled, false, id + ' must be writable after restore');

  f.node('settings-kb-audit-read').onclick();
  await until(() => f.calls.some(call => call.method === 'kb.audit.list' && call.params), 'audit read');
  await settle();
  const auditText = f.node('settings-kb-audits').textContent;
  assert.match(auditText, /scope\.archive/);
  assert.match(auditText, /scope\.restore/);
});


test('archived merge preview/list/get/open stay readable while plan/apply/cancel stay disabled', async t => {
  const f = fixture(t, FULL_CAPS, {initialArchived:true});
  assert.equal(await f.view.load(), true);
  assert.equal(f.node('settings-kb-merge-preview').disabled, false);
  assert.equal(f.node('settings-kb-merge-refresh').disabled, false);
  assert.equal(f.node('settings-kb-merge-plan').disabled, true);
  assert.equal(f.node('settings-kb-merge-apply').disabled, true);
  assert.equal(f.node('settings-kb-merge-cancel').disabled, true);

  f.node('settings-kb-merge-preview').onclick();
  await until(() => f.calls.some(call => call.method === 'kb.merge.preview'), 'merge preview read');
  await settle();
  assert.equal(f.calls.some(call => call.method === 'kb.merge.plan'), false);
  assert.equal(f.calls.some(call => call.method === 'kb.merge.apply'), false);

  f.node('settings-kb-merge-refresh').onclick();
  await until(() => f.calls.some(call => call.method === 'kb.merge.list'), 'merge list read');
  await settle();
  const open = descendants(f.node('settings-kb-merge-jobs'))
    .find(node => node.tagName === 'BUTTON' && node.textContent === '打开任务');
  assert.ok(open, 'archived job list still offers read-only open');
  assert.equal(open.disabled, false);
  open.onclick();
  await until(() => f.calls.some(call => call.method === 'kb.merge.get'), 'merge get read');
  await settle();
  assert.equal(f.node('settings-kb-merge-refresh-job').disabled, false);
  const getsBefore = f.calls.filter(call => call.method === 'kb.merge.get').length;
  f.node('settings-kb-merge-refresh-job').onclick();
  await until(() => f.calls.filter(call => call.method === 'kb.merge.get').length > getsBefore,
    'merge refresh-job read');
  await settle();
  assert.equal(f.view.data().merge.job?.id, '00000000-0000-4000-8000-0000000000e3');
  assert.equal(f.calls.some(call => call.method === 'kb.merge.plan'), false);
  assert.equal(f.calls.some(call => call.method === 'kb.merge.apply'), false);
  assert.equal(f.calls.some(call => call.method === 'kb.merge.cancel'), false);
});


test('archive capability changes invalidate loaded state and re-establish archived locks from Core', async t => {
  const f = fixture(t, FULL_CAPS, {initialArchived:true});
  assert.equal(await f.view.load(), true);
  assert.equal(f.view.isLoaded(), true);
  assert.equal(f.view.archiveState().archived, true);

  f.state.capabilities.delete(KB_SCOPE_ARCHIVE);
  assert.equal(f.view.syncSession(false), true, 'archive capability removal must be observed');
  assert.equal(f.view.isLoaded(), false, 'capability change must force an explicit refresh');
  assert.equal(f.view.archiveState().archived, false);
  assert.equal(f.view.data().summary, null);
  assert.equal(f.node('settings-kb-archive-banner').hidden, true);
  assert.equal(f.node('settings-kb-archive-actions').hidden, true);
  assert.equal(f.node('settings-kb-item-create').disabled, true);
  assert.equal(f.node('settings-kb-merge-plan').disabled, true);
  assert.equal(f.node('settings-kb-merge-update-enable').disabled, true);

  assert.equal(await f.view.load(), true);
  assert.equal(f.view.isLoaded(), true);
  assert.equal(f.view.archiveState().archived, true);
  assert.equal(f.node('settings-kb-archive-banner').hidden, false);
  assert.equal(f.node('settings-kb-archive-actions').hidden, true);
  assert.equal(f.node('settings-kb-item-create').disabled, true);

  f.state.capabilities.add(KB_SCOPE_ARCHIVE);
  assert.equal(f.view.syncSession(false), true);
  assert.equal(f.view.isLoaded(), false, 'regaining capability also requires a fresh read');
  assert.equal(f.view.archiveState().archived, false);
  assert.equal(await f.view.load(), true);
  assert.equal(f.view.archiveState().archived, true);
  assert.equal(f.node('settings-kb-archive-actions').hidden, false);
  assert.equal(f.node('settings-kb-restore').hidden, false);
  assert.equal(f.node('settings-kb-item-create').disabled, true);
});


test('existing merge plan/job writes fail closed when archive result is unknown and reload fails', async t => {
  const f = fixture(t);
  assert.equal(await f.view.load(), true);
  f.node('settings-kb-merge-preview').onclick();
  await until(() => f.calls.some(call => call.method === 'kb.merge.preview'), 'preview before archive');
  await settle();
  f.node('settings-kb-merge-plan').onclick();
  await until(() => f.calls.some(call => call.method === 'kb.merge.plan'), 'plan before archive');
  await settle();
  assert.equal(f.view.data().merge.plan !== null, true);
  assert.equal(f.view.data().merge.job !== null, true);
  assert.equal(f.node('settings-kb-merge-apply').disabled, false, 'apply is enabled before the archive attempt');
  assert.equal(f.node('settings-kb-merge-cancel').disabled, false, 'cancel is enabled before the archive attempt');
  assert.equal(f.node('settings-kb-merge-update-enable').disabled, false);

  f.setArchiveError(new Error('archive transport unknown'));
  f.setSummaryError(new Error('summary unavailable'));
  f.node('settings-kb-archive').onclick();
  await until(() => f.archiveCalls().length === 1, 'archive unknown attempt');
  await until(() => !f.view.isBusy(), 'archive unknown reload failure');
  assert.equal(f.view.isLoaded(), false);
  assert.equal(f.view.data().summary, null);
  assert.equal(f.view.archiveState().archived, false);
  for (const id of ['settings-kb-merge-plan','settings-kb-merge-apply','settings-kb-merge-cancel',
    'settings-kb-merge-update-enable']) {
    assert.equal(f.node(id).disabled, true, id + ' must fail closed with an existing merge job');
  }
  const beforeWrites = f.calls.length;
  f.node('settings-kb-merge-plan').onclick();
  f.node('settings-kb-merge-apply').onclick();
  f.node('settings-kb-merge-cancel').onclick();
  f.node('settings-kb-merge-update-enable').checked = true;
  f.node('settings-kb-merge-update-enable').onchange();
  await settle();
  assert.equal(f.calls.length, beforeWrites, 'existing merge job must not send writes while KB state is unknown');
});

test('already archived summaries and changed=false responses do not fake another transition', async t => {
  const f = fixture(t, FULL_CAPS, {initialArchived:true});
  assert.equal(await f.view.load(), true);
  assert.equal(f.view.archiveState().archived, true);
  assert.equal(f.node('settings-kb-archive-banner').hidden, false);
  assert.equal(f.node('settings-kb-item-create').disabled, true);
  f.node('settings-kb-restore').onclick();
  await until(() => f.archiveCalls().length === 1, 'restore already archived');
  await settle();
  assert.equal(f.archiveCalls()[0].method, 'kb.scope.restore');
  assert.equal(f.view.archiveState().archived, false);

  const already = fixture(t, FULL_CAPS, {initialArchived:false});
  assert.equal(await already.view.load(), true);
  already.setArchived(true);
  already.node('settings-kb-archive').onclick();
  await until(() => already.archiveCalls().length === 1, 'changed false archive');
  await settle();
  assert.equal(already.view.archiveState().archived, true);
  assert.equal(already.view.archiveState().status.includes('未重复'), true);
});

test('uncertain operations reuse operation_id while scope/session changes drop late responses', async t => {
  const f = fixture(t);
  assert.equal(await f.view.load(), true);
  f.setArchiveError(new Error('transport uncertain'));
  f.node('settings-kb-archive').onclick();
  await until(() => f.archiveCalls().length === 1, 'first failed archive');
  await settle();
  const firstId = f.archiveCalls()[0].params.operation_id;
  f.setArchiveError(null);
  f.node('settings-kb-archive').onclick();
  await until(() => f.archiveCalls().length === 2, 'retry archive');
  await settle();
  assert.equal(f.archiveCalls()[1].params.operation_id, firstId);

  const late = fixture(t);
  assert.equal(await late.view.load(), true);
  const deferred = late.deferArchive();
  late.node('settings-kb-archive').onclick();
  await until(() => late.archiveCalls().length === 1, 'deferred archive');
  late.state.session = {id:'session-2'};
  late.view.syncSession(false);
  deferred.resolve({scope:'workspace', archived:true, changed:true, operation_id:late.archiveCalls()[0].params.operation_id});
  await settle();
  assert.equal(late.view.archiveState().archived, false);
  assert.match(late.view.archiveState().status, /丢弃/);
});


test('replayed operation response never overrides a newer Core summary state', async t => {
  const f = fixture(t);
  assert.equal(await f.view.load(), true);
  f.setSummaryAfterOperation(false); // another client restored before the reread
  f.node('settings-kb-archive').onclick();
  await until(() => f.archiveCalls().length === 1, 'archive replay');
  await until(() => !f.view.isBusy(), 'archive replay settle');
  assert.equal(f.archiveCalls()[0].method, 'kb.scope.archive');
  assert.equal(f.view.archiveState().archived, false, 'summary is authoritative, not the old response');
  assert.equal(f.node('settings-kb-archive-banner').hidden, true);
  assert.equal(f.node('settings-kb-item-create').disabled, false);
  assert.match(f.statuses.at(-1)?.value ?? '', /当前归档状态|Core summary/);
});

test('summary reread failure after an acknowledged operation stays fail-closed', async t => {
  const f = fixture(t);
  assert.equal(await f.view.load(), true);
  f.setSummaryError(new Error('summary unavailable'));
  f.node('settings-kb-archive').onclick();
  await until(() => f.archiveCalls().length === 1, 'archive acknowledged');
  await until(() => !f.view.isBusy(), 'archive reread fail settle');
  assert.equal(f.view.isLoaded(), false);
  assert.equal(f.view.archiveState().archived, false);
  assert.equal(f.node('settings-kb-archive-banner').hidden, true);
  for (const id of ['settings-kb-item-create', 'settings-kb-category-create', 'settings-kb-tag-create']) {
    assert.equal(f.node(id).disabled, true, id + ' must stay disabled after reread failure');
  }
  assert.match(f.view.archiveState().status, /重读.*失败/);
  for (const id of ['settings-kb-merge-plan','settings-kb-merge-apply','settings-kb-merge-cancel',
    'settings-kb-merge-update-enable']) {
    assert.equal(f.node(id).disabled, true, id + ' must fail closed after reread failure');
  }
});

test('operation_id mismatch is rejected before any state is accepted', async t => {
  const f = fixture(t);
  assert.equal(await f.view.load(), true);
  f.setOperationIdOverride('99999999-9999-4999-8999-999999999999');
  f.node('settings-kb-archive').onclick();
  await until(() => f.archiveCalls().length === 1, 'mismatched operation id');
  await until(() => !f.view.isBusy(), 'mismatched operation settle');
  assert.equal(f.view.archiveState().archived, true, 'Core summary is authoritative after the response mismatch');
  assert.equal(f.node('settings-kb-archive-banner').hidden, false);
  assert.equal(f.node('settings-kb-item-create').disabled, true);
  assert.match(f.statuses.at(-1)?.value ?? '', /operation_id/);
});


test('transport failure after a committed archive rereads and shows archived read-only, not the old writable view', async t => {
  const f = fixture(t);
  assert.equal(await f.view.load(), true);
  f.setArchiveErrorAfterCommit(true);
  f.node('settings-kb-archive').onclick();
  await until(() => f.archiveCalls().length === 1, 'committed archive failure');
  await until(() => !f.view.isBusy(), 'committed archive reconcile');
  assert.equal(f.view.archiveState().archived, true, 'Core summary shows the committed archive');
  assert.equal(f.node('settings-kb-archive-banner').hidden, false);
  assert.equal(f.node('settings-kb-item-create').disabled, true);
  assert.equal(f.node('settings-kb-search').disabled, false);
  assert.equal(f.view.archiveState().operation !== null, true, 'operation_id remains for explicit retry');
  assert.match(f.view.archiveState().status, /已只读重读 Core summary/);
});

test('transport failure plus summary reread failure keeps the whole UI fail-closed', async t => {
  const f = fixture(t);
  assert.equal(await f.view.load(), true);
  f.setArchiveError(new Error('transport uncertain'));
  f.setSummaryError(new Error('summary unavailable'));
  f.node('settings-kb-archive').onclick();
  await until(() => f.archiveCalls().length === 1, 'transport failure');
  await until(() => !f.view.isBusy(), 'transport reconcile fail');
  assert.equal(f.view.isLoaded(), false);
  assert.equal(f.view.archiveState().archived, false);
  assert.equal(f.node('settings-kb-item-create').disabled, true);
  assert.equal(f.node('settings-kb-category-create').disabled, true);
  assert.equal(f.node('settings-kb-archive-banner').hidden, true);
  assert.match(f.view.archiveState().status, /操作结果未知且重读失败/);
  assert.equal(f.view.archiveState().operation !== null, true);
  for (const id of ['settings-kb-merge-plan','settings-kb-merge-apply','settings-kb-merge-cancel',
    'settings-kb-merge-update-enable']) {
    assert.equal(f.node(id).disabled, true, id + ' must fail closed when loaded=false');
  }
  const beforeWrites = f.calls.length;
  f.node('settings-kb-merge-plan').onclick();
  f.node('settings-kb-merge-apply').onclick();
  f.node('settings-kb-merge-cancel').onclick();
  f.node('settings-kb-merge-update-enable').checked = true;
  f.node('settings-kb-merge-update-enable').onchange();
  await settle();
  assert.equal(f.calls.length, beforeWrites, 'unknown archive state must not send merge write RPCs');
});

test('an explicit retry after transport reconciliation failure still reuses operation_id', async t => {
  const f = fixture(t);
  assert.equal(await f.view.load(), true);
  const firstFailure = new Error('transport uncertain');
  f.setArchiveError(firstFailure);
  f.setSummaryError(new Error('summary unavailable'));
  f.node('settings-kb-archive').onclick();
  await until(() => f.archiveCalls().length === 1, 'failed archive');
  await until(() => !f.view.isBusy(), 'failed archive settle');
  const firstId = f.archiveCalls()[0].params.operation_id;
  f.setArchiveError(null);
  f.setSummaryError(null);
  assert.equal(await f.view.load(), true);
  f.node('settings-kb-archive').onclick();
  await until(() => f.archiveCalls().length === 2, 'archive retry');
  await until(() => !f.view.isBusy(), 'archive retry settle');
  assert.equal(f.archiveCalls()[1].params.operation_id, firstId);
  assert.equal(f.view.archiveState().archived, true);
});

test('archived banner/status are text-safe and 438px CSS remains bounded', async t => {
  const f = fixture(t);
  assert.equal(await f.view.load(), true);
  f.setArchiveError(new Error('<img src=x onerror=alert(1)> transport'));
  f.node('settings-kb-archive').onclick();
  await until(() => f.archiveCalls().length === 1, 'xss archive');
  await settle();
  const statusNodes = descendants(f.node('settings-kb-archive-status'));
  assert.equal(statusNodes.some(n => n.tagName === 'IMG'), false);
  assert.match(f.node('settings-kb-archive-status').textContent, /<img src=x/);
  const css = (await import('node:fs')).readFileSync(
    new URL('../../static/styles.css', import.meta.url), 'utf8');
  assert.match(css, /settings-kb-archive-banner/);
  assert.match(css, /#settings-kb-archive-actions button\{min-width:0;white-space:normal\}/);
});


test('same-page record archive sends CAS, hides by default, and opts in for archived detail', async t => {
  const f = fixture(t, FULL_CAPS, {recordArchive:true});
  assert.equal(await f.view.load(), true);
  assert.equal(f.node('settings-kb-record-archive-filter').hidden, false);
  const open = () => descendants(f.node('settings-kb-items')).find(n => n.tagName === 'BUTTON' && n.textContent === '打开详情');
  open().onclick();
  await new Promise(resolve => setImmediate(resolve));
  await f.node('settings-kb-item-archive').onclick();
  assert.deepEqual(f.calls.find(c => c.method === 'kb.item.archive')?.params,
    {scope:'workspace',id:'item-1',expected_revision:2});
  assert.equal(open(), undefined);
  const filter = f.node('settings-kb-record-archive-mode');
  filter.value = 'only';
  await filter.onchange();
  assert.equal(f.calls.filter(c => c.method === 'kb.item.list').at(-1)?.params.archived_only, true);
  open().onclick();
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(f.calls.filter(c => c.method === 'kb.item.get').at(-1)?.params.include_archived, true);
  assert.equal(f.node('settings-kb-item-update').disabled, true);
});
