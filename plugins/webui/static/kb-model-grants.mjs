import {context,current,workspaceWritable} from './state.mjs';
import {formatLocalTime} from './time.mjs';
import {$,status} from './views/dom.mjs';
import {el} from './renderers/safe.mjs';

const TARGET='model_global_kb';
const label=scope=>scope==='write'?'写入':'读取';
const uuid=value=>typeof value==='string'&&/^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i.test(value)&&value!=='00000000-0000-0000-0000-000000000000';
const time=value=>typeof value==='string'&&value.length<=64&&/^\d{4}-\d{2}-\d{2}T/.test(value)&&Number.isFinite(Date.parse(value));
function grant(value) {
  if(!value||!['grant_id','created_by','workspace_id','consumer_session_id'].every(key=>uuid(value[key]))
      ||!time(value.created_at)||value.target!==TARGET||!['read','write'].includes(value.scope)||!uuid(value.source?.global_scope_id)
      ||Object.keys(value.source).length!==1)throw Error('主会话全局授权格式无效');
  return {...value,source:{...value.source}};
}
export function parseKbModelGrants(value,workspace=null,{write=false}={}) {
  const history=value?.history;
  if(!Array.isArray(value?.grants)||value.grants.length>32||history?.version!==1||history.retention!=='current_client_memory'
      ||history.limit!==128||typeof history.truncated!=='boolean'||!Array.isArray(history.events)||history.events.length>128)throw Error('主会话全局授权响应无效');
  const grants=value.grants.map(grant),seen=new Set();
  if(new Set(grants.map(g=>g.grant_id)).size!==grants.length)throw Error('主会话全局授权重复');
  const events=history.events.map(event=>{
    if(!event||!uuid(event.event_id)||seen.has(event.event_id)||!['granted','revoked'].includes(event.action)||!time(event.occurred_at))throw Error('主会话全局授权记录无效');
    seen.add(event.event_id);const parsed=grant(event.grant);
    if(event.actor!==parsed.created_by&&!(event.action==='revoked'&&event.actor==='core:session_lifecycle'))throw Error('主会话全局授权操作者无效');
    return {...event,grant:parsed};
  });
  const all=[...grants,...events.map(e=>e.grant)],first=all[0];
  if(!write&&all.some(g=>g.scope==='write'))throw Error('服务端未声明主会话全局写入授权能力');
  if(all.some(g=>(workspace&&g.workspace_id!==workspace)||g.created_by!==first.created_by
      ||g.workspace_id!==first.workspace_id||g.source.global_scope_id!==first.source.global_scope_id))throw Error('主会话全局授权归属不一致');
  return {grants,events,truncated:history.truncated};
}

