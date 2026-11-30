import test from 'node:test';
import assert from 'node:assert/strict';
import {setImmediate} from 'node:timers/promises';
import {createEvents} from '../../static/events.mjs';
import {createState,selectSession,TRANSCRIPT_WINDOW} from '../../static/state.mjs';
import {createWorkspaceView} from '../../static/views/workspace.mjs';
import {Node,doc} from './fake-dom.mjs';

const active=(id='a')=>({session:{id},metadata:{lifecycle:'active'},configuration:{configured:true,ready:true}});
function fixture(t,call,{readState=args=>active(args.session_id),...auxiliary}={}){
  const nodes=new Map(),node=id=>{
    if(!nodes.has(id))nodes.set(id,Object.assign(new Node('div'),{id,scrollTop:0,scrollHeight:0,clientHeight:0}));
    return nodes.get(id);
  };
  const scroller=node('conversation-scroll');let box;
  scroller.insertBefore=(n,anchor)=>{assert.equal(anchor,node('transcript-empty'));box=n;};
  const previous=Object.getOwnPropertyDescriptor(globalThis,'document');
  Object.defineProperty(globalThis,'document',{configurable:true,value:{...doc,getElementById:node,querySelectorAll:()=>[]}});
  t.after(()=>{if(previous)Object.defineProperty(globalThis,'document',previous);else delete globalThis.document;});
  const state=createState(),calls=[],errors=[];
  state.authenticated=true;state.capabilities.add(TRANSCRIPT_WINDOW);
  const controller=createEvents({state,rpc:{async call(method,args){
    calls.push([method,args]);
    if(method==='session.state')return readState(args);
    return call(method,args);
  }},onChange:()=>view.render(),onError:error=>errors.push(error),...auxiliary});
  const view=createWorkspaceView(state,()=>{},null,null,{retryHistory:controller.retryHistory});
  return {state,node,calls,errors,controller,select(id){selectSession(state,{id});view.render();},status:()=>box.children[0].textContent,retry:()=>box.children[1]};
}
const message=(id,text)=>({session_id:id,messages:[{seq:'1',event_id:text,type:'model.response',message:{role:'assistant',content:text}}],next_seq:'1',has_older:false});
const empty=id=>({session_id:id,messages:[],next_seq:'0',has_older:false});
const eventPage={events:[],next_seq:'0'};

test('first history paints while workspace, grants, raw ring and session state are still pending',async t=>{
  const transcript=Promise.withResolvers(),workspace=Promise.withResolvers(),grants=Promise.withResolvers(),events=Promise.withResolvers(),status=Promise.withResolvers(),order=[];
  const f=fixture(t,(method,args)=>{
    order.push(method);assert.equal(args.tail,true);assert.equal(args.limit,100);
    return method==='session.transcript'?transcript.promise:events.promise;
  },{readState:()=>status.promise,reconcileWorkspace:()=>{order.push('workspace');return workspace.promise;},reconcileGrants:()=>{order.push('grants');return grants.promise;}});
  f.select('a');const run=f.controller.reconcile();
  assert.equal(f.status(),'正在加载会话历史…');
  assert.equal(f.node('transcript-list').getAttribute('aria-busy'),'true');
  assert.deepEqual(order,['session.transcript','workspace']);
  transcript.resolve(message('a','already visible'));await setImmediate();
  assert.match(f.node('transcript-list').textContent,/already visible/);
  assert.equal(f.node('transcript-list').getAttribute('aria-busy'),'false');
  assert.equal(f.status(),'');
  assert.equal(f.state.data,null);
  assert.equal(f.node('send-btn').disabled,true);
  workspace.resolve();await setImmediate();
  assert.deepEqual(order,['session.transcript','workspace','grants']);
  grants.resolve();await setImmediate();
  assert.equal(order.at(-1),'session.events');
  assert.equal(f.state.data,null);
  assert.match(f.node('transcript-list').textContent,/already visible/);
  status.resolve(active());await setImmediate();
  assert.equal(f.state.data.session.id,'a');assert.equal(f.state.timeline.eventReady,false);
  events.resolve(eventPage);await run;assert.deepEqual(f.errors,[]);
});

