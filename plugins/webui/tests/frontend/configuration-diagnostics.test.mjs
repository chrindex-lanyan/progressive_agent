import test from 'node:test';
import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
import {configurationDiagnostics, createWorkspaceView} from '../../static/views/workspace.mjs';
import {createState} from '../../static/state.mjs';
import {createArtifactViews} from '../../static/artifacts.mjs';
import {createWorkspaceLifecycle,WORKSPACE_LIFECYCLE_CAPABILITIES} from '../../static/views/workspace-lifecycle.mjs';
import {Node} from './fake-dom.mjs';
import {installFakeDocument} from './fake-document.mjs';

function documentFixture(t) {
  return {node: installFakeDocument(t), state: createState()};
}

test('configuration diagnostics distinguishes missing and null fields', () => {
  const view = configurationDiagnostics({
    available: true, recovered: false, settings_valid: true,
    prompt_source: 'session', prompt_bytes: 0, unavailable_reason: null,
    capabilities: {
      context_window: 32768, context_window_source: 'declared', max_output_tokens: 4096,
      vision: true, thinking: false, thinking_levels: ['low', 'high'],
      default_thinking_level: null, tools: true, future_flag: '<unsafe>',
    },
  });
  assert.equal(view.present, true);
  assert.equal(view.capabilitiesPresent, true);
  const fields = Object.fromEntries(view.fields.map(field => [field.key, field.text]));
  assert.equal(fields.available, 'true');
  assert.equal(fields.recovered, 'false');
  assert.equal(fields.settings_valid, 'true');
  assert.equal(fields.prompt_source, 'session');
  assert.equal(fields.prompt_bytes, '0');
  assert.equal(fields.unavailable_reason, 'null（无）');
  const caps = Object.fromEntries(view.capabilityRows.map(row => [row.key, row.text]));
  assert.equal(caps.context_window, '32768');
  assert.equal(caps.thinking_levels, 'low, high');
  assert.equal(caps.default_thinking_level, 'null');
  assert.equal(caps['capabilities.future_flag'], '<unsafe>');
  assert.equal(view.capabilityRows.length, 9);
  const missing = configurationDiagnostics({available: true});
  const missingFields = Object.fromEntries(missing.fields.map(field => [field.key, field.text]));
  assert.equal(missingFields.recovered, '缺失');
  assert.equal(missingFields.prompt_bytes, '缺失');
  assert.equal(missingFields.unavailable_reason, '缺失');
  assert.equal(missing.capabilityRows.every(row => row.text === '缺失'), true);
});

test('rendered computed configuration is session-sourced, complete, and text-only', t => {
  const {node, state} = documentFixture(t);
  const session = {id: 'aaaaaaaa-1111-2222-3333-444444444444', title: 'config'};
  state.sessions = [session];
  state.session = session;
  state.data = {configuration: {
    available: true, recovered: true, settings_valid: false,
    prompt_source: '  <img src=x onerror=window.bad=1>  ', prompt_bytes: 0,
    unavailable_reason: null,
    capabilities: {
      context_window: 64000, vision: true, thinking: false, tools: true,
      thinking_levels: ['low', 'high'], default_thinking_level: null,
    },
  }};
  const view = createWorkspaceView(state, () => {});
  view.render();
  assert.match(node('model-config-source').textContent, /session\.state\.configuration/);
  assert.equal(node('model-config-available').textContent, 'true');
  assert.equal(node('model-config-recovered').textContent, 'true');
  assert.equal(node('model-config-settings_valid').textContent, 'false');
  assert.equal(node('model-config-prompt_source').textContent, '  <img src=x onerror=window.bad=1>  ');
  assert.equal(node('model-config-prompt_bytes').textContent, '0');
  assert.equal(node('model-config-unavailable_reason').textContent, 'null（无）');
  const caps = node('model-capabilities').textContent;
  for (const expected of ['context_window', '64000', 'vision', 'true', 'thinking', 'false',
    'tools', 'thinking_levels', 'low, high', 'default_thinking_level', 'null']) {
    assert.ok(caps.includes(expected), 'missing ' + expected);
  }
  assert.ok(caps.includes('context_window_source') && caps.includes('max_output_tokens'));
  assert.equal(node('model-capabilities').childNodes.length, 8);
  assert.doesNotMatch(node('model-capabilities').childNodes.map(child => child.textContent).join(''), /<img/);
  assert.equal(node('model-config-source').childNodes.length, 0);
});

