import test from 'node:test';
import assert from 'node:assert/strict';
import {webcrypto} from 'node:crypto';
import {setImmediate} from 'node:timers/promises';
import {createState,selectSession,approvalScope,approvalChecks,TRANSCRIPT_WINDOW} from '../../static/state.mjs';
import {createEvents,applyQuestionList} from '../../static/events.mjs';
import {createActions} from '../../static/actions.mjs';
import {Node,doc} from './fake-dom.mjs';
function fixture(questionList=null,overrides={}){
  const state=createState();state.authenticated=true;selectSession(state,{id:'a'});state.capabilities=new Set();
  const timeouts=new Map(),intervals=new Map();let id=0;
  const clock={setTimeout(fn,ms){timeouts.set(++id,{fn,ms});return id;},clearTimeout(id){timeouts.delete(id);},setInterval(fn,ms){intervals.set(++id,{fn,ms});return id;},clearInterval(id){intervals.delete(id);}};
  const sockets=[];class WS{constructor(url){this.url=url;sockets.push(this);}close(){this.onclose?.();}}
  const calls=[],errors=[];let sequence=0;
  const rpc={async call(method,params){calls.push({method,params});if(method==='session.events')return {events:sequence>Number(params.after_seq)?[{event_id:'e'+sequence,seq:String(sequence),type:'audit.note',payload:{}}]:[],next_seq:String(Math.max(sequence,Number(params.after_seq)))};
    if(method==='session.transcript')return {messages:[],next_seq:params.after_seq,has_more:false};
    if(method==='session.state')return {session:{id:params.session_id},active_run_id:'r',metadata:{lifecycle:'active'},controls:{}};
    if(method==='approval.window')return {session_id:params.session_id,pending:null};
    if(method==='question.list')return questionList?questionList():{questions:[{id:'q-stable',status:'pending',request:{question:'reconnect',kind:'text'}}]};
    if(method==='question.answer')return {accepted:true,effective:true,question:{id:'q-stable',status:'answered'}};
    throw new Error('Unexpected RPC '+method);
  }};
  const teamEvents=[],connection=[];
  const controller=createEvents({state,rpc,clock,random:()=>1,WebSocketClass:WS,location:{protocol:'http:',host:'localhost:8787'},onChange(){},onError:e=>errors.push(e),onConnection:value=>connection.push(value),onTeamActivity:p=>teamEvents.push(p),...overrides});
  async function flush(ms=30){const entries=[...timeouts].filter(([,v])=>v.ms===ms);for(const [key,value]of entries){timeouts.delete(key);await value.fn();}}
  return {state,rpc,controller,sockets,calls,errors,teamEvents,connection,timeouts,intervals,flush,setSeq:n=>{sequence=n;}};
}
test('stable WebSocket still performs periodic state transcript event reconciliation',async()=>{
  const f=fixture();f.controller.start();f.sockets[0].onopen();await f.flush();assert.equal(f.sockets.length,1);
  const timer=[...f.intervals.values()][0];assert.equal(timer.ms,5000);const before=f.calls.length;f.setSeq(1);await timer.fn();
  assert.ok(f.calls.length>=before+3);assert.equal(f.state.events.size,1);assert.equal(f.state.eventCursor,'1');assert.deepEqual(f.errors,[]);f.controller.stop();assert.equal(f.intervals.size,0);
});
test('slow plan reads never block state or approvals; only scoped hints request a trailing durable read',async()=>{
  const changes=[];let release;const held=new Promise(done=>{release=done;});
  const f=fixture(null,{reconcilePlan:({changed})=>{changes.push(changed);return held;}});
  f.state.capabilities.add('approval.window');f.controller.start();const ws=f.sockets[0];ws.onopen();await f.flush();
  const hint=(session_id,method='tasknode.updated')=>ws.onmessage({data:JSON.stringify({method,params:{session_id,event:{type:'tasknode.updated'},items:['untrusted']}})});
  hint('another');assert.equal(f.timeouts.size,0);hint('a');hint('a','session.event');assert.deepEqual(changes,[false]);assert.equal(f.timeouts.size,1);
  await f.flush();const timers=[...f.intervals.values()];assert.deepEqual(timers.map(t=>t.ms),[5000]);await timers[0].fn();
  assert.deepEqual(changes,[false,true,false]);
  for(const method of ['session.state','approval.window'])assert.equal(f.calls.filter(call=>call.method===method).length,2,'only startup and polling refresh the approval state');
  assert.deepEqual(f.errors,[]);release();f.controller.stop();assert.equal(f.intervals.size,0);
});
test('a live tool batch reads durable messages without polling unrelated panels',async t=>{
  const panels=[];
  const f=fixture(()=>({questions:[]}),{
    reconcileWorkspace:()=>{panels.push('workspace');},reconcileHistory:()=>{panels.push('history');},
    reconcileJobs:()=>{panels.push('jobs');},reconcilePlan:()=>{panels.push('plan');},
  });
  f.state.capabilities=new Set([TRANSCRIPT_WINDOW,'approval.window','question.list']);
  f.state.timeline.messageReady=f.state.timeline.eventReady=true;
  f.controller.start();t.after(()=>f.controller.stop());const ws=f.sockets[0];ws.onopen();await f.flush();
  const notify=(type,seq,payload={})=>ws.onmessage({data:JSON.stringify({method:'session.event',params:{session_id:'a',event:{type,seq,payload}}})});
  f.calls.length=panels.length=0;
  notify('request.snapshot','1',{purpose:'main'});notify('budget.admitted','2');notify('model.request.started','3');
  await f.flush();assert.deepEqual(f.calls,[]);
  f.setSeq(4);notify('model.response','4',{purpose:'main'});notify('budget.settled','5');
  await f.flush();
  assert.deepEqual(f.calls.map(c=>c.method),['session.transcript','session.state','session.events']);
  assert.equal(f.state.eventCursor,'4');
  f.calls.length=0;
  notify('tool.intent','6');notify('tool.started','7');await f.flush();assert.deepEqual(f.calls,[]);
  notify('tool.result','8');await f.flush();await setImmediate();
  assert.deepEqual(f.calls.map(c=>c.method),['session.transcript']);
  assert.equal(f.state.eventCursor,'4','a notification is not a cursor');
  assert.deepEqual(panels,[]);
  ws.onmessage({data:JSON.stringify({method:'job.finished',params:{session_id:'a'}})});
  await f.flush();assert.deepEqual(panels,['jobs']);
  f.calls.length=panels.length=0;
  notify('model.response','9',{purpose:'main'});notify('approval.requested','10');notify('tasknode.updated','11');
  await f.flush();
  assert.deepEqual(panels,['plan','workspace','history','jobs']);
  for(const method of ['question.list','approval.window'])assert.ok(f.calls.some(c=>c.method===method));
  assert.deepEqual(f.errors,[]);
});
test('a failed tool card render does not lose the next in-flight notification',async t=>{
  let paints=0;
  const f=fixture(null,{onChange(){if(++paints===1)throw Error('paint failed');}});
  f.state.capabilities.add(TRANSCRIPT_WINDOW);
  f.state.timeline.messageReady=true;
  f.rpc.call=async(method,{after_seq})=>{
    assert.equal(method,'session.transcript');
    const seq=String(Number(after_seq)+1);
    return {messages:[{seq,event_id:'t'+seq,type:'tool.result'}],next_seq:seq};
  };
  f.controller.start();t.after(()=>f.controller.stop());
  for(const seq of ['1','2'])f.sockets[0].onmessage({data:JSON.stringify({
    method:'session.event',params:{session_id:'a',event:{type:'tool.result',seq}},
  })});
  await setImmediate();
  assert.deepEqual(f.errors.map(e=>e.message),['paint failed']);
  assert.equal(paints,2);assert.equal(f.state.transcriptCursor,'2');
});
test('legacy tool notifications still refresh the transcript without a window capability',async t=>{
  const f=fixture();f.controller.start();t.after(()=>f.controller.stop());const ws=f.sockets[0];ws.onopen();await f.flush();
  f.calls.length=0;
  ws.onmessage({data:JSON.stringify({method:'session.event',params:{session_id:'a',event:{type:'tool.result',seq:'1'}}})});
  await f.flush();
  assert.ok(f.calls.some(c=>c.method==='session.transcript'));
  assert.deepEqual(f.errors,[]);
});
test('state and pending summaries keep refreshing while the first history page is pending',async t=>{
  const f=fixture(),history=Promise.withResolvers(),reads=[];let live=true;
  const original=f.rpc.call;f.rpc.call=(method,args)=>{
    reads.push(method);
    if(method==='session.transcript')return history.promise;
    if(method==='session.state')return {session:{id:'a'},metadata:{lifecycle:'active'},controls:{user_stopped:!live},
      active_run_id:live?'run':null,pending_approval_id:live?'p':null};
    if(method==='approval.window')return {session_id:'a',pending:live?{id:'p',status:'pending'}:null};
    return original(method,args);
  };
  f.state.capabilities.add('approval.window');
  t.after(()=>{history.resolve({messages:[],next_seq:'0'});f.controller.stop();});
  f.controller.start();f.sockets[0].onopen();const first=f.flush();await setImmediate();
  assert.equal(f.state.timeline.messageReady,false);assert.equal(f.state.data?.active_run_id,'run');
  assert.deepEqual(f.state.approvals,[{id:'p',status:'pending'}]);
  live=false;await f.controller.reconcile();
  assert.equal(f.state.data.controls.user_stopped,true);assert.equal(f.state.data.active_run_id,null);
  assert.deepEqual(f.state.approvals,[]);assert.equal(f.state.timeline.messageReady,false);
  assert.equal(reads.filter(method=>method==='session.transcript').length,1);
  history.resolve({messages:[],next_seq:'0'});await first;assert.deepEqual(f.errors,[]);
});