test('a committed response replaces the live thinking while other reconciliation is blocked',async t=>{
  const workspace=Promise.withResolvers(), transcript=Promise.withResolvers();
  let blocked=false, ws;
  const f=fixture(t,(method,args)=>method==='session.transcript'?(blocked&&args.after_seq==='0'?transcript.promise:{...empty('a'),next_seq:args.after_seq??'0'}):eventPage,{
    reconcileWorkspace:()=>blocked?workspace.promise:undefined,
    WebSocketClass:class{constructor(){ws=this;}close(){}},
    location:{protocol:'http:',host:'localhost'},
    clock:{setTimeout(){},clearTimeout(){},setInterval(){},clearInterval(){}},
    onConnection(){},
  });
  const notify=(method,params)=>ws.onmessage({data:JSON.stringify({method,params:{session_id:'a',...params}})});
  f.select('a');f.controller.start();await f.controller.reconcile();
  t.after(()=>f.controller.stop());
  f.state.data.active_run_id='run';
  const scope={run_id:'run',step_id:'step',attempt_id:'try'};
  notify('model.preview',{...scope,preview:{message:{reasoning_content:'live thinking'}}});
  assert.equal(f.node('preview-box').hidden,false);
  assert.match(f.node('preview-reasoning').textContent,/live thinking/);
  blocked=true;const reconciliation=f.controller.reconcile();
  const event={type:'model.response',seq:'5',event_id:'response',payload:{...scope,purpose:'main',message:{content:'not the RPC record'}}};
  // The raw cursor may trail ordinary notifications without a loss or a blank handoff.
  notify('session.event',{event:{type:'request.snapshot',seq:'4'}});
  notify('session.event',{event});notify('session.event',{event});
  assert.equal(f.calls.filter(([method])=>method==='session.transcript').length,2);
  assert.equal(f.state.transcriptCursor,'0');assert.equal(f.state.eventCursor,'0');
  assert.equal(f.node('preview-box').hidden,false);
  assert.equal(f.state.messages.size,0);
  transcript.resolve({session_id:'a',messages:[{seq:'5',event_id:'response',type:'model.response',message:{role:'assistant',reasoning_content:'persisted thinking'}}],next_seq:'5',has_more:false});
  await setImmediate();
  assert.match(f.node('transcript-list').textContent,/persisted thinking/);
  assert.doesNotMatch(f.node('transcript-list').textContent,/not the RPC record/);
  assert.equal(f.node('preview-box').hidden,true);
  assert.equal(f.state.transcriptCursor,'5');assert.equal(f.state.eventCursor,'0');
  assert.equal(f.calls.filter(([method])=>method==='session.transcript').length,2);
  notify('model.preview',{...scope,preview:{message:{reasoning_content:'late duplicate'}}});
  assert.equal(f.node('preview-box').hidden,true);
  workspace.resolve();await reconciliation;
  assert.deepEqual(f.errors,[]);
});

test('switching away and back fences stale success and failure by selection epoch',async t=>{
  const first=Promise.withResolvers(),second=Promise.withResolvers(),current=Promise.withResolvers(),pending=[first,second,current];
  const f=fixture(t,method=>method==='session.transcript'?pending.shift().promise:eventPage);
  f.select('a');const a=f.controller.reconcile();
  f.select('b');const b=f.controller.reconcile();
  f.select('a');const back=f.controller.reconcile();
  current.resolve(message('a','current only'));await back;
  second.reject(Object.assign(new Error('old credential or scope'),{status:401}));
  first.resolve(message('a','stale same ID'));await Promise.all([a,b]);
  assert.match(f.node('transcript-list').textContent,/current only/);
  assert.doesNotMatch(f.node('transcript-list').textContent,/stale same ID/);
  assert.deepEqual(f.errors,[]);assert.equal(f.status(),'');
});

