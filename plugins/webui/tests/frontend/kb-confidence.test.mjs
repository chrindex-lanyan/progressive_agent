import test from 'node:test';
import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
import {Node,descendants} from './fake-dom.mjs';
import {createState} from '../../static/state.mjs';
import {formatLocalTime} from '../../static/time.mjs';
import {createKbView as createKbViewBase,KB_CAPABILITIES,KB_REVISION_QUERY} from '../../static/views/kb.mjs';

// These KB suites exercise workspace operations; request that scope explicitly now that the UI defaults to global.
const createKbView = (state, options) => {
  const view = createKbViewBase(state, options);
  view.selectScope('workspace');
  return view;
};

function makeItem(id, revisions) {
  return {id, category_id:'cat-1', title:'Item ' + id, body:'body ' + id,
    process:'process ' + id, structure:'structure ' + id, relation_summary:'relation ' + id,
    status:'active', confidence:0.5, revision:10, tags:['Tag'], related_labels:[],
    created_at:'2026-11-01T00:00:00Z', updated_at:'2026-11-02T00:00:00Z',
    evidence:[], relations:[], revisions};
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
  if (options.query) state.capabilities.add(KB_REVISION_QUERY);
  if (options.review) for (const cap of ['kb.proposals','kb.review']) state.capabilities.add(cap);
  if (options.detail) for (const cap of ['kb.revision.get','kb.revision.content']) state.capabilities.add(cap);
  const calls = [];
  const rpc = {async call(method, params) {
    calls.push({method, params});
    if (method.startsWith('kb.proposal.') && options.review) return options.review(method,params);
    if (method === 'kb.revision.get' && options.detail) return options.detail(params);
    if (method === KB_REVISION_QUERY && options.query) return options.query(params);
    if (method === 'grant.list') return {grants:[]};
    if (method === 'kb.observe.summary') return {scope:params.scope, schema_version:6,
      limits:{}, usage:{used_bytes:1,limit_bytes:100,percent:1,warning:false,full:false},
      counts:{categories:1,tags:1,items:items.length,active_items:items.length,draft_items:0,
        evidence:0,relations:0,revisions:0}, warnings:[], capabilities:KB_CAPABILITIES};
    if (method === 'kb.category.list') return {scope:params.scope,
      categories:[{id:'cat-1',parent_id:null,name:'Cat',depth:1,revision:1}]};
    if (method === 'kb.tag.list') return {scope:params.scope,
      tags:[{id:'tag-1',name:'Tag',revision:1}]};
    if (method === 'kb.item.list') return {scope:params.scope,total:items.length,offset:0,
      limit:50,items:items.map(summaryOf)};
    if (method === 'kb.search' && options.search) return options.search(params);
    if (method === 'kb.item.get') {
      if (options.itemResult) return options.itemResult(params);
      if (options.itemGate) await options.itemGate(params);
      const item = items.find(value => value.id === params.id);
      if (!item) throw new Error('missing item');
      return {scope:params.scope, item:{...item,tags:[...item.tags],
        evidence:[...item.evidence],relations:[...item.relations],
        revisions:item.revisions.slice()}};
    }
    throw new Error('unexpected RPC ' + method);
  }};
  const view = createKbView(state, {rpc, onStatus:() => {}});
  return {state, calls, node, view};
}
async function ready(f, id = 'item-1') {
  assert.equal(await f.view.load(), true);
  assert.equal(await f.view.selectItem(id), true);
}
function rows(f) { return f.node('settings-kb-confidence-rows').children; }
function cards(f) { return f.node('settings-kb-confidence-rows').children; }
function textRows(f) { return cards(f).map(row => row.textContent); }
function meters(f) {
  return descendants(f.node('settings-kb-confidence-rows'))
    .filter(node => node.tagName === 'METER');
}
function revision(seq, before, after, overrides = {}) {
  return {id:'rev-' + seq, item_id:'item-1', seq,
    change_summary:'change ' + seq, confidence_before:before, confidence_after:after,
    actor:'actor-' + seq, created_at:'2026-11-02T00:00:0' + (seq % 10) + 'Z', ...overrides};
}

test('revision detail buttons integrate with selection, page and capability invalidation without automatic reads', async t => {
  const item='11111111-1111-4111-8111-111111111111', rev='22222222-2222-4222-8222-222222222222';
  const row=revision(1,0.5,0.5,{id:rev,item_id:item});
  const detail={scope:'workspace',item_id:item,revision:row,coverage:'recorded_changes',
    changes:{state:'inline',value:{status:'active'},fingerprint:{sha256:'a'.repeat(64),bytes:19}},
    reviews:{relationship:'applied_version_reference',total:0,limit:10,truncated:false,entries:[]}};
  const f=fixture(t,[makeItem(item,[row])],{detail:()=>detail});await ready(f,item);
  const button=descendants(f.node('settings-kb-confidence-rows')).find(n=>n.getAttribute('data-revision-detail-id')===rev);
  assert.ok(button);assert.equal(f.calls.filter(c=>c.method==='kb.revision.get').length,0);
  assert.equal(await button.onclick(),true);assert.equal(f.node('settings-kb-revision-detail').hidden,false);
  f.state.capabilities.delete('kb.revision.get');f.view.syncSession();
  assert.equal(f.node('settings-kb-revision-detail').hidden,true);
  assert.equal(f.node('settings-kb-revision-detail-changes').textContent,'');
  assert.equal(await button.onclick(),false);
  f.state.capabilities.add('kb.revision.get');f.view.render();assert.equal(await button.onclick(),true);
  await f.view.selectItem(item);assert.equal(f.node('settings-kb-revision-detail').hidden,true);
  assert.equal(f.calls.filter(c=>c.method==='kb.revision.get').length,2);
});