test('state read errors preserve the last snapshot; reconnect fences an old read before accepting a new one',async t=>{
  const f=fixture();t.after(()=>f.controller.stop());const original=f.rpc.call;let reply,args=[];
  const latest={session:{id:'a',title:'Confirmed title'},active_run_id:'run',controls:{}};
  reply=()=>latest;f.rpc.call=(method,params,_timeout,signal)=>{
    if(method!=='session.state')return original(method,params);args.push({params,signal});return reply();
  };
  f.controller.start();f.sockets[0].onopen();await f.flush();assert.equal(f.state.sessionStateStale,false);
  reply=()=>{throw Object.assign(Error('temporary timeout'),{code:'timeout'});};await f.controller.reconcile();
  assert.equal(f.state.data,latest);assert.equal(f.state.session.title,'Confirmed title');
  assert.equal(f.state.sessionStateStale,true);assert.deepEqual(f.errors,[],'transient state reads do not use the action error banner');
  const old=Promise.withResolvers();reply=()=>old.promise;const oldRequest=f.controller.reconcile();
  f.sockets[0].onclose({code:1006});assert.equal(f.state.data,latest);assert.equal(f.state.sessionStateStale,true);
  assert.equal(args.at(-1).signal.aborted,false,'a socket loss keeps the confirmed state and its in-flight read');
  await f.flush(500);assert.equal(f.sockets.length,2);
  f.sockets[1].onopen();
  assert.equal(args.at(-1).signal.aborted,true,'a new physical generation fences reads from the previous socket');
  const current={...latest,active_run_id:null,controls:{user_stopped:true}};
  reply=()=>current;await f.flush();assert.equal(f.state.data,current);assert.equal(f.state.sessionStateStale,false);
  old.resolve({session:{id:'a',title:'Late snapshot'},runs:[{status:'failed'}]});await oldRequest;
  assert.equal(f.state.data,current);assert.equal(f.state.session.title,'Confirmed title');assert.deepEqual(f.errors,[]);
});

