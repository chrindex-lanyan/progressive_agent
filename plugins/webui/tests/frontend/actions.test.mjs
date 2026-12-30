import test from 'node:test';
import assert from 'node:assert/strict';
import {webcrypto} from 'node:crypto';
import {readFileSync} from 'node:fs';
import {createState,selectSession,approvalChecks,currentModelSelection} from '../../static/state.mjs';
import {createActions,confirmLogout,RESUME_STATUS_CLEAR_MS} from '../../static/actions.mjs';
import {status,STATUS_AUTO_CLEAR_MS} from '../../static/views/dom.mjs';
import {applyApprovalList,createEvents} from '../../static/events.mjs';
import {Node,doc} from './fake-dom.mjs';
const ACK_ID='37c2c51d-17df-420f-a25a-1abfa332dbcb';
function ackImage(source){
  return {source:{...source},asset:{sha256:'a'.repeat(64),bytes:128},media_type:'image/png',width:1,height:2};
}
function uploadAck(params){
  return {session_id:params.session_id,queued:true,input:{
    id:ACK_ID,session_id:params.session_id,operation_id:params.operation_id,
    content:params.text,images:params.images.map(ackImage),
  }};
}
function fixture(handler=async()=>({}),imageUploads=null,documentUploads=null,confirm,onRefresh,clock=globalThis){
  if(imageUploads)imageUploads={
    readyMetadata:sources=>sources.map(source=>{
      const image=ackImage(source);
      return {...source,...image.asset,media_type:image.media_type,width:image.width,height:image.height,locallyInitiated:true};
    }),
    ...imageUploads,
  };
  const nodes=new Map();const node=id=>{if(!nodes.has(id))nodes.set(id,Object.assign(new Node('div'),{value:'',disabled:false,hidden:false,checked:false}));return nodes.get(id);};
  const fakeDocument={...doc,getElementById:node};
  const documentDescriptor=Object.getOwnPropertyDescriptor(globalThis,'document');
  if(documentDescriptor&&documentDescriptor.configurable===false&&globalThis.document){
    // Browsers cannot replace the document; shadow only the methods used here.
    for(const key of ['createElement','createTextNode','getElementById'])globalThis.document[key]=fakeDocument[key];
  }else globalThis.document=fakeDocument;
  Object.defineProperty(globalThis,'crypto',{value:webcrypto,configurable:true});
  const state=createState();state.authenticated=true;selectSession(state,{id:'a'});
  state.info={model_runtime:{configured:true,ready:true,storage_poisoned:false}};
  state.data={session:{id:'a'},metadata:{lifecycle:'active'},controls:{}};
  state.capabilities=new Set(['session.submit','session.command','session.stop','session.resume','session.prompt.set','session.model.select','session.archive','session.restore','session.delete','approval.decide','tool.verification.submit']);
  const calls=[],errors=[],refreshes=[];const rpc={async call(method,params){calls.push({method,params});return handler(method,params);}};
  const actions=createActions({state,rpc,render(){},refresh(){refreshes.push('reconcile');onRefresh?.();},loadSessions(){},onError:(error,target)=>{
    errors.push(error);if(target){node(target).textContent=error.message;node(target).className='status is-error';}
  },imageUploads,documentUploads,confirm,clock});
  return {state,node,calls,errors,refreshes,actions,rpc};
}
test('resume without resetting reports a preserved budget stop and keeps context retry success',async()=>{
  const budgets=[true,false];
  for(const exhausted of budgets){
    const f=fixture(async(method)=>method==='session.resume'
      ? {session:{id:'a'},controls:{user_stopped:false,budget_exhausted:exhausted}}:{});
    f.state.data.controls={user_stopped:true};
    f.node('reset-budget').checked=false;
    await f.actions.resume();
    assert.equal(f.calls.at(-1).method,'session.resume');
    assert.equal(f.calls.at(-1).params.reset_budget,false);
    if(exhausted){
      assert.equal(f.errors.length,1);
      assert.match(f.errors[0].message,/预算仍然耗尽/);
      assert.match(f.node('chat-status').textContent,/预算仍然耗尽/);
    }else{
      assert.equal(f.errors.length,0);
      assert.equal(f.node('chat-status').textContent,'恢复请求已记录');
    }
  }
});
test('/compact distinguishes queued and repeated commands from immediate completion',async()=>{
  let repeated=false;
  const f=fixture(async()=>({command:'/compact',queued:true,already_queued:repeated}));
  for(const label of ['已安排压缩','压缩已在队列中']){
    f.node('composer-input').value='/compact';
    await f.actions.send();
    assert.equal(f.calls.at(-1).method,'session.command');
    assert.ok(f.node('chat-status').textContent.startsWith(label));
    assert.match(f.node('chat-status').textContent,/当前步骤结束后处理/);
    repeated=true;
  }
});
test('/compact starts immediately when idle and deduplicates during the summary',async()=>{
  let repeated=false;
  const f=fixture(async()=>({command:'/compact',running:true,queued:false,already_queued:repeated}));
  for(const text of ['已开始压缩上下文','无需重复提交']){
    f.node('composer-input').value='/compact';
    await f.actions.send();
    assert.equal(f.calls.at(-1).method,'session.command');
    assert.ok(f.node('chat-status').textContent.includes(text));
    repeated=true;
  }
});
test('resume, stop and slash command banners auto-clear after 4s without wiping newer status or persistent notices',async()=>{
  const timers=[];
  const fakeClock={
    setTimeout(fn,ms){const t={fn,ms,cleared:false,unref(){}};timers.push(t);return t;},
    clearTimeout(t){if(t)t.cleared=true;},
  };
  const f=fixture(async()=>({session:{id:'a'},metadata:{lifecycle:'active'},controls:{user_stopped:false,budget_exhausted:false}}),null,null,undefined,undefined,fakeClock);
  f.state.data.controls={user_stopped:true};
  await f.actions.resume();
  assert.equal(f.node('chat-status').textContent,'恢复请求已记录');
  assert.equal(timers.length,1);
  assert.equal(timers[0].ms,RESUME_STATUS_CLEAR_MS);
  timers[0].fn();
  assert.equal(f.node('chat-status').textContent,'');

  // Stop uses Chinese copy and auto-clears after 4s.
  await f.actions.stop('immediate');
  assert.equal(f.node('chat-status').textContent,'已请求立即停止');
  assert.equal(timers.length,2);
  timers[1].fn();
  assert.equal(f.node('chat-status').textContent,'');

  // Slash command confirmation auto-clears, and a newer error cancels / overrides it.
  f.node('composer-input').value='/compact';
  await f.actions.send();
  assert.equal(f.node('chat-status').textContent,'命令已处理');
  assert.equal(timers.length,3);
  f.node('chat-status').textContent='新的错误提示';
  f.node('chat-status').className='status is-error';
  timers[2].fn();
  assert.equal(f.node('chat-status').textContent,'新的错误提示');

  // Normal message send never flashes "提交中…" into #chat-status, and clears a stale error while in flight.
  let seenDuringSend=null;
  const fSend=fixture(async()=>{seenDuringSend=fSend.node('chat-status').textContent;return {};},null,null,undefined,undefined,fakeClock);
  fSend.node('chat-status').textContent='旧的发送错误';
  fSend.node('chat-status').className='status is-error';
  fSend.node('composer-input').value='hello';
  await fSend.actions.send();
  assert.equal(seenDuringSend,'');
  assert.equal(fSend.node('chat-status').textContent,'');

  // Stopped-session queued guidance persists (autoClearMs: 0).
  const timersBeforeQueued=timers.length;
  fSend.state.data.controls={user_stopped:true};
  fSend.node('composer-input').value='queued while stopped';
  await fSend.actions.send();
  assert.match(fSend.node('chat-status').textContent,/消息已排队/);
  assert.equal(timers.length,timersBeforeQueued);
});
test('status helper auto-clears is-ok notices after 4s, respects opt-out and errors, and styles #chat-status by id',()=>{
  const timers=[];
  const fakeClock={
    setTimeout(fn,ms){const t={fn,ms,cleared:false,unref(){}};timers.push(t);return t;},
    clearTimeout(t){if(t)t.cleared=true;},
  };
  const f=fixture();
  status('model-status','模型已保存','is-ok',{clock:fakeClock});
  assert.equal(f.node('model-status').textContent,'模型已保存');
  assert.equal(timers.length,1);
  assert.equal(timers[0].ms,STATUS_AUTO_CLEAR_MS);
  timers[0].fn();
  assert.equal(f.node('model-status').textContent,'');
  assert.equal(f.node('model-status').className,'status ');

  // Opt-out with autoClearMs: 0 keeps actionable is-ok notices persistent.
  status('model-probe-status','探测完成','is-ok',{autoClearMs:0,clock:fakeClock});
  assert.equal(timers.length,1);
  assert.equal(f.node('model-probe-status').textContent,'探测完成');

  // An error cancels any pending is-ok timer and stays persistent.
  status('model-status','保存成功','is-ok',{clock:fakeClock});
  assert.equal(timers.length,2);
  status('model-status','保存失败','is-error',{clock:fakeClock});
  assert.equal(timers[1].cleared,true);
  timers[1].fn();
  assert.equal(f.node('model-status').textContent,'保存失败');
  assert.equal(f.node('model-status').className,'status is-error');

  // CSS targets #chat-status directly so replacing className never drops horizontal padding.
  const css=readFileSync(new URL('../../static/styles.css',import.meta.url),'utf8');
  assert.match(css,/#chat-status,\.chat-status\{margin:0!important;padding:/);
});

test('actual send action keeps unknown slash draft and never submits it as model input',async()=>{
  const f=fixture(async()=>{throw new Error('unknown command');});f.node('composer-input').value='  /unknown preserve  ';
  await f.actions.send();assert.equal(f.calls.length,1);assert.equal(f.calls[0].method,'session.command');assert.equal(f.node('composer-input').value,'  /unknown preserve  ');assert.equal(f.errors.length,1);
});
test('actual send action preserves raw message and clears only accepted unchanged draft',async()=>{
  const f=fixture();f.node('composer-input').value='  raw\n    input  ';await f.actions.send();
  assert.equal(f.calls[0].params.text,'  raw\n    input  ');assert.ok(f.calls[0].params.operation_id);assert.equal(f.node('composer-input').value,'');
  assert.equal(f.node('composer-input').focused,true,'submit returns focus to the composer');
});

test('image submit preserves original paths and reuses operation after ambiguous failure',async()=>{
  let attempts=0;const f=fixture(async()=>{if(++attempts===1)throw Error('connection lost');return {};});
  f.state.capabilities.add('session.input.images');f.state.info.image_input_limits={version:1,source:'workspace_path',formats:['image/png','image/jpeg']};
  f.node('composer-input').value='describe';f.node('composer-images').value='images/a.png\nimages/b.jpg';
  await f.actions.send();assert.equal(f.node('composer-images').value,'images/a.png\nimages/b.jpg');
  await f.actions.send();assert.equal(f.calls.length,2);assert.deepEqual(f.calls[0].params,f.calls[1].params);
  assert.deepEqual(f.calls[0].params.images,[{path:'images/a.png'},{path:'images/b.jpg'}]);
  assert.equal(f.node('composer-images').value,'');assert.equal(f.state.pendingSubmissions.size,0);
});
test('pasted text cannot trigger a slash action, and a failed send retries the same full message',async()=>{
  let attempt=0;
  const f=fixture(async()=>{if(!attempt++)throw Error('timeout');return {};});
  const text='/stop\n'+'内容'.repeat(1500);
  f.state.pasteDrafts.set('a',[{number:1,text}]);
  f.node('composer-input').value='/compact';await f.actions.send();
  assert.match(f.errors.at(-1).message,/文本附件/);assert.equal(f.calls.length,0);
  f.node('composer-input').value='字'.repeat(43000);await f.actions.send();
  assert.match(f.errors.at(-1).message,/128 KiB/);assert.equal(f.calls.length,0);
  f.node('composer-input').value='';await f.actions.send();
  assert.equal(f.calls[0].method,'session.submit');
  assert.equal(f.calls[0].params.text,'【粘贴文本 1.txt】\n'+text);
  assert.equal(f.state.pasteDrafts.get('a')[0].text,text);
  await f.actions.send();assert.deepEqual(f.calls[0].params,f.calls[1].params);
  assert.equal(f.state.pasteDrafts.size,0);
});

function pendingSubmitFixture(uploads=null){
  const replies=[];
  const f=fixture(()=>new Promise((resolve,reject)=>replies.push({resolve,reject})),uploads);
  return {...f,replies};
}

test('a receipt clears the submitted paste but leaves subsequent pastes and edits in place',async()=>{
  const f=pendingSubmitFixture();
  const original={number:1,text:'x'.repeat(3000)},next={number:2,text:original.text};
  f.state.pasteDrafts.set('a',[original]);f.node('composer-input').value='解释';
  const sending=f.actions.send();
  f.state.pasteDrafts.set('a',[original,next]);f.node('composer-input').value='新草稿';
  f.replies[0].resolve({});await sending;
  assert.equal(f.calls[0].params.text,'解释\n\n【粘贴文本 1.txt】\n'+original.text);
  assert.deepEqual(f.state.pasteDrafts.get('a'),[next]);assert.equal(f.node('composer-input').value,'新草稿');
});

test('late acknowledgement and transcript reconciliation clear only the accepted session paste',async()=>{
  for(const switched of [true,false]){
    const f=pendingSubmitFixture();
    const files=[{number:1,text:'x'.repeat(2100)}];
    f.state.pasteDrafts.set('a',files);f.state.pasteDrafts.set('b',files);
    const sending=f.actions.send(),params=f.calls[0].params;
    if(switched){
      selectSession(f.state,{id:'b'});
      f.replies[0].resolve({session_id:'a',input:{session_id:'a',id:ACK_ID,operation_id:params.operation_id}});
    }else f.replies[0].reject(Error('timeout'));
    await sending;
    if(!switched){
      f.state.messages.set('1',{type:'user.message',input_operation_id:params.operation_id});
      f.actions.reconcileLocalInput();
    }
    assert.ok(!f.state.pasteDrafts.has('a'));assert.equal(f.state.pasteDrafts.get('b'),files);
  }
});

test('after a workspace reload, a confirmed text retry clears only a matching restored draft',async()=>{
  for(const action of ['unchanged','edited','removed']){
    const f=fixture(async()=>{throw Error('timeout');});
    f.node('composer-input').value='请检查';
    f.state.pasteDrafts.set('a',[{number:1,text:'日志'}]);
    await f.actions.send();
    const {signature,operation}=f.state.pendingSubmissions.get('a');
    f.state.pendingSubmissions.set('a',{signature,operation,hasUploads:false});
    if(action==='edited')f.node('composer-input').value='新内容';
    if(action==='removed')f.state.pasteDrafts.clear();
    f.state.messages.set('1',{type:'user.message',input_operation_id:operation});
    f.actions.reconcileLocalInput();
    assert.equal(f.node('composer-input').value,{unchanged:'',edited:'新内容',removed:'请检查'}[action]);
    assert.equal(f.state.pasteDrafts.has('a'),action==='edited');
  }
});

test('image acknowledgement checks the full message including pasted text',async()=>{
  const f=fixture(async(_method,params)=>uploadAck(params),{readySources:()=>[{upload_id:'a1'}],accept(){}});
  f.node('composer-input').value='结合图片';f.state.pasteDrafts.set('a',[{number:1,text:'补充'}]);
  await f.actions.send();
  assert.equal(f.errors.length,0);assert.equal(f.calls[0].params.text,'结合图片\n\n【粘贴文本 1.txt】\n补充');
  assert.equal(f.state.pasteDrafts.size,0);assert.equal(f.node('composer-input').value,'');
});

test('image paths cannot be silently dropped on old Core or a control command',async()=>{
  const f=fixture();f.node('composer-input').value='describe';f.node('composer-images').value='image.png';await f.actions.send();assert.equal(f.calls.length,0);
  f.state.capabilities.add('session.input.images');f.state.info.image_input_limits={version:1,source:'workspace_path',formats:['image/png','image/jpeg']};
  f.node('composer-input').value='/stop';await f.actions.send();assert.equal(f.calls.length,0);assert.equal(f.errors.length,2);
});
test('accepted image submission cannot clear an edited attachment draft',async()=>{
  let resolve;const f=fixture(()=>new Promise(r=>resolve=r));f.state.capabilities.add('session.input.images');f.state.info.image_input_limits={version:1,source:'workspace_path',formats:['image/png','image/jpeg']};
  f.node('composer-input').value='describe';f.node('composer-images').value='first.png';const pending=f.actions.send();
  f.node('composer-images').value='next.jpg';resolve({});await pending;assert.equal(f.node('composer-images').value,'next.jpg');
});
test('late accepted action cannot clear newly selected session draft or status',async()=>{
  let resolve;const f=fixture(()=>new Promise(r=>{resolve=r;}));f.node('composer-input').value='old';const pending=f.actions.send();
  selectSession(f.state,{id:'b'});f.node('composer-input').value='new';f.node('chat-status').textContent='new session';resolve({});await pending;
  assert.equal(f.node('composer-input').value,'new');assert.equal(f.node('chat-status').textContent,'new session');
});
test('pending action suppresses duplicate click without retrying accepted work',async()=>{
  let resolve;const f=fixture(()=>new Promise(r=>{resolve=r;}));f.node('composer-input').value='once';const first=f.actions.send();await f.actions.send();assert.equal(f.calls.length,1);resolve({});await first;
});
function modelDraft(f){
  f.state.catalog={providers:{p:{models:{new:{}}}}};
  f.node('model-provider').value='p';f.node('model-select').value='new';f.state.modelDirty=true;
}
test('a disabled model reports the rejection in the visible conversation', async()=>{
  const f=fixture();modelDraft(f);
  f.state.catalog.providers.p.enabled=false;
  await f.actions.model();
  assert.deepEqual(f.calls,[]);
  assert.match(f.node('chat-status').textContent,/已启用的服务商和模型/);
  assert.equal(f.state.modelOptimistic,null);
});
test('live model admission keeps legacy and stop-only gates and displays a server rejection',async()=>{
  const failure=Object.assign(Error('active native continuation protects this model'),{data:{code:'live_model_protected'}});
  const f=fixture(async()=>{throw failure;});modelDraft(f);
  f.state.data.active_run_id='r';
  await f.actions.model();assert.deepEqual(f.calls,[]);
  f.state.capabilities.add('session.settings.live');
  for(const flag of ['control_persistence_pending','management_pending']){
    f.state.data[flag]=true;await f.actions.model();f.state.data[flag]=false;
  }
  f.state.data.controls.needs_review=true;await f.actions.model();f.state.data.controls.needs_review=false;
  f.state.capabilities.add('workspace.get');await f.actions.model();
  f.state.workspaceLifecycle={execution_available:true};
  await f.actions.prompt(false);await f.actions.lifecycle('archive');await f.actions.resume();
  assert.deepEqual(f.calls,[]);
  await f.actions.model();
  assert.deepEqual(f.calls.map(call=>call.method),['session.model.select']);
  assert.deepEqual(f.errors,[failure]);assert.deepEqual(f.refreshes,[]);
  assert.equal(f.state.modelDirty,true);
  assert.equal(f.state.modelOptimistic,null,'a rejected model save rolls back the optimistic binding');
  assert.equal(f.node('chat-status').textContent,failure.message);
  assert.match(f.node('chat-status').className,/is-error/);
});
test('model saves use a non-blocking busy key and suppress duplicate clicks',async()=>{
  let finish;
  const f=fixture(async(method)=>{
    if(method==='session.model.select')return new Promise(resolve=>{finish=resolve;});
    return {};
  });
  modelDraft(f);
  const pending=f.actions.model();
  assert.equal(f.state.busy.has('model'),true);
  assert.equal(f.state.busy.has('action'),false,'composer must not enter the blocked state');
  await f.actions.model();
  assert.equal(f.calls.length,1,'duplicate model save is suppressed');
  finish({state:{session:{id:'a'},metadata:{lifecycle:'active'}}});
  await pending;
  assert.equal(f.state.busy.has('model'),false);
  assert.equal(f.state.modelDirty,false);
});
test('a model change attempted while a model write is in flight is ignored without overwriting the optimistic selection',async()=>{
  let finish;
  const f=fixture(async(method)=>{
    if(method==='session.model.select')return new Promise(resolve=>{finish=resolve;});
    return {};
  });
  f.state.capabilities.add('session.settings.live');
  f.state.data={session:{id:'a'},metadata:{lifecycle:'active',revision:4,selection:{provider_id:'p',model_id:'old'}},controls:{}};
  modelDraft(f);
  f.state.catalog.providers.p.models.other={};
  const pending=f.actions.model();
  assert.equal(f.state.modelOptimistic?.selection.model_id,'new');
  f.node('model-select').value='other';
  await f.actions.model();
  assert.equal(f.calls.length,1,'a second model write is suppressed while the first is pending');
  assert.equal(f.state.modelOptimistic?.selection.model_id,'new','the pending optimistic selection is not overwritten');
  finish({metadata:{lifecycle:'active',revision:5,selection:{provider_id:'p',model_id:'new'}}});
  await pending;
  assert.equal(f.state.modelOptimistic,null);
  assert.equal(currentModelSelection(f.state).model_id,'new');
});
test('live model selection shows the chosen binding immediately and projects its receipt without waiting for a refresh',async()=>{
  const session={id:'a'},metadata=(revision,model_id)=>({session_id:'a',lifecycle:'active',revision,selection:{provider_id:'p',model_id}});
  let finish;
  const f=fixture(async(method)=>{
    if(method==='session.model.select')return new Promise(resolve=>{finish=resolve;});
    return {};
  });
  f.state.capabilities.add('session.settings.live');
  f.state.data={session,metadata:metadata(4,'old'),configuration:{selection:{provider_id:'p',model_id:'old'}},controls:{}};
  modelDraft(f);
  const pending=f.actions.model();
  assert.equal(f.state.modelOptimistic?.selection.model_id,'new','the picker can render the chosen model synchronously');
  assert.equal(currentModelSelection(f.state).model_id,'new');
  finish({metadata:metadata(5,'new'),operation:{operation_id:'op'}});
  await pending;
  assert.equal(f.state.data.metadata.revision,5);
  assert.equal(f.state.data.metadata.selection.model_id,'new');
  assert.equal(f.state.modelOptimistic,null,'the projected receipt settles the optimistic display');
  assert.equal(currentModelSelection(f.state).model_id,'new');
  assert.equal(f.state.modelDirty,false);
  assert.deepEqual(f.refreshes,['reconcile']);
});
test('a live model receipt arriving after an operation hint cannot replace active preview or the newer projection',async()=>{
  const session={id:'a'},event={event_id:'e1',seq:'1',type:'audit.note',payload:{}};
  const metadata=(revision,model_id)=>({lifecycle:'active',revision,selection:{provider_id:'p',model_id}});
  let data={session,active_run_id:'r',metadata:metadata(1,'old'),controls:{},window:{rounds:1}}, finish;
  const f=fixture(async(method,params)=>{
    if(method==='session.state')return data;
    if(method==='session.events')return {events:params.after_seq==='0'?[event]:[],next_seq:'1'};
    if(method==='session.transcript')return {messages:[],next_seq:params.after_seq};
    if(method==='session.model.select')return new Promise(resolve=>{finish=resolve;});
    assert.fail('unexpected RPC: '+method);
  });
  modelDraft(f);
  for(const cap of ['session.settings.live','session.state.window'])f.state.capabilities.add(cap);
  let socket,scheduled;
  class Socket{constructor(){socket=this;}close(){}}
  const clock={setTimeout(fn){scheduled=fn;return 1;},clearTimeout(){scheduled=null;},setInterval(){return 2;},clearInterval(){}};
  const controller=createEvents({state:f.state,rpc:f.rpc,onChange(){},onError:error=>f.errors.push(error),onConnection(){},
    WebSocketClass:Socket,location:{protocol:'http:',host:'test'},clock});
  const notice=(method,params)=>socket.onmessage({data:JSON.stringify({method,params})});
  try{
    controller.start();socket.onopen();await scheduled();scheduled=null;
    notice('model.preview',{session_id:'a',run_id:'r',step_id:'s',attempt_id:'attempt',preview:{message:{content:'streaming'}}});
    const preview=f.state.preview;assert.equal(preview.preview.message.content,'streaming');
    const pending=f.actions.model();
    const {method,params}=f.calls.at(-1);
    assert.equal(method,'session.model.select');assert.match(params.operation_id,/^[0-9a-f-]{36}$/);
    assert.deepEqual(params,{session_id:'a',operation_id:params.operation_id,selection:{provider_id:'p',model_id:'new'}});
    const saved=metadata(2,'new');
    data={...data,metadata:metadata(3,'later')};
    notice('session.state',{session_id:'a',operation_id:params.operation_id,metadata:saved});
    assert.equal(f.state.data.metadata.revision,1,'the notice is not a session state');
    assert.equal(currentModelSelection(f.state).model_id,'new','the optimistic selection stays visible while the write is pending');
    await scheduled();
    assert.equal(f.state.data,data);
    assert.equal(currentModelSelection(f.state).model_id,'new','a stale projection does not rewind the pending choice');
    finish({metadata:saved,operation:{operation_id:params.operation_id}});await pending;
    assert.equal(f.state.data,data);assert.equal(f.state.data.metadata.revision,3);
    assert.equal(f.state.modelOptimistic,null,'the late receipt yields to the newer durable projection');
    assert.equal(currentModelSelection(f.state).model_id,'later');
    assert.equal(f.state.preview,preview);assert.deepEqual([...f.state.events.values()],[event]);
    assert.equal(f.state.eventCursor,'1');assert.equal(f.state.modelDirty,false);
    assert.deepEqual(f.refreshes,['reconcile']);assert.deepEqual(f.errors,[]);
    assert.match(f.node('model-status').textContent,/已保存.*下一步生效/);
    const stateReads=f.calls.filter(call=>call.method==='session.state');
    assert.equal(stateReads.length,2);assert.deepEqual(stateReads.at(-1),{method:'session.state',params:{session_id:'a',window:true}});
  }finally{controller.stop();}
});
test('an older prompt metadata receipt cannot overwrite a newer projected revision',async()=>{
  const f=fixture(async(method)=>method==='session.prompt.set'?{metadata:{lifecycle:'active',revision:10,system_prompt:'old'}}:{});
  const current={session:{id:'a'},metadata:{lifecycle:'active',revision:11,system_prompt:'new',selection:{provider_id:'p',model_id:'m'}},controls:{}};
  f.state.data=current;
  f.node('prompt-mode').value='override';f.node('prompt-override').value='x';f.state.promptDirty=true;
  await f.actions.prompt(false);
  assert.equal(f.state.data.metadata,current.metadata);
  assert.equal(f.state.data.metadata.system_prompt,'new');
  assert.equal(f.state.promptDirty,false);
});
test('a stale complete-state action reply cannot erase a newer revision',async()=>{
  const f=fixture(async(method)=>method==='session.archive'?{state:{session:{id:'a'},metadata:{lifecycle:'archived',revision:10},window:{rounds:1}}}:{});
  f.state.capabilities.add('session.state.window');
  const current={session:{id:'a'},metadata:{lifecycle:'active',revision:11,selection:{provider_id:'p',model_id:'m'}},controls:{}};
  f.state.data=current;
  await f.actions.lifecycle('archive');
  assert.equal(f.state.data,current);
  assert.equal(f.state.data.metadata.selection.model_id,'m');
});
test('prompt save distinguishes empty override from null clearing',async()=>{
  const f=fixture();f.node('prompt-override').value='';await f.actions.prompt(false);await f.actions.prompt(true);
  assert.equal(f.calls[0].params.prompt,'');assert.equal(f.calls[1].params.prompt,null);assert.ok(f.calls.every(c=>c.method==='session.prompt.set'));
  assert.ok(f.calls.every(c=>!Object.hasOwn(c.params,'mode')),'legacy override/clear request shape must stay unchanged');
});
test('prompt saves use a non-blocking busy key and preserve a newer edit',async()=>{
  let finish;
  const f=fixture(async(method)=>{
    if(method==='session.prompt.set')return new Promise(resolve=>{finish=resolve;});
    return {};
  });
  f.node('prompt-mode').value='override';f.node('prompt-override').value='first';f.state.promptDirty=true;
  const pending=f.actions.prompt(false);
  assert.equal(f.state.busy.has('prompt'),true);
  assert.equal(f.state.busy.has('action'),false,'composer must not enter the blocked state');
  f.node('prompt-override').value='edited during save';
  finish({metadata:{system_prompt:'first'}});
  await pending;
  assert.equal(f.state.promptDirty,true,'newer edit keeps the dirty flag');
  const unchanged=fixture(async()=>({metadata:{system_prompt:'second'}}));
  unchanged.node('prompt-mode').value='override';unchanged.node('prompt-override').value='second';unchanged.state.promptDirty=true;
  await unchanged.actions.prompt(false);
  assert.equal(unchanged.state.promptDirty,false);
});
test('prompt append sends exact suffix and explicit mode without frontend concatenation',async()=>{
  const f=fixture();f.node('prompt-mode').value='append';f.node('prompt-override').value='  追加原文\n';await f.actions.prompt(false);
  assert.deepEqual(f.calls[0].params,{session_id:'a',operation_id:f.calls[0].params.operation_id,prompt:'  追加原文\n',mode:'append'});
  assert.equal(f.state.promptDirty,false);
  f.node('prompt-override').value='';await f.actions.prompt(false);
  assert.match(f.node('prompt-status').textContent,/空追加：继承提示不变/);
});
test('unknown outcome blocks UI sends and resume without a verification call',async()=>{
  const f=fixture();f.state.data.controls={user_stopped:true,needs_review:true};
  f.node('composer-input').value='next task';
  await f.actions.send();await f.actions.resume();await f.actions.retrySubmission();
  assert.equal(f.calls.length,0);
  assert.equal(f.actions.verify,undefined);
  assert.equal(f.node('composer-input').value,'next task');
  assert.equal(f.state.data.controls.needs_review,true);
});
const UNKNOWN_CALL='8adb276f-7e94-4eab-a83c-47c5345d1684';
const UNKNOWN_EVENT='79262b94-e0cf-4f44-97e9-d8dd26a8e226';
const reviewCapabilities=['tool.verification.list','tool.verification.acknowledge'];
const unknownCall={call_id:UNKNOWN_CALL,primary_event_id:UNKNOWN_EVENT,primary_seq:'350',tool:'command.execute',arguments_preview:'not shown'};
const unknownSnapshot={session_id:'a',unresolved:[unknownCall],unresolved_total:1};
const pausedAfterReview={user_stopped:true,needs_review:false,budget_exhausted:false};
function outcomeReceipt(params,{alreadyRecorded=false,controls=pausedAfterReview}={}){
  const {session_id,operation_id,call_id,primary_event_id}=params;
  return {session_id,operation_id,already_recorded:alreadyRecorded,controls,verification:{
    session_id,operation_id,call_id,primary_event_id,resolution:'acknowledged_unknown',
    event_id:'dbdc6cd9-6985-4dd6-95ed-f4c9ccdee715',input_id:'2015ef99-de0d-47d7-8cdb-d6aa0062d14f',
    evidence:'The operator elected to leave this outcome unknown and continue without replay.',created_at:'2026-11-25T00:00:00Z',
  }};
}
function legacyOutcomeReceipt(params,{alreadyRecorded=false,controls=pausedAfterReview}={}){
  const {verification}=outcomeReceipt(params);
  return {verification,...(alreadyRecorded?{already_recorded:true}:{requires_resume:true}),state:{
    session:{id:params.session_id},metadata:{lifecycle:'active'},controls,inputs:[{content:'full legacy text'}],
  }};
}
function enableOutcomeReview(f){
  for(const capability of reviewCapabilities)f.state.capabilities.add(capability);
  f.state.data.controls={needs_review:true};
}
test('outcome acknowledgment is explicit, targets one primary and never resumes',async()=>{
  const prompts=[];let allowed=false;
  const f=fixture(async (method,params)=>method==='tool.verification.list'?unknownSnapshot:outcomeReceipt(params),
    null,null,text=>{prompts.push(text);return allowed;});
  enableOutcomeReview(f);f.state.capabilities.add('session.state.window');
  const stale=f.state.data;
  await f.actions.acknowledgeUnknown();
  assert.deepEqual(f.calls.map(c=>c.method),['tool.verification.list']);
  assert.match(prompts[0],/command[.]execute #350/);
  assert.doesNotMatch(prompts[0],/not shown/);
  assert.equal(f.state.data.controls.needs_review,true);
  allowed=true;await f.actions.acknowledgeUnknown();
  assert.deepEqual(f.calls.map(c=>c.method),['tool.verification.list','tool.verification.list','tool.verification.acknowledge']);
  const ack=f.calls.at(-1).params;
  assert.deepEqual(ack,{session_id:'a',operation_id:ack.operation_id,call_id:UNKNOWN_CALL,primary_event_id:UNKNOWN_EVENT});
  assert.notEqual(ack.operation_id,UNKNOWN_CALL);
  assert.equal(f.state.data,stale,'the receipt must not project a session state');
  assert.equal(f.state.data.controls.needs_review,true,'the bounded refresh owns state changes');
  assert.deepEqual(f.refreshes,['reconcile']);
  assert.match(f.node('chat-status').textContent,/仍暂停/);
});
test('outcome acknowledgment drops stale reads and cannot run on inactive or old Core',async()=>{
  let reply;
  const f=fixture(()=>new Promise(resolve=>{reply=resolve;}),null,null,()=>{assert.fail('must not confirm after switching');});
  f.state.data.controls.needs_review=true;
  await f.actions.acknowledgeUnknown();assert.equal(f.calls.length,0);
  enableOutcomeReview(f);f.state.data.active_run_id='running';
  await f.actions.acknowledgeUnknown();assert.equal(f.calls.length,0);
  f.state.data.active_run_id=null;
  const pending=f.actions.acknowledgeUnknown();
  await f.actions.acknowledgeUnknown();assert.equal(f.calls.length,1);
  selectSession(f.state,{id:'b'});reply(unknownSnapshot);await pending;
  assert.deepEqual(f.calls.map(c=>c.method),['tool.verification.list']);
});
test('a stale tab reconciles the exact acknowledgement after another tab resumed without claiming a pause',async()=>{
  let verification=null, controls={...pausedAfterReview,needs_review:true};
  const handler=async (method,params)=>{
    if(method==='tool.verification.list')return verification
      ?{session_id:'a',unresolved:[],unresolved_total:0,verifications:[verification]}:unknownSnapshot;
    if(method==='tool.verification.acknowledge'){
      if(verification){
        assert.equal(params.operation_id,verification.operation_id);
        return outcomeReceipt(params,{alreadyRecorded:true,controls});
      }
      controls=pausedAfterReview;
      const receipt=outcomeReceipt(params,{controls});verification=receipt.verification;return receipt;
    }
    if(method==='session.resume'){controls={...controls,user_stopped:false};return {};}
    assert.fail('unexpected RPC: '+method);
  };
  const staleTab=fixture(handler,null,null,()=>assert.fail('must not reconfirm a committed result'));
  const staleDocument=globalThis.document,staleGetDocument=staleDocument.getElementById;enableOutcomeReview(staleTab);
  staleTab.state.data.controls={...controls};
  const operatorTab=fixture(handler,null,null,()=>true);enableOutcomeReview(operatorTab);
  await operatorTab.actions.acknowledgeUnknown();
  // Tab B has pulled state and its operator explicitly resumes. Tab A has not yet reconciled.
  operatorTab.state.data.controls=controls;
  await operatorTab.actions.resume();
  assert.equal(controls.user_stopped,false);
  assert.equal(staleTab.state.data.controls.needs_review,true);

  if(staleDocument===globalThis.document)staleDocument.getElementById=staleGetDocument;else globalThis.document=staleDocument;
  await staleTab.actions.acknowledgeUnknown();
  assert.deepEqual(staleTab.calls,[
    {method:'tool.verification.list',params:{session_id:'a'}},
    {method:'tool.verification.acknowledge',params:{session_id:'a',operation_id:verification.operation_id,
      call_id:UNKNOWN_CALL,primary_event_id:UNKNOWN_EVENT}},
  ]);
  assert.deepEqual(staleTab.errors,[]);assert.deepEqual(staleTab.refreshes,['reconcile']);
  const message=staleTab.node('chat-status').textContent;
  assert.match(message,/已核对原来的未知结果记录/);assert.match(message,/会话未暂停/);
  assert.doesNotMatch(message,/仍暂停|选择「恢复运行」/);
});
test('a reconciled receipt uses current pause and review flags, not the old list response',async()=>{
  const params={session_id:'a',operation_id:ACK_ID,call_id:UNKNOWN_CALL,primary_event_id:UNKNOWN_EVENT};
  const {verification}=outcomeReceipt(params);
  for(const [controls,message] of [
    [pausedAfterReview,/仍暂停/],
    [{...pausedAfterReview,needs_review:true},/还有待处理的未知结果/],
    [{...pausedAfterReview,user_stopped:false,budget_exhausted:true},/未手动暂停.*预算已耗尽/],
  ]){
    const f=fixture(async (method,request)=>method==='tool.verification.list'
      ?{session_id:'a',unresolved:[],unresolved_total:0,verifications:[verification]}
      :outcomeReceipt(request,{alreadyRecorded:true,controls}),null,null,()=>assert.fail('already recorded'));
    enableOutcomeReview(f);await f.actions.acknowledgeUnknown();
    assert.deepEqual(f.calls.map(call=>call.method),['tool.verification.list','tool.verification.acknowledge']);
    assert.match(f.node('chat-status').textContent,message);
    if(controls.needs_review||!controls.user_stopped)assert.doesNotMatch(f.node('chat-status').textContent,/选择「恢复运行」/);
  }
});
test('old Core acknowledgement receipts keep strict identity and never project full state',async()=>{
  const params={session_id:'a',operation_id:ACK_ID,call_id:UNKNOWN_CALL,primary_event_id:UNKNOWN_EVENT};
  const {verification}=outcomeReceipt(params);
  for(const alreadyRecorded of [false,true]){
    const controls={...pausedAfterReview,user_stopped:!alreadyRecorded};
    const snapshot=alreadyRecorded?{session_id:'a',unresolved:[],unresolved_total:0,verifications:[verification]}:unknownSnapshot;
    const f=fixture(async (method,request)=>method==='tool.verification.list'?snapshot:
      legacyOutcomeReceipt(request,{alreadyRecorded,controls}),null,null,()=>!alreadyRecorded);
    enableOutcomeReview(f);const stale=f.state.data;
    await f.actions.acknowledgeUnknown();
    assert.deepEqual(f.errors,[]);assert.deepEqual(f.refreshes,['reconcile']);
    assert.equal(f.state.data,stale);
    assert.match(f.node('chat-status').textContent,alreadyRecorded?/已核对.*未暂停/:/已保留.*仍暂停/);
  }
});
test('a mismatched or mixed acknowledgement receipt requests reconciliation instead of projecting success',async()=>{
  for(const reply of [
    params=>outcomeReceipt({...params,primary_event_id:ACK_ID}),
    params=>legacyOutcomeReceipt({...params,operation_id:ACK_ID}),
    params=>({...legacyOutcomeReceipt(params),controls:null}),
  ]){
    const f=fixture(async (method,params)=>method==='tool.verification.list'?unknownSnapshot:reply(params),null,null,()=>true);
    enableOutcomeReview(f);await f.actions.acknowledgeUnknown();
    assert.match(f.errors[0].message,/确认回执与本次请求不匹配/);
    assert.deepEqual(f.refreshes,['reconcile']);
    assert.equal(f.state.data.controls.needs_review,true);
  }
});
test('an acknowledgement state hint makes another tab read the bounded projection',async()=>{
  let controls={...pausedAfterReview,needs_review:true};
  const f=fixture(async (method,params)=>{
    if(method==='session.events')return {events:[],next_seq:params.after_seq};
    if(method==='session.transcript')return {messages:[],next_seq:params.after_seq};
    if(method==='session.state')return {session:{id:'a'},metadata:{lifecycle:'active'},controls,window:{}};
    assert.fail('unexpected RPC: '+method);
  });
  f.state.capabilities.add('session.state.window');
  let socket,scheduled=null;
  class Socket{constructor(){socket=this;}close(){}}
  const clock={setTimeout(fn,ms){scheduled={fn,ms};return 1;},clearTimeout(){scheduled=null;},setInterval(){return 2;},clearInterval(){}};
  const controller=createEvents({state:f.state,rpc:f.rpc,onChange(){},onError:error=>f.errors.push(error),onConnection(){},
    WebSocketClass:Socket,location:{protocol:'http:',host:'test'},clock});
  try{
    controller.start();socket.onopen();await scheduled.fn();scheduled=null;
    assert.equal(f.state.data.controls.needs_review,true);
    const before=f.calls.length;controls=pausedAfterReview;
    socket.onmessage({data:JSON.stringify({method:'session.state',params:{session_id:'other'}})});
    assert.equal(scheduled,null);
    socket.onmessage({data:JSON.stringify({method:'session.state',params:{session_id:'a'}})});
    assert.equal(scheduled.ms,30);assert.equal(f.calls.length,before);
    await scheduled.fn();
    assert.deepEqual(f.calls.slice(before).filter(call=>call.method==='session.state'),[{method:'session.state',params:{session_id:'a',window:true}}]);
    assert.deepEqual(f.state.data.controls,pausedAfterReview);assert.deepEqual(f.errors,[]);
  }finally{controller.stop();}
});
test('approval action refuses historical or non-current approvals',async()=>{
  const f=fixture();f.state.data.pending_approval_id='pending';f.state.approvals=[{id:'old',status:'approved'},{id:'pending',status:'pending'}];
  await f.actions.decide('old',true,'reason');assert.equal(f.calls.length,0);
  await f.actions.decide('pending',false,'  raw reason  ');assert.equal(f.calls.length,1);assert.equal(f.calls[0].params.reason,'  raw reason  ');
});
test('restore does not auto resume and unsupported actions do not send RPC',async()=>{
  const f=fixture();f.state.data.metadata.lifecycle='archived';await f.actions.lifecycle('restore');assert.deepEqual(f.calls.map(c=>c.method),['session.restore']);
  f.state.capabilities.delete('session.restore');await f.actions.lifecycle('restore');assert.equal(f.calls.length,1);
});
test('stop remains a separate request while a submit action is pending',async()=>{
  let resolve;const f=fixture(method=>method==='session.submit'?new Promise(r=>{resolve=r;}):Promise.resolve({}));
  f.node('composer-input').value='work';const sending=f.actions.send();await f.actions.stop('immediate');assert.deepEqual(f.calls.map(c=>c.method),['session.submit','session.stop']);resolve({});await sending;
});

test('question answer uses deterministic operation per normalized answer and suppresses duplicate clicks',async()=>{
  let release,pending=true;const f=fixture(method=>{if(method!=='question.answer')return Promise.resolve({});if(pending){pending=false;return new Promise(resolve=>{release=resolve;});}return Promise.resolve({accepted:true,effective:false,question:{id:'q'}});});
  f.state.capabilities.add('question.answer');f.state.data.pending_question_id='q';
  f.state.questions=[{id:'q',status:'pending'}];
  const answer={text:null,option_ids:['opt_1','opt_3']};
  const first=f.actions.answerQuestion('q',answer);
  while(f.calls.length===0)await new Promise(resolve=>setTimeout(resolve,0));
  await f.actions.answerQuestion('q',answer);assert.equal(f.calls.length,1);
  release({accepted:true,effective:true,question:{id:'q'}});await first;
  const firstOperation=f.calls[0].params.operation_id;
  await f.actions.answerQuestion('q',{text:null,option_ids:['opt_1','opt_3']});
  assert.equal(f.calls[1].params.operation_id,firstOperation);
  await f.actions.answerQuestion('q',{text:null,option_ids:['opt_2']});
  assert.notEqual(f.calls[2].params.operation_id,firstOperation);
  assert.ok(f.calls.every(call=>call.method==='question.answer'));
  assert.ok(f.calls.every(call=>call.method!=='approval.decide'&&call.method!=='session.submit'));
  f.state.data.controls.user_stopped=true;await f.actions.answerQuestion('q',answer);assert.equal(f.calls.length,3);
});


test('state fallback question answers and cancels once while terminal list records win',async()=>{
  const f=fixture(async method=>{
    if(method==='question.answer')return {accepted:true,effective:true,question:{id:'q',status:'answered'}};
    if(method==='question.cancel')return {already_closed:false,effective:true,question:{id:'q',status:'cancelled'}};
    return {};
  });
  f.state.capabilities.add('question.answer');f.state.capabilities.add('question.cancel');
  f.state.data.pending_question_id='q';f.state.data.session.pending_question_id='q';
  f.state.data.pending_question={id:'q',status:'pending'};f.state.questions=[];
  await f.actions.answerQuestion('q',{text:'fallback answer',option_ids:[]});
  assert.equal(f.calls.length,1);assert.equal(f.calls[0].method,'question.answer');
  assert.equal(f.state.questions[0].status,'answered');
  assert.equal(f.state.data.pending_question_id,null);assert.equal(f.state.data.pending_question,null);
  assert.equal(f.state.data.session.pending_question_id,null);
  await f.actions.answerQuestion('q',{text:'stale duplicate',option_ids:[]});
  assert.equal(f.calls.length,1,'terminal list record overrides the stale pending fallback');
  f.state.questions=[];f.state.data.pending_question_id='q';f.state.data.session.pending_question_id='q';
  f.state.data.pending_question={id:'q',status:'pending'};
  await f.actions.cancelQuestion('q');
  assert.equal(f.calls.length,2);assert.equal(f.calls[1].method,'question.cancel');
  assert.equal(f.state.questions[0].status,'cancelled');
  assert.ok(f.calls.every(call=>call.method!=='approval.decide'&&call.method!=='session.submit'));
});

test('question results update immediately and failures or terminal cancel reconcile truthfully',async()=>{
  let fail=true;
  const f=fixture(async method=>{
    if(method==='question.answer'){
      if(fail)throw new Error('indeterminate transport');
      return {accepted:true,effective:true,question:{id:'q',status:'answered'}};
    }
    if(method==='question.cancel')return {already_closed:true,effective:false,question:{id:'q',status:'answered'}};
    return {};
  });
  f.state.capabilities.add('question.answer');f.state.capabilities.add('question.cancel');
  f.state.data.pending_question_id='q';f.state.questions=[{id:'q',status:'pending'}];
  const answer={text:'literal',option_ids:[]};
  await f.actions.answerQuestion('q',answer);
  assert.equal(f.errors.length,1);assert.equal(f.refreshes.length,1);assert.equal(f.state.questions[0].status,'pending');
  fail=false;await f.actions.answerQuestion('q',answer);
  assert.equal(f.state.questions[0].status,'answered');assert.equal(f.refreshes.length,2);
  f.state.data.pending_question_id='q';f.state.data.session.pending_question_id='q';
  f.state.questions=[{id:'q',status:'pending'}];await f.actions.cancelQuestion('q');
  assert.equal(f.state.questions[0].status,'answered');
  assert.equal(f.state.data.pending_question_id,null);
  assert.match(f.node('questions-status').textContent,/已关闭（answered）/);
  assert.equal(f.refreshes.length,3);
});

test('mixed submit pins ordered sources and explicit retry keeps the entire ambiguous request',async()=>{
  const uploaded=[{upload_id:'a1'},{upload_id:'b2'}],accepted=[];
  let attempts=0;
  const f=fixture(async(_method,params)=>{
    if(++attempts===1)throw Error('ambiguous bridge failure');
    if(attempts===2)throw Object.assign(Error('original request still submitting'),{data:{code:'image_upload_busy'}});
    return uploadAck(params);
  },{readySources:()=>uploaded,accept:sources=>accepted.push(sources)});
  f.state.capabilities.add('session.input.images');
  f.state.info.image_input_limits={version:1,source:'workspace_path',formats:['image/png','image/jpeg']};
  f.node('composer-input').value='original message';
  f.node('composer-images').value='images/first.png\nimages/second.jpg';
  await f.actions.send();
  assert.deepEqual(f.calls[0].params.images,[{path:'images/first.png'},{path:'images/second.jpg'},...uploaded]);
  assert.equal(f.state.pendingSubmissions.get('a').hasUploads,true);
  f.node('composer-input').value='new draft';
  f.node('composer-images').value='images/new.png';
  await f.actions.send();
  assert.equal(f.calls.length,1);
  await f.actions.retrySubmission();
  assert.deepEqual(f.calls[0],f.calls[1]);
  assert.equal(f.state.pendingSubmissions.get('a').hasUploads,true);
  await f.actions.retrySubmission();
  assert.deepEqual(f.calls[0],f.calls[2]);
  assert.equal(f.node('composer-input').value,'new draft');
  assert.equal(f.node('composer-images').value,'images/new.png');
  assert.deepEqual(accepted,[f.calls[0].params.images]);
  assert.equal(f.state.pendingSubmissions.size,0);
});

test('image sends require a caption and active vision, then submit the original upload exactly once',async()=>{
  const accepted=[];
  const f=fixture(async(method,params)=>uploadAck(params),
    {readySources:()=>[{upload_id:'a1'}],accept:sources=>accepted.push(sources)});
  await f.actions.send();
  assert.match(f.errors[0].message,/图片说明/);
  f.node('composer-input').value='describe';
  f.state.data.configuration={...f.state.info.model_runtime,capabilities:{vision:true},vision_enabled:false};
  await f.actions.send();
  assert.match(f.errors[1].message,/激活视觉/);
  assert.equal(f.state.pendingSubmissions.size,0);
  assert.equal(f.calls.length,0);
  f.state.data.configuration.vision_enabled=true;
  await f.actions.send();
  assert.equal(f.calls.length,1);
  assert.deepEqual(accepted,[[{upload_id:'a1'}]]);
  assert.equal(f.node('composer-input').value,'');
});

test('mixed over-limit and upload control commands fail without an RPC',async()=>{
  const f=fixture(undefined,{readySources:()=>[{upload_id:'a1'}],accept(){}});
  f.node('composer-input').value='/stop';
  await f.actions.send();
  assert.equal(f.calls.length,0);
  f.state.capabilities.add('session.input.images');
  f.state.info.image_input_limits={version:1,source:'workspace_path',formats:['image/png','image/jpeg']};
  f.node('composer-input').value='message';
  f.node('composer-images').value='a\nb\nc\nd';
  await f.actions.send();
  assert.equal(f.calls.length,0);
  assert.equal(f.errors.length,2);
});

test('only stable first-attempt pre-admission errors release the frozen submit request',async()=>{
  for(const code of ['image_upload_unavailable','image_upload_submit_rejected']){
    const f=fixture(async()=>{throw Object.assign(Error('definite refusal'),{data:{code}});},
      {readySources:()=>[{upload_id:'a1'}],accept(){assert.fail('must not accept');}});
    f.node('composer-input').value='keep';
    await f.actions.send();
    assert.equal(f.state.pendingSubmissions.size,0);
    assert.equal(f.node('composer-input').value,'keep');
    assert.equal(f.calls.length,1);
  }
});

function pendingImageFixture(uploads){
  return pendingSubmitFixture({readySources:()=>[{upload_id:'a1'}],...uploads});
}

test('late attachment receipts settle the original draft without mutating the other session',async()=>{
  for(const outcome of ['unavailable','accepted','unknown','edited']){
    const cancellations=[];
    const f=pendingImageFixture({
      accept(){assert.fail('must not touch another composer');},
      reject:(id,metadata)=>cancellations.push([id,metadata[0].upload_id])});
    f.node('composer-input').value='draft';
    const send=f.actions.send(),params=f.calls[0].params;
    f.state.drafts.set('a',outcome==='edited'?'newer':'draft');
    selectSession(f.state,{id:'b'});
    f.node('composer-input').value='draft';
    f.node('chat-status').textContent='other status';
    if(outcome==='unavailable')f.replies[0].reject(Object.assign(Error('unavailable'),{data:{code:'image_upload_unavailable'}}));
    else if(outcome==='unknown')f.replies[0].reject(Error('timeout'));
    else f.replies[0].resolve(uploadAck(params));
    await send;
    assert.equal(f.state.pendingSubmissions.has('a'),outcome==='unknown');
    assert.equal(f.state.drafts.get('a'),outcome==='accepted'?undefined:outcome==='edited'?'newer':'draft');
    assert.deepEqual(cancellations,outcome==='unavailable'?[['a','a1']]:[]);
    assert.equal(f.node('composer-input').value,'draft');
    assert.equal(f.node('chat-status').textContent,'other status');
  }
});

test('late upload success after returning to the same session clears only the unchanged draft',async()=>{
  for(const text of ['draft','new draft']){
    const f=pendingImageFixture({accept(){}});
    f.node('composer-input').value='draft';
    const send=f.actions.send(),data=f.state.data;
    selectSession(f.state,{id:'b'});selectSession(f.state,{id:'a'});f.state.data=data;
    f.node('composer-input').value=text;f.state.drafts.set('a',text);
    f.replies[0].resolve(uploadAck(f.calls[0].params));
    await send;
    assert.equal(f.state.pendingSubmissions.has('a'),false);
    assert.equal(f.node('composer-input').value,text==='draft'?'':text);
    assert.equal(f.state.drafts.get('a'),f.node('composer-input').value);
  }
});

test('a verified upload receipt stays authoritative when a concurrent retry times out or succeeds',async()=>{
  for(const duplicate of [true,false]){
    let accepted=0;
    const f=pendingImageFixture({accept(){accepted++;}});
    f.node('composer-input').value='draft';
    const send=f.actions.send(),data=f.state.data;
    selectSession(f.state,{id:'b'});selectSession(f.state,{id:'a'});f.state.data=data;
    const retry=f.actions.retrySubmission();
    f.replies[0].resolve(uploadAck(f.calls[0].params));await send;
    assert.equal(f.state.pendingSubmissions.has('a'),false);
    assert.equal(f.node('composer-input').value,'');
    f.node('composer-input').value='draft';
    if(duplicate)f.replies[1].resolve(uploadAck(f.calls[1].params));
    else f.replies[1].reject(Object.assign(Error('timeout'),{code:'timeout'}));
    await retry;
    assert.equal(accepted,1);
    assert.equal(f.node('composer-input').value,'draft');
    assert.equal(f.errors.length,0);
  }
});

test('an earlier rejection cannot clear an in-flight check after returning to the original session',async()=>{
  const f=pendingImageFixture({
    reject(){assert.fail('the latest attempt still owns the upload');},accept(){}});
  f.node('composer-input').value='draft';
  const send=f.actions.send(),data=f.state.data;
  selectSession(f.state,{id:'b'});selectSession(f.state,{id:'a'});f.state.data=data;
  const retry=f.actions.retrySubmission(),pending=f.state.pendingSubmissions.get('a');
  assert.deepEqual(f.calls[0],f.calls[1]);
  f.replies[0].reject(Object.assign(Error('rejected'),{data:{code:'image_upload_submit_rejected'}}));
  await send;
  assert.equal(f.state.pendingSubmissions.get('a'),pending);
  f.replies[1].resolve(uploadAck(f.calls[1].params));
  await retry;
  assert.equal(f.state.pendingSubmissions.has('a'),false);
});

test('generic numeric or submitting errors keep the original upload submission pinned',async()=>{
  for(const error of [
    Object.assign(Error('invalid params'),{code:-32602}),
    Object.assign(Error('not ready'),{code:-32000}),
    Object.assign(Error('submitting'),{code:-32002,data:{code:'image_upload_busy'}}),
  ]){
    const f=fixture(async()=>{throw error;},{readySources:()=>[{upload_id:'a1'}],accept(){assert.fail('must not accept');}});
    f.node('composer-input').value='original';
    await f.actions.send();
    assert.equal(f.state.pendingSubmissions.get('a').operation,f.calls[0].params.operation_id);
    assert.deepEqual(f.state.pendingSubmissions.get('a').params.images,[{upload_id:'a1'}]);
    await f.actions.retrySubmission();
    assert.deepEqual(f.calls[0],f.calls[1]);
    assert.equal(f.state.pendingSubmissions.get('a').hasUploads,true);
  }
});

test('foreign or mismatched upload ACK cannot project state or clear the frozen request',async()=>{
  for(const change of [
    ack=>{ack.session_id='foreign';},
    ack=>{ack.input.session_id='foreign';},
    ack=>{ack.input.operation_id=ACK_ID;},
    ack=>{ack.input.content='altered';},
    ack=>{ack.input.images.reverse();},
    ack=>{ack.input.images[0].source={path:'different.png'};},
    ack=>{ack.input.images[1].source={upload_id:'different-id'};},
    ack=>{ack.input.images[1].asset.sha256='b'.repeat(64);},
    ack=>{ack.input.images[1].asset.bytes++;},
    ack=>{ack.input.images[1].width++;},
    ack=>{ack.input.images[1].media_type='image/jpeg';},
  ]){
    let attempts=0,accepted=0;
    const f=fixture(async(_method,params)=>{
      const ack=uploadAck(params);
      // Even a valid ACK cannot set lifecycle data; reconciliation owns it.
      ack.state={session:{id:'foreign'},metadata:{lifecycle:'archived'}};
      if(++attempts===1)change(ack);
      return ack;
    },{readySources:()=>[{upload_id:'a1'}],accept(){accepted++;}});
    f.state.capabilities.add('session.input.images');
    f.state.info.image_input_limits={version:1,source:'workspace_path',formats:['image/png','image/jpeg']};
    f.node('composer-input').value='original';
    f.node('composer-images').value='safe.png';
    await f.actions.send();
    assert.equal(accepted,0);
    assert.deepEqual(f.state.data.session,{id:'a'});
    assert.equal(f.state.data.metadata.lifecycle,'active');
    assert.equal(f.state.pendingSubmissions.get('a').operation,f.calls[0].params.operation_id);
    assert.equal(f.refreshes.length,1);
    await f.actions.retrySubmission();
    assert.deepEqual(f.calls[0],f.calls[1]);
    assert.equal(accepted,1);
    assert.equal(f.state.pendingSubmissions.size,0);
    assert.equal(f.state.data.metadata.lifecycle,'active');
  }
});

test('only an uncertain image send adds a logout warning and a declined exit keeps the request',()=>{
  const f=fixture();
  const prompts=[];
  const decline=message=>{prompts.push(message);return false;};
  assert.equal(confirmLogout(f.state,false,decline),true);
  f.state.pendingSubmissions.set('text-only',{hasUploads:false});
  assert.equal(confirmLogout(f.state,false,decline),true);
  const pending=Object.freeze({hasUploads:true,operation:'same-operation',params:{images:[{upload_id:'same-upload'}]}});
  f.state.pendingSubmissions.set('other-session',pending);
  assert.equal(confirmLogout(f.state,false,decline),false);
  assert.equal(f.state.pendingSubmissions.get('other-session'),pending);
  assert.equal(prompts.length,1);
  assert.match(prompts[0],/先检查会话记录/);
});

const DOC_UPLOAD='56cb5d0b-54ab-4c71-8a5a-618cf6773cd4';
const DOC_ID='9d2ffcc4-b266-4a75-8a4e-03d8d6079914';
const DOCUMENT={document_id:DOC_ID,upload_id:DOC_UPLOAD,format:'pdf',media_type:'application/pdf',
  asset:{sha256:'f'.repeat(64),bytes:2048}};
function documentDraft(accept=()=>{}){
  return {readySources:()=>[{upload_id:DOC_UPLOAD}],accept,readyMetadata:()=>[Object.freeze({
    upload_id:DOC_UPLOAD,format:DOCUMENT.format,media_type:DOCUMENT.media_type,
    sha256:DOCUMENT.asset.sha256,bytes:DOCUMENT.asset.bytes,locallyInitiated:true,
  })]};
}




function pendingApproval(f){
  const record={id:'approval-1',status:'pending'};
  f.state.approvals=[record];f.state.data.pending_approval_id=record.id;
  return record;
}
test('approval acknowledges the stored decision without a duplicate write or stale list reopening it',async()=>{
  let resolve;
  const f=fixture(()=>new Promise(done=>{resolve=done;}));
  const record=pendingApproval(f);
  const mutation=f.state.approvalMutation;
  const submit=f.actions.decide(record.id,true,'approved');
  assert.match(f.node('approvals-status').textContent,/提交中/);
  f.actions.decide(record.id,false,'duplicate');
  assert.equal(f.calls.length,1);
  resolve({approval:{...record,status:'approved'},effective:true});
  await submit;
  assert.equal(f.state.approvals[0].status,'approved');
  assert.match(f.node('approvals-status').textContent,/已记录/);
  assert.equal(applyApprovalList(f.state,[record],mutation),false);
  f.actions.decide(record.id,true,'duplicate after acknowledgement');
  assert.equal(f.calls.length,1);
  assert.equal(f.refreshes.length,1);
});
test('approval failure blocks resubmission until a fresh read confirms the durable status',async()=>{
  const f=fixture(async()=>{throw Error('connection closed');});
  const record=pendingApproval(f);
  const mutation=f.state.approvalMutation;
  await f.actions.decide(record.id,true,'approved');
  assert.equal(f.errors[0].message,'connection closed');
  assert.equal(f.refreshes.length,1);
  assert.equal(applyApprovalList(f.state,[record],mutation),false);
  f.actions.decide(record.id,true,'duplicate before reconciliation');
  assert.equal(f.calls.length,1);
  assert.equal(applyApprovalList(f.state,[{...record,status:'denied'}],f.state.approvalMutation),true);
  assert.deepEqual(approvalChecks(f.state).get(record.id),{id:record.id,result:'denied'});
  f.actions.decide(record.id,true,'duplicate after terminal confirmation');
  assert.equal(f.calls.length,1);
});

for(const switchWhileInFlight of [false,true])test(`approval 503 survives A→B→A (in flight: ${switchWhileInFlight})`,async()=>{
  let reject;
  const f=fixture(()=>new Promise((_,fail)=>{reject=fail;}));
  f.state.workbench=true;f.state.workspaceId='workspace-1';
  const select=(id,workspace='workspace-1')=>{
    f.state.workspaceId=workspace;selectSession(f.state,{id});
    f.state.data={session:{id},metadata:{lifecycle:'active'},controls:{}};
    return pendingApproval(f);
  };
  const record=pendingApproval(f);
  const request=f.actions.decide(record.id,true,'first');
  const fail=()=>reject(Object.assign(Error('Core unavailable'),{status:503}));
  if(!switchWhileInFlight){fail();await request;}
  select('b');assert.equal(approvalChecks(f.state),undefined);
  select('a','workspace-2');assert.equal(approvalChecks(f.state),undefined);
  select('a');
  if(switchWhileInFlight){
    const mutation=f.state.approvalMutation;
    applyApprovalList(f.state,[record],mutation);
    await f.actions.decide(record.id,false,'while in flight');
    assert.equal(f.calls.length,1);
    fail();await request;
    assert.equal(applyApprovalList(f.state,[record],mutation),false);
  }
  await f.actions.decide(record.id,false,'before fresh read');
  assert.equal(f.calls.length,1);
  applyApprovalList(f.state,[record],f.state.approvalMutation);
  const retry=f.actions.decide(record.id,false,'after fresh read');
  assert.equal(f.calls.length,2);
  fail();await retry;
});

test('a missing approval summary never blocks a confirmed pending Deny',async()=>{
  const f=fixture(()=>({approval:{id:'pending',status:'denied',request:{opaque:'legacy details'}},effective:true}));
  f.state.capabilities.add('approval.window');f.state.data.pending_approval_id='pending';
  await f.actions.decide('pending',true,'cannot allow');
  assert.deepEqual(f.calls.map(call=>call.method),['approval.window'],'Allow re-reads the exact approval instead of deciding blind');
  await f.actions.decide('pending',false,'deny without opening details');
  assert.deepEqual(f.calls.slice(1),[{method:'approval.decide',params:{session_id:'a',approval_id:'pending',approved:false,reason:'deny without opening details',summary:true}}]);
  assert.deepEqual(f.state.approvals,[]);assert.deepEqual(f.errors,[]);
});


test('an allow click before the approvals list hydrates re-reads the exact approval and decides',async()=>{
  const record={id:'approval-1',status:'pending',source:'human',request:{tool:'command.execute'}};
  const f=fixture(async method=>{
    if(method==='approval.window')return {session_id:'a',approval:record};
    return {approval:{...record,status:'approved',updated_at:'2026-11-02T00:00:02Z'},effective:true};
  });
  f.state.capabilities.add('approval.window');
  f.state.approvals=[];f.state.data.pending_approval_id=record.id;
  const request=f.actions.decide(record.id,true,'early click');
  assert.match(f.node('approvals-status').textContent,/审批摘要尚未同步/,'the early click explains the bounded read instead of staying silent');
  await request;
  assert.deepEqual(f.calls.map(call=>call.method),['approval.window','approval.decide']);
  assert.deepEqual(f.calls[0].params,{session_id:'a',approval_id:record.id});
  assert.deepEqual(f.calls[1].params,{session_id:'a',approval_id:record.id,approved:true,reason:'early click',summary:true});
  assert.equal(f.state.approvals[0].status,'approved');
});

test('an early allow click without a matching summary is explained, never silently dropped',async()=>{
  const f=fixture();
  f.state.capabilities.add('approval.window');
  f.state.data.pending_approval_id='approval-1';f.state.approvals=[];
  await f.actions.decide('approval-1',true,'early click');
  assert.ok(!f.calls.some(call=>call.method==='approval.decide'),'Allow is never sent without a confirmed pending record');
  assert.match(f.node('approvals-status').textContent,/未收到该审批的最新状态/);
  assert.match(f.node('approvals-status').className,/is-error/);
});

test('a recorded approval clears a stale network-unreachable banner',async()=>{
  const f=fixture(()=>({approval:{id:'approval-1',status:'approved'},effective:true}));
  const record=pendingApproval(f);
  const chat=f.node('chat-status');
  chat.textContent='无法连接本地 Core（服务可能未运行或连接已断开）。请点右上角菜单「重新连接」，或重启 Core 后刷新页面重试。；没有自动重试。';
  await f.actions.decide(record.id,true,'ok');
  assert.equal(chat.textContent,'');
});

test('a successful decision leaves unrelated chat status untouched',async()=>{
  const f=fixture(()=>({approval:{id:'approval-1',status:'approved'},effective:true}));
  const record=pendingApproval(f);
  f.node('chat-status').textContent='已发送；本轮运行会继续。';
  await f.actions.decide(record.id,true,'ok');
  assert.equal(f.node('chat-status').textContent,'已发送；本轮运行会继续。');
});
