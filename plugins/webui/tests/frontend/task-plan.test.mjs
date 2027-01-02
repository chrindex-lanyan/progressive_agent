import test from 'node:test';
import assert from 'node:assert/strict';
import {createState,selectSession} from '../../static/state.mjs';
import {createTaskPlanView} from '../../static/views/task-plan.mjs';
import {inputNode} from '../../static/views/workspace.mjs';
import {messageNode} from '../../static/renderers/messages.mjs';
import {doc,descendants} from './fake-dom.mjs';
import {installFakeDocument} from './fake-document.mjs';

const plan = {
    session_id: 'session-1', revision: 7,
    reminder_interval_sec: 600,
    last_reminded_at: null,
    last_checked_turn_id: 'turn-abc',
    items: [
      {id:'node-2',title:'Blocked <img src=x onerror=alert(1)>',status:'blocked',order_index:2,
        depends_on:['node-1'],detail:'blocked <script>alert(1)</script>',blocked_reason:'waiting <b>human</b>',
        waiting_for:'user / external review',unblock_condition:'approval && access',completed_at:null,revision:4},
      {id:'node-1',title:'First',status:'done',order_index:1,depends_on:[],detail:'done detail',
        completed_at:null,revision:3},
    ],
  };
function fixture(t) {
  const $=installFakeDocument(t), state=createState(), calls=[];
  state.authenticated=true; state.capabilities.add('session.plan.get'); selectSession(state,{id:plan.session_id});
  let read=()=>structuredClone(plan);
  const rpc={call(method,params,_timeout,signal){calls.push({method,params,signal});return read();}};
  const view=createTaskPlanView(state,{rpc});
  return {$,state,calls,view,reply:fn=>{read=fn;}};
}

