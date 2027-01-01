import test from 'node:test';
import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
import {Node,doc,descendants} from './fake-dom.mjs';
import {createState,eligibility,workspaceWritable} from '../../static/state.mjs';
import {createEvents} from '../../static/events.mjs';
import {createWorkspaceLifecycle,WORKSPACE_LIFECYCLE_CAPABILITIES,workspaceStateSupported,workspaceLifecycleSupported} from '../../static/views/workspace-lifecycle.mjs';
import {createWorkspaceView} from '../../static/views/workspace.mjs';
import {installFakeDocument} from './fake-document.mjs';
const id='760922f9-83d4-4d3f-b156-40b5f354db2b';
const item=(lifecycle='active',revision=1)=>({workspace_id:id,workspace_dir:'/project/<script>literal</script>',path_utf8:true,lifecycle,revision,execution_available:lifecycle==='active'});
const deferred=()=>{let resolve,reject;const promise=new Promise((a,b)=>{resolve=a;reject=b;});return {resolve,reject,promise};};
function fixture(t,handler,options={}) {
  const savedDocument=Object.getOwnPropertyDescriptor(globalThis,'document'),savedConfirm=Object.getOwnPropertyDescriptor(globalThis,'confirm');
  const nodes=new Map(),node=id=>{if(!nodes.has(id))nodes.set(id,new Node('div'));return nodes.get(id);};
  Object.defineProperty(globalThis,'document',{configurable:true,value:{...doc,getElementById:node}});
  globalThis.confirm=()=>true;
  t.after(()=>{if(savedDocument)Object.defineProperty(globalThis,'document',savedDocument);else delete globalThis.document;if(savedConfirm)Object.defineProperty(globalThis,'confirm',savedConfirm);else delete globalThis.confirm;});
  const state=createState();state.authenticated=true;state.capabilities=new Set(WORKSPACE_LIFECYCLE_CAPABILITIES);
  let current=item(),changes=0;const calls=[],messages=[];
  const rpc={async call(method,params){calls.push({method,params});if(handler){const handled=handler(method,params);if(handled!==undefined)return handled;}
    if(method==='workspace.get')return {workspace:{...current}};
    if(method==='workspace.list')return {workspaces:params.lifecycle==='all'||params.lifecycle===current.lifecycle?[{...current,current:true}]:[],current_workspace_id:id,management_scope:'current_workspace'};
    if(['workspace.archive','workspace.restore'].includes(method)){current=item(method==='workspace.archive'?'archived':'active',current.revision+1);return {operation_id:params.operation_id,workspace:{...current}};}
    throw Error('unexpected RPC '+method);}};
  const view=createWorkspaceLifecycle(state,{rpc,onChange:()=>changes++,onStatus:(...args)=>messages.push(args),...options});
  return {state,node,calls,messages,view,set:value=>current=value,changes:()=>changes};
}

function notes(t,handler) {
  const f=fixture(t,handler);
  const control=name=>f.node('workspace-note-'+name);
  const panel=f.node('workspace-note'),editor=control('editor');
  f.state.capabilities.add('workspace.note.get');
  f.state.capabilities.add('workspace.note.set');
  return {...f,control,panel,editor,open(){panel.open=true;return panel.ontoggle();},type(text){editor.value=text;editor.oninput();}};
}

test('workspace note loads on demand and checks UTF-8 size and revision on save and clear',async t=>{
  const f=notes(t,(method,params)=>{
    if(method==='workspace.note.get')return {content:'<b>原文</b>',sha256:'original'};
    if(method==='workspace.note.set')return {content:params.content,sha256:'updated'};
  });
  await f.view.refresh();
  assert.deepEqual(f.calls.map(x=>x.method),['workspace.get']);
  await f.open();
  assert.equal(f.editor.value,'<b>原文</b>');
  assert.equal(f.control('save').disabled,true);
  const limit='好'.repeat(1365)+'a';
  f.type(limit+'a');
  assert.match(f.control('bytes').textContent,/4097/);
  assert.equal(f.control('save').disabled,true);
  f.type(limit);
  assert.equal(f.control('save').disabled,false);
  await f.control('save').onclick();
  assert.deepEqual(f.calls.at(-1),{method:'workspace.note.set',params:{content:limit,expected_sha256:'original'}});
  f.control('clear').onclick();
  assert.equal(f.view.noteEditor.dirtyDraft(),'');
  await f.control('save').onclick();
  assert.deepEqual(f.calls.at(-1).params,{content:'',expected_sha256:'updated'});
  assert.equal(f.view.noteEditor.dirtyDraft(),null);
});