test('lossy notification does not advance durable cursor and a gap triggers reconciliation',async()=>{
  const f=fixture();f.controller.start();f.sockets[0].onopen();await f.flush();f.setSeq(9);
  f.sockets[0].onmessage({data:JSON.stringify({method:'session.event',params:{session_id:'a',event:{seq:'9'}}})});
  assert.equal(f.state.eventCursor,'0');assert.equal(f.state.events.size,0);await f.flush();assert.equal(f.state.eventCursor,'9');f.controller.stop();
});
test('an explicit event gap reconciles the current scope without reconnecting or advancing its cursor',async t=>{
  let workspaceReads=0;const f=fixture(null,{reconcileWorkspace:async()=>{workspaceReads++;}});t.after(()=>f.controller.stop());
  f.state.workbench=true;f.state.workspaceId='workspace-a';
  f.controller.start();const socket=f.sockets[0];socket.onopen();await f.flush();
  const epoch=f.state.connectionEpoch;
  f.calls.length=0;f.setSeq(9);
  const gap={data:JSON.stringify({jsonrpc:'2.0',method:'events.lagged',params:{skipped:2}})};
  socket.onmessage(gap);socket.onmessage(gap);
  assert.equal(f.state.eventCursor,'0');assert.deepEqual(f.calls,[]);assert.equal(f.timeouts.size,1);
  await f.flush();
  assert.deepEqual(f.calls.filter(call=>call.method==='session.events').map(call=>call.params),[{session_id:'a',after_seq:'0',limit:100}]);
  assert.ok(f.calls.some(call=>call.method==='session.state'));
  assert.ok(f.calls.some(call=>call.method==='session.transcript'));
  assert.equal(workspaceReads,2);assert.equal(f.state.eventCursor,'9');assert.ok(f.state.events.has('e9'));
  assert.equal(f.state.workspaceId,'workspace-a');assert.equal(f.state.connectionEpoch,epoch);assert.equal(f.sockets.length,1);
  assert.deepEqual(f.connection,['连接中','已连接']);assert.deepEqual(f.errors,[]);
});
test('lightweight session hints refresh the selected read window without reconnecting',async t=>{
  const f=fixture();t.after(()=>f.controller.stop());f.state.capabilities.add('session.state.window');
  f.controller.start();const socket=f.sockets[0];socket.onopen();await f.flush();
  const epoch=f.state.connectionEpoch;
  f.calls.length=0;f.setSeq(1);
  const hint=session_id=>socket.onmessage({data:JSON.stringify({method:'session.state',params:{session_id}})});
  hint('another');await f.flush();assert.deepEqual(f.calls,[]);
  hint('a');assert.equal(f.state.eventCursor,'0');await f.flush();
  assert.deepEqual(f.calls.filter(call=>call.method==='session.state').map(call=>call.params),[{session_id:'a',window:true}]);
  assert.equal(f.state.eventCursor,'1');assert.equal(f.state.connectionEpoch,epoch);assert.equal(f.sockets.length,1);
  assert.deepEqual(f.errors,[]);
});
test('a quick reconnect keeps the preview and performs a fresh durable reconciliation',async()=>{
  const f=fixture();f.controller.start();f.sockets[0].onopen();await f.flush();
  const preview={run_id:'r',step_id:'s',attempt_id:'a'};f.state.preview=preview;
  const generation=f.state.connectionEpoch;
  f.sockets[0].onerror();assert.equal(f.connection.at(-1),'已连接','a transient socket error must not flash a new banner');
  f.sockets[0].onclose({code:1005,reason:'not shown'});
  assert.equal(f.state.preview,preview,'a quick reconnect does not discard the live preview');
  assert.equal(f.state.connectionEpoch,generation,'a quick reconnect keeps the last confirmed connection generation');
  assert.equal(f.connection.at(-1),'已连接','a 1005 close inside the reconnect window stays out of the status bar');
  f.sockets[0].onclose();assert.equal(f.state.connectionEpoch,generation);
  f.setSeq(2);await f.flush();assert.equal(f.state.eventCursor,'2');assert.equal(f.sockets.length,1);
  await f.flush(500);assert.equal(f.sockets.length,2);
  f.setSeq(3);f.sockets[1].onopen();await f.flush();assert.equal(f.state.eventCursor,'3');assert.equal(f.connection.at(-1),'已连接');
  assert.equal(f.state.connectionEpoch,generation+1,'the resumed socket owns a new physical generation');
  assert.equal(f.state.preview,preview,'the new generation reconciles before replacing the preview');
  assert.ok(f.connection.every(value=>!value.includes('1005')),'the numeric close code never reaches the operator');
  f.controller.stop();
});
test('a persistent disconnect reports once without clearing the last confirmed state',async()=>{
  const f=fixture();f.controller.start();f.sockets[0].onopen();await f.flush();
  const preview={run_id:'r',step_id:'s',attempt_id:'a'};f.state.preview=preview;
  const generation=f.state.connectionEpoch;
  f.sockets[0].onclose({code:1005});
  assert.equal(f.connection.at(-1),'已连接');
  assert.equal(f.state.connectionEpoch,generation);
  await f.flush(3000);
  assert.equal(f.state.preview,preview,'a transport loss keeps the last confirmed state while HTTP polling continues');
  assert.equal(f.state.connectionEpoch,generation);
  assert.match(f.connection.at(-1),/连接中断.*重连/);
  assert.doesNotMatch(f.connection.at(-1),/1005|代码/);
  await f.flush(500);assert.equal(f.sockets.length,2);
  f.sockets[1].onclose({code:1005});
  await f.flush(1000);
  assert.equal(f.connection.filter(value=>value.includes('连接中断')).length,1,'a failing reconnect does not repaint the same warning');
  // A deliberate manual reconnect announces connecting even after loss notice.
  f.controller.reconnect();
  assert.equal(f.connection.at(-1),'连接中');
  f.controller.stop();
});
test('team.activity is forwarded only for the current session and never starts RPC or another interval',async()=>{
  const f=fixture();f.controller.start();f.sockets[0].onopen();await f.flush();
  const before=f.calls.length, intervals=f.intervals.size;
  f.sockets[0].onmessage({data:JSON.stringify({method:'team.activity',params:{session_id:'a',kind:'completion',status:'stopped'}})});
  assert.deepEqual(f.teamEvents,[{session_id:'a',kind:'completion',status:'stopped'}]);
  assert.equal(f.calls.length,before);
  assert.equal(f.intervals.size,intervals);
  f.sockets[0].onmessage({data:JSON.stringify({method:'team.activity',params:{session_id:'b',kind:'completion',status:'stopped'}})});
  assert.equal(f.teamEvents.length,1);
  f.controller.stop();
});
test('other-session notifications and replaced sockets cannot alter current preview',async()=>{
  const f=fixture();f.controller.start();f.sockets[0].onopen();await f.flush();const old=f.sockets[0];f.controller.reconnect();
  const params={session_id:'a',run_id:'r',step_id:'s',attempt_id:'new',preview:{message:{content:'ignore'}}};old.onmessage({data:JSON.stringify({method:'model.preview',params})});assert.equal(f.state.preview,null);
  f.sockets[1].onmessage({data:JSON.stringify({method:'model.preview',params:{...params,session_id:'b'}})});assert.equal(f.state.preview,null);f.controller.stop();
});

