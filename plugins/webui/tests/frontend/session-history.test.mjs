import test from 'node:test';
import assert from 'node:assert/strict';
import {createSessionHistory} from '../../static/session-history.mjs';
import {createState,selectSession} from '../../static/state.mjs';
import {Node,doc,descendants} from './fake-dom.mjs';

const original='中文 needle <img src=x onerror=bad()>',bytes=new TextEncoder().encode(original).length;
const ref={session_id:'s',event_id:'e',seq:'3',role:'user',created_at:'2026-11-08T00:00:00Z',text_version:'visible_text_v1',text_sha256:'a'.repeat(64),text_bytes:bytes,instruction_authority:'none'};
const hit={...ref,text:original,match_start:7,match_end:13,excerpt_start:0,excerpt_end:bytes};
const page=(matches=[hit],next=null)=>({session_id:'s',text_version:'visible_text_v1',matches,has_more:next!==null,next_cursor:next});
const chunk=(text=original,start=0,end=bytes)=>({...ref,text,start_offset:start,next_offset:end,end_of_event:end===bytes});
const deferred=()=>{let resolve;const promise=new Promise(done=>{resolve=done;});return {resolve,promise};};
function fixture(t,handler){
  const nodes=new Map(),node=id=>{if(!nodes.has(id))nodes.set(id,new Node('div'));return nodes.get(id);};
  const old=globalThis.document;globalThis.document={...doc,getElementById:node};t.after(()=>{globalThis.document=old;});
  const state=createState();state.authenticated=true;selectSession(state,{id:'s'});state.capabilities=new Set(['session.search','session.event.get']);
  const calls=[],errors=[];const view=createSessionHistory(state,{rpc:{call(method,params){calls.push({method,params});return handler(method,params);}},onError:(error,target)=>errors.push({message:error.message,target})});
  view.render();node('history-query').value='needle';
  return {state,node,calls,errors,view};
}

test('history search is explicit and renders literal snippets with event references',async t=>{
  const f=fixture(t,()=>page());assert.equal(f.calls.length,0);await f.view.search();
  assert.equal(f.calls[0].method,'session.search');assert.equal(f.calls[0].params.session_id,'s');
  assert.equal(f.calls[0].params.limit,50);assert.equal(f.calls[0].params.snippet_bytes,1024);
  assert.match(f.node('history-results').textContent,/<img src=x/);
  assert.equal(descendants(f.node('history-results')).some(node=>node.tagName==='IMG'),false);
  assert.match(f.node('history-results').textContent,/UTF-8 7–13/);
  assert.equal(f.node('history-more').hidden,true);assert.equal(f.errors.length,0);
});

test('zero-hit scan page remains resumable and sends the exact cursor',async t=>{
  const replies=[page([],'next'),page()];const f=fixture(t,()=>replies.shift());
  await f.view.search();assert.equal(f.node('history-more').hidden,false);assert.match(f.node('history-status').textContent,/还有更多/);
  await f.view.search(true);assert.equal(f.calls[1].params.cursor,'next');assert.match(f.node('history-results').textContent,/needle/);
});

test('search progress follows the requested page and clears when its query changes',async t=>{
  const first=deferred(),more=deferred(),pages=[first,more];
  const f=fixture(t,()=>pages.shift().promise);
  const search=f.node('history-search'),next=f.node('history-more');
  const pending=f.view.search();
  assert.equal(search.ariaBusy,'true');
  assert.equal(next.ariaBusy,'false');
  first.resolve(page([],'next'));await pending;
  assert.equal(search.ariaBusy,'false');
  const pendingMore=f.view.search(true);
  assert.equal(next.ariaBusy,'true');
  assert.equal(search.ariaBusy,'false');
  f.node('history-query').oninput();
  assert.equal(next.ariaBusy,'false');
  assert.equal(search.disabled,false);
  more.resolve(page());await pendingMore;
  assert.equal(f.node('history-results').children.length,0);
});

