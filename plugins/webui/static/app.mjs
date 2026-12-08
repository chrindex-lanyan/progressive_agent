import {createPanelTabs} from './views/tabs.mjs';
import {createState,context,current,operationId,selectSession,activeSession,eligibility,hasUnconfirmedUploadSubmit,memberPageHash,memberPageFromHash,sessionHash,sessionFromHash,sessionIdFromHash,teamSupported} from './state.mjs';
import {createSessionList} from './session-list.mjs';
import {createSessionHistory} from './session-history.mjs';
import {createHistoryGrants} from './history-grants.mjs';
import {createSshGrants} from './ssh-grants.mjs';
import {createRootGrants} from './root-grants.mjs';
import {createKbModelGrants} from './kb-model-grants.mjs';
import {createRpc,humanizeError,errorDiagnostic,loginFailureText,isTransientError,isTransientBannerText} from './rpc.mjs';
import {createWorkbenchClient,createWorkbenchView,parseWorkspaceHash,workspaceHash,browserTabWorkspaceDrafts,isArchivedWorkspace} from './workbench.mjs';
import {createEvents} from './events.mjs';
import {createActions,confirmLogout} from './actions.mjs';
import {createExports} from './exports.mjs';
import {createImageViews,imageSources} from './images.mjs';
import {createImageUploads,canUploadImages,imageUploadSupported} from './image-uploads.mjs';
import {createDocumentUploads,canUploadDocuments,documentUploadSupported} from './document-uploads.mjs';
import {createSessionDocuments} from './session-documents.mjs';
import {bindComposerAttachments} from './composer-attachments.mjs';
import {createArtifactViews} from './artifacts.mjs';
import {createPermissionControls,createThinkingControls,createWorkspaceView} from './views/workspace.mjs';
import {createJobsView} from './jobs.mjs';
import {createAutomationsView} from './automations.mjs';
import {createGoalView} from './goal.mjs';
import {createUsageView} from './views/usage.mjs';
import {createSessionNavigation,createSessionSidebar} from './views/navigation.mjs';
import {createSettingsView,createAppMenu} from './views/settings.mjs';
import {createAuditExport} from './audit-export.mjs';
import {createReviewsView} from './views/reviews.mjs';
import {createOperationFeedback} from './views/operation-feedback.mjs';
import {createQuestionsView} from './views/questions.mjs';
import {$,status,toggleInspector} from './views/dom.mjs';
import {installFieldHelp} from './views/field-help.mjs';
import {installPaneResizers} from './layout.mjs';
import {createTaskPlanView,createBlackboardView} from './views/task-plan.mjs';
import {createInspectorSpaceController,createWorkspaceFilesView} from './views/workspace-files.mjs';
import {bindDialogFocusTrap} from './dialog-focus.mjs';
import {MISSING_WORKSPACE_ID,WORKSPACE_OPEN_FAILED} from './workspace-copy.mjs';
installFieldHelp();
installPaneResizers();
const state=createState(),rpc=createRpc(undefined,{workspace:()=>state.workbench?state.workspaceId:undefined});
const diskUsagePanel=$('session-disk-usage');
const diskUsageRefresh=$('session-disk-refresh');
let diskUsageEpoch, diskUsageRequest;
const workbenchClient=createWorkbenchClient(rpc);
const tabDrafts=browserTabWorkspaceDrafts();
const feedback=createOperationFeedback(state,document,$('operation-feedback'));
let workbenchHydrating=false,workbenchSocketSeen=false;
let untitledSequence=0;
// The model normally names a session from its first turn. Without a configured
// model that never happens, so give each new session a distinguishable local
// title instead of leaving a tree full of "Untitled" (WDA-014).
function defaultSessionTitle(){
  const configuration=state.data?.configuration??state.info?.model_runtime;
  if(configuration?.configured!==false)return '';
  untitledSequence+=1;
  const now=new Date(),pad=value=>String(value).padStart(2,'0');
  return '新会话 '+pad(now.getHours())+':'+pad(now.getMinutes())+':'+pad(now.getSeconds())+(untitledSequence>1?' #'+untitledSequence:'');
}
const workbench=createWorkbenchView({client:workbenchClient,live:()=>state.authenticated&&state.workbench,
  beforeSelect:checkWorkspaceSwitch,onSelect:switchWorkspace,onError:error=>{if(error.status===401)onError(error);},
  defaultTitle:defaultSessionTitle,onListChange:()=>syncWorkbenchChrome(),onSessionsChange:(workspaceId,sessions)=>{
    if(state.authenticated&&state.workspaceId===workspaceId){state.sessions=sessions;historyGrants.render();}
  },
  onSessionArchive:()=>actions.lifecycle('archive'),
  onSessionStop:()=>actions.stop('immediate'),
  isSessionRunning:(wid,sid)=>state.workspaceId===wid&&state.session?.id===sid&&!!state.data?.active_run_id}).bind();
