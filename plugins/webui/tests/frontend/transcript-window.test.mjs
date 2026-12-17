import test from 'node:test';
import assert from 'node:assert/strict';
import {createEvents} from '../../static/events.mjs';
import {createWorkspaceView} from '../../static/views/workspace.mjs';
import {formatLocalTime} from '../../static/time.mjs';
import {Node,doc,descendants} from './fake-dom.mjs';
import {createState,selectSession,acceptPreview,clearPreview,TRANSCRIPT_WINDOW,LIVE_EVENTS,LIVE_MESSAGES,HISTORY_MESSAGES,RETIRED_PREVIEW_LIMIT} from '../../static/state.mjs';

const base=9007199254740995n;
const seq=n=>String(base+BigInt(n));
const index=s=>Number(BigInt(s)-base);
function deferred(){let resolve;const promise=new Promise(r=>{resolve=r;});return {promise,resolve};}
function fixture(){
  const state=createState(),errors=[],requests=[],history=new Map();let head=10_000;
  state.authenticated=true;state.capabilities.add(TRANSCRIPT_WINDOW);selectSession(state,{id:'session-a'});
  const record=(n,m,size=0)=>({seq:seq(n),event_id:'e'+n,type:m?'model.response':'audit.note',
    ...(m?{message:{role:'assistant',content:(n+':').padEnd(size,'界')}}:{payload:{text:(n+':').padEnd(size,'界')}})});
  const page=(m,first,last,size)=>Array.from({length:Math.max(0,last-first+1)},(_,i)=>record(first+i,m,size));
  const oldPage=(boundary,m=true,size=0)=>{const first=Math.max(1,boundary-4);
    return {messages:page(m,first,boundary-1,size),prev_seq:seq(first),has_older:first>1,next_seq:seq(head)};};
  const rpc={async call(method,args){
    if(method==='session.state')return {session:{id:args.session_id},active_run_id:'run'};
    const m=method==='session.transcript',field=m?'messages':'events';requests.push([method,args]);
    if(args.before_seq){const boundary=index(args.before_seq);return history.get(args.before_seq)?.promise??oldPage(boundary);}
    const cursor=args.tail?head-5:index(args.after_seq);
    const end=Math.min(head,cursor+args.limit);
    return {[field]:page(m,cursor+1,end,2500),next_seq:seq(end),has_more:end<head,has_older:!!args.tail,prev_seq:seq(cursor+1)};
  }};
  return {state,errors,requests,history,oldPage,controller:createEvents({state,rpc,onChange(){},onError:e=>errors.push(e)}),advance:n=>{head=n;}};
}
const weight=map=>[...map.values()].reduce((n,row)=>n+JSON.stringify(row).length*3+128,0);

test('tail hydration skips 10k records; another 10k live events saturate bytes without losing cursor',async t=>{
  const f=fixture();await f.controller.reconcile();
  assert.equal(f.requests.length,2);assert.ok(f.requests.every(([,p])=>p.tail===true&&!('after_seq' in p)));
  assert.equal(f.state.eventCursor,seq(10_000));assert.equal(f.state.transcriptCursor,seq(10_000));
  assert.equal(f.state.messages.size,5);
  let heap;
  for(let n=10_100;n<=20_000;n+=100){
    f.advance(n);await f.controller.reconcile();
    assert.equal(f.state.eventCursor,seq(n));assert.equal(f.state.transcriptCursor,seq(n));
    assert.equal([...f.state.messages.keys()].at(-1),'e'+n);assert.equal([...f.state.events.keys()].at(-1),'e'+n);
    assert.ok(f.state.messages.size<=LIVE_MESSAGES.count&&weight(f.state.messages)<=LIVE_MESSAGES.bytes);
    assert.ok(f.state.events.size<LIVE_EVENTS.count&&weight(f.state.events)<=LIVE_EVENTS.bytes);
    assert.ok(acceptPreview(f.state,{session_id:'session-a',run_id:'run',step_id:'s'+n,attempt_id:'a',preview:{message:{content:'preview'}}}));clearPreview(f.state);
    if(n===12_000&&global.gc){global.gc();heap=process.memoryUsage().heapUsed;}
  }
  // Each synthetic row has a large, unique payload; retaining the entire run
  // would cost well over this allowance after the initial warm-up period.
  if(heap!==undefined){global.gc();const growth=process.memoryUsage().heapUsed-heap;t.diagnostic('post-GC heap growth after warmup: '+growth+' bytes');assert.ok(growth<12*1024*1024);}
  else t.diagnostic('Run with --expose-gc for the heap plateau assertion.');
  for(let n=0;n<RETIRED_PREVIEW_LIMIT+500;n++){
    assert.ok(acceptPreview(f.state,{session_id:'session-a',run_id:'run',step_id:'retired'+n,attempt_id:'a',preview:{message:{content:'preview'}}}));clearPreview(f.state);
  }
  assert.ok(f.state.retiredPreviewKeys.size<=RETIRED_PREVIEW_LIMIT);assert.deepEqual(f.errors,[]);
});