test('delayed revision detail cannot survive an immediate item selection reset', async t => {
  const item='11111111-1111-4111-8111-111111111111', rev='22222222-2222-4222-8222-222222222222';
  let resolve;const row=revision(1,0.5,0.5,{id:rev,item_id:item});
  const f=fixture(t,[makeItem(item,[row]),makeItem('other',[])],{detail:()=>new Promise(r=>resolve=r)});
  await ready(f,item);const pending=f.view.revisionDetail.open(rev);
  await f.view.selectItem('other');resolve({scope:'workspace',item_id:item,revision:row});
  assert.equal(await pending,false);assert.equal(f.node('settings-kb-revision-detail').hidden,true);
  assert.equal(f.node('settings-kb-revision-detail-changes').textContent,'');
});

test('empty revisions show an explicitly empty current projection, not a full-history claim', async t => {
  const f = fixture(t, [makeItem('item-1', [])]);
  await ready(f);
  assert.equal(cards(f).length, 0);
  assert.match(f.node('settings-kb-confidence-summary').textContent, /当前返回为空/);
  assert.match(f.node('settings-kb-confidence-summary').textContent, /不宣称全量历史/);
  assert.equal(f.node('settings-kb-confidence-warning').hidden, false);
  assert.match(f.node('settings-kb-confidence-warning').textContent, /不把空结果当作全量历史/);
  const before = f.calls.length;
  f.view.render();
  assert.equal(f.calls.length, before, 'timeline rendering must not issue RPC');
});

test('one confidence change shows before/after, signed delta, meter and stable row data attributes', async t => {
  const rev = revision(1, 0.2, 0.5, {change_summary:'raise', actor:'alice',
    created_at:'2026-11-02T01:02:03Z'});
  const f = fixture(t, [makeItem('item-1', [rev])]);
  await ready(f);
  assert.equal(cards(f).length, 1);
  const row = cards(f)[0];
  assert.match(row.textContent, /0\.2000 → 0\.5000/);
  assert.match(row.textContent, /\+0\.3000（上升）/);
  assert.match(row.textContent, /rev 1/);
  assert.match(row.textContent, /raise/);
  assert.match(row.textContent, /alice/);
  assert.ok(row.textContent.includes('created_at '+formatLocalTime(rev.created_at)));
  assert.ok(!row.textContent.includes(rev.created_at));
  assert.equal(row.getAttribute('data-rev-seq'), '1');
  assert.equal(row.getAttribute('data-confidence-before'), '0.2');
  assert.equal(row.getAttribute('data-confidence-after'), '0.5');
  assert.equal(Number(row.getAttribute('data-confidence-delta')), 0.3);
  assert.equal(row.dataset.revSeq, '1');
  assert.equal(row.dataset.confidenceBefore, '0.2');
  assert.equal(row.dataset.confidenceAfter, '0.5');
  assert.equal(Number(row.dataset.confidenceDelta), 0.3);
  const meter = meters(f)[0];
  assert.ok(meter, 'valid after confidence must render a meter');
  assert.equal(meter.getAttribute('min'), '0');
  assert.equal(meter.getAttribute('max'), '1');
  assert.equal(meter.getAttribute('value'), '0.5');
  assert.equal(meter.getAttribute('aria-valuenow'), '0.5');
  assert.match(meter.getAttribute('aria-label'), /置信度 after 0\.5000/);
  assert.match(meter.textContent, /after 0\.5000 \/ 1\.0000/);
  assert.match(f.node('settings-kb-confidence-summary').textContent, /有效记录 1 条/);
  assert.match(f.node('settings-kb-confidence-summary').textContent, /上升 1/);
  assert.match(f.node('settings-kb-confidence-summary').textContent, /下降 0/);
  assert.match(f.node('settings-kb-confidence-summary').textContent, /持平 0/);
  assert.match(f.node('settings-kb-confidence-summary').textContent, /\+0\.3000/);
  assert.match(f.node('settings-kb-confidence-summary').textContent, /当前返回记录净变化/);
  assert.match(f.node('settings-kb-confidence-summary').textContent, /20 条修订/);
  assert.equal(f.node('settings-kb-confidence-warning').hidden, true);
});

