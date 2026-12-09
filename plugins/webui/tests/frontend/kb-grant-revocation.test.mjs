import test from 'node:test';
import assert from 'node:assert/strict';
import {Node} from './fake-dom.mjs';
import {createState} from '../../static/state.mjs';
import {createKbView,KB_CAPABILITIES} from '../../static/views/kb.mjs';

const grant={grant_id:'g-read',subject:'client',scope:'read',target:'global',created_at:'now'};
const secret={id:'item',category_id:'cat',title:'private title',body:'private body',status:'active',revision:1,tags:[],related_labels:[],evidence:[],relations:[],revisions:[]};
const deferred=()=>{let resolve;const promise=new Promise(done=>{resolve=done;});return {resolve,promise};};
const drain=async()=>{for(let i=0;i<12;i++)await new Promise(resolve=>setImmediate(resolve));};
const summaryId='00000000-0000-4000-8000-000000000001';
const summaryText=text=>({text,bytes:new TextEncoder().encode(text).length,truncated:false});
const summaryItem={...secret,id:summaryId,three_elements:{process:summaryText('private summary <script>unsafe()</script>'),
  structure:summaryText('parts'),relation_summary:summaryText('related')}};
const summarySearch={scope:'global',total:1,offset:0,limit:20,hits:[{...summaryItem,snippet:'private snippet',
  relations:{active_endpoints_only:true,total:0,omitted:0,limit:3,items:[]}}]};
const summaryGraph={scope:'global',item_id:summaryId,depth:1,nodes:[summaryItem],edges:[]};
function fixture(t,override=()=>undefined){
  const nodes=new Map(),node=id=>{if(!nodes.has(id))nodes.set(id,Object.assign(new Node('div'),{value:'',disabled:false,hidden:false,checked:false,open:false}));return nodes.get(id);};
  const old=globalThis.document;globalThis.document={createElement:tag=>new Node(tag),createElementNS:(_ns,tag)=>new Node(tag),createTextNode:value=>new Node('#text',String(value)),getElementById:node};t.after(()=>{globalThis.document=old;});
  const state=createState();state.authenticated=true;state.session={id:'session'};state.capabilities=new Set(KB_CAPABILITIES);
  let grants=[grant];const calls=[];
  const rpc={async call(method,params){calls.push({method,params});const result=override(method,params);if(result!==undefined)return result;
    if(method==='grant.list')return {grants};
    if(method==='grant.revoke'){grants=[];return {revoked:true,grant};}
    if(method==='kb.observe.summary')return {scope:params.scope,counts:{items:1},usage:{used_bytes:1},capabilities:KB_CAPABILITIES};
    if(method==='kb.category.list')return {scope:params.scope,categories:[{id:'cat',name:'private category'}]};
    if(method==='kb.tag.list')return {scope:params.scope,tags:[]};
    if(method==='kb.item.list')return {scope:params.scope,items:[secret],offset:0,limit:50,total:1};
    if(method==='kb.item.get')return {scope:params.scope,item:secret};
    throw Error(method);
  }};
  const view=createKbView(state,{rpc,onStatus:()=>{}});
  return {node,state,view,calls};
}
async function global(f){f.node('settings-kb-scope').value='global';f.node('settings-kb-scope').onchange();await drain();assert.equal(f.view.isLoaded(),true);}
async function revoke(f){f.node('settings-kb-grant-select').value=grant.grant_id;f.node('settings-kb-grant-revoke').onclick();await drain();}

test('search and graph summaries render from authorized responses and purge with peer read revocation',async t=>{
  const f=fixture(t,method=>method==='kb.item.get'?{scope:'global',item:summaryItem}
    :method==='kb.search'?summarySearch:method==='kb.relation.list'?summaryGraph:undefined);
  await global(f);await f.view.selectItem(summaryId);const before=f.calls.filter(c=>c.method==='kb.item.get').length;
  f.node('settings-kb-search').onclick();await drain();await f.view.loadGraph();
  for(const host of ['settings-kb-search-results','settings-kb-graph-nodes'])assert.match(f.node(host).textContent,/private summary <script>/);
  assert.equal(f.calls.filter(c=>c.method==='kb.item.get').length,before,'rendering must not request detail');
  const calls=f.calls.length;
  f.view.noteGrantRevoked({grant_id:grant.grant_id,scope:'read',target:'global'});f.view.render();
  for(const host of ['settings-kb-search-results','settings-kb-graph-nodes'])assert.doesNotMatch(f.node(host).textContent,/private summary/);
  assert.equal(f.calls.length,calls);
});