test('old pages extend one bounded archive with exclusive cursors and ignore stale responses',async()=>{
  const f=fixture();await f.controller.reconcile();
  const first=f.state.messages.values().next().value.seq;
  const pending=deferred();f.history.set(first,pending);
  const started=f.controller.loadOlder();await f.controller.loadOlder();
  assert.equal(f.requests.filter(([,p])=>p.before_seq).length,1);
  f.advance(10_500);await f.controller.reconcile();
  assert.equal(f.state.transcriptCursor,seq(10_500));assert.equal(f.state.timeline.archive,null);
  pending.resolve(f.oldPage(index(first)));await started;
  const archive=f.state.timeline.archive;
  assert.deepEqual([...archive.messages.values()].map(v=>index(v.seq)),[9992,9993,9994,9995]);
  assert.equal(archive.before,seq(9992));assert.equal(archive.after,null);
  assert.equal(f.state.transcriptCursor,seq(10_500));
  f.advance(10_900);await f.controller.reconcile();assert.equal(f.state.timeline.archive,archive);
  await f.controller.loadOlder();
  assert.deepEqual([...f.state.timeline.archive.messages.values()].map(v=>index(v.seq)),[9988,9989,9990,9991,9992,9993,9994,9995]);
  assert.equal(f.state.timeline.archive.before,seq(9988));
  const stale=deferred();f.history.set(seq(9988),stale);
  const step=f.controller.loadOlder();f.controller.showLatest();stale.resolve(f.oldPage(9988));await step;
  assert.equal(f.state.timeline.archive,null);assert.equal(f.state.timeline.request,null);
  const newBoundary=f.state.messages.values().next().value.seq;
  const obsolete=deferred();f.history.set(newBoundary,obsolete);
  const next=f.controller.loadOlder();selectSession(f.state,{id:'session-b'});
  obsolete.resolve(f.oldPage(index(newBoundary)));await next;
  assert.equal(f.state.timeline.archive,null);assert.equal(f.state.messages.size,0);
  await f.controller.reconcile();assert.equal(f.state.transcriptCursor,seq(10_900));assert.deepEqual(f.errors,[]);
});
test('legacy Core catches up a 100+ record backlog slowly, then continues receiving live messages',async()=>{
  const state=createState();state.authenticated=true;selectSession(state,{id:'legacy'});
  let now=0,head=301;
  const reads=[];
  const controller=createEvents({state,clock:{Date:{now:()=>now}},rpc:{async call(method,args){
    if(method==='session.state')return {session:{id:'legacy'}};
    reads.push([method,args]);
    const start=Number(args.after_seq),end=Math.min(head,start+args.limit),events=method==='session.events';
    return {[events?'events':'messages']:Array.from({length:end-start},(_,i)=>({seq:String(start+i+1),event_id:'evt'+(start+i+1)})),
      next_seq:String(end),...events?{}:{has_more:end<head}};
  }},onChange(){},onError:e=>assert.fail(e)});
  for(const [time,end] of [[0,100],[5000,200],[10000,300],[15000,301]]){
    now=time;const before=reads.length;await controller.reconcile();
    assert.equal(reads.length,before+2);
    assert.equal(state.eventCursor,String(end));assert.equal(state.transcriptCursor,String(end));
    assert.ok(state.messages.size<=LIVE_MESSAGES.count&&state.events.size<=LIVE_EVENTS.count);
    assert.ok(weight(state.messages)<=LIVE_MESSAGES.bytes&&weight(state.events)<=LIVE_EVENTS.bytes);
    if(end<head){now+=4999;await controller.reconcile();assert.equal(reads.length,before+2);}
  }
  const before=reads.length;await controller.loadOlder();assert.equal(reads.length,before);
  assert.ok(reads.every(([,p])=>!p.tail&&!p.before_seq&&p.limit===100));
  assert.equal(state.timeline.legacyLimited,true);
  head++;await controller.reconcile();
  assert.equal(state.eventCursor,'302');assert.equal(state.transcriptCursor,'302');assert.ok(state.messages.has('evt302'));
});

