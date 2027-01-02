import {notifyBrowserDependency} from './browser-dependency.mjs';
import {createPanelTabs} from './views/tabs.mjs';
import {createState,context,current,operationId,selectSession,activeSession,workspaceWritable,eligibility,hasUnconfirmedUploadSubmit,hasScopedCapability,memberPageHash,memberPageFromHash,sessionHash,sessionFromHash,sessionIdFromHash,teamSupported,currentModelSelection,settleModelOptimistic,pendingApprovalId} from './state.mjs';
import {createSessionList} from './session-list.mjs';
import {createSessionHistory} from './session-history.mjs';
import {createRpc,humanizeError,errorDiagnostic,loginFailureText,isTransientError,isTransientBannerText} from './rpc.mjs';
import {createWorkbenchClient,createWorkbenchView,parseWorkspaceHash,workspaceHash,browserTabWorkspaceDrafts,isArchivedWorkspace} from './workbench.mjs';
import {createEvents} from './events.mjs';
import {createActions,confirmLogout} from './actions.mjs';
import {createExports,finishDownload} from './exports.mjs';
import {createImageViews,imageSources} from './images.mjs';
import {createImageUploads,canUploadImages,imageUploadSupported,imageInputProblem} from './image-uploads.mjs';
import {bindComposerAttachments,bindComposerFiles} from './composer-attachments.mjs';
import {createComposerPickers} from './composer-pickers.mjs';
import {createComposerSlash} from './composer-slash.mjs';
import {fitComposerTextarea} from './composer-sizing.mjs';
import {installDesktopWindowChrome} from './desktop-window.mjs';
import {copyPlainText} from './renderers/messages.mjs';
import {createRunActionsMenu} from './run-actions-menu.mjs';
import {createArtifactViews} from './artifacts.mjs';
import {createPermissionControls,createThinkingControls,createWorkspaceView} from './views/workspace.mjs';
import {createJobsView} from './jobs.mjs';
import {createUsageView} from './views/usage.mjs';
import {createSessionNavigation,createSessionSidebar} from './views/navigation.mjs';
import {createSettingsView,createAppMenu,settingsSupported} from './views/settings.mjs';
import {createAuditExport} from './audit-export.mjs';
import {createReviewsView} from './views/reviews.mjs';
import {createOperationFeedback} from './views/operation-feedback.mjs';
import {createQuestionsView} from './views/questions.mjs';
import {$,status,toggleInspector} from './views/dom.mjs';
import {installFieldHelp} from './views/field-help.mjs';
import {installPaneResizers} from './layout.mjs';
import {createAutoContinueView,createTaskPlanView,createBlackboardView} from './views/task-plan.mjs';
import {createChangesView} from './views/changes.mjs';
import {createInspectorSpaceController,createWorkspaceFilesView} from './views/workspace-files.mjs';
import {createTerminalView} from './views/terminal.mjs';
import {createBrowserView} from './views/browser.mjs';
import {bindDialogFocusTrap} from './dialog-focus.mjs';
import {MISSING_WORKSPACE_ID,WORKSPACE_OPEN_FAILED} from './workspace-copy.mjs';
installFieldHelp();
const desktopWindow=installDesktopWindowChrome();
const paneResizers=installPaneResizers();
const state=createState(),rpc=createRpc(undefined,{workspace:()=>state.workbench?state.workspaceId:undefined});
const composerPickers=createComposerPickers(document,{state,rpc});
const composerSlash=createComposerSlash({
  doc:document,
  input:$('composer-input'),
  menu:$('composer-slash-menu'),
  state,
  rpc,
  hasCapability:hasScopedCapability,
  onChange:value=>{if(state.session)state.drafts.set(state.session.id,value);fitComposerTextarea($('composer-input'),undefined,{force:true});},
});
const diskUsagePanel=$('session-disk-usage');
const diskUsageRefresh=$('session-disk-refresh');
let diskUsageEpoch, diskUsageRequest;
const workbenchClient=createWorkbenchClient(rpc);
const tabDrafts=browserTabWorkspaceDrafts();
let promptDrafts=new Map();
let inspectorBySession=new Map();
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
  beginSessionOpen:(session,id)=>workspace.beginSessionOpen(session,id),
  beforeCreate:row=>confirmEditorDiscard('新建会话',{files:row.id!==state.workspaceId}),
  defaultTitle:defaultSessionTitle,onSessionsChange:(workspaceId,sessions)=>{
    if(state.authenticated&&state.workspaceId===workspaceId){state.sessions=sessions;}
  },
  onSessionArchive:archiveSession,
  onSessionStop:()=>actions.stop('immediate'),
  onSessionFixTitle:openSessionTitleEditor,
  isSessionRunning:(wid,sid)=>state.workspaceId===wid&&state.session?.id===sid&&!!state.data?.active_run_id,
  isSessionPendingApproval:(wid,sid)=>state.workspaceId===wid&&state.session?.id===sid&&!!pendingApprovalId(state)}).bind();
let rendering=false,lastWorkbenchRunId,lastWorkbenchPendingApprovalId;
function renderTimelineAdjuncts({following}){actions.reconcileLocalInput();feedback.render();questions({autoScroll:following});}
function render(){
  if(rendering)return;
  rendering=true;
  try{
    // Settings also synchronizes the workspace lifecycle used by the composer.
    settings.sync();
    if(state.workbench)workbench.noteCurrentLifecycle(state.workspaceLifecycle?.lifecycle);
    $('workbench-management').hidden=state.workbench||$('workspace-lifecycle').hidden;
    imageUploads.sync();permission.sync();workspace.render({beforeTail:renderTimelineAdjuncts});
    runActionsMenu.sync();syncSessionManagement();auditExport.render();thinking.sync();
    renderImageUploads();renderUploadSubmission();composerFiles.sync();
    composerAttachments.sync(state.session?.id,state.imageDrafts.get(state.session?.id),state.busy.has('composer-import'));
    imageViews.sync();artifactViews.sync();sessionList.render();sessionHistory.render();jobs.render();
    autoContinue.sync();plan.sync();blackboard.sync();usage.render();syncComposerModelBar();composerPickers.sync();
    if(!$('run-failure-panel').hidden){
      const modelFailure=$('run-failure-panel').dataset.provider==='true';
      $('failure-settings').hidden=!modelFailure||!settingsSupported(state);
      $('failure-model').hidden=!modelFailure||$('composer-model-bar').hidden||$('composer-model-trigger').disabled;
    }
    if(typeof ResizeObserver!=='function')fitComposerTextarea($('composer-input'));
    syncTeam();syncInspectorHint();workspaceFiles.syncCapabilities({visible:filesPaneVisible()});changes.sync();
    terminalView.sync({visible:terminalPaneVisible()});syncBrowser();reviews();navigation.sync();
    const workbenchRunId=state.data?.active_run_id??null;
    const workbenchPendingApprovalId=pendingApprovalId(state)??null;
    if(workbenchRunId!==lastWorkbenchRunId||workbenchPendingApprovalId!==lastWorkbenchPendingApprovalId){
      lastWorkbenchRunId=workbenchRunId;
      lastWorkbenchPendingApprovalId=workbenchPendingApprovalId;
      workbench.refreshSessionStatus();
    }
    if(state.workbench&&state.workspaceId&&state.data?.session)workbench.noteSessionActivity(state.workspaceId,state.data.session);
  }finally{rendering=false;}}
