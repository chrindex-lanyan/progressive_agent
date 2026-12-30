import {memberPageFromHash,operationId,sessionIdFromHash} from './state.mjs';
import {humanizeError} from './rpc.mjs';
import {bindDialogFocusTrap} from './dialog-focus.mjs';
import {MISSING_WORKSPACE_ID,WORKSPACE_OPEN_FAILED} from './workspace-copy.mjs';
import {formatLocalTime,formatRelativeTime} from './time.mjs';
import {uiIcon} from './ui-icons.mjs';
import {matchesWorkspace,matchesWorkspaceSession} from './search-match.mjs';
import {cancelStatusAutoClear,scheduleStatusAutoClear,STATUS_AUTO_CLEAR_MS} from './views/dom.mjs';

const UUID=/^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;
export const workspaceId=value=>typeof value==='string'&&UUID.test(value)?value.toLowerCase():null;

export function workspaceHash(workspace,session){
  const id=workspaceId(workspace),sid=workspaceId(session);
  return id?'#workspace='+id+(sid?'&session='+sid:''):'';
}

export function parseWorkspaceHash(hash){
  const match=/^#workspace=([^&]+)(?:&session=([^&]+))?$/.exec(memberPageFromHash(hash)?.parent ?? hash ?? '');
  if(!match)return null;
  const workspace=workspaceId(match[1]),session=workspaceId(match[2]);
  return workspace&&(!match[2]||session)?{workspace,session}:null;
}

// Historical single-directory links are tied to the one workspace marked
// as the default by Core. Callers still verify the session in that scope.
export function resolveWorkbenchLink(hash,rows){
  const scoped=parseWorkspaceHash(hash);
  if(scoped)return scoped;
  const session=sessionIdFromHash(hash);
  if(!session)return null;
  const defaults=rows.filter(row=>row.default===true);
  const workspace=defaults.length===1?workspaceId(defaults[0].id):null;
  return workspace?{workspace,session}:null;
}

const TAB_KEY='pa.workbench.tab.v1';
function validDraftMap(value){
  return new Map(Array.isArray(value)?value.filter(row=>Array.isArray(row)&&workspaceId(row[0])&&typeof row[1]==='string'):[]);
}
function pasteDrafts(value){
  return new Map((Array.isArray(value)?value:[]).filter(row=>Array.isArray(row)&&workspaceId(row[0])
    &&Array.isArray(row[1])&&row[1].every(file=>Number.isSafeInteger(file?.number)&&typeof file.text==='string')));
}
function promptDrafts(value){
  return new Map((Array.isArray(value)?value:[]).filter(row=>Array.isArray(row)&&workspaceId(row[0])
    &&typeof row[1]?.text==='string'&&['override','append'].includes(row[1].mode)));
}
function textRetries(value){
  // Preserve only frozen retry identity for text/path submissions, never
  // upload IDs, bytes, permissions, credentials, or automatic send intent.
  const rows=Array.isArray(value)?value:[];
  return new Map(rows.filter(row=>Array.isArray(row)&&workspaceId(row[0])&&workspaceId(row[1])&&typeof row[2]==='string')
    .map(([id,operation,signature])=>[id,{operation,signature,hasUploads:false}]));
}
export function tabWorkspaceDrafts(storage){
  function read(){
    try{const data=JSON.parse(storage.getItem(TAB_KEY)); return data?.version===1&&data.workspaces&&typeof data.workspaces==='object'?data:{version:1,workspaces:{}};}
    catch{return {version:1,workspaces:{}};}
  }
  function get(workspace){
    const id=workspaceId(workspace),data=id&&read().workspaces[id];
    const inspectors=new Map(Array.isArray(data?.inspectors)?data.inspectors.filter(row=>
      Array.isArray(row)&&workspaceId(row[0])&&typeof row[1]?.open==='boolean'&&
      ['files','session','terminal','browser'].includes(row[1].space)&&typeof row[1].tab==='string'):[]);
    return {session:workspaceId(data?.session),messages:validDraftMap(data?.messages),images:validDraftMap(data?.images),pastes:pasteDrafts(data?.pastes),prompts:promptDrafts(data?.prompts),title:typeof data?.title==='string'?data.title:'',retries:textRetries(data?.retries),inspectors};
  }
  function save(workspace,{session,messages,images,pastes=new Map(),prompts=new Map(),title,retries=new Map(),inspectors=new Map()}){
    const id=workspaceId(workspace);
    if(!id)return;
    const data=read();
    data.workspaces[id]={session:workspaceId(session),messages:[...validDraftMap([...messages])].filter(([,v])=>v!==''),
      images:[...validDraftMap([...images])].filter(([,v])=>v!==''),title:String(title??'').slice(0,200),
      pastes:[...pastes],prompts:[...promptDrafts([...prompts])],inspectors:[...inspectors],
      retries:[...retries].filter(([id,row])=>workspaceId(id)&&row.hasUploads===false&&workspaceId(row.operation)&&typeof row.signature==='string').map(([id,row])=>[id,row.operation,row.signature])};
    storage.setItem(TAB_KEY,JSON.stringify(data));
  }
  function clear(){try{storage.removeItem(TAB_KEY);}catch{/* storage disabled */}}
  function forget(workspace){
    try{
      const data=read();
      delete data.workspaces[workspaceId(workspace)];
      storage.setItem(TAB_KEY,JSON.stringify(data));
    }catch{/* storage disabled */}
  }
  return {get,save,clear,forget};
}

function browserTabStorage(){
  return {getItem:key=>sessionStorage.getItem(key),setItem:(key,value)=>sessionStorage.setItem(key,value),removeItem:key=>sessionStorage.removeItem(key)};
}
export function browserTabWorkspaceDrafts(){return tabWorkspaceDrafts(browserTabStorage());}

function checkedWorkspace(row,id){
  if(!workspaceId(row?.id)||typeof row.name!=='string'||typeof row.path!=='string'||typeof row.status!=='string'||(id&&workspaceId(row.id)!==id))throw new Error('宿主返回了无效的工作区。');
  return {...row,id:workspaceId(row.id)};
}
const note=value=>humanizeError(value).slice(0,450);
// Leave room on the same Core client for chat, picker and event traffic.
const BRANCH_LOAD_LIMIT=4;
const ACTIVITY_INTERVAL=3000;
const TIME_REFRESH_INTERVAL=60000;
export const isArchivedWorkspace=row=>row?.archived===true||row?.status==='archived';
const labels={starting:'启动中',failed:'启动失败'};
const validConnection=row=>row.status==='ready'||row.status==='archived'||row.archived===true;
function checkedSessionPage(result,cursor){
  if(!Array.isArray(result?.sessions)||result.sessions.some(s=>!workspaceId(s?.id)||typeof s.title!=='string')
    ||typeof result.has_more!=='boolean'||(result.has_more?(typeof result.next_cursor!=='string'||!result.next_cursor||result.next_cursor.length>4096||result.next_cursor===cursor):result.next_cursor!==null))throw new Error('宿主返回了无效的会话列表。');
  return result;
}
export function createWorkbenchClient(rpc){
  return {
    async list({archivedOnly=false}={}){
      const rows=[],params=archivedOnly?{archived_only:true}:{};
      for(;;){
        const result=await rpc.host('workbench.list',{...params});
        if(!Array.isArray(result?.workspaces))throw new Error('宿主返回了无效的工作区列表。');
        for(const row of result.workspaces)rows.push(checkedWorkspace(row));
        if(result.next_after==null)return rows;
        const after=workspaceId(result.next_after);
        if(!after||after!==rows.at(-1)?.id||(params.after&&after<=params.after))throw Error('工作区列表游标无效。');
        params.after=after;
      }
    },
    async restore(row){
      const opened=await this.open(row.id);
      if(!isArchivedWorkspace(opened)||opened.revision!==row.revision)throw Error('归档状态已变化，请重新加载。');
      // The persisted workspace UUID may differ from its workbench route.
      const current=(await rpc.callAt(row.id,'workspace.get'))?.workspace;
      const id=workspaceId(current?.workspace_id);
      if(!id||current.lifecycle!=='archived'||current.revision!==row.revision)throw Error('归档状态已变化，请重新加载。');
      const operation=operationId();
      const result=await rpc.callAt(row.id,'workspace.restore',{
        workspace_id:id,expected_revision:row.revision,operation_id:operation,confirm:true,
      });
      if(result?.operation_id!==operation||result?.workspace?.workspace_id!==id||result.workspace.lifecycle!=='active')
        throw Error('恢复回执不匹配，请重新加载。');
    },
    async deleteArchived(row){
      const result=await rpc.host('workbench.delete',{workspace_id:row.id,expected_revision:row.revision,confirm:true},65000);
      if(result?.workspace_id!==row.id||result.cleaned!==true)throw Error('删除回执不匹配，请重新加载。');
      return result;
    },
    async browse(directory){
      const r=await rpc.host('workbench.browse',directory==null?{}:{directory});
      if(!r||!(r.current===null||typeof r.current==='string')||!(r.parent===null||typeof r.parent==='string')||!Array.isArray(r.directories)||r.directories.some(x=>!x||typeof x.path!=='string'||typeof x.name!=='string'))throw new Error('宿主返回了无效的目录列表。');
      return r;
    },
    async add(directory){const r=await rpc.host('workbench.add',{directory},65000),row=checkedWorkspace(r?.workspace);if(!validConnection(row))throw new Error('工作区尚未就绪。');return row;},
    async sshConfig(){
      return rpc.host('workbench.ssh.config',{},10000);
    },
    async sshProbe(target,trustHostKeySha256){
      const params={target,...(trustHostKeySha256?{trust_host_key_sha256:trustHostKeySha256}:{})};
      return rpc.host('workbench.ssh.probe',params,45000);
    },
    async sshBrowse(target,directory,trustHostKeySha256){
      const params={target,...(directory?{directory}:{}),...(trustHostKeySha256?{trust_host_key_sha256:trustHostKeySha256}:{})};
      const r=await rpc.host('workbench.ssh.browse',params,40000);
      if(!r||typeof r.current!=='string'||!(r.parent===null||r.parent===undefined||typeof r.parent==='string')||!Array.isArray(r.directories)||r.directories.some(x=>!x||typeof x.path!=='string'||typeof x.name!=='string'))throw new Error('宿主返回了无效的远端目录列表。');
      return r;
    },
    async sshInstallHelper(target,trustHostKeySha256){
      const params={target,confirm_install:true,...(trustHostKeySha256?{trust_host_key_sha256:trustHostKeySha256}:{})};
      return rpc.host('workbench.ssh.install_helper',params,140000);
    },
    async sshInstallHelperForWorkspace(id,trustHostKeySha256){
      const workspace_id=workspaceId(id);if(!workspace_id)throw new Error(MISSING_WORKSPACE_ID);
      const params={workspace_id,confirm_install:true,...(trustHostKeySha256?{trust_host_key_sha256:trustHostKeySha256}:{})};
      return rpc.host('workbench.ssh.install_helper',params,140000);
    },
    async addSsh(target){const r=await rpc.host('workbench.add_ssh',target,65000),row=checkedWorkspace(r?.workspace);if(!validConnection(row))throw new Error('工作区尚未就绪。');return row;},
    async sshReconnect(id){
      const workspace_id=workspaceId(id);if(!workspace_id)throw new Error(MISSING_WORKSPACE_ID);
      return rpc.host('workbench.ssh.reconnect',{workspace_id},50000);
    },
    async open(id){
      const workspace_id=workspaceId(id);if(!workspace_id)throw new Error(MISSING_WORKSPACE_ID);
      const r=await rpc.host('workbench.open',{workspace_id},65000),row=checkedWorkspace(r?.workspace,workspace_id);
      if(!validConnection(row))throw new Error('工作区尚未就绪。');return row;
    },
    async directorySessions(id,lifecycle,cursor){
      const workspace_id=workspaceId(id);if(!workspace_id)throw new Error(MISSING_WORKSPACE_ID);
      try{
        const result=await rpc.host('workbench.sessions.page',{workspace_id,lifecycle,limit:50,...(cursor?{cursor}:{})});
        return {...checkedSessionPage(result,cursor),workspace:checkedWorkspace(result.workspace,workspace_id)};
      }catch(error){
        // An older host, or this particular directory's unopened legacy store.
        if(!error?.status&&(error?.code===-32601||(error?.code===-32012&&error.data?.reason==='session_catalog_requires_open')))return null;
        throw error;
      }
    },
    async sessions(id,lifecycle,cursor){
      return checkedSessionPage(await rpc.callAt(id,'session.list.page',{lifecycle,limit:50,...(cursor?{cursor}:{})}),cursor);
    },
    async activity(id){
      const result=await rpc.callAt(id,'workspace.get',{},5000);
      const runningIds=result?.running_session_ids??[]; // Older workers don't publish run activity.
      const pendingApprovalIds=result?.pending_approval_session_ids??[];
      // The host verifies the worker's identity. Migrated routes can have a
      // different UUID from the worker's persistent workspace UUID.
      if(!workspaceId(result?.workspace?.workspace_id)||!Array.isArray(runningIds)||runningIds.some(value=>!workspaceId(value))
        ||!Array.isArray(pendingApprovalIds)||pendingApprovalIds.some(value=>!workspaceId(value)))throw new Error('宿主返回了无效的运行状态。');
      const connState=result?.workspace?.connection_state;
      const validConn=connState==='connected'||connState==='connecting'||connState==='disconnected'?connState:null;
      const remoteState=typeof result?.workspace?.remote_state==='string'&&result.workspace.remote_state?result.workspace.remote_state:null;
      const remoteDetail=typeof result?.workspace?.remote_detail==='string'&&result.workspace.remote_detail?result.workspace.remote_detail:null;
      return {
        running:new Set(runningIds.map(workspaceId)),
        pendingApproval:new Set(pendingApprovalIds.map(workspaceId)),
        ...(validConn?{connectionState:validConn}:{}),
        ...(remoteState?{remoteState}:{}),
        ...(remoteDetail?{remoteDetail}:{}),
      };
    },
    async create(row,operation,title){
      const name=typeof title==='string'?title.trim().slice(0,200):'';
      const session=await rpc.callAt(row.id,'session.create',{operation_id:operation,...(name?{title:name}:{})});
      if(!workspaceId(session?.id))throw new Error('宿主返回了无效的会话。');
      return session;
    },
    async forkSession(row,source,operation){
      const session=await rpc.callAt(row.id,'session.fork',{session_id:source,operation_id:operation});
      if(!workspaceId(session?.id))throw new Error('宿主返回了无效的会话。');
      return session;
    },
    async verifySession(row,session){
      const id=workspaceId(session),value=id&&await rpc.callAt(row.id,'session.get',{session_id:id});
      if(workspaceId(value?.id)!==id||!id)throw new Error('指定会话不属于这个工作区，或已不可访问。');
      return value;
    },
    async archiveSession(workspace,session,operation){
      const wid=workspaceId(workspace),sid=workspaceId(session);
      if(!wid||!sid)throw new Error(MISSING_WORKSPACE_ID);
      return rpc.callAt(wid,'session.archive',{session_id:sid,operation_id:operation});
    },
    async stopSession(workspace,session,mode='immediate'){
      const wid=workspaceId(workspace),sid=workspaceId(session);
      if(!wid||!sid)throw new Error(MISSING_WORKSPACE_ID);
      return rpc.callAt(wid,'session.stop',{session_id:sid,mode});
    },
  };
}

