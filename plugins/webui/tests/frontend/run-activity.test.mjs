import test from 'node:test';
import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
import {createState,selectSession,approvalScope} from '../../static/state.mjs';
import {createRunActivityView,createWorkspaceView} from '../../static/views/workspace.mjs';
import {installFakeDocument} from './fake-document.mjs';

const NOW=Date.parse('2026-11-28T12:00:00Z');
function runningState(){
  return Object.assign(createState(),{authenticated:true,sshConnectionReady:true,session:{id:'session-a'},data:{
    session:{id:'session-a'},metadata:{lifecycle:'active'},configuration:{configured:true,ready:true},
    active_run_id:'run-a',controls:{},inputs:[],
    runs:[{id:'run-a',session_id:'session-a',status:'running',created_at:new Date(NOW-116000).toISOString()}],
  }});
}
function fixture(t){
  const node=installFakeDocument(t),state=runningState(),callbacks=new Map();
  let time=NOW,next=0,starts=0;
  const clock={setInterval(fn,delay){assert.equal(delay,1000);const id=next++;callbacks.set(id,fn);starts++;return id;},
    clearInterval(id){assert.ok(callbacks.delete(id),'clear an owned timer only once');}};
  const view=createRunActivityView(state,{clock,now:()=>time});t.after(view.clear);
  return {state,view,node,callbacks,get starts(){return starts;},
    tick(ms=1000){time+=ms;for(const fn of [...callbacks.values()])fn();}};
}

test('manual compaction keeps a stopped conversation distinct from a stopping run',t=>{
  const {state,view,node}=fixture(t);
  state.data.controls.user_stopped=true;
  state.data.usage={compaction:{manual_running:true}};
  view.render();
  assert.equal(node('run-activity').dataset.state,'compacting');
  assert.match(node('run-activity-label').textContent,/压缩上下文/);
  assert.equal(node('run-activity-icon').className,'run-activity-logo');
  assert.equal(node('run-activity-label').children.length,8);
  state.data.usage.compaction.manual_running=false;
  state.data.active_run_id=null;
  view.render();
  assert.equal(node('run-activity').dataset.state,'stopped');
  assert.equal(node('run-activity-icon').className,'chat-status-icon');
  assert.equal(node('run-activity-label').children.length,0);
});

test('run activity uses the matching durable run and preserves the sweep and wave across ticks',t=>{
  const f=fixture(t),{state,view,node}=f;
  state.data.runs.push({id:'old-run',status:'completed',created_at:new Date(NOW-86400000).toISOString()});
  node('preview-text').textContent='streamed answer';
  view.render();const icon=node('run-activity-icon');
  assert.equal(node('run-activity').hidden,false);
  assert.equal(node('run-activity-label').textContent,'正在处理请求…');
  assert.equal(node('run-activity-elapsed').textContent,'· 用时 1 分 56 秒');
  assert.equal(icon.className,'run-activity-logo');
  const sweep=icon.children[0],glyphs=[...node('run-activity-label').children];
  assert.equal(sweep.className,'run-activity-sweep');
  assert.deepEqual(glyphs.map(n=>n.textContent),Array.from('正在处理请求…'));
  assert.match(node('run-activity-elapsed').title,/包含工具执行和等待/);
  view.render();view.render();f.tick();
  assert.equal(f.starts,1);assert.equal(f.callbacks.size,1);
  assert.equal(node('run-activity-icon'),icon);
  assert.equal(icon.children[0],sweep);
  glyphs.forEach((n,i)=>assert.equal(node('run-activity-label').children[i],n));
  assert.equal(node('run-activity-elapsed').textContent,'· 用时 1 分 57 秒');
  assert.equal(node('preview-text').textContent,'streamed answer');
  view.clear();assert.equal(f.callbacks.size,0);
  view.render();assert.equal(node('run-activity-elapsed').textContent,'· 用时 1 分 57 秒','reopening retains durable elapsed time');
});

test('automatic summaries share the live indicator and restart both animations together',t=>{
  const f=fixture(t),{view,node}=f;
  view.render();
  const icon=node('run-activity-icon'),label=node('run-activity-label');
  const sweep=icon.children[0],first=label.children[0];
  view.render('run-a');
  assert.notEqual(icon.children[0],sweep);
  assert.notEqual(label.children[0],first);
  f.tick();
  assert.equal(label.textContent,'正在压缩上下文…');
  assert.equal(f.starts,1);
  view.render('old-run');
  assert.equal(label.textContent,'正在处理请求…');
});

