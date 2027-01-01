import test from 'node:test';
import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
import {createWorkspaceView} from '../../static/views/workspace.mjs';
import {createState} from '../../static/state.mjs';
import {createWorkspaceLifecycle,WORKSPACE_LIFECYCLE_CAPABILITIES} from '../../static/views/workspace-lifecycle.mjs';
import {Node} from './fake-dom.mjs';
import {installFakeDocument} from './fake-document.mjs';

function documentFixture(t) {
  return {node: installFakeDocument(t), state: createState()};
}

test('model diagnostics omits redundant raw protocol tables while keeping probe controls and workspace id', () => {
  const html = readFileSync(new URL('../../static/index.html', import.meta.url), 'utf8');
  assert.doesNotMatch(html, /id="model-state"/);
  assert.doesNotMatch(html, /id="model-config-diagnostics"/);
  assert.doesNotMatch(html, /id="model-capabilities"/);
  assert.match(html, /id="model-refresh-catalog-btn"/);
  assert.match(html, /id="model-probe-btn"/);
  assert.match(html, /id="model-workspace"/);
  assert.match(html, /id="model-context-note"/);
});

test('common session panels localize status without exposing raw internal diagnostics', t => {
  const {node, state} = documentFixture(t);
  const session = {id: 'aaaaaaaa-1111-2222-3333-444444444444', title: 'My Session', status: 'completed', workspace_id: 'ws-123'};
  state.session = session; state.sessions = [session];
  state.data = {session, metadata: {lifecycle: 'archived', selection: {provider_id: 'p-raw', model_id: 'm-raw'}},
    configuration: {declared: true, configured: true, ready: false, prompt_source: 'session_append',
      capabilities: {context_window_source: 'legacy_harness_budget'}}};
  const view = createWorkspaceView(state, () => {});
  view.render();
  assert.equal(node('model-workspace').textContent, 'ws-123');
  assert.equal(node('model-context-note').hidden, false);
  assert.match(node('model-context-note').textContent, /沿用旧版运行预算/);
  assert.doesNotMatch(node('model-context-note').textContent, /legacy_harness_budget/);
  assert.equal(node('model-binding').textContent, 'm-raw');
  assert.equal(node('session-model-summary').textContent, 'm-raw');
  assert.equal(node('model-binding').title, '服务商：p-raw · 请求模型：未知 · 模型 ID：m-raw');
  assert.equal(node('manage-lifecycle').textContent, '已归档');
  assert.equal(node('chat-meta').textContent, '已归档');
  assert.equal(node('session-list').textContent, 'My Session已归档');
  assert.equal(node('session-list').children[0].children[0].title, session.id);
  assert.equal(node('session-list').children[0].children[0].dataset.sessionId, session.id);
});

test('instruction sources follow the last main request without exposing bodies or stale paths', t => {
  const {node,state}=documentFixture(t);
  const session={id:'session-1',title:'rules'};
  state.sessions=[session]; state.session=session;
  state.data={session,metadata:{lifecycle:'active'}};
  const view=createWorkspaceView(state,()=>{});
  const panel=node('project-instructions'),summary=node('project-instructions-summary');
  const list=node('project-instructions-sources'),note=node('project-instructions-note');
  view.render();
  assert.equal(panel.hidden,true);
  state.data.project_instructions={available:true,valid:true,snapshot_event_id:'first',sources:[
    {scope:'user',path:'$HOME/.agents/AGENTS.md'},
    {scope:'project',path:'AGENTS.md'},
    {scope:'directory',path:'src/<test>/AGENTS.md'},
  ],rendered:'private body'};
  view.render();
  assert.equal(panel.hidden,false);
  assert.equal(summary.textContent,'共 3 份');
  assert.deepEqual(list.children.map(c=>c.textContent),['用户','$HOME/.agents/AGENTS.md','工作区根','AGENTS.md','子目录','src/<test>/AGENTS.md']);
  const first=list.children[0];
  view.render();
  assert.equal(list.children[0],first);
  state.data.project_instructions={available:true,valid:true,snapshot_event_id:'second',sources:[]};
  view.render();
  assert.equal(list.children.length,0);
  assert.match(note.textContent,/未加载/);
  state.data.project_instructions={available:true,valid:false,snapshot_event_id:'error',diagnostics:[{source:'lib/AGENTS.md',code:'not_utf8'}]};
  view.render();
  assert.equal(summary.textContent,'加载失败');
  assert.match(note.textContent,/lib\/AGENTS.md.*UTF-8/);
  panel.open=true;
  state.data.project_instructions={available:false,reason:'not_recorded'};
  view.render();
  assert.equal(panel.hidden,true);
  assert.equal(panel.open,false);
  assert.equal(note.textContent,'');
});

