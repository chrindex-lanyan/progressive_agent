import test from 'node:test';
import assert from 'node:assert/strict';
import {createThinkingControls} from '../../static/views/workspace.mjs';
import {createState,selectSession} from '../../static/state.mjs';
import {Node} from './fake-dom.mjs';

const method='session.thinking.set';
const first={id:'first'}, second={id:'second'};
function projection(session, model='one', override, levels=['none','high'], effective=override??'none'){
  return {session,metadata:{revision:3,lifecycle:'active',selection:{provider_id:'p',model_id:model},...(override===undefined?{}:{thinking_level:override})},
    configuration:{thinking_levels:levels,effective_thinking_level:effective,capabilities:{thinking_levels:['not-selectable']}},controls:{}};
}
function fixture(t){
  const nodes=new Map(), node=id=>{if(!nodes.has(id))nodes.set(id,new Node('div'));return nodes.get(id);};
  const original=Object.getOwnPropertyDescriptor(globalThis,'document');
  Object.defineProperty(globalThis,'document',{configurable:true,value:{getElementById:node,createElement:tag=>new Node(tag)}});
  t.after(()=>{if(original)Object.defineProperty(globalThis,'document',original);else delete globalThis.document;});
  const state=createState();state.authenticated=true;state.capabilities.add(method);selectSession(state,first);state.data=projection(first);
  const calls=[], errors=[];let result, refreshes=0;
  const view=createThinkingControls(state,{rpc:{call:(name,params)=>{calls.push({name,params});return result(name,params);}},
    render:()=>view.sync(),onError:(error,target)=>{errors.push({target,message:error.message});node(target).textContent=error.message;},refresh:()=>refreshes++});
  const select=node('thinking-level'), set=value=>{select.value=value;view.change();};
  view.sync();return {state,view,node,select,set,calls,errors,respond:fn=>{result=fn;},refreshes:()=>refreshes};
}

test('uses only session configuration; saves logical level and explicit null independently of model draft',async t=>{
  const f=fixture(t);f.state.modelDirty=true;
  assert.deepEqual(f.select.childNodes.map(o=>o.value),['','none','high']);
  assert.match(f.node('thinking-effective').textContent,/当前生效：关闭 · 继承模型默认/);
  f.set('not-selectable');await f.view.save();assert.equal(f.calls.length,0);
  f.set('high');
  f.respond((_,{level})=>({state:projection(first,'one',level??undefined)}));
  await f.view.save();
  assert.equal(f.calls[0].name,method);
  assert.deepEqual(Object.keys(f.calls[0].params).sort(),['expected_revision','level','operation_id','session_id']);
  assert.equal(f.calls[0].params.session_id,first.id);
  assert.equal(f.calls[0].params.level,'high');
  assert.equal(f.calls[0].params.expected_revision,3);
  assert.match(f.calls[0].params.operation_id,/^[0-9a-f-]{36}$/);
  assert.match(f.node('thinking-effective').textContent,/已保存覆盖：高/);
  f.set('');await f.view.save();assert.equal(f.calls[1].params.level,null);
  assert.notEqual(f.calls[0].params.operation_id,f.calls[1].params.operation_id);
  assert.equal(f.state.modelDirty,true);assert.equal(f.refreshes(),2);
});

test('old Core and busy states block writes; re-read does not request the catalog',async t=>{
  const f=fixture(t);f.state.capabilities.delete(method);f.view.sync();
  assert.match(f.node('thinking-note').textContent,/当前 Core 不支持/);
  assert.equal(f.node('thinking-read-btn').disabled,true);
  await f.view.read();await f.view.save();assert.equal(f.calls.length,0);
  f.state.capabilities.add(method);f.view.sync();f.set('high');
  f.state.data.active_run_id='running';f.view.sync();
  assert.equal(f.select.disabled,true);assert.match(f.node('thinking-note').textContent,/运行期间不能保存/);
  await f.view.save();assert.equal(f.calls.length,0);
  f.state.data.active_run_id=null;f.state.busy.add('action');await f.view.save();assert.equal(f.calls.length,0);
  f.state.busy.delete('action');
  f.respond(()=>projection(first,'one','none',['none'],null));await f.view.read();
  assert.deepEqual(f.calls,[{name:'session.state',params:{session_id:first.id}}]);
  assert.equal(f.select.value,'none');assert.equal(f.node('thinking-save-btn').disabled,true);
  assert.match(f.node('thinking-effective').textContent,/当前生效：未设置/);
});