test('conflicting note edits survive collapse, reconnect and declined discard',async t=>{
  const f=notes(t,method=>{
    if(method==='workspace.note.get')return {content:'最初',sha256:'original'};
    if(method==='workspace.note.set')throw {data:{reason:'workspace_note_conflict'}};
  });
  await f.view.refresh();await f.open();f.type('草稿');
  await f.control('save').onclick();
  assert.match(f.control('status').textContent,/别处更新/);
  f.panel.open=false;f.panel.ontoggle();
  f.state.connectionEpoch++;f.view.sync();await f.view.refresh();
  await f.open();
  globalThis.confirm=()=>false;
  assert.equal(f.view.noteEditor.close(),false);
  await f.control('reload').onclick();
  assert.equal(f.editor.value,'草稿');
  assert.equal(f.calls.filter(x=>x.method==='workspace.note.get').length,1);
  assert.equal(f.calls.filter(x=>x.method==='workspace.note.set').length,1);
  globalThis.confirm=()=>true;
  assert.equal(await f.view.change('archived'),false);
  assert.equal(f.view.noteEditor.close(),true);
  assert.equal(f.editor.value,'');
});

test('late workspace note reads cannot cross routes and archived notes stay read-only',async t=>{
  const first=deferred();let initial=true;
  const f=notes(t,method=>{
    if(method==='workspace.note.get'){
      if(initial){initial=false;return first.promise;}
      return {content:'已归档',sha256:'archived'};
    }
  });
  await f.view.refresh();
  const pending=f.open();
  f.state.workspaceId='other';f.set({...item('archived'),location:'remote'});
  await f.view.refresh();await f.open();
  first.resolve({content:'旧工作区',sha256:'stale'});await pending;
  assert.equal(f.editor.value,'已归档');
  assert.equal(f.editor.readOnly,true);
  assert.equal(f.control('save').hidden,true);
  assert.equal(f.control('clear').hidden,true);
  await f.control('save').onclick();
  assert.ok(!f.calls.some(x=>x.method==='workspace.note.set'));
});

test('workspace lifecycle reads and filters identities without interpreting paths as HTML',async t=>{
  const f=fixture(t);assert.equal(workspaceWritable(f.state),false);
  assert.equal(await f.view.refresh({list:true}),true);
  assert.equal(f.calls[1].params.lifecycle,'all');assert.equal(workspaceWritable(f.state),true);
  assert.match(f.node('workspace-lifecycle-list').textContent,/<script>literal<\/script>/);
  assert.equal(f.node('workspace-lifecycle-archive').disabled,false);
  f.node('workspace-lifecycle-filter').value='archived';f.node('workspace-lifecycle-filter').onchange();
  await new Promise(resolve=>setImmediate(resolve));assert.equal(f.node('workspace-lifecycle-list').children.length,0);
  assert.ok(f.calls.every(call=>['workspace.get','workspace.list'].includes(call.method)));
});

test('opening settings during background state refresh still fetches one complete identity list',async t=>{
  const poll=deferred();let first=true;
  const f=fixture(t,method=>{if(method==='workspace.get'&&first){first=false;return poll.promise;}});
  const quiet=f.view.refresh({quiet:true}), open=f.view.refresh({list:true}), repeat=f.view.refresh({list:true});
  assert.equal(f.calls.length,1);
  poll.resolve({workspace:item()});
  assert.deepEqual(await Promise.all([quiet,open,repeat]),[true,true,true]);
  assert.equal(f.calls.filter(call=>call.method==='workspace.list').length,1);
  const list=f.node('workspace-lifecycle-list'),filter=f.node('workspace-lifecycle-filter');
  const assertCurrent=()=>{
    assert.equal(list.children.length,1);
    assert.ok(list.textContent.includes(id));
    assert.ok(list.textContent.includes(item().workspace_dir));
  };
  const calls=f.calls.length;
  assertCurrent();
  filter.value='archived';filter.onchange();assert.equal(list.children.length,0);
  filter.value='active';filter.onchange();assertCurrent();
  assert.equal(f.calls.length,calls,'filtering uses the identities already read');
});

