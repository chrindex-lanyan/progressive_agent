import test from 'node:test';
import assert from 'node:assert/strict';
import {createSshGrants,parseSshConnections,parseSshGrants} from '../../static/ssh-grants.mjs';
import {createState,selectSession} from '../../static/state.mjs';
import {Node,doc} from './fake-dom.mjs';
const id=n=>`00000000-0000-4000-8000-${String(n).padStart(12,'0')}`;
const source={workspace_id:id(3),connection_id:'server',host:'example.test',port:22,user:'reader',host_key_sha256:'SHA256:'+'A'.repeat(43),configuration_sha256:'b'.repeat(64),scope:'account_readonly',execute:false,write:false};
const grant={grant_id:id(1),target:'remote_ssh',scope:'read',created_by:id(2),workspace_id:id(3),consumer_session_id:id(4),source,created_at:'2026-11-11T10:00:00Z'};
const snapshot=(grants=[])=>({remote_ssh:{version:1,target:'remote_ssh',scope:'read',grants,history:{retention:'current_client_memory',limit:128,truncated:false,events:grants.map(g=>({event_id:id(9),action:'created',grant:g,occurred_at:g.created_at}))}}});
const deferred=()=>{let resolve;return {promise:new Promise(r=>resolve=r),resolve:v=>resolve(v)};};
function fixture(t,handler){
 const nodes=new Map(),node=id=>{if(!nodes.has(id))nodes.set(id,new Node('div'));return nodes.get(id);};const previous=globalThis.document;globalThis.document={...doc,getElementById:node};t.after(()=>globalThis.document=previous);
 const state=createState();state.authenticated=true;state.sshConnectionReady=true;state.capabilities=new Set(['grant.remote_ssh','ssh.connections.list']);selectSession(state,{id:id(4),title:'receiver <b>literal</b>'});state.data={metadata:{lifecycle:'active'}};
 const calls=[],errors=[];let issued=false;const view=createSshGrants(state,{rpc:{call(method,params){calls.push({method,params});if(handler)return handler(method,params);if(method==='grant.grant')issued=true;if(method==='grant.revoke')issued=false;return method==='ssh.connections.list'?{connections:[source]}:snapshot(issued?[grant]:[]);}},onError:e=>errors.push(e)});view.render();
 const confirm=()=>{const c=node('ssh-grant-connections').children[0].children[1].children[0];c.checked=true;c.onchange();};return {state,view,calls,node,confirm,errors};
}
test('SSH uses explicit target/hash confirmation and independent revoke; default never grants',async t=>{
 const f=fixture(t);await f.view.create('server');assert.equal(f.calls.length,0);await f.view.refresh();assert.equal(f.node('ssh-grant-connections').children[0].children.at(-1).disabled,true);assert.match(f.node('ssh-grant-connections').textContent,/该远端账号全部可读路径/);assert.match(f.node('ssh-grant-connections').textContent,new RegExp(source.host_key_sha256));assert.doesNotMatch(f.node('ssh-grant-connections').textContent,/bbbbbbbb/);
 f.confirm();await f.view.create('server');assert.deepEqual(f.calls.find(c=>c.method==='grant.grant').params,{target:'remote_ssh',consumer_session_id:id(4),connection_id:'server',scopes:['read'],expected_configuration_sha256:source.configuration_sha256,confirm:true});assert.equal(f.node('ssh-grant-list').children.length,1);await f.view.revoke(id(1));assert.equal(f.node('ssh-grant-list').children.length,0);assert.equal(f.calls.some(c=>/^session\.(submit|resume)|^ssh\.(read|list)$/.test(c.method)),false);
});
test('closed metadata rejects secrets, malformed fingerprint, mismatched workspace and events',()=>{
 for(const edit of [s=>s.identity_file='/secret',s=>s.host_key_sha256='SHA256:short',s=>s.port=0,s=>s.scope='root',s=>s.host='<script>',s=>s.execute='yes',s=>s.write='yes']){const s=structuredClone(source);edit(s);assert.throws(()=>parseSshConnections({connections:[s]}));}
 const execSource={...source,connection_id:'runner',execute:true},execGrant={...grant,scope:'read_execute',source:execSource};
 const okExec=structuredClone(snapshot([execGrant]).remote_ssh);assert.equal(parseSshGrants(okExec).grants[0].scope,'read_execute');
 const badExec=structuredClone(okExec);badExec.grants[0].scope='read';assert.throws(()=>parseSshGrants(badExec));
 for(const edit of [s=>s.grants.push(grant),s=>s.grants[0].workspace_id=id(8),s=>s.history.events[0].action='granted',s=>s.history.events[0].actor='secret',s=>s.scope='write']){const s=structuredClone(snapshot([grant]).remote_ssh);edit(s);assert.throws(()=>parseSshGrants(s));}
});
test('execute-capable targets require a separate read_execute confirmation',async t=>{
 const execSource={...source,connection_id:'runner',execute:true},execGrant={...grant,scope:'read_execute',source:execSource};
 const f=fixture(t,m=>m==='ssh.connections.list'?{connections:[execSource]}:(m==='grant.grant'?{}:snapshot([execGrant])));
 await f.view.refresh();assert.match(f.node('ssh-grant-connections').textContent,/执行权限：允许/);assert.match(f.node('ssh-grant-connections').textContent,/只读与执行/);
 f.confirm();await f.view.create('runner');assert.deepEqual(f.calls.find(c=>c.method==='grant.grant').params.scopes,['read','execute']);
 assert.match(f.node('ssh-grant-list').textContent,/并允许执行非交互命令/);
});