test('duration supports timezone offsets, fractional timestamps and hours',t=>{
  const {state,view,node}=fixture(t);
  state.data.runs[0].created_at='2026-11-28T19:58:04.000000+08:00';view.render();
  assert.equal(node('run-activity-elapsed').textContent,'· 用时 1 分 56 秒');
  state.data.runs[0].created_at=new Date(NOW-3723000).toISOString();view.render();
  assert.equal(node('run-activity-elapsed').textContent,'· 用时 1 小时 2 分 3 秒');
});

test('unknown, malformed, future or unrelated run timestamps explicitly use local observation',t=>{
  const f=fixture(t),{state,view,node}=f;
  const cases=[[],[{id:'run-a'}],[{id:'run-a',created_at:'invalid'}],
    [{id:'run-a',created_at:'2026-11-28T11:58:04'}],
    [{id:'run-a',created_at:'2027-11-28T11:58:04Z'}],
    [{id:'another-run',created_at:'2026-11-28T11:58:04Z'}],
    [{id:'run-a',session_id:'another-session',created_at:'2026-11-28T11:58:04Z'}]];
  for(const runs of cases){
    view.clear();state.data.runs=runs;view.render();
    assert.equal(node('run-activity-elapsed').textContent,'· 本页已观察 0 秒');
    f.tick(2200);view.render();
    assert.equal(node('run-activity-elapsed').textContent,'· 本页已观察 2 秒');
    assert.match(node('run-activity-elapsed').title,/不代表完整运行时长/);
    assert.equal(f.callbacks.size,1);
  }
  state.data.runs=runningState().data.runs;view.render();
  assert.match(node('run-activity-elapsed').textContent,/^· 用时 /,'a later durable snapshot replaces the fallback');
});

test('approval and question waits pause animation and reuse terminal approval state',t=>{
  const f=fixture(t),{state,view,node}=f;
  state.data.pending_approval_id='approval-a';view.render();
  assert.equal(node('run-activity').dataset.state,'waiting-approval');
  assert.equal(node('run-activity-label').textContent,'等待审批，确认后继续');
  assert.equal(node('run-activity-icon').dataset.kind,'paused');
  assert.doesNotMatch(node('run-activity-icon').className,/operation-spinner/);
  assert.equal(node('run-activity-elapsed').hidden,true);
  state.data.pending_question_id='question-a';f.tick();
  assert.equal(node('run-activity').dataset.state,'waiting-answer');
  assert.equal(node('run-activity-label').textContent,'等待你的回答，回答后继续');
  state.data.pending_question_id=null;
  state.approvalChecks.set(approvalScope(state),new Map([['approval-a',{result:'approved'}]]));f.tick();
  assert.equal(node('run-activity').dataset.state,'running');
  assert.equal(f.starts,1);
});

test('queued, paused, review, stopped and failed states are static and have no active timer',t=>{
  const {state,view,node,callbacks}=fixture(t);
  for(const [mode,patch,kind,label] of [
    ['queued',{inputs:[{id:'input-a',consumed_by_run_id:null}]},'paused','请求已排队，等待运行…'],
    ['paused',{controls:{budget_exhausted:true}},'paused','运行已暂停'],
    ['needs-review',{controls:{needs_review:true}},'paused','工具结果待确认，请先核对'],
    ['stopped',{controls:{user_stopped:true}},'stopped','运行已停止'],
    ['failed',{runs:[{id:'failed-run',status:'failed'}]},'stopped','运行失败，请查看错误提示'],
  ]){
    state.data={...runningState().data,active_run_id:null,runs:[],...patch};view.render();
    assert.equal(node('run-activity').hidden,false,mode);
    assert.equal(node('run-activity').dataset.state,mode);
    assert.equal(node('run-activity-label').textContent,label);
    assert.equal(node('run-activity-icon').dataset.kind,kind);
    assert.doesNotMatch(node('run-activity-icon').className,/operation-spinner/);
    assert.equal(node('run-activity-elapsed').hidden,true);
    assert.equal(node('run-activity-elapsed').textContent,'');assert.equal(callbacks.size,0);
  }
});