test('prompt mode render preserves dirty drafts and defaults old metadata to override', t => {
  const {node, state} = documentFixture(t);
  const session = {id: 'aaaaaaaa-1111-2222-3333-444444444444', title: 'prompt'};
  state.sessions = [session]; state.session = session;
  state.data = {session, metadata: {lifecycle: 'active', system_prompt: 'suffix', prompt_mode: 'append'}, controls: {}, inputs: [], runs: []};
  const appendOption = new Node('option');
  node('prompt-mode').querySelector = () => appendOption;
  const view = createWorkspaceView(state, () => {});
  view.render();
  assert.equal(appendOption.disabled, false);
  assert.equal(node('prompt-mode').value, 'append');
  assert.equal(node('prompt-override').value, 'suffix');
  assert.equal(node('session-prompt-summary').textContent, '追加');
  assert.match(node('prompt-dirty').textContent, /继承服务端提示并追加/);
  state.promptDirty = true; node('prompt-mode').value = 'override'; node('prompt-override').value = 'dirty';
  state.data.metadata = {lifecycle: 'active', system_prompt: 'server', prompt_mode: 'append'};
  view.render();
  assert.equal(node('prompt-mode').value, 'override');
  assert.equal(node('prompt-override').value, 'dirty');
  assert.equal(node('session-prompt-summary').textContent, '未保存');
  state.promptDirty = false;
  state.data.metadata = {lifecycle: 'active', system_prompt: 'legacy override'};
  view.render();
  assert.equal(node('prompt-mode').value, 'override');
  assert.equal(node('prompt-override').value, 'legacy override');
  assert.equal(node('session-prompt-summary').textContent, '覆盖');
  assert.equal(appendOption.disabled, true);
  assert.match(node('prompt-mode').title, /追加不可用/);
});

test('usage metric cards wrap labels and values safely without HTML sinks', () => {
  const css = readFileSync(new URL('../../static/styles.css', import.meta.url), 'utf8');
  const source = readFileSync(new URL('../../static/views/workspace.mjs', import.meta.url), 'utf8');
  assert.match(css, /\.usage-grid\{[^}]*minmax\(min\(100%,145px\),1fr\)/);
  assert.match(css, /\.usage-metric dt\{[^}]*overflow-wrap:anywhere/);
  assert.match(css, /\.usage-metric dd\{[^}]*overflow-wrap:anywhere/);
  assert.match(css, /\.settings-system-grid dt\{[^}]*overflow-wrap:anywhere/);
  assert.doesNotMatch(source, /innerHTML|outerHTML|insertAdjacentHTML|document\.write/);
});