test('search highlights the exact UTF-8 match in a compact preview and respects the case toggle',async t=>{
  const prefix='🙂'.repeat(100),text=prefix+'NeeDle'+'文'.repeat(100);
  const longHit={...hit,text,match_start:400,match_end:406,text_bytes:706,excerpt_end:706};
  const f=fixture(t,()=>page([longHit]));await f.view.search();
  const nodes=descendants(f.node('history-results'));
  assert.equal(nodes.find(node=>node.tagName==='MARK').textContent,'NeeDle');
  assert.equal(nodes.find(node=>node.className==='history-preview').textContent,'…'+'🙂'.repeat(64)+'NeeDle'+'文'.repeat(64)+'…');
  assert.equal(f.calls[0].params.case_mode,'ascii_insensitive');
  f.node('history-case').click();
  assert.equal(f.node('history-results').children.length,0);
  await f.view.search();assert.equal(f.calls[1].params.case_mode,'sensitive');
});

test('history reader only replaces results after a successful read and returns to the same position',async t=>{
  const pending=deferred(),f=fixture(t,(method,params)=>method==='session.search'?page([hit],params.cursor?null:'next'):pending.promise);
  const list=f.node('history-results'),reader=f.node('history-reader'),matches=f.node('history-matches');
  await f.view.search();assert.equal(reader.hidden,true);assert.equal(matches.hidden,false);
  list.scrollTop=320;const first=list.children[0];
  const read=f.view.read(hit);assert.equal(reader.hidden,true);
  pending.resolve(chunk());await read;
  assert.equal(reader.hidden,false);assert.equal(matches.hidden,true);assert.equal(f.node('history-read-start').hidden,true);
  f.node('history-back').click();
  assert.equal(reader.hidden,true);assert.equal(matches.hidden,false);assert.equal(list.scrollTop,320);
  assert.equal(list.children[0],first);assert.equal(f.calls.length,2);
  await f.view.search(true);
  assert.equal(list.children[0],first);assert.equal(list.children.length,2);assert.equal(list.scrollTop,320);
  f.view.changed();assert.equal(list.scrollTop,0);assert.equal(f.node('history-read-text').textContent,'');
});

test('read uses the source fingerprint and UTF-8 continuation without accumulating unbounded text',async t=>{
  const replies=[chunk('中文',0,6),chunk(original.slice(2),6,bytes)];const f=fixture(t,()=>replies.shift());
  await f.view.read(hit,0);assert.equal(f.calls[0].method,'session.event.get');assert.equal(f.calls[0].params.expected_text_sha256,ref.text_sha256);
  assert.equal(f.calls[0].params.max_bytes,4096);
  assert.equal(f.node('history-read-text').textContent,'中文');assert.equal(f.node('history-read-more').hidden,false);
  await f.view.read(hit,6);assert.equal(f.calls[1].params.offset,6);assert.equal(f.node('history-read-text').textContent,original.slice(2));
  assert.equal(f.node('history-read-start').hidden,false);
  assert.equal(f.node('history-read-more').hidden,true);assert.equal(f.errors.length,0);
});

test('edited search, session, connection and capabilities discard late search and read results',async t=>{
  let pending;const f=fixture(t,()=>pending.promise);
  for(const change of [()=>f.view.changed(),()=>selectSession(f.state,{id:'other'}),()=>f.state.connectionEpoch++,()=>f.state.capabilities.clear()]){
    selectSession(f.state,{id:'s'});f.state.capabilities=new Set(['session.search','session.event.get']);f.view.render();f.node('history-query').value='needle';
    pending=deferred();const search=f.view.search();change();f.view.render();pending.resolve(page());await search;
    assert.equal(f.node('history-results').childNodes.length,0);
  }
  selectSession(f.state,{id:'s'});f.state.capabilities=new Set(['session.search','session.event.get']);f.view.render();
  pending=deferred();const read=f.view.read(hit);f.view.changed();pending.resolve(chunk());await read;
  assert.equal(f.node('history-read-text').textContent,'');assert.equal(f.errors.length,0);
});

