import assert from 'node:assert/strict';
import {readFile} from 'node:fs/promises';
import test from 'node:test';
import {createGoalView} from '../../static/goal.mjs';
import {createRpc} from '../../static/rpc.mjs';
import {createState,selectSession} from '../../static/state.mjs';

const GET='session.goal.get', UPDATE='session.goal.update', CREATE='session.goal.create';
const reply=(overrides={},armed=false)=>({goal:{id:'goal-1',revision:7,objective:'第一行\n<目标>',phase:'paused',rounds_started:2,max_rounds:8,blocked_reason:null,...overrides},armed});
const empty={goal:null,armed:false};
const tick=()=>new Promise(resolve=>setImmediate(resolve));
const deferred=()=>{let resolve;const promise=new Promise(r=>{resolve=r;});return {resolve,promise};};
function setup(capabilities=[GET,UPDATE,CREATE]){
  const state=createState(), calls=[], results=[], elements=new Map();
  state.authenticated=true;state.capabilities=new Set(capabilities);
  const select=id=>{selectSession(state,{id});state.data={metadata:{lifecycle:'active'},controls:{}};};
  select('s1');
  const node=id=>{
    if(!elements.has(id))elements.set(id,{value:'',textContent:'',hidden:id==='inspector',dataset:{},focus(){}});
    return elements.get(id);
  };
  const view=createGoalView(state,{doc:{getElementById:node},rpc:{call(method,params){
    calls.push([method,params]);const result=results.shift();
    assert.ok(result,'unexpected RPC: '+method);
    return typeof result==='function'?result():Promise.resolve(result);
  }}});
  const $=id=>node('goal-'+id), click=id=>$(id).onclick(), save=()=>$('form').onsubmit({preventDefault(){}});
  view.render();
  const show=(active=true)=>{$('panel').dataset.tabActive=String(active);view.render();};
  const open=(visible=true)=>{node('inspector').hidden=!visible;view.render();};
  return {state,select,view,calls,results,$,click,save,show,open};
}

test('open goals reconcile a stop that revokes arming without changing the goal revision',async()=>{
  const {state,view,calls,results,$,show,open}=setup();
  const active=reply({phase:'active'},true);
  Object.assign(state.data,{goal:active.goal,goal_armed:true});
  results.push(active);open();show();await tick();
  assert.equal($('armed').textContent,'自动续轮已启用');
  Object.assign(state.data,{goal_armed:false,controls:{user_stopped:true}});
  results.push({...active,armed:false});view.render();await tick();
  assert.equal($('armed').textContent,'自动续轮未启用');
  assert.equal($('resume').disabled,true);
  state.data.controls={};view.render();
  assert.equal($('resume').hidden,false);
  assert.equal($('resume').disabled,false);
  assert.deepEqual(calls.map(([method])=>method),[GET,GET]);
});

test('primary session tabs are wired, and unsupported or read-only Core never writes',async()=>{
  const read=path=>readFile(new URL(path,import.meta.url),'utf8');
  const html=await read('../../static/index.html'),assets=await read('../../src/assets.rs'),app=await read('../../static/app.mjs');
  assert.match(html,/<section id="goal-panel" class="panel" hidden>/);
  assert.match(html,/<details id="authorization-panel" hidden>/);
  assert.match(html,/<section id="settings-panel-global"[\s\S]*?id="global-settings-ai-approval"/);
  assert.doesNotMatch(html,/goal-(dialog|entry|close)|settings-(open-session-permissions|tab-workspace|panel-workspace)/);
  for (const [id,label] of [['goal-panel','目标'],['task-panel','任务'],['authorization-panel','授权']]) {
    assert.match(app,new RegExp(`\\{id:'${id}',(?:ids:\\[[^\\]]+\\],)?label:'${label}'`),id);
  }
  assert.match(app,/\{id:'authorization-panel',label:'授权',extra:true\}/,'authorization collapses under more');
  assert.match(assets,/path: "\/static\/goal\.mjs",[\s\S]+include_str!\("\.\.\/static\/goal\.mjs"\)/);
  assert.match(app,/goal\.render\(\)/);
  for(const [,id] of (await read('../../static/goal.mjs')).matchAll(/\$\('([a-z-]+)'\)/g))assert.ok(html.includes(`id="goal-${id}"`),id);
  const {state,view,calls,results,$,show,open}=setup([UPDATE,CREATE]);
  assert.equal($('panel').hidden,true);open();show();assert.deepEqual(calls,[]);
  show(false);state.capabilities=new Set([GET]);view.render();assert.equal($('panel').hidden,false);
  results.push(reply({phase:'blocked',blocked_reason:'需要人工确认'}));show();await tick();
  assert.deepEqual(calls,[[GET,{session_id:'s1'}]]);
  assert.equal($('body').textContent,'第一行\n<目标>');assert.equal($('phase').textContent,'已阻塞');
  assert.equal($('reason').textContent,'需要人工确认');assert.equal($('used').textContent,'2 / 8');
  assert.equal($('armed').textContent,'自动续轮未启用');
  assert.equal($('edit').hidden,true);assert.equal($('resume').hidden,true);
});