// One scrollable popup for both kinds of sidebar names. Keep it outside the
// sidebar's scrollport so its full text isn't clipped by the navigation pane.
function createNameTooltip(doc,clock){
  const panel=doc.createElement('div'),content=doc.createElement('div');
  panel.className='workbench-name-tooltip';content.className='workbench-name-tooltip-text';
  panel.hidden=true;panel.setAttribute('aria-hidden','true');panel.append(content);
  // The unclipped DOM text is already the accessible label of the source.
  let target=null,leaveTimer,resize;
  const clipped=label=>label.clientWidth>0&&label.scrollWidth>label.clientWidth+1;
  function close(){
    clock.clearTimeout(leaveTimer);resize?.disconnect();
    target=null;panel.hidden=true;
  }
  function position(){
    if(!target)return;
    const {label}=target;
    if(!clipped(label)){close();return;}
    const bounds=label.getBoundingClientRect(),rail=doc.getElementById('session-sidebar').getBoundingClientRect();
    if(bounds.bottom<=rail.top||bounds.top>=rail.bottom){close();return;}
    if(content.textContent!==label.textContent){content.textContent=label.textContent;content.scrollTop=0;}
    const {clientWidth:width,clientHeight:height}=doc.documentElement;
    // Short name hints must not intercept clicks on the next session.
    panel.style.pointerEvents=content.scrollHeight>content.clientHeight?'auto':'none';
    const box=panel.getBoundingClientRect(),edge=8;
    const boxWidth=panel.offsetWidth||box.width,boxHeight=panel.offsetHeight||box.height;
    // No hover gap between the source and panel. Flip upward near the bottom.
    const top=bounds.bottom+boxHeight<=height-edge?bounds.bottom:bounds.top-boxHeight;
    panel.style.left=Math.round(Math.max(edge,Math.min(bounds.left,width-boxWidth-edge)))+'px';
    panel.style.top=Math.round(Math.max(edge,Math.min(top,height-boxHeight-edge)))+'px';
  }
  function show(trigger,label){
    if(!clipped(label))return;
    clock.clearTimeout(leaveTimer);
    if(!panel.isConnected)doc.body.append(panel);
    if(target?.label!==label){
      resize?.disconnect();
      target={trigger,label};content.scrollTop=0;
      resize??=new doc.defaultView.ResizeObserver(position);
      resize.observe(label);
    }
    panel.hidden=false;position();
  }
  function leave(){
    if(!target)return;
    clock.clearTimeout(leaveTimer);
    leaveTimer=clock.setTimeout(()=>{
      if(target&&!target.trigger.matches(':hover, :focus-visible')&&!panel.matches(':hover'))close();
    },150);
  }
  function bind(trigger,label){
    trigger.addEventListener('pointerenter',event=>{if(event.pointerType!=='touch')show(trigger,label);});
    trigger.addEventListener('pointerleave',leave);
    trigger.addEventListener('focus',()=>{if(trigger.matches(':focus-visible'))show(trigger,label);});
    trigger.addEventListener('blur',leave);
    trigger.addEventListener('keydown',event=>{
      if(target?.trigger!==trigger||content.scrollHeight<=content.clientHeight)return;
      const delta={ArrowDown:24,ArrowUp:-24,PageDown:content.clientHeight,PageUp:-content.clientHeight};
      if(!Object.hasOwn(delta,event.key))return;
      event.preventDefault();content.scrollTop+=delta[event.key];
    });
  }
  panel.addEventListener('pointerleave',leave);
  doc.addEventListener('scroll',event=>{if(event.target!==content)position();},true);
  doc.defaultView.addEventListener('resize',position);
  doc.addEventListener('keydown',event=>{
    if(target&&event.key==='Escape'){event.preventDefault();close();}
  },true);
  return {bind,close,position};
}