test('first request failure persists through automatic rounds; manual retry is deduplicated and can resolve empty',async t=>{
  const first=Promise.withResolvers(),retry=Promise.withResolvers(),workspace=Promise.withResolvers();let reads=0,aux=0;
  const approval={id:'pending-review',status:'pending'};
  const f=fixture(t,method=>method==='session.transcript'?++reads===1?first.promise:retry.promise:
    method==='approval.list'?{approvals:[approval]}:eventPage,
    {reconcileWorkspace:()=>++aux===1?undefined:workspace.promise});
  f.state.capabilities.add('approval.list');
  f.select('a');const run=f.controller.reconcile();
  first.reject(new Error('private RPC error'));await run;
  assert.equal(f.status(),'无法加载会话历史，请重试。');
  assert.equal(f.retry().hidden,false);assert.equal(f.retry().getAttribute('aria-disabled'),'false');
  // A transient transcript error must not suppress current run state or
  // pending approvals for the entire session until a manual history read.
  assert.equal(f.state.data?.session.id,'a');
  assert.deepEqual(f.state.approvals,[approval]);assert.deepEqual(f.errors,[]);
  const poll=f.controller.reconcile();assert.equal(reads,1);
  globalThis.document.activeElement=f.retry();f.retry().onclick();f.retry().onclick();
  assert.equal(reads,2);assert.equal(f.status(),'正在加载会话历史…');
  assert.equal(f.retry().getAttribute('aria-disabled'),'true');
  retry.resolve(empty('a'));await setImmediate();
  assert.equal(f.status(),'暂无消息。');assert.equal(f.retry().hidden,true);
  assert.equal(f.node('conversation-scroll').focused,true);
  assert.equal(f.node('transcript-list').getAttribute('aria-busy'),'false');
  assert.equal(f.state.data.session.id,'a');
  workspace.resolve();await poll;
  assert.equal(f.state.data.session.id,'a');assert.equal(reads,2);
});

test('raw ring failure and later transcript failure are independent of state and approvals',async t=>{
  let tail=true,phase=0;
  const f=fixture(t,(method,args)=>{
    if(method==='session.events'&&phase===0)throw new Error('raw ring unavailable');
    if(method==='session.transcript'){
      if(tail){tail=false;return message('a','first');}
      throw new Error('incremental transcript unavailable');
    }
    if(method==='approval.list')return {approvals:[{id:'r'+phase,status:'pending'}]};
    return eventPage;
  });
  f.state.capabilities.add('approval.list');f.select('a');await f.controller.reconcile();
  assert.equal(f.state.data.session.id,'a');assert.equal(f.state.approvals[0].id,'r0');
  phase=1;await f.controller.reconcile();
  assert.equal(f.state.approvals[0].id,'r1');
  assert.match(f.node('transcript-list').textContent,/first/);
  assert.deepEqual(f.errors.map(e=>e.message),['raw ring unavailable','incremental transcript unavailable']);
});

test('an unauthorized history read fences a pending status snapshot and its dependent reads',async t=>{
  const status=Promise.withResolvers();
  const f=fixture(t,method=>{
    if(method==='session.transcript')return empty('a');
    throw Object.assign(new Error('expired'),{status:401});
  },{readState:()=>status.promise});
  f.state.capabilities.add('approval.list');f.select('a');const read=f.controller.reconcile();await setImmediate();
  assert.equal(f.errors[0]?.status,401);
  status.resolve(active());await read;await f.controller.reconcile();
  assert.deepEqual(f.calls.map(([name])=>name),['session.transcript','session.state','session.events']);
  assert.equal(f.state.data,null);assert.deepEqual(f.state.approvals,[]);
});

