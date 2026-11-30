import test from 'node:test';
import assert from 'node:assert/strict';
import {createKbModelGrants,parseKbModelGrants} from '../../static/kb-model-grants.mjs';
import {createState,selectSession} from '../../static/state.mjs';
import {Node,doc} from './fake-dom.mjs';
const id=n=>`00000000-0000-4000-8000-${String(n).padStart(12,'0')}`;
const grant={grant_id:id(1),created_by:id(2),workspace_id:id(3),consumer_session_id:id(4),source:{global_scope_id:id(5)},target:'model_global_kb',scope:'read',created_at:'2026-11-09T10:00:00Z'};
const event={event_id:id(6),action:'granted',occurred_at:grant.created_at,actor:grant.created_by,grant};
const response=(grants=[grant],events=[event])=>({model_global_kb:{grants,history:{version:1,retention:'current_client_memory',limit:128,truncated:false,events}}});
const created=()=>({target:grant.target,grants:[grant]});
const revoked=()=>({target:grant.target,grant,revoked:true});
const deferred=()=>{let resolve;const promise=new Promise(done=>{resolve=done;});return {resolve,promise};};
function fixture(t,handler=(m)=>m==='grant.grant'?created():m==='grant.revoke'?revoked():response()) {
  const nodes=new Map(),node=id=>{if(!nodes.has(id))nodes.set(id,new Node('div'));return nodes.get(id);};
  const previous=globalThis.document;globalThis.document={...doc,getElementById:node};t.after(()=>{globalThis.document=previous;});
  const state=createState();state.authenticated=true;state.capabilities=new Set(['grant.model_global_kb']);selectSession(state,{id:id(4),workspace_id:id(3),title:'主会话 <img onerror=bad()>'});state.data={metadata:{lifecycle:'active'}};
  const calls=[],errors=[];const view=createKbModelGrants(state,{rpc:{call(method,params){calls.push({method,params});return handler(method,params);}},onError:error=>errors.push(error.message)});
  view.render();return {state,view,node,calls,errors};
}
test('model global grant is explicit read-only, separate and never starts a run',async t=>{
  const f=fixture(t);assert.equal(f.calls.length,0);assert.match(f.node('kb-model-grant-consumer').textContent,/<img onerror=bad\(\)>/);
  assert.equal(await f.view.create(),true);
  assert.deepEqual(f.calls,[{method:'grant.grant',params:{target:'model_global_kb',scopes:['read'],consumer_session_id:id(4)}},{method:'grant.list',params:{}}]);
  assert.match(f.node('kb-model-grant-list').textContent,/全局资料 · 只读/);
  assert.equal(f.node('kb-model-grant-create').disabled,true);await f.view.create();assert.equal(f.calls.length,2);
  assert.equal(await f.view.revoke(id(1)),true);assert.deepEqual(f.calls.at(-2),{method:'grant.revoke',params:{grant_id:id(1)}});
});
test('model global parser bounds and binds active grants and history',()=>{
  for(const edit of [v=>v.grants[0].scope='write',v=>v.grants[0].target='global',v=>v.grants[0].source.global_scope_id=id(0).replace('4000','0000').replace('8000','0000'),v=>v.grants[0].source.session_id=id(9),v=>v.grants[0].created_at='today',v=>v.grants.push(v.grants[0]),v=>v.grants=Array.from({length:33},(_,i)=>({...grant,grant_id:id(i+10)})),v=>v.history.version=2,v=>v.history.retention='durable',v=>v.history.events.push(v.history.events[0]),v=>v.history.events=Array(129).fill(event),v=>v.history.events[0].actor=id(9),v=>v.history.events[0].action='granted_forever',v=>v.history.events[0].grant={...grant,created_by:id(9)},v=>v.grants[0].workspace_id=id(9)]) {
    const value=structuredClone(response().model_global_kb);edit(value);assert.throws(()=>parseKbModelGrants(value,id(3)));
  }
  const value=response().model_global_kb;value.history.events=[{...event,action:'revoked',actor:'core:session_lifecycle'}];value.history.truncated=true;
  assert.equal(parseKbModelGrants(value,id(3)).truncated,true);
});
test('model global creation requires known active current session and capability',async t=>{
  const f=fixture(t);for(const lifecycle of [null,'archived','deleted']){f.state.data=lifecycle?{metadata:{lifecycle}}:null;await f.view.create();assert.equal(f.node('kb-model-grant-create').disabled,true);}
  f.state.data={metadata:{lifecycle:'active'}};f.state.capabilities.add('workspace.get');f.state.workspaceLifecycle={workspace_id:id(3),execution_available:false};await f.view.create();
  f.state.capabilities.clear();f.view.render();assert.equal(f.node('kb-model-grants').hidden,true);await f.view.create();assert.equal(f.calls.length,0);
});
test('model global ignores reads arriving after context, capability or authority changes',async t=>{
  let pending;const f=fixture(t,()=>pending.promise);
  for(const change of [()=>selectSession(f.state,{id:id(8)}),()=>f.state.connectionEpoch++,()=>f.state.authenticated=false,()=>f.state.capabilities.clear(),()=>f.view.noteRevoked({target:'model_global_kb',grant_id:id(1)})]) {
    f.state.authenticated=true;f.state.capabilities.add('grant.model_global_kb');selectSession(f.state,{id:id(4),workspace_id:id(3)});f.state.data={metadata:{lifecycle:'active'}};f.view.render();
    pending=deferred();const read=f.view.refresh();change();f.view.render();pending.resolve(response());assert.equal(await read,false);assert.equal(f.node('kb-model-grant-list').children.length,0);
  }
});
test('model global revoke notification preserves mutation single-flight',async t=>{
  const pending=deferred();let removed=false;
  const f=fixture(t,m=>m==='grant.revoke'?pending.promise:removed?response([], [{...event,action:'revoked'}]):response());
  await f.view.refresh();const revoking=f.view.revoke(id(1));f.view.noteRevoked({target:'model_global_kb',grant_id:id(1)});
  await f.view.create();await f.view.refresh();assert.deepEqual(f.calls.map(c=>c.method),['grant.list','grant.revoke']);assert.equal(f.node('kb-model-grant-create').disabled,true);
  removed=true;pending.resolve(revoked());assert.equal(await revoking,true);assert.equal(f.node('kb-model-grant-list').children.length,0);assert.equal(f.node('kb-model-grant-create').disabled,false);
});
test('model global invalid mutation response cannot be trusted or automatically retried',async t=>{
  let reply;const f=fixture(t,m=>m==='grant.grant'?reply:response([],[]));
  for(const edit of [v=>v.target='global',v=>v.grants=[],v=>v.grants[0].consumer_session_id=id(9),v=>v.grants[0].workspace_id=id(9),v=>v.grants[0].scope='write']) {
    reply=structuredClone(created());edit(reply);const before=f.calls.length;assert.equal(await f.view.create(),false);assert.equal(f.calls.length,before+1);
    assert.equal(f.node('kb-model-grant-create').disabled,true);await f.view.create();assert.equal(f.calls.length,before+1);await f.view.refresh();assert.equal(f.node('kb-model-grant-create').disabled,false);
  }
  assert.equal(f.errors.length,5);
});
test('model global unknown mutation requires explicit refresh, even after capability returns',async t=>{
  const pending=deferred();const f=fixture(t,m=>m==='grant.grant'?pending.promise:response([],[]));
  const creating=f.view.create();f.state.capabilities.clear();f.view.render();f.state.capabilities.add('grant.model_global_kb');f.view.render();
  await f.view.create();assert.equal(f.calls.length,1);pending.resolve(created());assert.equal(await creating,false);
  assert.equal(f.node('kb-model-grant-create').disabled,true);await f.view.refresh();assert.equal(f.node('kb-model-grant-create').disabled,false);
});
test('model global mutation failure is cleared only by a fresh authoritative list',async t=>{
  let fail=true;const f=fixture(t,()=>{if(fail)throw Error('network outcome unknown');return response([],[]);});
  assert.equal(await f.view.create(),false);await f.view.create();await f.view.refresh({automatic:true});assert.equal(f.calls.length,1);assert.equal(await f.view.refresh(),false);assert.equal(f.node('kb-model-grant-create').disabled,true);
  fail=false;assert.equal(await f.view.refresh(),true);assert.equal(f.node('kb-model-grant-create').disabled,false);
});
test('model global lists only selected consumer and ignores client grant notifications',async t=>{
  const foreign={...grant,grant_id:id(8),consumer_session_id:id(9)};
  const f=fixture(t,()=>response([grant,foreign],[event,{...event,event_id:id(10),grant:foreign}]));await f.view.refresh();
  assert.equal(f.node('kb-model-grant-list').children.length,1);assert.equal(f.node('kb-model-grant-records').children.length,1);
  f.view.noteRevoked({target:'global',grant_id:id(1)});assert.equal(await f.view.revoke(id(8)),false);assert.equal(f.calls.length,1);
  f.state.authenticated=false;f.view.render();assert.equal(f.node('kb-model-grant-records').children.length,0);
});
test('model global revoke mismatched acknowledgment forces refresh',async t=>{
  const f=fixture(t,m=>m==='grant.revoke'?{...revoked(),grant:{...grant,grant_id:id(9)}}:response());await f.view.refresh();
  assert.equal(await f.view.revoke(id(1)),false);assert.equal(f.node('kb-model-grant-list').children.length,0);assert.equal(f.node('kb-model-grant-create').disabled,true);assert.equal(f.errors.length,1);
});