test('timeline copies and sorts ascending by seq while the existing revision list and source array stay unchanged', async t => {
  const revisions = [
    revision(3, 0.7, 0.7, {change_summary:'flat'}),
    revision(1, 0.2, 0.5, {change_summary:'up'}),
    revision(2, 0.5, 0.3, {change_summary:'down'}),
    revision(4, 0.3, 0.4, {change_summary:'up-again'}),
  ];
  const original = JSON.stringify(revisions);
  const f = fixture(t, [makeItem('item-1', revisions)]);
  await ready(f);
  assert.equal(JSON.stringify(revisions), original, 'timeline must not sort in place');
  assert.deepEqual(cards(f).map(row => row.getAttribute('data-rev-seq')), ['1','2','3','4']);
  assert.match(cards(f)[3].textContent, /up-again/);
  assert.match(cards(f)[2].textContent, /0\.0000（持平）/);
  assert.match(f.node('settings-kb-confidence-summary').textContent, /上升 2/);
  const existing = f.node('settings-kb-revisions').children;
  assert.equal(existing.length, 4);
  assert.match(existing[0].textContent, /rev 3 · flat/);
  assert.match(existing[1].textContent, /rev 1 · up/);
  assert.match(existing[2].textContent, /rev 2 · down/);
  assert.match(existing[3].textContent, /rev 4 · up-again/);
  assert.match(f.node('settings-kb-confidence-summary').textContent, /有效记录 4 条/);
  assert.match(f.node('settings-kb-confidence-summary').textContent, /上升 2/);
  assert.match(f.node('settings-kb-confidence-summary').textContent, /下降 1/);
  assert.match(f.node('settings-kb-confidence-summary').textContent, /持平 1/);
  assert.match(f.node('settings-kb-confidence-summary').textContent, /\+0\.2000/);
  assert.equal(meters(f).length, 4);
  const beforeRender = f.calls.length;
  f.view.render();
  assert.equal(f.calls.length, beforeRender, 'render must not introduce a timeline RPC');
  assert.deepEqual(cards(f).map(row => row.getAttribute('data-rev-seq')), ['1','2','3','4']);
});

test('invalid, missing, non-finite and out-of-range confidence fields are marked unavailable and never counted', async t => {
  const invalid = [
    {seq:1, change_summary:'missing both', actor:'a', created_at:'t'},
    revision(2, '0.2', 0.5, {change_summary:'string before'}),
    revision(3, -0.1, 1.1, {change_summary:'out of range'}),
    revision(4, Infinity, 0.5, {change_summary:'non finite'}),
    revision(5, 0.5, NaN, {change_summary:'nan after'}),
    revision(6, 0.2, 0.4, {change_summary:'valid'}),
  ];
  const f = fixture(t, [makeItem('item-1', invalid)]);
  await ready(f);
  assert.equal(cards(f).length, 6);
  assert.match(f.node('settings-kb-confidence-summary').textContent, /有效记录 1 条/);
  assert.match(f.node('settings-kb-confidence-summary').textContent, /不可得 5 条/);
  assert.match(f.node('settings-kb-confidence-summary').textContent, /\+0\.2000/);
  assert.match(f.node('settings-kb-confidence-warning').textContent, /未将缺失值当作 0|未计入摘要/);
  for (const row of cards(f).slice(0, 5)) {
    assert.match(row.textContent, /不可得/);
    assert.match(row.textContent, /不伪造 0/);
    assert.equal(row.getAttribute('data-confidence-before'), null);
    assert.equal(row.getAttribute('data-confidence-after'), null);
    assert.equal(row.getAttribute('data-confidence-delta'), null);
    assert.equal(descendants(row).some(node => node.tagName === 'METER'), false);
    assert.doesNotMatch(row.textContent, /0\.00 → 0\.00/);
  }
  assert.equal(meters(f).length, 1);
  assert.equal(cards(f)[5].getAttribute('data-confidence-before'), '0.2');
  assert.equal(cards(f)[5].getAttribute('data-confidence-after'), '0.4');

  const old = fixture(t, [makeItem('item-1', [{item_id:'item-1', seq:1, change_summary:'old core revision'}] )]);
  await ready(old);
  assert.match(old.node('settings-kb-confidence-summary').textContent, /有效记录 0 条/);
  assert.match(old.node('settings-kb-confidence-summary').textContent, /当前返回记录净变化 不可得/);
  assert.match(old.node('settings-kb-confidence-summary').textContent, /详情快照最多显示最近 20 条修订/);
  assert.match(old.node('settings-kb-confidence-warning').textContent, /旧 Core/);
  assert.match(old.node('settings-kb-confidence-warning').textContent, /未将缺失值当作 0/);
  assert.equal(meters(old).length, 0);
});

