import test from 'node:test';
import assert from 'node:assert/strict';
import {setImmediate} from 'node:timers/promises';
import {createProgressView} from '../../static/progress.mjs';
import {createState,selectSession} from '../../static/state.mjs';
import {Node,doc,descendants} from './fake-dom.mjs';
const at='2026-11-23T12:00:00Z';
const documentValue=()=>({goals:[],constraints:[],established_facts:[],hypotheses:[],unknowns:[],completed_operations:[],pending:[],blockers:[],next_actions:[]});
const response=(id='s',revision=1,text='Original checkpoint')=>({session_id:id,scope:'session_main',revision,status:'stale',source_cutoff:'3',sources:[{text:'<hidden evidence>'}],summary:revision===0?null:{session_id:id,scope:'session_main',revision,created_at:at,document:{...documentValue(),established_facts:[{text,evidence_refs:['hidden-evidence-id']}],next_actions:['Next action']}}});
function fixture(t,handler){
  const elements=new Map(),node=id=>{if(!elements.has(id))elements.set(id,new Node('div'));return elements.get(id);};
  const old=globalThis.document;globalThis.document={...doc,getElementById:node};t.after(()=>{globalThis.document=old;});
  const state=createState();state.authenticated=true;selectSession(state,{id:'s'});state.capabilities=new Set(['session.progress.get','session.progress.history','session.progress.save']);
  const calls=[],errors=[];const view=createProgressView(state,{rpc:{call:async(method,params)=>{calls.push({method,params});return handler(method,params);}},onError:e=>errors.push(e.message)});view.render();
  const show=value=>{node('progress-panel').dataset.tabActive=String(value);view.render();};
  const note=(id,seq,type='progress.updated')=>{state.events.set(id,{type,event_id:id,seq});view.render();};
  return {state,view,node,calls,errors,show,note,card:()=>node('progress-overview')};
}

test('progress remains dormant outside its tab and unavailable on old Core',async t=>{
  const f=fixture(t,()=>response());f.note('event','4');assert.equal(f.calls.length,0);
  f.state.capabilities.delete('session.progress.get');f.show(true);await f.view.refresh();
  assert.equal(f.calls.length,0);assert.equal(f.node('progress-controls').hidden,true);
});

test('first visible entry reads once and safely puts only the title and time in a closed disclosure',async t=>{
  const read=Promise.withResolvers();const f=fixture(t,()=>read.promise);
  f.node('inspector').hidden=true;f.show(true);assert.equal(f.calls.length,0);
  f.node('inspector').hidden=false;f.view.render();f.view.render();await f.view.refresh();
  assert.equal(f.calls.length,1);assert.equal(f.node('progress-refresh').disabled,true);
  read.resolve(response('s',1,'<img> 已完成调试'));await setImmediate();
  const card=f.card().childNodes[0];
  assert.equal(card.tagName,'DETAILS');assert.equal(card.getAttribute('open'),null);assert.ok(!card.open);
  assert.deepEqual(card.childNodes.map(n=>n.tagName),['SUMMARY','P']);
  const [header,body]=card.childNodes;
  assert.equal(header.childNodes[0].textContent,'<img> 已完成调试');assert.ok(header.contains(descendants(card).find(n=>n.tagName==='TIME')));
  assert.doesNotMatch(header.textContent,/Next action|模型汇报|人工汇报/);assert.match(body.textContent,/Next action/);
  assert.equal(descendants(card).find(n=>n.tagName==='TIME').getAttribute('datetime'),at);
  assert.match(card.textContent,/<img> 已完成调试.*Next action/s);
  assert.doesNotMatch(card.textContent,/hidden evidence|hidden-evidence-id|版本/);
  assert.ok(!descendants(card).some(n=>n.tagName==='IMG'||n.tagName==='TEXTAREA'));
  f.show(false);f.show(true);
  assert.deepEqual(f.calls,[{method:'session.progress.get',params:{session_id:'s'}}]);
});

test('known report sources stay visible on a tool-result refresh without exposing generator details',async t=>{
  const human=response('s',1,'Manual checkpoint'), model=response('s',2,'Model checkpoint'), newer=response('s',3,'Other checkpoint');
  human.summary.generated_by={kind:'user',identifier:'private-operator'};
  model.summary.generated_by={kind:'model',run_id:'private-run',selection:{model:'private-model'}};
  newer.summary.generated_by={kind:'unknown-private-kind'};
  const answers=[human,model,newer], f=fixture(t,()=>answers.shift());
  const header=()=>f.card().children[0].children[0];
  f.show(true);await setImmediate();
  assert.match(header().textContent,/人工汇报/);
  assert.doesNotMatch(f.card().textContent,/模型汇报|private-operator/);
  f.note('model-result','5','tool.result');await setImmediate();
  assert.equal(f.calls.length,2);
  assert.match(header().textContent,/Model checkpoint.*模型汇报/);
  assert.doesNotMatch(f.card().textContent,/人工汇报|private-run|private-model/);
  assert.equal(descendants(header()).find(n=>n.tagName==='TIME').getAttribute('datetime'),at);
  f.note('newer-report','6');await setImmediate();
  assert.match(header().textContent,/Other checkpoint/);
  assert.doesNotMatch(f.card().textContent,/模型汇报|人工汇报|unknown-private-kind/);
  assert.deepEqual(f.errors,[]);
});