test('common session panels localize status without replacing identifiers or protocol diagnostics', t => {
  const {node, state} = documentFixture(t);
  const session = {id: 'aaaaaaaa-1111-2222-3333-444444444444', title: 'My Session', status: 'completed'};
  state.session = session; state.sessions = [session];
  state.data = {session, metadata: {lifecycle: 'archived', selection: {provider_id: 'p-raw', model_id: 'm-raw'}},
    configuration: {declared: true, configured: true, ready: false, prompt_source: 'session_append',
      capabilities: {context_window_source: 'legacy_harness_budget'}}};
  const view = createWorkspaceView(state, () => {});
  view.render();
  assert.equal(node('model-config-prompt_source').textContent, '会话追加');
  assert.equal(node('model-config-prompt_source').title, 'session_append');
  assert.equal(node('model-state').textContent, '已声明：是 · 已配置：是 · 就绪：否 · 连接已验证：未知');
  assert.match(node('model-config-source').title, /ready=false/);
  assert.match(node('model-capabilities').textContent, /legacy_harness_budget/);
  assert.doesNotMatch(node('model-context-note').textContent, /legacy_harness_budget/);
  assert.equal(node('model-binding').textContent, 'm-raw');
  assert.equal(node('model-binding').title, '服务商：p-raw · 请求模型：未知 · 模型 ID：m-raw');
  assert.equal(node('manage-lifecycle').textContent, '已归档');
  assert.equal(node('chat-meta').textContent, session.id + ' · 已归档');
  assert.match(node('session-list').textContent, /My Session已归档 · aaaaaaaa/);
  assert.equal(node('session-list').children[0].children[0].dataset.sessionId, session.id);
});

test('old Core without configuration degrades to explicit missing text without RPC', t => {
  const {node, state} = documentFixture(t);
  state.sessions = [];
  state.session = null;
  state.data = null;
  state.info = {model_runtime: {configured: false, ready: false}};
  const view = createWorkspaceView(state, () => {});
  view.render();
  assert.match(node('model-config-source').textContent, /system\.info\.model_runtime/);
  for (const id of ['model-config-available', 'model-config-recovered', 'model-config-settings_valid',
    'model-config-prompt_source', 'model-config-prompt_bytes', 'model-config-unavailable_reason']) {
    assert.equal(node(id).textContent, '缺失', id);
    assert.equal(node(id).getAttribute('data-missing'), 'true', id);
  }
  assert.match(node('model-capabilities-note').textContent, /当前 Core 未提供模型能力/);
  assert.equal(node('model-capabilities').childNodes.length, 8);
  state.info = {};
  view.render();
  assert.match(node('model-config-source').textContent, /不可得/);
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
  assert.match(node('prompt-dirty').textContent, /继承服务端提示并追加/);
  state.promptDirty = true; node('prompt-mode').value = 'override'; node('prompt-override').value = 'dirty';
  state.data.metadata = {lifecycle: 'active', system_prompt: 'server', prompt_mode: 'append'};
  view.render();
  assert.equal(node('prompt-mode').value, 'override');
  assert.equal(node('prompt-override').value, 'dirty');
  state.promptDirty = false;
  state.data.metadata = {lifecycle: 'active', system_prompt: 'legacy override'};
  view.render();
  assert.equal(node('prompt-mode').value, 'override');
  assert.equal(node('prompt-override').value, 'legacy override');
  assert.equal(appendOption.disabled, true);
  assert.match(node('prompt-mode').title, /追加不可用/);
});