export function createKbModelGrants(state,{rpc,onError}) {
  let key='',support=false,writeSupport=false,implicitRead=false,authority=0,version=0,busy=false,reading=false,grants=[],events=[],stale=true,truncated=false,needsRefresh=false;
  const supported=()=>state.authenticated&&!!state.session&&state.capabilities.has('grant.model_global_kb');
  const writeSupported=()=>supported()&&state.capabilities.has('grant.model_global_kb.write');
  const implicitReadSupported=()=>supported()&&state.capabilities.has('kb.model_global.implicit_read');
  const workspace=()=>state.workspaceLifecycle?.workspace_id??state.session?.workspace_id??null;
  const active=()=>workspaceWritable(state)&&state.data?.metadata?.lifecycle==='active';
  const selected=()=>grants.filter(g=>g.consumer_session_id===state.session?.id);
  const has=scope=>selected().some(g=>g.scope===scope);
  const createBlocked=scope=>!supported()||busy||reading||needsRefresh||!active()||(!stale&&has(scope))
    ||(scope==='read'&&implicitReadSupported())
    ||(scope==='write'&&(!writeSupported()||stale||(!implicitReadSupported()&&!has('read'))));
  function render() {
    const nextKey=JSON.stringify([state.epoch,state.connectionEpoch,state.session?.id,workspace(),state.authenticated]);
    const lifetimeChanged=key!==nextKey;
    if(lifetimeChanged||support!==supported()||writeSupport!==writeSupported()||implicitRead!==implicitReadSupported()) {
      key=nextKey;support=supported();writeSupport=writeSupported();implicitRead=implicitReadSupported();authority++;version++;reading=false;grants=[];events=[];stale=true;truncated=false;
      if(lifetimeChanged)busy=false;
      needsRefresh=busy;
      status('kb-model-grant-status',implicitRead?'全局资料可直接读取；可单独授权提交待审提案。':'可为当前主会话单独授权；已有授权请刷新核对。');
    }
    $('kb-model-grants').hidden=!supported();
    $('kb-model-grant-consumer').textContent=state.session?`接收内容的主会话：${state.session.title??''} · ${state.session.id}`:'';
    $('kb-model-grant-create').hidden=implicitRead;
    $('kb-model-grant-create').disabled=createBlocked('read');
    $('kb-model-grant-write').hidden=!writeSupported();$('kb-model-grant-write').disabled=createBlocked('write');
    $('kb-model-grant-write-note').hidden=!writeSupported();
    $('kb-model-grant-write-note').textContent=implicitRead
      ?'全局资料无需单独授予读取权限。写入授权仅允许提交待审提案，由人进入资料库逐条审核后才生效。'
      :'新增和修改先保存待审提案，人工审核后生效；删除另需逐次人工确认，授权不能代替确认。执行时还需读取权限，读写权限可分别撤销。';
    $('kb-model-grant-refresh').disabled=!supported()||busy||reading;
    $('kb-model-grant-list').replaceChildren(...selected().map(g=>{
      const row=el(document,'li','card');row.append(el(document,'strong','',g.scope==='read'?(implicitRead?'历史只读授权 · 不影响当前读取权限':'全局资料 · 只读'):'全局资料 · 写入（需审核）'),el(document,'p','history-reference',`授权 ID：${g.grant_id}`),el(document,'p','hint',`授予时间：${formatLocalTime(g.created_at)??'不可得'}`));
      const button=el(document,'button','',`撤销主会话${label(g.scope)}授权`);button.type='button';button.disabled=busy||reading||stale;button.dataset.kbModelGrant=g.grant_id;button.dataset.kbModelScope=g.scope;button.onclick=()=>void revoke(g.grant_id);row.append(button);return row;
    }));
    $('kb-model-grant-records').replaceChildren(...events.filter(e=>e.grant.consumer_session_id===state.session?.id).map(e=>{
      const row=el(document,'li','card');row.append(el(document,'strong','',`${e.action==='granted'?'授予':'撤销'}主会话全局${label(e.grant.scope)} · ${formatLocalTime(e.occurred_at)??'不可得'}`),el(document,'p','history-reference',`授权 ID：${e.grant.grant_id}`),el(document,'p','hint',`操作者：${e.actor}`));return row;
    }));
    $('kb-model-grant-record-note').textContent='本次登录保留最近 128 条变更，只显示当前主会话；记录不代表当前授权。'+(truncated?'较早记录已超出保留范围。':'')+(stale?'状态待核对，请刷新。':'');
  }
  function lifetime() {
    const ctx=context(state),socket=state.connectionEpoch,boundWorkspace=workspace();
    return ()=>current(state,ctx)&&socket===state.connectionEpoch&&boundWorkspace===workspace();
  }
  async function refresh({automatic=false}={}) {
    render();if(!supported()||busy||reading||(automatic&&needsRefresh))return false;
    const same=lifetime(),generation=authority,id=++version;
    const valid=()=>same()&&generation===authority&&id===version&&supported();
    reading=true;render();
    try {
      const response=await rpc.call('grant.list',{});if(!valid())return false;
      ({grants,events,truncated}=parseKbModelGrants(response?.model_global_kb,workspace(),{write:writeSupported()}));stale=false;needsRefresh=false;
      status('kb-model-grant-status',implicitRead?(has('write')?'可读取全局资料并提交待审提案。':'可读取全局资料；未授予提交全局提案权限。'):selected().length?`本次登录已授予当前主会话：${has('read')?'全局读取':''}${has('read')&&has('write')?'、':''}${has('write')?'全局写入（需审核）':''}。`:'本次登录尚未授予当前主会话全局资料权限。');return true;
    } catch(error) {
      if(valid()){grants=[];events=[];stale=true;needsRefresh=true;onError(error,'kb-model-grant-status');}return false;
    } finally {if(valid()){reading=false;render();}}
  }
  async function mutate(method,params,expected=null) {
    const same=lifetime(),generation=authority;
    const valid=()=>same()&&generation===authority&&supported();
    version++;busy=true;reading=false;stale=true;needsRefresh=true;render();
    try {
      const response=await rpc.call(method,params);if(!valid())return false;
      if(response?.target!==TARGET)throw Error('主会话全局授权响应目标不匹配，请刷新核对');
      let actual;
      if(method==='grant.grant') {
        if(!Array.isArray(response.grants)||response.grants.length!==1)throw Error('主会话全局授权响应数量无效，请刷新核对');
        actual=grant(response.grants[0]);
        if(actual.scope!==params.scopes[0])throw Error('主会话全局授权范围不匹配，请刷新核对');
        if(actual.consumer_session_id!==params.consumer_session_id)throw Error('主会话全局授权接收会话不匹配，请刷新核对');
      } else {
        actual=grant(response.grant);
        if(response.revoked!==true||!['grant_id','created_by','workspace_id','consumer_session_id','scope','created_at'].every(k=>actual[k]===expected[k])
            ||actual.source.global_scope_id!==expected.source.global_scope_id)throw Error('主会话全局撤权响应不匹配，请刷新核对');
      }
      if(workspace()&&actual.workspace_id!==workspace())throw Error('主会话全局授权工作区不匹配，请刷新核对');
      busy=false;return await refresh();
    } catch(error) {if(valid()){grants=[];onError(error,'kb-model-grant-status');}return false;}
    finally {if(same()){busy=false;render();}}
  }
  async function create(scope='read') {
    render();if(!['read','write'].includes(scope)||createBlocked(scope))return false;
    return mutate('grant.grant',{target:TARGET,scopes:[scope],consumer_session_id:state.session.id});
  }
  async function revoke(id) {
    render();const found=selected().find(g=>g.grant_id===id);
    if(!supported()||busy||reading||stale||!found)return false;
    return mutate('grant.revoke',{grant_id:id},found);
  }
  function noteRevoked(payload) {
    if(payload?.target!==TARGET||!uuid(payload.grant_id))return;
    version++;reading=false;grants=grants.filter(g=>g.grant_id!==payload.grant_id);stale=true;needsRefresh=true;
    status('kb-model-grant-status','主会话全局资料授权已变更，请刷新核对。');render();
  }
  $('kb-model-grant-create').onclick=()=>void create();
  $('kb-model-grant-write').onclick=()=>void create('write');
  $('kb-model-grant-refresh').onclick=()=>void refresh();
  return {render,refresh,create,revoke,noteRevoked};
}