test('status synchronization is separate from the last observed run and never pretends to keep processing',t=>{
  const f=fixture(t),{state,view,node}=f;view.render();
  state.data.controls.user_stopped=true;f.tick();
  assert.equal(node('run-activity').dataset.state,'stopping');
  assert.doesNotMatch(node('run-activity-icon').className,/operation-spinner/);
  state.data.controls.user_stopped=false;state.sessionStateStale=true;f.tick();
  assert.equal(node('run-activity').dataset.state,'running');
  assert.equal(node('run-activity').hidden,false);assert.equal(node('run-activity-sync').hidden,false);
  assert.match(node('run-activity-label').textContent,/上次确认.*正在处理/);
  assert.equal(node('run-activity-label').children.length,0);
  assert.equal(node('run-activity-icon').children.length,0);
  assert.doesNotMatch(node('run-activity-icon').className,/operation-spinner/);
  assert.equal(node('run-activity-elapsed').hidden,true);f.tick(5000);
  state.sshConnectionReady=false;state.sessionStateStale=false;view.render();
  assert.equal(node('run-activity-sync').hidden,true,'a verified HTTP read is valid even without notifications');
  assert.equal(node('run-activity').dataset.state,'running');
  assert.equal(node('run-activity-elapsed').textContent,'· 用时 2 分 3 秒');
  assert.equal(f.starts,1);
  state.data.active_run_id=null;state.data.runs=[];state.data.inputs=[{}];state.sessionStateStale=true;view.render();
  assert.equal(node('run-activity').dataset.state,'queued');assert.equal(node('run-activity-sync').hidden,false);assert.equal(f.callbacks.size,0);
});

test('local observation is scoped to the run, selected session generation and workspace',t=>{
  const f=fixture(t),{state,view,node}=f;state.data.runs=[];view.render();
  for(const mutate of [()=>{state.data.active_run_id='run-b';},()=>{state.epoch++;},()=>{state.workspaceId='workspace-b';}]){
    f.tick(3000);assert.equal(node('run-activity-elapsed').textContent,'· 本页已观察 3 秒');
    mutate();view.render();assert.equal(node('run-activity-elapsed').textContent,'· 本页已观察 0 秒');
    assert.equal(f.callbacks.size,1);
  }
  selectSession(state,{id:'session-b'});f.tick();
  assert.equal(node('run-activity').dataset.state,'loading');assert.equal(f.callbacks.size,0);
  state.data={...runningState().data,session:{id:'session-b'},active_run_id:'run-c',runs:[]};view.render();
  assert.equal(node('run-activity-elapsed').textContent,'· 本页已观察 0 秒');
  view.clear();f.tick(5000);assert.equal(node('run-activity').hidden,true);
  assert.equal(node('run-activity-elapsed').textContent,'');assert.equal(f.callbacks.size,0);
});

test('completion leaves a stable idle row and workspace read errors do not hide the last observation',t=>{
  const f=fixture(t),{state,view,node}=f;view.render();
  state.capabilities.add('workspace.get');state.workspaceLifecycle={lifecycle:'active',execution_available:false};view.render();
  assert.equal(node('run-activity').hidden,false);assert.equal(node('run-activity-sync').hidden,false);
  assert.equal(node('run-activity').dataset.state,'running');
  state.workspaceLifecycle.execution_available=true;state.data.active_run_id=null;state.data.runs[0].status='completed';view.render();
  assert.equal(node('run-activity').hidden,false);assert.equal(node('run-activity').dataset.state,'idle');
  assert.equal(node('run-activity-label').textContent,'空闲');assert.equal(f.callbacks.size,0);
  assert.equal(node('run-activity-sync').hidden,true);
});

test('logout, deselection or revoked sessions hide the signal and cancel the timer',t=>{
  const f=fixture(t),{state,view,node}=f;
  for(const mutate of [
    s=>{s.authenticated=false;},s=>{s.session=null;},
    s=>{s.data.metadata.lifecycle='archived';},s=>{s.data.metadata.lifecycle='deleted';},
    s=>{s.workbenchArchived=true;},
    s=>{s.capabilities.add('workspace.get');s.workspaceLifecycle={lifecycle:'archived',execution_available:false};},
    s=>{s.sessionLifecycleRevocation={session_id:s.session.id,epoch:s.epoch};},
    s=>{s.data.session.id='stale-session';},
  ]){
    Object.assign(state,runningState());view.render();assert.equal(f.callbacks.size,1);
    mutate(state);f.tick();assert.equal(node('run-activity').hidden,true);
    assert.equal(node('run-activity-label').textContent,'');assert.equal(f.callbacks.size,0);
  }
});