test('one read-only ordered plan drives bar counts, safe details and reminder metadata without team capabilities',async t=>{
  const {$,view,calls}=fixture(t); await view.reconcile();
  assert.deepEqual(calls.map(({method,params})=>[method,params]),[['session.plan.get',{session_id:plan.session_id}]]);
  assert.equal($('task-plan-bar').hidden,false); assert.equal($('task-plan-bar').open,false);
  assert.match($('task-plan-counts').textContent,/待处理 0 · 进行中 0 · 阻塞 1 · 已完成 1/);
  assert.match($('task-plan-interval').textContent,/600 秒/);assert.match($('task-plan-reminded').textContent,/—/);assert.match($('task-plan-checked').textContent,/turn-abc/);
  const cards=$('task-plan-items').children,rows=$('task-plan-rows').children;assert.equal(cards.length,2);
  assert.deepEqual(rows.map(row=>row.children[1].textContent),['First',plan.items[0].title]);
  assert.match(cards[0].textContent,/#1/); assert.match(cards[0].textContent,/First/); assert.doesNotMatch(cards[0].textContent,/完成时间/);
  for (const value of ['#2',plan.items[0].title,'blocked <script>alert(1)</script>','阻塞原因：waiting <b>human</b>',
      '等待对象：user / external review','解除条件：approval && access','依赖：node-1']) assert.ok(cards[1].textContent.includes(value),value);
  assert.ok(!descendants($('task-plan-items')).some(n=>['IMG','SCRIPT','B','INPUT','BUTTON'].includes(n.tagName)));
});

test('unchanged and changed snapshots preserve mounted rows, focused summary and local scroll; done is not empty',async t=>{
  const {$,view,reply}=fixture(t);await view.reconcile();
  const bar=$('task-plan-bar'),toggle=$('task-plan-toggle'),rows=$('task-plan-rows'),first=rows.children[0],card=$('task-plan-items').children[0];
  bar.open=true;rows.scrollTop=24;toggle.focus();await view.reconcile();
  assert.equal(rows.children[0],first);assert.equal($('task-plan-items').children[0],card);
  assert.equal($('task-progress').textContent,'1 阻塞');
  reply(()=>({...plan,items:plan.items.map(i=>({...i,status:'done'}))}));await view.reconcile();
  assert.equal(rows.children[0],first);assert.equal(bar.open,true);assert.equal(toggle.focused,true);assert.equal(rows.scrollTop,24);
  assert.equal(bar.hidden,false);assert.match($('task-plan-counts').textContent,/阻塞 0 · 已完成 2/);
  assert.equal($('task-progress').textContent,'2 / 2 已完成');
  reply(()=>({...plan,items:[]}));await view.reconcile();assert.equal($('task-progress').textContent,'');assert.equal(bar.hidden,true);assert.equal($('task-plan-status').textContent,'暂无任务');
});

for (const change of ['session','workspace','logout','capability']) test(change+' scope clears the old plan and rejects late reads',async t=>{
  const {$,view,reply,calls,state}=fixture(t);await view.reconcile();const bar=$('task-plan-bar');bar.open=true;$('task-plan-rows').scrollTop=80;
  const old=Promise.withResolvers();reply(()=>old.promise);const pending=view.reconcile();assert.equal(view.reconcile(),pending);assert.equal(calls.length,2);
  if(change==='session')selectSession(state,{id:'second'});else if(change==='workspace')state.workspaceId='other';else if(change==='logout')state.authenticated=false;else state.capabilities.clear();
  view.sync();assert.equal(calls.at(-1).signal.aborted,true);assert.equal(bar.open,false);assert.equal(bar.hidden,true);assert.equal($('task-plan-rows').scrollTop,0);assert.equal($('task-plan-items').children.length,0);
  for(const id of ['task-plan-revision','task-plan-interval','task-plan-reminded','task-plan-checked'])assert.equal($(id).textContent,'');
  old.resolve(plan);await pending;
  assert.equal(bar.hidden,true);assert.equal($('task-plan-rows').children.length,0);
});

test('disconnect and reconnect retain task rows, count, expansion and scroll but reject old connection reads',async t=>{
  const {$,view,reply,calls,state}=fixture(t);await view.reconcile();
  const bar=$('task-plan-bar'),rows=$('task-plan-rows'),row=rows.children[0],card=$('task-plan-items').children[0];
  const count=$('task-plan-counts').textContent;bar.open=true;rows.scrollTop=80;$('task-plan-toggle').focus();
  const old=Promise.withResolvers();reply(()=>old.promise);const pending=view.reconcile();
  for(let i=0;i<2;i++){state.connectionEpoch++;view.sync();assert.equal(bar.hidden,false);assert.equal($('task-plan-stale').hidden,false);}
  assert.equal(calls.at(-1).signal.aborted,true);assert.equal(rows.children[0],row);assert.equal($('task-plan-items').children[0],card);
  assert.equal(bar.open,true);assert.equal(rows.scrollTop,80);assert.equal($('task-plan-toggle').focused,true);assert.equal($('task-plan-counts').textContent,count);
  reply(()=>({...plan,revision:8}));await view.reconcile();assert.equal($('task-plan-stale').hidden,true);
  old.resolve({...plan,items:[]});await pending;
  assert.equal(rows.children[0],row);assert.equal($('task-plan-items').children[0],card);assert.equal(bar.hidden,false);assert.equal(bar.open,true);
  assert.equal(rows.scrollTop,80);assert.equal($('task-plan-revision').textContent,'修订：8');
});

test('definite access errors never leave a previously readable plan on display',async t=>{
  const {$,view,reply}=fixture(t);
  for(const error of [{status:403},{status:401},{code:-32021},{code:-32601}]){
    reply(()=>plan);await view.reconcile();assert.equal($('task-plan-bar').hidden,false);
    reply(()=>{throw Object.assign(Error('unavailable'),error);});await view.reconcile();
    assert.equal($('task-plan-bar').hidden,true);assert.equal($('task-plan-rows').children.length,0);assert.equal($('task-plan-items').children.length,0);
    assert.equal($('task-plan-stale').hidden,true);
  }
});

test('one in-flight read plus coalesced tasknode hints rechecks once after the prior snapshot',async t=>{
  const {$,view,reply,calls}=fixture(t);let resolveFirst,resolveLast;
  reply(()=>new Promise(done=>{resolveFirst=done;}));const first=view.reconcile();
  for(const changed of [true,true,false])assert.equal(view.reconcile({changed}),first);
  assert.equal(calls.length,1);reply(()=>new Promise(done=>{resolveLast=done;}));resolveFirst(plan);await first;
  assert.equal(calls.length,2);const last=view.reconcile();resolveLast({...plan,items:[]});await last;
  assert.equal(calls.length,2);assert.equal($('task-plan-bar').hidden,true);
});

test('stale read errors/mismatched scope preserve last good nodes and explicitly recover',async t=>{
  const {$,view,reply}=fixture(t);await view.reconcile();const old=$('task-plan-rows').children[0];
  for(const bad of [()=>{throw Error('offline');},()=>{throw Object.assign(Error('Core not ready'),{code:-32012});},
    ()=>({...plan,session_id:'other'}),()=>({...plan,items:[plan.items[0],plan.items[0]]})]){
    reply(bad);await view.reconcile();assert.equal($('task-plan-rows').children[0],old);assert.equal($('task-plan-stale').hidden,false);assert.match($('task-plan-status').textContent,/可能已过期/);
  }
  reply(()=>plan);await view.reconcile();assert.equal($('task-plan-stale').hidden,true);assert.doesNotMatch($('task-plan-status').textContent,/过期/);
});

test('older Core: absent capability never reads; method-not-found is remembered in that scope, additive fields degrade explicitly',async t=>{
  const {$,state,view,calls,reply}=fixture(t);state.capabilities.clear();await view.reconcile();await view.reconcile();assert.equal(calls.length,0);assert.equal($('task-plan-status').textContent,'暂不支持');
  state.capabilities.add('session.plan.get');reply(()=>{throw Object.assign(Error('not found'),{code:-32601});});await view.reconcile();await view.reconcile();assert.equal(calls.length,1);
  state.connectionEpoch++;reply(()=>({session_id:state.session.id,revision:2,items:[{id:'old',title:'老计划',status:'pending'}]}));await view.reconcile();
  const card=$('task-plan-items').children[0];for(const id of ['task-plan-interval','task-plan-reminded','task-plan-checked'])assert.match($(id).textContent,/—/);
  assert.match(card.textContent,/#—/);assert.doesNotMatch(card.textContent,/详情：/);assert.doesNotMatch(card.textContent,/阻塞原因|完成时间/);
});

test('job notices distinguish unsuccessful commands from successful completion and keep raw evidence',()=>{
  const render=(fields)=>{
    const content=JSON.stringify({job_id:'job-7',status:'completed',output_bytes:2048,...fields});
    return messageNode(doc,{event_id:'ended',message:{role:'user',content},injection:{origin:'job_completion'}});
  };
  const failed=render({result:{business_success:false,exit_code:7},output_truncated:true});
  assert.match(failed.textContent,/执行失败/);
  assert.match(failed.textContent,/退出码 7/);
  assert.match(failed.textContent,/2 KB/);
  assert.match(failed.textContent,/已截断/);
  assert.match(failed.textContent,/原始 JSON/);
  assert.match(render({reason:'nonzero_exit'}).textContent,/执行失败/);
  assert.match(render({reason:null}).textContent,/命令结果未知/);
  assert.match(render({result:{signal:15}}).textContent,/信号 15/);
  assert.match(render({result:{business_success:true,exit_code:0},output_bytes:0}).textContent,/未记录输出/);
});

test('job_completion is machine context in both transcript and activity, not a user or a team authorization',()=>{
  const input={id:'job-note',origin:'job_completion',content:'检查完成'},msg=messageNode(doc,{event_id:'m',injection:input,message:{role:'user',content:input.content}}),queue=inputNode(doc,input);
  assert.match(msg.className,/msg-system/);assert.equal(msg.children[0].children[0].children[0].textContent,'作业通知');
  const fold=msg.children[0];assert.equal(fold.className,'system-notice-fold');assert.ok(!fold.open);
  assert.equal(fold.children[0].children.at(-1).className,'system-notice-chevron');
  assert.equal(msg.getAttribute('data-input-origin'),'job_completion');
  assert.equal(queue.getAttribute('data-input-origin'),'job_completion');
  assert.match(queue.textContent,/作业通知/);
  assert.doesNotMatch(queue.textContent,/团队完成通知|来源：用户输入|用户$/);
});


test('auto-continue keeps its policy and rounds separate from live leader and team activity', async t => {
  const {createAutoContinueView} = await import('../../static/views/task-plan.mjs');
  const $ = installFakeDocument(t);
  const state = createState();
  state.authenticated = true;
  state.capabilities.add('session.auto_continue.set');
  selectSession(state, {id: 'session-ac'});
  const policy = {status: 'active', rounds_used: 3, max_rounds: 32};
  state.data = {auto_continue: policy, active_run_id: null};
  const view = createAutoContinueView(state, {});
  const meta = $('auto-continue-meta');
  const bar = $('auto-continue-bar');
  view.sync();
  assert.equal(meta.textContent, '3/32 轮 · 主控空闲');
  state.data.auto_continue_waiting_members = ['校对', '审阅'];
  view.sync();
  assert.equal(meta.textContent, '3/32 轮 · 等待成员 校对 等 2 人');
  assert.equal(bar.title, '等待成员：校对、审阅');
  assert.equal($('auto-continue-pause-btn').textContent, '暂停');
  state.data.auto_continue = {...policy, status: 'paused'};
  view.sync();
  assert.equal(meta.textContent, '3/32 轮');
  assert.equal(bar.title, '');
  state.data.auto_continue = policy;
  state.data.active_run_id = 'leader-run';
  view.sync();
  assert.equal(meta.textContent, '3/32 轮 · 主控运行中');
  state.data.pending_approval_id = 'approval';
  view.sync();
  assert.equal(meta.textContent, '3/32 轮 · 等待审批');
  state.data.pending_approval_id = null;
  state.data.pending_question_id = 'question';
  view.sync();
  assert.equal(meta.textContent, '3/32 轮 · 等待回答');
  assert.equal($('auto-continue-badge').textContent, '自动续跑');
});

test('pinned auto-continue bar stays hidden when idle and supports pause, resume, and off', async t => {
  const {createAutoContinueView} = await import('../../static/views/task-plan.mjs');
  const $ = installFakeDocument(t);
  const state = createState();
  const calls = [];
  state.authenticated = true;
  state.capabilities.add('session.auto_continue.set');
  selectSession(state, {id: 'session-ac'});
  state.data = {metadata: {lifecycle: 'active'}, auto_continue: {status: 'idle', rounds_used: 0, max_rounds: 0}};
  const rpc = {
    async call(method, params) {
      calls.push([method, params]);
      if (params.action === 'pause') return {session_id: params.session_id, auto_continue: {status: 'paused', rounds_used: 3, max_rounds: 32}};
      if (params.action === 'resume') return {session_id: params.session_id, auto_continue: {status: 'active', rounds_used: 4, max_rounds: 32}};
      return {session_id: params.session_id, auto_continue: {status: 'idle', rounds_used: 0, max_rounds: 0}};
    },
  };
  const acView = createAutoContinueView(state, {rpc});
  acView.sync();
  assert.equal($('auto-continue-bar').hidden, true);

  state.data.auto_continue = {status: 'active', rounds_used: 3, max_rounds: 32};
  acView.sync();
  assert.equal($('auto-continue-bar').hidden, false);
  assert.equal($('auto-continue-badge').textContent, '自动续跑');
  assert.equal($('auto-continue-meta').textContent, '3/32 轮');
  assert.equal($('auto-continue-pause-btn').textContent, '暂停');
  assert.equal($('auto-continue-off-btn').hidden, false);

  $('auto-continue-pause-btn').onclick();
  await Promise.resolve(); await Promise.resolve();
  assert.deepEqual(calls.at(-1), ['session.auto_continue.set', {session_id: 'session-ac', action: 'pause'}]);
  assert.equal($('auto-continue-badge').textContent, '已暂停');
  assert.equal($('auto-continue-pause-btn').textContent, '恢复');

  $('auto-continue-pause-btn').onclick();
  await Promise.resolve(); await Promise.resolve();
  assert.deepEqual(calls.at(-1), ['session.auto_continue.set', {session_id: 'session-ac', action: 'resume'}]);
  assert.equal($('auto-continue-badge').textContent, '自动续跑');
  assert.equal($('auto-continue-meta').textContent, '4/32 轮');

  $('auto-continue-off-btn').onclick();
  await Promise.resolve(); await Promise.resolve();
  assert.deepEqual(calls.at(-1), ['session.auto_continue.set', {session_id: 'session-ac', action: 'off'}]);
  assert.equal($('auto-continue-bar').hidden, true);

  let refreshed = 0, errored = 0;
  state.data.auto_continue = {status: 'active', rounds_used: 4, max_rounds: 32};
  const errView = createAutoContinueView(state, {
    rpc: {async call() { throw Object.assign(new Error('conflict'), {status: 409}); }},
    onError: () => { errored += 1; },
    onRefresh: () => { refreshed += 1; },
  });
  errView.sync();
  $('auto-continue-pause-btn').onclick();
  await Promise.resolve(); await Promise.resolve();
  assert.equal(errored, 1);
  assert.equal(refreshed, 1);
});
