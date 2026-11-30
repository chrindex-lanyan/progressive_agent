import test from 'node:test';
import assert from 'node:assert/strict';
import {createRootGrants,parseRootGrants} from '../../static/root-grants.mjs';
import {context,createState,selectSession} from '../../static/state.mjs';
import {Node,doc} from './fake-dom.mjs';
const id=n=>`00000000-0000-4000-8000-${String(n).padStart(12,'0')}`;
const grant={grant_id:id(1),created_by:id(2),workspace_id:id(3),consumer_session_id:id(4),root_id:id(5),root_path:'/home/user/参考 <img onerror=bad()>',target:'workspace_root',scope:'read',created_at:'2026-11-08T10:00:00Z'};
const event={event_id:id(6),action:'granted',occurred_at:grant.created_at,actor:grant.created_by,grant};
const response=(grants=[grant],events=[event])=>({workspace_roots:{version:1,target:'workspace_root',scope:'read',grants,history:{retention:'current_client_memory',limit:128,truncated:false,events}}});
const deferred=()=>{let resolve;const promise=new Promise(done=>{resolve=done;});return {resolve,promise};};
function fixture(t,handler=()=>response()) {
  const nodes=new Map(),node=id=>{if(!nodes.has(id))nodes.set(id,new Node('div'));return nodes.get(id);};
  const previous=globalThis.document;globalThis.document={...doc,getElementById:node};t.after(()=>{globalThis.document=previous;});
  const state=createState();state.authenticated=true;state.capabilities=new Set(['grant.workspace_roots']);selectSession(state,{id:id(4),title:'receiver'});
  const calls=[],errors=[];const view=createRootGrants(state,{rpc:{call(method,params){calls.push({method,params});return handler(method,params);}},onError:error=>errors.push(error.message)});
  view.render();return {state,view,node,calls,errors};
}
test('attached roots require explicit read-only creation without starting a run',async t=>{
  const f=fixture(t);assert.equal(f.calls.length,0);f.node('root-grant-path').value='/home/user/reference';await f.view.create();
  assert.deepEqual(f.calls.map(c=>c.method),['grant.grant','grant.list']);assert.deepEqual(f.calls[0].params,{target:'workspace_root',scopes:['read'],consumer_session_id:id(4),root_path:'/home/user/reference'});
  assert.equal(f.node('root-grant-path').value,'/home/user/reference');assert.match(f.node('root-grant-list').textContent,/只读/);assert.match(f.node('root-grant-list').textContent,/<img onerror=bad\(\)>/);
  assert.equal(f.node('root-grant-list').children[0].children.at(-1).dataset.rootGrant,id(1));
  await f.view.revoke(id(1));assert.equal(f.calls.at(-2).method,'grant.revoke');
});
test('collapsing advanced root permissions clears choices and hidden options cannot be submitted',t=>{
  const f=fixture(t),advanced=f.node('root-grant-advanced');
  const controls=['execute','document-read','image-read'].map(name=>f.node('root-grant-'+name));
  advanced.open=true;for(const choice of controls)choice.checked=true;
  advanced.ontoggle();assert.ok(controls.every(choice=>choice.checked));
  advanced.open=false;advanced.ontoggle();assert.ok(controls.every(choice=>!choice.checked));
  for(const choice of controls)choice.checked=true; // Submit before a queued toggle event.
  f.node('root-grant-path').value='/attached';
  f.node('root-grant-form').onsubmit({preventDefault(){}});
  assert.deepEqual(f.calls[0].params,{target:'workspace_root',scopes:['read'],consumer_session_id:id(4),root_path:'/attached'});
  assert.ok(controls.every(choice=>!choice.checked));
});
test('attached root parser rejects mixed scope, malformed provenance and oversized paths',()=>{
  for(const edit of [v=>v.target='session_history',v=>v.scope='write',v=>v.grants[0].scope='execute',v=>v.grants[0].root_path='/',v=>v.grants[0].root_path='/a/../b',v=>v.grants[0].root_path='/a\nsecret',v=>v.grants[0].root_path='/'+'中'.repeat(1400),v=>v.grants[0].root_id='',v=>v.grants.push(v.grants[0]),v=>v.history.events.push(v.history.events[0]),v=>v.history.retention='durable']) {
    const value=structuredClone(response().workspace_roots);edit(value);assert.throws(()=>parseRootGrants(value));
  }
  assert.equal(parseRootGrants(response().workspace_roots).grants.length,1);
});
test('attached root controls reject invalid inputs, inactive sessions and missing capability',async t=>{
  const f=fixture(t);for(const path of ['relative','/','/a/../b','/a\0b','/'+'中'.repeat(1400)]){f.node('root-grant-path').value=path;await f.view.create();}
  assert.equal(f.calls.length,0);f.node('root-grant-path').value='/valid/reference';f.state.data={metadata:{lifecycle:'archived'}};await f.view.create();assert.equal(f.calls.length,0);
  f.state.data=null;f.state.capabilities.clear();f.view.render();assert.equal(f.node('root-grants').hidden,true);await f.view.create();assert.equal(f.calls.length,0);
});
test('attached roots discard late responses across session, connection, logout and revoke',async t=>{
  let pending;const f=fixture(t,()=>pending.promise);
  const allowed={...grant,document_read:true};
  for(const change of [()=>selectSession(f.state,{id:id(8)}),()=>f.state.connectionEpoch++,()=>f.state.authenticated=false,()=>f.view.noteRevoked({target:'workspace_root',grant_id:id(1)})]){
    f.state.authenticated=true;selectSession(f.state,{id:id(4)});f.view.render();
    pending=deferred();const read=f.view.refresh();change();f.view.render();
    pending.resolve(explicitResponse(3,[allowed],[{...event,grant:allowed}]));await read;
    assert.equal(f.node('root-grant-list').children.length,0);
    assert.equal(f.node('root-grant-document-option').hidden,true);
    assert.equal(f.node('root-grant-document-read').disabled,true);
  }
});
test('attached root mutation stays singular through its own revoke notification',async t=>{
  const pending=deferred();const f=fixture(t,m=>m==='grant.revoke'?pending.promise:response());await f.view.refresh();const revoking=f.view.revoke(id(1));
  f.view.noteRevoked({target:'workspace_root',grant_id:id(1)});f.node('root-grant-path').value='/draft/reference';await f.view.create();await f.view.refresh();
  assert.deepEqual(f.calls.map(c=>c.method),['grant.list','grant.revoke']);assert.equal(f.node('root-grant-create').disabled,true);pending.resolve({revoked:true});await revoking;
  assert.equal(f.node('root-grant-create').disabled,false);assert.equal(f.node('root-grant-path').value,'/draft/reference');
});
test('attached root refresh preserves draft and ignores other grant target notifications',async t=>{
  const f=fixture(t);await f.view.refresh();f.node('root-grant-path').value='/draft/reference';f.view.noteRevoked({target:'session_history',grant_id:id(1)});
  assert.equal(f.node('root-grant-list').children.length,1);await f.view.refresh();assert.equal(f.node('root-grant-path').value,'/draft/reference');
  f.state.authenticated=false;f.view.render();assert.equal(f.node('root-grant-path').value,'');assert.equal(f.node('root-grant-records').children.length,0);
});

