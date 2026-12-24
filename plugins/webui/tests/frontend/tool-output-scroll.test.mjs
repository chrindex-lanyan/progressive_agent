import test from 'node:test';
import assert from 'node:assert/strict';
import {createWorkspaceView,TRANSCRIPT_ROW_LIMIT} from '../../static/views/workspace.mjs';
import {createState,selectSession} from '../../static/state.mjs';
import {Node,doc} from './fake-dom.mjs';

// Model the DOM operations that distinguish keeping a scrollport connected
// from replacing it. CSS and native wheel handling are browser-test concerns.
class Element extends Node {
  append(...nodes){for(const node of nodes)this.insertBefore(node,null);}
  insertBefore(node,before){
    node.remove();
    const index=before==null?this.children.length:this.children.indexOf(before);
    this.children.splice(index,0,node);node.parentElement=this;
  }
  remove(){
    const siblings=this.parentElement?.children;
    if(siblings)siblings.splice(siblings.indexOf(this),1);
    this.parentElement=null;
  }
  get parentNode(){return this.parentElement;}
  get firstElementChild(){return this.children[0]??null;}
  get nextElementSibling(){const siblings=this.parentElement.children;return siblings[siblings.indexOf(this)+1]??null;}
  getBoundingClientRect(){const top=this.readTop?.()??0;return {top,bottom:top+(this.clientHeight??100)};}
  closest(selector){
    assert.equal(selector,'details[open] > pre');
    for(let node=this;node;node=node.parentElement){
      if(node.tagName==='PRE'&&node.parentElement?.open&&node.parentElement.tagName==='DETAILS')return node;
    }
    return null;
  }
}

function fixture(t){
  const elements=new Map();
  const get=id=>{
    if(!elements.has(id))elements.set(id,new Element(id==='live-reasoning'?'details':id==='preview-reasoning'?'pre':'div'));
    return elements.get(id);
  };
  const scroller=get('conversation-scroll'),transcript=get('transcript-list'),preview=get('preview-box');
  transcript.id='transcript-list';
  const chat=new Element('main');chat.append(scroller);
  scroller.append(transcript,preview);
  const live=get('live-reasoning'),thinking=get('preview-reasoning');
  live.append(thinking);preview.append(live);
  Object.assign(thinking,{scrollHeight:200,clientHeight:40,scrollTop:0});
  preview.hidden=true;
  let scrollTop=0,clientHeight=400;
  Object.defineProperties(scroller,{
    scrollHeight:{get:()=>1000+transcript.children.length*55+(preview.hidden?0:40)},clientHeight:{get:()=>clientHeight},
    scrollTop:{get:()=>scrollTop,set:value=>{scrollTop=Math.max(0,Math.min(value,scroller.scrollHeight-scroller.clientHeight));}},
  });
  const old=Object.getOwnPropertyDescriptor(globalThis,'document');
  const document={...doc,createElement:tag=>new Element(tag),getElementById:get,querySelectorAll:()=>[]};
  Object.defineProperty(globalThis,'document',{configurable:true,value:document});
  t.after(()=>{if(old)Object.defineProperty(globalThis,'document',old);else delete globalThis.document;});
  const state=createState();state.authenticated=true;selectSession(state,{id:'scroll'});
  state.data={session:{id:'scroll'},active_run_id:'run'};
  const long=JSON.stringify({items:Array.from({length:30},(_,i)=>'line '+i)});
  const set=(seq,type,message,extra={})=>state.messages.set('e'+seq,{seq:String(seq),event_id:'e'+seq,type,message,...extra});
  const reply=seq=>set(seq,'model.response',{role:'assistant',content:'durable reply '+seq});
  const result=extra=>set(4,'tool.result',{role:'tool',tool_call_id:'c',content:long},extra);
  reply(1);
  const call=()=>set(3,'model.response',{role:'assistant',tool_calls:[{id:'c',function:{name:'test',arguments:long}}]});
  call();
  const view=createWorkspaceView(state,()=>{});
  const render=options=>view.render(options);
  const card=()=>transcript.children.find(row=>row.className.includes('tool-card'));
  const controls=()=>card().children[1];
  const details=()=>controls().children.find(child=>child.tagName==='DETAILS');
  const content=()=>details()?.children[1];
  const part=name=>content()?.children.find(child=>child.dataset.toolPart===name);
  function open(name){
    const fold=details();fold.open=true;
    const toggle=content()?.children[0]?.children?.find(c=>c.className==='tool-raw-toggle');if(toggle&&content().dataset.viewMode!=='raw')toggle.onclick();
    const viewport=part(name);Object.assign(viewport,{scrollHeight:900,clientHeight:200,scrollTop:0});
    return viewport;
  }
  const end=()=>scroller.scrollHeight-scroller.clientHeight;
  render();
  const latest=()=>chat.children[0].children.find(child=>child.className.includes('history-latest'));
  return {state,scroller,transcript,card,controls,details,content,part,render,renderPreviewFrame:view.renderPreviewFrame,open,reply,call,result,end,latest,document,thinking,resize:height=>{clientHeight=height;}};
}

