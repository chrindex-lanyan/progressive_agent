// Run the production app and assets against an in-page workbench RPC fixture.
const realFetch = globalThis.fetch.bind(globalThis);
const workspaceId = '12345678-1234-1234-1234-123456789012';
const sessionId = '23456789-2345-2345-2345-234567890123';
const pendingId = '34567890-3456-3456-3456-345678901234';
const workspace = {id:workspaceId, name:'Browser fixture', path:'/fixture/workspace', status:'ready'};
const coldWorkspace = {id:'12345678-1234-1234-1234-123456789013',name:'Cold workspace',path:'/fixture/cold',status:'stopped'};
const session = {id:sessionId, workspace_id:workspaceId, title:'W'.repeat(190)+'会话', status:'idle'};
const coldSession = {id:'23456789-2345-2345-2345-234567890124',title:'Unopened conversation',status:'idle'};
const startupHistory = 'Previously committed answer';
const shell = {inputs:[], runs:[], controls:{}, window:{rounds:0, steps:0, pending_inputs:0}};
const read = 'read-only', write = 'workspace-write', full = 'danger-full-access';
const capabilities = ['session.list.page','session.get','session.transcript.window','session.state.window','session.settings.live',
  'session.permission.set','session.submit','session.resume','session.stop','session.plan.get','team.get','team.message.list','job.list','job.wait','job.cancel','job.output','approval.window','approval.inspect','approval.decide',
  'harness.settings.get','harness.settings.save','harness.settings.reset',
  'workspace.get','workspace.list','workspace.archive','workspace.restore','provider.catalog'];
const $ = id => document.getElementById(id);
const check = (value, label) => {if(!value) throw Error(label);};
const waits = (ms) => new Promise(resolve => setTimeout(resolve,ms));
let pageError;
addEventListener('error', event => {if(event.error) pageError=event.error;});
async function until(condition, label) {
  const deadline = performance.now() + 4000;
  do {if(pageError) throw pageError; if(condition()) return; await waits(20);} while(performance.now() < deadline);
  throw Error(label + ' (login=' + $('login-message').textContent + '; chat=' + $('chat-status').textContent + ')');
}
const durable = JSON.parse(sessionStorage.getItem('permission-fixture') ?? 'null') ?? {mode:write, revision:7, ai:false, settingsRevision:3};
const persist = () => sessionStorage.setItem('permission-fixture', JSON.stringify(durable));
const phase = sessionStorage.getItem('permission-fixture-phase') ?? 'global';
let active = false, pending = false, deny = null, stream, answer = false, losePermissionReply = false;
const confirms = [], permissionCalls = [], settingsCalls = [], evaluationCalls = [];
let planRevision=1, stopped=false, jobStatus='running', harnessReads=0;
const controls=[],startupReads=[];
let releaseDirectory,releaseLifecycle;
const startupDirectory=new Promise(resolve=>{releaseDirectory=resolve;}),startupLifecycle=new Promise(resolve=>{releaseLifecycle=resolve;});
const planRows=Array.from({length:28},(_,n)=>({id:'task-'+n,title:'任务 '+n,order_index:n,status:n===1?'blocked':n===2?'done':'pending',
  detail:'核对状态',depends_on:[],blocked_reason:n===1?'等待报告':null,waiting_for:n===1?'复核员':null,unblock_condition:n===1?'报告返回':null}));
const job=()=>({id:'fixture-job',session_id:sessionId,status:jobStatus,created_at:'2026-01-01',output_bytes:0});
globalThis.confirm = message => {confirms.push(message); return answer;};
globalThis.WebSocket = class {
  constructor() {stream=this; queueMicrotask(() => this.onopen?.());}
  close() {}
};
const update = () => stream.onmessage({data:JSON.stringify({method:'session.state', params:{session_id:sessionId}})});
const configuration = () => ({configured:true,ready:true,permission_mode:durable.mode,revision:durable.revision});
const pendingRow = {id:pendingId, status:'pending', source:'human', created_at:'2026-01-01T00:00:04Z',
  request:{tool:'run_scripts', risk:'ask', fallback_reason:'session_permission_policy', deadline_utc:'2099-01-01T00:00:00Z'}};
