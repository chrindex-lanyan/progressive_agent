import test from 'node:test';
import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
import {setImmediate as tick} from 'node:timers/promises';
import {createEvents} from '../../static/events.mjs';
import {createState,selectSession,TRANSCRIPT_WINDOW,HISTORY_MESSAGES} from '../../static/state.mjs';
import {createWorkspaceView,TRANSCRIPT_ROW_LIMIT} from '../../static/views/workspace.mjs';
import {Node,doc,descendants} from './fake-dom.mjs';

function installDocument(t,node){
  const previous=Object.getOwnPropertyDescriptor(globalThis,'document');
  Object.defineProperty(globalThis,'document',{configurable:true,value:{...doc,getElementById:node,querySelectorAll:()=>[]}});
  t.after(()=>{if(previous)Object.defineProperty(globalThis,'document',previous);else delete globalThis.document;});
}

function localFixture(t){
  const nodes=new Map(),node=id=>{
    if(!nodes.has(id))nodes.set(id,Object.assign(new Node('div'),{id,scrollTop:0,scrollHeight:20000,clientHeight:400}));
    return nodes.get(id);
  };
  const scroller=node('conversation-scroll'),transcript=node('transcript-list');
  let nav;
  scroller.parentNode={insertBefore:n=>{nav=n;}};
  const state=createState();state.authenticated=true;state.capabilities.add(TRANSCRIPT_WINDOW);selectSession(state,{id:'slide'});
  state.data={session:{id:'slide'},active_run_id:null,controls:{},runs:[]};
  for(let i=1;i<=TRANSCRIPT_ROW_LIMIT+400;i++)state.messages.set('m'+i,{seq:String(i),event_id:'m'+i,type:'model.response',message:{role:'assistant',content:'message '+i}});
  installDocument(t,node);
  const view=createWorkspaceView(state,()=>{});
  view.render();
  return {state,scroller,transcript,nav,view};
}

test('main transcript slides its DOM window with scroll direction and resumes live follow only at the tail',t=>{
  const f=localFixture(t),total=TRANSCRIPT_ROW_LIMIT+400,tailStart=total-TRANSCRIPT_ROW_LIMIT+1;
  assert.equal(f.transcript.children.length,TRANSCRIPT_ROW_LIMIT);
  assert.match(f.transcript.children[0].textContent,new RegExp(`message ${tailStart}\\b`));
  assert.match(f.transcript.children.at(-1).textContent,new RegExp(`message ${total}\\b`));
  assert.equal(f.scroller.scrollTop,19600);
  // Scroll to the top of the rendered window: older rows already in memory
  // slide into the window while the visible content is anchored.
  f.scroller.scrollTop=0;f.scroller.dispatch('scroll',{target:f.scroller});
  assert.equal(f.transcript.children.length,TRANSCRIPT_ROW_LIMIT);
  const shiftedStart=Number(f.transcript.children[0].textContent.match(/message (\d+)/)[1]);
  const shiftedEnd=Number(f.transcript.children.at(-1).textContent.match(/message (\d+)/)[1]);
  assert.ok(shiftedStart<tailStart&&shiftedEnd<total,'scrolling up moves the local window earlier');
  assert.equal(f.nav.children[1].hidden,false,'jump to latest appears while reading history');
  // Repeated bottom scrolling converges back onto the live tail without
  // jumping straight to the newest rows on the first step.
  for(let step=0;step<10&&!f.nav.children[1].hidden;step++){
    f.scroller.scrollTop=19600;f.scroller.dispatch('scroll',{target:f.scroller});
  }
  assert.match(f.transcript.children[0].textContent,new RegExp(`message ${tailStart}\\b`));
  assert.match(f.transcript.children.at(-1).textContent,new RegExp(`message ${total}\\b`));
  assert.equal(f.nav.children[1].hidden,true,'latest button hides again once following live tail');
});