test('session header prefers live run activity over the stale last-run status', t => {
  const {node, state} = documentFixture(t);
  const session = {id: 'bbbbbbbb-1111-2222-3333-444444444444', title: 'running', status: 'stopped'};
  state.session = session; state.sessions = [session];
  state.data = {session, active_run_id: 'run-live', controls: {}, metadata: {lifecycle: 'active'}};
  const view = createWorkspaceView(state, () => {});
  view.render();
  assert.equal(node('chat-meta').textContent, '运行中');
  const status=node('chat-meta').childNodes[0], icon=status.childNodes[0];
  assert.equal(node('chat-meta').title,session.id);
  assert.equal(status.className,'chat-run-status');
  assert.equal(icon.dataset.kind,'running');
  assert.equal(icon.getAttribute('aria-hidden'),'true');
  assert.match(icon.className,/\boperation-spinner\b/);
  assert.equal(status.childNodes[1].textContent,'运行中');
  view.render();
  assert.equal(node('chat-meta').childNodes[0],status,'same-state refresh keeps the animation node');
  state.data = {session, active_run_id: 'run-live', pending_approval_id: 'approval-live', controls: {}, metadata: {lifecycle: 'active'}};
  view.render();
  assert.equal(node('chat-meta').textContent, '等待审批');
  assert.equal(node('chat-meta').childNodes[0].childNodes[0].dataset.kind,'paused');
  assert.doesNotMatch(node('chat-meta').childNodes[0].childNodes[0].className,/operation-spinner/);
  state.data = {session, controls: {}, metadata: {lifecycle: 'active'}};
  view.render();
  assert.equal(node('chat-meta').textContent, '已停止');
  assert.equal(node('chat-meta').childNodes[0].childNodes[0].dataset.kind,'stopped');
});

test('header icons follow displayed state, clear on deselection, and never imply a live run from lifecycle',t=>{
  const {node,state}=documentFixture(t);
  const session={id:'header-session',title:'header',status:'active'};
  state.session=session;state.sessions=[session];
  const view=createWorkspaceView(state,()=>{});
  for(const [status,extra,label,kind] of [
    ['active',{},'活跃',null],
    ['completed',{},'已完成',null],
    ['cancelled',{},'已取消','stopped'],
    ['stopped',{controls:{budget_exhausted:true}},'运行已暂停','paused'],
    ['stopped',{active_run_id:'run',pending_question_id:'question'},'等待回答','paused'],
    ['failed',{active_run_id:'run'},'运行中','running'],
    ['<img src=x>',{},'状态未知',null],
  ]){
    session.status=status;
    state.data={session,metadata:{lifecycle:'active'},controls:{},...extra};
    view.render();
    assert.equal(node('chat-meta').textContent,label);
    const children=node('chat-meta').childNodes[0].childNodes;
    assert.equal(children.length,kind?2:1);
    if(kind){assert.equal(children[0].dataset.kind,kind);assert.equal(children[0].getAttribute('aria-hidden'),'true');}
  }
  state.data=null;view.render();
  assert.equal(node('chat-meta').textContent,'加载中');
  assert.equal(node('chat-meta').childNodes[0].childNodes.length,1);
  state.session=null;view.render();
  assert.equal(node('chat-meta').textContent,'');
  assert.equal(node('chat-meta').childNodes.length,0);
});

test('header status reuses the reduced-motion-aware spinner and keeps idle symbols static',()=>{
  const css=readFileSync(new URL('../../static/styles.css',import.meta.url),'utf8');
  assert.match(css,/\.chat-run-status\{[^}]*display:inline-flex[^}]*white-space:nowrap/);
  assert.match(css,/@media\(prefers-reduced-motion:reduce\)\{\.operation-spinner\{animation:none\}\}/);
  for(const kind of ['paused','stopped']){
    const rule=css.split('.chat-status-icon[data-kind="'+kind+'"]{')[1]?.split('}')[0];
    assert.ok(rule,kind+' has a visible static shape');assert.doesNotMatch(rule,/animation/);
  }
});

function activeSessionState(session, overrides = {}) {
  return {session, metadata: {lifecycle: 'active'}, configuration: {configured: false, ready: false},
    controls: {}, inputs: [], runs: [], ...overrides};
}

test('a missing model keeps the composer draftable and explains why send is disabled', t => {
  const {node, state} = documentFixture(t);
  const session = {id: 'aaaaaaaa-1111-2222-3333-444444444444', title: 'draft', status: 'idle'};
  state.session = session; state.sessions = [session];
  state.info = {model_runtime: {configured: false, ready: false}};
  state.capabilities.add('session.submit');
  state.data = activeSessionState(session);
  createWorkspaceView(state, () => {}).render();
  assert.equal(node('composer-input').disabled, false, 'the textarea stays editable for drafts');
  assert.equal(node('send-btn').disabled, true, 'submit is still guarded');
  assert.equal(node('composer-blocked-note').hidden, false);
  assert.match(node('composer-blocked-note').textContent, /未配置模型/);
  assert.match(node('composer-blocked-note').textContent, /服务商与模型/);
  
  assert.match(node('send-btn').title, /未配置模型/);
});