const evaluations = [
  {event_id:'fixture-policy', source:'policy', tool:'edit_file', outcome:'allowed', created_at:'2026-01-01T00:00:01Z'},
  {event_id:'fixture-ai', source:'ai', tool:'run_scripts', outcome:'denied', created_at:'2026-01-01T00:00:02Z'},
];
const initialReminders = {clock_notice_enabled:true,clock_notice_interval_minutes:30,
  progress_reminder_enabled:true,progress_reminder_minutes:30,progress_reminder_rounds:10,progress_reminder_steps:100};
const reminderBounds = {clock_notice_interval_minutes:{min:10,max:120},progress_reminder_minutes:{min:10,max:120},
  progress_reminder_rounds:{min:1,max:10000},progress_reminder_steps:{min:1,max:100000}};
const settings = () => ({revision:durable.settingsRevision, team_enabled_by_default:true, ai_approval:durable.ai,
  reminders:durable.reminders??initialReminders,reminders_source:durable.reminders?'global':'runtime',reminder_bounds:reminderBounds});

async function rpc(method, params, headers) {
  check(headers['X-PA-Workspace'] === (method.startsWith('workbench.') ? undefined : workspaceId), 'incorrect RPC workspace for ' + method);
  check(phase!=='global' || method.startsWith('workbench.'), 'workspace RPC before any workspace was opened');
  if(Object.hasOwn(params,'session_id'))check(params.session_id===sessionId,'detail requested for an unopened conversation: '+method);
  startupReads.push({method,workspace:params.workspace_id});
  switch(method) {
    case 'workbench.info': return {ok:true,capabilities:['workbench.settings.get','workbench.settings.save']};
    case 'workbench.list': return {workspaces:[phase==='global'?{...workspace,status:'stopped'}:workspace,coldWorkspace]};
    case 'workbench.open':
      check(phase!=='global' && params.workspace_id===workspaceId, 'worker opened while listing a branch');
      return {workspace};
    case 'workbench.sessions.page': {
      const current=params.workspace_id===workspaceId;
      check((current||params.workspace_id===coldWorkspace.id)&&params.limit===50&&params.lifecycle==='active','unexpected directory page scope');
      if(current&&phase!=='global')await startupDirectory;
      const row=current?(phase==='global'?{...workspace,status:'stopped'}:workspace):coldWorkspace;
      return {workspace:row,sessions:[current?session:coldSession],has_more:false,next_cursor:null};
    }
    case 'workbench.settings.get': return settings();
    case 'workbench.settings.save':
      settingsCalls.push(params);
      check(params.expected_revision===durable.settingsRevision && typeof params.ai_approval==='boolean'
        && Object.keys(params).sort().join(',')==='ai_approval,expected_revision,reminders', 'incorrect host CAS or included unedited keys');
      check(params.reminders.clock_notice_enabled===false && params.reminders.clock_notice_interval_minutes===45
        && params.reminders.progress_reminder_enabled===true && params.reminders.progress_reminder_minutes===40
        && params.reminders.progress_reminder_rounds===12 && params.reminders.progress_reminder_steps===110, 'incorrect global reminder patch');
      durable.ai=params.ai_approval; durable.reminders=params.reminders; durable.settingsRevision++; persist(); return settings();
    case 'harness.settings.get':
      harnessReads++;
      return {revision:1,reminders_managed:true,effective:{runtime:{max_turn_seconds:1800,compaction:{enabled:true},...initialReminders}},
        schema:{fields:{'runtime.max_turn_seconds':{type:'integer',min:1,max:604800},
          'runtime.clock_notice_enabled':{type:'boolean'},'runtime.progress_reminder_enabled':{type:'boolean'},
          ...Object.fromEntries(Object.entries(reminderBounds).map(([key,bounds])=>['runtime.'+key,{type:'integer',...bounds}]))}}};
    case 'system.info': return {capabilities};
    case 'workspace.get':
      await startupLifecycle;
      return {workspace:{workspace_id:workspaceId,lifecycle:'active',revision:1,workspace_dir:workspace.path,path_utf8:true,execution_available:true},running_session_ids:active&&!pending?[sessionId]:[]};
    case 'provider.catalog': return {providers:{}};
    case 'session.get': return session;
    case 'session.events': return {session_id:sessionId,events:[],next_seq:'0',has_more:false};
    case 'session.transcript': return {session_id:sessionId,messages:params.tail?[{seq:'1',event_id:'answer',type:'model.response',message:{role:'assistant',content:startupHistory}}]:[],next_seq:'1',has_older:false,has_more:false};
    case 'session.plan.get':
      check(Object.keys(params).join(',')==='session_id' && params.session_id===sessionId,'unexpected plan read scope');
      return {session_id:sessionId,revision:planRevision,items:planRows};
    case 'team.get': return {session_id:sessionId,enabled:true,leader:null,members:[],tasks:[],board:{entries:[],locks:[]}};
    case 'team.message.list': return {messages:[]};
    case 'grant.list': return {workspace_roots:{version:2,target:'workspace_root',scope:'explicit',grants:[],history:{retention:'current_client_memory',limit:128,truncated:false,events:[]}}};
    case 'job.list': return {session_id:sessionId,jobs:[job()]};
    case 'job.output':return {session_id:sessionId,job_id:'fixture-job',chunks:[],next_seq:0,output_bytes:0,has_more:false};
    case 'job.wait': case 'job.cancel':
      check(params.session_id===sessionId && params.job_id==='fixture-job' && (method==='job.cancel' ? !('timeout_ms' in params) : params.timeout_ms===5000),'incorrect job control scope or timeout');
      controls.push(method); if(method==='job.cancel')jobStatus='cancelled';return {job:job(),timed_out:method==='job.wait'};
    case 'session.stop':case 'session.resume':
      check(params.session_id===sessionId && (method==='session.stop'?params.mode==='immediate':params.reset_budget===false),'incorrect run control');
      controls.push(method);stopped=method==='session.stop';return {};
    case 'session.state': return {...shell,session,controls:{user_stopped:stopped},inputs:[{id:'job-input',origin:'job_completion',content:'模拟作业完成'}],metadata:{lifecycle:'active',revision:1},configuration:configuration(),
      active_run_id:active?'fixture-run':null,pending_approval_id:pending?pendingId:null,approval_state:{evaluations}};
    case 'session.permission.set':
      permissionCalls.push(params);
      check(params.session_id===sessionId && /^[0-9a-f-]{36}$/.test(params.operation_id), 'missing operation/session identity');
      check(params.expected_revision===durable.revision && !active && !pending, 'stale or busy permission request');
      check(params.mode===full?params.confirm_dangerous===true:!Object.hasOwn(params,'confirm_dangerous'), 'incorrect dangerous confirmation flag');
      if(losePermissionReply){losePermissionReply=false;return null;}
      durable.mode=params.mode; durable.revision++; persist(); return configuration();
    case 'approval.window': return params.history ? {session_id:sessionId,approvals:deny?[deny]:[],next_before:null}
      : {session_id:sessionId,pending:pending?pendingRow:null};
    case 'approval.inspect':
      evaluationCalls.push(params);
      return {session_id:sessionId,approval_id:pendingId,display:{commands:[{command:'fixture only',execution_boundary:'host_no_os_sandbox'}]},can_allow:true};
    case 'approval.decide':
      check(params.approval_id===pendingId && params.approved===false, 'expected explicit human denial only');
      pending=false; active=false; deny={...pendingRow,status:'denied'};
      return {approval:deny,effective:true};
    default: throw Error('unexpected RPC: '+method);
  }
}
globalThis.fetch = async (path, options) => {
  const result = body => new Response(JSON.stringify(body), {headers:{'Content-Type':'application/json'}});
  if(path==='/version') return result({workbench:true});
  if(path!=='/rpc') throw Error('unexpected request: '+path);
  const {id,method,params} = JSON.parse(options.body);
  try {
    const reply=await rpc(method,params,options.headers);
    if(method==='session.permission.set'&&reply===null)return new Response(null,{status:503});
    return result({jsonrpc:'2.0',id,result:reply});
  }
  catch(error) {pageError=error; return result({jsonrpc:'2.0',id,error:{code:-32603,message:error.message}});}
};
const select = $('composer-permission-mode'), warning = $('composer-permission-warning'), ai = $('global-settings-ai-approval');
function choose(value) {select.value=value; select.dispatchEvent(new Event('change',{bubbles:true}));}
async function report(result) {await realFetch('/result',{method:'POST',body:JSON.stringify(result)});}
async function openGlobalSettings() {
  await until(() => !$('app-view').hidden && !$('settings-btn').hidden, 'settings not available in the workbench');
  $('app-menu-btn').click(); $('settings-btn').click(); $('settings-tab-global').click();
  await until(() => !$('settings-panel-global').hidden && !ai.disabled, 'host settings did not load');
}
const sidebarSession=id=>$('workbench-list').querySelector('button[data-session-id="'+id+'"]');
const readsOf=method=>startupReads.filter(read=>read.method===method);
async function exerciseGlobalApproval() {
  await until(()=>sidebarSession(sessionId)&&sidebarSession(coldSession.id),'cold workspaces did not list sessions');
  check(startupReads.every(({method})=>method==='workbench.list'||method==='workbench.sessions.page'||method==='workbench.info'), 'cold directory started a worker or hydrated a session');
  check(!stream && $('chat-title').textContent==='选择或新建会话','a cold workbench selected a conversation');
  await openGlobalSettings();
  check(!$('settings-no-workspace').hidden && $('composer-permission').hidden, 'expected the global page without a selected workspace');
  check(!ai.checked && ai.getAttribute('role')==='switch' && $('global-settings-team-default').checked, 'AI switch or team default did not hydrate');
  check(!$('settings-tab-approval') && !$('settings-panel-runtime').textContent.includes('AI 自动审批'), 'duplicate workspace approval controls remain');
  const clock=$('global-settings-clock-notice-enabled'), interval=$('global-settings-clock-notice-minutes');
  check(!$('global-settings-reminders').hidden && !clock.disabled && clock.checked && clock.getAttribute('role')==='switch'
    && interval.value==='30' && interval.labels[0]?.textContent.includes('分钟') && interval.min==='10' && interval.max==='120', 'host reminder controls did not hydrate without workspace');
  check(!$('global-settings-apply-reminders-field').hidden && $('global-settings-save').disabled,'legacy runtime source was not shown before explicit application');
  const fill=(node,value)=>{node.value=value;node.dispatchEvent(new Event('input',{bubbles:true}));};
  clock.click(); fill(interval,'121');
  check($('global-settings-save').disabled && !$('global-settings-reminder-validation').hidden && settingsCalls.length===0,'invalid reminder reached the host');
  fill(interval,'45'); fill($('global-settings-progress-reminder-minutes'),'40');
  fill($('global-settings-progress-reminder-rounds'),'12'); fill($('global-settings-progress-reminder-steps'),'110');
  ai.click(); $('global-settings-save').click();
  await until(() => settingsCalls.length===1 && $('global-settings-status').textContent.includes('通用设置已保存'), 'global approval or reminder settings did not save');
  check(durable.ai===true && durable.reminders.clock_notice_enabled===false && $('global-settings-apply-reminders-field').hidden, 'global save did not publish a typed configuration');
  sessionStorage.setItem('permission-fixture-phase','permission');
  history.replaceState(null,'','/#workspace='+workspaceId+'&session='+sessionId);
  location.reload();
}
async function exerciseRuntimeLock() {
  const panel=$('settings-panel-runtime'), toggle=$('settings-runtime-edit-toggle');
  const seconds=$('settings-runtime-max-turn-seconds'), compaction=$('settings-compaction-enabled');
  const save=$('settings-save'), reset=$('settings-reset'), reload=$('settings-reload');
  $('settings-tab-runtime').click();
  await until(()=>!panel.hidden && !toggle.disabled && seconds.value==='1800','runtime values did not load');
  check([...panel.querySelectorAll('input:not([type=checkbox]), textarea')].every(control=>control.readOnly), 'runtime text fields were not read-only');
  check([...panel.querySelectorAll('input[type=checkbox], select')].every(control=>control.disabled), 'runtime switches and selects were editable');
  check(save.disabled && reset.disabled && !reload.disabled,'runtime footer did not protect writes while allowing reload');
  save.click(); reset.click(); compaction.click();
  check(compaction.checked,'a disabled runtime switch changed');
  const advanced=$('settings-runtime-advanced');
  advanced.querySelector('summary').click();
  check(advanced.open,'locked runtime details could not be opened');
  check(!$('settings-reminders-managed').hidden && $('settings-clock-notice').hidden && $('settings-progress-reminders').hidden,
    'managed Runtime exposed a conflicting reminder editor');
  const help=$('settings-runtime-context-budget-help-trigger');
  help.click();
  check(help.getAttribute('aria-expanded')==='true','field help stopped working while locked');
  reload.click();
  await until(()=>harnessReads===2 && !toggle.disabled,'locked runtime reload did not settle');
  check(seconds.readOnly && save.disabled,'reload unlocked runtime editing');
  toggle.click();
  check(!seconds.readOnly && !compaction.disabled && !save.disabled && !reset.disabled,'explicit unlock did not enable editing');
  seconds.value='2000'; seconds.dispatchEvent(new Event('input',{bubbles:true}));
  $('settings-close').click();
  $('app-menu-btn').click(); $('settings-btn').click();
  check(!panel.hidden && seconds.value==='2000' && seconds.readOnly && save.disabled && toggle.textContent==='解锁编辑',
    'reopen did not re-lock while keeping the runtime draft');
  check($('settings-runtime-edit-status').textContent.includes('未保存的草稿'),'locked draft was not identified');
  $('settings-close').click();
}
async function exerciseTaskLayout(input,draft) {
  const bar=$('task-plan-bar'),rows=$('task-plan-rows'),toggle=$('task-plan-toggle');
  await until(()=>!bar.hidden,'personal plan missing outside team view');
  check(!bar.open && $('task-plan-counts').textContent.includes('阻塞 1'),'default summary or blocked count incorrect');
  toggle.focus();toggle.click();rows.focus();rows.scrollTop=48;
  const scroll=rows.scrollTop,first=rows.firstElementChild;
  check(scroll>0 && rows.scrollHeight>rows.clientHeight,'task list did not scroll locally');
  planRevision++;planRows[1].title='新的阻塞标题';
  stream.onmessage({data:JSON.stringify({method:'session.event',params:{session_id:sessionId,event:{type:'tasknode.updated',items:['伪造']}}})});
  await until(()=>rows.textContent.includes('新的阻塞标题'),'durable task update did not render');
  check(bar.open && document.activeElement===rows && rows.firstElementChild===first && rows.scrollTop===scroll && input.value===draft,'poll lost node, focus, scroll or draft');
  check($('inspector').hidden && !$('activity-details').open && $('queue-heading').getBoundingClientRect().height===0, 'activity must start collapsed behind session tools');
  check($('activity-details').closest('#inspector') && !$('chat-section').contains($('activity-content')), 'activity leaked below the composer');
  $('inspector-toggle').click();const primary=[...document.querySelectorAll('#inspector-nav > [role=tab]:not([hidden])')];
  check(primary.map(node=>node.textContent).join('、')==='概览、搜索、会话','tab order or capability wrong');
  const key=(node,key)=>node.dispatchEvent(new KeyboardEvent('keydown',{key,bubbles:true}));
  primary[2].focus();key(primary[2],'ArrowRight');check(document.activeElement===primary[0] && !$('blackboard-panel').open,'keyboard navigation lost selected tab');
  $('task-panel').querySelector('summary').click();check($('task-panel').open,'tasks did not open');
  check(!$('inspector-more') && !$('inspector-extra-tabs'),'obsolete tab overflow controls remain');
  check($('task-plan-items').children.length===rows.children.length && $('task-plan-items').textContent.includes('新的阻塞标题') && $('task-plan-items').textContent.includes('解除条件：报告返回'),'bar and task details divergent');
  const tab=id=>document.querySelector('#inspector-nav [aria-controls~="'+id+'"]');
  tab('history-panel').focus();key(tab('history-panel'),'ArrowLeft');check(document.activeElement===tab('task-panel') && $('task-panel').open,'tab keyboard navigation failed');
  check($('session-pulse').parentElement?.id==='composer-form' && !$('activity-details').contains($('session-pulse')) && $('queue-list').textContent.includes('后台任务通知') && $('queue-list').textContent.includes('不是用户指令或团队授权'),'lost composer metrics or machine origin');
  const pulseRect=$('session-pulse').getBoundingClientRect(),cardRect=$('composer-form .composer-card').getBoundingClientRect();
  check(pulseRect.width>0 && Math.abs((pulseRect.left+pulseRect.right)/2-(cardRect.left+cardRect.right)/2)<=2 && pulseRect.top>=cardRect.bottom-1 && pulseRect.bottom<=innerHeight+1,'quick usage is not centered below the composer input');
  $('jobs-section').querySelector('summary').click();
  const jobButton=cap=>$('jobs-list').querySelector('[data-cap="'+cap+'"]');
  await until(()=>jobButton('job.wait') && !jobButton('job.wait').disabled,'job unavailable on activity page');
  jobButton('job.wait').click();await until(()=>controls.includes('job.wait')&&!jobButton('job.cancel').disabled,'job wait did not settle');
  jobButton('job.cancel').click();await until(()=>controls.includes('job.cancel') && jobButton('job.wait').disabled,'job cancel did not settle');
  $('stop-immediate-btn').click();await until(()=>!$('composer-resume-btn').hidden && $('chat-meta').textContent.includes('已停止'),'stopped state lost from chat');
  const note=$('composer-blocked-note');check(note.closest('.composer-controls') && note.getBoundingClientRect().top>=input.getBoundingClientRect().bottom,'stopped hint squeezed the message field');
  check(primary[1].getAttribute('aria-selected')==='true' && !$('activity-details').open,'switching tabs did not keep the task pane active');
  $('inspector-toggle').click();$('composer-resume-btn').click();await until(()=>$('composer-resume-btn').hidden,'composer resume did not settle');
  check(controls.join(',')==='job.wait,job.cancel,session.stop,session.resume','unexpected operation');
  check($('inspector').hidden && !$('activity-details').open && $('queue-heading').getBoundingClientRect().height===0, 'activity remained visible after closing session tools');
  bar.open=false;input.focus();check(document.activeElement===input && input.value===draft,'task tools discarded the focused draft');
}
async function exerciseSidebarNames() {
  const collapsed=$('session-sidebar').classList.contains('collapsed');
  if(collapsed)$('sidebar-toggle').click();
  const project=$('workbench-list').querySelector('.workbench-project-name');
  const row=()=>$('workbench-list').querySelector('button[data-session-id="'+sessionId+'"]');
  await until(()=>row()?.getClientRects().length,'workbench session did not become visible');
  const button=row(),label=button.querySelector('.workbench-name-text');
  const hover=node=>node.dispatchEvent(new PointerEvent('pointerenter',{pointerType:'mouse'}));
  const popup=()=>document.querySelector('.workbench-name-tooltip:not([hidden])');
  hover(project);check(!popup(),'short workspace name should not open a popup');
  check(label.scrollWidth>label.clientWidth && getComputedStyle(label).textOverflow==='ellipsis','long session name did not ellipsize');
  hover(button);
  const content=popup()?.firstElementChild;
  check(content?.textContent===session.title && content.scrollHeight>content.clientHeight &&
    content.clientHeight<=Math.ceil(5*parseFloat(getComputedStyle(content).lineHeight)), 'full title is not capped at five scrollable lines');
  content.scrollTop=24;check(content.scrollTop>0,'full title could not scroll');
  button.dispatchEvent(new KeyboardEvent('keydown',{key:'Escape',bubbles:true,cancelable:true}));
  check(!popup(),'Escape did not dismiss the full title');
  const visible=node=>!!node.querySelector('.workbench-running-spinner:not([hidden])');
  active=true;update();
  await until(()=>visible(project)&&visible(button)&&visible($('workbench-current')),'active run did not mark both names');
  active=false;update();
  await until(()=>!visible(project)&&!visible(button)&&!visible($('workbench-current')),'ended run did not clear the marks');
  check(row()===button,'activity refresh replaced the session button');
  if(collapsed)$('sidebar-toggle').click();
}
async function exercisePermission(resume) {
  await until(()=>sidebarSession(coldSession.id) && $('chat-title').textContent===session.title && $('transcript-list').textContent.includes(startupHistory)
    && !$('task-plan-bar').hidden && readsOf('session.state').length>0 && readsOf('provider.catalog').length>0, 'selected details waited for the directory or lifecycle read');
  check(!sidebarSession(sessionId) && $('send-btn').disabled && readsOf('workspace.get').length>0, 'selection needs a writable workspace snapshot before sending');
  check(readsOf('workbench.open').length===1 && readsOf('session.get').length===1 && readsOf('provider.catalog').length===1, 'link boot opened, verified or read catalog twice');
  check(readsOf('workbench.sessions.page').filter(read=>read.workspace===workspaceId).length===1,'initial socket duplicated the directory read');
  releaseLifecycle();releaseDirectory();
  await until(()=>sidebarSession(sessionId)?.getAttribute('aria-current')==='page','loaded directory did not mark the restored session');
  const restoredMode=resume?full:write;
  await until(() => !select.disabled && select.value===restoredMode && select.dataset.mode===restoredMode
    && (!resume || (!warning.hidden && warning.getBoundingClientRect().width>0)), 'permission mode did not hydrate from the workbench state');
  check(select instanceof HTMLSelectElement && select.labels[0]?.textContent==='权限模式', 'native permission combobox lacks its name');
  check([...select.options].map(option=>option.value).join(',')===[read,write,full].join(','), 'incorrect permission choices');
  if(resume) {
    check(!warning.hidden && warning.getBoundingClientRect().width>0 && permissionCalls.length===0, 'restored full access lacks warning or attempted a write');
    await openGlobalSettings();
    check(ai.checked && $('global-settings-team-default').checked && settingsCalls.length===0, 'global policy did not restore in a selected workspace');
    check(!$('global-settings-clock-notice-enabled').checked && $('global-settings-clock-notice-minutes').value==='45'
      && $('global-settings-progress-reminder-enabled').checked && $('global-settings-progress-reminder-steps').value==='110', 'published reminders did not restore in a selected workspace');
    await exerciseRuntimeLock();
    await report({ok:true,checks:'host-global reminder toggles and integer cadence, explicit save without a workspace and readback after reopen, no duplicate Runtime editor; cold directory does not start workers; verified link paints before lists and lifecycle while sending is fenced; runtime defaults to read-only and relocks after reopen; host-global CAS without a workspace, policy restored in workspace, uncertain session CAS blocks execution until an explicit replacement, dangerous confirmation, running approval gate, three sources, human denial and reload; sidebar name ellipsis, scrollable full title and workbench running marks; task row focus/scroll, ordered keyboard tabs, machine queue origin, job wait/cancel, stop and composer resume'});
    return;
  }
  const input=$('composer-input'), send=$('send-btn'), resumeButton=$('resume-btn'), stop=$('stop-immediate-btn');
  const draft='browser fixture draft'; input.value=draft; input.dispatchEvent(new Event('input',{bubbles:true}));
  check(!send.disabled && !resumeButton.disabled && !$('reset-budget').checked, 'idle fixture cannot send or resume');
  $('reset-budget').click();
  await until(() => !resumeButton.disabled && stop.disabled && $('reset-budget').checked, 'budget reset switch did not gate stop while keeping resume');
  $('reset-budget').click();
  await until(() => !resumeButton.disabled && !stop.disabled && !$('reset-budget').checked, 'clearing budget reset did not restore stop actions');
  await exerciseSidebarNames();
  await exerciseTaskLayout(input,draft);
  losePermissionReply=true; choose(read);
  await until(() => select.value==='' && !select.disabled && $('composer-permission-note').textContent.includes('上次权限更新待确认'), 'missing receipt did not offer explicit recovery');
  check(send.disabled && resumeButton.disabled && !stop.disabled && !input.disabled && input.value===draft, 'uncertain permission changed draft or left an execution path enabled');
  choose(write);
  await until(() => select.value===write && !send.disabled && !resumeButton.disabled, 'fresh CAS did not restore execution');
  check(permissionCalls.length===2 && permissionCalls[0].expected_revision===permissionCalls[1].expected_revision
    && permissionCalls[0].operation_id!==permissionCalls[1].operation_id && input.value===draft, 'recovery reused an operation or dropped the draft');
  choose(read); await until(() => select.value===read, 'read-only selection did not commit');
  choose(full);
  check(confirms.length===1 && confirms[0].includes('工作区外') && permissionCalls.length===3 && select.value===read, 'cancelled upgrade attempted a mutation');
  answer=true; choose(full);
  await until(() => select.value===full && warning.getBoundingClientRect().width>0, 'full-access selection did not commit and warn');
  active=true; pending=true; update();
  await until(() => select.disabled && !$('pending-approval-dock').hidden, 'running approval did not lock the permission mode');
  choose(write);
  check(permissionCalls.length===4 && select.value===full && !warning.hidden, 'run altered or concealed the active permission');
  const dock=$('pending-approval-dock'), allow=dock.querySelector('[data-decision="allow"]');
  await until(() => !allow.disabled, 'the pending operation detail did not load automatically');
  check(dock.textContent.includes('来源：人工审批'), 'human approval was mislabelled');
  check(evaluationCalls.length===1, 'the automatic detail load was requested more than once');
  check(dock.textContent.includes('未隔离的宿主机执行'), 'explicit host boundary was not highlighted');
  dock.querySelector('[data-decision="deny"]').click();
  await until(() => !select.disabled && dock.hidden, 'human denial did not settle');
  $('inspector-toggle').click();
  check(!$('inspector-more') && !$('inspector-extra-tabs'), 'obsolete tab overflow controls present');
  document.querySelector('#inspector-nav [aria-controls~="approvals-panel"]').click();
  await until(() => $('approvals-list').textContent.includes('人工审批 · 已拒绝'), 'human denial history not rendered');
  const history = $('approvals-list').textContent;
  check(history.includes('规则判定 · 已允许') && history.includes('自动判定 · 已拒绝') && evaluationCalls.length===1, 'rule, automatic and human history not distinct');
  sessionStorage.setItem('permission-fixture-phase','resumed'); location.reload();
}
try {
  await import('/static/app.mjs');
  if(phase==='global') await exerciseGlobalApproval();
  else await exercisePermission(phase==='resumed');
} catch(error) {await report({ok:false,error:String(error)+'\n'+(error.stack??'')});}