test('model global write is separate, requires a known read grant and only saves authority',async t=>{
  const writer={...grant,grant_id:id(11),scope:'write'};
  let active=[grant],history=[event];
  const f=fixture(t,(method,params)=>{
    if(method==='grant.grant'){
      assert.deepEqual(params.scopes,['write']);active.push(writer);
      history.push({...event,event_id:id(12),grant:writer});return {target:grant.target,grants:[writer]};
    }
    if(method==='grant.revoke'){
      assert.equal(params.grant_id,writer.grant_id);active=[grant];
      history.push({...event,event_id:id(13),action:'revoked',grant:writer});return {target:grant.target,grant:writer,revoked:true};
    }
    return response(active,history);
  });
  assert.equal(f.node('kb-model-grant-write').hidden,true);assert.equal(await f.view.create('write'),false);
  f.state.capabilities.add('grant.model_global_kb.write');f.view.render();
  assert.equal(f.node('kb-model-grant-write').hidden,false);assert.equal(await f.view.create('write'),false);assert.equal(f.calls.length,0);
  await f.view.refresh();assert.equal(f.node('kb-model-grant-write').disabled,false);
  assert.equal(await f.view.create('write'),true);assert.equal(f.node('kb-model-grant-list').children.length,2);
  assert.match(f.node('kb-model-grant-list').textContent,/写入（需审核）/);
  assert.equal(f.node('kb-model-grant-write').disabled,true);assert.equal(await f.view.create('write'),false);
  assert.equal(await f.view.revoke(writer.grant_id),true);
  assert.equal(f.node('kb-model-grant-list').children.length,1);assert.equal(f.node('kb-model-grant-create').disabled,true);
  assert.equal(f.node('kb-model-grant-write').disabled,false);assert.ok(f.calls.every(c=>c.method.startsWith('grant.')));
});