test('goals load only when the inspector and tab are both visible; navigation preserves edits',async()=>{
  const {view,calls,results,$,click,show,open,save}=setup();
  show();assert.deepEqual(calls,[]);
  results.push(reply());open();await tick();click('edit');$('objective').value='保留';
  show(false);save();assert.equal(view.hasDraft(),true);assert.equal(calls.length,1);
  results.push(reply());show();await tick();assert.equal($('objective').value,'保留');
  open(false);assert.equal(view.hasDraft(),true);assert.equal(calls.length,2);
  results.push(reply());open();await tick();assert.equal($('objective').value,'保留');
  assert.deepEqual(calls.map(([method])=>method),[GET,GET,GET]);
});

test('create and explicit start obey controls; edit, pause and resume send exact fenced arguments',async()=>{
  const {state,view,calls,results,$,click,show,open,save}=setup();
  results.push(empty);open();show();await tick();click('new');
  $('objective').value='新目标';
  for(const key of ['user_stopped','budget_exhausted','needs_review']){
    state.data.controls={[key]:true};view.render();assert.equal($('save').disabled,true);save();
  }
  assert.equal(calls.length,1);
  state.data.controls={};view.render();
  results.push(reply({phase:'active',objective:'新目标'},true));save();await tick();
  assert.deepEqual(calls.at(-1),[CREATE,{session_id:'s1',objective:'新目标'}]);
  click('edit');$('rounds').value='1';save();assert.equal(calls.length,2);
  $('rounds').value='9';results.push(reply({phase:'active',objective:'新目标',revision:8,max_rounds:9},true));save();await tick();
  assert.deepEqual(calls.at(-1),[UPDATE,{session_id:'s1',goal_id:'goal-1',revision:7,action:'edit',max_rounds:9}]);
  results.push(reply({revision:9,max_rounds:9}));click('pause');await tick();
  assert.deepEqual(calls.at(-1),[UPDATE,{session_id:'s1',goal_id:'goal-1',revision:8,action:'pause'}]);
  state.data.controls={needs_review:true};view.render();assert.equal($('resume').disabled,true);click('resume');assert.equal(calls.length,4);
  state.data.controls={};state.data.active_run_id='already-running';view.render();
  assert.equal($('resume').textContent,'在本轮结束后继续');
  results.push(reply({phase:'active',revision:10,max_rounds:9},true));click('resume');await tick();
  assert.deepEqual(calls.at(-1),[UPDATE,{session_id:'s1',goal_id:'goal-1',revision:9,action:'resume'}]);
});