test('archive and restore use fresh revisions, explicit confirmation and distinct receipts',async t=>{
  const f=fixture(t);await f.view.refresh();await f.view.change('archived');
  const archive=f.calls.find(call=>call.method==='workspace.archive');
  assert.equal(archive.params.workspace_id,id);assert.equal(archive.params.expected_revision,1);assert.equal(archive.params.confirm,true);
  assert.equal(workspaceWritable(f.state),false);assert.equal(f.node('workspace-lifecycle-restore').disabled,false);
  await f.view.change('active');const restore=f.calls.find(call=>call.method==='workspace.restore');
  assert.equal(restore.params.expected_revision,2);assert.notEqual(archive.params.operation_id,restore.params.operation_id);
  assert.equal(f.state.workspaceLifecycle.revision,3);assert.equal(f.view.isBusy(),false);
  assert.ok(f.calls.every(call=>!call.method.startsWith('session.')));
});

test('declined confirmation and unsupported Core cannot mutate or load',async t=>{
  const f=fixture(t);await f.view.refresh();const prompts=[];
  globalThis.confirm=message=>{prompts.push(message);return false;};
  assert.equal(await f.view.change('archived'),false);assert.equal(f.calls.length,1);
  assert.equal(prompts.length,1);assert.match(prompts[0],/保存大黑板/);
  f.state.capabilities.clear();f.view.sync();assert.equal(await f.view.refresh(),false);
  assert.equal(f.node('workspace-lifecycle').hidden,true);assert.equal(f.state.workspaceLifecycle,null);
});

test('busy and unknown mutation outcomes require fresh read without retrying the action',async t=>{
  const f=fixture(t,(method)=>{if(method==='workspace.archive')throw Error('workspace has active execution');});
  await f.view.refresh();assert.equal(await f.view.change('archived'),false);
  assert.equal(await f.view.change('archived'),false);assert.equal(f.calls.length,2);assert.equal(f.view.isBusy(),false);
  assert.equal(f.node('workspace-lifecycle-archive').disabled,true);
  await f.view.refresh();assert.equal(f.node('workspace-lifecycle-archive').disabled,false);
});

test('notification before mutation response neither releases busy state nor replays old receipt state',async t=>{
  const pending=deferred();const f=fixture(t,method=>method==='workspace.archive'?pending.promise:undefined);
  await f.view.refresh();const request=f.view.change('archived'),params=f.calls.at(-1).params;
  f.view.note({workspace:item('archived',2)});assert.equal(f.view.isBusy(),true);
  f.view.note({workspace:item('active',3)});f.set(item('active',3));
  pending.resolve({workspace:item('archived',2),operation_id:params.operation_id});assert.equal(await request,true);
  assert.equal(f.state.workspaceLifecycle.lifecycle,'active');assert.equal(f.state.workspaceLifecycle.revision,3);assert.equal(f.view.isBusy(),false);
});

test('older read cannot undo a newer workspace notification',async t=>{
  const pending=deferred();let delayed=false;
  const f=fixture(t,method=>method==='workspace.get'&&delayed?pending.promise:undefined);
  await f.view.refresh();delayed=true;const read=f.view.refresh();f.view.note({workspace:item('archived',2)});
  pending.resolve({workspace:item()});assert.equal(await read,false);
  assert.equal(f.state.workspaceLifecycle.lifecycle,'archived');assert.equal(f.node('workspace-lifecycle-restore').disabled,true);
  delayed=false;f.set(item('archived',2));assert.equal(await f.view.refresh({list:true}),true);
});

