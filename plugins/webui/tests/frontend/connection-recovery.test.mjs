import test from 'node:test';
import assert from 'node:assert/strict';
import {createState} from '../../static/state.mjs';
import {createEvents} from '../../static/events.mjs';
import {createWorkspaceView} from '../../static/views/workspace.mjs';
import {installFakeDocument} from './fake-document.mjs';

test('a reconnect keeps the mounted session and draft, then replaces the baseline in a new generation', async t => {
  const node=installFakeDocument(t);
  const state=createState();
  state.authenticated=true;
  state.capabilities=new Set(['workspace.get','session.submit']);
  const session={id:'reconnect-session',title:'Reconnect',status:'running'};
  state.session=session;state.sessions=[session];
  state.workspaceLifecycle={workspace_id:'workspace-1',workspace_dir:'/project',path_utf8:true,
    lifecycle:'active',revision:1,execution_available:true};
  let data={session,metadata:{lifecycle:'active'},controls:{},
    configuration:{configured:true,ready:true},active_run_id:'run-1',inputs:[],runs:[{id:'run-1',status:'running'}]};
  state.data=data;
  const sockets=[],connection=[],timeouts=new Map();let nextTimer=0;
  class Socket{constructor(){sockets.push(this);}close(){this.onclose?.();}}
  const clock={
    setTimeout(fn,ms){timeouts.set(++nextTimer,{fn,ms});return nextTimer;},
    clearTimeout(id){timeouts.delete(id);},
    setInterval(){return ++nextTimer;},
    clearInterval(){},
  };
  async function flush(ms=180){
    const entries=[...timeouts].filter(([,entry])=>entry.ms===ms);
    for(const [id,entry] of entries){timeouts.delete(id);await entry.fn();}
  }
  const rpc={async call(method,params){
    if(method==='session.state')return data;
    if(method==='session.transcript')return {messages:[],next_seq:params.after_seq,has_more:false};
    if(method==='session.events')return {events:[],next_seq:params.after_seq,has_more:false};
    throw new Error('unexpected RPC '+method);
  }};
  const workspace=createWorkspaceView(state,()=>{});
  const events=createEvents({state,rpc,clock,random:()=>1,WebSocketClass:Socket,
    location:{protocol:'http:',host:'fixture'},onChange:()=>workspace.render(),onError:error=>{throw error;},
    onConnection:value=>connection.push(value)});
  t.after(()=>events.stop());
  events.start();
  sockets[0].onopen();
  await flush();
  assert.equal(state.sessionStateStale,false);
  const composer=node('composer-input');
  composer.value='draft survives reconnect';
  workspace.render();
  assert.equal(composer.disabled,false);
  assert.equal(node('composer-blocked-note').hidden,true);
  const epoch=state.epoch,generation=state.connectionEpoch,revision=state.data.metadata;

  sockets[0].onclose({code:1005,reason:'test loss'});
  assert.equal(state.epoch,epoch,'the selected session is not reloaded');
  assert.equal(state.session.id,'reconnect-session');
  assert.equal(composer.value,'draft survives reconnect','the draft survives transport loss');
  assert.equal(node('composer-blocked-note').hidden,true,'transport loss does not disable the composer');
  assert.equal(state.connectionEpoch,generation,'the socket is not a new generation until it opens');
  assert.equal(state.data,data,'the last confirmed baseline stays published');

  await flush(180);
  assert.equal(state.data.controls.user_stopped,undefined);

  await flush(500);
  assert.equal(sockets.length,2);
  data={...data,active_run_id:null,controls:{user_stopped:true},metadata:{...data.metadata,revision:2}};
  sockets[1].onopen();
  assert.equal(state.connectionEpoch,generation+1,'the opened socket owns a new physical generation');
  assert.equal(state.data.controls.user_stopped,undefined,'the old baseline remains until the new read commits');

  await flush(180);
  assert.equal(state.epoch,epoch,'the session generation is unchanged');
  assert.equal(state.session.id,'reconnect-session');
  assert.equal(composer.value,'draft survives reconnect','the draft survives baseline replacement');
  assert.equal(state.data.controls.user_stopped,true,'the new generation publishes the durable stop');
  assert.notEqual(state.data.metadata,revision);
  assert.equal(node('composer-blocked-note').hidden,false,'a real stop remains visible');
  assert.match(node('composer-blocked-note').textContent,/会话已停止/);
  assert.ok(connection.every(value=>!value.includes('1005')));
});
