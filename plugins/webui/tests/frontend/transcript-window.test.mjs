import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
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

test('empty incremental reads advance cursors without repainting, late rows and changed turn markers still paint',async()=>{
  const state=createState(),paints=[],errors=[];
  state.authenticated=true;state.capabilities.add(TRANSCRIPT_WINDOW);selectSession(state,{id:'a'});
  let page={messages:[],next_seq:'2',has_older:false};
  const rpc={async call(method){
    if(method==='session.state')return {session:{id:'a'}};
    if(method==='session.events')return {events:[],next_seq:'0'};
    if(method==='session.transcript')return page;
    assert.fail(method);
  }};
  const controller=createEvents({state,rpc,onChange:()=>paints.push(state.transcriptCursor),onError:e=>errors.push(e)});
  await controller.reconcile();
  assert.equal(state.timeline.messageReady,true);
  const marker={seq:'1',event_id:'user',turn_index:1};
  async function refresh(fields){
    paints.length=0;
    page={messages:[],next_seq:'3',...fields};
    await controller.reconcile();
    assert.deepEqual(errors,[]);
    return paints.length;
  }
  const baseline=await refresh({});
  assert.ok(baseline<=1,'only the independent session state may repaint');
  assert.equal(state.transcriptCursor,'3');
  assert.equal(await refresh({recent_turns:[marker]}),baseline+1);
  assert.equal(await refresh({recent_turns:[{...marker}]}),baseline);
  assert.equal(await refresh({late_messages:[{...marker,type:'user.message'}]}),baseline+1);
  assert.ok(state.messages.has('user'));
  assert.equal(await refresh({late_messages_truncated:true}),baseline+1);
  assert.equal(await refresh({late_messages_truncated:true}),baseline);
});

test('empty question and approval snapshots repaint only when clearing previous rows',async()=>{
  const state=createState(),errors=[];let paints=0;
  state.authenticated=true;selectSession(state,{id:'a'});
  const rpc={async call(method){
    if(method==='session.state')return {session:{id:'a'}};
    if(method==='session.events')return {events:[],next_seq:'0'};
    if(method==='session.transcript')return {messages:[],next_seq:'0',has_older:false};
    if(method==='question.list')return {questions:[]};
    if(method==='approval.window')return {session_id:'a',pending:null};
    assert.fail(method);
  }};
  const controller=createEvents({state,rpc,onChange:()=>{paints++;},onError:e=>errors.push(e)});
  state.capabilities.add(TRANSCRIPT_WINDOW);
  await controller.reconcile();
  paints=0;await controller.reconcile();
  const baseline=paints;
  state.capabilities.add('question.list');state.capabilities.add('approval.window');
  paints=0;await controller.reconcile();assert.equal(paints,baseline);
  state.questions=[{id:'q'}];state.approvals=[{id:'p'}];
  paints=0;await controller.reconcile();assert.equal(paints,baseline+2);
  assert.deepEqual(state.questions,[]);assert.deepEqual(state.approvals,[]);assert.deepEqual(errors,[]);
});