test('question list mutation drops stale snapshots and preserves terminal or empty fallback truth',()=>{
  const f=fixture(),state=f.state;state.data={session:{id:'a'},pending_question_id:null,pending_question:null};
  state.questions=[{id:'q',status:'answered'}];state.questionMutation=2;
  assert.equal(applyQuestionList(state,[{id:'q',status:'pending'}],1),false);
  assert.equal(state.questions[0].status,'answered');assert.equal(state.data.pending_question_id,null);
  assert.equal(applyQuestionList(state,[{id:'q',status:'pending'}],2),true);
  assert.equal(state.data.pending_question_id,'q');assert.equal(state.data.pending_question.status,'pending');
  state.data.session.pending_question_id='q';state.questionMutation=3;
  assert.equal(applyQuestionList(state,[{id:'q',status:'answered'}],3),true);
  assert.equal(state.data.pending_question_id,null);assert.equal(state.data.pending_question,null);
  assert.equal(state.data.session.pending_question_id,null);
  state.data.pending_question_id='q';state.data.pending_question={id:'q',status:'pending'};
  assert.equal(applyQuestionList(state,[],3),true);
  assert.deepEqual(state.questions,[]);assert.equal(state.data.pending_question_id,'q');
});

test('question list reconciles by stable id after websocket reconnect',async()=>{
  const f=fixture();f.state.capabilities=new Set(['question.list']);f.controller.start();f.sockets[0].onopen();await f.flush();
  assert.equal(f.state.questions[0].id,'q-stable');
  assert.equal(f.state.data.pending_question_id,'q-stable');
  assert.equal(f.state.data.pending_question.status,'pending');
  f.sockets[0].onclose();await f.flush(500);f.sockets[1].onopen();await f.flush();
  assert.equal(f.state.questions[0].id,'q-stable');
  assert.ok(f.calls.filter(call=>call.method==='question.list').length>=2);
  assert.ok(f.calls.every(call=>call.method!=='question.list'||call.params.limit===50));
  assert.deepEqual(f.errors,[]);f.controller.stop();
});

