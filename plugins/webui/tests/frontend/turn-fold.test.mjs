import test from 'node:test';
import assert from 'node:assert/strict';
import {createState,selectSession} from '../../static/state.mjs';
import {createWorkspaceView} from '../../static/views/workspace.mjs';
import {Node,doc,descendants} from './fake-dom.mjs';

function fixture(t){
  const nodes=new Map();
  const node=id=>{
    if(!nodes.has(id))nodes.set(id,Object.assign(new Node('div'),{id,scrollTop:0,scrollHeight:0,clientHeight:0}));
    return nodes.get(id);
  };
  node('conversation-scroll').insertBefore=()=>{};
  const previous=Object.getOwnPropertyDescriptor(globalThis,'document');
  Object.defineProperty(globalThis,'document',{configurable:true,value:{...doc,getElementById:node,querySelectorAll:()=>[]}});
  t.after(()=>{if(previous)Object.defineProperty(globalThis,'document',previous);else delete globalThis.document;});
  const state=createState();
  state.authenticated=true;
  selectSession(state,{id:'turn-session'});
  state.data={session:{id:'turn-session'},active_run_id:null,controls:{},runs:[]};
  const set=(id,type,seq,extra={})=>state.messages.set(id,{event_id:id,seq:String(seq),type,created_at:`2026-11-24T10:00:${String(seq).padStart(2,'0')}.000000Z`,...extra});
  const view=createWorkspaceView(state,()=>{});
  const render=()=>{view.render();return node('transcript-list');};
  const work=transcript=>{
    const groups=descendants(transcript).filter(child=>child.className==='turn-work');
    return {groups,details:groups.map(group=>descendants(group).find(child=>child.className==='turn-work-details')),body:groups.map(group=>descendants(group).find(child=>child.className==='turn-work-body'))};
  };
  return {state,node,view,render,work,set};
}

function addWorkTurn(f,{final='最终答案',runStatus='completed'}={}){
  f.set('u1','user.message',1,{turn_index:1,message:{role:'user',content:'请检查文件'}});
  f.set('m1','model.response',2,{run_id:'run-1',request_duration_ms:2000,message:{role:'assistant',reasoning_content:'先读取文件',content:'准备调用工具',
    tool_calls:[{id:'call-1',function:{name:'file_read',arguments:'{"path":"note.txt"}'}}]}});
  f.set('r1','tool.result',3,{duration_ms:1000,message:{role:'tool',tool_call_id:'call-1',content:'文件内容'}});
  f.set('m2','model.response',7,{run_id:'run-1',request_duration_ms:1000,message:{role:'assistant',reasoning_content:'最终思考',content:final}});
  f.state.data={session:{id:'turn-session'},active_run_id:null,controls:{},runs:[{id:'run-1',status:runStatus}]};
}

test('completed turns collapse non-answer work above the final answer and preserve expansion',t=>{
  const f=fixture(t);addWorkTurn(f);
  const transcript=f.render();
  assert.deepEqual(transcript.children.map(child=>child.className),[
    'turn-divider','msg-row msg-user','turn-work','msg-row msg-assistant',
  ]);
  const {groups,details,body}=f.work(transcript);
  assert.equal(groups.length,1);
  assert.equal(details[0].open,false,'completed turn starts folded');
  assert.equal(details[0].dataset.collapsible,'true');
  assert.equal(details[0].dataset.status,'completed');
  assert.match(details[0].children[0].textContent,/^已工作 7 秒$/);
  assert.equal(details[0].children[0].getAttribute('aria-expanded'),'false');
  const bodyChildren=body[0].children;
  assert.deepEqual(bodyChildren.map(child=>child.tagName==='DETAILS'?'reasoning':child.className),[
    'msg-row msg-assistant has-reasoning','msg-row msg-tool tool-card','reasoning',
  ]);
  assert.match(body[0].textContent,/先读取文件/);
  assert.match(body[0].textContent,/最终思考/);
  const final=transcript.children[3];
  assert.match(final.className,/msg-assistant/);
  assert.match(final.textContent,/最终答案/);
  assert.doesNotMatch(final.textContent,/最终思考/,'final reasoning belongs to the work fold');
  assert.match(body[0].textContent,/准备调用工具/);
  const groupsNode=groups[0],detailsNode=details[0],finalNode=final,bodyNode=body[0].children[0];
  // User expansion survives reconciliation and keeps the same DOM nodes.
  details[0].open=true;details[0].dispatch('toggle');
  const next=f.render();
  const after=f.work(next);
  assert.equal(after.details[0],detailsNode);
  assert.equal(after.details[0].open,true);
  assert.equal(after.details[0].children[0].getAttribute('aria-expanded'),'true');
  assert.equal(after.groups[0],groupsNode);
  assert.equal(after.body[0].children[0],bodyNode);
  assert.equal(next.children[3],finalNode);
});