test('summary reads admitted before revocation cannot restore search or graph when delivered late',async t=>{
  const search=deferred(),graph=deferred();
  const f=fixture(t,method=>method==='kb.item.get'?{scope:'global',item:summaryItem}
    :method==='kb.search'?search.promise:method==='kb.relation.list'?graph.promise:undefined);
  await global(f);await f.view.selectItem(summaryId);
  f.node('settings-kb-search').onclick();await drain();const reading=f.view.loadGraph();await drain();
  assert.equal(f.calls.filter(c=>c.method==='kb.search').length,1);
  assert.equal(f.calls.filter(c=>c.method==='kb.relation.list').length,1);
  f.view.noteGrantRevoked({grant_id:grant.grant_id,scope:'read',target:'global'});
  search.resolve(summarySearch);graph.resolve(summaryGraph);await reading;await drain();f.view.render();
  for(const host of ['settings-kb-search-results','settings-kb-graph-nodes'])assert.doesNotMatch(f.node(host).textContent,/private summary/);
  assert.equal(f.view.isBusy(),false);
});

test('revoking global read purges cached body, list, summary and copied editor fields',async t=>{
  const f=fixture(t);await global(f);await f.view.selectItem(secret.id);
  assert.equal(f.view.data().selected.body,secret.body);await revoke(f);
  assert.equal(f.view.data().selected,null);assert.deepEqual(f.view.data().items,[]);assert.equal(f.view.data().summary,null);
  assert.equal(f.node('settings-kb-item-body').value,'');assert.doesNotMatch(f.node('settings-kb-items').textContent,/private/);
  assert.equal(f.node('settings-kb-item-detail-json').textContent,'');
});

test('a detail admitted before revoke cannot refill the cleared cache when its response arrives late',async t=>{
  const pending=deferred();const f=fixture(t,(method)=>method==='kb.item.get'?pending.promise:undefined);await global(f);
  const reading=f.view.selectItem(secret.id);await revoke(f);pending.resolve({scope:'global',item:secret});await reading;
  assert.equal(f.view.data().selected,null);assert.equal(f.node('settings-kb-item-body').value,'');
});

test('grant.list arriving after logout cannot restore old client authority',async t=>{
  const pending=deferred();const f=fixture(t,method=>method==='grant.list'?pending.promise:undefined);
  const loading=f.view.load();f.state.authenticated=false;f.view.clear();pending.resolve({grants:[grant]});await loading;
  assert.deepEqual(f.view.data().grants,[]);assert.equal(f.calls.filter(call=>call.method.startsWith('kb.')).length,0);
});

test('reconnection removes cached global content and rejects previous connection responses',async t=>{
  let delayed=false;const pending=deferred();const f=fixture(t,method=>method==='kb.item.get'&&delayed?pending.promise:undefined);
  await global(f);await f.view.selectItem(secret.id);delayed=true;
  const reading=f.view.selectItem(secret.id);f.state.connectionEpoch++;f.view.syncSession(false);
  assert.deepEqual(f.view.data().grants,[]);assert.equal(f.view.data().summary,null);
  pending.resolve({scope:'global',item:secret});await reading;assert.equal(f.view.data().selected,null);
  assert.equal(f.node('settings-kb-item-detail-json').textContent,'');
});

test('an uncertain revoke keeps caches cleared without retrying the mutation',async t=>{
  const f=fixture(t,method=>method==='grant.revoke'?Promise.reject(Error('response lost')):undefined);
  await global(f);await f.view.selectItem(secret.id);await revoke(f);
  assert.equal(f.view.data().selected,null);assert.equal(f.view.isBusy(),false);
  assert.equal(f.calls.filter(call=>call.method==='grant.revoke').length,1);
  assert.equal(f.calls.filter(call=>call.method==='grant.grant').length,0);
});

