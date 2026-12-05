import {memberPageFromHash,operationId,sessionIdFromHash} from './state.mjs';
import {humanizeError} from './rpc.mjs';
import {bindDialogFocusTrap} from './dialog-focus.mjs';
import {MISSING_WORKSPACE_ID,WORKSPACE_OPEN_FAILED} from './workspace-copy.mjs';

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
      const ids=result?.running_session_ids??[]; // Older workers don't publish run activity.
      // The host verifies the worker's identity. Migrated routes can have a
      // different UUID from the worker's persistent workspace UUID.
      if(!workspaceId(result?.workspace?.workspace_id)||!Array.isArray(ids)||ids.some(value=>!workspaceId(value)))throw new Error('宿主返回了无效的运行状态。');
      return new Set(ids.map(workspaceId));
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

export function createWorkbenchView({document:doc=globalThis.document,client,onSelect,beforeSelect=()=>{},onError=()=>{},live,newOperation=operationId,defaultTitle=()=>'',onListChange=()=>{},onSessionsChange=()=>{},clock=globalThis}){
  const $=id=>doc.getElementById(id);
  const dialog=$('workbench-directory-dialog'),pathInput=$('workbench-directory-path');
  const currentLabel=$('workbench-current'),tooltip=createNameTooltip(doc,clock);
  let currentName=null,currentSuffix=null,activityTimer=null;
  // WDA-005: the picker already restores its own trigger on close, so only the
  // Tab/Shift+Tab boundary is generic here.
  bindDialogFocusTrap(dialog,{document:doc});
  let folder=null,origin=null,manageTrigger=null,browseGeneration=0,scopeGeneration=0,browsing=false,selecting=false,selectionPass=0,pickerSelecting=false,selected=null,sessionId=null,rows=[];
  let inFlightLoads=0,listPass=0;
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
  function busy(){
    $('workbench-directory-confirm').disabled=!folder?.current||folder.selectable===false||pathInput.value!==folder.current||browsing||selecting;
    pathInput.disabled=$('workbench-directory-go').disabled=browsing||selecting;
    $('workbench-directory-up').disabled=!folder?.current||browsing||selecting;
    $('workbench-directory-cancel').disabled=selecting;
    for(const btn of $('workbench-directory-list').querySelectorAll('button'))btn.disabled=browsing||selecting;
    $('workbench-add').disabled=selecting;
    for(const branch of branches.values())mark(branch);
  }
  function button(text,label){const b=doc.createElement('button');b.type='button';b.textContent=text;if(label)b.setAttribute('aria-label',label);return b;}
  function nameLabel(className='',trigger){
    const node=doc.createElement('span'),label=doc.createElement('span'),spinner=doc.createElement('span');
    node.className='workbench-name'+(className?' '+className:'');label.className='workbench-name-text';
    spinner.className='operation-spinner workbench-running-spinner';spinner.hidden=true;
    spinner.setAttribute('role','img');spinner.setAttribute('aria-label','运行中');
    node.append(label,spinner);
    if(!trigger)node.tabIndex=0;
    tooltip.bind(trigger??node,label);
    return {node,set(value,running){if(label.textContent!==value)label.textContent=value;spinner.hidden=!running;}};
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
    currentName.set(selected.name,!!branches.get(selected.id)?.runningSessions.size);
    currentSuffix.textContent=isArchivedWorkspace(selected)?' · 已归档':' · 活动';
    currentLabel.dataset.workspaceId=selected.id;currentLabel.hidden=false;
  }
  function mark(branch){
    const {item,add,manage,name,path,runningSessions}=branch;
    name.set(item.name,runningSessions.size>0);path.textContent=item.path;path.title=item.path;
    branch.li.classList.toggle('workbench-project-current',item.id===selected?.id);
    branch.status.textContent=labels[item.status]??'';
    add.disabled=selecting;manage.disabled=selecting;
    add.setAttribute('aria-label','在 '+item.name+' 新建会话');manage.setAttribute('aria-label','管理 '+item.name);
    for(const [id,{open,name}] of branch.sessionButtons){
      name.set(branch.sessions.get(id).title||'未命名会话',runningSessions.has(id));
      if(item.id===selected?.id&&id===sessionId)open.setAttribute('aria-current','page');else open.removeAttribute('aria-current');
    }
  }
  function showSessions(branch){
    const {items,notice,retry,more,filter}=branch;
    const id=doc.activeElement?.dataset?.sessionId;
    const focused=branch.sessionButtons.get(id)?.open===doc.activeElement?id:null;
    const list=[],buttons=new Map();
    for(const s of branch.sessions.values()){
      const entry=doc.createElement('li'),open=button(''),name=nameLabel('',open);open.dataset.sessionId=s.id;
      open.onclick=()=>void switchTo(branch.item.id,s.id);open.append(name.node);
      entry.append(open);list.push(entry);buttons.set(s.id,{open,name});
    }
    branch.sessionButtons=buttons;items.replaceChildren(...list);
    notice.textContent=branch.loading&&!branch.sessions.size?'正在加载会话…':branch.error?'无法读取会话：'+note(branch.error):branch.loaded&&!branch.sessions.size?(branch.lifecycle==='archived'?'没有已归档的会话':'没有会话'):'';
    retry.hidden=!branch.error;more.hidden=!branch.cursor;more.disabled=branch.loading;filter.disabled=branch.loading;
    filter.textContent=branch.lifecycle==='archived'?'返回活动会话':'已归档会话';
    filter.hidden=!branch.loaded&&!branch.error;
    mark(branch);
    if(focused)branch.sessionButtons.get(focused)?.open.focus();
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
  async function readActivity(branch){
    if(!branch.ready)return;
    const id=branch.item.id,current=()=>live()&&branches.get(id)===branch;
    let running;
    try{running=await client.activity(id);}
    catch(error){
      if(!current())return;
      if(error.status===401){onError(error);return;}
      // A directory page must never restart a worker just to draw a badge.
      if(error.code===-32012){branch.ready=false;branch.opened=null;}
      running=new Set();
    }
    if(!current()||(running.size===branch.runningSessions.size&&[...running].every(id=>branch.runningSessions.has(id))))return;
    branch.runningSessions=running;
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
      if(branch.runningSessions.size){branch.runningSessions=new Set();if(row.id===selected?.id)markCurrent();}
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
    const heading=doc.createElement('div');heading.className='workbench-project-heading';
    const name=nameLabel('workbench-project-name'),path=doc.createElement('div'),status=doc.createElement('span');
    path.className='workbench-project-path';status.className='workbench-project-status';
    heading.append(name.node,path);
    const add=button('＋'),manage=button('⋯');add.dataset.workspaceNewSession='';manage.dataset.workspaceManage='';
    const tools=doc.createElement('div');tools.className='workbench-project-actions';tools.append(add,manage);
    manage.setAttribute('aria-haspopup','dialog');manage.setAttribute('aria-controls','workbench-management-dialog');
    const panel=doc.createElement('div');panel.dataset.workspaceSessions='';
    const items=doc.createElement('ul'),notice=doc.createElement('p');notice.className='workbench-branch-note';notice.setAttribute('role','status');
    const actions=doc.createElement('div');actions.className='workbench-branch-actions';
    const more=button('加载更多'),retry=button('重试'),filter=button('已归档会话');more.hidden=retry.hidden=filter.hidden=true;
    actions.append(retry,more,filter);panel.append(items,notice,actions);head.append(heading,status,tools);li.append(head,panel);
    const branch={item,li,add,manage,name,path,status,items,notice,more,retry,filter,pass:0,ready:false,loading:false,inFlight:false,loaded:false,error:null,
      lifecycle:'active',cursor:null,opened:null,sessions:new Map(),activeSessions:[],sessionButtons:new Map(),runningSessions:new Set()};
    add.onclick=()=>void run(()=>open(item.id),null,{create:true});
    manage.onclick=()=>{manageTrigger=doc.activeElement??null;void manageWorkspace(item.id);};
    more.onclick=()=>void load(branch,{more:true});retry.onclick=()=>void load(branch,{force:true});
    filter.onclick=()=>{branch.lifecycle=branch.lifecycle==='active'?'archived':'active';branch.sessions.clear();branch.cursor=null;branch.loaded=false;void load(branch,{force:true});};
    return branch;
  }
  function workspaceMatches(row){
    const query=filterQuery.trim().toLowerCase();
    return !query||[row.name,row.path,row.id].some(value=>typeof value==='string'&&value.toLowerCase().includes(query));
  }
  function renderList(){
    const output=$('workbench-list');
    // Keep the full registry for deep links, including the historical default.
    // Archived workspaces are deliberately omitted here: they are low-frequency
    // management and live in Settings -> 已归档工作区.
    const visible=rows.filter(row=>!isArchivedWorkspace(row));
    const ids=new Set(visible.map(row=>row.id));
    for(const [id,branch] of branches)if(!ids.has(id)){branch.li.remove();branches.delete(id);pendingLoads.delete(branch);}
    let matched=0;
    for(const item of visible){
      let branch=branches.get(item.id);
      if(!branch){branch=branchFor(item);branches.set(item.id,branch);output.append(branch.li);}
      branch.item=item;branch.li.hidden=!workspaceMatches(item);
      if(!branch.li.hidden)matched+=1;
      mark(branch);
    }
    if(output)output.hidden=false;
    const empty=$('workbench-empty');
    if(empty){
      empty.hidden=matched>0;
      if(!empty.hidden)empty.textContent=visible.length?'没有匹配的工作区。':'暂无活动工作区。可添加目录；已归档工作区可在设置中心恢复。';
    }
    markCurrent();tooltip.position();onListChange();
  }
  function initialize(workspaces,current){
    rows=workspaces;selected=current;selecting=false;filterQuery='';
    const search=$('workbench-search');if(search)search.value='';
    $('workbench-add').hidden=false;$('workbench-sessions').hidden=true;$('workbench-main-empty').hidden=!!current;$('workbench-managed').hidden=false;$('workbench-legacy-note').hidden=true;
    renderList();busy();
    for(const branch of branches.values())load(branch);
    bindCurrentBranch();
    activityTimer??=clock.setInterval(refreshActivity,ACTIVITY_INTERVAL);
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
    renderList();bindCurrentBranch();
  }
  function reset(){
    scopeGeneration++;browseGeneration++;selecting=false;browsing=false;selected=null;sessionId=null;rows=[];filterQuery='';
    const search=$('workbench-search');if(search)search.value='';
    clock.clearInterval(activityTimer);activityTimer=null;tooltip.close();
    pendingLoads.clear();createOperations.clear();opening.clear();renderList();
    if(dialog.open)dialog.close();
    $('workbench-add').hidden=true;$('workbench-managed').hidden=true;$('workbench-main-empty').hidden=true;$('workbench-legacy-note').hidden=true;message('');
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
        const branch=branches.get(row.id);if(branch){branch.opened=row;void load(branch,{force:true});}return true;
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
    if(search)search.oninput=()=>{filterQuery=search.value;renderList();};
  }
  function bind(){
    bindSearch();
    doc.addEventListener('visibilitychange',()=>refreshActivity());
    $('workbench-add').onclick=()=>{if(dialog.open||selecting)return;origin=doc.activeElement;dialog.showModal();$('workbench-directory-cancel').focus();void browse(null);};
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
    dialog.addEventListener('cancel',event=>{event.preventDefault();close();});
    dialog.addEventListener('close',()=>{if(dialog.open)return;browseGeneration++;browsing=false;folder=null;if(live())origin?.focus?.();origin=null;});
    return api;
  }
  function chrome(){
    const visible=rows.filter(row=>!isArchivedWorkspace(row));
    const current=selected?{...selected,archived:isArchivedWorkspace(selected)}:null;
    return {total:visible.length,names:visible.map(row=>row.name),current};
  }
  const api={initialize,setCurrent,open,reset,showLegacy,message,switchTo,manage:manageWorkspace,setSession,refresh,refreshCurrent,refreshActivity,noteCurrentLifecycle,resolveLink:hash=>resolveWorkbenchLink(hash,rows),bind,isOpen:()=>dialog.open,chrome};
  return api;
}