test('tool completion and late outcome metadata keep unchanged folds and scrollports connected',t=>{
  const f=fixture(t),card=f.card(),details=f.details(),args=f.open('call');
  args.scrollTop=140;
  f.result();f.render();
  assert.equal(f.card(),card);
  assert.equal(f.details(),details);
  assert.equal(f.part('call'),args);
  assert.equal(details.open,true);
  assert.equal(args.scrollTop,140);
  const output=f.open('result');
  output.scrollTop=240;
  f.result({tool_effect:'unknown'});f.render();
  assert.equal(f.details(),details);
  assert.equal(f.part('result'),output);
  assert.equal(details.open,true);
  assert.equal(output.scrollTop,240);
  assert.match(f.content().textContent,/结果未确认/);
  assert.deepEqual(f.content().children.map(child=>child.dataset.toolPart??child.className),['msg-head tool-card-meta','tool-card-pretty','call','badge is-warn','result']);
});

test('wheel in tool output suspends both follow paths until the outer pane returns to its live tail',t=>{
  const f=fixture(t);
  f.result();f.render();
  const output=f.open('result'),outer=f.scroller;
  outer.scrollTop=f.end()-25;
  const before=outer.scrollTop;
  // An at-boundary wheel can arrive before or without an inner scroll event.
  output.scrollTop=output.scrollHeight-output.clientHeight;
  outer.dispatch('wheel',{target:output,deltaY:100,preventDefault:()=>assert.fail('native wheel canceled')});
  f.state.preview={run_id:'run',step_id:'step',attempt_id:'a',preview:{message:{content:'Growing preview'}}};
  f.render();assert.equal(outer.scrollTop,before);
  f.state.preview=null;f.reply(5);f.render();assert.equal(outer.scrollTop,before);
  assert.equal(output.scrollTop,700);
  outer.scrollTop=f.end();
  f.reply(6);f.render();assert.equal(outer.scrollTop,f.end(),'a frame before the outer scroll event still follows');
  outer.dispatch('scroll',{target:outer});
});

test('native nested scroll anchors the viewport; closing the fold does not resume follow',t=>{
  const f=fixture(t),outer=f.scroller,output=f.open('call');
  output.readTop=()=>680+f.transcript.children.indexOf(f.card())*55-outer.scrollTop;
  outer.scrollTop=f.end()-10;
  const before=outer.scrollTop,readerY=output.getBoundingClientRect().top;
  output.scrollTop=100;
  outer.dispatch('scroll',{target:output});
  f.reply(2);f.render();
  assert.equal(outer.scrollTop,before+55);
  assert.equal(output.getBoundingClientRect().top,readerY);
  // The automatic anchor adjustment must not be mistaken for user intent.
  outer.dispatch('scroll',{target:outer});
  f.reply(5);f.render();assert.equal(outer.scrollTop,before+55);
  f.details().open=false;
  outer.scrollTop=f.end()-5;
  const closeTop=outer.scrollTop;
  f.reply(6);f.render();assert.equal(outer.scrollTop,closeTop);
});

