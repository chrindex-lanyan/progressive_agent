import test from 'node:test';
import assert from 'node:assert/strict';
import {createHistoryGrants,parseHistoryGrants} from '../../static/history-grants.mjs';
import {createState,selectSession} from '../../static/state.mjs';
import {Node,doc} from './fake-dom.mjs';

const id=n=>`00000000-0000-4000-8000-${String(n).padStart(12,'0')}`;
const grant={grant_id:id(1),created_by:id(2),workspace_id:id(3),consumer_session_id:id(4),source_session_id:id(5),created_at:'2026-11-08T10:00:00Z'};
const event={event_id:id(6),action:'granted',occurred_at:grant.created_at,actor:grant.created_by,grant};
const response=(grants=[grant],events=[event])=>({session_history:{version:1,target:'session_history',scope:'read',grants,history:{retention:'current_client_memory',limit:128,truncated:false,events}}});
const artifactGrant={...grant,grant_id:id(10),target:'session_artifacts'};
const both=()=>({...response(),session_artifacts:{...response().session_history,target:'session_artifacts',grants:[artifactGrant],history:{...response().session_history.history,events:[{...event,event_id:id(11),grant:artifactGrant}]}}});
const deferred=()=>{let resolve;const promise=new Promise(done=>{resolve=done;});return {resolve,promise};};
function fixture(t,handler=()=>response(),options={}) {
  const nodes=new Map(),node=id=>{if(!nodes.has(id))nodes.set(id,new Node('div'));return nodes.get(id);};
  const previous=globalThis.document;globalThis.document={...doc,getElementById:node};t.after(()=>{globalThis.document=previous;});
  const state=createState();state.authenticated=true;state.capabilities=new Set(['grant.session_history']);selectSession(state,{id:id(4),title:'receiver'});
  state.sessions=[state.session,{id:id(5),title:'<img onerror=bad()> source'}];
  const calls=[],errors=[];
  const view=createHistoryGrants(state,{rpc:{call(method,params){calls.push({method,params});return handler(method,params);}},onError:error=>errors.push(error.message),...options});
  view.render();return {state,view,node,calls,errors};
}
test('history grants require explicit creation and never run or read source content',async t=>{
  const f=fixture(t);assert.equal(f.calls.length,0);f.node('history-grant-source').value=id(5);
  await f.view.create();
  assert.deepEqual(f.calls.map(c=>c.method),['grant.grant','grant.list']);
  assert.deepEqual(f.calls[0].params,{target:'session_history',scopes:['read'],consumer_session_id:id(4),source_session_id:id(5)});
  assert.equal(f.node('history-grant-source').value,id(5));assert.equal(f.node('history-grant-list').children.length,1);
  assert.match(f.node('history-grant-records').textContent,/授予/);
  assert.match(f.node('history-grant-options').children[0].getAttribute('label'),/<img onerror/);
  await f.view.revoke(id(1));assert.equal(f.calls[2].method,'grant.revoke');
});
test('history grants invalidate late reads on selection reconnect logout and peer revoke',async t=>{
  let pending;const f=fixture(t,()=>pending.promise);
  for(const change of [()=>selectSession(f.state,{id:id(7)}),()=>f.state.connectionEpoch++,()=>f.state.authenticated=false,()=>f.view.noteRevoked({target:'session_history',grant_id:id(1)})]) {
    f.state.authenticated=true;selectSession(f.state,{id:id(4)});f.view.render();pending=deferred();const read=f.view.refresh();change();f.view.render();pending.resolve(response());await read;
    assert.equal(f.node('history-grant-list').children.length,0);
  }
});
test('history grant polling preserves drafts and deduplicates while mutation is pending',async t=>{
  const pending=deferred();const f=fixture(t,m=>m==='grant.grant'?pending.promise:response());
  f.node('history-grant-source').value=id(5);const first=f.view.create();await f.view.create();await f.view.refresh();
  assert.equal(f.calls.length,1);pending.resolve({});await first;assert.equal(f.calls.length,2);
  f.node('history-grant-source').value=id(8);await f.view.refresh();assert.equal(f.node('history-grant-source').value,id(8));
});
test('history grants reject malformed metadata and disallow self or unsupported grants',async t=>{
  const f=fixture(t,()=>response([grant,grant]));f.node('history-grant-source').value=id(4);await f.view.create();assert.equal(f.calls.length,0);
  await f.view.refresh();assert.equal(f.errors.length,1);assert.equal(f.node('history-grant-list').children.length,0);
  f.state.capabilities.clear();f.view.render();f.node('history-grant-source').value=id(5);await f.view.create();assert.equal(f.calls.length,1);
  for(const edit of [v=>v.version=2,v=>v.history.retention='durable',v=>v.grants[0].consumer_session_id=id(5),v=>v.history.events.push(v.history.events[0])]) {
    const value=structuredClone(response().session_history);edit(value);assert.throws(()=>parseHistoryGrants(value));
  }
});