test('model global write parser requires advertised capability and validates both histories',()=>{
  const writer={...grant,grant_id:id(11),scope:'write',source:{...grant.source}},written={...event,event_id:id(12),grant:writer};
  const value=response([grant,writer],[event,written]).model_global_kb;
  assert.throws(()=>parseKbModelGrants(value,id(3)));
  assert.equal(parseKbModelGrants(value,id(3),{write:true}).grants.length,2);
  for(const edit of [v=>v.grants[1].scope='read_write',v=>v.history.events[1].actor=id(9),v=>v.grants[1].source.global_scope_id=id(9)]){
    const bad=structuredClone(value);edit(bad);assert.throws(()=>parseKbModelGrants(bad,id(3),{write:true}));
  }
});

test('model global write-only state permits read grant but no duplicate write request',async t=>{
  const writer={...grant,grant_id:id(11),scope:'write'};
  const f=fixture(t,()=>response([writer],[{...event,grant:writer}]));f.state.capabilities.add('grant.model_global_kb.write');
  await f.view.refresh();assert.equal(f.node('kb-model-grant-create').disabled,false);
  assert.equal(f.node('kb-model-grant-write').disabled,true);assert.equal(await f.view.create('write'),false);assert.equal(f.calls.length,1);
});

test('model global write scope mismatch is uncertain and needs explicit refresh',async t=>{
  const f=fixture(t,m=>m==='grant.grant'?created():response());f.state.capabilities.add('grant.model_global_kb.write');
  await f.view.refresh();assert.equal(await f.view.create('write'),false);assert.equal(f.errors.length,1);
  await f.view.refresh({automatic:true});await f.view.create('write');assert.equal(f.calls.length,2);
  await f.view.refresh();assert.equal(f.node('kb-model-grant-write').disabled,false);
});

test('model global pending write cannot be retried across capability loss or accept a late acknowledgment',async t=>{
  const pending=deferred(),writer={...grant,grant_id:id(11),scope:'write'};
  const f=fixture(t,m=>m==='grant.grant'?pending.promise:response());f.state.capabilities.add('grant.model_global_kb.write');
  await f.view.refresh();const creating=f.view.create('write');
  f.state.capabilities.delete('grant.model_global_kb.write');f.view.render();
  f.state.capabilities.add('grant.model_global_kb.write');f.view.render();
  await f.view.create('read');await f.view.create('write');await f.view.refresh();assert.equal(f.calls.length,2);
  pending.resolve({target:grant.target,grants:[writer]});assert.equal(await creating,false);
  assert.equal(f.node('kb-model-grant-create').disabled,true);assert.equal(f.node('kb-model-grant-write').disabled,true);
  await f.view.refresh();assert.equal(f.node('kb-model-grant-write').disabled,false);
});

test('implicit global read hides read authorization and permits proposal-only write grant',async t=>{
  const writer={...grant,grant_id:id(11),scope:'write'};
  let active=[];
  const f=fixture(t,(method,params)=>{
    if(method==='grant.grant'){
      assert.deepEqual(params.scopes,['write']);active=[writer];
      return {target:grant.target,grants:active};
    }
    return response(active,[]);
  });
  f.state.capabilities.add('grant.model_global_kb.write');
  f.state.capabilities.add('kb.model_global.implicit_read');
  await f.view.refresh();
  assert.equal(f.node('kb-model-grant-create').hidden,true);
  assert.equal(await f.view.create('read'),false);
  assert.equal(f.node('kb-model-grant-write').disabled,false);
  assert.equal(await f.view.create('write'),true);
  assert.match(f.node('kb-model-grant-write-note').textContent,/逐条审核/);
  assert.equal(f.node('kb-model-grant-list').children.length,1);
  assert.deepEqual(f.calls.map(c=>c.method),['grant.list','grant.grant','grant.list']);
});