test('leaving the viewport near the tail stays held; outer End resumes at the true boundary',t=>{
  const f=fixture(t),outer=f.scroller,output=f.open('call');
  output.readTop=()=>750-outer.scrollTop;
  outer.scrollTop=f.end()-10;
  output.scrollTop=100;outer.dispatch('scroll',{target:output});
  outer.scrollTop=0;outer.dispatch('scroll',{target:outer});
  outer.scrollTop=f.end()-10;outer.dispatch('scroll',{target:outer});
  const near=outer.scrollTop;
  f.reply(5);f.render();assert.equal(outer.scrollTop,near);

  output.scrollTop=150;outer.dispatch('scroll',{target:output});
  outer.dispatch('keydown',{target:output,key:'End'});
  const before=outer.scrollTop;
  f.reply(6);f.render();assert.equal(outer.scrollTop,before);
  outer.scrollTop=f.end();outer.dispatch('scroll',{target:outer});
  output.scrollTop=200;outer.dispatch('scroll',{target:output});
  outer.dispatch('keydown',{target:outer,key:'End'});
  f.reply(7);f.render();assert.equal(outer.scrollTop,f.end());
});


test('near-tail interaction with a folded thought or tool holds even at the old true bottom',t=>{
  const f=fixture(t),outer=f.scroller;
  f.state.messages.set('e2',{seq:'2',event_id:'e2',type:'model.response',message:{role:'assistant',reasoning_content:'older thought'}});
  f.render();
  const thought=f.transcript.children[1].children.find(node=>node.tagName==='DETAILS');
  const tool=f.details();
  // New tool cards start collapsed, matching the thought in this test.
  assert.equal(tool.open,false);
  for(const fold of [thought,tool]){
    assert.ok(!fold.open);
    const summary=fold.children[0],start=outer.scrollTop;
    outer.dispatch('click',{target:summary});
    assert.equal(f.latest().hidden,false);
    for(let frame=0;frame<4;frame++){
      f.state.preview={run_id:'run',step_id:'step',attempt_id:'a',preview:{message:{content:'preview '+frame}}};
      f.render();outer.dispatch('scroll',{target:outer});
      assert.equal(outer.scrollTop,start);
    }
    f.state.preview=null;f.reply(f.state.messages.size+10);f.render();
    assert.equal(outer.scrollTop,start);assert.ok(!fold.open);
    f.latest().onclick();assert.equal(outer.scrollTop,f.end());assert.equal(f.latest().hidden,true);
  }
});

test('pure outer scrolling before scroll delivery holds near bottom; rapid reconciliation never resumes itself',t=>{
  const f=fixture(t),outer=f.scroller;
  outer.scrollTop=f.end()-12;
  const held=outer.scrollTop;
  f.reply(4);f.render();assert.equal(outer.scrollTop,held);
  outer.dispatch('scroll',{target:outer});
  for(let id=5;id<12;id++){
    f.reply(id);f.render();outer.dispatch('scroll',{target:outer});assert.equal(outer.scrollTop,held);
  }
  outer.scrollTop=f.end()-2;outer.dispatch('scroll',{target:outer});
  const near=outer.scrollTop;
  f.reply(12);f.render();assert.equal(outer.scrollTop,near);
  outer.scrollTop=f.end();outer.dispatch('scroll',{target:outer});
  f.reply(13);f.render();assert.equal(outer.scrollTop,f.end());
});