test('in-flight list cannot overwrite a real accepted answer or skip its mutation',async()=>{
  let release;
  const f=fixture(()=>new Promise(resolve=>{release=resolve;}));
  f.state.info={model_runtime:{configured:true,ready:true,storage_poisoned:false}};
  f.state.capabilities=new Set(['question.list','question.answer']);
  const nodes=new Map();
  const fakeDocument={...doc,getElementById:id=>{if(!nodes.has(id))nodes.set(id,new Node('div'));return nodes.get(id);}};
  const documentDescriptor=Object.getOwnPropertyDescriptor(globalThis,'document');
  if(documentDescriptor&&documentDescriptor.configurable===false&&globalThis.document){
    for(const key of ['createElement','createTextNode','getElementById'])globalThis.document[key]=fakeDocument[key];
  }else globalThis.document=fakeDocument;
  Object.defineProperty(globalThis,'crypto',{value:webcrypto,configurable:true});
  const actions=createActions({state:f.state,rpc:f.rpc,render(){},refresh(){},loadSessions(){},onError:e=>f.errors.push(e)});
  f.controller.start();f.sockets[0].onopen();
  const reconciling=f.flush();
  while(!f.calls.some(call=>call.method==='question.list'))await new Promise(resolve=>setTimeout(resolve,0));
  f.state.data.pending_question_id='q-stable';
  f.state.data.pending_question={id:'q-stable',status:'pending'};
  await actions.answerQuestion('q-stable',{text:'accepted',option_ids:[]});
  assert.equal(f.state.questionMutation,1);
  assert.equal(f.state.questions[0].status,'answered');
  assert.equal(f.state.data.pending_question_id,null);
  release({questions:[{id:'q-stable',status:'pending',request:{question:'stale',kind:'text'}}]});
  await reconciling;
  assert.equal(f.state.questions[0].status,'answered');
  assert.equal(f.state.data.pending_question_id,null);
  assert.equal(f.state.questionMutation,1);
  assert.deepEqual(f.errors,[]);f.controller.stop();
});