test('history navigation jumps to earliest and back to latest without page buttons',async t=>{
  const nodes=new Map(),node=id=>{
    if(!nodes.has(id))nodes.set(id,Object.assign(new Node('div'),{id,scrollTop:0,scrollHeight:0,clientHeight:0}));
    return nodes.get(id);
  };
  let nav;
  const scroller=node('conversation-scroll');scroller.parentNode={insertBefore:n=>{nav=n;}};
  const previous=Object.getOwnPropertyDescriptor(globalThis,'document');
  Object.defineProperty(globalThis,'document',{configurable:true,value:{...doc,getElementById:node,querySelectorAll:()=>[]}});
  t.after(()=>{if(previous)Object.defineProperty(globalThis,'document',previous);else delete globalThis.document;});
  const state=createState();state.authenticated=true;state.capabilities.add(TRANSCRIPT_WINDOW);selectSession(state,{id:'s'});
  const record=(n,calls=0)=>({seq:String(n),event_id:'m'+n,type:'model.response',created_at:`2026-11-24T10:46:0${n}Z`,message:{role:'assistant',content:'reply '+n,
    tool_calls:Array.from({length:calls},(_,i)=>({id:`call-${n}-${i}`,function:{name:'test',arguments:'{}'},display_description:`call-${n}-${i}`}))}});
  const dense=Array.from({length:5},(_,i)=>record(i+2,64)),requests=[];
  let view;
  const controller=createEvents({state,rpc:{async call(method,args){
    if(method==='session.state')return {session:{id:'s'}};
    if(method==='session.events')return {events:[],next_seq:'7'};
    if(args.tail)return {messages:[record(7)],next_seq:'7',prev_seq:'7',has_older:true};
    if(args.before_seq){requests.push(args.before_seq);return args.before_seq==='7'?{messages:dense,prev_seq:'2',has_older:true}:{messages:[record(1)],prev_seq:'1',has_older:false};}
    throw Error('unexpected '+JSON.stringify(args));
  }},onChange:()=>view.render(),onError:e=>assert.fail(e)});
  view=createWorkspaceView(state,()=>{},null,null,{loadOlder:controller.loadOlder,loadNewer:controller.loadNewer,loadEarliest:controller.loadEarliest,showLatest:controller.showLatest});
  await controller.reconcile();
  const [earliest,latest,notice]=nav.children,transcript=node('transcript-list');
  assert.match(earliest.className,/(^|\s)history-nav-button(\s|$)/);
  assert.match(earliest.className,/(^|\s)history-earliest(\s|$)/);
  assert.match(latest.className,/(^|\s)history-nav-button(\s|$)/);
  assert.match(latest.className,/(^|\s)history-latest(\s|$)/);
  assert.equal(earliest.getAttribute('aria-controls'),'transcript-list');
  assert.equal(latest.getAttribute('aria-controls'),'transcript-list');
  assert.equal(earliest.getAttribute('aria-label'),'回到最早');
  assert.equal(latest.getAttribute('aria-label'),'回到最新');
  assert.equal(earliest.children[0].tagName,'SVG');
  assert.equal(latest.children[0].tagName,'SVG');
  assert.equal(earliest.children[1].textContent,'回到最早');
  assert.equal(latest.children[1].textContent,'回到最新');
  assert.equal(earliest.hidden,false);
  assert.equal(latest.hidden,true);
  assert.equal(earliest.getAttribute('aria-disabled'),'false');
  assert.equal(notice.dataset.level,'quiet');
  await earliest.onclick();
  await new Promise(resolve=>setImmediate(resolve));
  assert.deepEqual(requests,['7','2']);
  assert.equal(state.timeline.archive.before,null);
  assert.equal(earliest.getAttribute('aria-disabled'),'true');
  assert.equal(latest.hidden,false,'jump to latest appears while viewing earliest');
  assert.match(transcript.textContent,/reply 1/);
  assert.equal(descendants(transcript).filter(row=>row.className.includes('tool-card')).length,0,'folded tool calls stay unmaterialized');
  latest.onclick();
  assert.match(transcript.textContent,/reply 7/);
  assert.doesNotMatch(transcript.textContent,/reply 1/);
  assert.equal(state.timeline.archive,null);
  assert.equal(latest.hidden,true);
  assert.equal(earliest.getAttribute('aria-disabled'),'false');
});
test('completed model steps replace live thinking with a closed, reopenable transcript card',async t=>{
  const nodes=new Map([['live-reasoning',doc.createElement('details')],['preview-reasoning',doc.createElement('pre')]]);
  const node=id=>{if(!nodes.has(id))nodes.set(id,doc.createElement('div'));return nodes.get(id);};
  const live=node('live-reasoning'),thought=node('preview-reasoning'),scroller=node('conversation-scroll');
  const summary=doc.createElement('summary');live.append(summary,thought);
  const document={...doc,getElementById:node,querySelectorAll:()=>[],activeElement:null};
  const old=Object.getOwnPropertyDescriptor(globalThis,'document');
  Object.defineProperty(globalThis,'document',{configurable:true,value:document});
  t.after(()=>{if(old)Object.defineProperty(globalThis,'document',old);else delete globalThis.document;});
  scroller.focus=options=>{assert.equal(options.preventScroll,true);document.activeElement=scroller;};

  const state=createState();state.authenticated=true;state.capabilities.add(TRANSCRIPT_WINDOW);selectSession(state,{id:'s'});
  const view=createWorkspaceView(state,()=>{}),record=(seq,props)=>({seq:String(seq),type:'model.response',event_id:'m'+seq,message:{role:'assistant',...props}});
  const records=[],events=[];
  const frame={session_id:'s',run_id:'run',step_id:'step',attempt_id:'attempt',preview:{message:{reasoning_content:'流式思考'}}};
  const controller=createEvents({state,rpc:{async call(method,args){
    if(method==='session.state')return {session:{id:'s'},active_run_id:'run'};
    const isTranscript=method==='session.transcript';
    assert.ok(isTranscript||method==='session.events',method);
    const batch=isTranscript?records:events;
    return {[isTranscript?'messages':'events']:batch.slice(Number(args.after_seq??0)),next_seq:String(batch.length),has_older:false};
  }},onChange:()=>view.render(),onError:error=>assert.fail(error)});
  await controller.reconcile();
  assert.ok(acceptPreview(state,frame));view.render();
  assert.equal(live.open,true);assert.equal(live.hidden,false);assert.equal(thought.textContent,'流式思考');
  assert.equal(node('preview-text').hidden,true,'thinking alone is visible without a reply');
  document.activeElement=summary;
  const durable=record(1,{reasoning_content:'持久思考'});
  records.push(durable);events.push({seq:durable.seq,event_id:durable.event_id,type:durable.type,payload:{run_id:frame.run_id,step_id:frame.step_id}});
  await controller.reconcile();
  assert.equal(state.data.active_run_id,'run','the model step ends even if the run continues');
  assert.equal(node('preview-box').hidden,true);assert.equal(live.open,false);assert.equal(thought.textContent,'');
  assert.equal(document.activeElement,scroller);
  const folds=()=>descendants(node('transcript-list')).filter(child=>child.tagName==='DETAILS');
  const [fold]=folds();
  assert.ok(fold);assert.ok(!fold.open);assert.equal(fold.children[0].tagName,'SUMMARY');
  assert.equal(fold.children[1].className,'msg-head reasoning-meta');
  const body=fold.children[2];assert.equal(body.textContent,'持久思考');assert.equal(body.getAttribute('tabindex'),'0');
  fold.open=true;body.scrollHeight=400;fold.dispatch('toggle');assert.equal(body.scrollTop,400);
  records.push(record(2,{content:'后续答案'}));await controller.reconcile();
  assert.equal(folds()[0],fold);assert.equal(fold.open,true,'reconciliation must preserve a reopened transcript card');
});