test('server read denial removes existing content and releases the busy state for explicit refresh',async t=>{
  let denied=false;const f=fixture(t,method=>method==='kb.search'&&denied?Promise.reject(Object.assign(Error('grant denied'),{data:{code:'kb_grant_denied'}})):undefined);
  await global(f);await f.view.selectItem(secret.id);denied=true;
  f.node('settings-kb-search-query').value='private';f.node('settings-kb-search').onclick();await drain();
  assert.equal(f.view.data().selected,null);assert.equal(f.view.data().summary,null);assert.equal(f.view.isBusy(),false);
  assert.equal(f.node('settings-kb-item-body').value,'');assert.equal(f.node('settings-kb-refresh').disabled,false);
});

test('revoking only write authority keeps data covered by a surviving read grant',async t=>{
  const write={...grant,grant_id:'g-write',scope:'write'};let writeActive=true;
  const f=fixture(t,method=>{
    if(method==='grant.list')return {grants:writeActive?[grant,write]:[grant]};
    if(method==='grant.revoke'){writeActive=false;return {revoked:true,grant:write};}
  });
  await global(f);await f.view.selectItem(secret.id);f.node('settings-kb-grant-select').value=write.grant_id;
  f.node('settings-kb-grant-revoke').onclick();await drain();
  assert.equal(f.view.data().selected.body,secret.body);assert.equal(f.view.data().grants.length,1);
});

test('logout and scope changes clear source values copied into the edit form',async t=>{
  const f=fixture(t);await global(f);await f.view.selectItem(secret.id);
  f.node('settings-kb-scope').value='workspace';f.node('settings-kb-scope').onchange();await drain();
  assert.equal(f.node('settings-kb-item-body').value,'');
  await global(f);await f.view.selectItem(secret.id);f.state.authenticated=false;f.view.clear();
  assert.equal(f.node('settings-kb-item-body').value,'');assert.equal(f.node('settings-kb-item-detail-json').textContent,'');
});

test('switching session during grant creation releases controls and discards the old follow-up',async t=>{
  const pending=deferred();const f=fixture(t,method=>method==='grant.grant'?pending.promise:undefined);
  await f.view.load();f.view.syncSession(false);f.node('settings-kb-grant-read').onclick();
  assert.equal(f.view.isBusy(),true);const before=f.calls.length;
  f.state.session={id:'other'};f.state.epoch++;f.view.syncSession(false);
  pending.resolve({grants:[grant]});await drain();
  assert.equal(f.view.isBusy(),false);assert.equal(f.calls.length,before);
  assert.equal(f.node('settings-kb-refresh').disabled,false);
});

test('peer read revocation clears every cached copy even without a selected session',async t=>{
  const f=fixture(t);await global(f);await f.view.selectItem(secret.id);f.state.session=null;
  const before=f.calls.length;
  assert.equal(f.view.noteGrantRevoked({grant_id:grant.grant_id,scope:'read',target:'global'}),true);
  assert.equal(f.view.data().selected,null);assert.equal(f.view.data().summary,null);
  assert.deepEqual(f.view.data().grants,[]);assert.equal(f.node('settings-kb-item-body').value,'');
  assert.equal(f.node('settings-kb-item-detail-json').textContent,'');assert.equal(f.calls.length,before);
  assert.equal(f.node('settings-kb-grant-select').value,'');
});

test('peer revocation invalidates pending grant lists and detail reads',async t=>{
  let delayed=false;const detail=deferred(),grants=deferred();
  const f=fixture(t,method=>delayed&&method==='kb.item.get'?detail.promise:delayed&&method==='grant.list'?grants.promise:undefined);
  await global(f);delayed=true;const reading=f.view.selectItem(secret.id),checking=f.view.reconcileGrants();
  f.view.noteGrantRevoked({grant_id:grant.grant_id,scope:'read',target:'global'});
  grants.resolve({grants:[grant]});detail.resolve({scope:'global',item:secret});await Promise.all([reading,checking]);
  assert.equal(f.view.data().selected,null);assert.deepEqual(f.view.data().grants,[]);
});