function serverFixture(t){
  const nodes=new Map(),node=id=>{
    if(!nodes.has(id))nodes.set(id,Object.assign(new Node('div'),{id,scrollTop:0,scrollHeight:2000,clientHeight:400}));
    return nodes.get(id);
  };
  const scroller=node('conversation-scroll'),transcript=node('transcript-list');
  let nav;
  scroller.parentNode={insertBefore:n=>{nav=n;}};
  const state=createState(),errors=[],requests=[];
  state.authenticated=true;state.capabilities.add(TRANSCRIPT_WINDOW);selectSession(state,{id:'server'});
  state.data={session:{id:'server'},active_run_id:null,controls:{},runs:[]};
  const head=HISTORY_MESSAGES.count+400;
  const message=n=>({seq:String(n),event_id:'m'+n,type:'model.response',message:{role:'assistant',content:'message '+n}});
  const page=(first,last)=>Array.from({length:Math.max(0,last-first+1)},(_,i)=>message(first+i));
  const rpc={async call(method,args){
    if(method==='session.state')return {session:{id:'server'}};
    if(method==='session.events')return {events:[],next_seq:String(head),has_more:false};
    if(method!=='session.transcript')throw Error('unexpected '+method);
    requests.push(args);
    if(args.tail)return {messages:page(head-49,head),prev_seq:String(head-49),has_older:true,next_seq:String(head)};
    if(args.before_seq){const boundary=Number(args.before_seq),first=Math.max(1,boundary-100);return {messages:page(first,boundary-1),prev_seq:String(first),has_older:first>1,next_seq:String(head)};}
    if(args.after_seq){const after=Number(args.after_seq),last=Math.min(head,after+100);return {messages:page(after+1,last),next_seq:String(last),has_more:last<head};}
    throw Error('unexpected transcript cursor');
  }};
  installDocument(t,node);
  let view;
  const controller=createEvents({state,rpc,onChange:()=>view?.render(),onError:e=>errors.push(e)});
  view=createWorkspaceView(state,()=>{},null,null,{loadOlder:controller.loadOlder,loadNewer:controller.loadNewer,loadEarliest:controller.loadEarliest,showLatest:controller.showLatest});
  return {state,errors,requests,controller,view,scroller,transcript,head,get nav(){return nav;}};
}

test('scrolling to the top loads older pages continuously, keeps memory bounded, and the gap refills on demand',async t=>{
  const f=serverFixture(t);
  await f.controller.reconcile();
  assert.equal(f.transcript.children.length,50);
  f.scroller.scrollTop=0;f.scroller.dispatch('scroll',{target:f.scroller});
  await tick();await tick();
  assert.ok(f.requests.some(args=>args.before_seq===String(f.head-49)));
  assert.equal(f.state.timeline.archive.messages.size,100);
  assert.ok(f.transcript.textContent.includes('message '+(f.head-149)));
  assert.ok(f.transcript.textContent.includes('message '+f.head));
  // Keep pulling older pages until the bounded archive trims newest history.
  const pagesToTrim=Math.floor(HISTORY_MESSAGES.count/100)+1;
  for(let next=1;next<pagesToTrim;next++){
    f.scroller.scrollTop=0;f.scroller.dispatch('scroll',{target:f.scroller});await tick();await tick();
  }
  assert.equal(f.state.timeline.archive.messages.size,HISTORY_MESSAGES.count);
  const trimmedAfter=f.state.timeline.archive.after;
  assert.ok(trimmedAfter,'archive trimming exposes a refill gap');
  assert.equal(f.state.timeline.archive.before,'251');
  let gap=descendants(f.transcript).find(node=>node.className==='history-gap');
  for(let step=0;step<10&&!gap;step++){
    f.scroller.scrollTop=f.scroller.scrollHeight;f.scroller.dispatch('scroll',{target:f.scroller});
    gap=descendants(f.transcript).find(node=>node.className==='history-gap');
  }
  assert.ok(gap,'gap marker renders between archive and live rows');
  assert.match(gap.textContent,/继续向下查看较新消息/);
  gap.children[1].click();
  await tick();await tick();
  assert.equal(f.state.timeline.error,'');
  assert.equal(f.state.timeline.archive.after,null,'gap refilled to the live tail');
  assert.equal(f.state.timeline.archive.before,'351');
  assert.equal(descendants(f.transcript).find(node=>node.className==='history-gap'),undefined);
  assert.ok(f.transcript.textContent.includes('message '+(f.head-149)));
  assert.deepEqual(f.errors,[]);
  // Returning to the tail of a contiguous range keeps the archive cached.
  const cached=f.state.timeline.archive;
  f.scroller.scrollTop=450;f.scroller.dispatch('scroll',{target:f.scroller});
  const latest=f.nav.children.find(node=>node.className.includes('history-latest'));
  assert.equal(latest.hidden,false);
  latest.onclick();
  assert.equal(f.state.timeline.archive,cached);
  assert.equal(latest.hidden,true);
  assert.ok(f.transcript.textContent.includes('message '+(f.head-149)));
  assert.ok(f.transcript.textContent.includes('message '+(f.head-49)));
  assert.ok(f.transcript.textContent.includes('message '+f.head));
});