test('mismatched current identity and stale list revisions block lifecycle actions',async t=>{
  let mode='ok';
  const f=fixture(t,method=>{
    if(method!=='workspace.list')return undefined;
    if(mode==='wrongId')return {current_workspace_id:'different',management_scope:'current_workspace',workspaces:[{...item('archived',2),current:true}]};
    if(mode==='staleRev')return {current_workspace_id:id,management_scope:'current_workspace',workspaces:[{...item('archived',2),current:true}]};
    if(mode==='network')throw Error('temporary network drop');
    return undefined;
  });
  assert.equal(await f.view.refresh({list:true}),true);
  assert.equal(workspaceWritable(f.state),true);
  assert.equal(f.node('workspace-lifecycle-list').children.length,1);
  // Transient transport errors keep the last confirmed workspace writable.
  mode='network';
  assert.equal(await f.view.refresh({list:true}),false);
  assert.equal(workspaceWritable(f.state),true);
  assert.equal(f.node('workspace-lifecycle-list').children.length,1);
  // Contradictory identity or revision responses fail closed and drop stale rows.
  mode='wrongId';
  assert.equal(await f.view.refresh({list:true}),false);
  assert.equal(workspaceWritable(f.state),false);
  assert.equal(f.node('workspace-lifecycle-archive').disabled,true);
  assert.equal(f.node('workspace-lifecycle-list').children.length,0);
  mode='ok';
  assert.equal(await f.view.refresh({list:true}),true);
  assert.equal(workspaceWritable(f.state),true);
  mode='staleRev';
  assert.equal(await f.view.refresh({list:true}),false);
  assert.equal(workspaceWritable(f.state),false);
  assert.equal(f.node('workspace-lifecycle-archive').disabled,true);
  assert.equal(f.node('workspace-lifecycle-list').children.length,0);
  // Conflicting websocket note also fails closed on writability.
  mode='ok';
  assert.equal(await f.view.refresh({list:true}),true);
  assert.equal(workspaceWritable(f.state),true);
  assert.equal(f.view.note({workspace:{...item('active',1),workspace_id:'00000000-0000-0000-0000-000000000000'}}),false);
  assert.equal(workspaceWritable(f.state),false);
  assert.equal(f.node('workspace-lifecycle-list').children.length,0);
});

test('logout and reconnect discard late reads and late mutations from the previous connection',async t=>{
  const pending=deferred();let hold=false;
  const f=fixture(t,method=>hold&&(method==='workspace.get'||method==='workspace.archive')?pending.promise:undefined);
  await f.view.refresh();hold=true;const read=f.view.refresh();f.state.authenticated=false;f.view.clear();
  pending.resolve({workspace:item('archived',2)});assert.equal(await read,false);assert.equal(f.state.workspaceLifecycle,null);
  f.state.authenticated=true;hold=false;await f.view.refresh();hold=true;const action=f.view.change('archived');
  f.state.connectionEpoch++;f.view.sync();assert.equal(await action,false);assert.equal(f.state.workspaceLifecycle.lifecycle,'active','a reconnect keeps the last confirmed workspace while the old mutation is fenced');assert.equal(f.view.isBusy(),false);
});

test('workspace archive disables execution and session management while preserving settled inspection',()=>{
  const s=createState();s.capabilities.add('workspace.get');s.data={metadata:{lifecycle:'active'},controls:{},configuration:{configured:true,ready:true}};
  s.workspaceLifecycle=item('archived',2);let e=eligibility(s);
  assert.equal(e.send,false);assert.equal(e.resume,false);assert.equal(e.manage,false);assert.equal(e.settled,true);
  s.workspaceLifecycle=item('active',3);e=eligibility(s);assert.equal(e.send,true);assert.equal(e.resume,true);
});

test('session lifecycle notice gates mutations before durable reconciliation; archived tools remain readable',()=>{
  const s=createState();s.authenticated=true;s.session={id};
  s.data={metadata:{lifecycle:'active'},controls:{},configuration:{configured:true,ready:true}};
  const sockets=[];
  class Socket {constructor(){sockets.push(this);}close(){}}
  const events=createEvents({state:s,rpc:{call(){throw Error('state response intentionally delayed');}},onChange:()=>{},onError:error=>{throw error;},onConnection:()=>{},WebSocketClass:Socket,location:{protocol:'http:',host:'fixture'},
    clock:{setInterval:()=>1,setTimeout:()=>1,clearInterval(){},clearTimeout(){}}});
  events.start();assert.equal(eligibility(s).send,true);
  sockets[0].onmessage({data:JSON.stringify({method:'session.state',params:{session_id:id,metadata:{lifecycle:'archived'}}})});
  let e=eligibility(s);
  assert.equal(e.active,false);assert.equal(e.send,false);assert.equal(e.resume,false);assert.equal(e.manage,false);
  assert.equal(e.life,'active');assert.equal(e.settled,true);
  s.data.metadata.lifecycle='archived';e=eligibility(s);
  assert.equal(e.active,false);assert.equal(e.manage,true);
  events.stop();
});