let rendering=false;
function renderTimelineAdjuncts({following}){actions.reconcileLocalInput();feedback.render();questions({autoScroll:following});}
function render(){if(rendering)return;rendering=true;try{settings.workspaceLifecycle.sync();if(state.workbench)workbench.noteCurrentLifecycle(state.workspaceLifecycle?.lifecycle);$('workbench-management').hidden=state.workbench||$('workspace-lifecycle').hidden;imageUploads.sync();documentUploads.sync();sessionDocuments.sync();permission.sync();workspace.render({beforeTail:renderTimelineAdjuncts});syncSessionManagement();auditExport.render();thinking.sync();renderImageUploads();renderDocumentUploads();renderUploadSubmission();sessionDocuments.render(document,$('session-documents'),$('transcript-list'));composerAttachments.sync(state.session?.id,state.imageDrafts.get(state.session?.id));imageViews.sync();artifactViews.sync();sessionList.render();sessionHistory.render();historyGrants.render();rootGrants.render();sshGrants.render();syncSessionAuthorization();kbModelGrants.render();jobs.render();automations.render();goal.render();plan.sync();blackboard.sync();usage.render();syncComposerModelBar();settings.sync();syncTeam();syncInspectorHint();if(inspectorSpace.current()==='files')$('inspector-more').hidden=true;workspaceFiles.syncCapabilities();reviews();navigation.sync();syncWorkbenchChrome();}finally{rendering=false;}}
function clearTransientChatError(){
  const node=$('chat-status');
  if(!node||!node.textContent)return;
  if(node.dataset?.transient==='true'||isTransientBannerText(node.textContent)){
    node.title='';status('chat-status','');
  }
}
function onError(error,target='chat-status',{login=false,observation=false}={}){
  if(error?.code==='aborted')return;
  const node=$(target);
  if(node)node.title=errorDiagnostic(error);
  if(error?.status===401){
    // A first load without a cookie is "not signed in", not an expired login;
    // only a session that existed before this failure gets the expired copy.
    const wasAuthenticated=state.authenticated;
    window.__paAuthBoot?.clear();
    if(wasAuthenticated)logoutLocal();
    const text=loginFailureText(error,{login,authenticated:wasAuthenticated});
    if(text)status(target,text,'is-error');
    return;
  }
  if(observation&&target==='chat-status'&&isTransientError(error)){
    const text=error?.status===503?'工作台暂繁忙（HTTP 503），将在下次同步自动恢复。':humanizeError(error);
    status(target,text,'is-error');
    if(node?.dataset)node.dataset.transient='true';
    return;
  }
  const detail=humanizeError(error);
  // The RPC client already distinguishes a failed read retry from an uncertain write.
  status(target,error?.status===503?detail:detail+'；没有自动重试。','is-error');
}
// The main empty state derives from the workbench registry, not just bootstrap.
function syncWorkbenchChrome(){
  if(!state.workbench)return;
  const chrome=workbench.chrome?.();
  if(!chrome)return;
  // A selected session owns #chat-meta and the transcript through the
  // conversation view; the workbench empty state must not linger above it.
  if(state.session){
    const selectedMain=$('workbench-main-empty');
    if(selectedMain)selectedMain.hidden=true;
    return;
  }
  const main=$('workbench-main-empty'),meta=$('chat-meta');
  let text,empty;
  if(!chrome.total){
    text='还没有工作区。点击左栏“工作区”旁的加号选择宿主机目录；不会自动以启动目录创建。';
    empty=text;
  }else if(!chrome.current){
    const names=chrome.names.slice(0,2).join('、');
    text='已登记 '+chrome.total+' 个工作区'+(names?'：'+names:'')+'。点工作区旁的 ＋ 打开或新建会话。';
    empty='从左栏工作区旁的 ＋ 打开或新建会话。';
  }else{
    const stateText=chrome.current.archived?'已归档':'活动';
    text='当前工作区：'+chrome.current.name+'（'+stateText+'）。从左栏打开会话，或点工作区旁的 ＋ 新建会话。';
    empty=text;
  }
  if(meta)meta.textContent=text;
  if(main){
    main.hidden=false;
    const paragraph=main.querySelector?.('p');
    if(paragraph)paragraph.textContent=empty;
  }
}
const imageViews=createImageViews(state,{rpc});
const imageUploads=createImageUploads(state,{rpc,onChange:render,onError:message=>status('image-upload-status',message,'is-error')});
const documentUploads=createDocumentUploads(state,{rpc,onChange:render,onError:message=>status('document-upload-status',message,'is-error')});
function renderImageUploads(){
  const supported=imageUploadSupported(state),pending=state.pendingSubmissions.get(state.session?.id)?.hasUploads;
  const input=$('composer-image-files');
  $('composer-image-upload').hidden=!supported;
  input.disabled=!canUploadImages(state)||state.busy.has('action')||!!pending;
  $('composer-image-upload-note').textContent=state.data?.configuration?.capabilities?.vision===true
    ?'选择 PNG 或 JPEG 原图。路径和上传图片合计最多 4 张，每张最多 1 MiB。'
    :'当前模型未启用视觉，无法上传图片。';
  $('composer-image-upload-list').replaceChildren(...imageUploads.rows(document));
  const recovery=imageUploads.recoveryInfo();
  $('composer-upload-recovery').hidden=!recovery;
  $('composer-upload-list-btn').disabled=!activeSession(state)||!!recovery?.busy;
  $('composer-upload-list-btn').textContent=recovery?'刷新未提交图片':'查看未提交图片';
  $('composer-upload-recovery-status').textContent=recovery?.message??'';
  $('composer-upload-recovery-list').replaceChildren(...imageUploads.recoveryRows(document,
    ()=>imageSources($('composer-images').value).length));
}

function renderDocumentUploads(){
  const supported=documentUploadSupported(state),pending=state.pendingSubmissions.get(state.session?.id)?.hasUploads;
  $('composer-document-options').hidden=!supported;
  $('composer-document-files').disabled=!canUploadDocuments(state)||state.busy.has('action')||!!pending;
  $('composer-document-upload-note').textContent=supported
    ?'选择 DOCX、XLSX、PPTX 或 PDF 原件，最多 2 份，每份不超过 '+state.info.document_upload_limits.max_document_bytes+' 字节。':'';
  $('composer-document-upload-list').replaceChildren(...documentUploads.rows(document));
  const recovery=documentUploads.recoveryInfo();
  $('composer-document-recovery').hidden=!recovery;
  $('composer-document-recovery-list-btn').disabled=!activeSession(state)||!!recovery?.busy;
  $('composer-document-recovery-list-btn').textContent=recovery?'刷新未提交文档':'查看未提交文档';
  $('composer-document-recovery-status').textContent=recovery?.message??'';
  $('composer-document-recovery-list').replaceChildren(...documentUploads.recoveryRows(document));
}

function renderUploadSubmission(){
  const pending=state.pendingSubmissions.get(state.session?.id)?.hasUploads;
  $('composer-upload-pending').hidden=!pending;
  $('composer-upload-retry').disabled=!state.capabilities.has('session.submit')||state.busy.has('action')
    ||!eligibility(state).retrySubmission;
  if(pending||imageUploads.hasIncomplete()||documentUploads.hasIncomplete())$('send-btn').disabled=true;
}
const artifactViews=createArtifactViews(state,{rpc});
const sessionDocuments=createSessionDocuments(state,{rpc,documentNodes:artifactViews.documentNodes,onChange:render,onClose:()=>composerAttachments.close(true)});
const workspace=createWorkspaceView(state,choose,imageViews,artifactViews,{loadOlder:()=>events.loadOlder(),showLatest:()=>events.showLatest(),retryHistory:()=>events.retryHistory(),
  titleRpc:rpc,refreshTitle:()=>{events.schedule();void loadSessions();},onTitleError:onError,previewRpc:rpc,onPreviewUnauthorized:onError});
