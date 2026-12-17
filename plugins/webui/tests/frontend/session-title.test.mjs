import test from 'node:test';
import assert from 'node:assert/strict';
import {createState,selectSession} from '../../static/state.mjs';
import {createTitleControls} from '../../static/views/workspace.mjs';
import {doc,descendants} from './fake-dom.mjs';

function fixture(call){
  const state=createState(),requests=[];
  state.authenticated=true;state.capabilities.add('session.title.set');
  const select=(id,title,lifecycle='active')=>{
    selectSession(state,{id,title});state.data={session:{id,title},metadata:{lifecycle}};
  };
  select('a','Untitled');
  let refreshes=0,renders=0;
  const {form,sync}=createTitleControls(state,{document:doc,render:()=>{renders++;sync();},refresh:()=>refreshes++,rpc:{call:(method,args)=>{
    requests.push([method,args]);return call(method,args);
  }}});
  const all=descendants(form), input=all.find(n=>n.id==='manage-session-title');
  const save=all.find(n=>n.type==='submit'),reload=all.find(n=>n.type==='button');
  assert.equal(save.getAttribute('aria-label'),'保存标题');
  assert.equal(reload.getAttribute('aria-label'),'重读标题');
  assert.ok(descendants(save).some(n=>n.tagName==='SVG'));
  assert.ok(descendants(reload).some(n=>n.tagName==='SVG'));
  const status=all.find(n=>n.id==='manage-title-status'),note=all.find(n=>n.id==='manage-title-note');
  const type=text=>{input.value=text;input.dispatch('input');};
  const submit=()=>form.dispatch('submit',{preventDefault(){}});
  sync();
  return {state,requests,form,input,save,reload,status,note,select,type,submit,sync,refreshes:()=>refreshes,renders:()=>renders};
}

test('labelled native form submits an operator rename; escapes a dirty draft without a write',async()=>{
  const f=fixture(async(_method,{session_id,title})=>({session_id,title,replayed:false}));
  assert.equal(f.input.value,'Untitled');
  assert.equal(descendants(f.form).find(n=>n.tagName==='LABEL').htmlFor,f.input.id);
  assert.equal(f.status.getAttribute('role'),'status');
  assert.equal(f.save.disabled,true);
  f.type('不要保存');
  let escaped=false,stopped=false;
  f.form.dispatch('keydown',{key:'Escape',preventDefault(){escaped=true;},stopPropagation(){stopped=true;}});
  assert.equal(escaped&&stopped,true);
  assert.equal(f.input.value,'Untitled');
  assert.equal(f.requests.length,0);
  f.type('  <b>人工标题</b>  ');
  await f.submit();
  assert.equal(f.requests.length,1);
  const [[method,{operation_id,...params}]]=f.requests;
  assert.equal(method,'session.title.set');
  assert.match(operation_id,/^[a-f0-9-]{36}$/i);
  assert.deepEqual(params,{session_id:'a',expected_title:'Untitled',title:'<b>人工标题</b>'});
  assert.equal(f.state.session.title,'<b>人工标题</b>');
  assert.equal(f.state.data.session.title,'<b>人工标题</b>');
  assert.equal(f.refreshes(),1);
  assert.equal(f.renders(),1);
});

test('transient action busy locks the title editor without showing a busy warning',()=>{
  const f=fixture(async()=>({}));
  f.state.busy.add('action');f.sync();
  assert.equal(f.input.disabled,true);
  assert.equal(f.note.textContent,'','a transient action must not flash an explanatory warning');
  f.state.busy.delete('action');
  f.state.data.management_pending=true;f.sync();
  assert.equal(f.input.disabled,true);
  assert.match(f.note.textContent,/会话管理操作正在进行/);
});
test('unsupported, archived and read-only workspace cannot submit a rename',async()=>{
  const f=fixture(assert.fail);
  f.state.capabilities.clear();f.sync();await f.submit();
  assert.equal(f.form.hidden,true);
  f.state.capabilities.add('session.title.set');f.select('a','已归档','archived');f.sync();f.type('取消归档？');await f.submit();
  assert.equal(f.form.hidden,false);
  assert.equal(f.input.disabled,true);
  assert.match(f.note.textContent,/活跃/);
  f.select('a','活跃');f.state.workbench=true;f.state.workspaceId='ws';f.state.workbenchArchived=true;
  f.sync();f.type('不允许');await f.submit();
  assert.equal(f.save.disabled,true);
  assert.match(f.note.textContent,/工作区不可写/);
  assert.deepEqual(f.requests,[]);
});

test('a changed durable title preserves the draft but blocks a stale submit',async()=>{
  const f=fixture(assert.fail);
  f.type('我的草稿');f.state.data.session.title='模型刚起名';f.sync();await f.submit();
  assert.equal(f.input.value,'我的草稿');
  assert.match(f.note.textContent,/标题已更新/);
  assert.equal(f.requests.length,0);
});

test('uncertain write requires an authoritative reread and does not automatically retry',async()=>{
  const f=fixture(async method=>{
    if(method==='session.title.set')throw Error('回环超时');
    return {session:{id:'a',title:'后端已保存'}};
  });
  f.type('后端已保存');await f.submit();await f.submit();
  assert.equal(f.requests.length,1);
  assert.equal(f.save.disabled,true);
  assert.match(f.note.textContent,/先重读/);
  await f.reload.dispatch('click');
  assert.deepEqual(f.requests.map(x=>x[0]),['session.title.set','session.state']);
  assert.equal(f.input.value,'后端已保存');
  assert.equal(f.state.session.title,'后端已保存');
});

test('a late rename response cannot replace another selected session',async()=>{
  let complete;
  const f=fixture(()=>new Promise(resolve=>{complete=resolve;}));
  f.type('会话 A 新标题');const inFlight=f.submit();
  assert.equal(f.input.disabled,true);
  f.select('b','会话 B');f.sync();
  complete({session_id:'a',title:'会话 A 新标题',replayed:false});await inFlight;
  assert.equal(f.input.value,'会话 B');
  assert.equal(f.state.session.title,'会话 B');
  assert.equal(f.status.textContent,'');
  assert.equal(f.refreshes(),0);
});