test('attached root write and execution choices remain explicit and independent',async t=>{
  const f=fixture(t);f.node('root-grant-path').value='/attached';
  for(const [mode,execute,scopes] of [['read',false,['read']],['read_write',false,['read','write']],['read',true,['read','execute']],['read_write',true,['read','write','execute']]]) {
    f.node('root-grant-mode').value=mode;f.node('root-grant-execute').checked=execute;await f.view.create();
    assert.deepEqual(f.calls.at(-2).params.scopes,scopes);
  }
  f.state.connectionEpoch++;f.view.render();assert.equal(f.node('root-grant-mode').value,'read');assert.equal(f.node('root-grant-execute').checked,false);
});

test('attached root v2 metadata cannot label an effect grant as read-only',async t=>{
  const value=response().workspace_roots;value.version=2;value.scope='explicit';value.grants[0]={...grant,scope:'read_write_execute'};value.history.events=[];
  assert.equal(parseRootGrants(value).grants[0].scope,'read_write_execute');
  const f=fixture(t,()=>({workspace_roots:value}));await f.view.refresh();assert.match(f.node('root-grant-list').textContent,/读写与执行命令/);
  assert.equal(f.node('root-grant-document-read').disabled,true);
  assert.equal(f.node('root-grant-document-option').hidden,true);
  await f.view.revoke(id(1));
  assert.deepEqual(f.calls.at(-2),{method:'grant.revoke',params:{grant_id:id(1)}});
  const legacy=structuredClone(value);legacy.version=1;legacy.scope='read';assert.throws(()=>parseRootGrants(legacy));
  for(const scope of ['write','execute','read_write_job','toString']){const bad=structuredClone(value);bad.grants[0].scope=scope;assert.throws(()=>parseRootGrants(bad));}
});