const sessionList=createSessionList(state,{rpc,onError,onChange:query=>{workspace.search(query);workspace.sessions();},onLoaded:restoreRememberedSession});
const sessionHistory=createSessionHistory(state,{rpc,onError});
const historyGrants=createHistoryGrants(state,{rpc,onError});
const rootGrants=createRootGrants(state,{rpc,onError});
const sshGrants=createSshGrants(state,{rpc,onError});
const kbModelGrants=createKbModelGrants(state,{rpc,onError});
const usage=createUsageView(state);
const navigation=createSessionNavigation();
const sidebar=createSessionSidebar();
const settings=createSettingsView(state,{rpc,refreshCatalog:()=>{workspace.catalog();events.schedule();},onChange:render,onError,canProbeProvider:()=>state.capabilities.has('provider.test'),probeProvider:binding=>rpc.call('provider.test',binding),
  listWorkbenchArchives:async ()=>(await workbenchClient.list()).filter(isArchivedWorkspace).map(row=>({...row,manageable:true})),
  openArchiveManagement:async row=>{
    if(state.workbench){
      if(workbenchHydrating)throw Error('工作区仍在加载，请稍后再试。');
      let failure;
      if(!await workbench.manage(row.id,error=>{failure=error;}))throw failure??Error('工作区正在切换，请稍后再试。');
    }else{
      const panel=$('workbench-management');
      settings.close();panel.open=true;panel.querySelector('summary')?.focus();
      void settings.workspaceLifecycle.refresh({list:true});
    }
  }});
let team,teamImportStarted=false;
const blackboard=createBlackboardView(state,{rpc,onUnauthorized:onError});
const plan=createTaskPlanView(state,{rpc,onUnauthorized:onError});
const jobs=createJobsView(state,{rpc,onChange:render,onError});
const automations=createAutomationsView(state,{rpc,onError});
const goal=createGoalView(state,{rpc,onError,onWrite:()=>events.schedule()});
const events=createEvents({state,rpc,onChange:render,onPreviewChange:workspace.renderPreviewFrame,onError:error=>onError(error,'chat-status',{observation:true}),onHealthy:clearTransientChatError,onConnection:value=>{state.sshConnectionReady=value.startsWith('已连接');$('connection-status').textContent=value;
    // Recovery clears a stale transient banner; explicit action errors stay visible.
    if(state.sshConnectionReady)clearTransientChatError();
    sshGrants.render();syncSessionAuthorization();},onConnectionReady:()=>{team?.reconnectObservation();void settings.workspaceLifecycle.refresh({quiet:true});void refreshConnectionLists();},onTeamActivity:payload=>team?.noteActivity(payload),onWorkspaceChanged:payload=>settings.workspaceLifecycle.note(payload),onHistoryState:payload=>sessionHistory.noteState(payload),onRunActivity:()=>workbench.refreshActivity(state.workspaceId),onDocumentGrantChanged:(payload,options)=>sessionDocuments.noteChanged(payload,options),onTitleChange:()=>void loadSessions(),reconcileHistory:()=>sessionHistory.reconcile(),reconcileWorkspace:()=>settings.workspaceLifecycle.refresh({quiet:true}),onGrantRevoked:payload=>{settings.onGrantRevoked(payload);historyGrants.noteRevoked(payload);rootGrants.noteRevoked(payload);sshGrants.noteRevoked(payload);kbModelGrants.noteRevoked(payload);},reconcileGrants:async()=>{await settings.reconcileGrants();await historyGrants.refresh();await rootGrants.refresh();await sshGrants.refresh({automatic:true});await kbModelGrants.refresh({automatic:true});},onJob:payload=>jobs.note(payload),reconcileJobs:()=>jobs.reconcile(),onBlackboardChanged:blackboard.invalidate,reconcilePlan:plan.reconcile});