test('workspace render and transcript cleanup integrate the persistent activity signal',t=>{
  const node=installFakeDocument(t),state=runningState(),view=createWorkspaceView(state);
  view.render();assert.equal(node('run-activity').hidden,false);
  assert.equal(node('run-activity-label').textContent,'正在处理请求…');
  view.clearTranscript();assert.equal(node('run-activity').hidden,true);
  assert.equal(node('run-activity-elapsed').textContent,'');
  view.render();assert.equal(node('run-activity').hidden,false);
  selectSession(state,null);view.render();assert.equal(node('run-activity').hidden,true);
});

test('title badge, selected session row and activity agree across failure, newer queue and run handoff',t=>{
  const node=installFakeDocument(t),state=runningState(),view=createWorkspaceView(state);
  const session={id:'session-a',title:'Title stays put',status:'failed'};
  state.session=session;state.sessions=[session];state.data.session={...session};
  const failed={id:'run-old',status:'failed',finished_at:'2026-11-28T12:00:00.123001Z',reason:'runtime_step_failed'};
  const staleInput={id:'old-input',consumed_by:null,created_at:'2026-11-28T11:59:30Z'};
  Object.assign(state.data,{active_run_id:null,runs:[failed],inputs:[staleInput]});
  view.render();assert.equal(node('run-activity').dataset.state,'failed');assert.equal(node('run-failure-notice').hidden,false);
  const sidebar=node('session-list').children[0].children[0];
  state.data.inputs.push({id:'new-input',consumed_by:null,created_at:'2026-11-28T20:00:00.123002+08:00'});
  view.render();assert.equal(node('run-activity').dataset.state,'queued');assert.equal(node('run-failure-notice').hidden,true);
  assert.match(node('chat-meta').textContent,/等待处理/);assert.match(sidebar.children[1].textContent,/等待处理/);
  assert.equal(node('session-list').children[0].children[0],sidebar,'state refresh does not rebuild the sidebar selection');
  assert.equal(node('chat-title').textContent,session.title);
  state.data.active_run_id='new';view.render();assert.equal(node('run-activity').dataset.state,'running');
  state.data.active_run_id=null;state.data.runs.push({id:'new',status:'running'});state.data.inputs=[];view.render();
  assert.equal(node('run-activity').dataset.state,'confirming');assert.doesNotMatch(node('chat-meta').textContent,/失败/);
  state.data.runs.at(-1).status='completed';view.render();assert.equal(node('run-activity').dataset.state,'idle');
  assert.match(node('chat-meta').textContent,/已完成/);assert.doesNotMatch(sidebar.children[1].textContent,/失败/);
});

test('activity markup stays outside transcript scrolling and avoids per-second live announcements',()=>{
  const html=readFileSync(new URL('../../static/index.html',import.meta.url),'utf8');
  const css=readFileSync(new URL('../../static/styles.css',import.meta.url),'utf8');
  const scrollStart=html.indexOf('id="conversation-scroll"'),start=html.indexOf('<div id="run-activity"'),end=html.indexOf('<p id="transcript-status"');
  assert.ok(scrollStart>0&&start>scrollStart&&end>start,'run activity sits at transcript bottom (display-only, outside model context)');
  assert.ok(html.indexOf('<p id="run-failure-notice"',start)>start&&html.indexOf('<p id="run-failure-notice"',start)<end);
  const markup=html.slice(start,end);
  assert.match(markup,/id="run-activity-icon"[^>]*aria-hidden="true"/);
  assert.match(markup,/id="run-activity-label"[^>]*role="status"[^>]*aria-live="polite"/);
  assert.match(markup,/id="run-activity-elapsed"[^>]*aria-live="off"/);
  assert.match(css,/\.run-activity\{[^}]*flex:none/);
  assert.match(css,/@keyframes pa-run-wave[^]*?translateY\(-1px\)/);
  assert.match(css,/@media\(prefers-reduced-motion:no-preference\)\{\s*\.run-activity-sweep\{[^}]*animation:pa-run-sweep[^}]*\}\s*\.run-activity-logo \+ span > span\{[^}]*animation:pa-run-wave/);
  assert.match(css,/@media\s*\(prefers-reduced-motion:\s*reduce\)[^]*\.operation-spinner\{animation:none\}/);
});
