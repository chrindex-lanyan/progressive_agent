import {activeSession,context,current,workspaceWritable} from './state.mjs';
import {formatLocalTime} from './time.mjs';
import {$,status} from './views/dom.mjs';
import {el} from './renderers/safe.mjs';

const uuid=value=>typeof value==='string'&&/^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i.test(value)&&value!=='00000000-0000-0000-0000-000000000000';
const time=value=>typeof value==='string'&&value.length<=64&&/^\d{4}-\d{2}-\d{2}T/.test(value)&&Number.isFinite(Date.parse(value));
const path=value=>typeof value==='string'&&value.startsWith('/')&&value.split('/').some(Boolean)&&!value.split('/').includes('..')&&!/[\u0000-\u001f\u007f-\u009f\\]/u.test(value)&&new TextEncoder().encode(value).length<=4096;
const scopeLabel={read:'只读',read_write:'读写',read_execute:'读取与执行命令',read_write_execute:'读写与执行命令'};
function grant(value,version) {
  if(!value||!['grant_id','created_by','workspace_id','consumer_session_id','root_id'].every(key=>uuid(value[key]))||!time(value.created_at)||!path(value.root_path)||value.target!=='workspace_root'||!Object.hasOwn(scopeLabel,value.scope)||(version===1&&value.scope!=='read'))throw Error('附加根授权格式无效');
  if(version>=3&&(!Object.hasOwn(value,'document_read')||typeof value.document_read!=='boolean'))throw Error('附加根文档权限格式无效');
  if(version===4&&(!Object.hasOwn(value,'image_read')||typeof value.image_read!=='boolean'))throw Error('附加根图片权限格式无效');
  return {...value,document_read:version>=3&&value.document_read,image_read:version===4&&value.image_read};
}
export function parseRootGrants(value) {
  if(!value||![1,2,3,4].includes(value.version)||value.target!=='workspace_root'||value.scope!==(value.version===1?'read':'explicit')||!Array.isArray(value.grants)||value.grants.length>16)throw Error('附加根授权响应无效');
  const grants=value.grants.map(g=>grant(g,value.version)),history=value.history;
  if(new Set(grants.map(g=>g.grant_id)).size!==grants.length||!history||history.retention!=='current_client_memory'||history.limit!==128||typeof history.truncated!=='boolean'||!Array.isArray(history.events)||history.events.length>128)throw Error('附加根授权记录无效');
  const seen=new Set();
  const events=history.events.map(event=>{
    if(!event||!uuid(event.event_id)||seen.has(event.event_id)||!['granted','revoked'].includes(event.action)||!time(event.occurred_at)||!(uuid(event.actor)||event.actor==='core:session_lifecycle'))throw Error('附加根授权记录无效');
    seen.add(event.event_id);return {...event,grant:grant(event.grant,value.version)};
  });
  return {grants,events,truncated:history.truncated,documentReadSupported:value.version>=3,imageReadSupported:value.version===4};
}