const actions=createActions({state,rpc,render,refresh:events.schedule,loadSessions,onError,imageUploads,documentUploads,feedback});
const thinking=createThinkingControls(state,{rpc,render,onError,refresh:events.schedule});
const permission=createPermissionControls(state,{rpc,render,onError,refresh:events.schedule});
const questions=createQuestionsView(state,actions);
const reviews=createReviewsView(state,{
  ...actions,
  inspectApproval:(id,{signal,evaluation=false}={})=>rpc.call('approval.inspect',{
    session_id:state.session.id,[evaluation?'evaluation_id':'approval_id']:id},undefined,signal),
  loadApprovalHistory:(before,{signal}={})=>rpc.call('approval.window',{session_id:state.session.id,history:true,...before?{before}:{}},undefined,signal),
  onApprovalReadError:onError,
});
const exports=createExports({state,rpc,render,onError});
const auditExport=createAuditExport({state,rpc,button:$('audit-export-btn'),status:$('audit-export-status')}).bind();
function replaceHash(hash){
  if(location.hash!==hash)history.replaceState(null,'',location.pathname+location.search+hash);
}
function parentHash(session) {
  return state.workbench ? workspaceHash(state.workspaceId, session?.id) : sessionHash(session?.id);
}
function setObservationPage(session, workspace, member, before) {
  if (!state.authenticated || state.session?.id !== session || state.workspaceId !== workspace) return;
  replaceHash(memberPageHash(parentHash(state.session), member, before));
}
function rememberSession(session){
  if(state.workbench)workbench.setSession(session?.id??null);
  const parent = parentHash(session);
  if (memberPageFromHash(location.hash)?.parent !== parent) replaceHash(parent);
}
function linkedSessionId(){
  if(!state.workbench)return sessionIdFromHash(location.hash);
  const link=parseWorkspaceHash(location.hash);
  return link?.workspace===state.workspaceId?link.session:null;
}
function checkWorkspaceSwitch(){
  if(state.promptDirty||settings.hasDirty())throw new Error('请先保存或放弃当前提示词或设置草稿，再切换工作区。');
  if(state.busy.has('create')||state.busy.has('action')||hasUnconfirmedUploadSubmit(state)||imageUploads.hasDraft()||documentUploads.hasDraft())throw new Error('请先确认发送结果，或处理当前未提交附件，再切换工作区。草稿仍在当前工作区。');
}
function saveWorkspaceDrafts(){
  if(!state.workbench||!state.workspaceId)return;
  if(state.session){state.drafts.set(state.session.id,$('composer-input').value);state.imageDrafts.set(state.session.id,$('composer-images').value);}
  tabDrafts.save(state.workspaceId,{session:state.session?.id,messages:state.drafts,images:state.imageDrafts,title:$('session-title').value,retries:state.pendingSubmissions});
}
let managementFocus=null;
function mountWorkspaceManagement(){
  const panel=$('workbench-management'),dialog=$('workbench-management-dialog');
  // WDA-005: contain Tab/Shift+Tab inside the modal and restore the manage
  // button (or the workbench menu on a reloaded deep link) when it closes.
  managementFocus=bindDialogFocusTrap(dialog,{restoreFocus:true,fallbackFocus:'app-menu-btn'});
  if(dialog.open)dialog.close();
  panel.open=false;
  $('workspace-lifecycle-directory').hidden=state.workbench;
  (state.workbench?dialog:panel).append($('workspace-lifecycle'));
}
function showWorkspaceManagement(trigger=null){
  const dialog=$('workbench-management-dialog');if(dialog.open||$('workspace-lifecycle').hidden)return;
  // The branch manage button is disabled while the workspace opens, which
  // blurs it; the caller still knows the control that started the action.
  managementFocus?.captureTrigger?.(trigger);
  dialog.showModal();
  void settings.workspaceLifecycle.refresh();
}
function switchWorkspace(row,session,{manage=false,record=null,trigger=null}={}){
  checkWorkspaceSwitch();
  if(row.id===state.workspaceId){
    if(manage){
      if($('workspace-lifecycle').hidden)throw Error('当前工作区未提供生命周期管理。');
      if(settings.isOpen())settings.close();
      showWorkspaceManagement(trigger);
    }
    else if(record){
      if(record.id===state.session?.id)rememberSession(state.session);
      else choose(record);
    }
    return;
  }
  if(goal.hasDraft()&&!window.confirm('当前目标尚未保存。切换工作区并放弃这份目标草稿？'))throw new Error('已取消切换工作区，目标草稿仍在。');
  if(workspaceFiles.hasDirty()&&!window.confirm('当前工作区文件有未保存修改。切换工作区并放弃修改？'))throw new Error('已取消切换工作区，文件草稿仍在。');
  try{saveWorkspaceDrafts();}catch{throw new Error('浏览器无法保存当前标签页的草稿；保留原工作区，请先保存草稿或清理浏览器储存空间。');}
  // Tree branches may read their own lists; chat stores and its event stream
  // belong to one document and one selected worker for their full lifetime.
  const parent=workspaceHash(row.id,session);
  const hash=memberPageFromHash(location.hash)?.parent===parent?location.hash:parent;
  if(location.hash!==hash)history.pushState(manage?{manageWorkspace:row.id}:null,'',location.pathname+location.search+hash);
  else if(manage)history.replaceState({manageWorkspace:row.id},'');
  location.reload();
}
function choose(session){
  if(goal.hasDraft()&&!window.confirm('当前目标尚未保存。切换会话并放弃这份目标草稿？'))return false;
  if(state.promptDirty&&!window.confirm('当前系统提示尚未保存。切换会话并放弃这份提示草稿？'))return false;
  navigation.close();
  if(state.session){state.drafts.set(state.session.id,$('composer-input').value);state.imageDrafts.set(state.session.id,$('composer-images').value);}
  selectSession(state,session);rememberSession(session);render();$('composer-input').value=state.drafts.get(session.id)??'';$('composer-images').value=state.imageDrafts.get(session.id)??'';
  sidebar.afterSelection();
  events.reconcile();
  return true;
}
async function loadSessions(){
  if(state.workbench)workbench.refreshCurrent();
  else await sessionList.load();
}
async function refreshConnectionLists(){
  if(state.workbench){
    // Directory pages are scoped by workspace, not by the notification socket.
    // Reconcile missed row/title changes on a genuine reconnect, not at startup.
    if(workbenchSocketSeen){workbench.refreshCurrent();void loadCatalog();}
    workbenchSocketSeen=true;
    await openLinkedSession();
    return;
  }
  // A connection change invalidates an in-flight legacy list.
  const connection=state.connectionEpoch;
  await loadSessions();
  if(state.authenticated&&connection===state.connectionEpoch){await openLinkedSession();await loadCatalog();}
}
let linkedRequest=0;
async function openLinkedSession(isCurrent=()=>true) {
  const request=++linkedRequest,id=linkedSessionId(),connection=state.connectionEpoch;
  if(!state.authenticated||!id||state.session?.id===id)return;
  const ctx=context(state);
  const stillWanted=()=>request===linkedRequest&&connection===state.connectionEpoch&&current(state,ctx)&&isCurrent()&&linkedSessionId()===id;
  const open=session=>{if(stillWanted()&&!choose(session))rememberSession(state.session);};
  const listed=state.workbench?null:sessionFromHash(sessionHash(id),state.sessions);
  if(listed){open(listed);return;}
  if(!state.capabilities.has('session.get'))return;
  try {
    const session=await rpc.call('session.get',{session_id:id});
    if(state.capabilities.has('session.get')&&session?.id===id)open(session);
  } catch(error) {
    if(stillWanted()){
      if(state.session||state.workspaceId)rememberSession(state.session);
      onError({status:error?.status,message:'无法打开会话链接：'+humanizeError(error)},'chat-status');
    }
  }
}
async function restoreRememberedSession({more,query}) {
  if(state.workbench||state.session||more||query.trim())return;
  const connection=state.connectionEpoch,request=state.listRequest;
  await openLinkedSession(()=>connection===state.connectionEpoch&&request===state.listRequest);
}
window.addEventListener('hashchange',()=>{
  if(!state.authenticated)return;
  team?.closeObservation({restore:false,updateLink:false});
  if(memberPageFromHash(location.hash)?.parent===parentHash(state.session))syncTeam();
  if(!state.workbench){void openLinkedSession();return;}
  const hash=location.hash,link=workbench.resolveLink(hash);
  if(workbenchHydrating){location.reload();return;}
  if(!link){rememberSession(state.session);workbench.message(MISSING_WORKSPACE_ID,true);return;}
  if(link.workspace===state.workspaceId&&parseWorkspaceHash(hash)){void openLinkedSession();return;}
  void workbench.switchTo(link.workspace,link.session,()=>{if(location.hash===hash)rememberSession(state.session);},()=>location.hash===hash);
});
let catalogRequest=0;
async function loadCatalog(){
  if(!state.capabilities.has('provider.catalog'))return;
  const ctx=context(state),info=state.info,workspaceId=state.workspaceId,request=++catalogRequest;
  const valid=()=>state.workbench
    ?state.authenticated&&state.info===info&&state.workspaceId===workspaceId&&request===catalogRequest
    :current(state,ctx);
  try{const catalog=await rpc.call('provider.catalog',{});if(!valid())return;state.catalog=catalog;workspace.catalog();render();}
  catch(e){if(valid())onError(e,'model-status');}
}
function showAuthenticated(){
  state.authenticated=true;
  window.__paAuthBoot?.mark();window.__paAuthBoot?.done();
  $('login-view').hidden=true;$('app-view').hidden=false;$('token-input').value='';
}
let hostInfoRequest=0;
async function fetchHostCapabilities(){
  try{
    const info=await rpc.host('workbench.info',{});
    const capabilities=info?.capabilities;
    return Array.isArray(capabilities)&&capabilities.every(method=>typeof method==='string')
      ?new Set(capabilities):null;
  }catch(error){
    if(error?.status===401)throw error;
    return null;
  }
}
async function loadHostInfo(){
  if(!state.authenticated||!state.workbench)return;
  const request=++hostInfoRequest;
  // Host advertisements belong to the login, not the selected session.
  const isCurrent=()=>state.authenticated&&state.workbench&&request===hostInfoRequest;
  try{
    const capabilities=await fetchHostCapabilities();
    // A failed read is not a new advertisement (even an empty array is).
    if(!isCurrent()||capabilities===null)return;
    state.hostCapabilities=capabilities;
    render();
  }catch(error){
    if(isCurrent()&&error?.status===401)onError(error);
  }
}
async function authenticated(info,record=null){
  showAuthenticated();selectSession(state,null);state.info=info;state.capabilities=new Set(info.capabilities??[]);
  state.workspaceLifecycleLoading=state.capabilities.has('workspace.get')&&!state.workspaceLifecycle;
  workbenchSocketSeen=false;render();events.start();
  if(state.workbench){
    // The explicitly selected record has already been verified against this worker.
    // Do not delay its first transcript/state on workspace reads or a hidden list.
    if(record)choose(record);else void events.reconcile();
    void loadCatalog();
    return;
  }
  await settings.workspaceLifecycle.refresh({quiet:true});await loadSessions();await loadCatalog();
}
async function bootstrap(){
  try{
  const version=await rpc.version();
  state.workbench=version?.workbench===true;state.workspaceId=null;state.workbenchArchived=false;
  mountWorkspaceManagement();
  if(!state.workbench){const info=await rpc.call('system.info');workbench.showLegacy();await authenticated(info);return;}
  const [registered,hostCapabilities]=await Promise.all([
    workbenchClient.list(),
    fetchHostCapabilities(),
  ]);
  state.hostCapabilities=hostCapabilities??new Set();
  showAuthenticated();workbenchHydrating=true;
  try{
    const rawHash=location.hash,ctx=context(state);
    const wanted=()=>current(state,ctx)&&location.hash===rawHash;
    workbench.initialize(registered,null);render();
    const link=workbench.resolveLink(rawHash);
    $('chat-title').textContent='选择或新建会话';
    syncWorkbenchChrome();
    $('connection-status').textContent='已登录工作台';
    if(!link){
      if(rawHash)workbench.message(MISSING_WORKSPACE_ID,true);
      return;
    }
    try{
      const row=await workbench.open(link.workspace);
      if(!wanted())return;
      const draft=tabDrafts.get(row.id),requestedSession=link.session??draft.session;
      let draftError;
      const [info,record]=await Promise.all([
        rpc.callAt(row.id,'system.info'),
        requestedSession?workbenchClient.verifySession(row,requestedSession).catch(error=>{
          if(link.session||error?.status===401)throw error;
          draftError=error;return null;
        }):null,
      ]);
      if(!wanted())return;
      state.workspaceId=row.id;state.workbenchArchived=row.archived===true||row.status==='archived';state.drafts=draft.messages;state.imageDrafts=draft.images;state.pendingSubmissions=draft.retries;
      $('session-title').value=draft.title;
      workbench.setCurrent(row);
      const openManagement=history.state?.manageWorkspace===row.id;
      if(requestedSession) {
        const parent = workspaceHash(row.id,record?.id), page = memberPageFromHash(rawHash);
        replaceHash(memberPageHash(parent, record && page?.member, page?.before));
      }
      if(openManagement)history.replaceState(null,'');
      await authenticated(info,record);
      if(draftError)onError({status:draftError.status,message:'无法打开会话链接：'+humanizeError(draftError)},'chat-status');
      if(openManagement&&state.authenticated&&state.workspaceId===row.id)showWorkspaceManagement();
    }catch(error){
      if(wanted()){workbench.message(WORKSPACE_OPEN_FAILED+humanizeError(error),true);if(error.status===401)onError(error);}
    }
  }finally{workbenchHydrating=false;}
  }finally{window.__paAuthBoot?.done();}
}
function logoutLocal(){
  hostInfoRequest++;
  window.__paAuthBoot?.clear();state.workspaceLifecycleLoading=false;
  $('workbench-management-dialog').close();events.stop();state.authenticated=false;state.approvalChecks=new Map();workbench.reset();tabDrafts.clear();settings.clear();team?.clear();workspace.clearTranscript();imageUploads.clear();documentUploads.clear();sessionDocuments.clear();imageViews.clear();artifactViews.clear();selectSession(state,null);rememberSession(null);state.capabilities.clear();state.hostCapabilities.clear();state.info=null;state.catalog=null;state.sessions=[];state.workspaceId=null;syncSessionManagement();auditExport.render();state.drafts.clear();state.imageDrafts.clear();state.pendingSubmissions.clear();state.interruptedPreviews=[];$('composer-images').value='';$('composer-image-files').value='';$('composer-document-files').value='';
  permission.sync();goal.render();plan.sync();blackboard.sync();sessionHistory.render();historyGrants.render();rootGrants.render();sshGrants.render();syncSessionAuthorization();syncInspectorHint();kbModelGrants.render();workspaceFiles.reset();inspectorSpace.reset();
  $('app-view').hidden=true;$('login-view').hidden=false;$('token-input').value='';$('composer-input').value='';$('prompt-override').value='';
  $('session-search').value='';workspace.search('');navigation.close();sidebar.reset();
  sessionList.clear();
  $('session-list').replaceChildren();$('transcript-list').replaceChildren();$('questions-list').replaceChildren();$('pending-approval-list').replaceChildren();$('pending-approval-dock').hidden=true;$('approvals-status').textContent='';$('approvals-list').replaceChildren();$('tool-outcome-notice').hidden=true;$('tool-outcome-message').textContent='';$('replay-result').replaceChildren();$('model-probe-result').textContent='';$('token-input').focus();
}
$('login-form').addEventListener('submit',async event=>{
  event.preventDefault();if($('login-btn').disabled)return;let token=$('token-input').value;$('token-input').value='';
  $('login-btn').disabled=true;status('login-message','正在安全登录…');
  try{const result=await rpc.login(token);token='';if(result?.ok===false)throw new Error('登录失败');await bootstrap();status('login-message','');}
  catch(e){token='';onError(e,'login-message',{login:true});}finally{$('login-btn').disabled=false;}
});
async function logout(){if(!confirmLogout(state,state.promptDirty||settings.hasDirty(),message=>window.confirm(message)))return;if(goal.hasDraft()&&!window.confirm('当前目标尚未保存。退出并放弃这份目标草稿？'))return;if(workspaceFiles.hasDirty()&&!window.confirm('当前工作区文件有未保存修改。退出并放弃修改？'))return;appMenu.close();logoutLocal();$('login-btn').disabled=true;try{await rpc.logout();status('login-message','已退出');}catch(e){onError(e,'login-message');}finally{$('login-btn').disabled=false;}}
$('create-session-form').onsubmit=async event=>{
  event.preventDefault();if(!state.authenticated||$('create-session-btn').disabled)return;
  const title=$('session-title').value.trim();
  const ctx=context(state);state.busy.add('create');$('create-session-btn').disabled=true;status('sessions-status','正在创建…');
  try{const requested=title||defaultSessionTitle();const params={operation_id:operationId(),...(requested?{title:requested}:{})};if($('create-selection').value)params.selection=JSON.parse($('create-selection').value);
    const result=await rpc.call('session.create',params);if(!current(state,ctx))return;$('session-title').value='';state.filter='active';$('session-lifecycle-filter').value='active';await loadSessions();if(current(state,ctx))choose(result);
  }catch(e){if(current(state,ctx))onError(e,'sessions-status');}finally{if(current(state,ctx)){state.busy.delete('create');render();}}
};
$('session-lifecycle-filter').onchange=()=>{state.filter=$('session-lifecycle-filter').value;loadSessions();};
$('session-search').oninput=()=>sessionList.search($('session-search').value);
$('sessions-more').onclick=()=>void sessionList.load(true);
$('refresh-sessions-btn').onclick=loadSessions;
let inspectorTrigger=$('inspector-toggle');
function closeInspector(){
  toggleInspector(false);syncTeam();
  if(!inspectorTrigger.hidden)inspectorTrigger.focus();
}
const workspaceFiles=createWorkspaceFilesView(state,{rpc,onUnauthorized:e=>onError(e,'chat-status')});
const inspectorSpace=createInspectorSpaceController({
  sessionBtn:$('inspector-space-session'),
  filesBtn:$('inspector-space-files'),
  sessionSpace:$('inspector-session-space'),
  filesSpace:$('inspector-files-space'),
  moreBtn:$('inspector-more'),
  onChange:space=>{
    if(space==='files')workspaceFiles.ensureLoaded();
    else inspectorTabs.sync();
    syncTeam();
  },
});
$('inspector-toggle').onclick=()=>{
  if(!$('inspector').hidden){closeInspector();return;}
  inspectorTrigger=$('inspector-toggle');toggleInspector(true);
  if(inspectorSpace.current()==='files')workspaceFiles.ensureLoaded();
  syncTeam();
};
$('inspector-close').onclick=closeInspector;
const inspectorTabs=createPanelTabs($('inspector-nav'), [
  {id:'task-panel',label:'任务'},
  {id:'goal-panel',label:'目标'},
  {id:'blackboard-panel',label:'大黑板'},
  {id:'session-team-panel',label:'团队'},
  {id:'usage-panel',label:'用量'},
  {id:'activity-details',ids:['activity-details','approvals-panel'],label:'运行',extra:true},
  {id:'authorization-panel',label:'授权',extra:true},
  {id:'history-panel',label:'搜索',extra:true},
  {id:'automations-panel',label:'自动化',extra:true},
  {id:'management-panel',ids:['management-panel','export-panel','model-panel'],label:'会话',extra:true},
], {more:$('inspector-more'),fallback:$('inspector-close'),minPrimary:2});
function syncInspectorHint(){
  const hint=$('inspector-session-hint');
  if(hint)hint.hidden=!!state.session;
}
syncInspectorHint();
function syncTeam(){
  const panel=$('session-team-panel'),available=teamSupported(state)&&!!state.session?.id;
  if(panel.hidden===available)panel.hidden=!available;
  const link=memberPageFromHash(location.hash);
  const requested=link && link.parent===parentHash(state.session) && !$('team-member-observer').open;
  if(requested && (!available || !state.capabilities.has('team.member.observe'))) {
    replaceHash(link.parent);status('chat-status','此会话未提供成员观测。','is-error');
  } else if(requested) {
    toggleInspector(true);inspectorSpace.select('session');inspectorTabs.select('session-team-panel');
  }
  const active=available&&panel.open&&!$('inspector').hidden&&inspectorSpace.current()==='session'&&!settings.isOpen();
  if(team){
    team.syncSession(active);
    if(requested && active && team.isLoaded() && !team.openObservation(link.member,link.before)) {
      replaceHash(link.parent);status('settings-team-status','该成员不属于当前可观测的团队。','is-error');
    }
    return;
  }
  if(!active||teamImportStarted)return;
  teamImportStarted=true;
  status('settings-team-status','正在加载团队面板…');
  void import('./views/team.mjs').then(({createTeamView})=>{
    team=createTeamView(state,{rpc,onUnauthorized:onError,onObservationPage:setObservationPage,onMembersLoaded:syncTeam});
    status('settings-team-status','');
    // Import may finish after the drawer closes or the session changes.
    syncTeam();
  }).catch(()=>status('settings-team-status','团队面板加载失败，请刷新页面后重试。','is-error'));
}
$('session-team-panel').addEventListener('toggle',syncTeam);
$('settings-dialog').addEventListener('close',syncTeam);
$('settings-dialog').addEventListener('toggle',syncTeam);
let sessionAuthorizationEpoch;
function syncSessionAuthorization(){
  const panel=$('authorization-panel');
  if(sessionAuthorizationEpoch!==state.epoch){
    sessionAuthorizationEpoch=state.epoch;
    for(const details of panel.querySelectorAll('details[open]'))details.open=false;
  }
  const available=['root-grants','ssh-grants','history-grants'].some(id=>!$(id).hidden);
  if(panel.hidden===available)panel.hidden=!available;
}
function syncSessionManagement(){
  const input=$('manage-session-id'),id=state.authenticated?(state.session?.id??''):'';
  if(input.value!==id){input.value=id;status('copy-session-id-status','');}
  $('copy-session-id').disabled=!id;
  const hidden=!id||!state.capabilities.has('session.disk_usage');
  if(diskUsageEpoch!==state.epoch||diskUsagePanel.hidden!==hidden){
    diskUsageEpoch=state.epoch;
    diskUsageRequest=null;
    diskUsagePanel.open=false;
    diskUsagePanel.hidden=hidden;
    diskUsageRefresh.disabled=false;
    status('session-disk-status','');
  }
}