test('workspace notifications and periodic reconciliation work in windows without a selected session',async()=>{
  const s=createState();s.authenticated=true;const sockets=[],timers=[];let notes=0,reads=0,changes=0;
  class Socket {constructor(){sockets.push(this);}close(){}}
  const events=createEvents({state:s,rpc:{call(){throw Error('unexpected session read');}},onChange:()=>changes++,onError:error=>{throw error;},onConnection:()=>{},
    onWorkspaceChanged:p=>{assert.equal(p.workspace.workspace_id,id);notes++;},reconcileWorkspace:async()=>{reads++;},WebSocketClass:Socket,location:{protocol:'http:',host:'fixture'},
    clock:{setInterval:fn=>{timers.push(fn);return 1;},setTimeout:()=>1,clearInterval(){},clearTimeout(){}}});
  events.start();sockets[0].onmessage({data:JSON.stringify({method:'workspace.changed',params:{workspace:item('archived',2)}})});
  assert.equal(notes,1);assert.equal(changes,1);await timers[0]();assert.equal(reads,1);events.stop();
});

test('prearchive merge is optional navigation and direct archive stays independent',async t=>{
  let available=true,checks=0;const opened=[];
  const f=fixture(t,undefined,{canOpenMerge:()=>{checks++;return available;},onOpenMerge:expected=>{opened.push(expected);return true;}});
  const merge=f.node('workspace-lifecycle-merge'),help=f.node('workspace-lifecycle-merge-help');
  assert.equal(f.view.openMerge(),false,'unread state cannot open');
  await f.view.refresh();checks=0;f.view.render();
  assert.equal(checks,1,'button and help share one availability check per render');
  assert.equal(merge.hidden,false);assert.equal(help.hidden,false);
  const calls=f.calls.length;assert.equal(merge.onclick(),true);
  assert.deepEqual(opened,[{workspace_id:id,revision:1}]);assert.equal(f.calls.length,calls);
  available=false;assert.equal(merge.onclick(),false,'a visible entry cannot reuse the earlier permission');
  assert.equal(merge.hidden,true);assert.equal(help.hidden,true);
  assert.equal(f.node('workspace-lifecycle-archive').disabled,false);
  assert.equal(await f.view.change('archived'),true);
  assert.equal(f.calls.filter(c=>c.method==='workspace.archive').length,1);
  assert.equal(opened.length,1,'archiving must not invoke or require merge');
});

test('prearchive navigation rechecks stale reads, pending mutation and lifecycle',async t=>{
  let reads=0,opened=0;const pending=deferred();
  const f=fixture(t,method=>method==='workspace.get'&&++reads===2?pending.promise:undefined,
    {canOpenMerge:()=>true,onOpenMerge:()=>{opened++;return true;}});
  await f.view.refresh();const refreshing=f.view.refresh();assert.equal(f.view.openMerge(),false);
  pending.resolve({workspace:item()});await refreshing;assert.equal(f.view.openMerge(),true);
  f.view.note({workspace:item('archived',2)});assert.equal(f.view.openMerge(),false);
  f.set(item('archived',2));await f.view.refresh();assert.equal(f.view.openMerge(),false);
  f.state.authenticated=false;assert.equal(f.view.openMerge(),false);assert.equal(opened,1);
});

test('workspace.get alone refreshes execution state while hiding admin lifecycle controls',async t=>{
  const f=fixture(t);
  f.state.capabilities=new Set(['workspace.get']);
  assert.equal(workspaceStateSupported(f.state),true);
  assert.equal(workspaceLifecycleSupported(f.state),false);
  f.view.sync();
  assert.equal(f.node('workspace-lifecycle').hidden,true);
  assert.equal(await f.view.refresh({quiet:true}),true);
  assert.equal(workspaceWritable(f.state),true);
  assert.deepEqual(f.calls.map(c=>c.method),['workspace.get']);
  assert.equal(await f.view.refresh({list:true}),false);
  assert.equal(await f.view.change('archived'),false);
  assert.deepEqual(f.calls.map(c=>c.method),['workspace.get']);
});

