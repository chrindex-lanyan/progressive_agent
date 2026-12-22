import test from 'node:test';
import assert from 'node:assert/strict';
import {setImmediate} from 'node:timers/promises';
import {createEvents} from '../../static/events.mjs';
import {createState,selectSession,TRANSCRIPT_WINDOW} from '../../static/state.mjs';
import {createWorkspaceView,TRANSCRIPT_ROW_LIMIT} from '../../static/views/workspace.mjs';
import {Node,doc} from './fake-dom.mjs';

class CountedMap extends Map {
  visits=0;
  *values(){for(const value of super.values()){this.visits++;yield value;}}
}

function fixture(t,{local=true}={}){
  const old=Object.getOwnPropertyDescriptor(globalThis,'document');
  const nodes=new Map(),replaces=new Map();
  function node(id){
    if(!nodes.has(id)){
      const element=Object.assign(new Node('div'),{id,scrollTop:0,scrollHeight:0,clientHeight:0});
      element.replaceChildren=(...items)=>{replaces.set(id,(replaces.get(id)??0)+1);Node.prototype.replaceChildren.call(element,...items);};
      nodes.set(id,element);
    }
    return nodes.get(id);
  }
  node('conversation-scroll').insertBefore=()=>{};
  Object.defineProperty(globalThis,'document',{configurable:true,value:{...doc,getElementById:node,querySelectorAll:()=>[]}});
  const state=createState();state.authenticated=true;state.capabilities.add(TRANSCRIPT_WINDOW);
  selectSession(state,{id:'fixture'});
  const view=createWorkspaceView(state,()=>{});
  const calls=[],errors=[],renders=[];
  let socket,latest,stopped=false,localChanges=0;
  const clock={setTimeout(){},clearTimeout(){},setInterval(){},clearInterval(){}};
  const events=createEvents({state,clock,location:{protocol:'http:',host:'fixture.invalid'},
    WebSocketClass:class{constructor(){socket=this;}close(){}},onConnection(){},onError:e=>errors.push(e),
    onChange(){view.render();renders.push({hidden:node('preview-box').hidden,committed:state.messages.has('final')});},
    ...(local?{onPreviewChange(){localChanges++;view.renderPreviewFrame();}}:{}),
    rpc:{async call(method,args){
      calls.push(method);
      if(method==='session.state')return {session:{id:'fixture'},active_run_id:stopped?null:'run',metadata:{lifecycle:'active'},controls:{user_stopped:stopped}};
      if(method==='session.events')return {events:[],next_seq:args.after_seq??'0',has_more:false};
      if(method==='session.transcript')return {session_id:'fixture',messages:latest?[latest]:[],next_seq:latest?.seq??args.after_seq??'0',has_more:false,has_older:false};
      throw Error('Unexpected RPC '+method);
    }},
  });
  events.start();socket.onopen();
  t.after(()=>{events.stop();if(old)Object.defineProperty(globalThis,'document',old);else delete globalThis.document;});
  return {state,view,node,replaces,events,calls,errors,renders,localChanges:()=>localChanges,
    frame(method,params){socket.onmessage({data:JSON.stringify({method,params:{session_id:'fixture',...params}})});},
    commit(row){latest=row;},stopRun(){stopped=true;}};
}
const modelPreview=(n,extra={})=>({run_id:'run',step_id:'step',attempt_id:'try',preview:{message:{content:'Frame '+n}},...extra});