test('thinking saves keep composer controls enabled and preserve a newer draft',async t=>{
  const f=fixture(t);
  f.set('high');
  let deliver;
  f.respond(()=>new Promise(resolve=>{deliver=resolve;}));
  const pending=f.view.save();
  assert.equal(f.state.busy.has('thinking'),true);
  assert.equal(f.state.busy.has('action'),false,'composer must not enter the blocked state');
  assert.equal(f.select.disabled,false,'thinking control stays enabled while saving');
  assert.doesNotMatch(f.node('thinking-note').textContent,/暂不可|等待当前操作/);
  assert.equal(f.node('thinking-save-btn').disabled,true);
  f.set('none');
  assert.equal(f.calls.length,1);
  await f.view.save();
  assert.equal(f.calls.length,1,'duplicate save is suppressed while the first is pending');
  const response=projection(first,'one','high');
  response.metadata.revision=4;
  deliver({state:response});
  await pending;
  assert.equal(f.state.data.metadata.revision,4);
  assert.equal(f.state.busy.has('thinking'),false);
  assert.equal(f.select.value,'none','newer draft selected during the save is preserved across the own revision bump');
  assert.equal(f.node('thinking-save-btn').disabled,false);
});
test('a live thinking save uses the prior revision and displays only the next-step configuration',async t=>{
  const f=fixture(t);f.state.capabilities.add('session.settings.live');
  const before=f.state.data;before.active_run_id='r';f.view.sync();
  assert.equal(f.select.disabled,false);
  assert.match(f.node('thinking-note').textContent,/下一个推理步骤生效/);
  f.set('high');
  const saved={...before.metadata,revision:4,thinking_level:'high'};
  f.respond((_,params)=>({metadata:saved,operation:{operation_id:params.operation_id}}));
  await f.view.save();
  assert.deepEqual(f.calls,[{name:method,params:{session_id:first.id,operation_id:f.calls[0].params.operation_id,expected_revision:3,level:'high'}}]);
  assert.equal(f.state.data,before);assert.equal(f.state.data.metadata.revision,3);assert.equal(f.refreshes(),1);
  assert.equal(f.select.value,'high','the saved level stays selected until the refresh arrives');
  f.view.sync();
  assert.equal(f.select.value,'high','a render before the refresh does not rewind the slider');
  assert.equal(f.node('thinking-save-btn').disabled,true);
  assert.match(f.node('thinking-status').textContent,/已保存.*下一个推理步骤生效/);
  f.state.data={...before,metadata:saved,configuration:{...before.configuration,effective_thinking_level:'high'}};f.view.sync();
  assert.equal(f.select.value,'high');assert.equal(f.node('thinking-save-btn').disabled,true);
  assert.match(f.node('thinking-effective').textContent,/后续步骤配置：高.*已保存覆盖：高.*当前步骤的冻结挡位不可得/);
  assert.doesNotMatch(f.node('thinking-effective').textContent,/当前生效/);
  assert.match(f.node('thinking-status').textContent,/已保存/);
});

test('a live save back to inherit stays selected until the refreshed projection arrives',async t=>{
  const f=fixture(t);f.state.capabilities.add('session.settings.live');
  f.state.data=projection(first,'one','high');f.state.data.active_run_id='r';f.view.sync();
  assert.equal(f.select.value,'high');
  f.set('');
  f.respond((_,params)=>({metadata:{...f.state.data.metadata,revision:4,thinking_level:null},operation:{operation_id:params.operation_id}}));
  await f.view.save();
  assert.equal(f.calls[0].params.level,null);
  assert.equal(f.state.data.metadata.thinking_level,'high');
  assert.equal(f.select.value,'','inherit remains displayed until the refresh arrives');
  f.view.sync();
  assert.equal(f.select.value,'');
  f.state.data={...f.state.data,metadata:{...f.state.data.metadata,revision:4,thinking_level:null}};f.view.sync();
  assert.equal(f.select.value,'');assert.equal(f.node('thinking-save-btn').disabled,true);
});