test('a stopped session offers a nearby resume entry and explains the queue', t => {
  const {node, state} = documentFixture(t);
  const session = {id: 'aaaaaaaa-1111-2222-3333-444444444444', title: 'stopped', status: 'stopped'};
  state.session = session; state.sessions = [session];
  state.capabilities.add('session.resume');
  state.capabilities.add('session.submit');
  state.data = activeSessionState(session, {
    configuration: {configured: true, ready: true},
    controls: {user_stopped: true},
  });
  createWorkspaceView(state, () => {}).render();
  assert.equal(node('composer-input').disabled, false);
  assert.equal(node('composer-resume-btn').hidden, false, 'resume is reachable outside the folded activity panel');
  assert.match(node('composer-blocked-note').textContent, /消息只会排队/);
  assert.match(node('composer-blocked-note').textContent, /恢复运行/);
});

test('interrupted stream residue stays visible with an explicit unsaved marker', t => {
  const {node, state} = documentFixture(t);
  const session = {id: 'aaaaaaaa-1111-2222-3333-444444444444', title: 'partial', status: 'stopped'};
  state.session = session; state.sessions = [session];
  state.data = activeSessionState(session);
  state.interruptedPreviews = [{session_id: session.id, run_id: 'run', step_id: 'step',
    content: '这是已经流出的部分回答', reasoning: '', at: 1}];
  createWorkspaceView(state, () => {}).render();
  assert.equal(node('interrupted-preview').hidden, false);
  assert.match(node('interrupted-preview-meta').textContent, /已中断/);
  assert.match(node('interrupted-preview-meta').textContent, /部分内容未保存/);
  assert.equal(node('interrupted-preview-text').textContent, '这是已经流出的部分回答');
});

test('a recycle-bin session reads as deleted and explains how to restore it', t => {
  const {node, state} = documentFixture(t);
  const session = {id: 'aaaaaaaa-1111-2222-3333-444444444444', title: 'deleted', status: 'stopped'};
  state.session = session; state.sessions = [session];
  state.data = activeSessionState(session, {
    metadata: {lifecycle: 'deleted'},
    configuration: {configured: true, ready: true},
    controls: {user_stopped: true},
  });
  createWorkspaceView(state, () => {}).render();
  assert.equal(node('activity-status-label').textContent, '已删除');
  assert.match(node('chat-meta').textContent, /已删除/);
  assert.doesNotMatch(node('chat-meta').textContent, /已停止/);
  assert.match(node('chat-status').textContent, /回收站/);
  assert.match(node('chat-status').textContent, /恢复/);
});

test('quiet workspace lifecycle reconciliation replaces the initial placeholder', async t => {
  const {node, state} = documentFixture(t);
  state.authenticated = true;
  for (const capability of WORKSPACE_LIFECYCLE_CAPABILITIES) state.capabilities.add(capability);
  const workspace = {workspace_id: '760922f9-83d4-4d3f-b156-40b5f354db2b', workspace_dir: '/project',
    path_utf8: true, lifecycle: 'active', revision: 1, execution_available: true};
  const lifecycle = createWorkspaceLifecycle(state, {rpc: {call: async () => ({workspace})}});
  lifecycle.clear();
  assert.equal(node('workspace-lifecycle-status').textContent, '—');
  assert.equal(await lifecycle.refresh({quiet: true}), true);
  assert.doesNotMatch(node('workspace-lifecycle-status').textContent, /尚未读取/);
  assert.match(node('workspace-lifecycle-status').textContent, /已读取工作区状态：活动 · 修订 1/);
  assert.equal(node('workspace-lifecycle-state').textContent, '活动');
});