test('configuration diagnostics has narrow wrapped styles and no HTML sinks', () => {
  const css = readFileSync(new URL('../../static/styles.css', import.meta.url), 'utf8');
  const source = readFileSync(new URL('../../static/views/workspace.mjs', import.meta.url), 'utf8');
  assert.match(css, /#model-config-diagnostics/);
  assert.match(css, /#model-config-source,#model-capabilities-note\{overflow-wrap:anywhere\}/);
  assert.match(css, /#model-config-diagnostics \.usage-grid\{margin:6px 0\}/);
  assert.doesNotMatch(source, /innerHTML|outerHTML|insertAdjacentHTML|document\.write/);
});

test('changing only PDF preview capabilities updates existing transcript cards', t => {
  const {node,state}=documentFixture(t);
  const session='aaaaaaaa-1111-2222-3333-444444444444';
  const event='bbbbbbbb-1111-2222-3333-444444444444';
  state.authenticated=true;
  state.session={id:session};
  state.data={metadata:{lifecycle:'active'}};
  state.capabilities=new Set(['session.asset','session.transcript.artifacts']);
  state.messages.set(event,{
    type:'tool.result',event_id:event,seq:'1',message:{role:'tool',content:'PDF'},
    artifact_display:{version:1,tool:'document.inspect',items:[{
      artifact_index:0,asset:{sha256:'0'.repeat(64),bytes:1024},media_type:'application/pdf',filename:'document-inspect-0-1.pdf',
    }]},
  });
  const artifactViews=createArtifactViews(state,{rpc:{call(){assert.fail('must require a click');}}});
  const view=createWorkspaceView(state,()=>{},null,artifactViews);
  const transcript=node('transcript-list');
  view.render();
  assert.doesNotMatch(transcript.textContent,/预览 PDF/);
  assert.match(transcript.textContent,/下载到本机打开/);
  state.capabilities.add('session.artifact.preview');
  state.capabilities.add('session.artifact.preview.cancel');
  view.render();
  assert.match(transcript.textContent,/预览 PDF/);
  state.capabilities.delete('session.artifact.preview.cancel');
  view.render();
  assert.doesNotMatch(transcript.textContent,/预览 PDF/);
  assert.match(transcript.textContent,/下载到本机打开/);
  state.capabilities.add('session.artifact.preview.cancel');
  state.data.metadata.lifecycle='archived';
  view.render();
  assert.doesNotMatch(transcript.textContent,/预览 PDF/);
  state.data.metadata.lifecycle='active';
  view.render();
  assert.match(transcript.textContent,/预览 PDF/);
  state.capabilities.add('workspace.get');
  state.workspaceLifecycle={execution_available:false};
  view.render();
  assert.doesNotMatch(transcript.textContent,/预览 PDF/);
});

test('changing only Office preview capability updates existing document cards', t => {
  const {node,state}=documentFixture(t);
  const session='aaaaaaaa-1111-2222-3333-444444444444';
  const event='bbbbbbbb-1111-2222-3333-444444444444';
  state.authenticated=true;
  state.session={id:session};
  state.data={metadata:{lifecycle:'active'}};
  state.capabilities=new Set(['session.asset','session.transcript.artifacts',
    'session.artifact.preview','session.artifact.preview.cancel']);
  state.messages.set(event,{
    type:'tool.result',event_id:event,seq:'1',message:{role:'tool',content:'DOCX'},
    artifact_display:{version:1,tool:'document.inspect',items:[{
      artifact_index:0,asset:{sha256:'0'.repeat(64),bytes:1024},
      media_type:'application/vnd.openxmlformats-officedocument.wordprocessingml.document',filename:'document-inspect-0-1.docx',
    }]},
  });
  const artifactViews=createArtifactViews(state,{rpc:{call(){assert.fail('must require a click');}}});
  const view=createWorkspaceView(state,()=>{},null,artifactViews);
  const transcript=node('transcript-list');
  view.render();
  assert.doesNotMatch(transcript.textContent,/预览 DOCX/);
  assert.match(transcript.textContent,/下载到本机打开/);
  state.capabilities.add('session.artifact.office_preview');
  view.render();
  assert.match(transcript.textContent,/预览 DOCX/);
  state.capabilities.delete('session.artifact.office_preview');
  view.render();
  assert.doesNotMatch(transcript.textContent,/预览 DOCX/);
  assert.match(transcript.textContent,/下载到本机打开/);
});

test('input preview format and lifecycle changes rerender existing user transcript cards', t => {
  const {node,state}=documentFixture(t);
  const session='aaaaaaaa-1111-2222-3333-444444444444';
  const event='bbbbbbbb-1111-2222-3333-444444444444';
  const attachment='cccccccc-1111-2222-3333-444444444444';
  const upload='dddddddd-1111-2222-3333-444444444444';
  state.authenticated=true;
  state.session={id:session};
  state.data={metadata:{lifecycle:'active'}};
  state.capabilities=new Set(['session.asset','session.input.documents.preview','session.artifact.preview.cancel']);
  state.messages.set(event,{
    type:'user.message',event_id:event,seq:'1',message:{role:'user',content:'Document'},
    injection:{origin:'user'},documents:[{document_id:attachment,upload_id:upload,format:'pdf',
      media_type:'application/pdf',asset:{sha256:'0'.repeat(64),bytes:1024}}],
  });
  const artifactViews=createArtifactViews(state,{rpc:{call(){assert.fail('must require a click');}}});
  const view=createWorkspaceView(state,()=>{},null,artifactViews);
  const transcript=node('transcript-list');
  view.render();
  assert.doesNotMatch(transcript.textContent,/预览 PDF/);
  state.info={input_document_preview:{version:1,formats:['pdf']}};
  view.render();
  assert.match(transcript.textContent,/预览 PDF/);
  state.data.metadata.lifecycle='archived';
  view.render();
  assert.doesNotMatch(transcript.textContent,/预览 PDF/);
  assert.match(transcript.textContent,/下载到本机打开/);
});

test('session header prefers live run activity over the stale last-run status', t => {
  const {node, state} = documentFixture(t);
  const session = {id: 'bbbbbbbb-1111-2222-3333-444444444444', title: 'running', status: 'stopped'};
  state.session = session; state.sessions = [session];
  state.data = {session, active_run_id: 'run-live', controls: {}, metadata: {lifecycle: 'active'}};
  const view = createWorkspaceView(state, () => {});
  view.render();
  assert.equal(node('chat-meta').textContent, session.id + ' · 运行中');
  const status=node('chat-meta').childNodes[1], icon=status.childNodes[0];
  assert.equal(node('chat-meta').childNodes[0].textContent,session.id+' · ');
  assert.equal(status.className,'chat-run-status');
  assert.equal(icon.dataset.kind,'running');
  assert.equal(icon.getAttribute('aria-hidden'),'true');
  assert.match(icon.className,/\boperation-spinner\b/);
  assert.equal(status.childNodes[1].textContent,'运行中');
  view.render();
  assert.equal(node('chat-meta').childNodes[1],status,'same-state refresh keeps the animation node');
  state.data = {session, active_run_id: 'run-live', pending_approval_id: 'approval-live', controls: {}, metadata: {lifecycle: 'active'}};
  view.render();
  assert.equal(node('chat-meta').textContent, session.id + ' · 等待审批');
  assert.equal(node('chat-meta').childNodes[1].childNodes[0].dataset.kind,'paused');
  assert.doesNotMatch(node('chat-meta').childNodes[1].childNodes[0].className,/operation-spinner/);
  state.data = {session, controls: {}, metadata: {lifecycle: 'active'}};
  view.render();
  assert.equal(node('chat-meta').textContent, session.id + ' · 已停止');
  assert.equal(node('chat-meta').childNodes[1].childNodes[0].dataset.kind,'stopped');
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
    assert.equal(node('chat-meta').textContent,session.id+' · '+label);
    const children=node('chat-meta').childNodes[1].childNodes;
    assert.equal(children.length,kind?2:1);
    if(kind){assert.equal(children[0].dataset.kind,kind);assert.equal(children[0].getAttribute('aria-hidden'),'true');}
  }
  state.data=null;view.render();
  assert.equal(node('chat-meta').textContent,session.id+' · 加载中');
  assert.equal(node('chat-meta').childNodes[1].childNodes.length,1);
  state.session=null;view.render();
  assert.equal(node('chat-meta').textContent,'消息、审批与运行记录，在同一处有序协作。');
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
  assert.match(node('composer-blocked-note').textContent, /尚未配置模型/);
  assert.match(node('composer-blocked-note').textContent, /消息不会发送/);
  assert.match(node('composer-blocked-note').textContent, /草稿会保留/);
  assert.match(node('send-btn').title, /尚未配置模型/);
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
  assert.match(node('workspace-lifecycle-status').textContent, /尚未读取工作区状态/);
  assert.equal(await lifecycle.refresh({quiet: true}), true);
  assert.doesNotMatch(node('workspace-lifecycle-status').textContent, /尚未读取/);
  assert.match(node('workspace-lifecycle-status').textContent, /已读取工作区状态：活动 · 修订 1/);
  assert.equal(node('workspace-lifecycle-state').textContent, '活动');
});
