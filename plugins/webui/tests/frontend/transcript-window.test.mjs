import test from 'node:test';
import assert from 'node:assert/strict';
import {createEvents} from '../../static/events.mjs';
import {createWorkspaceView} from '../../static/views/workspace.mjs';
import {formatLocalTime} from '../../static/time.mjs';
import {Node,doc,descendants} from './fake-dom.mjs';
import {createState,selectSession,acceptPreview,clearPreview,TRANSCRIPT_WINDOW,LIVE_EVENTS,LIVE_MESSAGES} from '../../static/state.mjs';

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
  for(let n=0;n<500;n++){
    assert.ok(acceptPreview(f.state,{session_id:'session-a',run_id:'run',step_id:'retired'+n,attempt_id:'a',preview:{message:{content:'preview'}}}));clearPreview(f.state);
  }
  assert.ok(f.state.retiredPreviewKeys.size<=256);assert.deepEqual(f.errors,[]);
});

test('old pages use exclusive cursors and do not race live reconciliation or session generations',async()=>{
  const f=fixture();await f.controller.reconcile();
  const first=f.state.messages.values().next().value.seq;
  const pending=deferred();f.history.set(first,pending);
  const started=f.controller.loadOlder();await f.controller.loadOlder();
  assert.equal(f.requests.filter(([,p])=>p.before_seq).length,1);
  f.advance(10_500);await f.controller.reconcile();
  assert.equal(f.state.transcriptCursor,seq(10_500));assert.equal(f.state.timeline.older,null);
  pending.resolve(f.oldPage(index(first)));await started;
  const older=f.state.timeline.older;
  assert.deepEqual([...older.messages.values()].map(v=>index(v.seq)),[9992,9993,9994,9995]);
  assert.equal(older.before,seq(9992));assert.equal(f.state.transcriptCursor,seq(10_500));
  f.advance(10_900);await f.controller.reconcile();assert.equal(f.state.timeline.older,older);
  const stale=deferred();f.history.set(older.before,stale);
  const step=f.controller.loadOlder();f.controller.showLatest();stale.resolve(f.oldPage(index(older.before)));await step;
  assert.equal(f.state.timeline.older,null);assert.equal(f.state.timeline.request,null);
  const newBoundary=f.state.messages.values().next().value.seq;
  const obsolete=deferred();f.history.set(newBoundary,obsolete);
  const next=f.controller.loadOlder();selectSession(f.state,{id:'session-b'});
  obsolete.resolve(f.oldPage(index(newBoundary)));await next;
  assert.equal(f.state.timeline.older,null);assert.equal(f.state.messages.size,0);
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

test('More history browses all 5×64 tool cards in an oversized transcript page before requesting another page',async t=>{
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
    requests.push(args.before_seq);
    return args.before_seq==='7'?{messages:dense,prev_seq:'2',has_older:true}:{messages:[record(1)],has_older:false};
  }},onChange:()=>view.render(),onError:e=>assert.fail(e)});
  view=createWorkspaceView(state,()=>{},null,null,{loadOlder:controller.loadOlder,loadNewer:controller.loadNewer,showLatest:controller.showLatest});
  await controller.reconcile();
  const [older,newer,latest,notice]=nav.children,transcript=node('transcript-list');
  assert.match(older.className,/(^|\s)history-nav-button(\s|$)/);
  assert.match(older.className,/(^|\s)history-older(\s|$)/);
  assert.match(newer.className,/(^|\s)history-nav-button(\s|$)/);
  assert.match(newer.className,/(^|\s)history-newer(\s|$)/);
  assert.match(latest.className,/(^|\s)history-nav-button(\s|$)/);
  assert.match(latest.className,/(^|\s)history-latest(\s|$)/);
  assert.equal(older.getAttribute('aria-controls'),'transcript-list');
  assert.equal(newer.getAttribute('aria-controls'),'transcript-list');
  assert.equal(latest.getAttribute('aria-controls'),'transcript-list');
  assert.equal(older.getAttribute('aria-label'),'上一页（更早消息）');
  assert.equal(newer.getAttribute('aria-label'),'下一页（较新消息）');
  assert.equal(latest.getAttribute('aria-label'),'回到最新');
  assert.equal(older.children[0].tagName,'SVG');
  assert.equal(newer.children[0].tagName,'SVG');
  assert.equal(latest.children[0].tagName,'SVG');
  assert.equal(newer.hidden,true,'next-page button stays hidden on the live window');
  assert.equal(notice.dataset.level,'quiet');
  assert.equal(nav.hidden,false);await older.onclick();assert.deepEqual(requests,['7']);
  assert.equal(newer.hidden,false,'next-page button appears on historical pages');
  assert.equal(newer.getAttribute('aria-disabled'),'false');
  assert.equal(transcript.children.length,300);
  const findCalls=()=>transcript.children.filter(row=>row.className.includes('tool-card')).map(row=>{
    const nodes=descendants(row);
    return [nodes.find(child=>child.tagName==='H3').textContent,nodes.find(child=>child.className==='badge').textContent];
  });
  const newerCalls=findCalls();await older.onclick();
  assert.equal(transcript.children.length,25);assert.deepEqual(requests,['7']);
  const expected=dense.flatMap(row=>row.message.tool_calls.map(call=>[call.id,`调用记录 · 序号 ${row.seq} · ${formatLocalTime(row.created_at)}`]));
  assert.deepEqual([...findCalls(),...newerCalls],expected);
  await older.onclick();assert.deepEqual(requests,['7','2']);assert.match(transcript.textContent,/reply 1/);
  assert.equal(older.getAttribute('aria-disabled'),'true');assert.equal(newer.getAttribute('aria-disabled'),'false');assert.equal(notice.dataset.level,'info');
  // Stepping forward one page at a time reverses both server pages and local slices without jumping straight to live.
  await newer.onclick();assert.deepEqual(requests,['7','2','7']);assert.equal(transcript.children.length,25);
  await newer.onclick();assert.deepEqual(requests,['7','2','7']);assert.equal(transcript.children.length,300);
  assert.equal(older.getAttribute('aria-disabled'),'false');
  // Stepping backward again and clicking latest jumps directly to the live tail.
  await older.onclick();assert.equal(transcript.children.length,25);
  latest.onclick();assert.match(transcript.textContent,/reply 7/);assert.equal(newer.hidden,true);assert.equal(notice.dataset.level,'quiet');
  // Stepping forward from page 1 returns to live at the top of a tall viewport instead of snapping to bottom.
  scroller.scrollHeight=2000;scroller.clientHeight=400;scroller.scrollTop=1600;
  await older.onclick();assert.equal(transcript.children.length,300);
  await newer.onclick();assert.match(transcript.textContent,/reply 7/);
  assert.equal(scroller.scrollTop,0,'next page from page 1 opens live window from the top');
  assert.equal(latest.hidden,false,'jump-to-latest stays available when live viewport is not at bottom');
  latest.onclick();assert.equal(scroller.scrollTop,1600,'jump-to-latest scrolls directly to the live bottom');
  assert.equal(latest.hidden,true);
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
    if(args.before_seq){historyRequests.push(args.before_seq);return {messages:[row(85)],has_older:false};}
    return response;
  }},onChange(){},onError:e=>errors.push(e)});
  await controller.reconcile();await controller.loadOlder();
  const historical=state.timeline.older;
  assert.deepEqual(historyRequests,['92']);
  await controller.reconcile();
  assert.equal(state.timeline.older,historical);assert.deepEqual([...historical.messages.keys()],['evt85']);
  assert.deepEqual([...state.messages.keys()].sort(),['evt101','evt94','evt98']);
  assert.equal(state.transcriptCursor,'101');assert.equal(state.timeline.liveBefore,'92');assert.equal(state.timeline.lateLimited,true);
  response={messages:[],next_seq:'101',late_messages:[row(94)]};await controller.reconcile();
  assert.equal(state.messages.size,3);assert.equal(state.transcriptCursor,'101');
  response={messages:[],next_seq:'101',late_messages:[row(102)]};await controller.reconcile();
  assert.equal(state.messages.size,3);assert.match(errors[0]?.message,/游标范围/);
});