test('wheel scrolling uses top pull headroom before loading older history and never triggers prematurely mid-pane',async t=>{
  const f=serverFixture(t);
  await f.controller.reconcile();
  const topEdge=f.scroller.children.find(node=>node.className==='history-edge history-edge-top');
  assert.ok(topEdge,'top pull headroom exists inside scroller');
  assert.equal(topEdge.hidden,false,'headroom stays mounted while older history exists');
  assert.equal(topEdge.dataset.level,'idle');
  // Track inline CSS custom property updates for elastic pull space.
  const vars=new Map();
  topEdge.style={setProperty(k,v){vars.set(k,v);}};
  // Wheeling up at scrollTop=120 must NOT fire loadOlder prematurely.
  const reqBefore=f.requests.length;
  f.scroller.scrollTop=120;
  f.scroller.dispatch('wheel',{deltaY:-120,target:f.scroller});
  await tick();
  assert.equal(f.requests.length,reqBefore,'mid-pane wheel up does not trigger older history fetch');
  // Reached top (scrollTop=0): first gentle wheel notch pulls headroom open without jumping straight to load.
  f.scroller.scrollTop=0;
  f.scroller.dispatch('wheel',{deltaY:-100,target:f.scroller});
  assert.equal(topEdge.dataset.level,'pulling');
  assert.ok(parseInt(vars.get('--history-pull')||'0',10)>0,'pulling expands top headroom');
  assert.equal(f.requests.length,reqBefore,'single small pull notch waits for pull threshold');
  // Second wheel notch crosses pull threshold and starts loading with spinner level, without duplicating bottom-right text.
  f.scroller.dispatch('wheel',{deltaY:-120,target:f.scroller});
  assert.equal(topEdge.dataset.level,'loading');
  assert.equal(f.nav.children[2].textContent,'','bottom-right nav notice does not duplicate top older-loading pill');
  await tick();await tick();
  assert.equal(f.requests.length,reqBefore+1,'pull past threshold loads older page once');
  assert.equal(f.state.timeline.archive.messages.size,100);
  const earliest=f.nav.children.find(node=>node.className.includes('history-earliest'));
  assert.equal(earliest.getAttribute('aria-disabled'),'false','earliest button re-enables immediately after older load settles');
  // Scrolling downward near top (0 -> 3px) must not trigger an older history fetch.
  const reqAfter=f.requests.length;
  f.scroller.scrollTop=0;f.scroller.dispatch('scroll',{target:f.scroller});
  await tick();
  const reqBeforeDown=f.requests.length;
  f.scroller.scrollTop=3;f.scroller.dispatch('scroll',{target:f.scroller});
  await tick();
  assert.equal(f.requests.length,reqBeforeDown,'scrolling downward near top does not trigger loadOlder');
  assert.ok(reqAfter>=reqBefore+1);
  const styles=readFileSync(new URL('../../static/styles.css',import.meta.url),'utf8');
  assert.match(styles,/\.history-edge\[data-level="loading"\] \.history-edge-icon\{[^}]*animation:operation-spin/);
});