test('write-capable targets require a separate read_write confirmation',async t=>{
 const writeSource={...source,connection_id:'writer',scope:'account_readwrite',write:true},writeGrant={...grant,scope:'read_write',source:writeSource};
 const f=fixture(t,m=>m==='ssh.connections.list'?{connections:[writeSource]}:(m==='grant.grant'?{}:snapshot([writeGrant])));
 await f.view.refresh();assert.match(f.node('ssh-grant-connections').textContent,/写入权限：允许/);assert.match(f.node('ssh-grant-connections').textContent,/只读、写入/);
 f.confirm();await f.view.create('writer');assert.deepEqual(f.calls.find(c=>c.method==='grant.grant').params.scopes,['read','write']);
 assert.match(f.node('ssh-grant-list').textContent,/并允许全部可读路径写入/);
 const bad=structuredClone(snapshot([writeGrant]).remote_ssh);bad.grants[0].scope='read';assert.throws(()=>parseSshGrants(bad));
 const both={...writeSource,connection_id:'both',execute:true},bothGrant={...writeGrant,scope:'read_execute_write',source:both};
 assert.equal(parseSshGrants({...snapshot([bothGrant]).remote_ssh}).grants[0].scope,'read_execute_write');
});

test('late responses cannot restore state after lifecycle, socket, session, logout, or revoke',async t=>{
 const d=deferred(),f=fixture(t,()=>d.promise);const read=f.view.refresh();selectSession(f.state,{id:id(8)});f.view.render();d.resolve(snapshot());await read;assert.equal(f.node('ssh-grant-connections').children.length,0);
 for(const change of [f=>f.state.connectionEpoch++,f=>f.state.authenticated=false,f=>f.state.data.metadata.lifecycle='archived',f=>f.view.noteRevoked({target:'remote_ssh',grant_id:id(1)})]){const pending=deferred();const g=fixture(t,method=>method==='ssh.connections.list'?pending.promise:snapshot([grant]));const p=g.view.refresh();change(g);g.view.render();pending.resolve({connections:[source]});await p;assert.equal(g.node('ssh-grant-list').children.length,0);}
});
test('offline, stale and inactive controls cannot mutate and refreshed consent is unchecked',async t=>{
 const f=fixture(t);await f.view.refresh();f.confirm();await f.view.refresh();await f.view.create('server');assert.equal(f.calls.some(c=>c.method==='grant.grant'),false);
 f.confirm();f.state.sshConnectionReady=false;f.view.render();await f.view.create('server');await f.view.revoke(id(1));assert.equal(f.node('ssh-grant-refresh').disabled,true);assert.equal(f.calls.some(c=>c.method==='grant.grant'||c.method==='grant.revoke'),false);
});
test('revoke notification while mutation is pending keeps controls blocked until response, then stale',async t=>{
 const d=deferred();let granted=false;const f=fixture(t,m=>m==='ssh.connections.list'?{connections:[source]}:m==='grant.grant'?d.promise:snapshot(granted?[grant]:[]));await f.view.refresh();f.confirm();const p=f.view.create('server');f.view.noteRevoked({target:'remote_ssh',grant_id:id(1)});assert.equal(f.node('ssh-grant-refresh').disabled,true);d.resolve({});await p;assert.equal(f.node('ssh-grant-refresh').disabled,false);assert.equal(f.node('ssh-grant-list').children.length,0);
});

test('lifecycle mutation suppresses background SSH target reads until settled',async t=>{
  const f=fixture(t);
  f.state.busy.add('lifecycle');
  assert.equal(await f.view.refresh({automatic:true}),false);
  assert.equal(f.calls.length,0);
  assert.equal(f.node('ssh-grant-refresh').disabled,true);
  f.state.busy.delete('lifecycle');
  assert.equal(await f.view.refresh({automatic:true}),true);
  assert.ok(f.calls.some(call=>call.method==='ssh.connections.list'));
});
test('automatic refresh preserves exact reviewed target but configuration change clears consent',async t=>{
 let target=source;const f=fixture(t,m=>m==='ssh.connections.list'?{connections:[target]}:snapshot());await f.view.refresh();f.confirm();await f.view.refresh({automatic:true});assert.equal(f.node('ssh-grant-connections').children[0].children.at(-1).disabled,false);
 target={...source,configuration_sha256:'c'.repeat(64)};await f.view.refresh({automatic:true});await f.view.create('server');assert.equal(f.calls.some(c=>c.method==='grant.grant'),false);assert.equal(f.node('ssh-grant-connections').children[0].children.at(-1).disabled,true);
});