test('compatibility notices independently use only durable main responses for the observed run',async t=>{
  const nodes=new Map(),node=id=>{
    if(!nodes.has(id))nodes.set(id,Object.assign(new Node('div'),{id,scrollTop:0,scrollHeight:0,clientHeight:0}));
    return nodes.get(id);
  };
  node('conversation-scroll').parentNode={insertBefore(){}};
  const previous=Object.getOwnPropertyDescriptor(globalThis,'document');
  Object.defineProperty(globalThis,'document',{configurable:true,value:{...doc,getElementById:node,querySelectorAll:()=>[]}});
  t.after(()=>{if(previous)Object.defineProperty(globalThis,'document',previous);else delete globalThis.document;});

  const state=createState();state.authenticated=true;state.capabilities.add(TRANSCRIPT_WINDOW);
  selectSession(state,{id:'s'});
  const records=[],reads=[];
  let active='run',firstVisible=0;
  const view=createWorkspaceView(state,()=>{}),notice=node('responses-reasoning-compat-notice');
  const anthropicNotice=node('anthropic-thinking-compat-notice');
  const assertHidden=notice=>{assert.equal(notice.hidden,true);assert.equal(notice.textContent,'');};
  const controller=createEvents({state,rpc:{async call(method,args){
    if(method==='session.state')return {session:{id:'s'},active_run_id:active,runs:[{id:'run',status:'completed'}]};
    reads.push([method,args]);
    const next=String(records.length);
    if(method==='session.transcript')return {messages:[],next_seq:next,has_older:false};
    assert.equal(method,'session.events');
    return {events:records.slice(args.tail?firstVisible:Number(args.after_seq)),next_seq:next,has_more:false};
  }},onChange:()=>view.render(),onError:e=>assert.fail(e)});
  const add=(type,overrides={},session_id='s')=>{
    const seq=String(records.length+1);
    records.push({type,session_id,seq,event_id:'event-'+seq,payload:{purpose:'main',run_id:'run',step_id:'step',...overrides}});
  };
  const responses={responses_reasoning_compat:'missing_encrypted_content',reasoning_content:'private-reasoning',encrypted_content:'private-ciphertext'};
  const anthropic={anthropic_thinking_compat:'missing_signature',thinking:'private-thinking',signature:'private-signature',data:'private-redacted-thinking'};
  const metadata={...responses,...anthropic};
  add('model.failed',{metadata});
  add('model.response',{purpose:'auto_approval',metadata});
  add('model.response',{run_id:'old-run',metadata});
  add('model.response',{metadata},'other-session');
  add('model.response',{metadata:{responses_reasoning_compat:'private-unknown-mode',anthropic_thinking_compat:'private-unknown-mode'}});
  await controller.reconcile();
  assertHidden(notice);assertHidden(anthropicNotice);

  assert.equal(acceptPreview(state,{session_id:'s',run_id:'run',step_id:'pending-step',attempt_id:'retry',preview:{message:{role:'assistant',content:'draft'},metadata}}),true);
  view.render();assertHidden(notice);assertHidden(anthropicNotice);
  add('model.response',{step_id:'pending-step',metadata:anthropic});
  await controller.reconcile();
  assertHidden(notice);
  const expectedAnthropic='思考兼容：上游未返回 Anthropic 思考签名。已按此模型的显式兼容设置允许用空签名回放思考；空签名不是有效签名。';
  assert.equal(anthropicNotice.hidden,false);assert.equal(anthropicNotice.textContent,expectedAnthropic);
  add('model.response',{step_id:'responses-step',metadata:responses});
  await controller.reconcile();
  const expected='推理兼容：上游未返回加密推理数据。已按显式兼容模式保留原推理条目，供同一模型后续续接；这不等同于加密续接。';
  assert.equal(notice.hidden,false);assert.equal(notice.textContent,expected);assert.equal(state.preview,null);
  add('progress.reminder');
  add('model.response',{step_id:'more',metadata});
  add('model.response',{step_id:'final'});
  await controller.reconcile();await controller.reconcile();
  assert.equal(notice.textContent,expected);assert.equal(anthropicNotice.textContent,expectedAnthropic);
  assert.equal(state.events.size,records.length);

  active=null;selectSession(state,{id:'s'});view.render();assertHidden(notice);assertHidden(anthropicNotice);
  const priorReads=reads.length;await controller.reconcile();
  assert.ok(reads.slice(priorReads).some(([method,args])=>method==='session.events'&&args.tail));
  assert.equal(notice.hidden,false);assert.equal(notice.textContent,expected);
  assert.equal(anthropicNotice.hidden,false);assert.equal(anthropicNotice.textContent,expectedAnthropic);
  active='unmarked-run';await controller.reconcile();
  assertHidden(notice);assertHidden(anthropicNotice);

  active=null;firstVisible=records.length-1;selectSession(state,{id:'s'});
  await controller.reconcile();
  assertHidden(notice);assertHidden(anthropicNotice);
});