test('running and failed turns stay expanded without collapsing control',t=>{
  const f=fixture(t);addWorkTurn(f,{runStatus:'failed'});
  let {details}=f.work(f.render());
  assert.equal(details[0].open,true);
  assert.equal(details[0].dataset.collapsible,'false');
  assert.equal(details[0].dataset.status,'failed');
  assert.equal(details[0].children[0].textContent,'本轮失败');
  assert.equal(details[0].children[0].getAttribute('aria-disabled'),'true');

  f.state.data={session:{id:'turn-session'},active_run_id:'run-1',controls:{},runs:[{id:'run-1',status:'active'}]};
  ({details}=f.work(f.render()));
  assert.equal(details[0].open,true);
  assert.equal(details[0].dataset.collapsible,'false');
  assert.equal(details[0].dataset.status,'running');
  assert.equal(details[0].children[0].textContent,'正在工作');
  // The non-collapsible summary refuses a native toggle request.
  const prevented=details[0].children[0].onclick({preventDefault(){return true;}});
  assert.equal(prevented,undefined);
});

test('single-answer turns and trailing notices remain outside any work fold',t=>{
  const f=fixture(t);
  f.set('u1','user.message',1,{turn_index:1,message:{role:'user',content:'直接回答'}});
  f.set('a1','model.response',2,{run_id:'run-1',message:{role:'assistant',content:'这是一个简单回答'}});
  f.set('n1','team.mode.changed',3,{injection:{origin:'team_message'},message:{role:'user',content:'通知'}});
  f.state.data={session:{id:'turn-session'},active_run_id:null,controls:{},runs:[{id:'run-1',status:'completed'}]};
  const transcript=f.render();
  assert.equal(f.work(transcript).groups.length,0);
  assert.deepEqual(transcript.children.map(child=>child.className),[
    'turn-divider','msg-row msg-user','msg-row msg-assistant','msg-row msg-system msg-notice',
  ]);
  assert.match(transcript.children[2].textContent,/这是一个简单回答/);
  assert.match(transcript.children[3].textContent,/通知/);

  // A turn with work and a trailing notice keeps the notice after the answer.
  f.state.messages.clear();
  addWorkTurn(f);
  f.set('n2','team.mode.changed',8,{injection:{origin:'team_message'},message:{role:'user',content:'尾随通知'}});
  const withTail=f.render();
  const children=withTail.children;
  assert.equal(children.at(-2).className,'msg-row msg-assistant');
  assert.match(children.at(-2).textContent,/最终答案/);
  assert.equal(children.at(-1).className,'msg-row msg-system msg-notice');
  assert.match(children.at(-1).textContent,/尾随通知/);
});

test('a tail window without the user row still folds completed work',t=>{
  const f=fixture(t);addWorkTurn(f);
  f.state.messages.delete('u1');
  const transcript=f.render();
  assert.deepEqual(transcript.children.map(child=>child.className),[
    'turn-work','msg-row msg-assistant',
  ]);
  const {groups,details,body}=f.work(transcript);
  assert.equal(groups.length,1);
  assert.equal(details[0].open,false);
  assert.equal(details[0].dataset.collapsible,'true');
  assert.match(body[0].textContent,/准备调用工具/);
  assert.match(transcript.children[1].textContent,/最终答案/);
});

test('intermediate answers stay visible between separate work folds',t=>{
  const f=fixture(t);
  f.set('u1','user.message',1,{turn_index:1,message:{role:'user',content:'继续检查'}});
  f.set('m1','model.response',2,{run_id:'run-1',request_duration_ms:1000,message:{role:'assistant',reasoning_content:'第一段思考',content:'',
    tool_calls:[{id:'call-1',function:{name:'file_read',arguments:'{"path":"a.txt"}'}}]}});
  f.set('r1','tool.result',3,{duration_ms:1000,message:{role:'tool',tool_call_id:'call-1',content:'A'}});
  f.set('a1','model.response',5,{run_id:'run-1',request_duration_ms:1000,message:{role:'assistant',content:'中间回答'}});
  f.set('m2','model.response',6,{run_id:'run-1',request_duration_ms:1000,message:{role:'assistant',reasoning_content:'第二段思考',content:'',
    tool_calls:[{id:'call-2',function:{name:'file_read',arguments:'{"path":"b.txt"}'}}]}});
  f.set('r2','tool.result',7,{duration_ms:1000,message:{role:'tool',tool_call_id:'call-2',content:'B'}});
  f.set('a2','model.response',9,{run_id:'run-1',request_duration_ms:1000,message:{role:'assistant',content:'最终回答'}});
  f.state.data={session:{id:'turn-session'},active_run_id:null,controls:{},runs:[{id:'run-1',status:'completed'}]};
  const transcript=f.render();
  assert.deepEqual(transcript.children.map(child=>child.className),[
    'turn-divider','msg-row msg-user','turn-work','msg-row msg-assistant','turn-work','msg-row msg-assistant',
  ]);
  const {groups,body}=f.work(transcript);
  assert.equal(groups.length,2);
  assert.match(body[0].textContent,/第一段思考/);
  assert.match(body[0].textContent,/A/);
  assert.doesNotMatch(body[0].textContent,/中间回答/);
  assert.match(transcript.children[3].textContent,/中间回答/);
  assert.match(body[1].textContent,/第二段思考/);
  assert.match(body[1].textContent,/B/);
  assert.match(transcript.children[5].textContent,/最终回答/);
});