test('initial workspace.get loading suppresses unready runtime notice until load settles',async t=>{
  const node=installFakeDocument(t);
  const state=createState();
  state.authenticated=true;
  state.capabilities=new Set(['workspace.get','session.create']);
  state.workspaceLifecycleLoading=true;
  const session={id:'aaaaaaaa-1111-2222-3333-444444444444',title:'boot',status:'idle'};
  state.session=session;state.sessions=[session];
  state.data={session,metadata:{lifecycle:'active'},controls:{},configuration:{configured:true,ready:true},inputs:[],runs:[]};
  const workspace=createWorkspaceView(state,()=>{});
  workspace.render();
  assert.equal(node('runtime-notice').hidden,true,'loading must suppress the misleading unready banner');
  assert.equal(node('runtime-notice').textContent,'');

  const pending=deferred();
  const lifecycle=createWorkspaceLifecycle(state,{
    rpc:{call(method){assert.equal(method,'workspace.get');return pending.promise;}},
    onChange:()=>workspace.render(),
    onStatus:()=>{},
  });
  const req=lifecycle.refresh({quiet:true});
  assert.equal(state.workspaceLifecycleLoading,true);
  pending.reject(new Error('temporary read failure'));
  assert.equal(await req,false);
  assert.equal(state.workspaceLifecycleLoading,false);
  assert.equal(node('runtime-notice').hidden,false);
  assert.match(node('runtime-notice').textContent,/工作区执行状态尚未就绪/);
  const banner = node('runtime-notice');
  const text = banner.textContent;
  Object.defineProperty(banner,'textContent',{get:()=>text,set:()=>assert.fail('unchanged banner should not be rewritten')});
  workspace.render();
});

test('websocket open and reconnect retain the confirmed workspace until the baseline read settles',async t=>{
  const node=installFakeDocument(t);
  const state=createState();
  state.authenticated=true;
  state.capabilities=new Set(['workspace.get','session.create']);
  state.workspaceLifecycleLoading=true;
  const session={id:'aaaaaaaa-1111-2222-3333-444444444444',title:'boot',status:'idle'};
  state.session=session;state.sessions=[session];
  state.data={session,metadata:{lifecycle:'active'},controls:{},configuration:{configured:true,ready:true},inputs:[],runs:[]};
  const workspace=createWorkspaceView(state,()=>{});
  const reads=[];
  const lifecycle=createWorkspaceLifecycle(state,{
    rpc:{call(method){assert.equal(method,'workspace.get');const p=deferred();reads.push(p);return p.promise;}},
    onChange:()=>{lifecycle.sync();workspace.render();},
    onStatus:()=>{},
  });
  const sockets=[],timers=new Map();let nextTimer=0;
  class Socket{constructor(){sockets.push(this);}close(){}}
  const events=createEvents({
    state,
    rpc:{call(){throw Error('unexpected session RPC before debounce');}},
    onChange:()=>{lifecycle.sync();workspace.render();},
    onError:error=>{throw error;},
    onConnection:()=>{},
    onConnectionReady:()=>{void lifecycle.refresh({quiet:true});},
    reconcileWorkspace:()=>lifecycle.refresh({quiet:true}),
    WebSocketClass:Socket,
    random:()=>1,
    location:{protocol:'http:',host:'fixture'},
    clock:{
      setInterval:()=>1,
      clearInterval(){},
      setTimeout(fn,ms){timers.set(++nextTimer,{fn,ms});return nextTimer;},
      clearTimeout(id){timers.delete(id);},
    },
  });
  t.after(()=>events.stop());
  events.start();
  sockets[0].onopen();
  assert.equal(state.connectionEpoch,1);
  assert.equal(state.workspaceLifecycle,null);
  assert.equal(state.workspaceLifecycleLoading,true);
  assert.equal(node('runtime-notice').hidden,true,'ws.onopen must keep unready banner suppressed');
  assert.equal(reads.length,1,'onConnectionReady triggers immediate workspace.get before debounce');

  reads[0].resolve({workspace:item('active',1)});
  await new Promise(resolve=>setImmediate(resolve));
  assert.equal(state.workspaceLifecycleLoading,false);
  assert.equal(workspaceWritable(state),true);
  assert.equal(node('runtime-notice').hidden,true);

  sockets[0].onclose({code:1006});
  assert.equal(state.connectionEpoch,1,'a brief close keeps the last confirmed generation');
  assert.equal(state.workspaceLifecycle.lifecycle,'active','a brief close keeps the confirmed workspace projection');
  assert.equal(node('runtime-notice').hidden,true);

  const loss=[...timers.entries()].find(([,entry])=>entry.ms===3000);
  assert.ok(loss,'disconnect notice timer should be scheduled');
  timers.delete(loss[0]);
  loss[1].fn();
  assert.equal(state.connectionEpoch,1,'a transport loss alone does not advance the physical generation');
  assert.equal(state.workspaceLifecycle.lifecycle,'active');
  assert.equal(state.workspaceLifecycleLoading,false);
  assert.equal(node('runtime-notice').hidden,true);

  const reconnect=[...timers.entries()].find(([,entry])=>entry.ms===500);
  assert.ok(reconnect,'reconnect timer should be scheduled');
  timers.delete(reconnect[0]);
  reconnect[1].fn();
  sockets[1].onopen();
  assert.equal(state.connectionEpoch,2,'the reopened socket owns a new physical generation');
  assert.equal(reads.length,2);
  assert.equal(state.workspaceLifecycle.lifecycle,'active','the previous baseline remains published until replacement');
  assert.equal(state.workspaceLifecycleLoading,false);
  assert.equal(node('runtime-notice').hidden,true);

  reads[1].reject(new Error('reconnect read failed'));
  await new Promise(resolve=>setImmediate(resolve));
  assert.equal(state.workspaceLifecycleLoading,false);
  assert.equal(state.workspaceLifecycle.lifecycle,'active','a failed refresh does not erase a confirmed workspace');
  assert.equal(workspaceWritable(state),true);
  assert.equal(node('runtime-notice').hidden,true);

  state.connectionEpoch++;
  state.authenticated=false;
  lifecycle.sync();
  assert.equal(state.workspaceLifecycleLoading,false);

  const appSource=readFileSync(new URL('../../static/app.mjs',import.meta.url),'utf8');
  assert.match(appSource,/onConnectionReady:\(\)=>\{[^}]*settings\.workspaceLifecycle\.refresh\(\{quiet:true\}\)/);
});