function explicitResponse(version, grants, events) {
  const value=response(grants,events);
  Object.assign(value.workspace_roots,{version,scope:'explicit'});
  return value;
}
test('attached root v3 requires explicit document bits and legacy grants stay off',()=>{
  const allowed={...grant,document_read:true};
  const changed={...event,grant:allowed};
  const modern=explicitResponse(3,[allowed],[changed]).workspace_roots;
  assert.equal(parseRootGrants(modern).documentReadSupported,true);
  assert.equal(parseRootGrants(modern).events[0].grant.document_read,true);
  for(const version of [1,2]){
    const legacy=structuredClone(modern);legacy.version=version;legacy.scope=version===1?'read':'explicit';
    const parsed=parseRootGrants(legacy);
    assert.equal(parsed.documentReadSupported,false);
    assert.equal(parsed.grants[0].document_read,false);
    assert.equal(parsed.events[0].grant.document_read,false);
  }
  for(const edit of [
    v=>delete v.grants[0].document_read,
    v=>v.grants[0].document_read=null,
    v=>v.grants[0].document_read='true',
    v=>v.history.events[0].grant.document_read=1,
    v=>delete v.history.events[0].grant.document_read,
  ]){
    const bad=structuredClone(modern);edit(bad);assert.throws(()=>parseRootGrants(bad));
  }
});
test('attached document reading is a one-use explicit choice and can be revoked independently',async t=>{
  const ordinary={...grant,document_read:false};
  const allowed={...grant,grant_id:id(9),document_read:true};
  let grants=[ordinary],events=[{...event,grant:ordinary}];
  const f=fixture(t,(method,params)=>{
    if(method==='grant.grant'&&params.document_read===true){grants.push(allowed);events.push({...event,event_id:id(10),grant:allowed});}
    if(method==='grant.revoke'){grants=grants.filter(g=>g.grant_id!==params.grant_id);events.push({...event,event_id:id(11),action:'revoked',grant:allowed});}
    return explicitResponse(3,grants,events);
  });
  f.state.data={metadata:{lifecycle:'active'}};
  const choice=f.node('root-grant-document-read');
  assert.equal(f.node('root-grant-document-option').hidden,true);
  choice.checked=true;
  f.node('root-grant-path').value='/attached';
  await f.view.create();
  assert.equal(Object.hasOwn(f.calls[0].params,'document_read'),false);
  assert.equal(choice.checked,false);
  assert.equal(choice.disabled,false);
  choice.checked=true;await f.view.create();
  assert.deepEqual(f.calls.at(-2).params,{target:'workspace_root',scopes:['read'],consumer_session_id:id(4),root_path:'/attached',document_read:true});
  assert.equal(choice.checked,false);
  assert.match(f.node('root-grant-list').children[0].textContent,/文档解析：未授权/);
  assert.match(f.node('root-grant-list').children[1].textContent,/文档解析：已授权/);
  await f.view.revoke(id(9));
  assert.deepEqual(f.calls.at(-2),{method:'grant.revoke',params:{grant_id:id(9)}});
  assert.equal(f.node('root-grant-list').children.length,1);
  assert.match(f.node('root-grant-records').children.at(-1).textContent,/撤销只读附加根.*文档解析：已授权/);
});
test('attached document choice clears on legacy fallback, archive and session lifetime changes',async t=>{
  const allowed={...grant,document_read:true};
  let snapshot=explicitResponse(3,[allowed],[]);
  const f=fixture(t,()=>snapshot);f.state.data={metadata:{lifecycle:'active'}};await f.view.refresh();
  const choice=f.node('root-grant-document-read');
  for(const change of [
    ()=>{snapshot=explicitResponse(2,[allowed],[]);return f.view.refresh();},
    ()=>{snapshot=explicitResponse(3,[grant],[]);return f.view.refresh();},
    ()=>{f.state.data={metadata:{lifecycle:'archived'}};f.view.render();},
    ()=>{f.state.connectionEpoch++;f.view.render();},
    ()=>{selectSession(f.state,{id:id(8)});f.view.render();},
    ()=>{f.state.authenticated=false;f.view.render();},
  ]){
    choice.checked=true;await change();assert.equal(choice.checked,false);assert.equal(choice.disabled,true);
    f.state.authenticated=true;selectSession(f.state,{id:id(4)});f.state.data={metadata:{lifecycle:'active'}};
    snapshot=explicitResponse(3,[allowed],[]);await f.view.refresh();
  }
});


