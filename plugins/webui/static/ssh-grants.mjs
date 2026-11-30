import {activeSession,context,current} from './state.mjs';
import {$,status} from './views/dom.mjs';
import {el} from './renderers/safe.mjs';
import {formatLocalTime} from './time.mjs';

const uuid=v=>typeof v==='string'&&/^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i.test(v)&&!/^0{8}-0{4}-0{4}-0{4}-0{12}$/.test(v);
const plain=v=>v&&typeof v==='object'&&!Array.isArray(v);
const closed=(v,keys)=>plain(v)&&Object.keys(v).length===keys.length&&keys.every(k=>Object.hasOwn(v,k));
const time=v=>typeof v==='string'&&v.length<=64&&/^\d{4}-\d{2}-\d{2}T/.test(v)&&Number.isFinite(Date.parse(v));
function source(v) {
  if(!closed(v,['workspace_id','connection_id','configuration_sha256','host','port','user','host_key_sha256','scope','execute','write'])||!uuid(v.workspace_id)||typeof v.connection_id!=='string'||!(/^[A-Za-z0-9][A-Za-z0-9_-]{0,63}$/).test(v.connection_id)||!(/^[a-f0-9]{64}$/).test(v.configuration_sha256)||typeof v.host!=='string'||!v.host.length||v.host.length>253||/[\s<>\u0000-\u001f\u007f]/u.test(v.host)||!Number.isInteger(v.port)||v.port<1||v.port>65535||typeof v.user!=='string'||!(/^[A-Za-z0-9][A-Za-z0-9_-]{0,63}$/).test(v.user)||!(/^SHA256:[A-Za-z0-9+/]{42}[AEIMQUYcgkosw048]$/).test(v.host_key_sha256)||!['account_readonly','account_readwrite'].includes(v.scope)||typeof v.execute!=='boolean'||typeof v.write!=='boolean'||(v.write&&v.scope!=='account_readwrite'))throw Error('SSH 目标格式无效');
  return {...v};
}
export function parseSshConnections(v){
  if(!closed(v,['connections'])||!Array.isArray(v.connections)||v.connections.length>8)throw Error('SSH 配置列表无效');
  const rows=v.connections.map(source);if(new Set(rows.map(s=>s.connection_id)).size!==rows.length)throw Error('SSH 目标重复');return rows;
}
function grant(v){
  if(!closed(v,['grant_id','target','scope','created_by','workspace_id','consumer_session_id','source','created_at'])||!['grant_id','created_by','workspace_id','consumer_session_id'].every(k=>uuid(v[k]))||v.target!=='remote_ssh'||!['read','read_execute','read_write','read_execute_write'].includes(v.scope)||!time(v.created_at))throw Error('SSH 授权格式无效');
  const s=source(v.source),expected=s.write&&s.execute?'read_execute_write':s.write?'read_write':s.execute?'read_execute':'read';if(s.workspace_id!==v.workspace_id||v.scope!==expected)throw Error('SSH 工作区或范围不匹配');return {...v,source:s};
}
export function parseSshGrants(v){
  if(!closed(v,['version','target','scope','grants','history'])||v.version!==1||v.target!=='remote_ssh'||v.scope!=='read'||!Array.isArray(v.grants)||v.grants.length>128)throw Error('SSH 授权列表无效');
  const grants=v.grants.map(grant),h=v.history;
  if(new Set(grants.map(g=>g.grant_id)).size!==grants.length||!closed(h,['retention','limit','truncated','events'])||h.retention!=='current_client_memory'||h.limit!==128||typeof h.truncated!=='boolean'||!Array.isArray(h.events)||h.events.length>128)throw Error('SSH 授权记录无效');
  const seen=new Set(),events=h.events.map(e=>{
    if(!closed(e,['event_id','action','grant','occurred_at'])||!uuid(e.event_id)||seen.has(e.event_id)||!['created','revoked'].includes(e.action)||!time(e.occurred_at))throw Error('SSH 授权事件无效');seen.add(e.event_id);return {...e,grant:grant(e.grant)};
  });return {grants,events,truncated:h.truncated};
}