function diskMiB(bytes){
  if(bytes===0)return '0 MiB';
  if(bytes<1048576)return '不足 1 MiB';
  return Math.round(bytes/1048576).toLocaleString('zh-CN')+' MiB';
}

async function readSessionDiskUsage(){
  if(diskUsagePanel.hidden||!diskUsagePanel.open||diskUsageRequest)return;
  const ctx=context(state);
  diskUsageRequest=ctx;
  diskUsageRefresh.disabled=true;
  status('session-disk-status','正在统计…');
  try{
    const usage=await rpc.call('session.disk_usage',{session_id:ctx.session_id});
    if(diskUsageRequest!==ctx||!current(state,ctx))return;
    const partial=usage.runtime_assets_complete===false;
    const hasRuntime=Object.hasOwn(usage,'runtime_asset_bytes');
    let text=(partial?'估算下限 ':hasRuntime?'估算合计 ':'日志与附件小计 ')+diskMiB(usage.estimated_bytes)
      +' · 日志 '+diskMiB(usage.journal_bytes)
      +' · 附件与工具成果 '+diskMiB(usage.referenced_asset_bytes)+'（'+usage.referenced_asset_count+' 个文件）';
    if(hasRuntime)text+=' · 模型与运行资产 '+diskMiB(usage.runtime_asset_bytes)+'（'+usage.runtime_asset_count+' 个文件）';
    if(usage.referenced_assets_complete===false)text+='。本次只统计了部分附件，运行资产尚未统计。';
    else if(partial)text+='。本次已扫描 '+diskMiB(usage.scanned_journal_bytes)+' / '+diskMiB(usage.journal_bytes)+' 日志，仍有运行资产未统计。';
    status('session-disk-status',text);
  }catch(error){
    if(diskUsageRequest===ctx&&current(state,ctx))onError(error,'session-disk-status');
  }finally{
    if(diskUsageRequest===ctx){diskUsageRequest=null;diskUsageRefresh.disabled=false;}
  }
}