test('attached document grant stays off before session state and across a lifecycle fence',async t=>{
  const f=fixture(t,()=>explicitResponse(3,[{...grant,document_read:false}],[]));
  const choice=f.node('root-grant-document-read');
  f.node('root-grant-path').value='/attached';
  await f.view.refresh();
  assert.equal(choice.disabled,true);
  choice.checked=true;await f.view.create();
  assert.equal(Object.hasOwn(f.calls.at(-2).params,'document_read'),false);
  assert.equal(choice.checked,false);
  f.state.data={metadata:{lifecycle:'active'}};f.view.render();
  assert.equal(choice.disabled,false);
  choice.checked=true;
  f.state.sessionLifecycleRevocation=context(f.state);
  await f.view.create();
  assert.equal(Object.hasOwn(f.calls.at(-2).params,'document_read'),false);
  assert.equal(choice.disabled,true);
  assert.equal(choice.checked,false);
});

test('attached root v4 validates independent image permissions and keeps v2 and v3 off',()=>{
  const allowed={...grant,document_read:false,image_read:true};
  const modern=explicitResponse(4,[allowed],[{...event,grant:allowed}]).workspace_roots;
  assert.equal(parseRootGrants(modern).imageReadSupported,true);
  assert.equal(parseRootGrants(modern).grants[0].image_read,true);
  assert.equal(parseRootGrants(modern).events[0].grant.document_read,false);
  for(const version of [2,3]){
    const old={...structuredClone(modern),version};
    const parsed=parseRootGrants(old);
    assert.equal(parsed.imageReadSupported,false);
    assert.equal(parsed.grants[0].image_read,false);
    assert.equal(parsed.events[0].grant.image_read,false);
  }
  for(const edit of [
    v=>delete v.grants[0].image_read,
    v=>v.grants[0].image_read=null,
    v=>v.history.events[0].grant.image_read='true',
    v=>delete v.history.events[0].grant.image_read,
    v=>delete v.grants[0].document_read,
  ]){
    const bad=structuredClone(modern);edit(bad);assert.throws(()=>parseRootGrants(bad));
  }
});
test('attached image choice needs fresh v4, a current active session and explicit opt-in',async t=>{
  const ordinary={...grant,document_read:false,image_read:false};
  const allowed={...ordinary,grant_id:id(19),image_read:true};
  let version=4,grants=[ordinary];
  const f=fixture(t,(method,params)=>{
    if(method==='grant.grant'&&params.image_read===true)grants.push(allowed);
    if(method==='grant.revoke')grants=grants.filter(g=>g.grant_id!==params.grant_id);
    return explicitResponse(version,grants,[]);
  });
  const image=f.node('root-grant-image-read');
  f.node('root-grant-path').value='/attached';
  image.checked=true;await f.view.create();
  assert.equal(Object.hasOwn(f.calls.at(-2).params,'image_read'),false);
  assert.equal(image.disabled,true);
  f.state.data={metadata:{lifecycle:'active'}};f.view.render();
  assert.equal(image.checked,false);
  assert.equal(image.disabled,false);
  image.checked=true;await f.view.create();
  assert.deepEqual(f.calls.at(-2).params,{target:'workspace_root',scopes:['read'],consumer_session_id:id(4),root_path:'/attached',image_read:true});
  assert.match(f.node('root-grant-list').children[1].textContent,/图片读取：已授权/);
  await f.view.revoke(id(19));
  assert.deepEqual(f.calls.at(-2),{method:'grant.revoke',params:{grant_id:id(19)}});
  assert.equal(f.node('root-grant-list').children.length,1);
  image.checked=true;f.state.sessionLifecycleRevocation=context(f.state);await f.view.create();
  assert.equal(Object.hasOwn(f.calls.at(-2).params,'image_read'),false);
  assert.equal(image.checked,false);
  f.state.sessionLifecycleRevocation=null;
  version=3;await f.view.refresh();
  assert.equal(f.node('root-grant-image-option').hidden,true);
  assert.equal(image.disabled,true);
});