test('an unauthorized state read fences a pending history page',async t=>{
  const history=Promise.withResolvers(),error=Object.assign(Error('expired'),{status:401});
  const f=fixture(t,method=>{assert.equal(method,'session.transcript');return history.promise;},{readState:()=>{throw error;}});
  f.select('a');const read=f.controller.reconcile();await setImmediate();assert.deepEqual(f.errors,[error]);
  history.resolve(message('a','late content'));await read;
  assert.equal(f.state.messages.size,0);assert.equal(f.state.timeline.messageReady,false);
  assert.deepEqual(f.calls.map(([name])=>name),['session.transcript','session.state']);
});

test('a confirmed terminal state paints immediately without blanking a pending transcript handoff',async()=>{
  const state=createState();state.authenticated=true;selectSession(state,{id:'s'});
  state.capabilities.add(TRANSCRIPT_WINDOW);state.timeline.messageReady=true;state.timeline.eventReady=true;
  state.data={session:{id:'s'},active_run_id:'run'};
  const scope={run_id:'run',step_id:'step'},frames=[],transcript=Promise.withResolvers();
  state.preview={session_id:'s',...scope,attempt_id:'try',preview:{message:{reasoning_content:'live'}}};
  const controller=createEvents({state,rpc:{async call(method){
    if(method==='session.state')return {session:{id:'s'},active_run_id:null,runs:[{id:'run',status:'completed'}]};
    if(method==='session.events')return eventPage;
    if(method==='session.transcript')return transcript.promise;
    throw Error(method);
  }},onChange:()=>frames.push({active:state.data.active_run_id,live:!!state.preview,saved:state.messages.has('answer')}),onError:error=>{throw error;}});
  const read=controller.reconcile();await setImmediate();
  assert.deepEqual(frames,[{active:null,live:true,saved:false}]);
  transcript.resolve({messages:[{seq:'1',event_id:'answer',type:'model.response',...scope,message:{role:'assistant',content:'saved'}}],next_seq:'1',has_more:false});
  await read;assert.deepEqual(frames.at(-1),{active:null,live:false,saved:true});
  assert.ok(frames.every(({live,saved})=>live||saved));
});

for(const mode of ['verified raw event','transcript wins HTTP race'])test(`HTTP handoff retires preview before painting (${mode})`,async()=>{
  const state=createState();state.authenticated=true;selectSession(state,{id:'s'});
  state.capabilities.add(TRANSCRIPT_WINDOW);state.timeline.messageReady=true;state.timeline.eventReady=true;
  const scope={run_id:'run',step_id:'step'},frames=[],reads=[];
  state.data={active_run_id:'run'};
  state.preview={session_id:'s',...scope,attempt_id:'try',preview:{message:{reasoning_content:'live'}}};
  const rpcState=Promise.withResolvers(),legacy=mode==='verified raw event';
  const controller=createEvents({state,rpc:{async call(method){
    reads.push(method);
    if(method==='session.events')return legacy?{events:[{type:'model.response',event_id:'r',seq:'1',payload:{...scope,purpose:'main'}}],next_seq:'1'}:eventPage;
    if(method==='session.transcript')return {messages:[{type:'model.response',event_id:'r',seq:'1',...legacy?{}:scope,message:{role:'assistant',reasoning_content:'saved'}}],next_seq:'1',has_more:false};
    if(method==='session.state')return rpcState.promise;
    throw Error(method);
  }},onChange:()=>frames.push([state.messages.has('r'),!!state.preview]),onError:error=>{throw error;}});
  const reconciliation=controller.reconcile();await setImmediate();
  assert.equal(reads[0],'session.state');assert.deepEqual(frames,[[true,false]]);
  rpcState.resolve({session:{id:'s'},active_run_id:'run'});await reconciliation;
  assert.ok(frames.every(([saved,live])=>saved&&!live));
});