function clearTransientChatError(){
  const node=$('chat-status');
  if(!node||!node.textContent)return;
  if(node.dataset?.transient==='true'||isTransientBannerText(node.textContent)){
    node.title='';status('chat-status','');
  }
}
function onError(error,target='chat-status',{login=false,observation=false,modelSwitch=false}={}){
  if(error?.code==='aborted')return;
  const node=$(target);
  if(node)node.title=errorDiagnostic(error);
  if(error?.status===401){
    // A first load without a cookie is "not signed in", not an expired login;
    // only a session that existed before this failure gets the expired copy.
    const wasAuthenticated=state.authenticated;
    window.__paAuthBoot?.clear();
    if(wasAuthenticated)logoutLocal();
    const dest=wasAuthenticated?'login-message':target;
    const destNode=$(dest);
    if(destNode)destNode.title=errorDiagnostic(error);
    const text=loginFailureText(error,{login,authenticated:wasAuthenticated});
    if(text)status(dest,text,'is-error');
    return;
  }
  if(observation&&target==='chat-status'&&isTransientError(error)){
    const text=error?.status===503?'工作台暂繁忙（HTTP 503），将在下次同步自动恢复。':humanizeError(error);
    status(target,text,'is-error');
    if(node?.dataset)node.dataset.transient='true';
    return;
  }
  const detail=humanizeError(error);
  if(modelSwitch){
    status(target,'模型切换失败。'+detail,'is-error',{autoClearMs:8000});
    return;
  }
  // The RPC client already distinguishes a failed read retry from an uncertain write.
  status(target,error?.status===503?detail:detail+'；没有自动重试。','is-error');
}
const imageViews=createImageViews(state,{rpc});
function notifyFile(message){status('image-upload-status',message,message?'is-error':'',{autoClearMs:6000});}
const imageUploads=createImageUploads(state,{rpc,onChange:render,onError:notifyFile});
function renderImageUploads(){
  const supported=imageUploadSupported(state),pending=state.pendingSubmissions.get(state.session?.id)?.hasUploads;
  const input=$('composer-image-files');
  $('composer-image-upload').hidden=!supported;
  input.disabled=!canUploadImages(state)||state.busy.has('action')||!!pending;
  $('composer-image-upload-note').textContent=imageInputProblem(state)||'选择 PNG 或 JPEG 原图。路径和上传图片合计最多 4 张，每张最多 1 MiB。';
  $('composer-image-upload-list').replaceChildren(...imageUploads.rows(document));
  const recovery=imageUploads.recoveryInfo();
  $('composer-upload-recovery').hidden=!recovery;
  $('composer-upload-list-btn').disabled=!activeSession(state)||!!recovery?.busy;
  $('composer-upload-list-btn').textContent=recovery?'刷新未提交图片':'查看未提交图片';
  $('composer-upload-recovery-status').textContent=recovery?.message??'';
  $('composer-upload-recovery-list').replaceChildren(...imageUploads.recoveryRows(document,
    ()=>imageSources($('composer-images').value).length));
}


function renderUploadSubmission(){
  const pending=state.pendingSubmissions.get(state.session?.id)?.hasUploads;
  $('composer-upload-pending').hidden=!pending;
  $('composer-upload-retry').disabled=!state.capabilities.has('session.submit')||state.busy.has('action')
    ||!eligibility(state).retrySubmission;
  if(pending||imageUploads.hasIncomplete()||state.busy.has('composer-import'))$('send-btn').disabled=true;
}
const artifactViews=createArtifactViews(state,{rpc});
const workspace=createWorkspaceView(state,choose,imageViews,artifactViews,{loadOlder:()=>events.loadOlder(),loadNewer:()=>events.loadNewer(),loadEarliest:()=>events.loadEarliest(),showLatest:()=>events.showLatest(),retryHistory:()=>events.retryHistory(),
  forkSession,readTurn:(marker,options)=>events.readTurn(marker,options),
  titleRpc:rpc,refreshTitle:()=>{events.schedule();void loadSessions();},onTitleError:onError,previewRpc:rpc,onPreviewUnauthorized:onError,
  openFile:openWorkspacePath,onTurnChanges:turns=>changes.updateTurns(turns),openTurnChange:(turn,file)=>{
    if(!workspaceFiles.syncCapabilities())return;
    if($('inspector').hidden)toggleInspector(true);
    inspectorSpace.select('files');
    changes.open(turn,file);
  }});