diskUsagePanel.ontoggle=readSessionDiskUsage;
diskUsageRefresh.onclick=readSessionDiskUsage;
$('copy-session-id').onclick=async()=>{
  const input=$('manage-session-id'),id=input.value,ctx=context(state);
  if(!id||!current(state,ctx)||ctx.session_id!==id)return;
  try{
    await navigator.clipboard.writeText(id);
    if(current(state,ctx))status('copy-session-id-status','已复制会话 ID。','is-ok');
  }catch{
    if(!current(state,ctx))return;
    input.focus();input.select();
    status('copy-session-id-status','已选中会话 ID，请按 Ctrl+C（Mac：⌘C）复制。');
  }
};
$('handle-approval').onclick=()=>{$('pending-approval-dock').focus();};
$('workbench-management').ontoggle=event=>{if(!state.workbench&&event.currentTarget.open)void settings.workspaceLifecycle.refresh({list:true});};
$('workbench-management-close').onclick=()=>$('workbench-management-dialog').close();
$('settings-collapse-all').onclick=()=>settings.collapseAll();
document.addEventListener('keydown',event=>{
  if(event.defaultPrevented||event.key!=='Escape'||appMenu.isOpen()||settings.isOpen()||workbench.isOpen()||$('workbench-management-dialog').open||$('team-member-observer').open)return;
  const focused=document.activeElement;
  if(!$('inspector').hidden&&$('inspector').contains(focused)){event.preventDefault();closeInspector();return;}
  if((sidebar.isOpen()&&$('session-sidebar').contains(focused)&&navigation.escape())||sidebar.escape()){event.preventDefault();return;}
  if(!$('inspector').hidden){event.preventDefault();closeInspector();}
});
const composerAttachments=bindComposerAttachments($,{openDocuments:sessionDocuments.open});
$('composer-form').onsubmit=e=>{e.preventDefault();actions.send();};
$('composer-permission-mode').onchange=permission.change;
$('composer-input').oninput=()=>{if(state.session)state.drafts.set(state.session.id,$('composer-input').value);};
$('composer-images').oninput=()=>{const paths=$('composer-images').value;if(state.session)state.imageDrafts.set(state.session.id,paths);composerAttachments.summarize(paths);};
$('composer-image-files').onchange=event=>{
  const input=event.currentTarget,files=Array.from(input.files??[]);input.value='';
  try{
    status('image-upload-status','');
    void imageUploads.select(files,imageSources($('composer-images').value).length);
  }catch(error){status('image-upload-status',humanizeError(error),'is-error');}
};
$('composer-upload-retry').onclick=actions.retrySubmission;
$('composer-upload-list-btn').onclick=imageUploads.refreshRecovery;
$('composer-upload-recovery-close').onclick=imageUploads.closeRecovery;
$('composer-document-files').onchange=event=>{
  const input=event.currentTarget,files=Array.from(input.files??[]);input.value='';
  status('document-upload-status','');
  void documentUploads.select(files);
};
$('composer-document-recovery-list-btn').onclick=documentUploads.refreshRecovery;
$('composer-document-recovery-close').onclick=documentUploads.closeRecovery;