test('own revocation notification preserves pending mutation lock',async t=>{
  const pending=deferred();const f=fixture(t,m=>m==='grant.revoke'?pending.promise:response());
  await f.view.refresh();const revoking=f.view.revoke(id(1));
  f.view.noteRevoked({target:'session_history',grant_id:id(1)});
  f.node('history-grant-source').value=id(5);await f.view.create();await f.view.refresh();
  assert.deepEqual(f.calls.map(c=>c.method),['grant.list','grant.revoke']);
  assert.equal(f.node('history-grant-create').disabled,true);
  pending.resolve({revoked:true});await revoking;assert.equal(f.node('history-grant-create').disabled,false);
});

test('artifact scope requires explicit selection and its own capability and snapshot',async t=>{
  const f=fixture(t,()=>both());await f.view.refresh();
  f.node('history-grant-source').value=id(5);f.node('history-grant-target').value='session_artifacts';f.node('history-grant-target').onchange();
  await f.view.create();assert.equal(f.calls.length,1);assert.equal(f.node('history-grant-list').children.length,0);
  f.state.capabilities.add('grant.session_artifacts');f.view.render();await f.view.create();
  assert.deepEqual(f.calls[1].params,{target:'session_artifacts',scopes:['read'],consumer_session_id:id(4),source_session_id:id(5)});
  assert.match(f.node('history-grant-records').textContent,/工具文本产物/);
  assert.equal(f.node('history-grant-list').children[0].children.at(-1).dataset.historyGrant,id(10));
  assert.equal(await f.view.revoke(id(1)),false);await f.view.revoke(id(10));
  assert.equal(f.calls.at(-2).params.grant_id,id(10));
  for(const value of [response().session_history,{...both().session_artifacts,grants:[grant]},{...both().session_artifacts,grants:[{...artifactGrant,target:'session_history'}]}])assert.throws(()=>parseHistoryGrants(value,'session_artifacts'));
});

test('switching scope drops late reads and unrelated revocation leaves current view intact',async t=>{
  const pending=deferred();let slow=true;const f=fixture(t,()=>slow?pending.promise:both());f.state.capabilities.add('grant.session_artifacts');
  const read=f.view.refresh();f.node('history-grant-source').value=id(5);f.node('history-grant-target').value='session_artifacts';f.node('history-grant-target').onchange();
  pending.resolve(both());await read;assert.equal(f.node('history-grant-list').children.length,0);
  slow=false;await f.view.refresh();f.view.noteRevoked({target:'session_history',grant_id:id(1)});
  assert.equal(f.node('history-grant-list').children.length,1);assert.equal(f.node('history-grant-source').value,id(5));
  f.view.noteRevoked({target:'session_artifacts',grant_id:id(10)});assert.equal(f.node('history-grant-list').children.length,0);
});

test('scope changes during a pending mutation retain its lock until response',async t=>{
  const pending=deferred();const f=fixture(t,m=>m==='grant.grant'?pending.promise:both());f.state.capabilities.add('grant.session_artifacts');
  f.node('history-grant-source').value=id(5);const creating=f.view.create();assert.equal(f.node('history-grant-target').disabled,true);
  f.node('history-grant-target').value='session_artifacts';f.node('history-grant-target').onchange();await f.view.create();assert.equal(f.calls.length,1);
  pending.resolve({});await creating;assert.equal(f.node('history-grant-target').disabled,false);assert.equal(f.node('history-grant-list').children.length,0);
  await f.view.refresh();assert.equal(f.node('history-grant-list').children.length,1);
});