test('sibling resize follows live but layout clamping never reactivates a held viewport',t=>{
  const f=fixture(t),outer=f.scroller;
  f.render({beforeTail:({following})=>{assert.equal(following,true);f.resize(350);}});assert.equal(outer.scrollTop,f.end());
  outer.dispatch('click',{target:f.controls().children[0].children[0]});
  f.render({beforeTail:({following})=>{assert.equal(following,false);f.resize(405);outer.scrollTop=Math.min(outer.scrollTop,f.end());}});
  outer.dispatch('scroll',{target:outer});
  const held=outer.scrollTop;
  f.reply(5);f.render();assert.equal(outer.scrollTop,held);assert.equal(f.latest().hidden,false);
  selectSession(f.state,{id:'different'});f.render();
  assert.equal(f.latest().hidden,true);assert.equal(outer.scrollTop,f.end());
});

test('live appends while reading keep the visible anchor in place inside the sliding window',t=>{
  const f=fixture(t),outer=f.scroller;
  for(let id=4;id<=TRANSCRIPT_ROW_LIMIT+1;id++)f.reply(id);
  f.render();assert.equal(f.transcript.children.length,TRANSCRIPT_ROW_LIMIT);
  outer.scrollTop=990;
  for(const row of f.transcript.children)row.readTop=()=>1000+f.transcript.children.indexOf(row)*55-outer.scrollTop;
  outer.dispatch('scroll',{target:outer});
  const survivor=f.transcript.children[1],y=survivor.getBoundingClientRect().top;
  f.reply(TRANSCRIPT_ROW_LIMIT+2);f.render();
  assert.equal(f.transcript.children.length,TRANSCRIPT_ROW_LIMIT);
  assert.ok(f.transcript.children.includes(survivor));
  assert.equal(survivor.getBoundingClientRect().top,y);
  outer.dispatch('scroll',{target:outer});
  assert.equal(f.latest().hidden,false);
});


test('late invocation joins an already opened orphan result without collapsing it or losing focus',t=>{
  const f=fixture(t),outer=f.scroller;
  f.state.messages.delete('e3');f.result();f.reply(5);f.render();
  const orphan=f.card(),details=f.details(),content=f.content(),output=f.open('result');
  assert.equal(orphan.children[0].children[0].textContent,'工具调用');
  assert.deepEqual(content.children.map(child=>child.dataset.toolPart??child.className),['msg-head tool-card-meta','tool-card-pretty','result']);
  f.document.activeElement=output;output.scrollTop=150;
  outer.dispatch('focusin',{target:output});
  const top=outer.scrollTop;
  f.call();f.render();
  assert.equal(f.card(),orphan);
  assert.equal(orphan.children[0].children[0].textContent,'调用 test');
  assert.equal(f.details(),details);
  assert.equal(f.content(),content);
  assert.equal(f.part('result'),output);
  assert.deepEqual(content.children.map(child=>child.dataset.toolPart??child.className),['msg-head tool-card-meta','tool-card-pretty','call','result']);
  assert.equal(details.open,true);assert.equal(output.scrollTop,150);
  assert.equal(f.document.activeElement,output);assert.equal(outer.scrollTop,top);
  f.state.messages.delete('e3');f.render();
  assert.equal(f.card(),orphan);
  assert.equal(orphan.children[0].children[0].textContent,'工具调用');
  assert.equal(f.details(),details);
  assert.equal(f.content(),content);
  assert.equal(f.part('result'),output);
  assert.deepEqual(content.children.map(child=>child.dataset.toolPart??child.className),['msg-head tool-card-meta','tool-card-pretty','result']);
  assert.equal(details.open,true);assert.equal(output.scrollTop,150);
  assert.equal(f.document.activeElement,output);assert.equal(outer.scrollTop,top);
});