test('late transcript patches merge in sequence without moving live or open history cursors',async()=>{
  const state=createState();state.authenticated=true;state.capabilities.add(TRANSCRIPT_WINDOW);selectSession(state,{id:'s'});
  const row=n=>({seq:String(n),event_id:'evt'+n}),historyRequests=[],errors=[];
  let response={messages:[row(101)],next_seq:'101',late_messages:[row(85),row(94),row(98)],late_messages_truncated:true};
  const controller=createEvents({state,rpc:{async call(method,args){
    if(method==='session.state')return {session:{id:'s'}};
    if(method==='session.events')return {events:[],next_seq:'101'};
    if(args.tail)return {messages:[row(98)],next_seq:'100',prev_seq:'92',has_older:true};
    if(args.before_seq){historyRequests.push(args.before_seq);return {messages:[row(85)],prev_seq:'85',has_older:false};}
    return response;
  }},onChange(){},onError:e=>errors.push(e)});
  await controller.reconcile();await controller.loadOlder();
  const archive=state.timeline.archive;
  assert.deepEqual(historyRequests,['92']);
  await controller.reconcile();
  assert.equal(state.timeline.archive,archive);assert.deepEqual([...archive.messages.keys()],['evt85']);
  assert.equal(archive.before,null);assert.equal(archive.after,null);
  assert.deepEqual([...state.messages.keys()].sort(),['evt101','evt94','evt98']);
  assert.equal(state.transcriptCursor,'101');assert.equal(state.timeline.liveBefore,'92');assert.equal(state.timeline.lateLimited,true);
  response={messages:[],next_seq:'101',late_messages:[row(94)]};await controller.reconcile();
  assert.equal(state.messages.size,3);assert.equal(state.transcriptCursor,'101');
  response={messages:[],next_seq:'101',late_messages:[row(102)]};await controller.reconcile();
  assert.equal(state.messages.size,3);assert.match(errors[0]?.message,/游标范围/);
});
test('malformed or foreign historical results leave the archive and live cursor untouched',async()=>{
  const f=fixture();await f.controller.reconcile();
  const first=f.state.messages.values().next().value.seq;
  const bad=deferred();f.history.set(first,bad);
  const pending=f.controller.loadOlder();
  bad.resolve({...f.oldPage(index(first)),session_id:'other-session'});await pending;
  assert.match(f.state.timeline.error,/请重试/);assert.equal(f.state.timeline.archive,null);
  assert.equal(f.state.transcriptCursor,seq(10_000));
  f.history.delete(first);await f.controller.loadOlder();
  assert.equal(f.state.timeline.archive.before,seq(9992));assert.equal(f.state.timeline.error,'');
});
function longFixture(){
  const base=1000,seq=n=>String(n),index=s=>Number(s);
  const head=1000,state=createState(),errors=[],deferredAfter=new Map();
  state.authenticated=true;state.capabilities.add(TRANSCRIPT_WINDOW);selectSession(state,{id:'s'});
  const record=n=>({seq:seq(n),event_id:'m'+n,type:'model.response',message:{role:'assistant',content:'reply '+n}});
  const page=(first,last)=>Array.from({length:Math.max(0,last-first+1)},(_,i)=>record(first+i));
  const rpc={async call(method,args){
    if(method==='session.state')return {session:{id:'s'}};
    if(method==='session.events')return {events:[],next_seq:String(head)};
    if(method!=='session.transcript')throw Error('unexpected '+method);
    const m=method==='session.transcript';
    if(args.tail)return {messages:page(head-4,head),prev_seq:String(head-4),has_older:true,next_seq:String(head)};
    if(args.before_seq){
      if(deferredAfter.has('before:'+args.before_seq))return deferredAfter.get('before:'+args.before_seq).promise;
      const boundary=index(args.before_seq),first=Math.max(1,boundary-100);
      return {messages:page(first,boundary-1),prev_seq:String(first),has_older:first>1,next_seq:String(head)};
    }
    if(args.after_seq){
      if(deferredAfter.has('after:'+args.after_seq))return deferredAfter.get('after:'+args.after_seq).promise;
      const after=index(args.after_seq),last=Math.min(head,after+100);
      return {messages:page(after+1,last),next_seq:String(last),has_more:last<head};
    }
    throw Error('unexpected transcript args');
  }};
  const controller=createEvents({state,rpc,onChange(){},onError:e=>errors.push(e)});
  return {state,errors,controller,deferredAfter,record,page};
}