const external={...grant,target:'session_history',source_workspace_id:id(20),read_operation_id:id(21)};
const spent=()=>{const g={...external};delete g.read_operation_id;return g;};
function foreign(f) {
  f.state.capabilities.add('grant.cross_workspace');
  f.state.workspaceLifecycle={workspace_id:id(3),execution_available:true};
  f.node('history-grant-workspace').value=id(20);f.node('history-grant-source').value=id(5);f.view.render();
}
test('cross workspace history requires a distinct explicit confirmation with bound identities',async t=>{
  let accept=false;const prompts=[];
  const f=fixture(t,()=>response([external],[]),{confirm:message=>{prompts.push(message);return accept;}});
  foreign(f);assert.equal(await f.view.create(),false);assert.equal(f.calls.length,0);
  accept=true;assert.equal(await f.view.create(),true);
  assert.match(prompts[1],new RegExp(id(20)));assert.match(prompts[1],new RegExp(id(5)));assert.match(prompts[1],new RegExp(id(4)));
  const params=f.calls[0].params;assert.equal(params.confirm,true);assert.match(params.operation_id,/^[0-9a-f-]{36}$/);
  assert.deepEqual({...params,operation_id:'fresh'}, {target:'session_history',scopes:['read'],consumer_session_id:id(4),source_session_id:id(5),source_workspace_id:id(20),confirm:true,operation_id:'fresh'});
  assert.match(f.node('history-grant-list').textContent,/一次新内容读取待使用/);
});
test('cross workspace drafts fail closed without capability identity or valid foreign workspace',async t=>{
  let confirmations=0;const f=fixture(t,()=>response(),{confirm:()=>{confirmations++;return true;}});
  foreign(f);
  for(const change of [
    ()=>f.state.capabilities.delete('grant.cross_workspace'),
    ()=>f.state.workspaceLifecycle=null,
    ()=>f.node('history-grant-workspace').value=id(3),
    ()=>f.node('history-grant-workspace').value='00000000-0000-0000-0000-000000000000',
    ()=>f.node('history-grant-workspace').value='../outside',
    ()=>f.state.workspaceLifecycle.execution_available=false
  ]) {
    foreign(f);change();
    if(f.state.workspaceLifecycle?.execution_available===false)f.state.capabilities.add('workspace.get');
    assert.equal(await f.view.create(),false);
  }
  assert.equal(f.calls.length,0);assert.equal(confirmations,0);
});
test('cross workspace missing browser confirmation never sends an authorization',async t=>{
  const previous=globalThis.confirm;delete globalThis.confirm;t.after(()=>{globalThis.confirm=previous;});
  const f=fixture(t);foreign(f);assert.equal(await f.view.create(),false);assert.equal(f.calls.length,0);
});
test('cross workspace confirmation is invalidated by selection connection scope capability and draft changes',async t=>{
  let change=()=>{};const f=fixture(t,()=>response(),{confirm:()=>{change();return true;}});
  for(const next of [
    ()=>selectSession(f.state,{id:id(7)}),
    ()=>f.state.connectionEpoch++,
    ()=>{f.node('history-grant-target').value='session_artifacts';f.node('history-grant-target').onchange();},
    ()=>f.state.capabilities.delete('grant.cross_workspace'),
    ()=>f.node('history-grant-workspace').value=id(22),
    ()=>f.node('history-grant-source').value=id(23),
    ()=>f.view.noteRevoked({target:'session_history',grant_id:id(1)}),
    ()=>f.state.authenticated=false
  ]) {
    f.state.authenticated=true;selectSession(f.state,{id:id(4)});f.view.render();foreign(f);change=next;
    assert.equal(await f.view.create(),false);
  }
  assert.equal(f.calls.length,0);
});
test('cross workspace renewal uses a new confirmation only after the pending read is consumed',async t=>{
  let snapshot=response([external],[]),confirmations=0;
  const f=fixture(t,()=>snapshot,{confirm:()=>{confirmations++;return true;}});foreign(f);
  await f.view.refresh();assert.equal(await f.view.authorizeNext(id(1)),false);assert.equal(confirmations,0);
  snapshot=response([spent()],[{...event,action:'read_consumed',grant:external}]);
  await f.view.refresh();assert.match(f.node('history-grant-records').textContent,/使用一次授权/);
  assert.match(f.node('history-grant-list').textContent,/需再次手动确认/);
  assert.equal(f.calls.filter(c=>c.method==='grant.grant').length,0);
  await f.view.authorizeNext(id(1));await f.view.refresh();await f.view.authorizeNext(id(1));
  const issued=f.calls.filter(c=>c.method==='grant.grant');assert.equal(issued.length,2);assert.equal(confirmations,2);
  assert.notEqual(issued[0].params.operation_id,issued[1].params.operation_id);
  assert.equal(f.node('history-grant-workspace').value,id(20));
});
test('cross workspace confirmation and pending mutation exclude duplicate actions and refresh',async t=>{
  const pending=deferred();let attempts=0,view;
  const f=fixture(t,m=>m==='grant.grant'?pending.promise:response([external],[]),{confirm:()=>{
    attempts++;void view.create();void view.refresh();return true;
  }});view=f.view;foreign(f);
  const creating=f.view.create();await f.view.create();await f.view.refresh();
  assert.equal(attempts,1);assert.equal(f.calls.length,1);
  assert.equal(f.node('history-grant-workspace').disabled,true);
  pending.resolve({});await creating;assert.equal(f.calls.length,2);assert.equal(f.node('history-grant-workspace').disabled,false);
});
test('cross workspace metadata rejects forged read credits and ambiguous change records',()=>{
  for(const edit of [
    v=>v.grants[0].source_workspace_id=id(3),
    v=>v.grants[0].source_workspace_id=null,
    v=>v.grants[0].read_operation_id=null,
    v=>delete v.grants[0].source_workspace_id,
    v=>v.history.events[0].grant=grant,
    v=>v.history.events[0].grant=spent()
  ]) {
    const value=structuredClone(response([external],[{...event,action:'read_authorized',grant:external}]).session_history);edit(value);
    assert.throws(()=>parseHistoryGrants(value));
  }
  assert.equal(parseHistoryGrants(response([spent()],[{...event,action:'read_consumed',grant:external}]).session_history).grants.length,1);
});
test('cross workspace artifact scope stays separate and lifetime changes clear foreign drafts',async t=>{
  const artifact={...external,target:'session_artifacts'};
  const f=fixture(t,()=>({...response([],[]),session_artifacts:{...response([artifact],[]).session_history,target:'session_artifacts'}}),{confirm:()=>true});
  foreign(f);f.state.capabilities.add('grant.session_artifacts');
  f.node('history-grant-target').value='session_artifacts';f.node('history-grant-target').onchange();await f.view.create();
  assert.equal(f.calls[0].params.target,'session_artifacts');assert.equal(f.calls[0].params.source_workspace_id,id(20));
  f.state.connectionEpoch++;f.view.render();assert.equal(f.node('history-grant-workspace').value,'');assert.equal(f.node('history-grant-source').value,'');
  assert.equal(f.node('history-grant-list').children.length,0);
});

 test('session-lifetime history requires separate confirmation and excludes foreign sources',async t=>{
  const durable={...grant,target:'session_history',lifetime:'session'};
  let accepted=false;
  const f=fixture(t,()=>response([durable]),{confirm:message=>{assert.match(message,/登出、重启/);return accepted;}});
  f.state.capabilities.add('grant.session_history.session_lifetime');
  f.node('history-grant-source').value=id(5);
  assert.equal(await f.view.create(true),false);
  assert.equal(f.calls.length,0);
  accepted=true;
  f.node('history-grant-workspace').value=id(20);
  assert.equal(await f.view.create(true),false);
  assert.equal(f.calls.length,0);
  f.node('history-grant-workspace').value='';
  assert.equal(await f.view.create(true),true);
  assert.equal(f.calls[0].params.lifetime,'session');
  assert.match(f.node('history-grant-list').textContent,/登出、重启/);
  assert.equal(await f.view.revoke(durable.grant_id),true);
  assert.deepEqual(f.calls[2],{method:'grant.revoke',params:{grant_id:durable.grant_id,lifetime:'session'}});
  assert.throws(()=>parseHistoryGrants(response([{...durable,source_workspace_id:id(20)}]).session_history));
 });

test('the receiver can see and revoke a timed context grant from the existing history panel',async t=>{
  const source={grant_id:id(9),source_workspace_id:id(8),source_session_id:id(5),consumer_workspace_id:id(3),
    consumer_session_id:id(4),lifetime:'ten_minutes',expires_at:'2026-12-07T10:10:00Z'};
  let active=[source];const hostCalls=[];
  const f=fixture(t,undefined,{rpc:{call:async()=>response([],[]),host:async(method,params)=>{
    hostCalls.push({method,params});
    if(method==='workbench.context_grant.revoke')active=[];
    return {grants:active};
  }}});
  f.state.workbench=true;f.state.workspaceId=id(3);f.state.hostCapabilities.add('workbench.context_grant');
  await f.view.refresh();
  assert.match(f.node('history-grant-list').textContent,/10 分钟授权/);
  await f.view.revoke(id(9));
  assert.deepEqual(hostCalls[1],{method:'workbench.context_grant.revoke',params:{
    workspace_id:id(3),session_id:id(4),grant_id:id(9),
  }});
  assert.equal(f.node('history-grant-list').children.length,0);
});