test('peer write-only revocation retains read cache and rejects malformed or unauthenticated notifications',async t=>{
  const f=fixture(t);await global(f);await f.view.selectItem(secret.id);
  assert.equal(f.view.noteGrantRevoked({grant_id:'write',scope:'write',target:'global'}),true);
  for(const payload of [null,[],{}, {...grant,scope:'owner'}, {...grant,target:'workspace'}, {...grant,grant_id:''}])assert.equal(f.view.noteGrantRevoked(payload),false);
  f.state.authenticated=false;assert.equal(f.view.noteGrantRevoked(grant),false);
  assert.equal(f.view.data().selected.body,secret.body);
});

test('periodic Grant reconciliation detects a lost revoke followed by a new read Grant',async t=>{
  let active=[grant];const f=fixture(t,method=>method==='grant.list'?{grants:active}:undefined);
  await global(f);await f.view.selectItem(secret.id);const before=f.calls.length;
  active=[{...grant,grant_id:'replacement'}];assert.equal(await f.view.reconcileGrants(),true);
  assert.equal(f.view.data().selected,null);assert.equal(f.node('settings-kb-item-body').value,'');
  assert.equal(f.view.data().grants[0].grant_id,'replacement');
  assert.deepEqual(f.calls.slice(before).map(c=>c.method),['grant.list']);
});

test('unchanged periodic Grants and peer write revocation preserve unsaved editor text',async t=>{
  const f=fixture(t);await global(f);await f.view.selectItem(secret.id);
  f.node('settings-kb-item-body').value='unsaved draft';
  await f.view.reconcileGrants();assert.equal(f.node('settings-kb-item-body').value,'unsaved draft');
  f.view.noteGrantRevoked({grant_id:'write',scope:'write',target:'global'});
  assert.equal(f.node('settings-kb-item-body').value,'unsaved draft');
});

test('periodic checks coalesce and stop after an unreadable authority state clears all global caches',async t=>{
  let delayed=false;const check=deferred();const f=fixture(t,method=>delayed&&method==='grant.list'?check.promise:undefined);
  await global(f);await f.view.selectItem(secret.id);delayed=true;const before=f.calls.length;
  const first=f.view.reconcileGrants(),second=f.view.reconcileGrants();assert.equal(first,second);
  check.resolve({unexpected:true});assert.equal(await first,false);await second;
  assert.equal(f.view.data().selected,null);assert.deepEqual(f.view.data().grants,[]);
  assert.equal(await f.view.reconcileGrants(),false);assert.equal(f.calls.length,before+1);
});

test('a notification before the local revoke response does not unlock or repeat that mutation',async t=>{
  const pending=deferred();let active=true;
  const f=fixture(t,method=>{
    if(method==='grant.list')return {grants:active?[grant]:[]};
    if(method==='grant.revoke'){active=false;return pending.promise;}
  });
  await global(f);f.node('settings-kb-grant-select').value=grant.grant_id;f.node('settings-kb-grant-revoke').onclick();
  f.view.noteGrantRevoked(grant);assert.equal(f.view.isBusy(),true);
  assert.equal(f.node('settings-kb-grant-read').disabled,true);f.node('settings-kb-grant-read').onclick();
  assert.equal(await f.view.reconcileGrants(),false);
  pending.resolve({revoked:true,grant});await drain();
  assert.equal(f.view.isBusy(),false);assert.equal(f.calls.filter(c=>c.method==='grant.revoke').length,1);
  assert.equal(f.calls.filter(c=>c.method==='grant.grant').length,0);
});

const recordGrant={...grant,grant_id:'00000000-0000-4000-8000-000000000001',created_at:'2026-11-08T00:00:00Z',created_by:'client'};
const record={event_id:'00000000-0000-4000-8000-000000000002',action:'granted',occurred_at:recordGrant.created_at,actor:'client',grant:recordGrant};
const history={version:1,retention:'current_client_memory',limit:128,truncated:false,events:[record]};