test('loadNewer refills a trimmed archive gap, retries failures, and showLatest discards stale work',async()=>{
  const f=longFixture();await f.controller.reconcile();
  const pagesToTrim=Math.floor(HISTORY_MESSAGES.count/100)+1;
  for(let i=0;i<pagesToTrim;i++)await f.controller.loadOlder();
  let archive=f.state.timeline.archive;
  assert.equal(archive.messages.size,HISTORY_MESSAGES.count);
  assert.equal(archive.after,'895','trimmed newest history opens a refill gap');
  assert.equal(archive.before,'96');
  const failed=deferred();f.deferredAfter.set('after:895',failed);
  const step=f.controller.loadNewer();
  failed.resolve({...f.page(896,1000),session_id:'other-session'});await step;
  assert.match(f.state.timeline.error,/请重试/);
  assert.equal(f.state.timeline.archive,archive);
  f.deferredAfter.delete('after:895');
  await f.controller.loadNewer();
  archive=f.state.timeline.archive;
  assert.equal(f.state.timeline.error,'');
  assert.equal(archive.after,null,'archive is contiguous with the live tail again');
  assert.equal(archive.before,'196','oldest side was trimmed to keep the newest '+HISTORY_MESSAGES.count+' rows');
  assert.equal(archive.messages.size,HISTORY_MESSAGES.count);
  assert.equal(f.state.messages.size,5,'live tail remains independent of the archive window');
  // Create another gap, then cancel the in-flight newer page with showLatest.
  await f.controller.loadOlder();
  assert.equal(f.state.timeline.archive.after,'895');
  const stale=deferred();f.deferredAfter.set('after:895',stale);
  const inflight=f.controller.loadNewer();
  f.controller.showLatest();
  stale.resolve(f.page(896,1000));await inflight;
  assert.equal(f.state.timeline.archive,null);
  assert.equal(f.state.timeline.request,null);
  assert.deepEqual(f.errors,[]);
});