const runActionsMenu=createRunActionsMenu(undefined,{onChange:()=>workspace.syncRunActions()});
const sessionList=createSessionList(state,{rpc,onError,onChange:query=>{workspace.search(query);workspace.sessions();},onLoaded:restoreRememberedSession});
const sessionHistory=createSessionHistory(state,{rpc,onError});
const usage=createUsageView(state);
const navigation=createSessionNavigation();
const sidebar=createSessionSidebar({onToggle:()=>paneResizers.syncLayout()});
let catalogRequest=0;
const settings=createSettingsView(state,{rpc,onChange:render,onError,
  refreshCatalog:()=>{catalogRequest++;workspace.catalog();composerPickers.quota.sync();events.schedule();},
  onOAuthChanged:()=>composerPickers.quota.accountChanged(),
  onProviderPluginsChanged:()=>{void loadCatalog();void browserView.refreshCapability().then(syncBrowser);events.schedule();},
  canProbeProvider:()=>state.capabilities.has('provider.test'),probeProvider:binding=>rpc.call('provider.test',binding),
  listWorkbenchArchives:async ()=>{
    const direct=state.hostCapabilities.has('workbench.delete');
    const rows=await workbenchClient.list({archivedOnly:direct});
    return rows.filter(isArchivedWorkspace).map(row=>({...row,manageable:true,direct}));
  },
  changeArchive:async (row,action)=>{
    const selected=row.id===state.workspaceId;
    if(action==='restore'){
      await workbenchClient.restore(row);
      if(selected)await settings.workspaceLifecycle.refresh({quiet:true});
    }else if(action==='delete'){
      if(selected&&(settings.hasDirty()||editorDrafts({files:true}).names.length||imageUploads.hasDraft()))
        throw Error('请先保存或放弃未提交的设置、编辑或附件，再删除当前工作区。');
      await workbenchClient.deleteArchived(row);
      tabDrafts.forget(row.id);
      if(selected){
        state.workspaceId=null;
        history.replaceState(null,'',location.pathname+location.search);
        location.reload();
        return;
      }
    }else throw Error('无效的归档操作。');
    await workbench.refresh(row.id);
  },
  openArchiveManagement:async row=>{
    if(state.workbench){
      if(workbenchHydrating)throw Error('工作区仍在加载，请稍后再试。');
      let failure;
      if(!await workbench.manage(row.id,error=>{failure=error;}))throw failure??Error('工作区正在切换，请稍后再试。');
    }else{
      const panel=$('workbench-management');
      if(!settings.close())return;
      panel.open=true;panel.querySelector('summary')?.focus();
      void settings.workspaceLifecycle.refresh({list:true});
    }
  }});
let team,teamImportStarted=false;
const autoContinue=createAutoContinueView(state,{rpc,onUnauthorized:onError,onError:e=>onError(e,'chat-status'),onRefresh:()=>events.schedule()});
const blackboard=createBlackboardView(state,{rpc,onUnauthorized:onError});
const plan=createTaskPlanView(state,{rpc,onUnauthorized:onError});
const jobs=createJobsView(state,{rpc,onChange:()=>jobs.render(),onError});
const events=createEvents({state,rpc,onChange:render,onPreviewChange:workspace.renderPreviewFrame,onError:error=>onError(error,'chat-status',{observation:true}),onHealthy:clearTransientChatError,onConnection:value=>{$('connection-status').textContent=value;
    // Recovery clears a stale transient banner; explicit action errors stay visible.
    if(value.startsWith('已连接'))clearTransientChatError();},onConnectionReady:()=>{team?.reconnectObservation();void settings.workspaceLifecycle.refresh({quiet:true});void refreshConnectionLists();if(filesPaneVisible())workspaceFiles.ensureLoaded();},onTeamActivity:payload=>team?.noteActivity(payload),onWorkspaceChanged:payload=>settings.workspaceLifecycle.note(payload),onHistoryState:payload=>sessionHistory.noteState(payload),onRunActivity:()=>workbench.refreshActivity(state.workspaceId),onTitleChange:()=>void loadSessions(),reconcileHistory:()=>sessionHistory.reconcile(),reconcileWorkspace:()=>settings.workspaceLifecycle.refresh({quiet:true}),onJob:payload=>jobs.note(payload),reconcileJobs:()=>jobs.reconcile(),onBlackboardChanged:blackboard.invalidate,reconcilePlan:plan.reconcile});