test('mid-turn loadOlder preserves scroll anchor when prepended steps shift turn-work group key',t=>{
  const nodes=new Map(),node=id=>{
    if(!nodes.has(id))nodes.set(id,Object.assign(new Node('div'),{id,scrollTop:0,scrollHeight:1400,clientHeight:400}));
    return nodes.get(id);
  };
  const scroller=node('conversation-scroll'),transcript=node('transcript-list');
  scroller.parentNode={insertBefore(){}};
  scroller.getBoundingClientRect=()=>({top:100,bottom:500,height:400});
  const state=createState();state.authenticated=true;state.capabilities.add(TRANSCRIPT_WINDOW);selectSession(state,{id:'mid-turn'});
  state.data={session:{id:'mid-turn'},active_run_id:null,controls:{},runs:[{id:'run-1',status:'completed'}]};
  // Live tail starts mid-turn: step m2 + result r2 + final answer a1.
  state.messages.set('m2',{seq:'10',event_id:'m2',type:'model.response',run_id:'run-1',message:{role:'assistant',reasoning_content:'later thought',content:'',tool_calls:[{id:'c2',function:{name:'file_read',arguments:'{}'}}]}});
  state.messages.set('r2',{seq:'11',event_id:'r2',type:'tool.result',duration_ms:100,message:{role:'tool',tool_call_id:'c2',content:'ok2'}});
  state.messages.set('a1',{seq:'12',event_id:'a1',type:'model.response',run_id:'run-1',message:{role:'assistant',content:'最终回答'}});
  state.timeline.liveBefore='10';
  installDocument(t,node);
  const view=createWorkspaceView(state,()=>{});
  view.render();
  const groupBefore=transcript.children.find(c=>c.className==='turn-work');
  assert.ok(groupBefore);
  scroller.scrollTop=120;
  scroller.dispatch('wheel',{deltaY:-40,target:scroller});
  groupBefore.getBoundingClientRect=()=>({top:180,bottom:214,height:34});
  // Prepend earlier steps of the SAME turn + an older turn above it; groupKey shifts from m2 to m1!
  state.timeline.archive={
    before:null,after:null,
    messages:new Map([
      ['u0',{seq:'1',event_id:'u0',type:'user.message',turn_index:1,message:{role:'user',content:'更早提问'}}],
      ['a0',{seq:'2',event_id:'a0',type:'model.response',run_id:'run-0',message:{role:'assistant',content:'更早回答'}}],
      ['u1',{seq:'5',event_id:'u1',type:'user.message',turn_index:2,message:{role:'user',content:'当前轮提问'}}],
      ['m1',{seq:'6',event_id:'m1',type:'model.response',run_id:'run-1',message:{role:'assistant',reasoning_content:'earlier thought',content:'',tool_calls:[{id:'c1',function:{name:'file_read',arguments:'{}'}}]}}],
      ['r1',{seq:'7',event_id:'r1',type:'tool.result',duration_ms:100,message:{role:'tool',tool_call_id:'c1',content:'ok1'}}],
    ]),
  };
  // Intercept newly created turn-work node measurement via patchChildren timing:
  // after prepend, the same logical turn-work sits 400px lower (top=580 instead of 180).
  const origAppend=transcript.append.bind(transcript);
  transcript.append=(...kids)=>{
    for(const k of kids)if(k.className==='turn-work')k.getBoundingClientRect=()=>({top:580,bottom:614,height:34});
    return origAppend(...kids);
  };
  view.render();
  assert.equal(scroller.scrollTop,520,'group anchor survives key shift via finalRowKey fallback instead of snapping to 0');
});