export function createWorkbenchView({document:doc=globalThis.document,client,onSelect,beginSessionOpen=null,beforeSelect=()=>{},beforeCreate=()=>undefined,onError=()=>{},live,newOperation=operationId,defaultTitle=()=>'',onSessionsChange=()=>{},onSessionArchive=null,onSessionStop=null,onSessionFixTitle=null,isSessionRunning=null,isSessionPendingApproval=null,clock=globalThis,now=()=>Date.now(),storage=browserTabStorage()}){
  const $=id=>doc.getElementById(id);
  const dialog=$('workbench-directory-dialog'),pathInput=$('workbench-directory-path');
  const currentLabel=$('workbench-current'),tooltip=createNameTooltip(doc,clock);
  let currentName=null,currentSuffix=null,activityTimer=null,timeTimer=null;
  // WDA-005: the picker already restores its own trigger on close, so only the
  // Tab/Shift+Tab boundary is generic here.
  bindDialogFocusTrap(dialog,{document:doc});
  let folder=null,origin=null,manageTrigger=null,browseGeneration=0,scopeGeneration=0,browsing=false,selecting=false,selectionPass=0,pickerSelecting=false,selected=null,sessionId=null,rows=[];
  let inFlightLoads=0,listPass=0,menuState=null;
  // Per-tab expand state: a fresh browser session starts with every workspace
  // collapsed, while a refresh keeps whatever the operator left open.
  const COLLAPSED_KEY='pa.workbench.collapsed.v1';
  function readCollapsed(){
    try{
      const data=JSON.parse(storage.getItem(COLLAPSED_KEY));
      if(!data||data.version!==1||!data.workspaces||typeof data.workspaces!=='object'||Array.isArray(data.workspaces))return {};
      const out={};
      for(const [id,value] of Object.entries(data.workspaces))if(workspaceId(id)&&typeof value==='boolean')out[id]=value;
      return out;
    }catch{return {};}
  }
  const collapsedByWorkspace=readCollapsed();
  function persistCollapsed(){
    try{storage.setItem(COLLAPSED_KEY,JSON.stringify({version:1,workspaces:collapsedByWorkspace}));}catch{/* storage disabled */}
  }
  const sessionMenu=doc.createElement('div');
  sessionMenu.className='app-menu workbench-session-menu';
  sessionMenu.setAttribute('role','menu');
  sessionMenu.setAttribute('aria-label','会话操作');
  sessionMenu.hidden=true;
  const menuFixTitle=button('修改标题');menuFixTitle.setAttribute('role','menuitem');menuFixTitle.dataset.sessionAction='fix-title';
  const menuFork=button('分叉会话');menuFork.setAttribute('role','menuitem');menuFork.dataset.sessionAction='fork';
  const menuCopyId=button('','复制会话 ID');menuCopyId.setAttribute('role','menuitem');menuCopyId.dataset.sessionAction='copy-id';
  const menuCopyLabel=doc.createElement('span');menuCopyLabel.textContent='复制会话 ID';
  const menuCopyHint=doc.createElement('span');menuCopyHint.className='workbench-session-id-hint';
  menuCopyId.append(menuCopyLabel,menuCopyHint);
  const menuArchive=button('归档');menuArchive.setAttribute('role','menuitem');menuArchive.dataset.sessionAction='archive';
  const menuStop=button('停止');menuStop.setAttribute('role','menuitem');menuStop.dataset.sessionAction='stop';
  sessionMenu.append(menuFixTitle,menuFork,menuCopyId,menuArchive,menuStop);
  function sessionPendingApproval(branch,id){
    return branch.pendingApprovalSessions.has(id)||!!isSessionPendingApproval?.(branch.item.id,id);
  }
  function workspacePendingApproval(branch){
    return branch.pendingApprovalSessions.size>0
      ||(branch.item.id===selected?.id&&!!sessionId&&!!isSessionPendingApproval?.(branch.item.id,sessionId));
  }
  function sessionRunning(branch,id){
    // Older workers do not publish workspace activity, so keep the local run
    // signal as a fallback. Its owner must ask for a repaint when that local
    // signal changes; otherwise a cleared run can leave a stale spinner.
    return branch.runningSessions.has(id)||!!isSessionRunning?.(branch.item.id,id);
  }
  function workspaceRunning(branch){
    return branch.runningSessions.size>0
      ||(branch.item.id===selected?.id&&!!sessionId&&!!isSessionRunning?.(branch.item.id,sessionId));
  }
  function refreshSessionStatus(){for(const branch of branches.values())mark(branch);markCurrent();}
  function noteSessionActivity(workspaceId,session){
    if(!workspaceId||!session?.id)return;
    const branch=branches.get(workspaceId);
    const existing=branch?.sessions.get(session.id);
    if(!existing)return;
    const nextStamp=session.updated_at??session.created_at;
    const stampChanged=!!nextStamp&&existing.updated_at!==nextStamp;
    const titleChanged=typeof session.title==='string'&&session.title!==existing.title;
    if(!stampChanged&&!titleChanged)return;
    const updated={...existing,...(stampChanged?{updated_at:nextStamp}:{}),...(titleChanged?{title:session.title}:{})};
    branch.sessions.set(session.id,updated);
    if(branch.activeSessions.length){
      branch.activeSessions=branch.activeSessions.map(item=>item.id===session.id?updated:item);
    }
    const entry=branch.sessionButtons.get(session.id);
    if(entry&&stampChanged)setSessionTime(entry.time,updated);
    if(titleChanged){
      if(filterQuery.trim()){applyBranchFilter(branch);syncEmptyState();}
      mark(branch);
    }
  }
  function setSessionTime(time,session){
    if(!time)return;
    const stamp=session?.updated_at??session?.created_at;
    const label=formatRelativeTime(stamp,now()),full=formatLocalTime(stamp);
    if(!label||!full){time.hidden=true;time.textContent='';time.removeAttribute?.('title');time.removeAttribute?.('aria-label');time.removeAttribute?.('datetime');return;}
    time.hidden=false;
    if(time.textContent!==label)time.textContent=label;
    const description='最后活动：'+full;
    if(time.title!==description)time.title=description;
    if(time.getAttribute?.('aria-label')!==description)time.setAttribute('aria-label',description);
    if(time.getAttribute?.('datetime')!==stamp)time.setAttribute('datetime',stamp);
  }
  function refreshSessionTimes(){
    if(doc.hidden)return;
    for(const branch of branches.values()){
      for(const [id,{time}] of branch.sessionButtons)setSessionTime(time,branch.sessions.get(id));
    }
  }
  function closeSessionMenu({restoreFocus=false}={}){
    if(!menuState)return;
    const prev=menuState.trigger;
    prev?.setAttribute('aria-expanded','false');
    menuState=null;sessionMenu.hidden=true;
    if(restoreFocus)prev?.focus?.();
  }
  function syncSessionMenu(){
    if(!menuState)return;
    const {branch,id}=menuState;
    if(!branch.sessions.has(id)){closeSessionMenu();return;}
    menuCopyId.title=id;menuCopyHint.textContent=id.slice(0,8)+'…';
    const archived=branch.lifecycle==='archived'||isArchivedWorkspace(branch.item);
    const isCurrent=branch.item.id===selected?.id;
    menuFixTitle.disabled=archived||!isCurrent||pickerSelecting||menuState.busy||!onSessionFixTitle;
    menuFixTitle.title=archived?'会话已归档':(!isCurrent?'请先切换到此工作区再修改标题':'修改会话标题');
    menuFork.disabled=isArchivedWorkspace(branch.item)||selecting||menuState.busy;
    menuFork.title=isArchivedWorkspace(branch.item)?'请先恢复工作区':'从最近一条完整的助手回复分叉';
    menuArchive.textContent=archived?'已归档':'归档';
    menuArchive.disabled=archived||pickerSelecting||menuState.busy;
    menuArchive.title=archived?'会话已归档':'归档此会话';
    const running=sessionRunning(branch,id)||sessionPendingApproval(branch,id);
    menuStop.disabled=!running||pickerSelecting||menuState.busy;
    menuStop.className=running?'danger':'';
    menuStop.title=running?'停止当前运行':'已停止';
  }
  function positionSessionMenu(){
    if(!menuState||sessionMenu.hidden)return;
    const r=menuState.trigger.getBoundingClientRect?.();
    if(!r)return;
    const w=doc.documentElement?.clientWidth??1024,h=doc.documentElement?.clientHeight??768;
    sessionMenu.style.right='auto';
    sessionMenu.style.bottom='auto';
    const box=sessionMenu.getBoundingClientRect?.()??{width:200,height:112};
    const rawWidth=sessionMenu.offsetWidth||box.width||200;
    const rawHeight=sessionMenu.offsetHeight||box.height||112;
    const menuWidth=Math.min(rawWidth,Math.max(160,w-16));
    const gap=4,edge=8;
    const left=Math.round(Math.max(edge,Math.min(r.right-menuWidth,w-menuWidth-edge)));
    const top=Math.round(r.bottom+gap+rawHeight<=h-edge?r.bottom+gap:Math.max(edge,r.top-rawHeight-gap));
    sessionMenu.style.left=left+'px';
    sessionMenu.style.top=top+'px';
  }
  function copyText(value){
    const clip=doc.defaultView?.navigator?.clipboard;
    if(typeof clip?.writeText==='function'){
      return clip.writeText(value).then(()=>true,()=>false);
    }
    try{
      const area=doc.createElement('textarea');
      area.value=value;area.setAttribute('readonly','');
      area.style.position='fixed';area.style.top='0';area.style.left='-9999px';area.style.opacity='0';
      doc.body?.append(area);area.focus?.({preventScroll:true});area.select?.();
      const ok=!!doc.execCommand?.('copy');area.remove?.();
      return Promise.resolve(ok);
    }catch{return Promise.resolve(false);}
  }
  function openSessionMenu(branch,id,trigger){
    if(menuState&&menuState.branch===branch&&menuState.id===id){closeSessionMenu({restoreFocus:true});return;}
    closeSessionMenu();tooltip.close();
    if(!sessionMenu.isConnected)doc.body?.append(sessionMenu);
    menuState={branch,id,trigger,busy:false};
    trigger.setAttribute('aria-expanded','true');
    syncSessionMenu();sessionMenu.hidden=false;positionSessionMenu();
  }
  menuFixTitle.onclick=()=>{
    if(!menuState||menuFixTitle.disabled)return;
    const {branch,id}=menuState, session=branch.sessions.get(id);
    closeSessionMenu({restoreFocus:true});
    onSessionFixTitle?.(branch.item.id,id,session);
  };
  menuFork.onclick=()=>{
    if(!menuState||menuFork.disabled)return;
    const {branch,id}=menuState,workspaceId=branch.item.id;
    closeSessionMenu({restoreFocus:true});
    return run(()=>open(workspaceId),null,{create:true,forkFrom:id,workspaceId});
  };
  menuCopyId.onclick=()=>{
    if(!menuState)return;
    const id=menuState.id;
    closeSessionMenu({restoreFocus:true});
    void copyText(id).then(ok=>message(ok?'已复制会话 ID：'+id:'会话 ID：'+id,false,{autoClear:ok}));
  };
  menuArchive.onclick=async()=>{
    if(!menuState||menuArchive.disabled)return;
    const activeMenu=menuState;
    const {branch,id}=activeMenu;
    activeMenu.busy=true;syncSessionMenu();
    try{
      if(branch.item.id===selected?.id&&id===sessionId&&onSessionArchive){
        await onSessionArchive(branch.item.id,id);
      }else{
        if(!branch.ready)await open(branch.item.id);
        await client.archiveSession(branch.item.id,id,newOperation());
        message('已归档会话',false,{autoClear:true});
      }
      if(menuState===activeMenu)closeSessionMenu();
      void load(branch,{force:true});
    }catch(error){
      activeMenu.busy=false;
      if(menuState===activeMenu)syncSessionMenu();
      message('归档失败：'+note(error),true);onError(error);
    }
  };
  menuStop.onclick=async()=>{
    if(!menuState||menuStop.disabled)return;
    const activeMenu=menuState;
    const {branch,id}=activeMenu;
    activeMenu.busy=true;syncSessionMenu();
    try{
      if(branch.item.id===selected?.id&&id===sessionId&&onSessionStop){
        await onSessionStop(branch.item.id,id);
      }else{
        if(!branch.ready)await open(branch.item.id);
        await client.stopSession(branch.item.id,id,'immediate');
        message('已发送停止请求',false,{autoClear:true});
      }
      if(menuState===activeMenu)closeSessionMenu();
      void refreshActivity();
    }catch(error){
      activeMenu.busy=false;
      if(menuState===activeMenu)syncSessionMenu();
      message('停止失败：'+note(error),true);onError(error);
    }
  };
  doc.addEventListener('click',event=>{
    if(!menuState)return;
    if(!sessionMenu.contains?.(event.target)&&!menuState.trigger.contains?.(event.target))closeSessionMenu();
  });
  doc.addEventListener('keydown',event=>{
    if(!menuState)return;
    if(event.key==='Escape'){event.preventDefault();event.stopPropagation();closeSessionMenu({restoreFocus:true});}
  },true);
  doc.addEventListener('scroll',()=>{if(menuState)positionSessionMenu();},true);
  doc.defaultView?.addEventListener?.('resize',()=>{if(menuState)positionSessionMenu();});
  // Global registry scope: the left rail lists active workspaces and can filter
  // them by name/path/ID; archived workspaces stay in Settings (WDA-006).
  let filterQuery='';
  const branches=new Map(),pendingLoads=new Map(),createOperations=new Map(),opening=new Map(),connPollTimers=new Map();
  function clearConnPoll(id){
    const timer=connPollTimers.get(id);
    if(timer!=null){clock.clearTimeout(timer);connPollTimers.delete(id);}
  }
  function scheduleConnPoll(id,delayMs=1500){
    if(!live()||doc.hidden||connPollTimers.has(id))return;
    connPollTimers.set(id,clock.setTimeout(()=>{
      connPollTimers.delete(id);
      refreshActivity(id);
    },delayMs));
  }
  function applyBranchRow(branch,row){
    branch.item=row;
    rows=rows.map(item=>item.id===row.id?row:item);
  }
  function remoteConnectionState(branch){
    const item=branch.item;
    if(item.location!=='remote')return null;
    if(branch.connecting||item.status==='starting')return 'connecting';
    const raw=item.connection_state;
    if(raw==='connected'||raw==='connecting'||raw==='disconnected')return raw;
    return item.status==='ready'?'connected':'disconnected';
  }
  function needsHelperInstall(state){
    return state==='helper_missing'||state==='helper_version_mismatch'||state==='helper_upgrade_required';
  }
  function filterButtonHidden(branch){
    return (!branch.loaded&&!branch.error)||branch.missingDir||branch.needsOpen;
  }
  function open(id){
    const existing=opening.get(id);if(existing)return existing;
    const branch=branches.get(id);
    const connPass=branch?++branch.connPass:0;
    if(branch){branch.connecting=true;mark(branch);}
    const request=Promise.resolve(client.open(id)).then(row=>{
      if(branch&&branches.get(id)===branch&&opening.get(id)===request&&branch.connPass===connPass){
        branch.connecting=false;
        branch.opened=row;
        if(row.connection_state==='connected'){branch.remoteState=null;branch.remoteDetail=null;}
        applyBranchRow(branch,row);
        if(row.connection_state==='connecting'&&row.status==='ready'&&!isArchivedWorkspace(row)){
          branch.ready=true;
          scheduleConnPoll(id,1200);
        }
        mark(branch);
      }
      return row;
    },error=>{
      if(branch&&branches.get(id)===branch&&opening.get(id)===request&&branch.connPass===connPass){
        branch.connecting=false;
        if(branch.item.location==='remote'||branch.item.location==='local'||branch.item.connection_state){
          applyBranchRow(branch,{...branch.item,connection_state:'disconnected'});
        }
        mark(branch);
      }
      throw error;
    }).finally(()=>{if(opening.get(id)===request)opening.delete(id);});
    opening.set(id,request);return request;
  }
  async function reconnectRemote(branch){
    if(!branch||branch.item.location!=='remote')return false;
    const id=branch.item.id;
    if(!live()||branches.get(id)!==branch||branch.connecting||branch.installingHelper||typeof client.sshReconnect!=='function')return false;
    const connPass=++branch.connPass;
    clearConnPoll(id);
    branch.connecting=true;
    applyBranchRow(branch,{...branch.item,connection_state:'connecting'});
    mark(branch);
    try{
      const res=await client.sshReconnect(id);
      if(!live()||branches.get(id)!==branch||branch.connPass!==connPass)return false;
      const ok=res?.reconnected===true;
      branch.connecting=false;
      if(ok){
        const nextRow={...branch.item,status:'ready',connection_state:'connected'};
        branch.remoteState=null;
        branch.remoteDetail=null;
        branch.needsOpen=false;
        applyBranchRow(branch,nextRow);
        branch.opened=nextRow;
        noteReady(branch,nextRow);
        showSessions(branch);
        message('');
        load(branch,{force:true,opened:nextRow});
      }else{
        const nextState=typeof res?.state==='string'&&res.state?res.state:null;
        const nextDetail=typeof res?.detail==='string'&&res.detail?res.detail:null;
        branch.remoteState=nextState;
        branch.remoteDetail=nextDetail;
        applyBranchRow(branch,{...branch.item,connection_state:'disconnected'});
        showSessions(branch);
        if(needsHelperInstall(nextState)){
          const actionLabel=nextState==='helper_missing'?'安装 helper':'升级 helper';
          message(`远端 pa-helper ${nextState==='helper_missing'?'未安装':'版本不匹配'}，请点击「${actionLabel}」`+(nextDetail?'：'+nextDetail:''),true);
        }else{
          message('远端工作区暂不可达：'+(nextDetail||nextState||'未就绪'),true);
        }
      }
      return ok;
    }catch(error){
      if(live()&&branches.get(id)===branch&&branch.connPass===connPass){
        branch.connecting=false;
        applyBranchRow(branch,{...branch.item,connection_state:'disconnected'});
        showSessions(branch);
        message('重新连接失败：'+note(error),true);
        onError(error);
      }
      return false;
    }
  }
  async function installRemoteHelper(branch){
    if(!branch||branch.item.location!=='remote')return false;
    const id=branch.item.id;
    if(!live()||branches.get(id)!==branch||branch.connecting||branch.installingHelper||pickerSelecting||typeof client.sshInstallHelperForWorkspace!=='function')return false;
    const connPass=++branch.connPass;
    clearConnPoll(id);
    branch.connecting=true;
    branch.installingHelper=true;
    applyBranchRow(branch,{...branch.item,connection_state:'connecting'});
    showSessions(branch);
    message('正在上传并安装远端 pa-helper…');
    try{
      const res=await client.sshInstallHelperForWorkspace(id);
      if(!live()||branches.get(id)!==branch||branch.connPass!==connPass)return false;
      branch.connecting=false;
      branch.installingHelper=false;
      const ver=typeof res?.helper_version==='string'&&res.helper_version?res.helper_version:'';
      if(res?.reconnected===true){
        const nextRow={...branch.item,status:'ready',connection_state:'connected'};
        branch.remoteState=null;
        branch.remoteDetail=null;
        branch.needsOpen=false;
        applyBranchRow(branch,nextRow);
        branch.opened=nextRow;
        noteReady(branch,nextRow);
        showSessions(branch);
        message(`已安装并连接远端 pa-helper${ver?' '+ver:''}。`,false,{autoClear:true});
        load(branch,{force:true,opened:nextRow});
        refreshActivity();
        return true;
      }
      const reconnectState=typeof res?.reconnect_state==='string'&&res.reconnect_state?res.reconnect_state:null;
      const reconnectDetail=typeof res?.reconnect_detail==='string'&&res.reconnect_detail?res.reconnect_detail:null;
      if(reconnectState||reconnectDetail){
        branch.remoteState=reconnectState;
        branch.remoteDetail=reconnectDetail;
        applyBranchRow(branch,{...branch.item,connection_state:'disconnected'});
        showSessions(branch);
        message(`已安装 pa-helper${ver?' '+ver:''}，但重连未就绪：`+(reconnectDetail||reconnectState),true);
        return false;
      }
      if(typeof client.sshReconnect==='function'){
        message(`已安装 pa-helper${ver?' '+ver:''}，正在重新连接…`);
        return await reconnectRemote(branch);
      }
      branch.remoteState=null;
      branch.remoteDetail=null;
      applyBranchRow(branch,{...branch.item,connection_state:'disconnected'});
      showSessions(branch);
      message(`已安装 pa-helper${ver?' '+ver:''}，请点击「重新连接」。`);
      return false;
    }catch(error){
      if(live()&&branches.get(id)===branch&&branch.connPass===connPass){
        branch.connecting=false;
        branch.installingHelper=false;
        applyBranchRow(branch,{...branch.item,connection_state:'disconnected'});
        showSessions(branch);
        message('安装远端 helper 失败：'+note(error),true);
        onError(error);
      }
      return false;
    }
  }
  function message(text,error=false,{autoClear=false}={}){
    const node=$('workbench-status');
    if(!node)return;
    node.textContent=text;
    node.classList?.toggle?.('is-error',error);
    if(autoClear&&!error&&text)scheduleStatusAutoClear(node,text,undefined,STATUS_AUTO_CLEAR_MS,clock);
    else cancelStatusAutoClear(node);
  }
  function pickerMessage(text,error=false){const node=$('workbench-directory-status');node.textContent=text;node.classList.toggle('is-error',error);}
  let pickerMode='local';
  const sshState={
    busy:false,
    browsing:false,
    loadingConfig:false,
    configLoaded:false,
    configGeneration:0,
    generation:0,
    browseGeneration:0,
    hosts:[],
    keyFiles:[],
    selectedAlias:null,
    trustedFingerprint:null,
    pendingFingerprint:null,
    probeResult:null,
    connected:false,
    remoteHome:null,
    remoteFolder:null,
    mismatch:false,
  };
  function sshDom(){
    const modeSsh=$('workbench-mode-ssh');
    if(!modeSsh)return null;
    return {
      modeLocal:$('workbench-mode-local'),modeSsh,
      localPane:$('workbench-local-pane'),sshPane:$('workbench-ssh-pane'),
      presets:$('workbench-ssh-presets'),presetsEmpty:$('workbench-ssh-presets-empty'),configRefresh:$('workbench-ssh-config-refresh'),
      host:$('workbench-ssh-host'),port:$('workbench-ssh-port'),user:$('workbench-ssh-user'),id:$('workbench-ssh-id'),
      root:$('workbench-ssh-root'),rootHint:$('workbench-ssh-root-hint'),browseGo:$('workbench-ssh-browse-go'),
      authKind:$('workbench-ssh-auth-kind'),
      keyWrap:$('workbench-ssh-key-wrap'),keyPath:$('workbench-ssh-key-path'),keySelect:$('workbench-ssh-key-select'),
      passEnvWrap:$('workbench-ssh-pass-env-wrap'),passEnv:$('workbench-ssh-pass-env'),
      passwordEnvWrap:$('workbench-ssh-password-env-wrap'),passwordEnv:$('workbench-ssh-password-env'),passwordHint:$('workbench-ssh-password-hint'),
      probeCard:$('workbench-ssh-probe-card'),probeSummary:$('workbench-ssh-probe-summary'),probeFp:$('workbench-ssh-probe-fp'),
      trustBtn:$('workbench-ssh-trust'),installBtn:$('workbench-ssh-install'),
      browser:$('workbench-ssh-browser'),dirUp:$('workbench-ssh-dir-up'),dirHome:$('workbench-ssh-dir-home'),
      dirCurrent:$('workbench-ssh-dir-current'),dirList:$('workbench-ssh-dir-list'),
      probeBtn:$('workbench-ssh-probe'),confirmBtn:$('workbench-ssh-confirm'),
    };
  }
  function sanitizeConnId(raw){
    return String(raw||'').trim().replace(/[^A-Za-z0-9._:@-]+/g,'-').replace(/^[-]+|[-]+$/g,'').slice(0,128);
  }
  function normalizeKeyPathInput(raw){
    const trimmed=String(raw??'').trim();
    if(trimmed.length>=2&&((trimmed.startsWith('"')&&trimmed.endsWith('"'))||(trimmed.startsWith('\'')&&trimmed.endsWith('\'')))){
      return trimmed.slice(1,-1).trim();
    }
    return trimmed;
  }
  function pathBasename(raw){
    const parts=String(raw??'').split(/[\\/]/).filter(Boolean);
    return parts.length?parts[parts.length-1]:String(raw??'');
  }
  function buildSshTarget(ui,{allowEmptyRoot=false}={}){
    const host=(ui.host?.value??'').trim();
    const user=(ui.user?.value??'').trim();
    const rawPort=String(ui.port?.value??'22').trim();
    const port=/^\d{1,5}$/.test(rawPort)?Number(rawPort):NaN;
    const rawRoot=(ui.root?.value??'').trim();
    const remote_root=allowEmptyRoot&&!rawRoot?'/':rawRoot;
    const authKind=ui.authKind?.value==='password_env'?'password_env':'key_file';
    if(!host||/\s/.test(host))return {error:'请输入有效主机地址。'};
    if(!Number.isInteger(port)||port<1||port>65535)return {error:'端口须在 1–65535 之间。'};
    if(!user||/\s/.test(user))return {error:'请输入有效用户名。'};
    if(!remote_root.startsWith('/')||remote_root.split('/').includes('..'))return {error:'远端目录须为不含 .. 的绝对路径。'};
    const connection_id=sanitizeConnId(ui.id?.value||`${user}@${host}:${port}`);
    if(!connection_id)return {error:'请输入有效连接 ID。'};
    let auth;
    if(authKind==='password_env'){
      const env=(ui.passwordEnv?.value??'').trim();
      if(!/^[A-Za-z_][A-Za-z0-9_]*$/.test(env))return {error:'密码环境变量名无效（密码模式必须使用环境变量）。'};
      auth={kind:'password_env',env};
    }else{
      const path=normalizeKeyPathInput(ui.keyPath?.value);
      const passEnv=(ui.passEnv?.value??'').trim();
      if(!path)return {error:'请指定私钥文件路径。'};
      if(passEnv&&!/^[A-Za-z_][A-Za-z0-9_]*$/.test(passEnv))return {error:'口令环境变量名无效。'};
      auth={kind:'key_file',path,...(passEnv?{passphrase_env:passEnv}:{})};
    }
    return {target:{connection_id,host,port,username:user,remote_root,auth}};
  }
  function syncSshAuthVisibility(ui){
    if(!ui)return;
    const isPassword=ui.authKind?.value==='password_env';
    if(ui.keyWrap)ui.keyWrap.hidden=isPassword;
    if(ui.passEnvWrap)ui.passEnvWrap.hidden=isPassword;
    if(ui.passwordEnvWrap)ui.passwordEnvWrap.hidden=!isPassword;
    if(ui.passwordHint)ui.passwordHint.hidden=!isPassword;
  }
  function syncSshKeySelect(ui){
    if(!ui?.keySelect)return;
    const current=normalizeKeyPathInput(ui.keyPath?.value);
    const matched=sshState.keyFiles.find(item=>item===current);
    ui.keySelect.value=matched??'';
  }
  function renderSshPresets(ui){
    if(!ui?.presets)return;
    const hosts=sshState.hosts;
    if(hosts.length===0){
      ui.presets.replaceChildren();
      ui.presets.hidden=true;
      if(ui.presetsEmpty){
        ui.presetsEmpty.hidden=false;
        ui.presetsEmpty.textContent=sshState.loadingConfig?'正在读取 ~/.ssh/config…':'未在 ~/.ssh/config 中发现主机配置，可直接手动填写。';
      }
      return;
    }
    ui.presets.hidden=false;
    if(ui.presetsEmpty)ui.presetsEmpty.hidden=true;
    ui.presets.replaceChildren(...hosts.map(preset=>{
      const btn=doc.createElement('button');
      btn.type='button';
      btn.className='workbench-ssh-preset';
      btn.setAttribute('role','option');
      btn.setAttribute('aria-selected',String(sshState.selectedAlias===preset.alias));
      btn.dataset.sshAlias=preset.alias;
      const endpoint=`${preset.username?preset.username+'@':''}${preset.host}${preset.port&&preset.port!==22?':'+preset.port:''}`;
      btn.title=preset.identity_file?`${preset.alias} (${endpoint}) · ${preset.identity_file}`:`${preset.alias} (${endpoint})`;
      const aliasEl=doc.createElement('span');
      aliasEl.className='workbench-ssh-preset-alias';
      aliasEl.textContent=preset.alias;
      const metaEl=doc.createElement('span');
      metaEl.className='workbench-ssh-preset-meta';
      metaEl.textContent=endpoint;
      btn.append(aliasEl,metaEl);
      btn.onclick=()=>applySshPreset(ui,preset);
      return btn;
    }));
  }
  function renderSshKeyOptions(ui){
    if(!ui?.keySelect)return;
    if(!sshState.keyFiles.length){
      ui.keySelect.replaceChildren();
      ui.keySelect.hidden=true;
      return;
    }
    const placeholder=doc.createElement('option');
    placeholder.value='';
    placeholder.textContent='从 ~/.ssh 选择私钥…';
    const options=[placeholder,...sshState.keyFiles.map(filePath=>{
      const opt=doc.createElement('option');
      opt.value=filePath;
      opt.textContent=pathBasename(filePath);
      opt.title=filePath;
      return opt;
    })];
    ui.keySelect.replaceChildren(...options);
    ui.keySelect.hidden=false;
    syncSshKeySelect(ui);
  }
  function applySshPreset(ui,preset){
    if(!ui||!preset)return;
    sshState.selectedAlias=preset.alias;
    if(ui.host)ui.host.value=preset.host??'';
    if(ui.port)ui.port.value=String(preset.port??22);
    if(ui.user)ui.user.value=preset.username??'';
    if(ui.id)ui.id.value=preset.alias??'';
    if(ui.root)ui.root.value='';
    if(ui.authKind)ui.authKind.value='key_file';
    if(ui.keyPath)ui.keyPath.value=preset.identity_file??'';
    if(ui.passEnv)ui.passEnv.value='';
    if(ui.passwordEnv)ui.passwordEnv.value='';
    renderSshPresets(ui);
    syncSshAuthVisibility(ui);
    syncSshKeySelect(ui);
    resetSshProbe(ui);
    pickerMessage('');
    busy();
  }
  async function loadSshConfig(ui,{force=false}={}){
    if(!ui||typeof client.sshConfig!=='function')return;
    if(!force&&(sshState.configLoaded||sshState.loadingConfig))return;
    const gen=++sshState.configGeneration;
    sshState.loadingConfig=true;
    renderSshPresets(ui);
    busy();
    try{
      const result=await client.sshConfig();
      if(gen!==sshState.configGeneration||!dialog.open||!live())return;
      sshState.hosts=Array.isArray(result?.hosts)?result.hosts.filter(h=>h&&typeof h.alias==='string'&&typeof h.host==='string'):[];
      sshState.keyFiles=Array.isArray(result?.key_files)?result.key_files.filter(p=>typeof p==='string'&&p.length>0):[];
      sshState.configLoaded=true;
      sshState.loadingConfig=false;
      renderSshPresets(ui);
      renderSshKeyOptions(ui);
    }catch{
      if(gen!==sshState.configGeneration||!dialog.open||!live())return;
      sshState.hosts=[];
      sshState.keyFiles=[];
      sshState.loadingConfig=false;
      renderSshPresets(ui);
      renderSshKeyOptions(ui);
    }finally{
      if(gen===sshState.configGeneration){sshState.loadingConfig=false;busy();}
    }
  }
  function resetSshBrowser(ui){
    sshState.browseGeneration++;
    sshState.browsing=false;
    sshState.remoteFolder=null;
    if(ui?.browser)ui.browser.hidden=true;
    if(ui?.browseGo)ui.browseGo.hidden=true;
    if(ui?.dirUp)ui.dirUp.disabled=true;
    if(ui?.dirHome)ui.dirHome.hidden=true;
    if(ui?.dirCurrent)ui.dirCurrent.textContent='/';
    if(ui?.dirList)ui.dirList.replaceChildren();
    if(ui?.rootHint)ui.rootHint.textContent='测通后可浏览选择，也可手动填写';
  }
  function resetSshProbe(ui){
    sshState.generation++;
    sshState.busy=false;
    sshState.trustedFingerprint=null;
    sshState.pendingFingerprint=null;
    sshState.probeResult=null;
    sshState.connected=false;
    sshState.remoteHome=null;
    sshState.mismatch=false;
    if(ui?.probeCard){
      ui.probeCard.hidden=true;
      ui.probeCard.classList?.toggle?.('is-error',false);
      ui.probeCard.classList?.toggle?.('is-ready',false);
    }
    if(ui?.probeSummary)ui.probeSummary.textContent='';
    if(ui?.probeFp){ui.probeFp.hidden=true;ui.probeFp.textContent='';}
    if(ui?.trustBtn)ui.trustBtn.hidden=true;
    if(ui?.installBtn)ui.installBtn.hidden=true;
    resetSshBrowser(ui);
  }
  const hostKeyFp=hk=>hk?.sha256_fingerprint??hk?.sha256??null;
  const hostKeyExpected=(hk,data)=>hk?.expected_fingerprint??data?.expected_sha256??null;
  function renderSshProbe(ui,res,err){
    if(!ui?.probeCard)return;
    ui.probeCard.hidden=false;
    ui.probeCard.classList?.toggle?.('is-error',false);
    ui.probeCard.classList?.toggle?.('is-ready',false);
    if(ui.trustBtn)ui.trustBtn.hidden=true;
    if(ui.installBtn)ui.installBtn.hidden=true;
    if(ui.probeFp){ui.probeFp.hidden=true;ui.probeFp.textContent='';}
    if(err){
      const code=err?.data?.code;
      const hk=err?.data?.host_key;
      const fp=hostKeyFp(hk);
      if(code==='host_key_untrusted'&&fp){
        sshState.pendingFingerprint=fp;
        sshState.mismatch=false;
        ui.probeSummary.textContent='首次连接：请核对远端主机密钥指纹';
        if(ui.probeFp){ui.probeFp.hidden=false;ui.probeFp.textContent=`${hk.algorithm??'ssh'} · ${fp}`;}
        if(ui.trustBtn)ui.trustBtn.hidden=false;
        return;
      }
      if(code==='host_key_mismatch'){
        sshState.pendingFingerprint=null;
        sshState.mismatch=true;
        ui.probeCard.classList?.toggle?.('is-error',true);
        ui.probeSummary.textContent='主机密钥不匹配，已阻断连接';
        const expected=hostKeyExpected(hk,err?.data),actual=fp??err?.data?.actual_sha256;
        if(ui.probeFp&&(expected||actual)){ui.probeFp.hidden=false;ui.probeFp.textContent=`预期 ${expected??'—'} / 实际 ${actual??'—'}`;}
        return;
      }
      ui.probeCard.classList?.toggle?.('is-error',true);
      ui.probeSummary.textContent=note(err);
      return;
    }
    const st=res?.state;
    const plat=[res?.os,res?.arch].filter(Boolean).join('/');
    const fp=hostKeyFp(res?.host_key);
    if(st==='host_key_untrusted'&&fp){
      sshState.pendingFingerprint=fp;
      sshState.mismatch=false;
      ui.probeSummary.textContent='首次连接：请核对远端主机密钥指纹';
      if(ui.probeFp){ui.probeFp.hidden=false;ui.probeFp.textContent=`${res.host_key.algorithm??'ssh'} · ${fp}`;}
      if(ui.trustBtn)ui.trustBtn.hidden=false;
      return;
    }
    if(st==='host_key_mismatch'){
      sshState.pendingFingerprint=null;
      sshState.mismatch=true;
      ui.probeCard.classList?.toggle?.('is-error',true);
      ui.probeSummary.textContent='主机密钥不匹配，已阻断连接';
      const expected=hostKeyExpected(res?.host_key,res),actual=fp;
      if(ui.probeFp&&(expected||actual)){ui.probeFp.hidden=false;ui.probeFp.textContent=`预期 ${expected??'—'} / 实际 ${actual??'—'}`;}
      return;
    }
    const formatProbeDetail=raw=>{
      if(typeof raw!=='string'||!raw.trim())return '';
      const text=raw.trim();
      if(/RTM_NEWADDR|Operation not permitted|Permission denied/i.test(text)&&/bwrap/i.test(text)){
        return `警告：远端 bwrap 沙箱自检失败（常见于 Ubuntu 24.04 AppArmor 限制非特权 userns，需为 /usr/bin/bwrap 配置 AppArmor profile），命令执行已禁用，仅文件工具可用。原始信息：${text}`;
      }
      if(/bwrap/i.test(text)&&/self-check failed/i.test(text)){
        return `警告：远端 bwrap 沙箱自检失败，命令执行已禁用，仅文件工具可用。原始信息：${text}`;
      }
      if(/lacks bubblewrap|bwrap/i.test(text)){
        return '警告：远端主机未安装 bubblewrap (bwrap)，命令执行已禁用（仅文件工具可用）。';
      }
      return text;
    };
    if(st==='ready'){
      const ver=res?.expected_helper_version??res?.installed_helper_versions?.[0]??'';
      ui.probeCard.classList?.toggle?.('is-ready',true);
      ui.probeSummary.textContent=`就绪${plat?' · '+plat:''}${ver?' · pa-helper '+ver:''}`;
      const extra=[fp?`${res.host_key.algorithm??'ssh'} · ${fp}`:'',formatProbeDetail(res?.detail)].filter(Boolean);
      if(extra.length&&ui.probeFp){ui.probeFp.hidden=false;ui.probeFp.textContent=extra.join('\n');}
      return;
    }
    if(res?.install_confirmation_required){
      const label=(st==='helper_version_mismatch'||st==='helper_upgrade_required')?'需升级 pa-helper':'缺少 pa-helper';
      ui.probeSummary.textContent=`${label}${plat?' · '+plat:''}${res?.expected_helper_version?' · 目标 '+res.expected_helper_version:''}`;
      const detailText=formatProbeDetail(res?.detail);
      if(detailText&&ui.probeFp){ui.probeFp.hidden=false;ui.probeFp.textContent=detailText;}
      if(ui.installBtn)ui.installBtn.hidden=false;
      return;
    }
    ui.probeCard.classList?.toggle?.('is-error',true);
    ui.probeSummary.textContent=res?.detail||`状态：${st??'不可用'}`;
  }
  function setPickerMode(mode){
    const ui=sshDom();
    pickerMode=ui&&mode==='ssh'?'ssh':'local';
    if(pickerMode==='local'){
      sshState.browseGeneration++;
      sshState.browsing=false;
    }
    if(ui){
      const isSsh=pickerMode==='ssh';
      if(ui.modeLocal)ui.modeLocal.setAttribute('aria-pressed',String(!isSsh));
      ui.modeSsh.setAttribute('aria-pressed',String(isSsh));
      if(ui.localPane)ui.localPane.hidden=isSsh;
      if(ui.sshPane)ui.sshPane.hidden=!isSsh;
      $('workbench-directory-confirm').hidden=isSsh;
      if(ui.probeBtn)ui.probeBtn.hidden=!isSsh;
      if(ui.confirmBtn)ui.confirmBtn.hidden=!isSsh;
      syncSshAuthVisibility(ui);
      if(isSsh&&dialog.open)void loadSshConfig(ui);
    }
    pickerMessage('');
    busy();
  }
  async function runSshBrowse(directory=null,{fallbackToHome=false}={}){
    const ui=sshDom();
    if(!ui||typeof client.sshBrowse!=='function'||!sshState.connected||sshState.busy||pickerSelecting||pickerMode!=='ssh')return false;
    const built=buildSshTarget(ui,{allowEmptyRoot:true});
    if(built.error){pickerMessage(built.error,true);return false;}
    const targetDir=typeof directory==='string'&&directory.trim()?directory.trim():null;
    if(targetDir&&(!targetDir.startsWith('/')||targetDir.split('/').includes('..'))){
      pickerMessage('远端目录须为不含 .. 的绝对路径。',true);
      return false;
    }
    const gen=++sshState.browseGeneration;
    sshState.browsing=true;
    if(ui.browser)ui.browser.hidden=false;
    if(ui.browseGo)ui.browseGo.hidden=false;
    pickerMessage('正在读取远端目录…');
    busy();
    let retryHome=false;
    let succeeded=false;
    try{
      const result=await client.sshBrowse(built.target,targetDir,sshState.trustedFingerprint);
      if(gen!==sshState.browseGeneration||pickerMode!=='ssh'||sshState.busy||pickerSelecting||!dialog.open||!live())return false;
      sshState.remoteFolder=result;
      if(result.home)sshState.remoteHome=result.home;
      if(ui.root)ui.root.value=result.current;
      if(ui.dirCurrent)ui.dirCurrent.textContent=result.current;
      if(ui.dirHome)ui.dirHome.hidden=!sshState.remoteHome;
      if(ui.rootHint)ui.rootHint.textContent='点击目录浏览进入，或手动修改后点「前往」';
      if(ui.dirList){
        if(result.directories.length){
          ui.dirList.replaceChildren(...result.directories.map(({name,path})=>{
            const li=doc.createElement('li'),btn=doc.createElement('button');
            btn.type='button';
            btn.dataset.remoteDirectory=path;
            btn.title=path;
            btn.textContent=name;
            btn.onclick=()=>void runSshBrowse(path);
            li.append(btn);
            return li;
          }));
        }else{
          const li=doc.createElement('li');
          li.className='workbench-ssh-dir-empty';
          li.textContent='当前目录下没有子目录，可直接点击「添加并连接」使用此目录。';
          ui.dirList.replaceChildren(li);
        }
      }
      pickerMessage(result.truncated?'目录项较多，仅显示前 500 个子目录；也可手动输入完整路径。':'');
      succeeded=true;
    }catch(error){
      if(gen!==sshState.browseGeneration||pickerMode!=='ssh'||sshState.busy||pickerSelecting||!dialog.open||!live())return false;
      const errCode=error?.data?.code;
      const isPathError=errCode==='not_a_directory'||errCode==='permission_denied'||(!errCode&&error?.code===-32602);
      if(fallbackToHome&&targetDir&&targetDir!==sshState.remoteHome&&isPathError){
        retryHome=true;
      }else{
        pickerMessage('无法浏览远端目录：'+note(error),true);
      }
    }finally{
      if(gen===sshState.browseGeneration){sshState.browsing=false;busy();}
    }
    if(retryHome&&gen===sshState.browseGeneration&&pickerMode==='ssh'&&dialog.open&&live()){
      const ok=await runSshBrowse(null,{fallbackToHome:false});
      if(ok&&sshState.remoteFolder&&pickerMode==='ssh'&&dialog.open&&live()){
        pickerMessage('原填路径在远端不存在，已定位到远端家目录。');
      }
      return ok;
    }
    return succeeded;
  }
  async function runSshProbe({trustFingerprint=null}={}){
    const ui=sshDom();if(!ui||sshState.busy||pickerSelecting)return;
    const built=buildSshTarget(ui,{allowEmptyRoot:true});
    if(built.error){pickerMessage(built.error,true);return;}
    const gen=++sshState.generation;
    sshState.browseGeneration++;
    sshState.browsing=false;
    const fp=trustFingerprint??sshState.trustedFingerprint;
    sshState.busy=true;pickerMessage('正在探测远端 SSH…');busy();
    let shouldBrowse=false;
    let initialBrowseDir=null;
    try{
      const res=await client.sshProbe(built.target,fp);
      if(gen!==sshState.generation||!dialog.open||!live())return;
      if(fp)sshState.trustedFingerprint=fp;
      sshState.probeResult=res;
      const st=res?.state;
      const connected=st==='ready'||res?.install_confirmation_required===true||st==='helper_missing'||st==='helper_version_mismatch'||st==='helper_upgrade_required';
      sshState.connected=connected;
      if(res?.remote_home)sshState.remoteHome=res.remote_home;
      renderSshProbe(ui,res,null);
      if(connected){
        const rawRoot=(ui.root?.value??'').trim();
        if(!rawRoot&&res?.remote_home&&ui.root)ui.root.value=res.remote_home;
        if(typeof client.sshBrowse==='function'){
          if(ui.browseGo)ui.browseGo.hidden=false;
          if(ui.browser)ui.browser.hidden=false;
          shouldBrowse=true;
          initialBrowseDir=rawRoot&&rawRoot.startsWith('/')?rawRoot:(res?.remote_home??null);
        }
      }else{
        resetSshBrowser(ui);
      }
      pickerMessage(st==='ready'?'探测就绪':'');
    }catch(error){
      if(gen!==sshState.generation||!dialog.open||!live())return;
      sshState.probeResult=null;
      sshState.connected=false;
      resetSshBrowser(ui);
      renderSshProbe(ui,null,error);
      pickerMessage('探测失败：'+note(error),true);
    }finally{
      if(gen===sshState.generation){sshState.busy=false;busy();}
    }
    if(shouldBrowse&&gen===sshState.generation&&dialog.open&&live()){
      await runSshBrowse(initialBrowseDir,{fallbackToHome:true});
    }
  }
  async function runSshInstall(){
    const ui=sshDom();if(!ui||sshState.busy||pickerSelecting)return;
    const built=buildSshTarget(ui,{allowEmptyRoot:true});
    if(built.error){pickerMessage(built.error,true);return;}
    const gen=++sshState.generation;
    sshState.browseGeneration++;
    sshState.browsing=false;
    let shouldReprobe=false;
    sshState.busy=true;pickerMessage('正在上传并校验 pa-helper…');busy();
    try{
      const installed=await client.sshInstallHelper(built.target,sshState.trustedFingerprint);
      if(gen!==sshState.generation||!dialog.open||!live())return;
      pickerMessage(`已安装 pa-helper ${installed?.helper_version??''}，正在复检…`);
      shouldReprobe=true;
    }catch(error){
      if(gen!==sshState.generation||!dialog.open||!live())return;
      renderSshProbe(ui,null,error);
      pickerMessage('安装失败：'+note(error),true);
    }finally{
      if(gen===sshState.generation){sshState.busy=false;busy();}
    }
    if(shouldReprobe&&gen===sshState.generation&&dialog.open&&live()){
      await runSshProbe();
    }
  }
  function busy(){
    const lock=pickerSelecting||sshState.busy;
    const sshBrowseLock=lock||sshState.browsing;
    $('workbench-directory-confirm').disabled=!folder?.current||folder.selectable===false||pathInput.value!==folder.current||browsing||lock;
    pathInput.disabled=$('workbench-directory-go').disabled=browsing||lock;
    $('workbench-directory-up').disabled=!folder?.current||browsing||lock;
    $('workbench-directory-cancel').disabled=lock;
    for(const btn of $('workbench-directory-list').querySelectorAll('button'))btn.disabled=browsing||lock;
    $('workbench-add').disabled=pickerSelecting;
    const ui=sshDom();
    if(ui){
      if(ui.modeLocal)ui.modeLocal.disabled=lock;
      ui.modeSsh.disabled=lock;
      if(ui.configRefresh)ui.configRefresh.disabled=lock||sshState.loadingConfig;
      if(ui.presets){
        for(const btn of ui.presets.querySelectorAll('button'))btn.disabled=lock;
      }
      for(const field of [ui.host,ui.port,ui.user,ui.id,ui.authKind,ui.keyPath,ui.keySelect,ui.passEnv,ui.passwordEnv]){
        if(field)field.disabled=lock;
      }
      if(ui.root)ui.root.disabled=sshBrowseLock;
      if(ui.browseGo)ui.browseGo.disabled=sshBrowseLock||!sshState.connected;
      if(ui.dirUp)ui.dirUp.disabled=sshBrowseLock||!sshState.remoteFolder?.parent;
      if(ui.dirHome)ui.dirHome.disabled=sshBrowseLock||!sshState.remoteHome;
      if(ui.dirList){
        for(const btn of ui.dirList.querySelectorAll('button'))btn.disabled=sshBrowseLock;
      }
      if(ui.probeBtn)ui.probeBtn.disabled=lock;
      if(ui.trustBtn)ui.trustBtn.disabled=lock||!sshState.pendingFingerprint;
      if(ui.installBtn)ui.installBtn.disabled=lock;
      if(ui.confirmBtn)ui.confirmBtn.disabled=sshBrowseLock||sshState.mismatch;
    }
    for(const branch of branches.values())mark(branch);
  }
  function button(text,label){const b=doc.createElement('button');b.type='button';b.textContent=text;if(label){b.setAttribute('aria-label',label);b.title=label;}return b;}
  function iconButton(name,label){const b=button('',label);b.append(uiIcon(doc,name));return b;}
  function nameLabel(className='',trigger,bindToNode=false,{connDot=null}={}){
    const node=doc.createElement('span'),label=doc.createElement('span'),approvalDot=doc.createElement('span'),spinner=doc.createElement('span');
    node.className='workbench-name'+(className?' '+className:'');label.className='workbench-name-text';
    approvalDot.className='workbench-approval-dot';approvalDot.hidden=true;
    approvalDot.setAttribute('role','img');approvalDot.setAttribute('aria-label','待审批');
    spinner.className='operation-spinner workbench-running-spinner';spinner.hidden=true;
    spinner.setAttribute('role','img');spinner.setAttribute('aria-label','运行中');
    if(connDot)node.append(label,connDot,approvalDot,spinner);
    else node.append(label,approvalDot,spinner);
    if(!trigger)node.tabIndex=0;
    tooltip.bind(bindToNode?node:(trigger??node),label);
    return {node,set(value,running,pendingApproval=false){
      if(label.textContent!==value)label.textContent=value;
      approvalDot.hidden=!pendingApproval;
      spinner.hidden=pendingApproval||!running;
    }};
  }
  function markCurrent(){
    if(!selected){
      const total=rows.filter(row=>!isArchivedWorkspace(row)).length;
      currentLabel.hidden=!total;currentLabel.textContent=total?'未打开工作区（已登记 '+total+' 个）':'';
      currentLabel.dataset.workspaceId='';currentName=null;currentSuffix=null;
      return;
    }
    if(!currentName){
      currentName=nameLabel();currentSuffix=doc.createElement('span');
      currentLabel.textContent='';currentLabel.append('当前工作区：',currentName.node,currentSuffix);
    }
    const currentBranch=branches.get(selected.id);
    currentName.set(selected.name,!!currentBranch&&workspaceRunning(currentBranch),!!currentBranch&&workspacePendingApproval(currentBranch));
    const loc=selected.location==='remote'?' · 远端':selected.location==='local'?' · 本地':'';currentSuffix.textContent=(isArchivedWorkspace(selected)?' · 已归档':' · 活动')+loc;
    currentLabel.dataset.workspaceId=selected.id;currentLabel.hidden=false;
  }
  function branchCollapsed(branch){
    if(filterQuery.trim()){
      if(branch.searchToggleOverride!==null)return branch.searchToggleOverride;
      if(branch.searchAutoExpanded)return false;
    }
    return branch.collapsed;
  }
  function setCollapsed(branch,collapsed){
    const next=!!collapsed;
    branch.searchToggleOverride=null;
    if(branch.collapsed===next){
      const effective=branchCollapsed(branch);
      branch.panel.hidden=effective;
      branch.li.classList.toggle('is-collapsed',effective);
      branch.toggle.setAttribute('aria-expanded',String(!effective));
      return;
    }
    branch.collapsed=next;
    collapsedByWorkspace[branch.item.id]=next;
    persistCollapsed();
    const effective=branchCollapsed(branch);
    branch.panel.hidden=effective;
    branch.li.classList.toggle('is-collapsed',effective);
    branch.toggle.setAttribute('aria-expanded',String(!effective));
    if(effective&&menuState?.branch===branch)closeSessionMenu();
    mark(branch);
    tooltip.position();
  }
  function toggleBranch(branch){
    if(filterQuery.trim()){
      const next=!branchCollapsed(branch);
      branch.searchToggleOverride=next;
      if(next&&menuState?.branch===branch)closeSessionMenu();
      mark(branch);
      tooltip.position();
      return;
    }
    setCollapsed(branch,!branch.collapsed);
  }
  function mark(branch){
    const {item,toggle,panel,add,manage,name}=branch;
    const collapsed=branchCollapsed(branch);
    name.set(item.name,workspaceRunning(branch),workspacePendingApproval(branch));
    toggle.title=item.path;
    const isCurrent=item.id===selected?.id;
    branch.li.classList.toggle('workbench-project-current',isCurrent);
    if(isCurrent)branch.li.setAttribute('aria-current','true');else branch.li.removeAttribute('aria-current');
    branch.li.classList.toggle('is-collapsed',collapsed);
    panel.hidden=collapsed;
    toggle.setAttribute('aria-expanded',String(!collapsed));
    toggle.setAttribute('aria-label',(collapsed?'展开':'收起')+' '+item.name+' 会话');
    const connState=remoteConnectionState(branch);
    if(branch.connDot){
      if(connState){
        branch.connDot.hidden=false;
        branch.connDot.dataset.conn=connState;
        const connLabel=connState==='connected'?'已连接':connState==='connecting'?'连接中':'已断连';
        const connTitle=connState==='connected'?'已连接'
          :connState==='connecting'?'正在连接…'
          :needsHelperInstall(branch.remoteState)?(branch.remoteState==='helper_missing'?'远端未安装 pa-helper':'远端 pa-helper 版本不匹配，需升级')
          :'远端工作区已断连，请点击「重新连接」';
        branch.connDot.setAttribute('aria-label',connLabel);
        branch.connDot.title=connTitle;
      }else{
        branch.connDot.hidden=true;
        delete branch.connDot.dataset.conn;
        branch.connDot.removeAttribute('aria-label');
        branch.connDot.removeAttribute('title');
      }
    }
    if(branch.reconnect){
      const showReconnect=connState==='disconnected'&&typeof client.sshReconnect==='function';
      branch.reconnect.hidden=!showReconnect;
      branch.reconnect.disabled=branch.connecting||branch.installingHelper||pickerSelecting;
    }
    if(branch.installHelper){
      const canInstall=typeof client.sshInstallHelperForWorkspace==='function';
      const showInstall=item.location==='remote'&&canInstall&&(branch.installingHelper||(connState==='disconnected'&&needsHelperInstall(branch.remoteState)));
      branch.installHelper.hidden=!showInstall;
      branch.installHelper.textContent=branch.installingHelper?'正在安装 helper…':(branch.remoteState==='helper_missing'?'安装 helper':'升级 helper');
      branch.installHelper.disabled=branch.connecting||branch.installingHelper||pickerSelecting;
      branch.installHelper.title=branch.remoteDetail||'';
    }
    const missingLocal=item.location==='local'&&(branch.missingDir||item.connection_state==='disconnected');
    branch.status.textContent=labels[item.status]??(missingLocal?'目录不可用':'');
    branch.locate.hidden=!isCurrent||!collapsed||!!filterQuery.trim()||!branch.sessionButtons.has(sessionId);
    add.disabled=pickerSelecting;manage.disabled=pickerSelecting;
    add.setAttribute('aria-label','在 '+item.name+' 新建会话');manage.setAttribute('aria-label','管理 '+item.name);
    add.title='在 '+item.name+' 新建会话';manage.title='管理 '+item.name;
    for(const [id,{open,name,menu,time}] of branch.sessionButtons){
      const session=branch.sessions.get(id),title=session.title||'未命名会话';
      const pendingApproval=sessionPendingApproval(branch,id);
      name.set(title,sessionRunning(branch,id),pendingApproval);
      open.classList.toggle('is-pending-approval',pendingApproval);
      setSessionTime(time,session);
      const active=item.id===selected?.id&&id===sessionId;
      if(active)open.setAttribute('aria-current','page');else open.removeAttribute('aria-current');
      if(menu){
        menu.disabled=pickerSelecting;
        menu.setAttribute('aria-label','会话操作：'+title);
        menu.setAttribute('aria-expanded',String(menuState?.branch===branch&&menuState?.id===id));
      }
    }
    if(menuState?.branch===branch)syncSessionMenu();
  }
  function showSessions(branch){
    const {items,notice,retry,more,filter}=branch;
    const id=doc.activeElement?.dataset?.sessionId;
    const focused=branch.sessionButtons.get(id)?.open===doc.activeElement?id:null;
    const list=[],buttons=new Map();
    for(const s of branch.sessions.values()){
      const entry=doc.createElement('li'),open=button(''),name=nameLabel('',open,true),time=doc.createElement('time');
      entry.className='workbench-session-row';
      open.className='workbench-session-open';open.dataset.sessionId=s.id;
      open.onclick=()=>void switchTo(branch.item.id,s.id);
      time.className='workbench-session-time';time.hidden=true;open.append(name.node,time);
      const menu=iconButton('more','会话操作');menu.className='workbench-session-menu-btn';
      menu.dataset.sessionMenu=s.id;menu.setAttribute('aria-haspopup','menu');menu.setAttribute('aria-expanded','false');
      menu.title='会话操作';
      menu.onclick=event=>{event?.stopPropagation?.();openSessionMenu(branch,s.id,menu);};
      entry.append(open,menu);list.push(entry);buttons.set(s.id,{entry,open,name,menu,time});
    }
    if(menuState?.branch===branch){
      const nextBtn=buttons.get(menuState.id)?.menu;
      if(nextBtn){menuState.trigger=nextBtn;syncSessionMenu();}else closeSessionMenu();
    }
    branch.sessionButtons=buttons;items.replaceChildren(...list);
    mark(branch);
    const helperHint=!branch.installingHelper&&remoteConnectionState(branch)==='disconnected'&&needsHelperInstall(branch.remoteState)
      ?(branch.remoteState==='helper_missing'?'远端未安装 pa-helper，请点击「安装 helper」':'远端 pa-helper 版本不匹配，请点击「升级 helper」')
      :'';
    const isLoadingEmpty=branch.loading&&!branch.sessions.size;
    notice.textContent=isLoadingEmpty?'正在加载会话…'
      :branch.missingDir?'工作区目录不存在或不可访问，请检查路径后重试'
      :helperHint?helperHint
      :branch.needsOpen?'远端工作区尚未连接，点击重新连接或新建会话后查看'
      :branch.error?'无法读取会话：'+note(branch.error)
      :branch.reconnect && !branch.reconnect.hidden && branch.loaded?'SSH 已断开，请点击「重新连接」'
      :branch.loaded&&!branch.sessions.size?(branch.lifecycle==='archived'?'没有已归档的会话':'没有会话'):'';
    if(notice.dataset)notice.dataset.loading=isLoadingEmpty?'true':'false';
    retry.hidden=!branch.error&&!branch.missingDir;more.hidden=!branch.cursor;more.disabled=branch.loading;filter.disabled=branch.loading;
    filter.textContent=branch.lifecycle==='archived'?'返回活动会话':'已归档会话';
    filter.hidden=filterButtonHidden(branch);
    applyBranchFilter(branch);
    syncEmptyState();
    const focusedBtn=focused?branch.sessionButtons.get(focused):null;
    if(focusedBtn&&!branchCollapsed(branch)&&!focusedBtn.entry.hidden)focusedBtn.open.focus();
    tooltip.position();
  }
  function load(branch,{more=false,force=false,opened=null}={}){
    if(!live()||(!force&&(branch.loading||(more?!branch.cursor:branch.loaded))))return;
    const pass=++branch.pass,cursor=more?branch.cursor:null,lifecycle=branch.lifecycle;
    branch.loading=true;branch.error=null;if(force){branch.missingDir=false;branch.needsOpen=false;}showSessions(branch);
    pendingLoads.set(branch,{pass,cursor,lifecycle,more,opened,force});pumpLoads();
  }
  function pumpLoads(){
    if(!live()||inFlightLoads>=BRANCH_LOAD_LIMIT)return;
    for(const [branch,load] of pendingLoads){
      if(branch.inFlight)continue;
      pendingLoads.delete(branch);
      if(branches.get(branch.item.id)!==branch)continue;
      branch.inFlight=true;inFlightLoads++;
      const read=load.activityOnly?readActivity(branch):readSessions(branch,load);
      void read.finally(()=>{branch.inFlight=false;inFlightLoads--;pumpLoads();});
      if(inFlightLoads>=BRANCH_LOAD_LIMIT)break;
    }
  }
  function refreshActivity(workspace){
    if(!live()||doc.hidden)return;
    const candidates=workspace?[branches.get(workspace)]:branches.values();
    for(const branch of candidates){
      if(!branch?.ready||pendingLoads.has(branch)||(!workspace&&branch.inFlight))continue;
      pendingLoads.set(branch,{activityOnly:true});
    }
    pumpLoads();
  }
  function sameSet(a,b){return a.size===b.size&&[...a].every(value=>b.has(value));}
  async function readActivity(branch){
    if(!branch.ready)return;
    const id=branch.item.id,current=()=>live()&&branches.get(id)===branch;
    let running,pendingApproval,connectionState=null,remoteState=null,remoteDetail=null;
    try{
      const activity=await client.activity(id);
      if(activity instanceof Set){running=activity;pendingApproval=new Set();}
      else{
        running=activity?.running instanceof Set?activity.running:new Set();
        pendingApproval=activity?.pendingApproval instanceof Set?activity.pendingApproval:new Set();
        if(activity?.connectionState==='connected'||activity?.connectionState==='connecting'||activity?.connectionState==='disconnected'){
          connectionState=activity.connectionState;
        }
        if(typeof activity?.remoteState==='string'&&activity.remoteState)remoteState=activity.remoteState;
        if(typeof activity?.remoteDetail==='string'&&activity.remoteDetail)remoteDetail=activity.remoteDetail;
      }
    }catch(error){
      if(!current())return;
      if(error.status===401){onError(error);return;}
      // A directory page must never restart a worker just to draw a badge.
      if(error.code===-32012||error.code===-32602){
        branch.ready=false;branch.opened=null;
        if((branch.item.location==='local'&&error.code===-32602)||(branch.item.location==='remote'&&error.code===-32012)){
          connectionState='disconnected';
        }
      }
      running=new Set();pendingApproval=new Set();
    }
    if(!current())return;
    const connChanged=!branch.connecting&&connectionState!==null&&connectionState!==branch.item.connection_state;
    if(connChanged){
      applyBranchRow(branch,{...branch.item,connection_state:connectionState});
    }
    let diagChanged=false;
    if(!branch.connecting&&!branch.installingHelper){
      if(connectionState==='connected'){
        diagChanged=branch.remoteState!==null||branch.remoteDetail!==null;
        branch.remoteState=null;
        branch.remoteDetail=null;
      }else if(connectionState==='disconnected'){
        if(remoteState!==branch.remoteState||remoteDetail!==branch.remoteDetail){
          branch.remoteState=remoteState;
          branch.remoteDetail=remoteDetail;
          diagChanged=true;
        }
      }
    }
    if(!branch.connecting){
      if(connectionState==='connecting')scheduleConnPoll(id,1500);
      else clearConnPoll(id);
    }
    const badgesChanged=!sameSet(running,branch.runningSessions)||!sameSet(pendingApproval,branch.pendingApprovalSessions);
    if(!connChanged&&!diagChanged&&!badgesChanged)return;
    branch.runningSessions=running;
    branch.pendingApprovalSessions=pendingApproval;
    if(diagChanged||connChanged)showSessions(branch);
    else mark(branch);
    if(id===selected?.id)markCurrent();
  }
  function publishCurrentSessions(){
    // Authorization and upload recovery can reuse the visible active summaries.
    if(selected)onSessionsChange(selected.id,branches.get(selected.id)?.activeSessions??[]);
  }
  function noteReady(branch,row){
    const ready=row.status==='ready'&&!isArchivedWorkspace(row);
    if(!ready){
      branch.opened=null;
      if(branch.runningSessions.size||branch.pendingApprovalSessions.size){
        branch.runningSessions=new Set();branch.pendingApprovalSessions=new Set();
        if(row.id===selected?.id)markCurrent();
      }
    }
    if(ready&&!branch.ready&&!doc.hidden&&!pendingLoads.has(branch))pendingLoads.set(branch,{activityOnly:true});
    branch.ready=ready;
  }
  async function readSessions(branch,{pass,cursor,lifecycle,more,opened,force=false}){
    const id=branch.item.id,current=()=>live()&&branches.get(id)===branch&&branch.pass===pass;
    const openedBeforeRead=branch.opened;
    if(!force&&!opened&&lifecycle==='active'&&branch.item.location==='local'&&branch.item.connection_state==='disconnected'){
      branch.missingDir=true;branch.loaded=true;branch.error=null;branch.loading=false;showSessions(branch);
      return;
    }
    let directory;
    try{
      // Browsing the archive explicitly still uses the scoped page, which
      // applies the archive retention policy. The default directory is read-only.
      directory=lifecycle==='archived'?null:await client.directorySessions(id,lifecycle,cursor);
      if(!current())return;
      // Do not automatically spawn SSH workers for unopened remote workspaces during cold startup.
      if(!directory&&!force&&!opened&&!branch.opened&&lifecycle==='active'&&branch.item.location==='remote'&&branch.item.status!=='ready'){
        branch.needsOpen=true;branch.loaded=true;branch.error=null;
        return;
      }
      // The summaries are independent of a worker, but this page's readiness
      // snapshot cannot undo an explicit open confirmed after the read began.
      const newerOpen=branch.opened!==openedBeforeRead?branch.opened:null;
      const row=newerOpen??directory?.workspace??opened??branch.opened??await open(id);
      if(!current())return;
      if(!directory)branch.opened=row;
      branch.missingDir=false;branch.needsOpen=false;
      applyBranchRow(branch,row);
      if(isArchivedWorkspace(row)){renderList();publishCurrentSessions();return;}
      noteReady(branch,row);
      const result=directory??await client.sessions(id,lifecycle,cursor);
      if(!current())return;
      if(!more)branch.sessions.clear();
      for(const item of result.sessions)branch.sessions.set(item.id,item);
      if(lifecycle==='active'){
        branch.activeSessions=[...branch.sessions.values()];
        if(id===selected?.id)publishCurrentSessions();
      }
      branch.cursor=result.next_cursor;branch.loaded=true;
    }catch(error){if(current()){
      if(directory===null&&error?.code===-32012){branch.opened=null;branch.ready=false;}
      if(branch.item.location==='local'&&error?.code===-32602){
        branch.missingDir=true;branch.loaded=true;branch.error=null;
        applyBranchRow(branch,{...branch.item,connection_state:'disconnected'});
      }else{
        branch.error=error;onError(error);
      }
    }}
    finally{if(current()){branch.loading=false;showSessions(branch);}}
  }
  function branchFor(item){
    const li=doc.createElement('li');li.dataset.workspaceId=item.id;li.dataset.workspacePath=item.path;
    const head=doc.createElement('div');head.className='workbench-project-row';
    const toggle=button('');toggle.className='workbench-project-heading workbench-project-toggle';
    toggle.dataset.workspaceToggle='';toggle.setAttribute('aria-expanded','true');
    const chevron=doc.createElement('span');chevron.className='workbench-project-chevron';chevron.setAttribute('aria-hidden','true');
    const headingBody=doc.createElement('span');headingBody.className='workbench-project-heading-body';
    const connDot=doc.createElement('span');connDot.className='workbench-conn-dot';connDot.setAttribute('role','img');connDot.hidden=true;
    const name=nameLabel('workbench-project-name',toggle,false,{connDot}),status=doc.createElement('span');
    status.className='workbench-project-status';
    headingBody.append(name.node);toggle.append(chevron,headingBody);
    const add=iconButton('add'),manage=iconButton('more');add.dataset.workspaceNewSession='';manage.dataset.workspaceManage='';
    const locate=iconButton('locate','定位当前会话');
    locate.hidden=true;
    const tools=doc.createElement('div');tools.className='workbench-project-actions';tools.append(locate,add,manage);
    manage.setAttribute('aria-haspopup','dialog');manage.setAttribute('aria-controls','workbench-management-dialog');
    const panel=doc.createElement('div');panel.dataset.workspaceSessions='';
    const panelId='workbench-sessions-'+item.id;panel.id=panelId;toggle.setAttribute('aria-controls',panelId);
    const items=doc.createElement('ul'),notice=doc.createElement('p');notice.className='workbench-branch-note';notice.setAttribute('role','status');
    const actions=doc.createElement('div');actions.className='workbench-branch-actions';
    const reconnect=button('重新连接');reconnect.dataset.workspaceReconnect='';reconnect.hidden=true;
    const installHelper=button('安装 helper');installHelper.dataset.workspaceInstallHelper='';installHelper.hidden=true;
    const more=button('加载更多'),retry=button('重试'),filter=button('已归档会话');more.hidden=retry.hidden=filter.hidden=true;
    actions.append(reconnect,installHelper,retry,more,filter);panel.append(items,notice,actions);head.append(toggle,status,tools);li.append(head,panel);
    const branch={item,li,toggle,panel,add,manage,locate,name,connDot,reconnect,installHelper,status,items,notice,more,retry,filter,pass:0,connPass:0,ready:false,connecting:false,installingHelper:false,remoteState:null,remoteDetail:null,missingDir:false,needsOpen:false,loading:false,inFlight:false,loaded:false,error:null,collapsed:collapsedByWorkspace[item.id]??!(sessionId&&selected?.id===item.id),
      searchAutoExpanded:false,searchToggleOverride:null,
      lifecycle:'active',cursor:null,opened:null,sessions:new Map(),activeSessions:[],sessionButtons:new Map(),runningSessions:new Set(),pendingApprovalSessions:new Set()};
    locate.onclick=()=>{
      const current=branch.sessionButtons.get(sessionId)?.open;
      if(!current)return;
      setCollapsed(branch,false);
      current.focus?.();
      current.scrollIntoView?.({block:'nearest'});
    };
    toggle.onclick=()=>toggleBranch(branch);
    add.onclick=()=>void run(()=>open(item.id),null,{create:true,replace:true,workspaceId:item.id});
    manage.onclick=()=>{manageTrigger=doc.activeElement??null;void manageWorkspace(item.id);};
    reconnect.onclick=()=>void reconnectRemote(branch);
    installHelper.onclick=()=>void installRemoteHelper(branch);
    more.onclick=()=>void load(branch,{more:true});retry.onclick=()=>void load(branch,{force:true});
    filter.onclick=()=>{branch.lifecycle=branch.lifecycle==='active'?'archived':'active';branch.sessions.clear();branch.cursor=null;branch.loaded=false;void load(branch,{force:true});};
    return branch;
  }
  function applyBranchFilter(branch){
    const query=filterQuery.trim();
    if(!query){
      branch.searchAutoExpanded=false;
      branch.searchToggleOverride=null;
      branch.li.hidden=false;
      branch.filter.hidden=filterButtonHidden(branch);
      for(const row of branch.sessionButtons.values())row.entry.hidden=false;
      return true;
    }
    const wsDirect=matchesWorkspace(branch.item,query);
    const matchedSessions=new Set();
    for(const session of branch.sessions.values()){
      if(matchesWorkspaceSession(branch.item,session,query))matchedSessions.add(session.id);
    }
    if(matchedSessions.size>0&&!wsDirect){
      branch.li.hidden=false;
      branch.searchAutoExpanded=true;
      branch.filter.hidden=branch.lifecycle!=='archived';
      for(const [id,row] of branch.sessionButtons)row.entry.hidden=!matchedSessions.has(id);
      if(menuState?.branch===branch&&!matchedSessions.has(menuState.id))closeSessionMenu();
      return true;
    }
    if(wsDirect){
      branch.li.hidden=false;
      branch.searchAutoExpanded=false;
      branch.filter.hidden=filterButtonHidden(branch);
      for(const row of branch.sessionButtons.values())row.entry.hidden=false;
      return true;
    }
    if(branch.lifecycle==='archived'&&branch.loading){
      branch.li.hidden=false;
      branch.searchAutoExpanded=true;
      branch.filter.hidden=false;
      return true;
    }
    branch.li.hidden=true;
    branch.searchAutoExpanded=false;
    for(const row of branch.sessionButtons.values())row.entry.hidden=true;
    if(menuState?.branch===branch)closeSessionMenu();
    return false;
  }
  function syncEmptyState(totalVisible=null,matchedCount=null){
    const empty=$('workbench-empty');
    if(!empty)return;
    const total=totalVisible??rows.filter(row=>!isArchivedWorkspace(row)).length;
    let matched=matchedCount;
    if(matched===null){
      matched=0;
      for(const branch of branches.values())if(!branch.li.hidden)matched+=1;
    }
    empty.hidden=matched>0;
    if(!empty.hidden)empty.textContent=total?'无匹配':'暂无工作区';
  }
  function renderList(){
    const output=$('workbench-list');
    // Keep the full registry for deep links, including the historical default.
    // Archived workspaces are deliberately omitted here: they are low-frequency
    // management and live in Settings -> 已归档工作区.
    const visible=rows.filter(row=>!isArchivedWorkspace(row));
    const ids=new Set(visible.map(row=>row.id));
    for(const [id,branch] of branches)if(!ids.has(id)){if(menuState?.branch===branch)closeSessionMenu();clearConnPoll(id);branch.li.remove();branches.delete(id);pendingLoads.delete(branch);}
    let matched=0;
    for(const item of visible){
      let branch=branches.get(item.id);
      if(!branch){branch=branchFor(item);branches.set(item.id,branch);output.append(branch.li);}
      branch.item=item;
      if(applyBranchFilter(branch))matched+=1;
      mark(branch);
    }
    if(output)output.hidden=false;
    syncEmptyState(visible.length,matched);
    markCurrent();tooltip.position();
  }
  function initialize(workspaces,current){
    rows=workspaces;selected=current;selecting=false;pickerSelecting=false;filterQuery='';
    const search=$('workbench-search');if(search)search.value='';
    $('workbench-add').hidden=false;$('workbench-sessions').hidden=true;$('workbench-managed').hidden=false;$('workbench-legacy-note').hidden=true;
    renderList();busy();
    for(const branch of branches.values())load(branch);
    bindCurrentBranch();
    activityTimer??=clock.setInterval(refreshActivity,ACTIVITY_INTERVAL);
    timeTimer??=clock.setInterval(refreshSessionTimes,TIME_REFRESH_INTERVAL);
  }
  function bindCurrentBranch(){
    const branch=branches.get(selected?.id);
    if(branch){branch.opened=selected;load(branch,{force:branch.needsOpen||branch.missingDir,opened:selected});noteReady(branch,selected);pumpLoads();}
    publishCurrentSessions();
  }
  function setCurrent(row){
    // Preserve branch results (including archivals) received during the open.
    selected=row;
    rows=rows.some(item=>item.id===row.id)?rows.map(item=>item.id===row.id?row:item):[...rows,row];
    renderList();
    bindCurrentBranch();
  }
  function reset(){sshState.busy=false;sshState.loadingConfig=false;sshState.configLoaded=false;sshState.configGeneration++;sshState.hosts=[];sshState.keyFiles=[];sshState.selectedAlias=null;resetSshProbe(sshDom());
    scopeGeneration++;browseGeneration++;selecting=false;pickerSelecting=false;browsing=false;selected=null;sessionId=null;rows=[];filterQuery='';
    const search=$('workbench-search');if(search)search.value='';
    clock.clearInterval(activityTimer);activityTimer=null;clock.clearInterval(timeTimer);timeTimer=null;for(const id of [...connPollTimers.keys()])clearConnPoll(id);tooltip.close();closeSessionMenu();
    pendingLoads.clear();createOperations.clear();opening.clear();renderList();
    if(dialog.open)dialog.close();
    $('workbench-add').hidden=true;$('workbench-managed').hidden=true;$('workbench-legacy-note').hidden=true;message('');
  }
  function showLegacy(){reset();$('workbench-sessions').hidden=false;$('workbench-legacy-note').hidden=false;}
  function setSession(id){
    if(id===sessionId)return;
    sessionId=id;
    const branch=branches.get(selected?.id);
    // A direct session link should reveal its owner without overwriting an explicit collapse.
    if(id&&branch&&!Object.hasOwn(collapsedByWorkspace,branch.item.id))branch.collapsed=false;
    for(const item of branches.values())mark(item);
  }
  function refreshCurrent(){const branch=branches.get(selected?.id);if(branch)void load(branch,{force:true});}
  function noteCurrentLifecycle(value){
    const row=rows.find(item=>item.id===selected?.id);
    if(!row||!['active','archived'].includes(value)||isArchivedWorkspace(row)===(value==='archived'))return;
    const item={...row,archived:value==='archived',status:value==='archived'?'archived':'ready'};
    listPass++;rows=rows.map(row=>row.id===item.id?item:row);selected=item;renderList();
    const branch=branches.get(item.id);
    if(branch)void load(branch,{force:true,opened:item});
    publishCurrentSessions();
  }
  async function refresh(changedId=null){
    const generation=scopeGeneration,pass=++listPass;
    const valid=()=>generation===scopeGeneration&&pass===listPass&&live();
    try{
      const list=await client.list();if(!valid())return;
      rows=list;renderList();message('');
      for(const branch of branches.values())if(!changedId||branch.item.id===changedId||!branch.loaded)load(branch,{force:true});
    }catch(error){if(valid()){message('无法读取工作区：'+note(error),true);onError(error);}}
  }
  async function browse(directory){
    const pass=++browseGeneration,generation=scopeGeneration;browsing=true;busy();pickerMessage('正在读取宿主目录…');
    try{
      const result=await client.browse(directory);
      if(pass!==browseGeneration||generation!==scopeGeneration||!dialog.open||!live())return;
      folder=result;pathInput.value=result.current??'';
      $('workbench-directory-current').textContent=result.current??'允许浏览的根目录';
      $('workbench-directory-list').replaceChildren(...result.directories.map(({name,path})=>{
        const li=doc.createElement('li'),button=doc.createElement('button');button.type='button';button.dataset.directory=path;button.title=path;button.textContent=name;button.onclick=()=>void browse(path);li.append(button);return li;
      }));
      pickerMessage(result.current&&result.selectable===false?'当前目录不可选，可继续进入其他目录。':result.directories.length?'':result.current?'没有可进入的子目录，可以选择当前目录。':'没有可浏览的宿主目录，请检查工作台宿主允许根。');
      if(result.current&&doc.activeElement===doc.body)$('workbench-directory-current').focus();
    }catch(error){if(pass===browseGeneration&&generation===scopeGeneration&&dialog.open&&live()){
      pickerMessage('无法浏览宿主目录：'+note(error),true);onError(error);
    }}finally{if(pass===browseGeneration&&generation===scopeGeneration){browsing=false;busy();}}
  }
  function close(){if(pickerSelecting)return;dialog.close();}
  async function run(launch,session,{picker=false,create=false,forkFrom=null,manage=false,failed=()=>{},wanted=()=>true,replace=false,workspaceId}={}){
    if(selecting&&(!replace||pickerSelecting)){failed();return false;}
    const generation=scopeGeneration,pass=++selectionPass;
    const active=()=>generation===scopeGeneration&&pass===selectionPass&&live();
    selecting=true;pickerSelecting=picker;busy();
    const report=(text,isError)=>picker?pickerMessage(text,isError):message(text,isError);
    report(forkFrom?'正在分叉会话…':'正在打开工作区…');
    let finishOpen;
    try{
      if(!picker)beforeSelect(workspaceId);
      if(session)finishOpen=beginSessionOpen?.(session,workspaceId);
      const row=await launch();if(!active()||!wanted())return false;
      // Core registers the same directory idempotently; remember whether this
      // was already present so the picker can say so (WDA-011).
      const known=rows.some(item=>item.id===row.id||item.path===row.path);
      rows=rows.some(item=>item.id===row.id)?rows.map(item=>item.id===row.id?row:item):[...rows,row];
      if(isArchivedWorkspace(row))renderList();
      if(picker){
        renderList();
        message(known?'该目录已登记为「'+row.name+'」；未重复添加。':'已登记工作区「'+row.name+'」。',false,{autoClear:true});
        report(known?'该目录已登记为「'+row.name+'」；未重复添加。':'');
        dialog.close();
        const branch=branches.get(row.id);if(branch){setCollapsed(branch,false);branch.opened=row;void load(branch,{force:true});}return true;
      }
      let created=null,record=null,confirmed;
      if(create){
        beforeSelect(row.id);if(isArchivedWorkspace(row))throw new Error('归档工作区不能新建会话。');
        confirmed=beforeCreate(row);
        if(confirmed===false){report('');return false;}
        const key=forkFrom?row.id+'/'+forkFrom:row.id;
        const operation=createOperations.get(key)??newOperation();createOperations.set(key,operation);
        created=forkFrom?await client.forkSession(row,forkFrom,operation):await client.create(row,operation,defaultTitle());
        if(!active()||!wanted())return false;
        createOperations.delete(key);session=created.id;
      }else if(session){record=await client.verifySession(row,session);if(!active()||!wanted())return false;}
      renderList();report('');
      const branch=branches.get(row.id);
      if(branch){
        branch.opened=row;noteReady(branch,row);
        if(created||session)setCollapsed(branch,false);
        if(created){
          if(branch.lifecycle!=='active')branch.sessions.clear();
          branch.lifecycle='active';branch.loaded=false;branch.cursor=null;branch.sessions.set(created.id,created);
          showSessions(branch);
        }
        pumpLoads();
      }
      try{
        if(await onSelect(row,session,{manage,record:created??record,trigger:manage?manageTrigger:null,confirmed})===false){
          if(active()&&wanted())failed();
          return false;
        }
      }
      finally{manageTrigger=null;if(created&&active()&&wanted()&&branch)void load(branch,{force:true});}
      return true;
    }catch(error){if(active()&&wanted()){failed(error);report((forkFrom?'无法分叉会话：':create?'无法新建或打开会话：':picker?'无法添加工作区：':WORKSPACE_OPEN_FAILED)+note(error),true);onError(error);}return false;}
    finally{finishOpen?.();if(active()){selecting=false;pickerSelecting=false;busy();}}
  }
  function switchTo(id,session,failed,wanted){return run(()=>open(id),session,{failed,wanted,replace:true,workspaceId:id});}
  function manageWorkspace(id,failed){return run(()=>open(id),null,{manage:true,failed,replace:true,workspaceId:id});}
  function bindSearch(){
    const search=$('workbench-search');
    if(!search)return;
    const sync=()=>{
      const next=search.value??'';
      if(next!==filterQuery){
        filterQuery=next;
        for(const branch of branches.values())branch.searchToggleOverride=null;
      }
      renderList();
    };
    search.oninput=sync;
    search.addEventListener?.('search',sync);
    search.addEventListener?.('compositionend',sync);
  }
  function bind(){
    bindSearch();
    doc.addEventListener('visibilitychange',()=>{refreshActivity();refreshSessionTimes();});
    $('workbench-add').onclick=()=>{if(dialog.open||pickerSelecting)return;origin=doc.activeElement;setPickerMode('local');resetSshProbe(sshDom());dialog.showModal();$('workbench-directory-cancel').focus();void browse(null);};
    $('workbench-directory-cancel').onclick=close;
    $('workbench-directory-up').onclick=()=>void browse(folder?.parent??null);
    pathInput.oninput=busy;
    $('workbench-directory-form').onsubmit=event=>{
      event.preventDefault();if(!dialog.open||pickerSelecting||browsing)return;
      const directory=pathInput.value;
      const isAbsoluteHostPath=directory.startsWith('/')||/^[A-Za-z]:[\\/]/.test(directory)||directory.startsWith('\\\\');
      if(!isAbsoluteHostPath){pickerMessage('请输入宿主机绝对路径（如 /path、C:\\path 或 \\\\server\\share）。',true);return;}
      void browse(directory);
    };
    $('workbench-directory-confirm').onclick=()=>{const directory=folder?.current;if(!directory||folder.selectable===false||directory!==pathInput.value||pickerSelecting||browsing)return;void run(()=>client.add(directory),null,{picker:true,replace:true});};
    const ui=sshDom();
    if(ui){
      if(ui.modeLocal)ui.modeLocal.onclick=()=>setPickerMode('local');
      ui.modeSsh.onclick=()=>setPickerMode('ssh');
      if(ui.configRefresh)ui.configRefresh.onclick=()=>void loadSshConfig(ui,{force:true});
      const invalidateConnection=()=>{
        if(sshState.selectedAlias!==null){
          sshState.selectedAlias=null;
          renderSshPresets(ui);
        }
        resetSshProbe(ui);
        syncSshAuthVisibility(ui);
        syncSshKeySelect(ui);
        busy();
      };
      for(const field of [ui.host,ui.port,ui.user,ui.keyPath,ui.passEnv,ui.passwordEnv]){
        if(field)field.oninput=invalidateConnection;
      }
      if(ui.authKind)ui.authKind.onchange=invalidateConnection;
      if(ui.keySelect)ui.keySelect.onchange=()=>{
        const picked=ui.keySelect.value;
        if(picked&&ui.keyPath){
          ui.keyPath.value=picked;
          invalidateConnection();
        }
      };
      if(ui.root){
        let rootCompEndAt=-Infinity;
        ui.root.addEventListener?.('compositionend',()=>{rootCompEndAt=Date.now();});
        ui.root.onkeydown=event=>{
          if(event.isComposing||event.keyCode===229)return;
          if(event.key==='Enter'&&(Date.now()-rootCompEndAt)<50)return;
          if(event.key==='Enter'&&sshState.connected&&!sshState.busy&&!sshState.browsing&&!pickerSelecting){
            event.preventDefault();
            void runSshBrowse(ui.root.value);
          }
        };
      }
      if(ui.browseGo)ui.browseGo.onclick=()=>void runSshBrowse(ui.root?.value??null);
      if(ui.dirUp)ui.dirUp.onclick=()=>void runSshBrowse(sshState.remoteFolder?.parent??null);
      if(ui.dirHome)ui.dirHome.onclick=()=>void runSshBrowse(sshState.remoteHome??null);
      if(ui.probeBtn)ui.probeBtn.onclick=()=>void runSshProbe();
      if(ui.trustBtn)ui.trustBtn.onclick=()=>{if(!sshState.pendingFingerprint)return;void runSshProbe({trustFingerprint:sshState.pendingFingerprint});};
      if(ui.installBtn)ui.installBtn.onclick=()=>void runSshInstall();
      if(ui.confirmBtn)ui.confirmBtn.onclick=()=>{
        if(sshState.busy||sshState.browsing||pickerSelecting||sshState.mismatch)return;
        const built=buildSshTarget(ui,{allowEmptyRoot:false});
        if(built.error){pickerMessage(built.error,true);return;}
        void run(()=>client.addSsh(built.target),null,{picker:true,replace:true});
      };
    }
    dialog.addEventListener('cancel',event=>{event.preventDefault();close();});
    dialog.addEventListener('close',()=>{if(dialog.open)return;browseGeneration++;browsing=false;folder=null;sshState.busy=false;sshState.loadingConfig=false;sshState.configLoaded=false;sshState.configGeneration++;sshState.selectedAlias=null;resetSshProbe(sshDom());setPickerMode('local');if(live())origin?.focus?.();origin=null;});
    return api;
  }
  function chrome(){
    const visible=rows.filter(row=>!isArchivedWorkspace(row));
    const current=selected?{...selected,archived:isArchivedWorkspace(selected)}:null;
    return {total:visible.length,names:visible.map(row=>row.name),current};
  }
  const api={initialize,setCurrent,open,reconnect:id=>{const branch=branches.get(id);return branch?reconnectRemote(branch):Promise.resolve(false);},installHelper:id=>{const branch=branches.get(id);return branch?installRemoteHelper(branch):Promise.resolve(false);},reset,showLegacy,message,switchTo,manage:manageWorkspace,setSession,refresh,refreshCurrent,refreshActivity,refreshSessionStatus,noteSessionActivity,noteCurrentLifecycle,resolveLink:hash=>resolveWorkbenchLink(hash,rows),bind,isOpen:()=>dialog.open,chrome};
  return api;
}