test('history state notifications cover unselected sources while old sockets and logged-out clients are ignored',async()=>{
  const seen=[];const f=fixture(null,{onHistoryState:p=>seen.push(p)});
  f.state.session=null;f.controller.start();f.sockets[0].onopen();await f.flush();
  const p={session:{id:'source'},metadata:{lifecycle:'deleted',revision:3}},frame={data:JSON.stringify({method:'session.state',params:p})};
  f.sockets[0].onmessage(frame);assert.deepEqual(seen,[p]);
  const old=f.sockets[0];f.controller.reconnect();old.onmessage(frame);assert.equal(seen.length,1);
  f.sockets[1].onmessage(frame);assert.equal(seen.length,2);
  f.state.authenticated=false;f.sockets[1].onmessage(frame);assert.equal(seen.length,2);f.controller.stop();
});
test('history reconciliation runs without a selected session and stops after logout',async()=>{
  let checks=0;const f=fixture(null,{reconcileHistory:async()=>{checks++;}});
  f.state.session=null;f.controller.start();f.sockets[0].onopen();await f.flush();assert.equal(checks,1);
  await [...f.intervals.values()][0].fn();assert.equal(checks,2);assert.equal(f.calls.length,0);
  f.state.authenticated=false;await [...f.intervals.values()][0].fn();assert.equal(checks,2);f.controller.stop();
});

test('failed notification connection attempts do not repeatedly invalidate active HTTP views',async()=>{
  const f=fixture();
  f.controller.start();
  assert.equal(f.state.connectionEpoch,0);
  f.sockets[0].onclose();
  assert.equal(f.state.connectionEpoch,0);
  await f.flush(500);
  f.controller.reconnect();
  assert.equal(f.state.connectionEpoch,0);
  f.sockets.at(-1).onopen();
  assert.equal(f.state.connectionEpoch,1);
  f.controller.reconnect();
  assert.equal(f.state.connectionEpoch,1,'a replacement socket is not a generation until it opens');
  f.sockets.at(-1).onopen();
  assert.equal(f.state.connectionEpoch,2);
  f.controller.stop();
});

 test('title notices invalidate caches; only matching durable state updates the selected title', async()=>{
  let refreshes=0;const stateTitles={a:'Untitled',b:'Named by user'};
  const f=fixture(null,{onTitleChange:()=>{refreshes++;}});
  const original=f.rpc.call;
  let release;
  f.rpc.call=async (method,params)=>{
    if(method!=='session.state')return original(method,params);
    if(release===true&&params.session_id==='a')await new Promise(resolve=>{release=resolve;});
    return {session:{id:params.session_id,title:stateTitles[params.session_id]},controls:{}};
  };
  selectSession(f.state,{id:'a',title:'Untitled'});
  f.controller.start();const socket=f.sockets[0];socket.onopen();await f.flush();
  const update=(session_id,title)=>socket.onmessage({data:JSON.stringify({method:'session.event',params:{session_id,event:{type:'session.title.updated',seq:'2',payload:{title}}}})});
  update('b','ignored');assert.equal(refreshes,1);assert.equal(f.state.session.title,'Untitled');
  update('a','not authoritative');assert.equal(f.state.session.title,'Untitled');
  stateTitles.a='<b>Durable title</b>';await f.flush();
  assert.equal(f.state.session.title,'<b>Durable title</b>');assert.equal(refreshes,2);
  release=true;update('a','ignored');const stale=f.flush();
  while(release===true)await new Promise(resolve=>setTimeout(resolve,0));
  selectSession(f.state,{id:'b',title:stateTitles.b});release();await stale;
  assert.equal(f.state.session.title,'Named by user');assert.equal(refreshes,2);
  f.controller.reconnect();update('a','old socket');assert.equal(refreshes,2);
  assert.deepEqual(f.errors,[]);f.controller.stop();
 });

test('negotiated approval polling reads pending and verifies lost acknowledgement without loading history',async()=>{
  let f;
  const approvalCalls=[];
  const rpc={async call(method,params){
    if(method!=='approval.window')return f.rpc.call(method,params);
    approvalCalls.push(params);
    if(params.approval_id)return {session_id:'a',approval:{id:params.approval_id,status:'approved'}};
    return {session_id:'a',pending:{id:'new',status:'pending'}};
  }};
  f=fixture(null,{rpc});f.state.capabilities=new Set(['approval.window','approval.list']);
  const check=new Map([['old',{id:'old',result:null}]]);
  f.state.approvalChecks.set(approvalScope(f.state),check);
  await f.controller.reconcile();
  assert.deepEqual(f.state.approvals,[{id:'new',status:'pending'}]);
  assert.equal(approvalChecks(f.state).get('old').result,'approved');
  assert.deepEqual(approvalCalls,[{session_id:'a'},{session_id:'a',approval_id:'old'}]);
  assert.ok(f.calls.every(x=>x.method!=='approval.list'));
  assert.deepEqual(f.errors,[]);
});