test('programmatic streaming thought scroll remains live; native scrolling inside the thought holds the outer pane',t=>{
  const f=fixture(t),outer=f.scroller;
  f.state.preview={run_id:'run',step_id:'step',attempt_id:'a',preview:{message:{reasoning_content:'thought'}}};
  f.render();
  const live=f.thinking.parentElement;
  assert.equal(live.open,false,'streaming thought starts collapsed to prevent fast-model flicker');
  live.open=true;live.dispatch('toggle');
  assert.equal(f.thinking.scrollTop,200);
  outer.dispatch('scroll',{target:f.thinking});
  f.reply(4);f.render();assert.equal(outer.scrollTop,f.end());
  f.thinking.scrollTop=100;outer.dispatch('scroll',{target:f.thinking});
  const held=outer.scrollTop;
  f.reply(5);f.render();assert.equal(outer.scrollTop,held);
  assert.equal(f.thinking.scrollTop,100);
});

test('local preview shares live follow and does not pull away from pending questions or older history',t=>{
  const f=fixture(t),outer=f.scroller;
  const paint=content=>{
    f.state.preview={run_id:'run',step_id:'step',attempt_id:'a',preview:{message:{content,reasoning_content:'thought'}}};
    f.renderPreviewFrame();
  };
  const tail=f.end();assert.equal(outer.scrollTop,tail);
  f.state.data.pending_question_id='pending';
  paint('one');assert.ok(f.end()>tail);assert.equal(outer.scrollTop,tail);
  delete f.state.data.pending_question_id;
  paint('two');assert.equal(outer.scrollTop,f.end());
  f.state.timeline.archive={messages:new Map(f.state.messages),before:null,after:null};
  f.render();outer.scrollTop=123;
  const rows=[...f.transcript.children];
  paint('three');assert.equal(outer.scrollTop,123);
  assert.ok(rows.every((row,i)=>row===f.transcript.children[i]));
});

test('inserts turn dividers between user turns and reuses cached divider nodes', t => {
  const f = fixture(t);
  f.state.messages.clear();
  f.state.messages.set('u1', {seq: '1', event_id: 'u1', type: 'user.message', turn_index: 1, message: {role: 'user', content: 'first'}});
  f.state.messages.set('a1', {seq: '2', event_id: 'a1', type: 'model.response', message: {role: 'assistant', content: 'reply 1'}});
  f.state.messages.set('u2', {seq: '3', event_id: 'u2', type: 'user.message', turn_index: 2, message: {role: 'user', content: 'second'}});
  f.state.messages.set('a2', {seq: '4', event_id: 'a2', type: 'model.response', message: {role: 'assistant', content: 'reply 2'}});
  f.render();
  const divs = f.transcript.children.filter(n => n.className === 'turn-divider');
  assert.equal(divs.length, 2);
  assert.equal(divs[0].getAttribute('role'), 'separator');
  assert.match(divs[0].textContent, /第 1 轮开始/);
  assert.match(divs[1].textContent, /第 2 轮开始/);
  f.state.messages.set('a3', {seq: '5', event_id: 'a3', type: 'model.response', message: {role: 'assistant', content: 'more'}});
  f.render();
  assert.equal(f.transcript.children.find(n => n.className === 'turn-divider'), divs[0], 'divider node reused');
});

test('history page dividers use backend global turn indexes', t => {
  const f = fixture(t);
  f.state.messages.clear();
  const user = (seq, turn) => ({seq:String(seq),event_id:'u'+seq,type:'user.message',turn_index:turn,message:{role:'user',content:'turn '+turn}});
  const reply = seq => ({seq:String(seq),event_id:'a'+seq,type:'model.response',message:{role:'assistant',content:'reply '+seq}});
  f.state.timeline.archive = {messages:new Map([
    ['u1',user(1,7)],['a1',reply(2)],['u2',user(3,8)],['a2',reply(4)],['u3',user(5,9)],['a3',reply(6)],
  ]),before:null,after:null};
  f.render();
  const divs = f.transcript.children.filter(n => n.className === 'turn-divider');
  assert.equal(divs.length, 3);
  assert.match(divs[0].textContent, /第 7 轮开始/);
  assert.match(divs[1].textContent, /第 8 轮开始/);
  assert.match(divs[2].textContent, /第 9 轮开始/);
});