test('explicit authority refresh reads history without global permission or KB reads',async t=>{
  const revoked={...record,event_id:'00000000-0000-4000-8000-000000000003',action:'revoked'};
  const f=fixture(t,method=>method==='grant.list'?{grants:[],history:{...history,events:[revoked,record]}}:undefined);
  assert.equal(await f.view.refreshGrants(),true);
  assert.deepEqual(f.calls.map(c=>c.method),['grant.list']);assert.deepEqual(f.view.data().grants,[]);
  assert.equal(f.view.data().grantHistory.events.length,2);
  assert.match(f.node('settings-kb-grant-history-list').textContent,/撤销全局读取/);
  assert.equal(f.view.isLoaded(),false);assert.equal(f.view.isBusy(),false);
});

test('manual Grant refresh preserves unsaved edits and coalesces repeated user clicks',async t=>{
  let delayed=false;const pending=deferred();
  const f=fixture(t,method=>method==='grant.list'?(delayed?pending.promise:{grants:[grant],history}):undefined);
  await global(f);await f.view.selectItem(secret.id);f.node('settings-kb-item-body').value='unsaved user text';
  delayed=true;const before=f.calls.length;const first=f.view.refreshGrants();
  assert.equal(f.node('settings-kb-grants-refresh').disabled,true);
  assert.equal(await f.view.refreshGrants(),false);assert.equal(await f.view.reconcileGrants(),false);
  pending.resolve({grants:[grant],history});await first;
  assert.deepEqual(f.calls.slice(before).map(c=>c.method),['grant.list']);
  assert.equal(f.node('settings-kb-item-body').value,'unsaved user text');
  assert.equal(f.node('settings-kb-grants-refresh').disabled,false);
});

test('peer notification marks records stale without fabricating a revoke event',async t=>{
  const f=fixture(t,method=>method==='grant.list'?{grants:[recordGrant],history}:undefined);
  await f.view.refreshGrants();const before=f.calls.length;
  f.view.noteGrantRevoked(recordGrant);
  assert.equal(f.view.data().grantHistoryStale,true);assert.equal(f.view.data().grantHistory.events.length,1);
  assert.equal(f.view.data().grantHistory.events[0].action,'granted');
  assert.match(f.node('settings-kb-grant-history-note').textContent,/待刷新/);
  assert.equal(f.calls.length,before);assert.deepEqual(f.view.data().grants,[]);
});

test('logout and connection changes clear Grant records and refuse late snapshots',async t=>{
  for(const reconnect of [false,true]) {
    let delayed=false;const pending=deferred();
    const f=fixture(t,method=>method==='grant.list'?(delayed?pending.promise:{grants:[recordGrant],history}):undefined);
    await f.view.refreshGrants();assert.equal(f.node('settings-kb-grant-history').hidden,false);
    delayed=true;const reading=f.view.refreshGrants();
    if(reconnect){f.state.connectionEpoch++;f.view.syncSession(false);}else{f.state.authenticated=false;f.view.clear();}
    pending.resolve({grants:[recordGrant],history});await reading;
    assert.equal(f.view.data().grantHistory,null);assert.deepEqual(f.view.data().grants,[]);
    assert.equal(f.node('settings-kb-grant-history').hidden,true);assert.equal(f.node('settings-kb-grant-history-list').textContent,'');
  }
});

test('malformed or missing histories cannot replace the active authority list',async t=>{
  let response={grants:[recordGrant],history};
  const f=fixture(t,method=>method==='grant.list'?response:undefined);
  await f.view.refreshGrants();response={grants:[],history:{...history,retention:'persistent'}};
  await f.view.refreshGrants();assert.deepEqual(f.view.data().grants,[]);assert.equal(f.view.data().grantHistory,null);
  assert.match(f.node('settings-kb-grant-history-note').textContent,/格式无效/);
  assert.equal(f.node('settings-kb-grant-history-list').textContent,'');
  response={grants:[recordGrant]};await f.view.refreshGrants();
  assert.deepEqual(f.view.data().grants,[recordGrant]);assert.equal(f.node('settings-kb-grant-history').hidden,true);
});