test('indexed turn navigation reads a single preview or a bounded page without advancing live history',async()=>{
  const state=createState(),errors=[],calls=[];
  state.authenticated=true;
  state.capabilities.add(TRANSCRIPT_WINDOW);
  selectSession(state,{id:'s1'});
  const marker={seq:seq(45),event_id:'turn',turn_index:31};
  const previous={seq:seq(39),event_id:'earlier',turn_index:30};
  const row={...marker,type:'user.message',message:{role:'user',content:'问候'}};
  const delayed=deferred();
  const rpc={call:async(method,args)=>{
    if(method==='session.state')return {session:{id:args.session_id},active_run_id:null};
    if(method==='session.events')return {events:[],next_seq:'0'};
    calls.push(args);
    if(args.tail)return {messages:[],has_older:true,prev_seq:seq(400),next_seq:seq(412),recent_turns:[marker]};
    if(calls.length>3)return delayed.promise;
    return {session_id:'s1',messages:[row],next_seq:marker.seq,has_more:true,turn_neighbors:[previous]};
  }};
  const controller=createEvents({state,rpc,onChange(){},onError:e=>errors.push(e)});
  await controller.reconcile();
  assert.deepEqual(state.timeline.recentTurns,[marker]);
  assert.equal(calls.length,1);
  assert.equal(await controller.readTurn(marker,{preview:true}),row);
  assert.equal(state.timeline.archive,null);
  assert.equal(state.timeline.turnNeighbors.size,0);
  assert.equal(calls[1].limit,1);
  assert.equal(calls[1].after_seq,seq(44));
  assert.equal(await controller.readTurn(marker),row);
  assert.equal(calls[2].after_seq,seq(44));
  assert.deepEqual(state.timeline.turnNeighbors.get(30),previous);
  assert.equal(calls[2].limit,128);
  assert.equal(state.timeline.archive.messages.get('turn'),row);
  assert.equal(state.timeline.archive.before,marker.seq);
  assert.equal(state.timeline.archive.after,marker.seq);
  assert.equal(state.transcriptCursor,seq(412));
  const stale=controller.readTurn(marker);
  selectSession(state,{id:'s2'});
  delayed.resolve({session_id:'s1',messages:[row],next_seq:marker.seq,has_more:true});
  assert.equal(await stale,undefined);
  assert.equal(state.timeline.archive,null);
  assert.deepEqual(state.timeline.recentTurns,[]);
  assert.equal(state.timeline.turnNeighbors.size,0);
  selectSession(state,{id:'s1'});
  assert.deepEqual(state.timeline.turnNeighbors.get(30),previous);
  assert.deepEqual(state.timeline.recentTurns,[marker]);
  assert.deepEqual(errors,[]);
});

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
    if(args.after_seq==='0'){requests.push(args.after_seq);return {messages:[record(1),...dense,record(7)],next_seq:'7',has_more:false};}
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
  for(const button of [earliest,latest]){
    assert.equal(button.children.length,1);
    assert.equal(button.textContent,'');
    assert.equal(button.getAttribute('title'),button.getAttribute('aria-label'));
  }
  assert.equal(earliest.hidden,false);
  assert.equal(latest.hidden,true);
  assert.equal(earliest.getAttribute('aria-disabled'),'false');
  assert.equal(notice.dataset.level,'quiet');
  await earliest.onclick();
  await new Promise(resolve=>setImmediate(resolve));
  assert.deepEqual(requests,['0'],'earliest jumps directly via after_seq=0 in one request');
  assert.equal(state.timeline.archive.before,null);
  assert.equal(state.timeline.archive.after,null,'overlapping live tail closes archive gap cleanly');
  assert.equal(earliest.getAttribute('aria-disabled'),'true');
  assert.equal(earliest.hidden,true,'no redundant disabled button at the first page');
  assert.equal(latest.hidden,false,'jump to latest appears while viewing earliest');
  assert.match(transcript.textContent,/reply 1/);
  assert.equal(descendants(transcript).filter(row=>row.className.includes('tool-card')).length,0,'folded tool calls stay unmaterialized');
  // Scrolling down after reaching earliest re-enables "回到最早" for an instant local jump back to top.
  scroller.scrollHeight=2400;scroller.clientHeight=400;
  scroller.scrollTop=600;scroller.dispatch('scroll',{target:scroller});
  assert.equal(earliest.getAttribute('aria-disabled'),'false','scrolling down re-enables earliest jump');
  earliest.onclick();
  assert.equal(scroller.scrollTop,0,'local earliest jump returns immediately to top without extra RPC');
  assert.deepEqual(requests,['0']);
  assert.equal(earliest.getAttribute('aria-disabled'),'true');
  latest.onclick();
  assert.match(transcript.textContent,/reply 7/);
  assert.match(transcript.textContent,/reply 1/,'contiguous archive stays cached when jumping to the tail');
  assert.equal(state.timeline.archive.after,null);
  assert.equal(latest.hidden,true);
  assert.equal(earliest.getAttribute('aria-disabled'),'false');
  earliest.onclick();
  assert.equal(scroller.scrollTop,0);
  assert.deepEqual(requests,['0'],'returning to cached history does not reload it');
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
  assert.equal(live.open,false);assert.equal(live.hidden,false);assert.equal(thought.textContent,'流式思考');
  assert.equal(node('preview-reasoning-summary').textContent,'流式思考');
  assert.equal(node('preview-reasoning-summary').hidden,false);
  assert.equal(node('preview-text').hidden,true,'thinking alone is visible without a reply');
  // User manual expansion is remembered across steps of the same run even if the next
  // frame renders before native <details> dispatches its asynchronous toggle event.
  live.open=true;
  assert.ok(acceptPreview(state,{...frame,step_id:'step-2',attempt_id:'attempt-2',preview:{message:{reasoning_content:'第二步思考'}}}));view.render();
  assert.equal(live.open,true,'synchronous user expand survives next-step render before async toggle');
  live.dispatch('toggle');
  assert.equal(node('preview-reasoning-summary').hidden,true);
  // Collapsing manually within the same run stays collapsed on subsequent steps.
  live.open=false;live.dispatch('toggle');
  assert.ok(acceptPreview(state,{...frame,step_id:'step-3',attempt_id:'attempt-3',preview:{message:{reasoning_content:'第三步思考'}}}));view.render();
  assert.equal(live.open,false,'manual collapse preference carries across steps of the same run');
  // Re-open, then transition directly to run-2 without an intervening clearPreview/null frame:
  // programmatic close resets open to false and a deferred toggle must not corrupt run-2 preference.
  live.open=true;live.dispatch('toggle');
  state.data.active_run_id='run-2';
  assert.ok(acceptPreview(state,{...frame,run_id:'run-2',step_id:'step-1',attempt_id:'attempt-1',preview:{message:{reasoning_content:'新一轮思考'}}}));view.render();
  assert.equal(live.open,false,'direct run transition resets live thinking back to collapsed default');
  live.dispatch('toggle');
  assert.ok(acceptPreview(state,{...frame,run_id:'run-2',step_id:'step-2',attempt_id:'attempt-2',preview:{message:{reasoning_content:'新一轮第二步'}}}));view.render();
  assert.equal(live.open,false);
  // Switch back to run-1 completion verification.
  state.data.active_run_id='run';
  assert.ok(acceptPreview(state,{...frame,step_id:'step-4',attempt_id:'attempt-4',preview:{message:{reasoning_content:'流式思考完成前'}}}));view.render();
  live.open=true;live.dispatch('toggle');
  document.activeElement=summary;
  const durable=record(1,{reasoning_content:'持久思考'});
  records.push(durable);events.push({seq:durable.seq,event_id:durable.event_id,type:durable.type,payload:{run_id:frame.run_id,step_id:'step-4'}});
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