test('loadEarliest walks bounded pages to the true start and keeps the archive bounded',async()=>{
  const f=longFixture();await f.controller.reconcile();
  await f.controller.loadEarliest();
  const archive=f.state.timeline.archive;
  assert.equal(archive.before,null);
  assert.equal(archive.after,String(HISTORY_MESSAGES.count));
  assert.equal(archive.messages.size,HISTORY_MESSAGES.count);
  const seqs=[...archive.messages.values()].map(row=>Number(row.seq)).sort((a,b)=>a-b);
  assert.equal(seqs[0],1);assert.equal(seqs.at(-1),HISTORY_MESSAGES.count);
  assert.deepEqual(f.errors,[]);
  f.controller.showLatest();
  assert.equal(f.state.timeline.archive,null);
});

test('live retention trimming while the first older page is pending opens the archive gap instead of dropping rows',async()=>{
  const f=fixture();await f.controller.reconcile();
  const before=f.state.messages.values().next().value.seq;
  const pending=deferred();f.history.set(before,pending);
  const loading=f.controller.loadOlder();
  f.advance(10_900);await f.controller.reconcile();
  assert.ok(f.state.timeline.liveBefore!==before,'live retention advanced while the older page was pending');
  pending.resolve(f.oldPage(index(before)));await loading;
  const archive=f.state.timeline.archive;
  assert.ok(archive);
  assert.equal(archive.after,seq(9995),'newly created archive marks the trimmed live boundary as a gap');
  assert.equal(archive.before,seq(9992));
  assert.deepEqual(f.errors,[]);
});

