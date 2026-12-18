import {memberPageFromHash,operationId,sessionIdFromHash} from './state.mjs';
import {humanizeError} from './rpc.mjs';
import {bindDialogFocusTrap} from './dialog-focus.mjs';
import {MISSING_WORKSPACE_ID,WORKSPACE_OPEN_FAILED} from './workspace-copy.mjs';
import {formatLocalTime,formatRelativeTime} from './time.mjs';
import {uiIcon} from './ui-icons.mjs';
import {matchesWorkspace,matchesWorkspaceSession} from './search-match.mjs';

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
    return {session:workspaceId(data?.session),messages:validDraftMap(data?.messages),images:validDraftMap(data?.images),title:typeof data?.title==='string'?data.title:'',retries:textRetries(data?.retries)};
  }
  function save(workspace,{session,messages,images,title,retries=new Map()}){
    const id=workspaceId(workspace);
    if(!id)return;
    const data=read();
    data.workspaces[id]={session:workspaceId(session),messages:[...validDraftMap([...messages])].filter(([,v])=>v!==''),
      images:[...validDraftMap([...images])].filter(([,v])=>v!==''),title:String(title??'').slice(0,200),
      retries:[...retries].filter(([id,row])=>workspaceId(id)&&row.hasUploads===false&&workspaceId(row.operation)&&typeof row.signature==='string').map(([id,row])=>[id,row.operation,row.signature])};
    storage.setItem(TAB_KEY,JSON.stringify(data));
  }
  function clear(){try{storage.removeItem(TAB_KEY);}catch{/* storage disabled */}}
  return {get,save,clear};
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
    async list(){const result=await rpc.host('workbench.list');if(!Array.isArray(result?.workspaces))throw new Error('宿主返回了无效的工作区列表。');return result.workspaces.map(row=>checkedWorkspace(row));},
    async browse(directory){
      const r=await rpc.host('workbench.browse',directory==null?{}:{directory});
      if(!r||!(r.current===null||typeof r.current==='string')||!(r.parent===null||typeof r.parent==='string')||!Array.isArray(r.directories)||r.directories.some(x=>!x||typeof x.path!=='string'||typeof x.name!=='string'))throw new Error('宿主返回了无效的目录列表。');
      return r;
    },
    async add(directory){const r=await rpc.host('workbench.add',{directory},65000),row=checkedWorkspace(r?.workspace);if(!validConnection(row))throw new Error('工作区尚未就绪。');return row;},
    async sshProbe(target,trustHostKeySha256){
      const params={target,...(trustHostKeySha256?{trust_host_key_sha256:trustHostKeySha256}:{})};
      return rpc.host('workbench.ssh.probe',params,45000);
    },
    async sshInstallHelper(target,trustHostKeySha256){
      const params={target,confirm_install:true,...(trustHostKeySha256?{trust_host_key_sha256:trustHostKeySha256}:{})};
      return rpc.host('workbench.ssh.install_helper',params,100000);
    },
    async addSsh(target){const r=await rpc.host('workbench.add_ssh',target,65000),row=checkedWorkspace(r?.workspace);if(!validConnection(row))throw new Error('工作区尚未就绪。');return row;},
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
      return {running:new Set(runningIds.map(workspaceId)),pendingApproval:new Set(pendingApprovalIds.map(workspaceId))};
    },
    async create(row,operation,title){
      const name=typeof title==='string'?title.trim().slice(0,200):'';
      const session=await rpc.callAt(row.id,'session.create',{operation_id:operation,...(name?{title:name}:{})});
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
  const clipped=label=>label.clientWidth>0&&label.scrollWidth>label.clientWidth;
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
    const box=panel.getBoundingClientRect(),edge=8;
    // No hover gap between the source and panel. Flip upward near the bottom.
    const top=bounds.bottom+box.height<=height-edge?bounds.bottom:bounds.top-box.height;
    panel.style.left=Math.max(edge,Math.min(bounds.left,width-box.width-edge))+'px';
    panel.style.top=Math.max(edge,Math.min(top,height-box.height-edge))+'px';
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

export function createWorkbenchView({document:doc=globalThis.document,client,onSelect,beforeSelect=()=>{},onError=()=>{},live,newOperation=operationId,defaultTitle=()=>'',onSessionsChange=()=>{},onSessionArchive=null,onSessionStop=null,onSessionFixTitle=null,isSessionRunning=null,isSessionPendingApproval=null,clock=globalThis,now=()=>Date.now(),storage=browserTabStorage()}){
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
  const menuCopyId=button('','复制会话 ID');menuCopyId.setAttribute('role','menuitem');menuCopyId.dataset.sessionAction='copy-id';
  const menuCopyLabel=doc.createElement('span');menuCopyLabel.textContent='复制会话 ID';
  const menuCopyHint=doc.createElement('span');menuCopyHint.className='workbench-session-id-hint';
  menuCopyId.append(menuCopyLabel,menuCopyHint);
  const menuArchive=button('归档');menuArchive.setAttribute('role','menuitem');menuArchive.dataset.sessionAction='archive';
  const menuStop=button('停止');menuStop.setAttribute('role','menuitem');menuStop.dataset.sessionAction='stop';
  sessionMenu.append(menuFixTitle,menuCopyId,menuArchive,menuStop);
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
    menuFixTitle.disabled=archived||!isCurrent||selecting||menuState.busy||!onSessionFixTitle;
    menuFixTitle.title=archived?'会话已归档':(!isCurrent?'请先切换到此工作区再修改标题':'修改会话标题');
    menuArchive.textContent=archived?'已归档':'归档';
    menuArchive.disabled=archived||selecting||menuState.busy;
    menuArchive.title=archived?'会话已归档':'归档此会话';
    const running=sessionRunning(branch,id)||sessionPendingApproval(branch,id);
    menuStop.disabled=!running||selecting||menuState.busy;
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
    const menuWidth=Math.min(box.width||200,Math.max(160,w-16));
    const gap=4,edge=8;
    const left=Math.max(edge,Math.min(r.right-menuWidth,w-menuWidth-edge));
    const top=r.bottom+gap+box.height<=h-edge?r.bottom+gap:Math.max(edge,r.top-box.height-gap);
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
      area.style.position='fixed';area.style.opacity='0';
      doc.body?.append(area);area.select?.();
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
  menuCopyId.onclick=()=>{
    if(!menuState)return;
    const id=menuState.id;
    closeSessionMenu({restoreFocus:true});
    void copyText(id).then(ok=>message(ok?'已复制会话 ID：'+id:'会话 ID：'+id));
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
        message('已归档会话');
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
        message('已发送停止请求');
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
  const branches=new Map(),pendingLoads=new Map(),createOperations=new Map(),opening=new Map();
  function open(id){
    const existing=opening.get(id);if(existing)return existing;
    const branch=branches.get(id);
    const request=Promise.resolve(client.open(id)).then(row=>{
      if(branch&&branches.get(id)===branch&&opening.get(id)===request)branch.opened=row;
      return row;
    }).finally(()=>{if(opening.get(id)===request)opening.delete(id);});
    opening.set(id,request);return request;
  }
  function message(text,error=false){const node=$('workbench-status');node.textContent=text;node.classList.toggle('is-error',error);}
  function pickerMessage(text,error=false){const node=$('workbench-directory-status');node.textContent=text;node.classList.toggle('is-error',error);}
  let pickerMode='local';
  const sshState={busy:false,generation:0,trustedFingerprint:null,pendingFingerprint:null,probeResult:null,mismatch:false};
  function sshDom(){
    const modeSsh=$('workbench-mode-ssh');
    if(!modeSsh)return null;
    return {
      modeLocal:$('workbench-mode-local'),modeSsh,
      localPane:$('workbench-local-pane'),sshPane:$('workbench-ssh-pane'),
      host:$('workbench-ssh-host'),port:$('workbench-ssh-port'),user:$('workbench-ssh-user'),id:$('workbench-ssh-id'),
      root:$('workbench-ssh-root'),authKind:$('workbench-ssh-auth-kind'),
      keyWrap:$('workbench-ssh-key-wrap'),keyPath:$('workbench-ssh-key-path'),
      passEnvWrap:$('workbench-ssh-pass-env-wrap'),passEnv:$('workbench-ssh-pass-env'),
      passwordEnvWrap:$('workbench-ssh-password-env-wrap'),passwordEnv:$('workbench-ssh-password-env'),
      probeCard:$('workbench-ssh-probe-card'),probeSummary:$('workbench-ssh-probe-summary'),probeFp:$('workbench-ssh-probe-fp'),
      trustBtn:$('workbench-ssh-trust'),installBtn:$('workbench-ssh-install'),
      probeBtn:$('workbench-ssh-probe'),confirmBtn:$('workbench-ssh-confirm'),
    };
  }
  function sanitizeConnId(raw){
    return String(raw||'').trim().replace(/[^A-Za-z0-9._:@-]+/g,'-').replace(/^[-]+|[-]+$/g,'').slice(0,128);
  }
  function buildSshTarget(ui){
    const host=(ui.host?.value??'').trim();
    const user=(ui.user?.value??'').trim();
    const rawPort=String(ui.port?.value??'22').trim();
    const port=/^\d{1,5}$/.test(rawPort)?Number(rawPort):NaN;
    const remote_root=(ui.root?.value??'').trim();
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
      if(!/^[A-Za-z_][A-Za-z0-9_]*$/.test(env))return {error:'密码环境变量名无效。'};
      auth={kind:'password_env',env};
    }else{
      const path=(ui.keyPath?.value??'').trim();
      const passEnv=(ui.passEnv?.value??'').trim();
      if(!path)return {error:'请输入私钥文件路径。'};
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
  }
  function resetSshProbe(ui){
    sshState.generation++;
    sshState.busy=false;
    sshState.trustedFingerprint=null;
    sshState.pendingFingerprint=null;
    sshState.probeResult=null;
    sshState.mismatch=false;
    if(ui?.probeCard){
      ui.probeCard.hidden=true;
      ui.probeCard.classList?.toggle?.('is-error',false);
    }
    if(ui?.probeSummary)ui.probeSummary.textContent='';
    if(ui?.probeFp){ui.probeFp.hidden=true;ui.probeFp.textContent='';}
    if(ui?.trustBtn)ui.trustBtn.hidden=true;
    if(ui?.installBtn)ui.installBtn.hidden=true;
  }
  const hostKeyFp=hk=>hk?.sha256_fingerprint??hk?.sha256??null;
  const hostKeyExpected=(hk,data)=>hk?.expected_fingerprint??data?.expected_sha256??null;
  function renderSshProbe(ui,res,err){
    if(!ui?.probeCard)return;
    ui.probeCard.hidden=false;
    ui.probeCard.classList?.toggle?.('is-error',false);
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
    if(st==='ready'){
      const ver=res?.expected_helper_version??res?.installed_helper_versions?.[0]??'';
      ui.probeSummary.textContent=`就绪${plat?' · '+plat:''}${ver?' · pa-helper '+ver:''}`;
      if(fp&&ui.probeFp){ui.probeFp.hidden=false;ui.probeFp.textContent=`${res.host_key.algorithm??'ssh'} · ${fp}`;}
      return;
    }
    if(res?.install_confirmation_required){
      const label=(st==='helper_version_mismatch'||st==='helper_upgrade_required')?'需升级 pa-helper':'缺少 pa-helper';
      ui.probeSummary.textContent=`${label}${plat?' · '+plat:''}${res?.expected_helper_version?' · 目标 '+res.expected_helper_version:''}`;
      if(ui.installBtn)ui.installBtn.hidden=false;
      return;
    }
    ui.probeCard.classList?.toggle?.('is-error',true);
    ui.probeSummary.textContent=res?.detail||`状态：${st??'不可用'}`;
  }
  function setPickerMode(mode){
    const ui=sshDom();
    pickerMode=ui&&mode==='ssh'?'ssh':'local';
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
    }
    pickerMessage('');
    busy();
  }
  async function runSshProbe({trustFingerprint=null}={}){
    const ui=sshDom();if(!ui||sshState.busy||selecting)return;
    const built=buildSshTarget(ui);
    if(built.error){pickerMessage(built.error,true);return;}
    const gen=++sshState.generation;
    const fp=trustFingerprint??sshState.trustedFingerprint;
    sshState.busy=true;pickerMessage('正在探测远端 SSH…');busy();
    try{
      const res=await client.sshProbe(built.target,fp);
      if(gen!==sshState.generation||!dialog.open||!live())return;
      if(fp)sshState.trustedFingerprint=fp;
      sshState.probeResult=res;
      renderSshProbe(ui,res,null);
      pickerMessage(res?.state==='ready'?'探测就绪':'');
    }catch(error){
      if(gen!==sshState.generation||!dialog.open||!live())return;
      sshState.probeResult=null;
      renderSshProbe(ui,null,error);
      pickerMessage('探测失败：'+note(error),true);
    }finally{
      if(gen===sshState.generation){sshState.busy=false;busy();}
    }
  }
  async function runSshInstall(){
    const ui=sshDom();if(!ui||sshState.busy||selecting)return;
    const built=buildSshTarget(ui);
    if(built.error){pickerMessage(built.error,true);return;}
    const gen=++sshState.generation;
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
    const lock=selecting||sshState.busy;
    $('workbench-directory-confirm').disabled=!folder?.current||folder.selectable===false||pathInput.value!==folder.current||browsing||lock;
    pathInput.disabled=$('workbench-directory-go').disabled=browsing||lock;
    $('workbench-directory-up').disabled=!folder?.current||browsing||lock;
    $('workbench-directory-cancel').disabled=lock;
    for(const btn of $('workbench-directory-list').querySelectorAll('button'))btn.disabled=browsing||lock;
    $('workbench-add').disabled=selecting;
    const ui=sshDom();
    if(ui){
      if(ui.modeLocal)ui.modeLocal.disabled=lock;
      ui.modeSsh.disabled=lock;
      for(const field of [ui.host,ui.port,ui.user,ui.id,ui.root,ui.authKind,ui.keyPath,ui.passEnv,ui.passwordEnv]){
        if(field)field.disabled=lock;
      }
      if(ui.probeBtn)ui.probeBtn.disabled=lock;
      if(ui.trustBtn)ui.trustBtn.disabled=lock||!sshState.pendingFingerprint;
      if(ui.installBtn)ui.installBtn.disabled=lock;
      if(ui.confirmBtn)ui.confirmBtn.disabled=lock||sshState.mismatch;
    }
    for(const branch of branches.values())mark(branch);
  }
  function button(text,label){const b=doc.createElement('button');b.type='button';b.textContent=text;if(label){b.setAttribute('aria-label',label);b.title=label;}return b;}
  function iconButton(name,label){const b=button('',label);b.append(uiIcon(doc,name));return b;}
  function nameLabel(className='',trigger,bindToNode=false){
    const node=doc.createElement('span'),label=doc.createElement('span'),approvalDot=doc.createElement('span'),spinner=doc.createElement('span');
    node.className='workbench-name'+(className?' '+className:'');label.className='workbench-name-text';
    approvalDot.className='workbench-approval-dot';approvalDot.hidden=true;
    approvalDot.setAttribute('role','img');approvalDot.setAttribute('aria-label','待审批');
    spinner.className='operation-spinner workbench-running-spinner';spinner.hidden=true;
    spinner.setAttribute('role','img');spinner.setAttribute('aria-label','运行中');
    node.append(label,approvalDot,spinner);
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
    const {item,toggle,panel,add,manage,name,runningSessions}=branch;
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
    branch.status.textContent=labels[item.status]??'';
    add.disabled=selecting;manage.disabled=selecting;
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
        menu.disabled=selecting;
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
    const isLoadingEmpty=branch.loading&&!branch.sessions.size;
    notice.textContent=isLoadingEmpty?'正在加载会话…':branch.error?'无法读取会话：'+note(branch.error):branch.loaded&&!branch.sessions.size?(branch.lifecycle==='archived'?'没有已归档的会话':'没有会话'):'';
    if(notice.dataset)notice.dataset.loading=isLoadingEmpty?'true':'false';
    retry.hidden=!branch.error;more.hidden=!branch.cursor;more.disabled=branch.loading;filter.disabled=branch.loading;
    filter.textContent=branch.lifecycle==='archived'?'返回活动会话':'已归档会话';
    filter.hidden=!branch.loaded&&!branch.error;
    applyBranchFilter(branch);
    syncEmptyState();
    mark(branch);
    const focusedBtn=focused?branch.sessionButtons.get(focused):null;
    if(focusedBtn&&!branchCollapsed(branch)&&!focusedBtn.entry.hidden)focusedBtn.open.focus();
    tooltip.position();
  }
  function load(branch,{more=false,force=false,opened=null}={}){
    if(!live()||(!force&&(branch.loading||(more?!branch.cursor:branch.loaded))))return;
    const pass=++branch.pass,cursor=more?branch.cursor:null,lifecycle=branch.lifecycle;
    branch.loading=true;branch.error=null;showSessions(branch);
    pendingLoads.set(branch,{pass,cursor,lifecycle,more,opened});pumpLoads();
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
    let running,pendingApproval;
    try{
      const activity=await client.activity(id);
      if(activity instanceof Set){running=activity;pendingApproval=new Set();}
      else{running=activity?.running instanceof Set?activity.running:new Set();pendingApproval=activity?.pendingApproval instanceof Set?activity.pendingApproval:new Set();}
    }catch(error){
      if(!current())return;
      if(error.status===401){onError(error);return;}
      // A directory page must never restart a worker just to draw a badge.
      if(error.code===-32012){branch.ready=false;branch.opened=null;}
      running=new Set();pendingApproval=new Set();
    }
    if(!current()||(sameSet(running,branch.runningSessions)&&sameSet(pendingApproval,branch.pendingApprovalSessions)))return;
    branch.runningSessions=running;
    branch.pendingApprovalSessions=pendingApproval;
    mark(branch);if(id===selected?.id)markCurrent();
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
  async function readSessions(branch,{pass,cursor,lifecycle,more,opened}){
    const id=branch.item.id,current=()=>live()&&branches.get(id)===branch&&branch.pass===pass;
    const openedBeforeRead=branch.opened;
    let directory;
    try{
      // Browsing the archive explicitly still uses the scoped page, which
      // applies the archive retention policy. The default directory is read-only.
      directory=lifecycle==='archived'?null:await client.directorySessions(id,lifecycle,cursor);
      if(!current())return;
      // The summaries are independent of a worker, but this page's readiness
      // snapshot cannot undo an explicit open confirmed after the read began.
      const newerOpen=branch.opened!==openedBeforeRead?branch.opened:null;
      const row=newerOpen??directory?.workspace??opened??branch.opened??await open(id);
      if(!current())return;
      if(!directory)branch.opened=row;
      branch.item=row;rows=rows.map(item=>item.id===id?row:item);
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
      branch.error=error;onError(error);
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
    const name=nameLabel('workbench-project-name',toggle),status=doc.createElement('span');
    status.className='workbench-project-status';
    headingBody.append(name.node);toggle.append(chevron,headingBody);
    const add=iconButton('add'),manage=iconButton('more');add.dataset.workspaceNewSession='';manage.dataset.workspaceManage='';
    const tools=doc.createElement('div');tools.className='workbench-project-actions';tools.append(add,manage);
    manage.setAttribute('aria-haspopup','dialog');manage.setAttribute('aria-controls','workbench-management-dialog');
    const panel=doc.createElement('div');panel.dataset.workspaceSessions='';
    const panelId='workbench-sessions-'+item.id;panel.id=panelId;toggle.setAttribute('aria-controls',panelId);
    const items=doc.createElement('ul'),notice=doc.createElement('p');notice.className='workbench-branch-note';notice.setAttribute('role','status');
    const actions=doc.createElement('div');actions.className='workbench-branch-actions';
    const more=button('加载更多'),retry=button('重试'),filter=button('已归档会话');more.hidden=retry.hidden=filter.hidden=true;
    actions.append(retry,more,filter);panel.append(items,notice,actions);head.append(toggle,status,tools);li.append(head,panel);
    const branch={item,li,toggle,panel,add,manage,name,status,items,notice,more,retry,filter,pass:0,ready:false,loading:false,inFlight:false,loaded:false,error:null,collapsed:collapsedByWorkspace[item.id]??true,
      searchAutoExpanded:false,searchToggleOverride:null,
      lifecycle:'active',cursor:null,opened:null,sessions:new Map(),activeSessions:[],sessionButtons:new Map(),runningSessions:new Set(),pendingApprovalSessions:new Set()};
    toggle.onclick=()=>toggleBranch(branch);
    add.onclick=()=>void run(()=>open(item.id),null,{create:true});
    manage.onclick=()=>{manageTrigger=doc.activeElement??null;void manageWorkspace(item.id);};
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
      branch.filter.hidden=!branch.loaded&&!branch.error;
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
      branch.filter.hidden=!branch.loaded&&!branch.error;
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
    if(!empty.hidden)empty.textContent=total?'无匹配':'[空]';
  }
  function renderList(){
    const output=$('workbench-list');
    // Keep the full registry for deep links, including the historical default.
    // Archived workspaces are deliberately omitted here: they are low-frequency
    // management and live in Settings -> 已归档工作区.
    const visible=rows.filter(row=>!isArchivedWorkspace(row));
    const ids=new Set(visible.map(row=>row.id));
    for(const [id,branch] of branches)if(!ids.has(id)){if(menuState?.branch===branch)closeSessionMenu();branch.li.remove();branches.delete(id);pendingLoads.delete(branch);}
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
    rows=workspaces;selected=current;selecting=false;filterQuery='';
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
    if(branch){branch.opened=selected;load(branch);noteReady(branch,selected);pumpLoads();}
    publishCurrentSessions();
  }
  function setCurrent(row){
    // Preserve branch results (including archivals) received during the open.
    selected=row;
    rows=rows.some(item=>item.id===row.id)?rows.map(item=>item.id===row.id?row:item):[...rows,row];
    renderList();
    bindCurrentBranch();
  }
  function reset(){sshState.busy=false;resetSshProbe(sshDom());
    scopeGeneration++;browseGeneration++;selecting=false;browsing=false;selected=null;sessionId=null;rows=[];filterQuery='';
    const search=$('workbench-search');if(search)search.value='';
    clock.clearInterval(activityTimer);activityTimer=null;clock.clearInterval(timeTimer);timeTimer=null;tooltip.close();closeSessionMenu();
    pendingLoads.clear();createOperations.clear();opening.clear();renderList();
    if(dialog.open)dialog.close();
    $('workbench-add').hidden=true;$('workbench-managed').hidden=true;$('workbench-legacy-note').hidden=true;message('');
  }
  function showLegacy(){reset();$('workbench-sessions').hidden=false;$('workbench-legacy-note').hidden=false;}
  function setSession(id){if(id===sessionId)return;sessionId=id;for(const branch of branches.values())mark(branch);}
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
  async function refresh(){
    const generation=scopeGeneration,pass=++listPass;
    const valid=()=>generation===scopeGeneration&&pass===listPass&&live();
    try{
      const list=await client.list();if(!valid())return;
      rows=list;renderList();message('');
      for(const branch of branches.values())load(branch,{force:true});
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
  function close(){if(selecting)return;dialog.close();}
  async function run(launch,session,{picker=false,create=false,manage=false,failed=()=>{},wanted=()=>true,replace=false}={}){
    if(selecting&&(!replace||pickerSelecting)){failed();return false;}
    const generation=scopeGeneration,pass=++selectionPass;
    const active=()=>generation===scopeGeneration&&pass===selectionPass&&live();
    selecting=true;pickerSelecting=picker;busy();
    const report=(text,isError)=>picker?pickerMessage(text,isError):message(text,isError);
    report('正在打开工作区…');
    try{
      if(!picker)beforeSelect();
      const row=await launch();if(!active()||!wanted())return false;
      // Core registers the same directory idempotently; remember whether this
      // was already present so the picker can say so (WDA-011).
      const known=rows.some(item=>item.id===row.id||item.path===row.path);
      rows=rows.some(item=>item.id===row.id)?rows.map(item=>item.id===row.id?row:item):[...rows,row];
      if(isArchivedWorkspace(row))renderList();
      if(picker){
        renderList();
        message(known?'该目录已登记为「'+row.name+'」；未重复添加。':'已登记工作区「'+row.name+'」。');
        report(known?'该目录已登记为「'+row.name+'」；未重复添加。':'');
        dialog.close();
        const branch=branches.get(row.id);if(branch){setCollapsed(branch,false);branch.opened=row;void load(branch,{force:true});}return true;
      }
      let created=null,record=null;
      if(create){
        beforeSelect();if(isArchivedWorkspace(row))throw new Error('归档工作区不能新建会话。');
        const operation=createOperations.get(row.id)??newOperation();createOperations.set(row.id,operation);
        created=await client.create(row,operation,defaultTitle());
        if(!active()||!wanted())return false;
        createOperations.delete(row.id);session=created.id;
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
      try{await onSelect(row,session,{manage,record:created??record,trigger:manage?manageTrigger:null});}
      finally{manageTrigger=null;if(created&&active()&&wanted()&&branch)void load(branch,{force:true});}
      return true;
    }catch(error){if(active()&&wanted()){failed(error);report((create?'无法新建或打开会话：':picker?'无法添加工作区：':WORKSPACE_OPEN_FAILED)+note(error),true);onError(error);}return false;}
    finally{if(active()){selecting=false;pickerSelecting=false;busy();}}
  }
  function switchTo(id,session,failed,wanted){return run(()=>open(id),session,{failed,wanted,replace:!!wanted});}
  function manageWorkspace(id,failed){return run(()=>open(id),null,{manage:true,failed});}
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
    $('workbench-add').onclick=()=>{if(dialog.open||selecting)return;origin=doc.activeElement;setPickerMode('local');resetSshProbe(sshDom());dialog.showModal();$('workbench-directory-cancel').focus();void browse(null);};
    $('workbench-directory-cancel').onclick=close;
    $('workbench-directory-up').onclick=()=>void browse(folder?.parent??null);
    pathInput.oninput=busy;
    $('workbench-directory-form').onsubmit=event=>{
      event.preventDefault();if(!dialog.open||selecting||browsing)return;
      const directory=pathInput.value;
      if(!directory.startsWith('/')){pickerMessage('请输入以 / 开头的宿主机绝对路径。',true);return;}
      void browse(directory);
    };
    $('workbench-directory-confirm').onclick=()=>{const directory=folder?.current;if(!directory||folder.selectable===false||directory!==pathInput.value||selecting||browsing)return;void run(()=>client.add(directory),null,{picker:true});};
    const ui=sshDom();
    if(ui){
      if(ui.modeLocal)ui.modeLocal.onclick=()=>setPickerMode('local');
      ui.modeSsh.onclick=()=>setPickerMode('ssh');
      const invalidate=()=>{resetSshProbe(ui);syncSshAuthVisibility(ui);busy();};
      for(const field of [ui.host,ui.port,ui.user,ui.id,ui.root,ui.keyPath,ui.passEnv,ui.passwordEnv]){
        if(field)field.oninput=invalidate;
      }
      if(ui.authKind)ui.authKind.onchange=invalidate;
      if(ui.probeBtn)ui.probeBtn.onclick=()=>void runSshProbe();
      if(ui.trustBtn)ui.trustBtn.onclick=()=>{if(!sshState.pendingFingerprint)return;void runSshProbe({trustFingerprint:sshState.pendingFingerprint});};
      if(ui.installBtn)ui.installBtn.onclick=()=>void runSshInstall();
      if(ui.confirmBtn)ui.confirmBtn.onclick=()=>{
        if(sshState.busy||selecting||sshState.mismatch)return;
        const built=buildSshTarget(ui);
        if(built.error){pickerMessage(built.error,true);return;}
        void run(()=>client.addSsh(built.target),null,{picker:true});
      };
    }
    dialog.addEventListener('cancel',event=>{event.preventDefault();close();});
    dialog.addEventListener('close',()=>{if(dialog.open)return;browseGeneration++;browsing=false;folder=null;sshState.busy=false;resetSshProbe(sshDom());setPickerMode('local');if(live())origin?.focus?.();origin=null;});
    return api;
  }
  function chrome(){
    const visible=rows.filter(row=>!isArchivedWorkspace(row));
    const current=selected?{...selected,archived:isArchivedWorkspace(selected)}:null;
    return {total:visible.length,names:visible.map(row=>row.name),current};
  }
  const api={initialize,setCurrent,open,reset,showLegacy,message,switchTo,manage:manageWorkspace,setSession,refresh,refreshCurrent,refreshActivity,refreshSessionStatus,noteSessionActivity,noteCurrentLifecycle,resolveLink:hash=>resolveWorkbenchLink(hash,rows),bind,isOpen:()=>dialog.open,chrome};
  return api;
}