function summaryFixture(t,{pending='p',method='approval.window',lookup=false}={}){
  const questions=Promise.withResolvers(),approvals=Promise.withResolvers(),calls=[];
  const f=fixture(null,{rpc:{async call(name,args){
    calls.push([name,args]);
    if(name==='session.state')return {session:{id:args.session_id},metadata:{lifecycle:'active'},pending_approval_id:pending};
    if(name==='question.list')return questions.promise;
    if(name===method){
      if(args.approval_id)return {session_id:args.session_id,approval:{id:args.approval_id,status:'approved'}};
      return approvals.promise;
    }
    return f.rpc.call(name,args);
  }}});
  f.state.capabilities=new Set(['question.list',method]);
  if(lookup)f.state.approvalChecks.set(approvalScope(f.state),new Map([['old',{id:'old',result:null}]]));
  const questionResult={questions:[{id:'q',status:'pending'}]};
  const row={id:'p',status:'pending'};
  const approvalResult=method==='approval.window'?{session_id:'a',pending:row}:{approvals:[row]};
  const finishQuestions=()=>questions.resolve(questionResult),finishApprovals=()=>approvals.resolve(approvalResult);
  t.after(()=>{finishQuestions();finishApprovals();f.controller.stop();});
  return {...f,calls,questions,approvals,finishQuestions,finishApprovals,row,questionResult};
}

for(const first of ['approval','question'])test('pending approval and question publish independently: '+first+' first',async t=>{
  const f=summaryFixture(t,{lookup:true});
  const round=f.controller.reconcile();await setImmediate();
  const expected=['session.state','question.list','approval.window'];
  const observations=()=>f.calls.map(([name])=>name).filter(name=>name!=='session.events'&&name!=='session.transcript');
  assert.deepEqual(observations(),expected);assert.equal(f.calls.length,expected.length+2);
  if(first==='approval'){
    f.finishApprovals();await setImmediate();
    assert.deepEqual(f.state.approvals,[f.row]);assert.deepEqual(f.state.questions,[]);
  }else{
    f.finishQuestions();await setImmediate();
    assert.deepEqual(f.state.questions,f.questionResult.questions);assert.deepEqual(f.state.approvals,[]);
  }
  assert.deepEqual(observations(),expected,'exact recovery waits for both summaries');
  f.finishQuestions();f.finishApprovals();await round;
  assert.deepEqual(observations(),[...expected,'approval.window']);assert.equal(f.calls.length,expected.length+3);
  assert.deepEqual(f.calls.at(-1)[1],{session_id:'a',approval_id:'old'});
  assert.equal(approvalChecks(f.state).get('old').result,'approved');
  assert.deepEqual(f.state.approvals,[f.row]);assert.deepEqual(f.state.questions,f.questionResult.questions);
  assert.deepEqual(f.errors,[]);
});

for(const first of ['approval','question'])test('a failed '+first+' summary does not swallow its valid sibling',async t=>{
  const f=summaryFixture(t),round=f.controller.reconcile();await setImmediate();
  const error=new Error('ordinary read failure');
  if(first==='approval')f.approvals.reject(error);else f.questions.reject(error);
  await setImmediate();
  if(first==='approval')f.finishQuestions();else f.finishApprovals();
  await round;
  assert.deepEqual(f.errors,[error]);
  assert.deepEqual(f.state.approvals,first==='approval'?[]:[f.row]);
  assert.deepEqual(f.state.questions,first==='question'?[]:f.questionResult.questions);
});

for(const first of ['approval','question'])test('a 401 in '+first+' blocks late sibling and exact recovery',async t=>{
  const f=summaryFixture(t,{lookup:true});f.controller.start();
  const round=f.controller.reconcile();await setImmediate();
  await f.controller.reconcile(); // Queue a trailing round before learning of the 401.
  const error=Object.assign(new Error('expired'),{status:401});
  if(first==='approval')f.approvals.reject(error);else f.questions.reject(error);
  await setImmediate();
  // This fixture's error callback records 401 without logging out. The round
  // itself must fence late publication even before its caller handles logout.
  if(first==='approval')f.finishQuestions();else f.finishApprovals();
  await round;
  assert.deepEqual(f.errors,[error]);assert.deepEqual(f.state.questions,[]);assert.deepEqual(f.state.approvals,[]);
  assert.equal(f.calls.filter(([m])=>m==='approval.window').length,1);
  assert.equal(f.timeouts.size,0,'no trailing round after 401');
});

