import {context,current,workspaceWritable,operationId} from './state.mjs';
import {formatLocalTime} from './time.mjs';
import {$,status} from './views/dom.mjs';
import {el} from './renderers/safe.mjs';

const uuid=value=>typeof value==='string'&&/^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i.test(value)&&value!=='00000000-0000-0000-0000-000000000000';
const time=value=>typeof value==='string'&&value.length<=64&&/^\d{4}-\d{2}-\d{2}T/.test(value)&&Number.isFinite(Date.parse(value));
const targets=['session_history','session_artifacts'];
const label=target=>target==='session_artifacts'?'工具文本产物':'历史';
function grant(value,target) {
  if(!value||!['grant_id','created_by','workspace_id','consumer_session_id','source_session_id'].every(key=>uuid(value[key]))
    ||value.consumer_session_id===value.source_session_id||!time(value.created_at)||!(value.target===target||(target==='session_history'&&value.target===undefined)))throw Error('会话历史授权格式无效');
  if(value.source_workspace_id!==undefined&&(!uuid(value.source_workspace_id)||value.source_workspace_id===value.workspace_id))throw Error('跨工作区授权来源无效');
  if(value.read_operation_id!==undefined&&(!value.source_workspace_id||!uuid(value.read_operation_id)))throw Error('跨工作区单次读取授权无效');
  if(value.lifetime!==undefined&&(value.lifetime!=='session'||target!=='session_history'||value.target!=='session_history'||value.source_workspace_id||value.read_operation_id))throw Error('会话有效期授权格式无效');
  if(value.selected!==undefined){
    const selected=value.selected,source=selected?.source;
    const item=['tool_artifact','input_image'].includes(source?.kind)&&uuid(source.source_id)&&Number.isInteger(source.ordinal)&&source.ordinal>=0&&source.ordinal<128;
    const document=source?.kind==='input_document'&&uuid(source.document_id)&&['docx','xlsx','pptx','pdf'].includes(selected.format);
    if(target!=='session_artifacts'||value.source_workspace_id||!(item||document)||!/^[0-9a-f]{64}$/.test(selected.expected_sha256))throw Error('逐项文档与工具成果授权格式无效');
  }
  return {...value};
}
export function parseHistoryGrants(value,target='session_history') {
  if(!value||value.version!==1||!targets.includes(target)||value.target!==target||value.scope!=='read'||!Array.isArray(value.grants)||value.grants.length>(target==='session_history'?160:32))throw Error('会话历史授权响应无效');
  const grants=value.grants.map(value=>grant(value,target)),history=value.history,ids=new Set(grants.map(row=>row.grant_id));
  if(ids.size!==grants.length||!history||history.retention!=='current_client_memory'||history.limit!==128||typeof history.truncated!=='boolean'||!Array.isArray(history.events)||history.events.length>128)throw Error('会话历史授权记录无效');
  const seen=new Set();
  const events=history.events.map(event=>{
    if(!event||!uuid(event.event_id)||seen.has(event.event_id)||!['granted','revoked','read_authorized','read_consumed'].includes(event.action)||!time(event.occurred_at)||!(uuid(event.actor)||event.actor==='core:session_lifecycle'))throw Error('会话历史授权记录无效');
    const parsed=grant(event.grant,target);
    if(['read_authorized','read_consumed'].includes(event.action)&&(!parsed.source_workspace_id||!parsed.read_operation_id))throw Error('跨工作区单次读取记录无效');
    seen.add(event.event_id);return {...event,grant:parsed};
  });
  return {grants,events,truncated:history.truncated};
}