test('compat response metadata does not display redundant compatibility notices in main header',async t=>{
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
  const records=[];
  const view=createWorkspaceView(state,()=>{});
  const controller=createEvents({state,rpc:{async call(method){
    if(method==='session.state')return {session:{id:'s'},active_run_id:'run',runs:[{id:'run',status:'running'}]};
    const next=String(records.length);
    if(method==='session.transcript')return {messages:[],next_seq:next,has_older:false};
    return {events:records,next_seq:next,has_more:false};
  }},onChange:()=>view.render(),onError:e=>assert.fail(e)});
  records.push({type:'model.response',session_id:'s',seq:'1',event_id:'event-1',payload:{
    purpose:'main',run_id:'run',step_id:'step',
    metadata:{responses_reasoning_compat:'missing_encrypted_content',anthropic_thinking_compat:'missing_signature'},
  }});
  await controller.reconcile();
  assert.equal(nodes.has('responses-reasoning-compat-notice'),false);
  assert.equal(nodes.has('anthropic-thinking-compat-notice'),false);
  const html=fs.readFileSync(new URL('../../static/index.html',import.meta.url),'utf8');
  assert.doesNotMatch(html,/responses-reasoning-compat-notice|anthropic-thinking-compat-notice/);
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
function longFixture(head=1000){
  const seq=n=>String(n),index=s=>Number(s);
  const state=createState(),errors=[],deferredAfter=new Map();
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
  const head=HISTORY_MESSAGES.count+200,edge=head-105;
  const f=longFixture(head);await f.controller.reconcile();
  const pagesToTrim=Math.floor(HISTORY_MESSAGES.count/100)+1;
  for(let i=0;i<pagesToTrim;i++)await f.controller.loadOlder();
  let archive=f.state.timeline.archive;
  assert.equal(archive.messages.size,HISTORY_MESSAGES.count);
  assert.equal(archive.after,String(edge),'trimmed newest history opens a refill gap');
  assert.equal(archive.before,'96');
  const failed=deferred();f.deferredAfter.set('after:'+edge,failed);
  const step=f.controller.loadNewer();
  failed.resolve({...f.page(edge+1,head),session_id:'other-session'});await step;
  assert.match(f.state.timeline.error,/请重试/);
  assert.equal(f.state.timeline.archive,archive);
  f.deferredAfter.delete('after:'+edge);
  await f.controller.loadNewer();
  archive=f.state.timeline.archive;
  assert.equal(f.state.timeline.error,'');
  assert.equal(archive.after,null,'archive is contiguous with the live tail again');
  assert.equal(archive.before,'196','oldest side was trimmed to keep the newest '+HISTORY_MESSAGES.count+' rows');
  assert.equal(archive.messages.size,HISTORY_MESSAGES.count);
  assert.equal(f.state.messages.size,5,'live tail remains independent of the archive window');
  // Create another gap, then cancel the in-flight newer page with showLatest.
  await f.controller.loadOlder();
  assert.equal(f.state.timeline.archive.after,String(edge));
  const stale=deferred();f.deferredAfter.set('after:'+edge,stale);
  const inflight=f.controller.loadNewer();
  f.controller.showLatest();
  stale.resolve(f.page(edge+1,head));await inflight;
  assert.equal(f.state.timeline.archive,null);
  assert.equal(f.state.timeline.request,null);
  assert.deepEqual(f.errors,[]);
});

test('loadEarliest jumps directly to the true start in one request and opens a refill gap when distant',async()=>{
  const f=longFixture();await f.controller.reconcile();
  await f.controller.loadEarliest();
  const archive=f.state.timeline.archive;
  assert.equal(archive.before,null);
  assert.equal(archive.after,'100');
  assert.equal(archive.messages.size,100);
  const seqs=[...archive.messages.values()].map(row=>Number(row.seq)).sort((a,b)=>a-b);
  assert.equal(seqs[0],1);assert.equal(seqs.at(-1),100);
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
  f.advance(10_000+LIVE_MESSAGES.count+100);await f.controller.reconcile();
  assert.ok(f.state.timeline.liveBefore!==before,'live retention advanced while the older page was pending');
  pending.resolve(f.oldPage(index(before)));await loading;
  const archive=f.state.timeline.archive;
  assert.ok(archive);
  assert.equal(archive.after,seq(9995),'newly created archive marks the trimmed live boundary as a gap');
  assert.equal(archive.before,seq(9992));
  assert.deepEqual(f.errors,[]);
});

test('live retention trimming during loadEarliest also exposes a refill gap',async()=>{
  const state=createState(),errors=[];
  state.authenticated=true;state.capabilities.add(TRANSCRIPT_WINDOW);selectSession(state,{id:'s'});
  const rec=n=>({seq:String(n),event_id:'e'+n,type:'model.response',message:{role:'assistant',content:'msg '+n}});
  const page=(first,last)=>Array.from({length:last-first+1},(_,i)=>rec(first+i));
  const pending=deferred();
  let head=120;
  const rpc={async call(method,args){
    if(method==='session.state')return {session:{id:'s'}};
    if(method==='session.events')return {events:[],next_seq:String(head)};
    if(args.tail)return {messages:page(101,120),prev_seq:'101',has_older:true,next_seq:String(head)};
    if(args.after_seq==='0')return pending.promise;
    if(args.after_seq)return {messages:page(Number(args.after_seq)+1,head),next_seq:String(head),has_more:false};
    throw Error('unexpected '+JSON.stringify(args));
  }};
  const controller=createEvents({state,rpc,onChange(){},onError:e=>errors.push(e)});
  await controller.reconcile();
  assert.equal(state.timeline.liveBefore,'101');
  const loading=controller.loadEarliest();
  // Live retention moves liveBefore forward beyond the first earliest page while loadEarliest is in flight.
  state.timeline.liveBefore='500';
  pending.resolve({messages:page(1,100),next_seq:'100',has_more:true});
  await loading;
  const archive=state.timeline.archive;
  assert.ok(archive);
  assert.equal(archive.before,null,'direct earliest fetch reaches true start');
  assert.equal(archive.after,'100','live retention advancing during loadEarliest keeps refill gap open');
  assert.deepEqual(errors,[]);
});

test('earliest failure does not snap scrollTop to 0 and latest clears orphan history errors',async t=>{
  const nodes=new Map(),node=id=>{
    if(!nodes.has(id))nodes.set(id,Object.assign(new Node('div'),{id,scrollTop:0,scrollHeight:1600,clientHeight:400}));
    return nodes.get(id);
  };
  let nav;
  const scroller=node('conversation-scroll');scroller.parentNode={insertBefore:n=>{nav=n;}};
  const previous=Object.getOwnPropertyDescriptor(globalThis,'document');
  Object.defineProperty(globalThis,'document',{configurable:true,value:{...doc,getElementById:node,querySelectorAll:()=>[]}});
  t.after(()=>{if(previous)Object.defineProperty(globalThis,'document',previous);else delete globalThis.document;});
  const state=createState();state.authenticated=true;state.capabilities.add(TRANSCRIPT_WINDOW);selectSession(state,{id:'err-nav'});
  const rec=n=>({seq:String(n),event_id:'m'+n,type:'model.response',message:{role:'assistant',content:'msg '+n}});
  let view;
  const controller=createEvents({state,rpc:{async call(method,args){
    if(method==='session.state')return {session:{id:'err-nav'}};
    if(method==='session.events')return {events:[],next_seq:'200'};
    if(args.tail)return {messages:[rec(199),rec(200)],prev_seq:'199',has_older:true,next_seq:'200'};
    if(args.after_seq==='0')throw Error('network down');
    throw Error('unexpected '+JSON.stringify(args));
  }},onChange:()=>view.render(),onError(){}});
  view=createWorkspaceView(state,()=>{},null,null,{loadOlder:controller.loadOlder,loadNewer:controller.loadNewer,loadEarliest:controller.loadEarliest,showLatest:controller.showLatest});
  await controller.reconcile();
  const [earliest,latest]=nav.children;
  scroller.scrollTop=750;
  await earliest.onclick();
  await new Promise(resolve=>setImmediate(resolve));
  assert.equal(state.timeline.errorDirection,'earliest');
  assert.equal(state.timeline.archive,null);
  assert.equal(scroller.scrollTop,750,'failed loadEarliest must not jump scrollTop to 0');
  // Clicking "回到最新" clears the orphan error even when archive is still null.
  latest.onclick();
  assert.equal(state.timeline.error,'');
  assert.equal(state.timeline.errorDirection,null);
  assert.equal(latest.hidden,true);
});

test('non-paged scrollable sessions expose earliest button to jump back to top locally',t=>{
  const nodes=new Map(),node=id=>{
    if(!nodes.has(id))nodes.set(id,Object.assign(new Node('div'),{id,scrollTop:0,scrollHeight:2400,clientHeight:400}));
    return nodes.get(id);
  };
  let nav;
  const scroller=node('conversation-scroll');scroller.parentNode={insertBefore:n=>{nav=n;}};
  const previous=Object.getOwnPropertyDescriptor(globalThis,'document');
  Object.defineProperty(globalThis,'document',{configurable:true,value:{...doc,getElementById:node,querySelectorAll:()=>[]}});
  t.after(()=>{if(previous)Object.defineProperty(globalThis,'document',previous);else delete globalThis.document;});
  const state=createState();state.authenticated=true;selectSession(state,{id:'local-top'});
  state.data={session:{id:'local-top'},active_run_id:null,controls:{},runs:[]};
  state.messages.set('m1',{seq:'1',event_id:'m1',type:'model.response',message:{role:'assistant',content:'first'}});
  state.messages.set('m2',{seq:'2',event_id:'m2',type:'model.response',message:{role:'assistant',content:'second'}});
  const view=createWorkspaceView(state,()=>{});
  view.render();
  const [earliest,latest]=nav.children;
  // At bottom (scrollTop=2000 > 4): earliest is shown & clickable even without server paging.
  assert.equal(scroller.scrollTop,2000);
  assert.equal(earliest.hidden,false);
  assert.equal(earliest.getAttribute('aria-disabled'),'false');
  assert.equal(latest.hidden,true);
  earliest.onclick();
  assert.equal(scroller.scrollTop,0);
  assert.equal(earliest.hidden,true,'hides once already at top with no older server pages');
  assert.equal(latest.hidden,false,'latest button appears after jumping to top');
  latest.onclick();
  assert.equal(scroller.scrollTop,2000);
  assert.equal(latest.hidden,true);
  assert.equal(earliest.hidden,false);
});

test('empty archive gap renders above live rows, latest stays visible over open gap, and earliest merge advances after cursor',async t=>{
  // 1. Empty archive with open gap places history-gap at index 0 (above live messages) and keeps "回到最新" visible at bottom.
  const nodes=new Map(),node=id=>{
    if(!nodes.has(id))nodes.set(id,Object.assign(new Node('div'),{id,scrollTop:0,scrollHeight:1200,clientHeight:400}));
    return nodes.get(id);
  };
  let nav;
  const scroller=node('conversation-scroll');scroller.parentNode={insertBefore:n=>{nav=n;}};
  const previous=Object.getOwnPropertyDescriptor(globalThis,'document');
  Object.defineProperty(globalThis,'document',{configurable:true,value:{...doc,getElementById:node,querySelectorAll:()=>[]}});
  t.after(()=>{if(previous)Object.defineProperty(globalThis,'document',previous);else delete globalThis.document;});
  const state=createState();state.authenticated=true;state.capabilities.add(TRANSCRIPT_WINDOW);selectSession(state,{id:'empty-gap'});
  state.data={session:{id:'empty-gap'},active_run_id:null,controls:{},runs:[]};
  state.messages.set('m500',{seq:'500',event_id:'m500',type:'model.response',message:{role:'assistant',content:'live tail'}});
  state.timeline.liveBefore='500';
  state.timeline.archive={messages:new Map(),before:null,after:'100'};
  const view=createWorkspaceView(state,()=>{});
  view.render();
  const transcript=node('transcript-list');
  assert.equal(transcript.children[0].className,'history-gap','empty archive gap renders above live messages, not at bottom');
  const latest=nav.children[1];
  scroller.scrollTop=800;scroller.dispatch('scroll',{target:scroller});
  assert.equal(latest.hidden,false,'latest button stays visible while archive gap remains open');

  // 2. loadEarliest merging into an existing archive advances archive.after to result.next_seq when after_seq=0 extends past existing.after.
  const state2=createState();state2.authenticated=true;state2.capabilities.add(TRANSCRIPT_WINDOW);selectSession(state2,{id:'merge-after'});
  const rec=n=>({seq:String(n),event_id:'e'+n,type:'model.response',message:{role:'assistant',content:'msg '+n}});
  const page=(first,last)=>Array.from({length:last-first+1},(_,i)=>rec(first+i));
  const controller=createEvents({state:state2,rpc:{async call(method,args){
    if(method==='session.state')return {session:{id:'merge-after'}};
    if(method==='session.events')return {events:[],next_seq:'500'};
    if(args.tail)return {messages:[rec(500)],prev_seq:'500',has_older:true,next_seq:'500'};
    if(args.after_seq==='0')return {messages:page(1,100),next_seq:'100',has_more:true};
    throw Error('unexpected '+JSON.stringify(args));
  }},onChange(){},onError:e=>assert.fail(e)});
  await controller.reconcile();
  state2.timeline.archive={messages:new Map(page(50,80).map(r=>[r.event_id,r])),before:'50',after:'80'};
  await controller.loadEarliest();
  assert.equal(state2.timeline.archive.before,null);
  assert.equal(state2.timeline.archive.after,'100','merged archive advances after cursor to result.next_seq instead of regressing to 80');
  assert.equal(state2.timeline.archive.messages.size,100);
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