export function createSshGrants(state,{rpc,onError}){
  let lifetime='',version=0,busy=false,reading=false,stale=true,connections=[],grants=[],events=[],truncated=false;
  const supported=()=>state.authenticated&&!!state.session&&state.capabilities.has('grant.remote_ssh')&&state.capabilities.has('ssh.connections.list');
  const eligible=()=>supported()&&activeSession(state)&&state.sshConnectionReady===true&&!state.busy.has('lifecycle');
  const allowed=()=>eligible()&&!busy&&!reading&&!stale;
  const checks=new Map();
  function metadata(s){const box=el(document,'div','ssh-target');for(const [k,v] of [['连接 ID',s.connection_id],['主机',s.host],['端口',s.port],['账号',s.user],['主机密钥指纹',s.host_key_sha256],['写入权限',s.write?'允许':'不允许'],['执行权限',s.execute?'允许':'不允许']])box.append(el(document,'p','history-reference',`${k}：${v}`));return box;}
  const permission=s=>`${s.write?'全部可读路径写入':''}${s.write&&s.execute?'、':''}${s.execute?'执行非交互命令':''}`;
  function render(){
    const next=[state.epoch,state.connectionEpoch,state.authenticated,supported(),eligible()].join(':');
    if(lifetime!==next){lifetime=next;version++;busy=false;reading=false;stale=true;connections=[];grants=[];events=[];checks.clear();status('ssh-grant-status','请刷新并核对 SSH 目标；授权默认关闭。');}
    $('ssh-grants').hidden=!supported();$('ssh-grant-consumer').textContent=state.session?`接收内容的主会话：${state.session.title??''} · ${state.session.id}`:'';
    $('ssh-grant-refresh').disabled=!eligible()||busy||reading;
    $('ssh-grant-connections').replaceChildren(...connections.map(s=>{
      const row=el(document,'li','card');row.append(metadata(s));
      const label=el(document,'label','check'),check=el(document,'input');check.type='checkbox';check.checked=checks.get(s.connection_id)===true;check.disabled=!allowed();check.dataset.sshConfirm=s.connection_id;
      check.onchange=()=>{checks.set(s.connection_id,check.checked===true);render();};label.append(check,el(document,'span','',`我已核对目标和完整指纹，授权该远端账号全部可读路径${s.write||s.execute?`，并允许${permission(s)}`:''}`));row.append(label);
      const button=el(document,'button','',`授予 SSH 只读${s.write?'、写入':''}${s.execute?'与执行':''}权限`);button.type='button';button.dataset.sshGrant=s.connection_id;button.disabled=!allowed()||checks.get(s.connection_id)!==true||grants.some(g=>g.consumer_session_id===state.session.id&&g.source.connection_id===s.connection_id);button.onclick=()=>void create(s.connection_id);row.append(button);return row;
    }));
    $('ssh-grant-list').replaceChildren(...grants.filter(g=>g.consumer_session_id===state.session?.id).map(g=>{const row=el(document,'li','card');row.append(el(document,'strong','',`已授权：该远端账号全部可读路径${g.source.write||g.source.execute?`，并允许${permission(g.source)}`:''}`),metadata(g.source));const b=el(document,'button','','撤销 SSH 授权');b.type='button';b.dataset.sshRevoke=g.grant_id;b.disabled=!allowed();b.onclick=()=>void revoke(g.grant_id);row.append(b);return row;}));
    $('ssh-grant-records').replaceChildren(...events.filter(e=>e.grant.consumer_session_id===state.session?.id).map(e=>{const row=el(document,'li','card');row.append(el(document,'strong','',`${e.action==='created'?'授予':'撤销'} SSH ${e.grant.source.execute||e.grant.source.write?`只读与${e.grant.source.write?'写入':''}${e.grant.source.write&&e.grant.source.execute?'/':''}${e.grant.source.execute?'执行':''}`:'只读'} · ${formatLocalTime(e.occurred_at)??'不可得'}`),metadata(e.grant.source));return row;}));
    $('ssh-grant-record-note').textContent='仅保留本次登录最近 128 条记录；记录不代表当前权限。'+(truncated?'较早记录已超出保留范围。':'')+(stale?'状态待核对，请刷新。':'');
  }
  function ticket(){const c=context(state),socket=state.connectionEpoch,id=++version;return()=>current(state,c)&&socket===state.connectionEpoch&&id===version&&eligible();}
  async function refresh({automatic=false}={}){
    render();if(!eligible()||busy||reading)return false;const previous=automatic?new Map(checks):new Map(),oldSources=new Map(connections.map(s=>[s.connection_id,JSON.stringify(s)]));const valid=ticket();reading=true;stale=true;checks.clear();render();
    try{const [c,g]=await Promise.all([rpc.call('ssh.connections.list',{consumer_session_id:state.session.id}),rpc.call('grant.list',{})]);if(!valid())return false;
      const rows=parseSshConnections(c),parsed=parseSshGrants(g?.remote_ssh);connections=rows;({grants,events,truncated}=parsed);for(const s of rows)if(previous.get(s.connection_id)===true&&oldSources.get(s.connection_id)===JSON.stringify(s))checks.set(s.connection_id,true);stale=false;status('ssh-grant-status',rows.length?'请核对目标后逐项明确授权。':'未配置 SSH 目标。');return true;
    }catch(e){if(valid()){connections=[];grants=[];events=[];stale=true;onError(e,'ssh-grant-status');}return false;}finally{if(valid()){reading=false;render();}}
  }
  async function mutate(method,params){
    const c=context(state),socket=state.connectionEpoch,valid=ticket();const same=()=>current(state,c)&&socket===state.connectionEpoch;busy=true;stale=true;checks.clear();render();
    try{await rpc.call(method,params);if(!valid())return false;busy=false;return await refresh();}
    catch(e){if(valid())onError(e,'ssh-grant-status');return false;}finally{if(same()){busy=false;render();}}
  }
  async function create(id){render();if(!allowed()||checks.get(id)!==true)return false;const s=connections.find(s=>s.connection_id===id);if(!s)return false;return mutate('grant.grant',{target:'remote_ssh',consumer_session_id:state.session.id,connection_id:id,scopes:['read'].concat(s.execute?['execute']:[],s.write?['write']:[]),expected_configuration_sha256:s.configuration_sha256,confirm:true});}
  async function revoke(id){render();if(!allowed()||!grants.some(g=>g.grant_id===id&&g.consumer_session_id===state.session.id))return false;return mutate('grant.revoke',{grant_id:id});}
  function noteRevoked(p){if(p?.target!=='remote_ssh')return;version++;reading=false;stale=true;checks.clear();grants=grants.filter(g=>g.grant_id!==p.grant_id);status('ssh-grant-status','SSH 授权已变更，请刷新核对。');render();}
  $('ssh-grant-refresh').onclick=()=>void refresh();return {render,refresh,create,revoke,noteRevoked};
}