export function createHistoryGrants(state,{rpc,onError,confirm=message=>typeof globalThis.confirm==='function'&&globalThis.confirm(message)}) {
  let target='session_history',epoch=-1,connection=-1,support=false,version=0,busy=false,confirming=false,reading=false,grants=[],contextGrants=[],events=[],stale=true,truncated=false;
  const supported=()=>state.authenticated&&!!state.session&&state.capabilities.has(`grant.${target}`);
  const workspace=()=>state.workspaceLifecycle?.workspace_id??state.session?.workspace_id??null;
  const writable=()=>workspaceWritable(state)&&!['archived','deleted'].includes(state.data?.metadata?.lifecycle);
  const managedContext=()=>state.workbench&&state.hostCapabilities.has('workbench.context_grant');
  const crossSupported=()=>state.capabilities.has('grant.cross_workspace')&&uuid(workspace());
  const sessionSupported=()=>target==='session_history'&&state.capabilities.has('grant.session_history.session_lifetime');
  const sameWorkspace=()=>$('history-grant-workspace').value.trim()==='';
  const sessionButton=el(document,'button','','授权至会话结束');
  sessionButton.type='button';sessionButton.id='history-grant-session';
  $('history-grant-form').append(sessionButton);
  const clear=(keepBusy=false)=>{version++;if(!keepBusy)busy=false;reading=false;grants=[];contextGrants=[];events=[];stale=true;truncated=false;};
  function render() {
    const lifetimeChanged=epoch!==state.epoch||connection!==state.connectionEpoch||!state.authenticated;
    const chosen=$('history-grant-target').value==='session_artifacts'?'session_artifacts':'session_history';
    const scopeChanged=target!==chosen;target=chosen;
    if(lifetimeChanged||scopeChanged||support!==supported()) {
      epoch=state.epoch;connection=state.connectionEpoch;support=supported();clear(!lifetimeChanged);
      if(lifetimeChanged){target='session_history';$('history-grant-target').value=target;$('history-grant-source').value='';$('history-grant-workspace').value='';support=supported();}
      status('history-grant-status','请刷新本次登录的授权状态。');
    }
    $('history-grant-target').disabled=busy||confirming;
    $('history-grant-source').disabled=busy||confirming;
    $('history-grant-legacy-source').hidden=managedContext();
    $('history-grant-workspace').disabled=managedContext()||busy||confirming||!crossSupported();
    $('history-grant-create').textContent=`授予${label(target)}读取`;
    $('history-grant-refresh').textContent=`刷新${label(target)}授权`;
    $('history-grants').hidden=!state.authenticated||!state.session||!targets.some(t=>state.capabilities.has(`grant.${t}`));
    $('history-grant-consumer').textContent=state.session?`接收内容的会话：${state.session.title??''} · ${state.session.id}`:'';
    $('history-grant-create').disabled=!supported()||busy||confirming||!writable();
    $('history-grant-refresh').disabled=!supported()||busy||confirming||reading;
    sessionButton.hidden=!sessionSupported();
    sessionButton.disabled=!supported()||busy||confirming||!writable()||!sameWorkspace();
    $('history-grant-options').replaceChildren(...state.sessions.filter(s=>s.id!==state.session?.id).map(s=>{
      const option=el(document,'option','',s.title??s.id);option.value=s.id;option.setAttribute('label',s.title??s.id);return option;
    }));
    $('history-grant-list').replaceChildren(...grants.filter(g=>g.consumer_session_id===state.session?.id).map(g=>{
      const row=el(document,'li','card');row.append(el(document,'p','history-reference',`来源会话：${g.source_session_id}`),el(document,'p','hint',`授权时间：${formatLocalTime(g.created_at)??'不可得'}`));
      if(g.selected){
        const source=g.selected.source,identity=source.kind==='input_document'
          ?`仅此 ${g.selected.format.toUpperCase()} 原件 · 文档 ${source.document_id}`:`${source.kind==='input_image'?'仅此原图 · 输入':'仅此工具成果 · 事件'} ${source.source_id} · 槽位 ${source.ordinal}`;
        row.append(el(document,'p','history-reference',`${identity} · SHA-256 ${g.selected.expected_sha256}`));
      }
      if(g.lifetime==='session')row.append(el(document,'p','hint','同工作区会话级授权：登出、重启后继续有效，直到撤销或任一会话或工作区归档、删除。'));
      if(g.source_workspace_id){
        row.append(el(document,'p','history-reference',`来源工作区：${g.source_workspace_id}`),el(document,'p','hint',g.read_operation_id?'一次新内容读取待使用。':'新内容读取需再次手动确认。'));
        const renew=el(document,'button','','确认下一次读取');renew.type='button';renew.dataset.historyRenew=g.grant_id;renew.disabled=busy||confirming||stale||!!g.read_operation_id||!crossSupported()||!writable();renew.onclick=()=>void authorizeNext(g.grant_id);row.append(renew);
      }
      const button=el(document,'button','','撤销读取授权');button.type='button';button.disabled=busy||confirming||stale;button.dataset.historyGrant=g.grant_id;button.onclick=()=>void revoke(g.grant_id);row.append(button);return row;
    }));
    for(const grant of contextGrants){
      const row=el(document,'li','card');
      const scope=grant.lifetime==='ten_minutes'?'10 分钟授权，至 '+formatLocalTime(grant.expires_at):'本次读取，可连续翻页';
      const revokeButton=el(document,'button','','撤销读取授权');
      revokeButton.type='button';revokeButton.disabled=busy||confirming||stale;
      revokeButton.onclick=()=>void revoke(grant.grant_id);
      row.append(el(document,'p','history-reference','来源会话：'+grant.source_session_id),
        el(document,'p','hint','来源工作区：'+grant.source_workspace_id),el(document,'p','hint',scope),revokeButton);
      $('history-grant-list').append(row);
    }
    $('history-grant-records').replaceChildren(...events.filter(e=>e.grant.consumer_session_id===state.session?.id).map(e=>{
      const action={granted:'授予',revoked:'撤销',read_authorized:'确认下一次',read_consumed:'使用一次授权进行'}[e.action];
      const row=el(document,'li','card');row.append(el(document,'strong','',`${action}${label(target)}读取 · ${formatLocalTime(e.occurred_at)??'不可得'}`),el(document,'p','history-reference',`来源会话：${e.grant.source_session_id}`),el(document,'p','hint',`操作者：${e.actor}`));
      if(e.grant.source_workspace_id)row.append(el(document,'p','history-reference',`来源工作区：${e.grant.source_workspace_id}`));return row;
    }));
    $('history-grant-record-note').textContent='本次登录两类会话授权共保留最近 128 条变更；这里显示当前会话和所选类型的记录；记录不代表当前授权。使用一次授权表示读取已获准，不保证读取成功。'+(truncated?'较早记录已超出保留范围。':'')+(stale?'状态待核对，请刷新。':'');
  }
  function ticket() {
    const ctx=context(state),socket=state.connectionEpoch,scope=target,id=++version;
    return ()=>current(state,ctx)&&socket===state.connectionEpoch&&id===version&&scope===target&&supported();
  }
  async function refresh() {
    render();if(!supported()||busy||confirming||reading)return false;
    const valid=ticket();reading=true;render();
    try {
      const [response,shared]=await Promise.all([
        rpc.call('grant.list',{}),
        managedContext()&&target==='session_history'
          ?rpc.host('workbench.context_grant.list',{workspace_id:state.workspaceId,session_id:state.session.id})
          :null,
      ]);
      if(!valid())return false;
      contextGrants=(shared?.grants??[]).filter(g=>g.consumer_session_id===state.session.id&&g.consumer_workspace_id===state.workspaceId);
      const value=parseHistoryGrants(response?.[target],target);
      ({grants,events,truncated}=value);stale=false;status('history-grant-status',contextGrants.length||grants.some(g=>g.consumer_session_id===state.session.id)?`当前会话已有显式${label(target)}读取授权。`:`本次登录尚未向当前会话授予${label(target)}读取。`);return true;
    }catch(error){if(valid()){grants=[];contextGrants=[];events=[];stale=true;onError(error,'history-grant-status');}return false;}
    finally{if(valid()){reading=false;render();}}
  }
  async function mutate(method,params) {
    render();if(!supported()||busy||confirming)return false;
    const ctx=context(state),socket=state.connectionEpoch,scope=target;
    const sameLifetime=()=>current(state,ctx)&&socket===state.connectionEpoch&&state.authenticated;
    const valid=()=>sameLifetime()&&scope===target&&supported();
    version++;busy=true;reading=false;stale=true;render();
    try {
      if(method.startsWith('workbench.'))await rpc.host(method,params);
      else await rpc.call(method,params);
      if(!valid())return false;busy=false;return await refresh();
    }
    catch(error){if(valid())onError(error,'history-grant-status');return false;}
    finally{if(sameLifetime()){busy=false;render();}}
  }
  async function create(sessionLifetime=false) {
    render();if(!supported()||busy||confirming||!writable())return false;
    const source=$('history-grant-source').value.trim().toLowerCase();
    if(!uuid(source)||source===state.session.id){status('history-grant-status','请选择其他会话，或输入其完整会话 ID。','is-error');return false;}
    const params={target,scopes:['read'],consumer_session_id:state.session.id,source_session_id:source};
    const foreign=managedContext()?'':$('history-grant-workspace').value.trim().toLowerCase();
    if(sessionLifetime){
      if(foreign||!sessionSupported())return false;
      const ctx=context(state),socket=state.connectionEpoch,revision=version;
      let accepted=false;confirming=true;render();
      try{accepted=confirm(`允许当前会话在其生命周期内搜索和读取同工作区来源会话的可见正文？\n接收会话：${params.consumer_session_id}\n来源会话：${source}\n授权在登出、重启后继续有效，直到撤销、任一会话或工作区归档或删除。不包含工具产物或间接来源。`)===true;}
      catch(error){onError(error,'history-grant-status');}
      finally{confirming=false;render();}
      if(!accepted||!current(state,ctx)||socket!==state.connectionEpoch||revision!==version||!sessionSupported()||!sameWorkspace()||!writable()||$('history-grant-source').value.trim().toLowerCase()!==source)return false;
      return mutate('grant.grant',{...params,lifetime:'session'});
    }
    if(foreign)return authorizeCross({...params,source_workspace_id:foreign},()=>$('history-grant-source').value.trim().toLowerCase()===source&&$('history-grant-workspace').value.trim().toLowerCase()===foreign);
    return mutate('grant.grant',params);
  }
  async function authorizeCross(params,unchanged=()=>true) {
    if(!supported()||busy||confirming||!writable()||!crossSupported()||!uuid(params.source_workspace_id)||params.source_workspace_id===workspace()){
      status('history-grant-status','跨工作区读取需要服务端支持，并填写其他工作区的完整 ID。','is-error');return false;
    }
    const ctx=context(state),socket=state.connectionEpoch,scope=target,space=workspace(),revision=version;
    let accepted=false;confirming=true;render();
    try{accepted=confirm(`允许当前会话读取一次其他工作区的${label(target)}？\n接收会话：${params.consumer_session_id}\n来源工作区：${params.source_workspace_id}\n来源会话：${params.source_session_id}\n每次搜索、翻页或片段读取都需再次确认。已读内容继续用于模型请求仍需此授权；撤销会阻断后续使用。`)===true;}
    catch(error){onError(error,'history-grant-status');}
    finally{confirming=false;render();}
    if(!accepted||!current(state,ctx)||socket!==state.connectionEpoch||scope!==target||space!==workspace()||revision!==version||!crossSupported()||!writable()||!unchanged())return false;
    try{return await mutate('grant.grant',{...params,confirm:true,operation_id:operationId()});}
    catch(error){onError(error,'history-grant-status');return false;}
  }
  async function authorizeNext(id) {
    render();const g=grants.find(g=>g.grant_id===id&&g.consumer_session_id===state.session?.id);
    if(!g||stale||!g.source_workspace_id||g.read_operation_id||g.workspace_id!==workspace())return false;
    return authorizeCross({target,scopes:['read'],consumer_session_id:g.consumer_session_id,source_session_id:g.source_session_id,source_workspace_id:g.source_workspace_id});
  }
  async function revoke(id) {
    render();if(!supported()||busy||confirming||stale)return false;
    if(contextGrants.some(g=>g.grant_id===id)){
      return mutate('workbench.context_grant.revoke',{workspace_id:state.workspaceId,session_id:state.session.id,grant_id:id});
    }
    const grant=grants.find(g=>g.grant_id===id&&g.consumer_session_id===state.session.id);
    if(!grant||(grant.lifetime==='session'&&!sessionSupported()))return false;
    return mutate('grant.revoke',grant.lifetime==='session'?{grant_id:id,lifetime:'session'}:{grant_id:id});
  }
  function noteRevoked(payload) {
    if(payload?.target!==target)return;
    version++;reading=false;grants=grants.filter(g=>g.grant_id!==payload.grant_id);stale=true;
    status('history-grant-status','授权已变更，请刷新核对。');render();
  }
  sessionButton.onclick=()=>void create(true);
  $('history-grant-workspace').oninput=()=>render();
  $('history-grant-target').onchange=()=>render();
  $('history-grant-form').onsubmit=event=>{event.preventDefault();void create();};
  $('history-grant-refresh').onclick=()=>void refresh();
  return {render,refresh,create,revoke,authorizeNext,noteRevoked};
}