const actions=createActions({state,rpc,render,refresh:events.schedule,loadSessions,onError,imageUploads,feedback});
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
window.addEventListener('pa-download-result',finishDownload);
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
function checkWorkspaceSwitch(workspaceId){
  if(settings.hasDirty()&&!settings.close())throw new Error('已保留设置草稿，工作区未切换。');
  const blockedUploads=workspaceId===state.workspaceId?imageUploads.hasIncomplete():imageUploads.hasDraft();
  if(state.busy.has('create')||state.busy.has('action')||hasUnconfirmedUploadSubmit(state)||blockedUploads)throw new Error('请先确认发送结果，或处理当前未提交附件。草稿仍在当前工作区。');
}
function rememberSessionDrafts(){
  const id=state.session?.id;
  if(!id)return;
  state.drafts.set(id,$('composer-input').value);
  state.imageDrafts.set(id,$('composer-images').value);
  if(state.promptDirty)promptDrafts.set(id,{text:$('prompt-override').value,mode:$('prompt-mode').value});
  else promptDrafts.delete(id);
}
function saveWorkspaceDrafts(){
  if(!state.workbench||!state.workspaceId)return;
  rememberInspector();
  rememberSessionDrafts();
  tabDrafts.save(state.workspaceId,{session:state.session?.id,messages:state.drafts,images:state.imageDrafts,pastes:state.pasteDrafts,prompts:promptDrafts,title:$('session-title').value,retries:state.pendingSubmissions,inspectors:inspectorBySession});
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
// Reuse consent only for the same edits. Session creation and terminal shutdown
// can both yield before we actually change sessions or reload the document.
function editorDrafts({files=false,confirmed}={}){
  const board=blackboard.dirtyDraft(),epoch=state.epoch;
  const note=files?settings.workspaceLifecycle.noteEditor.dirtyDraft():null;
  const file=files&&workspaceFiles.hasDirty()?workspaceFiles.state():null;
  const names=[];
  if(board!==null&&(board!==confirmed?.board||epoch!==confirmed?.epoch))names.push('大黑板');
  if(note!==null&&note!==confirmed?.note)names.push('工作区备忘');
  if(file&&(file.currentFile!==confirmed?.file?.currentFile||file.draftText!==confirmed?.file?.draftText))names.push('工作区文件');
  return {board,epoch,file,note,names};
}
function confirmEditorDiscard(action,options){
  const drafts=editorDrafts(options);
  if(drafts.names.length&&!window.confirm(drafts.names.join('、')+'有未保存修改。确定放弃修改并'+action+'？'))return false;
  return drafts;
}
let confirmedReload=null;
async function switchWorkspace(row,session,{manage=false,record=null,trigger=null,confirmed}={}){
  checkWorkspaceSwitch(row.id);
  if(row.id===state.workspaceId){
    if(manage){
      if($('workspace-lifecycle').hidden)throw Error('当前工作区未提供生命周期管理。');
      if(settings.isOpen()&&!settings.close())return false;
      showWorkspaceManagement(trigger);
    }
    else if(record){
      if(record.id===state.session?.id){team?.closeObservation({restore:false});rememberSession(state.session);}
      else return choose(record,confirmed);
    }
    return;
  }
  const drafts=confirmEditorDiscard('切换工作区',{files:true,confirmed});
  if(!drafts)return false;
  try{saveWorkspaceDrafts();}catch{throw new Error('浏览器无法保存当前标签页的草稿；保留原工作区，请先保存草稿或清理浏览器储存空间。');}
  // Tree branches may read their own lists; chat stores and its event stream
  // belong to one document and one selected worker for their full lifetime.
  const parent=workspaceHash(row.id,session);
  const hash=memberPageFromHash(location.hash)?.parent===parent?location.hash:parent;
  if(location.hash!==hash)history.pushState(manage?{manageWorkspace:row.id}:null,'',location.pathname+location.search+hash);
  else if(manage)history.replaceState({manageWorkspace:row.id},'');
  if(terminalView.isOpen()){
    await Promise.race([
      terminalView.close({markUserClosed:false,keepalive:true}).catch(()=>{}),
      new Promise(resolve=>setTimeout(resolve,250)),
    ]);
  }
  terminalView.reset();
  confirmedReload=drafts;
  location.reload();
}
function choose(session,confirmed){
  if(session.id===state.session?.id&&blackboard.dirtyDraft()!==null)return true;
  if(!confirmEditorDiscard('切换会话',{confirmed}))return false;
  navigation.close();
  rememberInspector();
  const inspector=memberPageFromHash(location.hash)?null:inspectorBySession.get(session.id);
  if(inspector){
    if(inspector.open===$('inspector').hidden)toggleInspector(inspector.open,{focus:false});
    // Restore the view, never start a new shell just to reproduce a layout.
    const space=inspector.space==='terminal'&&!terminalView.isOpen()?'files':inspector.space;
    inspectorSpace.select(space,{notify:false});
  }
  rememberSessionDrafts();
  inspectorTabs.restoreExpanded(inspector?.expanded);
  selectSession(state,session);composerSlash.reset();rememberSession(session);
  $('composer-input').value=state.drafts.get(session.id)??'';
  $('composer-images').value=state.imageDrafts.get(session.id)??'';
  const prompt=promptDrafts.get(session.id);
  if(prompt){
    $('prompt-override').value=prompt.text;
    $('prompt-mode').value=prompt.mode;
    markPromptDirty();
    promptDrafts.delete(session.id);
  }
  render();fitComposerTextarea($('composer-input'),undefined,{force:true});
  if(inspector)inspectorTabs.select(inspector.tab);
  sidebar.afterSelection();
  events.reconcile();
  return true;
}
async function forkSession(eventId){
  if(!state.session||state.busy.has('create')||!hasScopedCapability(state,'session.fork')||!workspaceWritable(state))return;
  const confirmed=confirmEditorDiscard('新建分支会话');
  if(!confirmed)return;
  const ctx=context(state);
  state.busy.add('create');
  status('chat-status','正在创建分支会话…');
  try{
    const result=await rpc.call('session.fork',{operation_id:operationId(),session_id:ctx.session_id,event_id:eventId});
    if(!current(state,ctx))return;
    status('chat-status','');
    state.filter='active';
    $('session-lifecycle-filter').value='active';
    choose(result,confirmed);
    await loadSessions();
  }catch(error){
    if(current(state,ctx))onError(error);
  }finally{
    if(current(state,ctx)){state.busy.delete('create');render();}
  }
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
let linkedRequest=0,finishLinkedOpen=null;
async function openLinkedSession(isCurrent=()=>true) {
  finishLinkedOpen?.();finishLinkedOpen=null;
  const request=++linkedRequest,id=linkedSessionId(),connection=state.connectionEpoch;
  if(!state.authenticated||!id||state.session?.id===id)return;
  const ctx=context(state);
  const stillWanted=()=>request===linkedRequest&&connection===state.connectionEpoch&&current(state,ctx)&&isCurrent()&&linkedSessionId()===id;
  const open=session=>{if(stillWanted()&&!choose(session))rememberSession(state.session);};
  const listed=state.workbench?null:sessionFromHash(sessionHash(id),state.sessions);
  if(listed){open(listed);return;}
  if(!state.capabilities.has('session.get'))return;
  finishLinkedOpen=workspace.beginSessionOpen(id);
  try {
    const session=await rpc.call('session.get',{session_id:id});
    if(state.capabilities.has('session.get')&&session?.id===id)open(session);
  } catch(error) {
    if(stillWanted()){
      if(state.session||state.workspaceId)rememberSession(state.session);
      onError({status:error?.status,message:'无法打开会话链接：'+humanizeError(error)},'chat-status');
    }
  }finally{
    if(request===linkedRequest){finishLinkedOpen?.();finishLinkedOpen=null;}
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
async function loadCatalog(){
  if(!state.capabilities.has('provider.catalog'))return;
  const ctx=context(state),info=state.info,workspaceId=state.workspaceId,request=++catalogRequest;
  const valid=()=>request===catalogRequest&&(state.workbench
    ?state.authenticated&&state.info===info&&state.workspaceId===workspaceId
    :current(state,ctx));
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
  void notifyBrowserDependency(state,rpc,settings);
  await settings.workspaceLifecycle.refresh({quiet:true});await loadSessions();await loadCatalog();
}
async function bootstrap(){
  try{
  const version=await rpc.version();
  state.workbench=version?.workbench===true;state.workspaceId=null;state.workbenchArchived=false;
  state.coreVersion=typeof version?.version==='string'?version.version:null;state.protocolVersion=version?.protocol??null;
  mountWorkspaceManagement();
  if(!state.workbench){const info=await rpc.call('system.info');workbench.showLegacy();await authenticated(info);return;}
  const [registered,hostCapabilities]=await Promise.all([
    workbenchClient.list(),
    fetchHostCapabilities(),
  ]);
  state.hostCapabilities=hostCapabilities??new Set();
  showAuthenticated();workbenchHydrating=true;
  void notifyBrowserDependency(state,rpc,settings);
  try{
    const rawHash=location.hash,ctx=context(state);
    const wanted=()=>current(state,ctx)&&location.hash===rawHash&&!state.workspaceId;
    workbench.initialize(registered,null);render();
    workbenchHydrating=false;
    const link=workbench.resolveLink(rawHash);
    $('chat-title').textContent='选择或新建会话';
    $('connection-status').textContent='已登录工作台';
    if(!link){
      if(rawHash)workbench.message(MISSING_WORKSPACE_ID,true);
      return;
    }
    const linkedRow=registered.find(item=>item.id===link.workspace);
    if(linkedRow&&linkedRow.location==='local'&&linkedRow.connection_state==='disconnected'){
      workbench.message(WORKSPACE_OPEN_FAILED+'本地工作区目录不存在或不可访问。',true);
      return;
    }
    const finishOpen=link.session?workspace.beginSessionOpen():null;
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
      state.workspaceId=row.id;state.workbenchArchived=row.archived===true||row.status==='archived';state.drafts=draft.messages;state.imageDrafts=draft.images;state.pasteDrafts=draft.pastes;state.pendingSubmissions=draft.retries;
      inspectorBySession=draft.inspectors;
      promptDrafts=draft.prompts;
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
    }finally{finishOpen?.();}
  }finally{workbenchHydrating=false;}
  }finally{window.__paAuthBoot?.done();}
}
function logoutLocal(){
  hostInfoRequest++;
  composerPickers.quota.clear();
  document.querySelector('.browser-dependency-toast')?.remove();
  inspectorBySession.clear();
  promptDrafts.clear();
  terminalView.reset();
  window.__paAuthBoot?.clear();state.workspaceLifecycleLoading=false;
  $('workbench-management-dialog').close();events.stop();state.authenticated=false;state.approvalChecks=new Map();workbench.reset();tabDrafts.clear();settings.clear();team?.clear();workspace.clearTranscript();imageUploads.clear();imageViews.clear();artifactViews.clear();selectSession(state,null);rememberSession(null);state.capabilities.clear();state.hostCapabilities.clear();state.info=null;state.coreVersion=null;state.protocolVersion=null;state.catalog=null;state.sessions=[];state.workspaceId=null;syncSessionManagement();auditExport.render();state.drafts.clear();state.imageDrafts.clear();state.pasteDrafts.clear();state.pendingSubmissions.clear();state.interruptedPreviews=[];$('composer-images').value='';$('composer-image-files').value='';
  permission.sync();autoContinue.sync();plan.sync();blackboard.sync();sessionHistory.render();syncInspectorHint();workspaceFiles.reset();changes.reset();terminalView.sync({visible:false});browserView.sync(false);inspectorSpace.reset();
  composerSlash.reset();$('app-view').hidden=true;$('login-view').hidden=false;$('token-input').value='';$('composer-input').value='';fitComposerTextarea($('composer-input'),undefined,{force:true});$('prompt-override').value='';
  $('session-search').value='';workspace.search('');navigation.close();sidebar.reset();
  sessionList.clear();
  $('session-list').replaceChildren();$('transcript-list').replaceChildren();$('questions-list').replaceChildren();$('pending-approval-list').replaceChildren();$('pending-approval-dock').hidden=true;$('approvals-status').textContent='';$('approvals-list').replaceChildren();$('tool-outcome-notice').hidden=true;$('tool-outcome-message').textContent='';$('model-probe-result').textContent='';$('token-input').focus();
}
$('login-form').addEventListener('submit',async event=>{
  event.preventDefault();if($('login-btn').disabled)return;let token=$('token-input').value;$('token-input').value='';
  $('login-btn').disabled=true;status('login-message','正在安全登录…');
  try{const result=await rpc.login(token);token='';if(result?.ok===false)throw new Error('登录失败');try{await bootstrap();status('login-message','');}catch(e){onError(e,'login-message');}}
  catch(e){token='';onError(e,'login-message',{login:true});}finally{$('login-btn').disabled=false;}
});
async function logout(){
  if(!confirmLogout(state,state.promptDirty||promptDrafts.size>0||settings.hasDirty(),message=>window.confirm(message)))return;
  if(!confirmEditorDiscard('退出',{files:true}))return;
  appMenu.close();logoutLocal();$('login-btn').disabled=true;
  try{
    await rpc.logout();
    status('login-message','已退出');
  }catch(e){onError(e,'login-message');}finally{$('login-btn').disabled=false;}
}
$('create-session-form').onsubmit=async event=>{
  event.preventDefault();if(!state.authenticated||$('create-session-btn').disabled)return;
  const confirmed=confirmEditorDiscard('新建会话');
  if(!confirmed)return;
  const title=$('session-title').value.trim();
  const ctx=context(state);state.busy.add('create');$('create-session-btn').disabled=true;status('sessions-status','正在创建…');
  try{const requested=title||defaultSessionTitle();const params={operation_id:operationId(),...(requested?{title:requested}:{})};if($('create-selection').value)params.selection=JSON.parse($('create-selection').value);
    const result=await rpc.call('session.create',params);if(!current(state,ctx))return;$('session-title').value='';state.filter='active';$('session-lifecycle-filter').value='active';await loadSessions();if(current(state,ctx))choose(result,confirmed);
  }catch(e){if(current(state,ctx))onError(e,'sessions-status');}finally{if(current(state,ctx)){state.busy.delete('create');render();}}
};
$('session-lifecycle-filter').onchange=()=>{state.filter=$('session-lifecycle-filter').value;loadSessions();};
$('session-search').oninput=()=>sessionList.search($('session-search').value);
$('sessions-more').onclick=()=>void sessionList.load(true);
$('refresh-sessions-btn').onclick=loadSessions;
let inspectorTrigger=$('inspector-toggle');
function rememberInspector(){
  if(state.session)inspectorBySession.set(state.session.id,{
    open:!$('inspector').hidden,space:inspectorSpace.current(),tab:inspectorTabs.selected()??'usage-panel',expanded:inspectorTabs.expanded(),
  });
}
function closeInspector(){
  toggleInspector(false);terminalView.setVisible(false);browserView.sync(false);syncTeam();
  if(!inspectorTrigger.hidden)inspectorTrigger.focus();
}
const changes=createChangesView(state,{rpc,isVisible:filesPaneVisible,onUnauthorized:e=>onError(e,'chat-status')});
const workspaceFiles=createWorkspaceFilesView(state,{rpc,onFileHistory:changes.openHistory,onUnauthorized:e=>onError(e,'chat-status')});
const terminalView=createTerminalView(state,{rpc,onUnauthorized:e=>onError(e,'chat-status')});
terminalView.bind();
const browserView=createBrowserView(state,{rpc,onUnauthorized:e=>onError(e,'chat-status')});
const inspectorSpace=createInspectorSpaceController({
  nav:$('inspector-space-switch'),
  scrollPrev:$('inspector-space-prev'),
  scrollNext:$('inspector-space-next'),
  sessionBtn:$('inspector-space-session'),
  filesBtn:$('inspector-space-files'),
  terminalBtn:$('inspector-space-terminal'),
  browserBtn:$('inspector-space-browser'),
  sessionSpace:$('inspector-session-space'),
  filesSpace:$('inspector-files-space'),
  terminalSpace:$('inspector-terminal-space'),
  browserSpace:$('inspector-browser-space'),
  onChange:space=>{
    syncBrowser();
    if(space==='files'){workspaceFiles.ensureLoaded();changes.sync();terminalView.setVisible(false);}
    else if(space==='terminal')terminalView.setVisible(!$('inspector').hidden);
    else{inspectorTabs.sync();terminalView.setVisible(false);}
    syncTeam();
  },
});
function syncBrowser(){
  browserView.sync(!$('inspector').hidden&&inspectorSpace.current()==='browser');
  inspectorSpace.sync();
}
document.addEventListener('visibilitychange',syncBrowser);
document.addEventListener('visibilitychange',composerPickers.quota.sync);
function filesPaneVisible(){return !$('inspector').hidden&&inspectorSpace.current()==='files';}
function terminalPaneVisible(){return !$('inspector').hidden&&inspectorSpace.current()==='terminal';}
async function openWorkspacePath(path){
  if(!workspaceFiles.syncCapabilities())return false;
  if($('inspector').hidden)toggleInspector(true);
  inspectorSpace.select('files');
  workspaceFiles.ensureLoaded();
  changes.select('tree');
  return workspaceFiles.openEntry(path);
}
$('browser-resume').onclick=()=>{
  toggleInspector(true);
  inspectorSpace.select('browser');
  syncBrowser();
};
const termMore=$('term-options');
if(termMore){
  termMore.addEventListener('click',event=>{if(event.target.closest('button'))termMore.open=false;});
  termMore.addEventListener('keydown',event=>{
    if(event.key!=='Escape'||!termMore.open||event.isComposing)return;
    event.preventDefault();
    termMore.open=false;
    termMore.querySelector('summary').focus();
  });
  termMore.addEventListener('focusout',event=>{if(!termMore.contains(event.relatedTarget))termMore.open=false;});
}
$('inspector-back').onclick=closeInspector;
$('inspector-shade').onclick=closeInspector;
$('inspector-toggle').onclick=()=>{
  if(!$('inspector').hidden){closeInspector();return;}
  inspectorTrigger=$('inspector-toggle');toggleInspector(true);
  if(inspectorSpace.current()==='files'){workspaceFiles.ensureLoaded();changes.sync();}
  else if(inspectorSpace.current()==='terminal')terminalView.setVisible(true);
  else if(inspectorSpace.current()==='browser')syncBrowser();
  else inspectorTabs.sync();
  syncTeam();
};
const inspectorTabs=createPanelTabs($('inspector-nav'), [
  {id:'usage-panel',ids:['usage-panel','usage-compaction-history','usage-details','activity-details','approvals-panel','task-panel','jobs-section','session-team-panel','blackboard-panel'],label:'概览'},
  {id:'history-panel',label:'搜索'},
  {id:'management-panel',ids:['management-panel','export-panel','model-panel'],label:'会话'},
], {fallback:$('inspector-toggle'),scrollPrev:$('inspector-nav-prev'),scrollNext:$('inspector-nav-next')});
function openSessionTitleEditor(workspaceId,sessionId,session){
  if(state.workspaceId!==workspaceId)return;
  if(state.session?.id!==sessionId){
    if(!session||!choose(session))return;
  }
  if(settings.isOpen()&&!settings.close())return;
  if($('inspector').hidden)toggleInspector(true);
  inspectorSpace.select('session');
  inspectorTabs.select('management-panel');
  const panel=$('management-panel');
  if(panel)panel.open=true;
  workspace.focusTitle?.();
}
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
function syncSessionManagement(){
  const node=$('manage-session-id'),id=state.authenticated?(state.session?.id??''):'';
  const shown=id||'—';
  if(node.textContent!==shown){node.textContent=shown;status('copy-session-id-status','');}
  $('copy-session-id').disabled=!id;
  const hidden=!id||!state.capabilities.has('session.disk_usage');
  if(diskUsageEpoch!==state.epoch){
    $('session-identity').open=false;
    $('session-lifecycle-actions').open=false;
  }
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
    if(usage.referenced_assets_complete===false)text+='。扫描未完成，附件、工具成果和运行资产可能未计全。';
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
  const node=$('manage-session-id'),id=node.textContent==='—'?'':node.textContent,ctx=context(state);
  if(!id||!current(state,ctx)||ctx.session_id!==id)return;
  if(await copyPlainText(document,id)){
    if(current(state,ctx))status('copy-session-id-status','已复制会话 ID。','is-ok');
    return;
  }
  {
    if(!current(state,ctx))return;
    try{
      node.focus?.();
      const range=document.createRange();
      range.selectNodeContents(node);
      const selection=window.getSelection();
      selection.removeAllRanges();
      selection.addRange(range);
    }catch{/* text remains manually selectable */}
    status('copy-session-id-status','已选中会话 ID，请按 Ctrl+C（Mac：⌘C）复制。');
  }
};
$('handle-approval').onclick=()=>{$('pending-approval-dock').focus();};
$('workbench-management').ontoggle=event=>{if(!state.workbench&&event.currentTarget.open)void settings.workspaceLifecycle.refresh({list:true});};
$('workbench-management-close').onclick=()=>{
  if(settings.workspaceLifecycle.noteEditor.close())$('workbench-management-dialog').close();
};
$('workbench-management-dialog').oncancel=event=>{
  if(!settings.workspaceLifecycle.noteEditor.close())event.preventDefault();
};
$('failure-resume').onclick=()=>{if(!$('reset-budget').checked)$('resume-btn').click();};
$('failure-settings').onclick=()=>settings.open('provider',{from:'failure-settings'});
$('failure-copy').onclick=async()=>{
  const detail=$('failure-code').textContent;
  const message=$('run-failure-notice').textContent;
  if(!detail)return;
  const ok=await copyPlainText(document,message+' · '+detail);
  if($('failure-code').textContent===detail)status('failure-copy-status',ok?'已复制':'复制失败，请手动选择详情',ok?'is-ok':'is-error');
};
$('about-copy').onclick=async()=>{
  const value=['settings-about-version','settings-about-protocol','settings-about-shell'].map(id=>$(id).textContent).join(' · ');
  const ok=await copyPlainText(document,value);
  status('about-copy-status',ok?'已复制':'复制失败，请手动选择版本信息',ok?'is-ok':'is-error');
};
$('history-copy').onclick=async()=>{
  const ref=$('history-read-reference').textContent;
  if(!ref)return;
  const ok=await copyPlainText(document,ref);
  if($('history-read-reference').textContent===ref)status('history-read-status',ok?'已复制引用':'复制失败，请手动选择引用',ok?'is-ok':'is-error');
};
$('settings-narrow-tab').onchange=event=>settings.selectTab(event.target.value);
$('settings-collapse-all').onclick=()=>settings.collapseAll();
document.addEventListener('keydown',event=>{
  if(event.defaultPrevented||event.isComposing||event.keyCode===229||event.key!=='Escape'||composerSlash.isOpen()||appMenu.isOpen()||settings.isOpen()||workbench.isOpen()||$('workbench-management-dialog').open||$('team-member-observer').open)return;
  const focused=document.activeElement;
  if(focused?.closest?.('.xterm'))return;
  if(!$('inspector').hidden&&$('inspector').contains(focused)){event.preventDefault();closeInspector();return;}
  if((sidebar.isOpen()&&$('session-sidebar').contains(focused)&&navigation.escape())||sidebar.escape()){event.preventDefault();return;}
  if(!$('inspector').hidden){event.preventDefault();closeInspector();}
});
const composerAttachments=bindComposerAttachments($);
$('composer-form').onsubmit=e=>{e.preventDefault();if(/^\s*\/skill\b/i.test($('composer-input').value))composerSlash.invalidateSkills();composerSlash.close();actions.send();};
$('composer-permission-mode').onchange=permission.change;
$('composer-input').oninput=()=>{if(state.session)state.drafts.set(state.session.id,$('composer-input').value);fitComposerTextarea($('composer-input'),undefined,{force:true});composerSlash.sync();};
window.addEventListener('resize',()=>{const input=$('composer-input');fitComposerTextarea(input,window,{force:true});composerPickers.refit();});
if(typeof ResizeObserver==='function'){const input=$('composer-input');let fitRaf=0;new ResizeObserver(()=>{if(fitRaf)return;fitRaf=requestAnimationFrame(()=>{fitRaf=0;fitComposerTextarea(input);});}).observe(input);}
$('composer-images').oninput=()=>{const paths=$('composer-images').value;if(state.session)state.imageDrafts.set(state.session.id,paths);composerAttachments.summarize(paths);};
const composerFiles=bindComposerFiles($,{state,imageUploads,render,notify:notifyFile});
$('composer-upload-retry').onclick=actions.retrySubmission;
$('composer-upload-list-btn').onclick=imageUploads.refreshRecovery;
$('composer-upload-recovery-close').onclick=imageUploads.closeRecovery;

navigation.bind();sidebar.bind();
$('composer-input').onkeydown=e=>{if(composerSlash.handleKeydown(e))return;if(e.isComposing||e.keyCode===229)return;if(e.key==='Enter'&&(e.ctrlKey||e.metaKey)){e.preventDefault();if(/^\s*\/skill\b/i.test($('composer-input').value))composerSlash.invalidateSkills();composerSlash.close();actions.send();}};
$('stop-boundary-btn').onclick=()=>{runActionsMenu.close({restoreFocus:true});actions.stop('boundary');};$('stop-immediate-btn').onclick=()=>{runActionsMenu.close({restoreFocus:true});actions.stop('immediate');};$('resume-btn').onclick=()=>{runActionsMenu.close({restoreFocus:true});actions.resume();};$('composer-resume-btn').onclick=actions.resume;
$('tool-outcome-acknowledge-btn').onclick=actions.acknowledgeUnknown;
function archiveSession(){if(confirmEditorDiscard('归档会话'))return actions.lifecycle('archive');}
$('archive-btn').onclick=archiveSession;$('restore-btn').onclick=()=>actions.lifecycle('restore');
$('delete-btn').onclick=()=>{$('delete-confirm').hidden=false;$('delete-confirm-btn').focus();};
$('delete-cancel-btn').onclick=()=>{$('delete-confirm').hidden=true;$('delete-btn').focus();};$('delete-confirm-btn').onclick=()=>{if(confirmEditorDiscard('删除会话'))return actions.lifecycle('delete');};
$('model-provider').onchange=()=>{state.modelDirty=true;workspace.models();};$('model-select').onchange=()=>{state.modelDirty=true;};
$('model-refresh-catalog-btn').onclick=loadCatalog;$('model-save-btn').onclick=actions.model;$('model-probe-btn').onclick=actions.probe;
$('thinking-level').onchange=thinking.change;$('thinking-read-btn').onclick=thinking.read;$('thinking-save-btn').onclick=thinking.save;
function syncComposerModelBar(){
  const bar=$('composer-model-bar'),modelSel=$('composer-model-select'),thinkSel=$('composer-thinking-select');
  if(!bar||!modelSel||!thinkSel)return;
  settleModelOptimistic(state);
  const session=state.session,providers=Object.entries(state.catalog?.providers??{}).filter(([,p])=>p&&p.enabled!==false);
  const binding=currentModelSelection(state);
  const items=[];
  for(const [pid,p] of providers){
    for(const [mid,m] of Object.entries(p.models??{})){
      if(m?.enabled===false)continue;
      items.push({pid,mid,label:m?.label||mid,providerLabel:p.name||p.label||pid});
    }
  }
  const hasBinding=!!(binding?.provider_id&&binding?.model_id);
  const keyOf=(pid,mid)=>pid+'\0'+mid;
  const activeKey=hasBinding?keyOf(binding.provider_id,binding.model_id):'';
  const show=!!session&&(items.length>0||hasBinding);
  bar.hidden=!show;
  if(!show)return;
  const sig=JSON.stringify([providers.length>1,activeKey,items.map(i=>[i.pid,i.mid,i.label,i.providerLabel])]);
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
  modelSel.disabled=!state.capabilities.has('session.model.select')||$('model-save-btn')?.disabled||state.busy.has('action')||state.busy.has('model')||state.busy.has('thinking');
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
        const c=document.createElement('option');c.value=o.value;c.textContent=o.value===''&&o.textContent==='继承模型默认'?'默认':o.textContent;c.disabled=o.disabled;return c;
      }));
    }
    if(thinkSel.value!==srcThink.value)thinkSel.value=srcThink.value;
    thinkSel.disabled=srcThink.disabled||state.busy.has('action');
    thinkSel.title=thinkSel.value===''?'切换思考档位（继承模型默认）':'切换思考档位';
  }
}
if($('composer-model-select'))$('composer-model-select').onchange=async()=>{
  const raw=$('composer-model-select').value;
  if(!raw||!raw.includes('\0'))return;
  const [pid,mid]=raw.split('\0');
  $('model-provider').value=pid;workspace.models();$('model-select').value=mid;state.modelDirty=true;
  await actions.model();
  syncComposerModelBar();
  composerPickers.sync();
};
if($('composer-thinking-select'))$('composer-thinking-select').onchange=async()=>{
  const src=$('thinking-level');if(!src)return;
  src.value=$('composer-thinking-select').value;
  thinking.change();
  await thinking.save({queue:true});
  if($('thinking-status')?.classList?.contains('is-error'))status('chat-status',$('thinking-status').textContent,'is-error');
  syncComposerModelBar();
  composerPickers.sync();
};
const appMenu=createAppMenu({onSettings:()=>settings.open(),onReconnect:()=>{
  if(workbenchHydrating)return;
  if(state.workbench){
    void loadHostInfo();
    if(!state.workspaceId){void workbench.refresh();return;}
    void workbench.reconnect?.(state.workspaceId);
  }
  settings.pluginStatusView?.clear?.();events.reconnect();
},onLogout:desktopWindow ? null : logout}).bind();
$('settings-close').onclick=()=>settings.close();$('settings-cancel').onclick=()=>settings.close();$('settings-discard').onclick=()=>settings.discardChanges();$('settings-add-provider').onclick=()=>settings.addProvider();$('settings-save').onclick=()=>settings.save();$('settings-reset').onclick=()=>settings.reset();$('settings-reload').onclick=()=>settings.load();$('settings-default-provider').onchange=()=>settings.defaultProviderChanged();$('settings-default-model').onchange=()=>settings.defaultModelChanged();
const settingsTabButtons=[...$('settings-tabs').querySelectorAll('.settings-tab')];
for(const button of settingsTabButtons)button.onclick=()=>settings.selectTab(button.id.slice('settings-tab-'.length));
const settingsOrientation = matchMedia('(max-width:700px)');
const syncSettingsOrientation = () => document.querySelector('.settings-tabs')?.setAttribute('aria-orientation', settingsOrientation.matches ? 'horizontal' : 'vertical');
settingsOrientation.addEventListener?.('change',syncSettingsOrientation);syncSettingsOrientation();
for(const button of settingsTabButtons)button.addEventListener('keydown',event=>{if(!['ArrowLeft','ArrowRight','ArrowUp','ArrowDown','Home','End'].includes(event.key))return;event.preventDefault();const tabs=settingsTabButtons.filter(tab=>!tab.hidden&&!tab.disabled);const index=tabs.indexOf(event.currentTarget);const next=tabs[event.key==='Home'?0:event.key==='End'?tabs.length-1:(index+(['ArrowRight','ArrowDown'].includes(event.key)?1:tabs.length-1))%tabs.length];next?.focus();next?.click();});
const markPromptDirty=()=>{state.promptDirty=true;$('prompt-dirty').textContent='有未保存修改';$('session-prompt-summary').textContent='未保存';};
$('prompt-override').oninput=markPromptDirty;$('prompt-mode').onchange=markPromptDirty;
$('prompt-save-btn').onclick=()=>actions.prompt(false);$('prompt-clear-btn').onclick=()=>actions.prompt(true);
$('jobs-refresh-btn').onclick=()=>void jobs.refresh();$('export-btn').onclick=exports.start;
window.addEventListener('pagehide',()=>{try{saveWorkspaceDrafts();}catch{/* shutdown; no safe retry */}try{terminalView.reset();}catch{/* best-effort close */}browserView.reset();events.stop();imageUploads.clear();});
window.addEventListener('pageshow',event=>{if(event.persisted)location.reload();});
window.addEventListener('beforeunload',event=>{
  const drafts=editorDrafts({files:true,confirmed:confirmedReload});
  confirmedReload=null;
  if(drafts.names.length||(!state.workbench&&(state.promptDirty||promptDrafts.size))||settings.hasDirty()||hasUnconfirmedUploadSubmit(state)||imageUploads.hasDraft()){
    event.preventDefault();event.returnValue='';
  }
});
// Cookie re-entry checks the workbench list or standalone system.info; it never
// probes a provider, creates a session, or submits inference.
$('login-btn').disabled=true;
bootstrap().catch(error=>{if(error.status===401){tabDrafts.clear();window.__paAuthBoot?.clear();}onError(error,'login-message');}).finally(()=>{window.__paAuthBoot?.done();$('login-btn').disabled=false;});