for(const change of ['selection','connection','mutation','response identity'])test('scoped summary fences: '+change,async t=>{
  const f=summaryFixture(t);f.controller.start();f.sockets[0].onopen();
  const round=f.controller.reconcile();await setImmediate();
  if(change==='selection'){selectSession(f.state,{id:'b'});selectSession(f.state,{id:'a'});}
  if(change==='connection'){f.controller.reconnect();f.sockets.at(-1).onopen();}
  if(change==='mutation'){f.state.approvalMutation++;f.state.questionMutation++;}
  if(change==='response identity')f.approvals.resolve({session_id:'other',pending:f.row});else f.finishApprovals();
  f.finishQuestions();await round;
  assert.deepEqual(f.state.approvals,[]);
  assert.deepEqual(f.state.questions,change==='response identity'?f.questionResult.questions:[]);
  assert.equal(f.calls.filter(([m])=>m==='approval.window').length,1);
  assert.equal(f.errors.length,change==='response identity'?1:0);
});

for(const [label,options] of [['no pending',{pending:null}],['legacy',{method:'approval.list'}]])test(label+' keeps serial observation and the original RPC count',async t=>{
  const f=summaryFixture(t,options),round=f.controller.reconcile();await setImmediate();
  assert.deepEqual(f.calls.map(([m])=>m).filter(m=>m!=='session.events'&&m!=='session.transcript'),['session.state','question.list']);
  assert.equal(f.calls.length,4);
  f.finishQuestions();await setImmediate();
  assert.equal(f.calls.length,5);
  assert.equal(f.calls.at(-1)[0],options.method??'approval.window');
  f.finishApprovals();await round;
  assert.deepEqual(f.state.approvals,[f.row]);assert.deepEqual(f.state.questions,f.questionResult.questions);
});

test('only current socket and session durable board notifications invalidate the board',async()=>{
  let count=0;const f=fixture(null,{onBlackboardChanged:()=>{count++;}});f.controller.start();
  const ws=f.sockets[0];ws.onopen();const send=(session_id,method,type)=>ws.onmessage({data:JSON.stringify({method,params:{session_id,event:{type}}})});
  send('other','session.event','blackboard.updated');send('a','blackboard.updated','blackboard.updated');send('a','session.event','other');assert.equal(count,0);
  send('a','session.event','blackboard.updated');await f.flush();await [...f.intervals.values()][0].fn();assert.equal(count,1);
  f.controller.reconnect();send('a','session.event','blackboard.updated');assert.equal(count,1);f.controller.stop();
});

test('stopping with a queued reconcile clears the debounce gate for a later start',async t=>{
  const f=fixture();t.after(()=>f.controller.stop());
  f.controller.start();f.sockets[0].onopen();
  f.setSeq(1);
  f.sockets[0].onmessage({data:JSON.stringify({method:'session.event',params:{session_id:'a',event:{seq:'1'}}})});
  assert.equal(f.timeouts.size,1);
  f.controller.stop();
  assert.equal(f.timeouts.size,0);
  f.calls.length=0;
  f.controller.start();f.sockets.at(-1).onopen();
  assert.equal(f.timeouts.size,1,'a new start schedules reconciliation instead of hitting a stale debounce id');
  await f.flush();
  assert.ok(f.calls.some(call=>call.method==='session.events'));
  assert.deepEqual(f.errors,[]);
});
test('a 401 clears the pending debounce gate so the next scheduled reconcile is not dropped',async t=>{
  const f=fixture();t.after(()=>f.controller.stop());
  const original=f.rpc.call;
  let failState;
  f.rpc.call=(method,params)=>{
    if(method==='session.state')return new Promise((_,reject)=>{failState=reject;});
    return original(method,params);
  };
  f.controller.start();f.sockets[0].onopen();
  const pending=[...f.timeouts.entries()].find(([,value])=>value.ms===30);
  assert.ok(pending);
  f.timeouts.delete(pending[0]);
  const round=pending[1].fn();
  await setImmediate();
  f.sockets[0].onmessage({data:JSON.stringify({method:'session.event',params:{session_id:'a',event:{seq:'1'}}})});
  assert.equal(f.timeouts.size,1,'the notification queued a trailing reconcile while the state read was pending');
  failState(Object.assign(new Error('expired'),{status:401}));
  await round;
  assert.equal(f.timeouts.size,0,'401 cancels the queued reconcile');
  f.controller.schedule();
  assert.equal(f.timeouts.size,1,'the debounce gate was cleared rather than left pointing at a cancelled timer');
});