test('losing admin lifecycle capabilities mid-flight does not wedge refresh or workspaceLifecycleLoading',async t=>{
  let pending=deferred(),hold=true;
  const f=fixture(t,method=>method==='workspace.get'&&hold?pending.promise:undefined);
  const first=f.view.refresh({list:true});
  assert.equal(f.state.workspaceLifecycleLoading,true);
  for(const cap of ['workspace.list','workspace.archive','workspace.restore'])f.state.capabilities.delete(cap);
  pending.resolve({workspace:item('active',1)});
  assert.equal(await first,false);
  assert.equal(f.state.workspaceLifecycleLoading,false);
  hold=false;
  assert.equal(await f.view.refresh({quiet:true}),true,'workspace.get refresh must remain unwedged');
  assert.equal(workspaceWritable(f.state),true);

  f.state.capabilities=new Set(WORKSPACE_LIFECYCLE_CAPABILITIES);
  f.view.clear();
  pending=deferred();hold=true;
  const second=f.view.refresh({list:true});
  assert.equal(f.state.workspaceLifecycleLoading,true);
  f.state.capabilities.delete('workspace.list');
  f.view.sync();
  assert.equal(f.state.workspaceLifecycleLoading,false,'sync must clear wedged loading for dropped list read');
  hold=false;
  assert.equal(await f.view.refresh({quiet:true}),true,'new workspace.get refresh starts even before old list read settles');
  assert.equal(f.state.workspaceLifecycle.lifecycle,'active');
  pending.resolve({workspace:item('archived',2)});
  assert.equal(await second,false);
  assert.equal(f.state.workspaceLifecycle.lifecycle,'active','stale dropped list read cannot clobber newer state');
  assert.equal(f.state.workspaceLifecycleLoading,false);
});

test('workspace identity cards survive sync but reflect a fresh directory list',async t=>{
  const f=fixture(t),list=f.node('workspace-lifecycle-list');
  assert.equal(await f.view.refresh({list:true}),true);
  const card=list.children[0];
  f.view.sync();
  assert.equal(list.children[0],card,'an unchanged list keeps its card');
  f.set({...item('active',2),workspace_dir:'/updated-project'});
  assert.equal(await f.view.refresh({list:true}),true);
  assert.notEqual(list.children[0],card);
  assert.match(list.textContent,/\/updated-project/);
  assert.match(list.textContent,/修订 2/);
});