test('accepted frames update synchronously without rendering or sorting the retained transcript',async t=>{
  const f=fixture(t);await f.events.reconcile();
  const messageCount=TRANSCRIPT_ROW_LIMIT+200,eventCount=256;
  f.state.messages=new CountedMap(Array.from({length:messageCount},(_,i)=>['m'+i,{seq:String(i+1),event_id:'m'+i,type:'model.response',message:{role:'assistant',content:'Synthetic '+i}}]));
  f.state.events=new CountedMap(Array.from({length:eventCount},(_,i)=>['e'+i,{seq:String(i+1),event_id:'e'+i,type:'audit.note'}]));
  f.view.render();
  f.state.messages.visits=f.state.events.visits=0;
  const children=[...f.node('transcript-list').children];assert.equal(children.length,TRANSCRIPT_ROW_LIMIT);
  const full=f.renders.length,chips=f.replaces.get('control-chips'),calls=f.calls.length;
  for(let n=1;n<=12;n++){
    f.frame('model.preview',modelPreview(n));
    assert.equal(f.node('preview-text').textContent,'Frame '+n);
  }
  assert.equal(f.localChanges(),12);
  assert.equal(f.renders.length,full);
  assert.equal(f.replaces.get('control-chips'),chips);
  assert.equal(f.calls.length,calls);
  assert.ok(children.every((child,i)=>child===f.node('transcript-list').children[i]));
  // acceptPreview verifies the bounded rings on the first frame of an attempt
  // and fast-paths subsequent deltas while event/message sizes stay unchanged.
  assert.equal(f.state.messages.visits,messageCount);
  assert.equal(f.state.events.visits,eventCount);
  assert.deepEqual(f.errors,[]);
});

test('early and foreign frames are not replayed; a committed HTTP row wins without a preview flash',async t=>{
  const f=fixture(t);
  f.frame('model.preview',modelPreview(0));assert.equal(f.localChanges(),0);
  await f.events.reconcile();assert.equal(f.state.preview,null);
  f.frame('model.preview',modelPreview(0,{session_id:'elsewhere'}));assert.equal(f.localChanges(),0);
  f.frame('model.preview',modelPreview(1));assert.equal(f.localChanges(),1);assert.equal(f.node('preview-box').hidden,false);
  f.commit({seq:'1',event_id:'final',type:'model.response',run_id:'run',step_id:'step',message:{role:'assistant',content:'Persisted'}});
  const before=f.renders.length;
  f.frame('session.event',{event:{seq:'1',event_id:'final',type:'model.response',payload:{run_id:'run',step_id:'step',purpose:'main'}}});
  await setImmediate();
  assert.deepEqual(f.renders.slice(before),[{hidden:true,committed:true}]);
  f.frame('model.preview',modelPreview(2));assert.equal(f.localChanges(),1);assert.equal(f.node('preview-box').hidden,true);
  assert.deepEqual(f.errors,[]);
});

test('stopping retires the preview through a full render and late frames cannot revive it',async t=>{
  const f=fixture(t);await f.events.reconcile();
  f.frame('model.preview',modelPreview(1));assert.equal(f.node('preview-box').hidden,false);
  f.stopRun();await f.events.reconcile();
  assert.equal(f.node('preview-box').hidden,true);
  assert.equal(f.node('interrupted-preview').hidden,false);
  f.frame('model.preview',modelPreview(2));assert.equal(f.localChanges(),1);assert.equal(f.node('preview-box').hidden,true);
  assert.deepEqual(f.errors,[]);
});

test('omitting onPreviewChange preserves the legacy full render callback',async t=>{
  const f=fixture(t,{local:false});await f.events.reconcile();
  const before=f.renders.length;
  f.frame('model.preview',modelPreview(1));
  assert.equal(f.renders.length,before+1);assert.equal(f.node('preview-text').textContent,'Frame 1');
});

test('ring eviction keeping events.size constant still invalidates acceptPreview fast path',async t=>{
  const {acceptPreview,retainRecords} = await import('../../static/state.mjs');
  const f=fixture(t);await f.events.reconcile();
  const limits={count:4,bytes:1024*1024};
  retainRecords(f.state.events,[
    {seq:'1',event_id:'e1',type:'audit.note'},
    {seq:'2',event_id:'e2',type:'audit.note'},
    {seq:'3',event_id:'e3',type:'audit.note'},
    {seq:'4',event_id:'e4',type:'audit.note'},
  ],limits);
  assert.equal(f.state.events.size,4);
  assert.equal(acceptPreview(f.state,{session_id:'fixture',...modelPreview(1)}),true);
  // Retaining a terminal model.failed evicts e1 so events.size stays 4.
  retainRecords(f.state.events,[
    {seq:'5',event_id:'e5',type:'model.failed',session_id:'fixture',payload:{run_id:'run',step_id:'step',attempt_id:'try'}},
  ],limits);
  assert.equal(f.state.events.size,4);
  assert.equal(acceptPreview(f.state,{session_id:'fixture',...modelPreview(2)}),false);
});