test('unsupported or invalid queries send no RPC and concurrent search clicks submit once',async t=>{
  const pending=deferred(),f=fixture(t,()=>pending.promise);
  for(const query of [' ','中'.repeat(86)]) {f.node('history-query').value=query;await f.view.search();}
  assert.equal(f.calls.length,0);
  f.state.capabilities.clear();f.view.render();f.node('history-query').value='needle';await f.view.search();await f.view.read(hit);assert.equal(f.calls.length,0);
  f.state.capabilities=new Set(['session.search','session.event.get']);f.view.render();
  const first=f.view.search();await f.view.search();assert.equal(f.calls.length,1);pending.resolve(page());await first;
});

test('wrong identity, inconsistent UTF-8 ranges, repeated cursor and fingerprint mismatch fail visibly',async t=>{
  const responses=[page([{...hit,session_id:'foreign'}]),page([{...hit,excerpt_end:bytes-1}]),page([],'same'),page([],'same'),{...chunk(),text_sha256:'b'.repeat(64)}];
  const f=fixture(t,()=>responses.shift());await f.view.search();await f.view.search();assert.equal(f.errors.length,2);assert.equal(f.node('history-results').childNodes.length,0);
  await f.view.search();await f.view.search(true);assert.equal(f.errors.length,3);
  await f.view.read(hit);assert.equal(f.errors.length,4);assert.equal(f.node('history-read-text').textContent,'');
});


