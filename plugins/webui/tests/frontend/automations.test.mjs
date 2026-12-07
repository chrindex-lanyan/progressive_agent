import test from 'node:test';
import assert from 'node:assert/strict';
import {createAutomationsView,scheduleDefinition,scheduleTime} from '../../static/automations.mjs';
import {createState,selectSession} from '../../static/state.mjs';
import {Node,doc,descendants} from './fake-dom.mjs';
const caps=['automation.list','automation.save','automation.set_enabled','automation.delete','automation.runs'];
const row={id:'a',session_id:'s',title:'<img src=x onerror=bad()>',prompt:'task',due_at:'2026-11-08T00:00:00.000Z',next_due_at:'2026-11-08T00:00:00.000Z',timezone:'Asia/Shanghai',interval_seconds:60,enabled:true,revision:1};
function fixture(t,handler){
  const elements=new Map();const node=id=>{if(!elements.has(id))elements.set(id,new Node('div'));return elements.get(id);};
  const old=globalThis.document;globalThis.document={...doc,getElementById:node};t.after(()=>{globalThis.document=old;});
  const state=createState();state.authenticated=true;selectSession(state,{id:'s'});state.capabilities=new Set(caps);
  const calls=[],errors=[];const view=createAutomationsView(state,{rpc:{call:async(method,params)=>{calls.push({method,params});return handler(method,params);}},onError:e=>errors.push(e.message)});view.render();
  return {state,view,node,calls,errors};
}
test('schedule uses an explicit UTC instant and preserves elapsed interval across zones',()=>{
  const value=scheduleDefinition({...row,enabled:true,interval_seconds:'60',due_at:'2026-11-08T08:00:00+08:00'},'s','a',2);
  assert.equal(value.due_at,'2026-11-08T00:00:00.000Z');assert.equal(value.expected_revision,2);assert.equal(value.interval_seconds,60);
  assert.match(scheduleTime(value.due_at,'Asia/Shanghai'),/08:00:00/);
  assert.match(scheduleTime(value.due_at,'No/SuchZone'),/UTC/);
  assert.throws(()=>scheduleDefinition({...row,due_at:'2026-11-08T08:00:00'},'s','a',0),/时区偏移/);
  assert.throws(()=>scheduleDefinition({...row,interval_seconds:'59'},'s','a',0),/周期间隔/);
});
test('legacy Core has no implicit schedule RPC and fields are disabled',async t=>{
  const f=fixture(t,()=>{throw Error('must not call');});f.state.capabilities.clear();f.view.render();await f.view.refresh();await f.view.results('a');await f.view.save();assert.equal(f.calls.length,0);assert.equal(f.node('automations-controls').hidden,true);
});
test('list validates scope and displays titles as text',async t=>{
  const f=fixture(t,()=>({session_id:'s',automations:[row]}));await f.view.refresh();assert.equal(f.calls.length,1);
  assert.match(f.node('automations-list').textContent,/<img/);assert.equal(descendants(f.node('automations-list')).some(n=>n.tagName==='IMG'),false);
});
test('late list success and errors cannot affect another session',async t=>{
  let resolve,reject;const f=fixture(t,()=>new Promise((ok,no)=>{resolve=ok;reject=no;}));
  let pending=f.view.refresh();selectSession(f.state,{id:'other'});f.view.render();resolve({session_id:'s',automations:[row]});await pending;assert.equal(f.node('automations-list').textContent,'');
  pending=f.view.refresh();selectSession(f.state,{id:'third'});f.view.render();reject(Error('late'));await pending;assert.deepEqual(f.errors,[]);
});
test('latest list wins and malformed cross-scope rows fail closed',async t=>{
  const resolvers=[];const f=fixture(t,()=>new Promise(ok=>resolvers.push(ok)));const first=f.view.refresh(),second=f.view.refresh();
  resolvers[1]({session_id:'s',automations:[{...row,title:'new'}]});await second;resolvers[0]({session_id:'s',automations:[row]});await first;assert.match(f.node('automations-list').textContent,/new/);assert.doesNotMatch(f.node('automations-list').textContent,/<img/);
  const third=f.view.refresh();resolvers[2]({session_id:'s',automations:[{...row,session_id:'foreign'}]});await third;assert.equal(f.errors.length,1);
});
test('CAS save sends frozen revision and preserves stable identity on response failure',async t=>{
  let fail=true;const f=fixture(t,(method,p)=>{if(method==='automation.save'){if(fail)throw Error('conflict');return {...row,...p,revision:2};}return {session_id:'s',automations:[row]};});
  f.view.edit(row);f.node('automation-prompt').value='edited';await f.view.save();assert.equal(f.calls[0].params.id,'a');assert.equal(f.calls[0].params.expected_revision,1);assert.equal(f.node('automation-save').disabled,true);
  f.view.edit(row);assert.equal(f.node('automation-save').disabled,true);f.node('automation-new').onclick();assert.equal(f.node('automation-save').disabled,true);
  await f.view.save();assert.equal(f.calls.length,1);await f.view.refresh();assert.equal(f.node('automation-save').disabled,false);fail=false;await f.view.save();assert.equal(f.calls[2].params.id,'a');
});
test('result selection fences late responses and distinguishes queued from completed',async t=>{
  const pending=[];const f=fixture(t,()=>new Promise(ok=>pending.push(ok)));
  const first=f.view.results('a'),second=f.view.results('b');
  const response=id=>({session_id:'s',automation_id:id,offset:0,has_more:false,runs:[{id:'r',session_id:'s',automation_id:id,status:'queued',scheduled_at:row.due_at}],session_state:{}});
  pending[1](response('b'));await second;pending[0](response('a'));await first;
  assert.match(f.node('automation-results').textContent,/已入队/);assert.doesNotMatch(f.node('automation-results').textContent,/运行已完成/);
});
test('late save failure does not contaminate another session or lock its draft',async t=>{
  let reject;const f=fixture(t,()=>new Promise((_,no)=>{reject=no;}));f.view.edit(row);const pending=f.view.save();selectSession(f.state,{id:'other'});f.view.render();reject(Error('old mutation'));await pending;
  assert.deepEqual(f.errors,[]);assert.equal(f.node('automation-save').disabled,false);assert.equal(f.node('automation-title').value,'');
});
test('capability loss invalidates a pending result and reconnect requests reconciliation',async t=>{
  let resolve;const f=fixture(t,()=>new Promise(ok=>{resolve=ok;}));const pending=f.view.results('a');f.state.capabilities.delete('automation.runs');resolve({session_id:'s',automation_id:'a',offset:0,runs:[]});await pending;assert.equal(f.node('automation-results').textContent,'');
});
test('ordinary renders retain the loaded cards and sample capabilities once per paint',async t=>{
  const batch=Array.from({length:32},(_,i)=>({...row,id:String(i),title:'Task '+i}));
  let data=batch;
  const f=fixture(t,()=>({session_id:'s',automations:data}));await f.view.refresh();
  const list=f.node('automations-list'),cards=[...list.children],buttons=descendants(list).filter(n=>n.tagName==='BUTTON');
  assert.equal(cards.length,32);assert.equal(buttons.length,128);
  let replacements=0;const replace=list.replaceChildren.bind(list);
  list.replaceChildren=(...nodes)=>{replacements++;replace(...nodes);};
  const queries=[];f.state.capabilities.has=cap=>{queries.push(cap);return Set.prototype.has.call(f.state.capabilities,cap);};
  for(let i=0;i<3;i++){
    queries.length=0;f.view.render();assert.deepEqual(queries.slice().sort(),caps.slice().sort());
  }
  assert.equal(replacements,0);assert.ok(cards.every((card,i)=>card===list.children[i]));assert.ok(buttons.every(button=>list.contains(button)));
  f.state.capabilities.delete('automation.runs');await buttons[2].onclick();assert.equal(f.calls.length,1);
  f.view.render();const actions=()=>descendants(list.children[0]).filter(n=>n.tagName==='BUTTON');
  assert.deepEqual(actions().map(b=>b.disabled),[false,false,true,false]);
  data=[{...batch[0],title:'Revised',revision:2}];await f.view.refresh();assert.equal(list.children.length,1);assert.match(list.textContent,/Revised/);
  actions()[0].onclick();assert.equal(f.node('automation-title').value,'Revised');
  selectSession(f.state,{id:'other'});f.view.render();assert.equal(list.children.length,0);assert.equal(f.node('automation-title').value,'');
  queries.length=0;f.view.render();assert.deepEqual(queries.sort(),['automation.list','automation.save']);
  selectSession(f.state,null);queries.length=0;f.view.render();assert.deepEqual(queries,[]);
});
test('busy blocks all row actions; conflict permits only results until refresh',async t=>{
  let reject;const f=fixture(t,method=>method==='automation.set_enabled'?new Promise((_,no)=>{reject=no;}):{session_id:'s',automations:[row]});
  await f.view.refresh();const actions=()=>descendants(f.node('automations-list')).filter(n=>n.tagName==='BUTTON');
  const pending=actions()[1].onclick();assert.deepEqual(actions().map(b=>b.disabled),[true,true,true,true]);
  reject(Error('conflict'));await pending;assert.deepEqual(actions().map(b=>b.disabled),[true,true,false,true]);
  await f.view.refresh();assert.deepEqual(actions().map(b=>b.disabled),[false,false,false,false]);
});