test('a live save keeps a newer draft across the refresh carrying its own revision',async t=>{
  const f=fixture(t);f.state.capabilities.add('session.settings.live');
  const before=f.state.data;before.active_run_id='r';f.view.sync();
  f.set('high');
  const saved={...before.metadata,revision:4,thinking_level:'high'};
  f.respond(()=>({metadata:saved,operation:{operation_id:'op'}}));
  await f.view.save();
  assert.equal(f.select.value,'high');
  f.set('none');
  f.state.data={...before,metadata:saved,configuration:{...before.configuration,effective_thinking_level:'high'}};f.view.sync();
  assert.equal(f.select.value,'none','the refresh from the own save must not discard the newer draft');
  assert.equal(f.node('thinking-save-btn').disabled,false);
});
test('a model switch in flight locks thinking writes without blocking its own save UI',async t=>{
  const f=fixture(t);
  f.state.busy.add('model');f.view.sync();
  assert.equal(f.select.disabled,true);
  assert.match(f.node('thinking-note').textContent,/等待模型切换/);
  f.set('high');await f.view.save();
  assert.equal(f.calls.length,0);
  f.state.busy.delete('model');f.view.sync();
  assert.equal(f.select.disabled,false);
  f.set('high');
  let deliver;f.respond(()=>new Promise(resolve=>{deliver=resolve;}));
  const pending=f.view.save();
  assert.equal(f.state.busy.has('thinking'),true);
  assert.equal(f.select.disabled,false,'own thinking save keeps the control editable for a newer draft');
  deliver({state:projection(first,'one','high')});
  await pending;
});
test('a live thinking draft stays revision-bound and a racing refresh does not suppress server rejection',async t=>{
  const f=fixture(t);f.state.capabilities.add('session.settings.live');f.state.data.active_run_id='r';
  f.state.data.controls.needs_review=true;f.view.sync();
  assert.equal(f.select.disabled,true);assert.match(f.node('thinking-note').textContent,/先处理未确认/);
  f.set('high');await f.view.save();assert.deepEqual(f.calls,[]);
  f.state.data.controls.needs_review=false;f.view.sync();f.set('high');
  f.state.data.metadata={...f.state.data.metadata,revision:4};
  await f.view.save();assert.deepEqual(f.calls,[],'a changed revision blocks even before the scheduled render');
  f.view.sync();assert.equal(f.select.value,'');f.set('high');
  let reject;f.respond(()=>new Promise((_,fail)=>{reject=fail;}));const saving=f.view.save();
  assert.equal(f.calls[0].params.expected_revision,4);
  f.state.data={...f.state.data,metadata:{...f.state.data.metadata,revision:5}};f.view.sync();
  reject(Object.assign(Error('Core rejected this native continuation'),{data:{code:'live_model_protected'}}));await saving;
  assert.equal(f.state.data.metadata.revision,5);assert.equal(f.select.value,'');assert.equal(f.refreshes(),0);
  assert.equal(f.node('thinking-status').textContent,'Core rejected this native continuation');
  assert.deepEqual(f.errors,[{target:'thinking-status',message:'Core rejected this native continuation'}]);
});

test('binding change discards a same-named draft, and late response cannot update another session',async t=>{
  const f=fixture(t);f.set('high');
  f.state.data=projection(first,'other');f.view.sync();
  assert.equal(f.select.value,'');assert.equal(f.node('thinking-save-btn').disabled,true);
  await f.view.save();assert.equal(f.calls.length,0);
  f.set('high');let deliver;
  f.respond(()=>new Promise(resolve=>{deliver=resolve;}));const pending=f.view.save();
  selectSession(f.state,second);f.state.data=projection(second,'other','none');f.view.sync();
  deliver({state:projection(first,'other','high')});await pending;
  assert.equal(f.select.value,'none');assert.equal(f.state.data.session.id,second.id);
  assert.equal(f.node('thinking-status').textContent,'');assert.equal(f.refreshes(),0);
});

test('compatibility rejection keeps the draft and the concrete Core error without retry',async t=>{
  const f=fixture(t);f.set('high');
  f.respond(()=>{throw Error('OpenAI Responses 历史不兼容：当前工具消息要求 reasoning item');});
  await f.view.save();
  assert.equal(f.calls.length,1);assert.equal(f.refreshes(),0);
  assert.match(f.node('thinking-status').textContent,/OpenAI Responses 历史不兼容.*reasoning item/);
  assert.equal(f.select.value,'high');assert.equal(f.node('thinking-save-btn').disabled,false);
});