const workspaceHit={...hit,session_id:'other',session_title:'旧结论',session_title_truncated:false,session_lifecycle:'active',session_revision:3};
const workspacePage=(matches=[workspaceHit],next=null)=>({workspace_id:'w',text_version:'visible_text_v1',matches,has_more:next!==null,next_cursor:next});
const sourceMetadata=(row=workspaceHit)=>({session_id:row.session_id,lifecycle:row.session_lifecycle,revision:row.session_revision});
function workspaceFixture(t,handler,{emptySelection=false}={}) {
  const f=fixture(t,handler);
  f.state.capabilities.add('session.search.page');f.state.capabilities.add('session.metadata');f.state.workspaceLifecycle={workspace_id:'w'};
  if(emptySelection)selectSession(f.state,null);
  f.node('history-scope').value='workspace';f.node('history-lifecycle').value='all';f.view.render();f.node('history-query').value='needle';
  return f;
}
test('workspace search rechecks sources and reads another session without changing the selected conversation',async t=>{
  const f=workspaceFixture(t,method=>method==='session.metadata'?sourceMetadata():method==='session.event.get'?{...chunk(),session_id:'other'}:workspacePage());
  await f.view.search();
  assert.deepEqual(f.calls.map(c=>c.method),['session.search.page','session.metadata']);
  assert.equal(f.calls[0].params.session_id,undefined);assert.equal(f.calls[0].params.lifecycle,'all');
  assert.match(f.node('history-results').textContent,/旧结论/);assert.match(f.node('history-results').textContent,/other/);
  await f.view.read(workspaceHit);
  assert.equal(f.calls.at(-1).params.session_id,'other');assert.equal(f.node('history-read-text').textContent,original);
  assert.equal(f.state.session.id,'s');assert.equal(f.errors.length,0);
});
test('workspace pages replace displayed snippets and reader while zero-hit pages keep continuation',async t=>{
  const second={...workspaceHit,session_id:'last',session_title:'last source'};
  const replies=[workspacePage([workspaceHit],'next'),workspacePage([],'after-empty'),workspacePage([second])];
  const f=workspaceFixture(t,(method,params)=>method==='session.metadata'?sourceMetadata(params.session_id==='last'?second:workspaceHit)
    :method==='session.event.get'?{...chunk(),session_id:'other'}:replies.shift());
  await f.view.search();await f.view.read(workspaceHit);await f.view.search(true);
  assert.equal(f.node('history-results').childNodes.length,0);assert.equal(f.node('history-read-text').textContent,'');
  assert.equal(f.node('history-more').hidden,false);
  await f.view.search(true);assert.match(f.node('history-results').textContent,/last source/);assert.doesNotMatch(f.node('history-results').textContent,/旧结论/);
  assert.deepEqual(f.calls.filter(c=>c.method==='session.search.page').map(c=>c.params.cursor),[undefined,'next','after-empty']);
});
test('workspace rejects foreign identity or lifecycle and checks metadata before publishing text',async t=>{
  let response=workspacePage(),metadata=sourceMetadata();
  const f=workspaceFixture(t,method=>method==='session.metadata'?metadata:response);
  response={...workspacePage(),workspace_id:'foreign'};await f.view.search();assert.equal(f.node('history-results').childNodes.length,0);
  response=workspacePage([{...workspaceHit,session_lifecycle:'deleted'}]);await f.view.search();assert.equal(f.node('history-results').childNodes.length,0);
  response=workspacePage();metadata={...sourceMetadata(),lifecycle:'deleted',revision:4};await f.view.search();
  assert.equal(f.node('history-results').childNodes.length,0);assert.match(f.node('history-status').textContent,/状态已变化/);
  assert.equal(f.errors.length,2);
});
test('other source lifecycle notification clears excerpts and rejects a late body response',async t=>{
  const pending=deferred();
  const f=workspaceFixture(t,method=>method==='session.metadata'?sourceMetadata():method==='session.event.get'?pending.promise:workspacePage());
  await f.view.search();
  f.view.noteState({session:{id:'unrelated'},metadata:{lifecycle:'deleted',revision:4}});
  assert.equal(f.node('history-results').childNodes.length,1);
  f.view.noteState({session:{id:'other'},metadata:{lifecycle:'active',revision:3}});
  assert.equal(f.node('history-results').childNodes.length,1);
  const read=f.view.read(workspaceHit);await Promise.resolve();await Promise.resolve();
  f.view.noteState({session:{id:'other'},metadata:{lifecycle:'deleted',revision:4}});
  pending.resolve({...chunk(),session_id:'other'});await read;
  assert.equal(f.node('history-results').childNodes.length,0);assert.equal(f.node('history-read-text').textContent,'');
});
test('workspace metadata reconciliation works without selection and clears missing notifications or unavailable sources',async t=>{
  let metadata=sourceMetadata(),fail=false;
  const f=workspaceFixture(t,method=>{if(method==='session.metadata'){if(fail)throw Error('source unavailable');return metadata;}return workspacePage();},{emptySelection:true});
  await f.view.search();assert.equal(f.node('history-results').childNodes.length,1);
  metadata={...sourceMetadata(),revision:4};await f.view.reconcile();
  assert.equal(f.node('history-results').childNodes.length,0);
  metadata=sourceMetadata();await f.view.search();fail=true;await f.view.reconcile();
  assert.equal(f.node('history-results').childNodes.length,0);assert.equal(f.node('history-read-text').textContent,'');
  assert.equal(f.errors.length,1);
});
test('workspace source checks bound concurrency and discard results after scope or connection changes',async t=>{
  let active=0,max=0;const pending=[];
  const many=Array.from({length:20},(_,i)=>({...workspaceHit,session_id:'source-'+i,event_id:'event-'+i}));
  const f=workspaceFixture(t,method=>{
    if(method!=='session.metadata')return workspacePage(many);
    active++;max=Math.max(max,active);const p=deferred();pending.push(p);return p.promise.finally(()=>active--);
  });
  const search=f.view.search();await Promise.resolve();
  assert.equal(pending.length,4);assert.equal(max,4);
  f.node('history-scope').value='session';f.view.changed();
  for(let i=0;i<pending.length;i++)pending[i].resolve(sourceMetadata(many[i]));
  await search;assert.equal(pending.length,4);assert.equal(f.node('history-results').childNodes.length,0);
});
test('current session deletion and workspace capability loss clear already displayed history',async t=>{
  const f=workspaceFixture(t,method=>method==='session.metadata'?sourceMetadata():workspacePage());
  await f.view.search();f.state.capabilities.delete('session.search.page');f.view.render();
  assert.equal(f.node('history-results').childNodes.length,0);assert.equal(f.node('history-workspace-option').disabled,true);
  f.node('history-scope').value='session';f.view.changed();f.node('history-query').value='needle';
  // A current-session view also responds immediately to its deletion notification.
  f.view.noteState({session_id:'s',metadata:{lifecycle:'deleted'}});
  assert.equal(f.node('history-read-text').textContent,'');
  f.state.data={metadata:{lifecycle:'deleted'}};f.view.render();const before=f.calls.length;await f.view.search();
  assert.equal(f.calls.length,before);
});