test('live retention trimming during loadEarliest also exposes a refill gap',async()=>{
  const f=fixture();await f.controller.reconcile();
  const before=f.state.messages.values().next().value.seq;
  const pending=deferred();f.history.set(before,pending);
  const loading=f.controller.loadEarliest();
  f.advance(10_900);await f.controller.reconcile();
  assert.ok(f.state.timeline.liveBefore!==before);
  const page=f.oldPage(index(before));page.has_older=false;
  pending.resolve(page);await loading;
  const archive=f.state.timeline.archive;
  assert.ok(archive);
  assert.equal(archive.after,seq(9995));
  assert.equal(archive.before,null,'the single page reached the true start');
  assert.deepEqual(f.errors,[]);
});

test('later older pages on an existing contiguous archive do not synthesize a false gap',async()=>{
  const state=createState();state.authenticated=true;state.capabilities.add(TRANSCRIPT_WINDOW);selectSession(state,{id:'s'});
  const message=n=>({seq:String(n),event_id:'m'+n,type:'model.response',message:{role:'assistant',content:'reply '+n}});
  const page=(first,last)=>Array.from({length:last-first+1},(_,i)=>message(first+i));
  const rpc={async call(method,args){
    if(method==='session.state')return {session:{id:'s'}};
    if(method==='session.events')return {events:[],next_seq:args.after_seq??'0'};
    if(method!=='session.transcript')throw Error('unexpected '+method);
    if(args.tail)return {messages:page(100,101),prev_seq:'100',has_older:true,next_seq:'101'};
    if(args.before_seq==='100')return {messages:page(90,99),prev_seq:'90',has_older:true,next_seq:'101'};
    if(args.before_seq==='90')return {messages:page(80,89),prev_seq:'80',has_older:true,next_seq:'101'};
    throw Error('unexpected cursor');
  }};
  const controller=createEvents({state,rpc,onChange(){},onError:e=>assert.fail(e)});
  await controller.reconcile();
  await controller.loadOlder();
  assert.equal(state.timeline.archive.after,null);
  await controller.loadOlder();
  assert.equal(state.timeline.archive.before,'80');
  assert.equal(state.timeline.archive.after,null,'contiguous archive stays contiguous as older pages extend it');
});

test('a stale newer snapshot with has_more=false cannot close a gap below the live floor',async()=>{
  const state=createState();state.authenticated=true;state.capabilities.add(TRANSCRIPT_WINDOW);selectSession(state,{id:'s'});
  const message=n=>({seq:String(n),event_id:'m'+n,type:'model.response',message:{role:'assistant',content:'reply '+n}});
  let reply=null;
  const rpc={async call(method,args){
    if(method==='session.state')return {session:{id:'s'}};
    if(method==='session.events')return {events:[],next_seq:args.after_seq??'0'};
    if(method!=='session.transcript')throw Error('unexpected '+method);
    if(args.tail)return {messages:[message(100),message(101)],prev_seq:'100',has_older:true,next_seq:'101'};
    if(args.after_seq)return reply;
    throw Error('unexpected cursor '+JSON.stringify(args));
  }};
  const controller=createEvents({state,rpc,onChange(){},onError:e=>assert.fail(e)});
  await controller.reconcile();
  assert.equal(state.timeline.liveBefore,'100');
  state.timeline.archive={messages:new Map([[ 'm80',message(80) ]]),before:null,after:'80'};
  reply={messages:[message(81),message(82),message(83),message(84),message(85),message(86),message(87),message(88),message(89),message(90)],next_seq:'90',has_more:true};
  await controller.loadNewer();
  assert.equal(state.timeline.archive.after,'90','page ended before live floor: gap remains');
  reply={messages:[message(91),message(92),message(93),message(94),message(95)],next_seq:'95',has_more:false};
  await controller.loadNewer();
  assert.equal(state.timeline.archive.after,'95','stale has_more=false snapshot still leaves 96..99 missing');
  const seqs=[...state.timeline.archive.messages.values()].map(row=>Number(row.seq));
  assert.deepEqual(seqs,[80,81,82,83,84,85,86,87,88,89,90,91,92,93,94,95]);
  reply={messages:[message(96),message(97),message(98),message(99)],next_seq:'99',has_more:false};
  await controller.loadNewer();
  assert.equal(state.timeline.archive.after,null,'reaches the live floor and closes the gap');
  assert.equal(state.timeline.archive.messages.size,20);
});