test('visible progress rereads committed notices only and folds multiple queued versions',async t=>{
  const reads=[];const f=fixture(t,()=>{const read=Promise.withResolvers();reads.push(read);return read.promise;});
  f.show(true);f.note('unrelated','1','request.snapshot');assert.equal(reads.length,1);
  f.note('older','2');f.note('newest','3');assert.equal(reads.length,1);
  reads[0].resolve(response('s',0));await setImmediate();
  assert.equal(reads.length,2);
  reads[1].resolve(response('s',2,'Newest report'));await setImmediate();
  assert.match(f.card().textContent,/Newest report/);
  f.note('caught-up-older','2');assert.equal(reads.length,2);
  f.show(false);f.note('later','9');assert.equal(reads.length,2);
  f.show(true);assert.equal(reads.length,3);
  reads[2].resolve(response('s',3,'After reopening'));await setImmediate();
  assert.match(f.card().textContent,/After reopening/);
});

test('reports no saved record and never renders a malformed or out-of-scope report',async t=>{
  const results=[response('wrong'),response('s',0),response()];results[2].summary.created_at='invalid';
  const f=fixture(t,()=>results.shift());await f.view.refresh();
  assert.equal(f.errors.length,1);assert.equal(f.card().textContent,'');
  await f.view.refresh();assert.match(f.card().textContent,/还没有进展汇报.*提醒.*不会自动生成/);
  assert.equal(f.node('progress-status').textContent,'');
  await f.view.refresh();assert.equal(f.errors.length,2);assert.match(f.card().textContent,/还没有进展汇报/);
});

test('late reads and failures cannot revive an old session or connection',async t=>{
  const reads=[];const f=fixture(t,()=>{const read=Promise.withResolvers();reads.push(read);return read.promise;});
  const first=f.view.refresh();selectSession(f.state,{id:'other'});f.view.render();
  reads[0].resolve(response());await first;assert.equal(f.card().textContent,'');
  const second=f.view.refresh();f.state.connectionEpoch++;f.view.render();
  const third=f.view.refresh();reads[1].reject(Error('obsolete'));await second;
  assert.equal(f.node('progress-refresh').disabled,true);assert.deepEqual(f.errors,[]);
  reads[2].resolve(response('other'));await third;assert.match(f.card().textContent,/Original checkpoint/);
});

test('durable evidence and failed updates refresh the label without changing the report layout',async t=>{
  const answers=[{...response(),status:'current'}, {...response(),status:'stale',stale:true},
    {...response(),status:'update_failed',stale:true,last_error:{detail:'do not expose internals'}}, {...response('s',2,'Fresh report'),status:'current'}];
  const f=fixture(t,()=>answers.shift());f.show(true);await setImmediate();
  const original=f.card().children[0];original.open=true;
  assert.equal(f.node('progress-status').textContent,'');
  f.note('evidence','2','user.message');await setImmediate();
  assert.match(f.node('progress-status').textContent,/已过时/);
  assert.equal(f.card().children[0],original);assert.equal(original.open,true);
  original.open=false;
  f.note('failure','3','progress.failed');await setImmediate();
  assert.match(f.card().textContent,/Original checkpoint/);
  assert.match(f.node('progress-status').textContent,/更新失败/);
  assert.equal(f.card().children[0],original);assert.equal(original.open,false);
  original.open=true;
  assert.doesNotMatch(f.node('progress-status').textContent,/do not expose internals/);
  f.note('fixed','4');await setImmediate();assert.match(f.card().textContent,/Fresh report/);
  assert.notEqual(f.card().children[0],original);assert.ok(!f.card().children[0].open);
  assert.equal(f.node('progress-status').textContent,'');assert.equal(f.calls.length,4);
});

test('a different session starts closed even at the same saved revision',async t=>{
  const f=fixture(t,(_method,{session_id})=>response(session_id));await f.view.refresh();
  const original=f.card().children[0];original.open=true;
  selectSession(f.state,{id:'other'});await f.view.refresh();
  const next=f.card().children[0];assert.equal(next.tagName,'DETAILS');assert.notEqual(next,original);assert.ok(!next.open);
});