test('a failed write preserves the draft, requires reconciliation and never retries itself',async()=>{
  const {state,view,calls,results,$,click,show,open,save}=setup();
  results.push(reply());open();show();await tick();click('edit');$('objective').value='保留的草稿';
  show(false);open(false);assert.equal(view.hasDraft(),true);
  results.push(reply());open();show();await tick();assert.equal($('objective').value,'保留的草稿');
  results.push(()=>Promise.reject(Error('conflict')));save();await tick();
  assert.equal($('save').disabled,true);assert.match($('status').textContent,/没有自动重试/);
  state.connectionEpoch++;view.render();save();await tick();
  assert.deepEqual(calls.map(([method])=>method),[GET,GET,UPDATE]);
  results.push(reply({revision:8,objective:'服务器正文',max_rounds:12}));click('refresh');await tick();
  assert.equal($('body').textContent,'服务器正文');assert.equal($('objective').value,'保留的草稿');
  assert.equal($('save').disabled,true);assert.match($('draft-note').textContent,/已变化/);
  click('rebase');assert.equal($('rounds').value,'12');assert.equal($('save').disabled,false);
  results.push(reply({revision:9,objective:'保留的草稿',max_rounds:12}));save();await tick();
  assert.deepEqual(calls.at(-1),[UPDATE,{session_id:'s1',goal_id:'goal-1',revision:8,action:'edit',objective:'保留的草稿'}]);
});

test('session and connection changes fence stale reads and writes',async()=>{
  const {state,select,view,calls,results,$,click,show,open,save}=setup();
  const stale=deferred();results.push(stale.promise);open();show();
  results.push(reply({id:'g2',objective:'第二会话'}));
  select('s2');view.render();assert.equal($('body').textContent,'');await tick();
  stale.resolve(reply());await tick();assert.equal($('body').textContent,'第二会话');
  click('edit');$('objective').value='第二会话草稿';
  const unconfirmed=deferred();results.push(unconfirmed.promise);save();
  state.connectionEpoch++;view.render();
  assert.equal($('objective').value,'第二会话草稿');assert.equal($('save').disabled,true);
  unconfirmed.resolve(reply({revision:11,objective:'迟到的旧连接响应'}));await tick();
  assert.equal($('body').textContent,'');assert.equal(calls.length,3);
  state.capabilities.delete(GET);view.render();assert.equal($('panel').hidden,true);
  select('s3');view.render();assert.equal($('objective').value,'');
});

test('durable goal events refresh current display without overwriting a draft',async()=>{
  const {state,view,results,$,click,show,open}=setup();
  results.push(reply());open();show();await tick();click('edit');$('objective').value='草稿';
  const next=reply({revision:8,rounds_started:3});
  state.events.set('ev',{type:'goal.round',payload:next});state.eventCursor='1';
  results.push(next);view.render();await tick();
  assert.equal($('used').textContent,'3 / 8');assert.equal($('objective').value,'草稿');
  assert.equal($('save').disabled,true);
});

test('goal writes are not on the HTTP retry allowlist',async()=>{
  let calls=0;const rpc=createRpc(async()=>{calls++;return {status:503};});
  await assert.rejects(rpc.call(CREATE,{session_id:'s1',objective:'目标'}),{status:503});
  await assert.rejects(rpc.call(UPDATE,{session_id:'s1',action:'pause',goal_id:'g',revision:1}),{status:503});
  assert.equal(calls,2);
});

test('completed and exhausted goals stay visible while a new goal starts with empty fields',async()=>{
  for(const phase of ['completed','exhausted']){
    const {calls,results,$,click,save,show,open}=setup();
    results.push(reply({phase}));open();show();await tick();
    assert.equal($('new').hidden,false);click('new');
    assert.equal($('body').textContent,'第一行\n<目标>');
    assert.equal($('objective').value,'');assert.equal($('rounds').value,'');
    $('objective').value='下一目标';
    results.push(reply({id:'newer-goal',revision:8,phase:'completed'}));click('refresh');await tick();
    assert.equal($('save').disabled,true);assert.equal($('rebase').hidden,true);
    assert.equal($('objective').value,'下一目标');save();assert.equal(calls.length,2);
    click('discard');click('new');$('objective').value='确认创建';$('rounds').value='4';
    results.push(reply({id:'fresh-goal',revision:1,phase:'active',objective:'确认创建',rounds_started:0,max_rounds:4},true));
    save();await tick();assert.deepEqual(calls.at(-1),[CREATE,{session_id:'s1',objective:'确认创建',max_rounds:4}]);
  }
});