test('a transient reconnect keeps the composer note and run glyph stable until a durable stop',t=>{
  const node=installFakeDocument(t);
  const state=createState();
  state.authenticated=true;
  state.capabilities=new Set(['workspace.get','session.submit']);
  const session={id,title:'live',status:'running'};
  state.session=session;state.sessions=[session];
  state.data={session,metadata:{lifecycle:'active'},controls:{},
    configuration:{configured:true,ready:true},active_run_id:'run-1',inputs:[],runs:[{id:'run-1',status:'running'}]};
  state.workspaceLifecycle=item('active',1);
  const workspace=createWorkspaceView(state,()=>{});
  const headerIcon=()=>descendants(node('chat-meta')).find(row=>String(row.className).includes('chat-status-icon'));
  const note=()=>node('composer-blocked-note');
  workspace.render();
  assert.equal(note().hidden,true);
  assert.equal(node('composer-input').disabled,false);
  assert.equal(headerIcon().dataset.kind,'running');
  assert.match(headerIcon().className,/operation-spinner/);

  // What a 1005 close and immediate reconnect does today: one connection epoch
  // bump clears the workspace projection until workspace.get returns.
  state.connectionEpoch++;
  state.sessionStateStale=true;
  state.workspaceLifecycle=null;
  state.workspaceLifecycleLoading=true;
  workspace.render();
  assert.equal(note().hidden,true,'a reconnect must not tell the operator the session is unavailable');
  assert.equal(headerIcon().dataset.kind,'running','a stale read must not become the paused glyph');
  assert.doesNotMatch(headerIcon().className,/operation-spinner/);
  assert.equal(node('run-activity-icon').dataset.kind,'running','the run signal must not flash paused');

  state.workspaceLifecycle=item('active',2);
  state.workspaceLifecycleLoading=false;
  state.sessionStateStale=false;
  workspace.render();
  assert.equal(note().hidden,true);
  assert.equal(node('composer-input').disabled,false);
  assert.equal(headerIcon().dataset.kind,'running');
  assert.match(headerIcon().className,/operation-spinner/);

  state.data={...state.data,active_run_id:null,controls:{user_stopped:true}};
  workspace.render();
  assert.equal(note().hidden,false,'a real stop must remain visible');
  assert.match(note().textContent,/会话已停止/);
  assert.equal(headerIcon().dataset.kind,'stopped');
});

test('session setting saves keep the composer usable while global actions stay silent but locked',t=>{
  const node=installFakeDocument(t);
  const state=createState();
  state.authenticated=true;
  state.capabilities=new Set(['workspace.get','session.submit','session.model.select','session.thinking.set']);
  const session={id,title:'live',status:'idle'};
  state.session=session;state.sessions=[session];
  state.data={session,metadata:{lifecycle:'active',revision:3,selection:{provider_id:'p',model_id:'m'}},controls:{},
    configuration:{configured:true,ready:true}};
  state.workspaceLifecycle=item('active',1);
  const workspace=createWorkspaceView(state,()=>{});
  const note=()=>node('composer-blocked-note'),input=()=>node('composer-input'),send=()=>node('send-btn');
  for(const key of ['thinking','model','prompt']){
    state.busy.add(key);workspace.render();
    assert.equal(note().hidden,true,key+' save must not show the blocked warning');
    assert.equal(input().disabled,false,key+' save keeps the draft editable');
    assert.equal(send().disabled,key==='model','only a pending model destination holds sending');
    if(key==='model')assert.match(send().title,/模型切换确认/);
    state.busy.delete(key);
  }
  state.busy.add('action');workspace.render();
  assert.equal(note().hidden,true,'transient global actions do not flash a warning');
  assert.equal(input().disabled,true,'global actions still lock the composer');
  state.busy.delete('action');
});

test('workspace lifecycle renders unified local/remote location and rejects invalid location values', async t => {
  const f = fixture(t);
  f.set({...item('active', 1), location: 'local'});
  assert.equal(await f.view.refresh({list: true}), true);
  assert.equal(f.node('workspace-lifecycle-state').textContent, '活动 · 本地');
  assert.match(f.node('workspace-lifecycle-list').textContent, /活动 · 本地 · 当前工作区/);

  f.set({...item('active', 2), location: 'remote'});
  assert.equal(await f.view.refresh({list: true}), true);
  assert.equal(f.node('workspace-lifecycle-state').textContent, '活动 · 远端');
  assert.match(f.node('workspace-lifecycle-list').textContent, /活动 · 远端 · 当前工作区/);

  f.set({...item('active', 3), location: 'bogus'});
  assert.equal(await f.view.refresh({list: false}), false);
  assert.equal(f.state.workspaceLifecycle.execution_available, false);
});