test('malformed or foreign historical results leave the current page and live cursor untouched',async()=>{
  const f=fixture();await f.controller.reconcile();
  const first=f.state.messages.values().next().value.seq;
  const bad=deferred();f.history.set(first,bad);
  const pending=f.controller.loadOlder();
  bad.resolve({...f.oldPage(index(first)),session_id:'other-session'});await pending;
  assert.match(f.state.timeline.error,/请重试/);assert.equal(f.state.timeline.older,null);
  assert.equal(f.state.transcriptCursor,seq(10_000));
  f.history.delete(first);await f.controller.loadOlder();
  assert.equal(f.state.timeline.older.before,seq(9992));assert.equal(f.state.timeline.error,'');
});

test('loadNewer preserves trail on failure for retry and discards stale responses after showLatest',async()=>{
  const f=fixture();await f.controller.reconcile();
  const first=f.state.messages.values().next().value.seq;
  await f.controller.loadOlder();
  const second=f.state.timeline.older.before;
  await f.controller.loadOlder();
  assert.deepEqual([...f.state.timeline.older.messages.values()].map(v=>index(v.seq)),[9988,9989,9990,9991]);
  // Failure keeps the current older page and trail intact so retry succeeds.
  const bad=deferred();f.history.set(first,bad);
  const failedStep=f.controller.loadNewer();
  bad.resolve({...f.oldPage(index(first)),session_id:'other-session'});await failedStep;
  assert.match(f.state.timeline.error,/请重试/);
  assert.deepEqual([...f.state.timeline.older.messages.values()].map(v=>index(v.seq)),[9988,9989,9990,9991]);
  f.history.delete(first);
  await f.controller.loadNewer();
  assert.equal(f.state.timeline.error,'');
  assert.deepEqual([...f.state.timeline.older.messages.values()].map(v=>index(v.seq)),[9992,9993,9994,9995]);
  // Step back again, start loadNewer, then cancel via showLatest: stale resolution must be ignored.
  await f.controller.loadOlder();
  const stale=deferred();f.history.set(first,stale);
  const inflight=f.controller.loadNewer();
  f.controller.showLatest();
  stale.resolve(f.oldPage(index(first)));await inflight;
  assert.equal(f.state.timeline.older,null);
  assert.equal(f.state.timeline.olderTrail.length,0);
  assert.equal(f.state.timeline.request,null);
  assert.equal(second,seq(9992));
});