export function createRootGrants(state,{rpc,onError}) {
  let epoch=-1,connection=-1,support=false,version=0,busy=false,reading=false,grants=[],events=[],stale=true,truncated=false;
  let documentReadSupported=false,imageReadSupported=false;
  const supported=()=>state.authenticated&&!!state.session&&state.capabilities.has('grant.workspace_roots');
  const documentReadChoice=()=>$('root-grant-document-read');
  const documentReadAvailable=()=>documentReadSupported&&activeSession(state);
  const imageReadChoice=()=>$('root-grant-image-read');
  const imageReadAvailable=()=>imageReadSupported&&!stale&&activeSession(state);
  const active=()=>workspaceWritable(state)&&!['archived','deleted'].includes(state.data?.metadata?.lifecycle);
  function render() {
    const lifetimeChanged=epoch!==state.epoch||connection!==state.connectionEpoch||!state.authenticated;
    if(lifetimeChanged||support!==supported()) {
      epoch=state.epoch;connection=state.connectionEpoch;support=supported();version++;reading=false;grants=[];events=[];stale=true;truncated=false;
      documentReadSupported=false;documentReadChoice().checked=false;
      imageReadSupported=false;imageReadChoice().checked=false;
      if(lifetimeChanged){busy=false;$('root-grant-path').value='';$('root-grant-mode').value='read';$('root-grant-execute').checked=false;}
      status('root-grant-status','请刷新本次登录的附加根授权。');
    }
    $('root-grants').hidden=!supported();
    $('root-grant-consumer').textContent=state.session?`接收内容的会话：${state.session.title??''} · ${state.session.id}`:'';
    $('root-grant-create').disabled=!supported()||busy||!active();
    $('root-grant-refresh').disabled=!supported()||busy||reading;
    $('root-grant-mode').disabled=!supported()||busy||!active();$('root-grant-execute').disabled=!supported()||busy||!active();
    $('root-grant-document-option').hidden=!documentReadSupported;
    const documentRead=documentReadChoice();
    documentRead.disabled=!supported()||!documentReadAvailable()||busy;
    if(!documentReadAvailable())documentRead.checked=false;
    $('root-grant-image-option').hidden=!imageReadSupported;
    const imageRead=imageReadChoice();
    imageRead.disabled=!supported()||!imageReadAvailable()||busy;
    if(!imageReadAvailable())imageRead.checked=false;
    $('root-grant-list').replaceChildren(...grants.filter(g=>g.consumer_session_id===state.session?.id).map(g=>{
      const row=el(document,'li','card');row.append(el(document,'strong','',scopeLabel[g.scope]),el(document,'p','history-reference',g.root_path),el(document,'p','hint',`根 ID：${g.root_id}`),documentScope(g));if(imageReadSupported)row.append(imageScope(g));
      const button=el(document,'button','','撤销附加根授权');button.type='button';button.disabled=busy||stale;button.dataset.rootGrant=g.grant_id;button.onclick=()=>void revoke(g.grant_id);row.append(button);return row;
    }));
    $('root-grant-records').replaceChildren(...events.filter(e=>e.grant.consumer_session_id===state.session?.id).map(e=>{
      const row=el(document,'li','card');row.append(el(document,'strong','',`${e.action==='granted'?'授予':'撤销'}${scopeLabel[e.grant.scope]}附加根 · ${formatLocalTime(e.occurred_at)??'不可得'}`),el(document,'p','history-reference',e.grant.root_path),el(document,'p','hint',`操作者：${e.actor}`),documentScope(e.grant));if(imageReadSupported)row.append(imageScope(e.grant));return row;
    }));
    $('root-grant-record-note').textContent='本次登录保留最近 128 条附加根授权变更；只显示当前会话；记录不代表当前授权。'+(truncated?'较早记录已超出保留范围。':'')+(stale?'状态待核对，请刷新。':'');
  }
  function documentScope(grant){return el(document,'p','hint',`文档解析：${grant.document_read?'已授权':'未授权'}`);}
  function imageScope(grant){return el(document,'p','hint',`图片读取：${grant.image_read?'已授权':'未授权'}`);}
  function ticket(){const ctx=context(state),socket=state.connectionEpoch,id=++version;return ()=>current(state,ctx)&&socket===state.connectionEpoch&&id===version&&supported();}
  async function refresh() {
    render();if(!supported()||busy||reading)return false;
    const valid=ticket();reading=true;render();
    try {const response=await rpc.call('grant.list',{});if(!valid())return false;({grants,events,truncated,documentReadSupported,imageReadSupported}=parseRootGrants(response?.workspace_roots));stale=false;status('root-grant-status',grants.some(g=>g.consumer_session_id===state.session.id)?'当前会话已有显式附加根授权。':'当前会话尚无本次登录授予的附加根。');return true;}
    catch(error){if(valid()){grants=[];events=[];stale=true;documentReadSupported=false;imageReadSupported=false;onError(error,'root-grant-status');}return false;}
    finally{if(valid()){reading=false;render();}}
  }
  async function mutate(method,params) {
    render();if(!supported()||busy)return false;
    const ctx=context(state),socket=state.connectionEpoch;
    const sameLifetime=()=>current(state,ctx)&&socket===state.connectionEpoch&&state.authenticated;
    version++;busy=true;reading=false;stale=true;render();
    try {await rpc.call(method,params);if(!sameLifetime()||!supported())return false;busy=false;return await refresh();}
    catch(error){if(sameLifetime()&&supported())onError(error,'root-grant-status');return false;}
    finally{if(sameLifetime()){busy=false;render();}}
  }
  async function create() {
    render();if(!supported()||busy||!active())return false;
    const root_path=$('root-grant-path').value.trim();
    if(!path(root_path)){status('root-grant-status','请填写 Core 主机上的完整目录路径；不能是根目录、父目录跳转或控制字符。','is-error');return false;}
    const mode=$('root-grant-mode').value;
    if(!['read','read_write'].includes(mode)){status('root-grant-status','请选择只读或读写权限。','is-error');return false;}
    const scopes=['read'];if(mode==='read_write')scopes.push('write');if($('root-grant-execute').checked===true)scopes.push('execute');
    const params={target:'workspace_root',scopes,consumer_session_id:state.session.id,root_path};
    const documentRead=documentReadChoice();
    if(documentReadAvailable()&&documentRead.checked===true)params.document_read=true;
    documentRead.checked=false;
    const imageRead=imageReadChoice();
    if(imageReadAvailable()&&imageRead.checked===true)params.image_read=true;
    imageRead.checked=false;
    return mutate('grant.grant',params);
  }
  async function revoke(id) {
    render();if(!supported()||busy||stale||!grants.some(g=>g.grant_id===id&&g.consumer_session_id===state.session.id))return false;
    return mutate('grant.revoke',{grant_id:id});
  }
  function noteRevoked(payload) {
    if(payload?.target!=='workspace_root')return;
    version++;reading=false;grants=grants.filter(g=>g.grant_id!==payload.grant_id);stale=true;
    status('root-grant-status','附加根授权已变更，请刷新核对。');render();
  }
  const advanced=$('root-grant-advanced');
  function clearCollapsedChoices(){
    if(advanced && !advanced.open){
      $('root-grant-execute').checked=false;documentReadChoice().checked=false;imageReadChoice().checked=false;
    }
  }
  if(advanced)advanced.ontoggle=clearCollapsedChoices;
  $('root-grant-form').onsubmit=event=>{event.preventDefault();clearCollapsedChoices();void create();};
  $('root-grant-refresh').onclick=()=>void refresh();
  return {render,refresh,create,revoke,noteRevoked};
}