test('a removed saved level remains distinct from inherit even when no valid levels remain',async t=>{
  const f=fixture(t);f.state.data=projection(first,'one','retired',[],null);f.view.sync();
  assert.equal(f.select.value,'retired');
  assert.equal(f.select.childNodes.at(-1).disabled,true);
  assert.match(f.node('thinking-note').textContent,/已保存挡位不再可用/);
  f.set('');assert.equal(f.node('thinking-save-btn').disabled,false);
  f.respond(()=>({state:projection(first,'one',undefined,[],null)}));
  await f.view.save();assert.equal(f.calls[0].params.level,null);
});

test('Responses explains filtered drafts and refreshes only selectable strengths via a bounded state read',async t=>{
  const f=fixture(t);
  f.state.capabilities.add('session.state.window');
  f.state.catalog={providers:{p:{profile:'open_ai_responses'}}};
  f.state.data=projection(first,'one',undefined,[],null);f.view.sync();
  assert.deepEqual(f.select.childNodes.map(o=>o.value),['']);
  assert.match(f.node('thinking-note').textContent,/Responses 推理强度.*添加挡位.*当前会话模型/);
  f.respond(()=>{
    const data=projection(first,'one',undefined,['old-field'],'low');
    data.configuration.thinking={profile:'open_ai_responses',mode:'responses_effort',declared_levels:['low','high','unmapped'],selectable_levels:['low','high'],default_level:'low'};
    return {...data,window:{rounds:800}};
  });
  await f.view.read();
  assert.deepEqual(f.calls,[{name:'session.state',params:{session_id:first.id,window:true}}]);
  assert.deepEqual(f.select.childNodes.map(o=>o.value),['','low','high']);
  f.set('high');f.respond(()=>({state:projection(first,'one','high',['low','high'])}));
  await f.view.save();
  assert.equal(f.state.data.window.rounds,800,'legacy action reply does not replace the window');
  assert.equal(f.select.value,'high');
});

test('a different metadata revision discards a draft even with the same model',async t=>{
  const f=fixture(t);f.set('high');
  f.state.data={...f.state.data,metadata:{...f.state.data.metadata,revision:4}};
  f.view.sync();assert.equal(f.node('thinking-save-btn').disabled,true);
  await f.view.save();assert.equal(f.calls.length,0);
});

test('protected history rejections explain the protocol limit instead of retrying',async t=>{
  const f=fixture(t);
  f.set('high');
  f.respond(()=>{const error=new Error('this thinking level cannot preserve protected session history');
    error.data={code:'continuation_configuration_changed'};throw error;});
  await f.view.save();
  assert.equal(f.errors.length,0,'a known protocol limit is explained in place');
  const text=f.node('thinking-status').textContent;
  assert.match(text,/受保护续接历史/);
  assert.match(text,/新建会话/);
  assert.match(text,/没有自动重试/);
  assert.equal(f.calls.length,1,'no automatic retry');
  // Other rejections (including a frozen request) keep the shared handler,
  // which already names the wait-for-this-step limit.
  f.respond(()=>{const error=new Error('the current request can still add protected continuation');
    error.data={code:'live_model_protected'};throw error;});
  await f.view.save();
  assert.equal(f.errors.length,1);
  // Unknown failures still reach the shared error handler.
  f.respond(()=>{throw new Error('boom');});
  await f.view.save();
  assert.equal(f.errors.length,2);
});

test('rapid queued composer thinking saves coalesce and advance expected_revision in live mode', async t => {
  const f = fixture(t);
  f.state.capabilities.add('session.settings.live');
  f.state.data.active_run_id = 'r';
  f.view.sync();
  let resolveFirst;
  let callIndex = 0;
  f.respond((_, params) => {
    callIndex++;
    if (callIndex === 1) {
      return new Promise(resolve => { resolveFirst = () => resolve({metadata: {...f.state.data.metadata, revision: 4, thinking_level: params.level}, operation: {operation_id: params.operation_id}}); });
    }
    return {metadata: {...f.state.data.metadata, revision: 5, thinking_level: params.level}, operation: {operation_id: params.operation_id}};
  });
  f.set('none');
  const firstSave = f.view.save({queue: true});
  f.set('high');
  await f.view.save({queue: true});
  assert.equal(f.calls.length, 1);
  resolveFirst();
  await firstSave;
  for (let i = 0; i < 4; i++) await Promise.resolve();
  assert.equal(f.calls.length, 2);
  assert.equal(f.calls[0].params.expected_revision, 3);
  assert.equal(f.calls[0].params.level, 'none');
  assert.equal(f.calls[1].params.expected_revision, 4);
  assert.equal(f.calls[1].params.level, 'high');
});