test('50 long, hostile revisions render safely with stable rows and no extra RPC', async t => {
  const revisions = Array.from({length:50}, (_, index) => {
    const seq = index + 1;
    const before = ((index % 9) + 1) / 10;
    const after = ((index % 10) + 1) / 10;
    return revision(seq, before, after, {
      change_summary:'<script>alert(' + seq + ')</script> ' + '长摘要'.repeat(200),
      actor:'<img src=x onerror=alert(' + seq + ')>',
      created_at:'2026-11-02T00:00:00Z',
    });
  });
  const f = fixture(t, [makeItem('item-1', revisions)]);
  await ready(f);
  assert.equal(cards(f).length, 50);
  assert.equal(cards(f)[0].getAttribute('data-rev-seq'), '1');
  assert.equal(cards(f)[49].getAttribute('data-rev-seq'), '50');
  assert.match(f.node('settings-kb-confidence-summary').textContent, /有效记录 50 条/);
  assert.equal(meters(f).length, 50);
  const timeline = f.node('settings-kb-confidence-rows');
  assert.match(timeline.textContent, /<script>alert\(1\)<\/script>/);
  assert.match(timeline.textContent, /<img src=x onerror=alert\(1\)>/);
  const unsafe = descendants(timeline).filter(node => node.tagName === 'SCRIPT' || node.tagName === 'IMG');
  assert.equal(unsafe.length, 0, 'server text must stay text, not parsed HTML');
  const beforeRender = f.calls.length;
  f.view.render();
  assert.equal(f.calls.length, beforeRender, '50-row rendering must not add RPC');
  const css = readFileSync(new URL('../../static/styles.css', import.meta.url), 'utf8');
  assert.match(css, /#settings-kb-confidence-history/);
  assert.match(css, /\.settings-kb-confidence-card\{[^}]*overflow-wrap:anywhere/);
  assert.match(css, /\.settings-kb-confidence-meter\{[^}]*width:100%/);
});

test('selection, session and scope changes clear stale timeline rows instead of leaking the old item', async t => {
  const itemA = makeItem('item-1', [revision(1, 0.1, 0.8, {change_summary:'A only'})]);
  const itemB = makeItem('item-2', [revision(1, 0.8, 0.2, {change_summary:'B only', item_id:'item-2'})]);
  const f = fixture(t, [itemA, itemB]);
  await ready(f, 'item-1');
  assert.match(f.node('settings-kb-confidence-rows').textContent, /A only/);
  assert.doesNotMatch(f.node('settings-kb-confidence-rows').textContent, /B only/);

  assert.equal(await f.view.selectItem('item-2'), true);
  assert.match(f.node('settings-kb-confidence-rows').textContent, /B only/);
  assert.doesNotMatch(f.node('settings-kb-confidence-rows').textContent, /A only/);
  assert.match(f.node('settings-kb-confidence-summary').textContent, /下降 1/);

  f.state.session = {id:'session-2'};
  f.view.render();
  assert.equal(cards(f).length, 0, 'session change must not leak the old item timeline');
  assert.match(f.node('settings-kb-confidence-summary').textContent, /当前上下文/);
  assert.doesNotMatch(f.node('settings-kb-confidence-rows').textContent, /B only/);

  f.state.session = {id:'session-1'};
  f.node('settings-kb-scope').value = 'global';
  f.node('settings-kb-scope').onchange();
  await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(cards(f).length, 0, 'scope change must not leak timeline rows');
  assert.doesNotMatch(f.node('settings-kb-confidence-rows').textContent, /A only|B only/);

  const before = f.calls.length;
  f.view.render();
  assert.equal(f.calls.length, before, 'timeline clearing and rendering are RPC-free');
});

test('confidence timeline keeps explicit HTML containers and 438px-safe source text', () => {
  const html = readFileSync(new URL('../../static/index.html', import.meta.url), 'utf8');
  for (const id of ['settings-kb-confidence-history','settings-kb-confidence-summary',
    'settings-kb-confidence-warning','settings-kb-confidence-timeline','settings-kb-confidence-rows']) {
    assert.match(html, new RegExp('id="' + id + '"'));
  }
  assert.match(html, /置信度变化历史/);
  assert.match(html, /不宣称全量历史/);
  const css = readFileSync(new URL('../../static/styles.css', import.meta.url), 'utf8');
  assert.match(css, /@media\(max-width:700px\)\{[\s\S]*settings-kb-confidence/);
  assert.match(css, /settings-kb-confidence-summary[^{]*\{[^}]*overflow-wrap:anywhere/);
});

test('sub-0.01 non-zero changes render four decimals and do not collapse to a zero delta with a direction', async t => {
  const f = fixture(t, [makeItem('item-1', [
    revision(1, 0.5, 0.5004, {change_summary:'tiny rise'}),
  ])]);
  await ready(f);
  const row = cards(f)[0];
  assert.match(row.textContent, /0\.5000 → 0\.5004/);
  assert.match(row.textContent, /\+0\.0004（上升）/);
  assert.doesNotMatch(row.textContent, /\+0\.00（上升）/);
  assert.match(f.node('settings-kb-confidence-summary').textContent, /上升 1/);
  assert.match(f.node('settings-kb-confidence-summary').textContent, /\+0\.0004/);
  assert.ok(Math.abs(Number(row.getAttribute('data-confidence-delta')) - 0.0004) < 1e-12);
  assert.match(meters(f)[0].getAttribute('aria-label'), /0\.5004/);
});

test('a revision whose item_id does not match the selected item is unavailable and never counted or metered', async t => {
  const f = fixture(t, [makeItem('item-1', [
    revision(1, 0.2, 0.4, {item_id:'item-other', change_summary:'wrong item'}),
    revision(2, 0.2, 0.5, {change_summary:'right item'}),
  ])]);
  await ready(f);
  assert.equal(cards(f).length, 2);
  const wrong = cards(f)[0];
  assert.match(wrong.textContent, /item_id.*不一致/);
  assert.match(wrong.textContent, /未计入摘要/);
  assert.equal(wrong.getAttribute('data-confidence-before'), null);
  assert.equal(wrong.getAttribute('data-confidence-after'), null);
  assert.equal(wrong.getAttribute('data-confidence-delta'), null);
  assert.equal(descendants(wrong).some(node => node.tagName === 'METER'), false);
  assert.equal(meters(f).length, 1);
  assert.match(f.node('settings-kb-confidence-summary').textContent, /有效记录 1 条/);
  assert.match(f.node('settings-kb-confidence-summary').textContent, /不可得 1 条/);
  assert.match(f.node('settings-kb-confidence-warning').textContent, /item_id.*不一致/);
  assert.equal(cards(f)[1].getAttribute('data-confidence-before'), '0.2');
  assert.equal(cards(f)[1].getAttribute('data-confidence-after'), '0.5');
});

function historyRow(seq, item = 'item-1') {
  return revision(seq, 0.5, 0.6, {id:'11111111-1111-4111-8111-' + String(seq).padStart(12,'0'),
    item_id:item, created_at:'2026-11-09T00:00:00Z'});
}
function historyPage(params, {latest=36, oldest=12} = {}) {
  const all = Array.from({length:latest-oldest+1}, (_,i)=>historyRow(latest-i,params.item_id));
  return {scope:params.scope,item_id:params.item_id,item_revision:latest,offset:params.offset,limit:params.limit,
    total:all.length,revisions:all.slice(params.offset,params.offset+params.limit),
    retention:{configured_limit:50,oldest_seq:oldest,newest_seq:latest,complete_from_creation:oldest===1},
    projection:'revision_metadata',consistency:'item_revision'};
}
function historyCalls(f) { return f.calls.filter(x=>x.method===KB_REVISION_QUERY); }

test('retained history is explicit, reports pruning and binds both page directions to the item revision', async t => {
  const f = fixture(t,[makeItem('item-1',[revision(10,0.5,0.5)])],{query:historyPage});
  await ready(f);
  assert.equal(historyCalls(f).length,0);
  assert.equal(f.node('settings-kb-revision-pager').hidden,false);
  assert.equal(await f.view.loadRevisionPage(),true);
  assert.equal(rows(f).length,20);
  assert.match(f.node('settings-kb-revision-page-info').textContent,/当前保留 25 条/);
  assert.match(f.node('settings-kb-revision-page-info').textContent,/部分历史已不在保留范围/);
  assert.match(f.node('settings-kb-confidence-summary').textContent,/仅汇总本页/);
  assert.equal(f.node('settings-kb-revisions').hidden,true);
  assert.equal(await f.view.moveRevisionPage(1),true);
  assert.equal(rows(f).length,5);
  assert.equal(historyCalls(f)[1].params.expected_item_revision,36);
  assert.equal(historyCalls(f)[1].params.offset,20);
  assert.equal(await f.view.moveRevisionPage(-1),true);
  assert.equal(historyCalls(f)[2].params.expected_item_revision,36);
  f.node('settings-kb-revision-return').onclick();
  assert.equal(historyCalls(f).length,3);
  assert.equal(rows(f).length,1);
  assert.equal(f.node('settings-kb-revisions').hidden,false);
});

test('retained history rejects changed item versions and restarts only on explicit read', async t => {
  let latest=36;
  const f=fixture(t,[makeItem('item-1',[])],{query:params=>{
    if(params.expected_item_revision!==undefined&&params.expected_item_revision!==latest)
      throw Object.assign(new Error('changed'),{data:{code:'kb_revision_query_changed'}});
    return historyPage(params,{latest});
  }});
  await ready(f);
  await f.view.loadRevisionPage(); latest++;
  assert.equal(await f.view.moveRevisionPage(1),false);
  assert.equal(rows(f).length,0);
  assert.match(f.node('settings-kb-revision-status').textContent,/条目已变化/);
  assert.equal(f.node('settings-kb-revision-next').disabled,true);
  assert.equal(historyCalls(f).length,2);
  assert.equal(await f.view.loadRevisionPage(),true);
  assert.equal(Object.hasOwn(historyCalls(f)[2].params,'expected_item_revision'),false);
  assert.match(f.node('settings-kb-revision-page-info').textContent,/当前版本 37/);
});

test('retained history validates identity, page counts, range, ordering and confidence', async t => {
  let alter=page=>page;
  const f=fixture(t,[makeItem('item-1',[])],{query:params=>alter(historyPage(params))});
  await ready(f);
  for(const patch of [
    {scope:'global'},{item_id:'wrong'},{item_revision:0},{total:100},{offset:20},
    {projection:'full_body'},{consistency:'unchecked'},
    {retention:{configured_limit:50,oldest_seq:12,newest_seq:36,complete_from_creation:true}},
  ]) {
    alter=page=>({...page,...patch});
    assert.equal(await f.view.loadRevisionPage(),false);
    assert.equal(rows(f).length,0);
  }
  for(const patch of [{item_id:'other'},{seq:99},{confidence_after:NaN},{confidence_before:null},{id:'not-a-uuid'}]) {
    alter=page=>({...page,revisions:[{...page.revisions[0],...patch},...page.revisions.slice(1)]});
    assert.equal(await f.view.loadRevisionPage(),false);
  }
  alter=page=>({...page,revisions:[page.revisions[0],...page.revisions.slice(0,-1)]});
  assert.equal(await f.view.loadRevisionPage(),false);
  alter=page=>page;
  assert.equal(await f.view.loadRevisionPage(),true);
});

test('retained history drops late results after selection, session, logout or capability changes', async t => {
  let resolve, params;
  const f=fixture(t,[makeItem('item-1',[revision(1,0.5,0.5)]),makeItem('item-2',[])],{
    query:args=>{params=args;return new Promise(done=>{resolve=done;});},
  });
  await ready(f);
  let pending=f.view.loadRevisionPage();
  await f.view.selectItem('item-2');
  resolve(historyPage(params));
  assert.equal(await pending,false);
  assert.equal(rows(f).length,0);
  pending=f.view.loadRevisionPage();
  f.state.capabilities.delete(KB_REVISION_QUERY);f.view.render();
  resolve(historyPage(params));assert.equal(await pending,false);
  assert.equal(f.node('settings-kb-revision-pager').hidden,true);
  f.state.capabilities.add(KB_REVISION_QUERY);f.view.render();
  pending=f.view.loadRevisionPage();
  f.state.session={id:'session-2'};f.view.syncSession();
  resolve(historyPage(params));assert.equal(await pending,false);
  await ready(f);
  pending=f.view.loadRevisionPage();f.view.clear();
  resolve(historyPage(params));assert.equal(await pending,false);
  assert.equal(rows(f).length,0);
});

test('retained history complete and empty metadata stay honest and render summaries as text', async t => {
  let empty=false;
  const f=fixture(t,[makeItem('item-1',[])],{query:params=>{
    const page=historyPage(params,{latest:1,oldest:1});
    page.revisions[0].change_summary='<img src=x onerror=alert(1)> changed';
    page.revisions[0].actor='<script>actor</script>';
    if(empty) return {...page,total:0,revisions:[],retention:{configured_limit:50,oldest_seq:null,newest_seq:null,complete_from_creation:false}};
    return page;
  }});
  await ready(f);
  assert.equal(await f.view.loadRevisionPage(),true);
  assert.match(f.node('settings-kb-revision-page-info').textContent,/覆盖从创建至当前版本/);
  assert.match(rows(f)[0].textContent,/<img src=x/);
  assert.equal(descendants(f.node('settings-kb-confidence-rows')).some(n=>['IMG','SCRIPT'].includes(n.tagName)),false);
  empty=true;
  assert.equal(await f.view.loadRevisionPage(),true);
  assert.match(f.node('settings-kb-confidence-summary').textContent,/没有保留/);
  assert.equal(meters(f).length,0);
});

test('selecting another item clears retained history before its detail request completes', async t => {
  let release;
  const f=fixture(t,[makeItem('item-1',[]),makeItem('item-2',[])],{
    query:historyPage,
    itemGate:params=>params.id==='item-2' ? new Promise(done=>{release=done;}) : undefined,
  });
  await ready(f);
  assert.equal(await f.view.loadRevisionPage(),true);
  assert.equal(rows(f).length,20);
  const selection=f.view.selectItem('item-2');
  assert.equal(rows(f).length,0);
  assert.equal(f.node('settings-kb-revision-pager').hidden,true);
  assert.equal(await f.view.loadRevisionPage(),false);
  release();
  assert.equal(await selection,true);
  assert.equal(rows(f).length,0);
});

const HISTORY_A='aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa', HISTORY_B='bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb';
function historyButton(f,id,host='settings-kb-items') {
  return descendants(f.node(host)).find(n=>n.getAttribute('data-history-item-id')===id);
}

test('independent list history reads metadata with no full item load or fabricated editor',async t=>{
  const f=fixture(t,[makeItem(HISTORY_A,[])],{query:historyPage,itemResult:()=>{throw Error('oversized legacy item');}});
  assert.equal(await f.view.load(),true);
  assert.equal(f.node('settings-kb-item-detail').hidden,true);
  assert.equal(f.node('settings-kb-history-section').hidden,true);
  const button=historyButton(f,HISTORY_A);assert.ok(button);assert.equal(button.disabled,false);
  assert.equal(await button.onclick(),true);
  assert.equal(f.calls.some(c=>c.method==='kb.item.get'),false);
  assert.equal(f.node('settings-kb-item-detail').hidden,true);
  assert.equal(f.node('settings-kb-item-body').value,'');
  assert.equal(f.node('settings-kb-history-section').hidden,false);
  assert.match(f.node('settings-kb-history-target').textContent,new RegExp(HISTORY_A));
  assert.equal(rows(f).length,20);
  assert.equal(f.node('settings-kb-revision-return').hidden,true);
  f.node('settings-kb-revision-return').onclick();
  assert.equal(rows(f).length,20,'a hidden snapshot control cannot erase independent history');
  assert.equal(await f.view.moveRevisionPage(1),true);
  assert.equal(rows(f).length,5);
  assert.equal(historyCalls(f).at(-1).params.item_id,HISTORY_A);
  assert.equal(f.calls.some(c=>c.method==='kb.item.get'),false);
});

test('independent history and saved changes preserve another item editor and unsaved draft',async t=>{
  const f=fixture(t,[makeItem(HISTORY_A,[]),makeItem(HISTORY_B,[])],{query:historyPage,detail:params=>({
    scope:params.scope,item_id:params.item_id,revision:historyRow(36,params.item_id),coverage:'recorded_changes',
    changes:{state:'inline',value:{body:{before:'old',after:'new'}},fingerprint:{sha256:'a'.repeat(64),bytes:39}},
    reviews:{relationship:'applied_version_reference',total:0,limit:10,truncated:false,entries:[]},
  })});
  await ready(f,HISTORY_A);
  f.node('settings-kb-item-title').value='unsaved title';f.node('settings-kb-item-body').value='unsaved body';
  const before=f.calls.filter(c=>c.method==='kb.item.get').length;
  assert.equal(await f.view.selectHistory(HISTORY_B),true);
  assert.equal(await f.view.revisionDetail.open(historyRow(36,HISTORY_B).id),true);
  assert.equal(f.node('settings-kb-item-title').value,'unsaved title');
  assert.equal(f.node('settings-kb-item-body').value,'unsaved body');
  assert.equal(f.node('settings-kb-item-detail').hidden,false);
  assert.equal(JSON.parse(f.node('settings-kb-item-detail-json').textContent).id,HISTORY_A);
  assert.match(f.node('settings-kb-history-target').textContent,new RegExp(HISTORY_B));
  await f.view.moveRevisionPage(1);
  assert.equal(f.node('settings-kb-revision-detail').hidden,true);
  assert.equal(f.node('settings-kb-item-body').value,'unsaved body');
  assert.equal(f.calls.filter(c=>c.method==='kb.item.get').length,before);
  f.state.epoch++;
  const count=f.calls.length;
  assert.equal(await f.view.revisionDetail.open(historyRow(16,HISTORY_B).id),false);
  assert.equal(f.calls.length,count,'a stale history row cannot start a detail read before the next render');
});

test('later independent history survives older full item success, failure and wrong identity',async t=>{
  let finish;
  const f=fixture(t,[makeItem(HISTORY_A,[]),makeItem(HISTORY_B,[])],{query:historyPage,
    itemResult:()=>new Promise((resolve,reject)=>{finish={resolve,reject};})});
  await f.view.load();
  for(const outcome of ['success','failure','wrong']) {
    const pending=f.view.selectItem(HISTORY_A);
    assert.equal(await f.view.selectHistory(HISTORY_B),true);
    if(outcome==='failure')finish.reject(Error('legacy frame too large'));
    else finish.resolve({scope:'workspace',item:makeItem(outcome==='wrong'?HISTORY_B:HISTORY_A,[])});
    assert.equal(await pending,outcome==='success');
    assert.equal(rows(f).length,20);
    assert.match(f.node('settings-kb-history-target').textContent,new RegExp(HISTORY_B));
    assert.equal(f.node('settings-kb-revision-return').hidden,true);
  }
});

test('a newer history choice rejects a pending page and pending detail from the old choice',async t=>{
  let resolvePage,resolveDetail,pendingParams;
  const f=fixture(t,[makeItem(HISTORY_A,[]),makeItem(HISTORY_B,[])],{
    query:params=>params.item_id===HISTORY_A?new Promise(r=>{resolvePage=r;pendingParams=params;}):historyPage(params),
    detail:()=>new Promise(r=>{resolveDetail=r;}),
  });await f.view.load();
  const old=f.view.selectHistory(HISTORY_A);
  assert.equal(await f.view.selectHistory(HISTORY_B),true);
  resolvePage(historyPage(pendingParams));assert.equal(await old,false);
  assert.match(f.node('settings-kb-history-target').textContent,new RegExp(HISTORY_B));
  const detail=f.view.revisionDetail.open(historyRow(36,HISTORY_B).id);
  const next=f.view.selectHistory(HISTORY_A);
  assert.equal(f.node('settings-kb-revision-detail').hidden,true);
  resolveDetail({scope:'workspace',item_id:HISTORY_B});assert.equal(await detail,false);
  resolvePage(historyPage(pendingParams));assert.equal(await next,true);
});

test('independent history refuses stale metadata and discards pages across authority context changes',async t=>{
  let finish,params;
  const f=fixture(t,[makeItem(HISTORY_A,[])],{query:args=>new Promise(r=>{params=args;finish=r;})});
  const changes=[()=>f.state.connectionEpoch++,()=>f.state.epoch++,()=>{f.state.session={id:'new-session'};},
    ()=>f.state.capabilities.delete(KB_REVISION_QUERY),()=>f.state.capabilities.delete(KB_CAPABILITIES[0]),
    ()=>{f.state.authenticated=false;}];
  for(const change of changes) {
    f.state.authenticated=true;f.state.capabilities=new Set([...KB_CAPABILITIES,KB_REVISION_QUERY]);
    f.view.syncSession();await f.view.load();
    const pending=f.view.selectHistory(HISTORY_A);change();
    const count=f.calls.length;
    assert.equal(await f.view.loadRevisionPage(),false,'no stale target is sent under a changed context');
    assert.equal(await f.view.selectHistory(HISTORY_A),false,'old metadata cannot admit a new context');
    assert.equal(f.calls.length,count);
    f.view.syncSession();finish(historyPage(params));assert.equal(await pending,false);
    assert.equal(f.node('settings-kb-history-section').hidden,true);
    assert.equal(rows(f).length,0);
  }
});

test('search cards display concise scores without losing small, signed values',async t=>{
  const rows = [['strong',-12.3456789,'-12.35'], ['small',-0.000001234567,'-0.000001235'],
    ['zero',0,'0'], ['unavailable',null,'—']];
  const hits = rows.map(([id,score])=>({id,title:id,snippet:'match',score,tags:['Tag']}));
  const f=fixture(t,[],{search:params=>({scope:params.scope,hits,offset:0,limit:20,total:hits.length})});
  await f.view.load();f.node('settings-kb-search-query').value='match';
  f.node('settings-kb-search').onclick();
  await new Promise(resolve=>setImmediate(resolve));
  const cards = f.node('settings-kb-search-results').children;
  assert.deepEqual(cards.map(card=>card.children[0].textContent), rows.map(([id])=>id));
  assert.deepEqual(cards.map(card=>card.children.find(node=>node.textContent.startsWith('id：')).textContent),
    rows.map(([id,_score,shown])=>'id：'+id+' · score '+shown+' · tags Tag'));
  assert.deepEqual(hits.map(hit=>hit.score), rows.map(([,score])=>score));
});

test('search-only history uses current result metadata without requiring the item on the list page',async t=>{
  const hit=makeItem(HISTORY_B,[]);
  const f=fixture(t,[makeItem(HISTORY_A,[])],{query:historyPage,search:params=>({scope:params.scope,
    hits:[{id:hit.id,title:hit.title,snippet:'match'}],offset:0,limit:20,total:1})});
  await f.view.load();f.node('settings-kb-search-query').value='match';
  f.node('settings-kb-search').onclick();
  await new Promise(r=>setImmediate(r));
  const button=historyButton(f,HISTORY_B,'settings-kb-search-results');assert.ok(button);
  assert.equal(await button.onclick(),true);
  assert.equal(historyCalls(f).at(-1).params.item_id,HISTORY_B);
  assert.equal(f.calls.some(c=>c.method==='kb.item.get'),false);
});

test('legacy capability and unknown summary IDs cannot open independent history',async t=>{
  const f=fixture(t,[makeItem(HISTORY_A,[])]);await f.view.load();
  assert.equal(historyButton(f,HISTORY_A),undefined);
  const before=f.calls.length;assert.equal(await f.view.selectHistory(HISTORY_A),false);
  f.state.capabilities.add(KB_REVISION_QUERY);f.view.render();
  for(const id of [HISTORY_B,'','not-a-uuid','00000000-0000-0000-0000-000000000000'])
    assert.equal(await f.view.selectHistory(id),false);
  assert.equal(f.calls.length,before);
});

test('global independent history denial clears the read projection and never reuses a prior grant',async t=>{
  let denied=false;
  const f=fixture(t,[makeItem(HISTORY_A,[])],{query:params=>{
    if(denied)throw Object.assign(Error('revoked'),{data:{code:'kb_grant_denied'}});
    return historyPage(params);
  }});
  f.node('settings-kb-scope').value='global';f.node('settings-kb-scope').onchange();
  await new Promise(r=>setImmediate(r));
  assert.equal(await f.view.selectHistory(HISTORY_A),true);
  denied=true;assert.equal(await f.view.moveRevisionPage(1),false);
  assert.equal(f.node('settings-kb-history-section').hidden,true);
  const before=f.calls.length;assert.equal(await f.view.selectHistory(HISTORY_A),false);
  assert.equal(f.calls.length,before);assert.equal(rows(f).length,0);
});

for (const origin of ['detail','summary-same','summary-other']) {
  test('approval synchronizes only its history target: '+origin,async t=>{
    const prior=historyRow(10,HISTORY_A),next=historyRow(11,HISTORY_A);
    const item={...makeItem(HISTORY_A,[prior]),revision:10};
    const updated={...item,title:'Approved title',revision:11,revisions:[next,prior]};
    let proposal={scope:'workspace',id:'proposal-history',target_item_id:HISTORY_A,base_revision:10,
      candidate:{title:updated.title},reason:'test',revision:1,status:'pending_review'};
    const f=fixture(t,[item,makeItem(HISTORY_B,[])],{
      query:params=>historyPage(params,params.item_id===HISTORY_A
        ?{latest:proposal.status==='approved'?11:10,oldest:1}:{}),
      detail:params=>({scope:params.scope,item_id:params.item_id,revision:historyRow(36,params.item_id),
        coverage:'recorded_changes',changes:{state:'inline',value:{status:'active'},fingerprint:{sha256:'a'.repeat(64),bytes:19}},
        reviews:{relationship:'applied_version_reference',total:0,limit:10,truncated:false,entries:[]}}),
      review:method=>{
        if(method==='kb.proposal.list')return {scope:'workspace',total:1,offset:0,limit:20,proposals:[proposal]};
        if(method==='kb.proposal.get')return {scope:'workspace',proposal};
        if(method==='kb.proposal.approve') {
          proposal={...proposal,status:'approved',revision:2,applied_revision:11};
          return {scope:'workspace',proposal,item:updated};
        }
        throw Error('unexpected review call');
      },
    });
    await ready(f,HISTORY_A);await new Promise(r=>setImmediate(r));
    if(origin==='detail')await f.view.loadRevisionPage();
    else await f.view.selectHistory(origin==='summary-same'?HISTORY_A:HISTORY_B);
    if(origin==='summary-other')assert.equal(await f.view.revisionDetail.open(historyRow(36,HISTORY_B).id),true);
    const queries=historyCalls(f).length;
    descendants(f.node('settings-kb-review-list')).find(n=>n.tagName==='BUTTON').onclick();
    await new Promise(r=>setImmediate(r));
    assert.equal(f.node('settings-kb-review-approve').disabled,false);
    f.node('settings-kb-review-approve').onclick();await new Promise(r=>setImmediate(r));
    assert.equal(f.view.data().selected.revision,11);
    assert.equal(historyCalls(f).length,queries,'approval never automatically rereads retained history');
    if(origin==='detail') {
      assert.deepEqual(rows(f).map(row=>row.getAttribute('data-rev-seq')),['10','11']);
      assert.equal(f.node('settings-kb-confidence-history').getAttribute('data-history-source'),'kb.item.get');
    } else if(origin==='summary-same') {
      assert.equal(rows(f).length,0);assert.match(f.node('settings-kb-revision-status').textContent,/条目已变化/);
      assert.equal(f.node('settings-kb-revision-return').hidden,true);
      assert.equal(await f.view.loadRevisionPage(),true);assert.equal(rows(f).length,11);
    } else {
      assert.equal(rows(f).length,20);assert.match(f.node('settings-kb-history-target').textContent,new RegExp(HISTORY_B));
      assert.equal(f.node('settings-kb-revision-detail').hidden,false,'an unrelated editor update preserves the independent saved detail');
    }
  });
}