navigation.bind();sidebar.bind();
$('composer-input').onkeydown=e=>{if(e.key==='Enter'&&(e.ctrlKey||e.metaKey)){e.preventDefault();actions.send();}};
$('stop-boundary-btn').onclick=()=>actions.stop('boundary');$('stop-immediate-btn').onclick=()=>actions.stop('immediate');$('resume-btn').onclick=actions.resume;$('composer-resume-btn').onclick=actions.resume;
$('tool-outcome-acknowledge-btn').onclick=actions.acknowledgeUnknown;
$('archive-btn').onclick=()=>actions.lifecycle('archive');$('restore-btn').onclick=()=>actions.lifecycle('restore');
$('delete-btn').onclick=()=>{$('delete-confirm').hidden=false;$('delete-confirm-btn').focus();};
$('delete-cancel-btn').onclick=()=>{$('delete-confirm').hidden=true;$('delete-btn').focus();};$('delete-confirm-btn').onclick=()=>actions.lifecycle('delete');
$('model-provider').onchange=()=>{state.modelDirty=true;workspace.models();};$('model-select').onchange=()=>{state.modelDirty=true;};
$('model-refresh-catalog-btn').onclick=loadCatalog;$('model-save-btn').onclick=actions.model;$('model-probe-btn').onclick=actions.probe;
$('thinking-level').onchange=thinking.change;$('thinking-read-btn').onclick=thinking.read;$('thinking-save-btn').onclick=thinking.save;
function syncComposerModelBar(){
  const bar=$('composer-model-bar'),modelSel=$('composer-model-select'),thinkSel=$('composer-thinking-select');
  if(!bar||!modelSel||!thinkSel)return;
  const session=state.session,providers=Object.entries(state.catalog?.providers??{}).filter(([,p])=>p&&p.enabled!==false);
  const binding=state.data?.metadata?.selection??state.data?.configuration?.selection;
  const items=[];
  for(const [pid,p] of providers){
    for(const [mid,m] of Object.entries(p.models??{}).slice(0,300)){
      if(m?.enabled===false)continue;
      items.push({pid,mid,label:m?.label||mid,providerLabel:p.label||pid});
    }
  }
  const hasBinding=!!(binding?.provider_id&&binding?.model_id);
  const keyOf=(pid,mid)=>pid+'\0'+mid;
  const activeKey=hasBinding?keyOf(binding.provider_id,binding.model_id):'';
  const show=!!session&&(items.length>0||hasBinding);
  bar.hidden=!show;
  if(!show)return;
  const sig=JSON.stringify([providers.length>1,activeKey,items.map(i=>[i.pid,i.mid,i.label])]);
  if(modelSel.dataset.sig!==sig){
    modelSel.dataset.sig=sig;
    const nodes=[];
    if(!activeKey){
      const ph=document.createElement('option');ph.value='';ph.textContent='选择模型';nodes.push(ph);
    }else if(!items.some(i=>keyOf(i.pid,i.mid)===activeKey)){
      const cur=document.createElement('option');cur.value=activeKey;cur.textContent=binding.model_id;nodes.push(cur);
    }
    if(providers.length>1){
      const grouped=new Map();
      for(const it of items){
        if(!grouped.has(it.pid))grouped.set(it.pid,{label:it.providerLabel,list:[]});
        grouped.get(it.pid).list.push(it);
      }
      for(const group of grouped.values()){
        const og=document.createElement('optgroup');og.label=group.label;
        for(const it of group.list){
          const o=document.createElement('option');o.value=keyOf(it.pid,it.mid);o.textContent=it.label;og.append(o);
        }
        nodes.push(og);
      }
    }else{
      for(const it of items){
        const o=document.createElement('option');o.value=keyOf(it.pid,it.mid);o.textContent=it.label;nodes.push(o);
      }
    }
    modelSel.replaceChildren(...nodes);
  }
  if(modelSel.value!==activeKey)modelSel.value=activeKey;
  modelSel.disabled=!state.capabilities.has('session.model.select')||$('model-save-btn')?.disabled||state.busy.has('action');
  modelSel.title=hasBinding?binding.provider_id+' / '+binding.model_id:'切换当前会话模型';
  const srcThink=$('thinking-level');
  const opts=[...(srcThink?.options??[])];
  const thinkVisible=!!srcThink&&!srcThink.disabled&&opts.length>1;
  thinkSel.hidden=!thinkVisible;
  if(thinkVisible){
    const tSig=JSON.stringify(opts.map(o=>[o.value,o.textContent,o.disabled]));
    if(thinkSel.dataset.sig!==tSig){
      thinkSel.dataset.sig=tSig;
      thinkSel.replaceChildren(...opts.map(o=>{
        const c=document.createElement('option');c.value=o.value;c.textContent=o.textContent;c.disabled=o.disabled;return c;
      }));
    }
    if(thinkSel.value!==srcThink.value)thinkSel.value=srcThink.value;
    thinkSel.disabled=srcThink.disabled||state.busy.has('action');
  }
}
if($('composer-model-select'))$('composer-model-select').onchange=async()=>{
  const raw=$('composer-model-select').value;
  if(!raw||!raw.includes('\0'))return;
  const [pid,mid]=raw.split('\0');
  $('model-provider').value=pid;workspace.models();$('model-select').value=mid;state.modelDirty=true;
  await actions.model();
  if($('model-status')?.classList?.contains('is-error'))status('chat-status',$('model-status').textContent,'is-error');
  syncComposerModelBar();
};
if($('composer-thinking-select'))$('composer-thinking-select').onchange=async()=>{
  const src=$('thinking-level');if(!src)return;
  src.value=$('composer-thinking-select').value;
  thinking.change();
  await thinking.save();
  if($('thinking-status')?.classList?.contains('is-error'))status('chat-status',$('thinking-status').textContent,'is-error');
  syncComposerModelBar();
};
const appMenu=createAppMenu({onSettings:()=>settings.open(),onReconnect:()=>{
  if(workbenchHydrating)return;
  if(state.workbench){
    void loadHostInfo();
    if(!state.workspaceId){void workbench.refresh();return;}
  }
  settings.pluginStatusView?.clear?.();events.reconnect();
},onLogout:logout}).bind();
$('settings-close').onclick=()=>settings.close();$('settings-cancel').onclick=()=>settings.close();$('settings-discard').onclick=()=>settings.discardChanges();$('settings-add-provider').onclick=()=>settings.addProvider();$('settings-save').onclick=()=>settings.save();$('settings-reset').onclick=()=>settings.reset();$('settings-reload').onclick=()=>settings.load();$('settings-default-provider').onchange=()=>settings.defaultProviderChanged();$('settings-default-model').onchange=()=>settings.defaultModelChanged();
const settingsTabButtons=[...$('settings-tabs').querySelectorAll('.settings-tab')];
for(const button of settingsTabButtons)button.onclick=()=>settings.selectTab(button.id.slice('settings-tab-'.length));
const settingsOrientation = matchMedia('(max-width:700px)');
const syncSettingsOrientation = () => document.querySelector('.settings-tabs')?.setAttribute('aria-orientation', settingsOrientation.matches ? 'horizontal' : 'vertical');
settingsOrientation.addEventListener?.('change',syncSettingsOrientation);syncSettingsOrientation();
for(const button of settingsTabButtons)button.addEventListener('keydown',event=>{if(!['ArrowLeft','ArrowRight','ArrowUp','ArrowDown','Home','End'].includes(event.key))return;event.preventDefault();const tabs=settingsTabButtons.filter(tab=>!tab.hidden&&!tab.disabled);const index=tabs.indexOf(event.currentTarget);const next=tabs[event.key==='Home'?0:event.key==='End'?tabs.length-1:(index+(['ArrowRight','ArrowDown'].includes(event.key)?1:tabs.length-1))%tabs.length];next?.focus();next?.click();});
const markPromptDirty=()=>{state.promptDirty=true;$('prompt-dirty').textContent='有未保存修改 · 自动对账不会覆盖正文或模式草稿';};
$('prompt-override').oninput=markPromptDirty;$('prompt-mode').onchange=markPromptDirty;
$('prompt-save-btn').onclick=()=>actions.prompt(false);$('prompt-clear-btn').onclick=()=>actions.prompt(true);
$('jobs-refresh-btn').onclick=()=>void jobs.refresh();$('export-btn').onclick=exports.load;$('export-start-btn').onclick=exports.start;$('export-cancel-btn').onclick=exports.cancel;$('export-status-btn').onclick=exports.inspect;$('replay-btn').onclick=actions.replay;
window.addEventListener('pagehide',()=>{try{saveWorkspaceDrafts();}catch{/* shutdown; no safe retry */}events.stop();imageUploads.clear();documentUploads.clear();});
window.addEventListener('pageshow',event=>{if(event.persisted)location.reload();});
window.addEventListener('beforeunload',event=>{if(state.promptDirty||settings.hasDirty()||hasUnconfirmedUploadSubmit(state)||imageUploads.hasDraft()||documentUploads.hasDraft()){event.preventDefault();event.returnValue='';}});
// Cookie re-entry checks the workbench list or standalone system.info; it never
// probes a provider, creates a session, or submits inference.
$('login-btn').disabled=true;
bootstrap().catch(error=>{if(error.status===401){tabDrafts.clear();window.__paAuthBoot?.clear();}onError(error,'login-message');}).finally(()=>{window.__paAuthBoot?.done();$('login-btn').disabled=false;});
