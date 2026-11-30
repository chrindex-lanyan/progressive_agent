import {context,current} from './state.mjs';
import {el,clipped} from './renderers/safe.mjs';
import {$,status} from './views/dom.mjs';
import {formatLocalTime} from './time.mjs';

const ACTIVE=new Set(['starting','running','cancelling']);
const MAX_OUTPUT_CHARS=65536;
const MAX_REFRESH_JOBS=8;
export function jobActive(job) {return ACTIVE.has(job?.status);}
export function jobStatus(job) {
  return ({starting:'接收中',running:'运行中',cancelling:'取消中',completed:'已完成',failed:'失败',cancelled:'已取消',interrupted:'已中断'})[job?.status]
    ?? clipped(String(job?.status??'未知'),60);
}
function sequence(value) {
  if(!Number.isSafeInteger(value)||value<0)throw new Error('后台输出 seq 不是非负安全整数');
  return value;
}
function bytes(base64) {
  if(typeof base64!=='string')throw new Error('后台输出缺少 base64');
  const binary=atob(base64);const result=new Uint8Array(binary.length);
  for(let index=0;index<binary.length;index++)result[index]=binary.charCodeAt(index);
  return result;
}
export function emptyJobOutput() {return {next_seq:0,has_more:false,output_bytes:0,output_truncated:false,chunks:[]};}
export function mergeJobOutput(previous,page) {
  const base=previous??emptyJobOutput();
  const result={...base,chunks:[...base.chunks]};
  const incoming=Array.isArray(page?.chunks)?page.chunks:[];
  for(const chunk of incoming) {
    const seq=sequence(chunk?.seq);
    if(seq<=result.next_seq)continue;
    if(chunk.stream!=='stdout'&&chunk.stream!=='stderr')throw new Error('后台输出 stream 无效');
    result.chunks.push({seq,stream:chunk.stream,offset:sequence(chunk.offset),bytes:bytes(chunk.data_base64)});
    result.next_seq=seq;
  }
  if(sequence(page?.next_seq)!==result.next_seq)throw new Error('后台输出游标不一致');
  result.has_more=page.has_more===true;
  result.output_bytes=sequence(page.output_bytes);
  result.output_truncated=page.output_truncated===true;
  if(result.chunks.length>131072)throw new Error('后台输出块数超过本地显示预算');
  return result;
}
function joinedChunks(record,stream) {
  const chunks=(record?.chunks??[]).filter(chunk=>chunk.stream===stream);
  const length=chunks.reduce((total,chunk)=>total+chunk.bytes.length,0);
  const joined=new Uint8Array(length);let offset=0;
  for(const chunk of chunks){joined.set(chunk.bytes,offset);offset+=chunk.bytes.length;}
  return new TextDecoder().decode(joined);
}
export function jobOutputText(record) {
  if(!record?.chunks?.length)return '尚无已保留输出。';
  let text=`标准输出
${joinedChunks(record,'stdout')}
标准错误
${joinedChunks(record,'stderr')}`;
  if(text.length>MAX_OUTPUT_CHARS)text=`…（仅显示末尾 64 KiB；完整输出仍由 Core 分页保存）…
${text.slice(-MAX_OUTPUT_CHARS)}`;
  return text;
}
function yesNo(value) {return value===true?'是':value===false?'否':'未知';}
function requestSummary(job) {
  const summary=job?.request?.summary;
  if(typeof summary==='string'&&summary)return clipped(summary,500);
  const scripts=job?.request?.arguments?.scripts;
  return Array.isArray(scripts)?'命令项 '+scripts.length+' 个':'非交互后台命令';
}

export function mergeJobSnapshot(current,incoming,changed) {
  const merged=new Map();
  for(const job of incoming)if(job&&typeof job.id==='string')merged.set(job.id,job);
  for(const job of current)if(job&&typeof job.id==='string'&&changed(job.id))merged.set(job.id,job);
  return [...merged.values()].sort((a,b)=>String(a.created_at).localeCompare(String(b.created_at))||a.id.localeCompare(b.id));
}

export function selectJobsForRefresh(jobs,openJobs) {
  const selected=[];
  for(const id of [...openJobs].reverse()) {
    const job=jobs.find(item=>item.id===id);
    if(job)selected.push(job);
  }
  for(const job of jobs.slice().reverse())if(jobActive(job)&&!openJobs.has(job.id))selected.push(job);
  return selected.slice(0,MAX_REFRESH_JOBS);
}

function olderJobSnapshot(incoming,current) {
  const incomingTime=String(incoming.updated_at??''),currentTime=String(current.updated_at??'');
  if(incomingTime&&currentTime&&incomingTime!==currentTime)return incomingTime<currentTime;
  return !incoming.finished_at&&!!current.finished_at;
}

export function createJobsView(state,{rpc,onChange,onError}) {
  let epoch=-1,jobs=[],outputs=new Map(),openJobs=new Set(),busy=new Set(),jobVersions=new Map(),reconcileId=0;
  let outputRequests=new Map(),outputRequestId=0,rows=new Map();
  function syncEpoch() {
    if(epoch===state.epoch)return;
    epoch=state.epoch;jobs=[];outputs=new Map();openJobs=new Set();busy=new Set();jobVersions=new Map();reconcileId=0;
    outputRequests=new Map();outputRequestId=0;
    for(const row of rows.values())row.node.remove();
    rows=new Map();
  }
  function upsert(job) {
    if(!job||typeof job.id!=='string'||job.session_id!==state.session?.id)return false;
    const index=jobs.findIndex(item=>item.id===job.id);
    if(index>=0&&olderJobSnapshot(job,jobs[index]))return false;
    jobVersions.set(job.id,(jobVersions.get(job.id)??0)+1);
    if(index<0)jobs.push(job);else jobs[index]=job;
    jobs.sort((a,b)=>String(a.created_at).localeCompare(String(b.created_at))||a.id.localeCompare(b.id));
    return true;
  }
  async function loadOutput(ctx,id,valid=()=>current(state,ctx)) {
    const request=++outputRequestId,previous=outputs.get(id)??emptyJobOutput();
    outputRequests.set(id,request);
    const page=await rpc.call('job.output',{session_id:ctx.session_id,job_id:id,after_seq:previous.next_seq,limit:32});
    if(!valid()||outputRequests.get(id)!==request)return false;
    if(page.job_id!==id||page.session_id!==ctx.session_id)throw new Error('后台输出响应身份不匹配');
    outputs.set(id,mergeJobOutput(previous,page));
    return page.has_more===true;
  }
  async function reconcile() {
    syncEpoch();
    if(!state.authenticated||!state.session||!state.capabilities.has('job.list'))return false;
    const ctx=context(state),request=++reconcileId,versions=new Map(jobVersions);
    const valid=()=>current(state,ctx)&&request===reconcileId;
    const result=await rpc.call('job.list',{session_id:ctx.session_id});
    if(!valid())return false;
    if(!Array.isArray(result.jobs)||result.jobs.length>64
      ||result.jobs.some(job=>typeof job?.id!=='string'||job.session_id!==ctx.session_id))throw new Error('job.list 响应不符合上限');
    jobs=mergeJobSnapshot(jobs,result.jobs,
      id=>(jobVersions.get(id)??0)!==(versions.get(id)??0)).slice(-64);
    const identities=new Set(jobs.map(job=>job.id));
    for(const id of outputs.keys())if(!identities.has(id))outputs.delete(id);
    for(const id of openJobs)if(!identities.has(id))openJobs.delete(id);
    for(const id of jobVersions.keys())if(!identities.has(id))jobVersions.delete(id);
    for(const id of outputRequests.keys())if(!identities.has(id))outputRequests.delete(id);
    let more=false;
    const wanted=selectJobsForRefresh(jobs,openJobs);
    for(const job of wanted) {
      more=await loadOutput(ctx,job.id,valid)||more;
      if(!valid())return false;
    }
    $('jobs-refresh-note').textContent=wanted.length<jobs.filter(job=>jobActive(job)||openJobs.has(job.id)).length
      ?'本次活动/展开作业较多，仅刷新前 '+MAX_REFRESH_JOBS+' 个；其他作业可切换展开后刷新。':'按已保存的序号增量读取输出；仍需向服务端核对状态。';
    onChange();
    return more;
  }
  async function operate(job,method) {
    if(!job||busy.has(job.id)||!state.capabilities.has(method))return;
    const ctx=context(state),version=jobVersions.get(job.id)??0;busy.add(job.id);onChange();
    status('jobs-status',method==='job.cancel'?'正在取消并等待回收终态…':'正在限时等待；不会重新执行命令…');
    try {
      const params={session_id:ctx.session_id,job_id:job.id};
      if(method==='job.wait')params.timeout_ms=5000;
      const result=await rpc.call(method,params);
      if(!current(state,ctx))return;
      const accepted=(jobVersions.get(job.id)??0)===version&&upsert(result.job);
      await loadOutput(ctx,job.id);
      if(!current(state,ctx))return;
      if(!accepted) {
        const visible=jobs.find(item=>item.id===job.id);
        if(visible&&!jobActive(visible)) {
          status('jobs-status',method==='job.cancel'
            ?'取消已结束；进程已回收：'+yesNo(visible.result?.reaped)
            :'作业已结束；再次等待不会重新执行命令。',visible.result?.reaped===true?'is-ok':'is-warn');
        }
        return;
      }
      status('jobs-status',method==='job.cancel'
        ?(result.timed_out?'取消已请求，但尚未得到回收终态；不会伪报成功。':'取消已结束；进程已回收：'+yesNo(result.job?.result?.reaped))
        :(result.timed_out?'等待到期，作业仍在运行；未重新执行。':'作业已结束；再次等待不会重新执行命令。'),result.timed_out?'is-warn':'is-ok');
      onChange();
    } catch(error) {if(current(state,ctx))onError(error,'jobs-status');}
    finally {if(current(state,ctx)){busy.delete(job.id);onChange();}}
  }
  function createRow(id) {
    const node=el(document,'li','card job-item');node.dataset.jobId=id;
    const head=el(document,'div','job-head'), title=el(document,'strong'), badge=el(document,'span');
    head.append(title,badge);
    const summary=el(document,'p','job-summary'), meta=el(document,'p','job-meta'), facts=el(document,'p','job-meta');
    const actions=el(document,'div','actions job-actions');
    const wait=el(document,'button','', '限时等待');wait.type='button';wait.dataset.cap='job.wait';
    const cancel=el(document,'button','danger','取消并回收');cancel.type='button';cancel.dataset.cap='job.cancel';
    const details=el(document,'details','job-output-details');details.open=openJobs.has(id);
    const outputTitle=el(document,'summary','','增量输出'), hint=el(document,'p','hint'), pre=el(document,'pre','job-output');
    details.append(outputTitle,hint,pre);
    details.ontoggle=()=>{
      if(!details.isConnected||details.open===openJobs.has(id))return;
      if(details.open){openJobs.add(id);void refresh();}else openJobs.delete(id);
    };
    actions.append(wait,cancel);node.append(head,summary,meta,facts,actions,details);
    return {node,title,badge,summary,meta,facts,wait,cancel,outputTitle,hint,pre};
  }
  function renderRow(row,job) {
    const active=jobActive(job),isBusy=busy.has(job.id),record=outputs.get(job.id);
    const text=(node,value)=>{if(node.textContent!==value)node.textContent=value;};
    text(row.title,'后台作业');text(row.badge,jobStatus(job));
    row.badge.className='badge '+(job.status==='completed'?'is-ok':active||job.status==='interrupted'?'is-warn':'');
    text(row.summary,requestSummary(job));text(row.meta,'作业 ID：'+job.id+' · 创建 '+(formatLocalTime(job.created_at)??'—'));
    const facts=['输出 '+Number(job.output_bytes??0)+' 字节','已截断：'+yesNo(job.output_truncated===true)];
    if(job.finished_at)facts.push('结束 '+(formatLocalTime(job.finished_at)??'—'));
    if(job.reason)facts.push('原因 '+String(job.reason));
    if(job.result) {
      if(Object.hasOwn(job.result,'business_success'))facts.push('命令执行成功：'+yesNo(job.result.business_success));
      if(Object.hasOwn(job.result,'reaped'))facts.push('进程已回收：'+yesNo(job.result.reaped));
    }
    text(row.facts,facts.join(' · '));
    for(const [button,method] of [[row.wait,'job.wait'],[row.cancel,'job.cancel']]){
      const disabled=!active||isBusy||!state.capabilities.has(method);
      if(disabled&&document.activeElement===button)row.outputTitle.focus({preventScroll:true});
      button.disabled=disabled;button.onclick=()=>void operate(job,method);
    }
    text(row.hint,'已保留 '+Number(record?.output_bytes??job.output_bytes??0)+' 字节 · 已截断：'+yesNo(record?.output_truncated??job.output_truncated??false)+' · 已读至序号 '+Number(record?.next_seq??0));
    text(row.pre,jobOutputText(record));
  }
  function render() {
    syncEpoch();
    const supported=!!state.session&&state.capabilities.has('job.list');
    $('jobs-section').hidden=!supported;
    if(!supported)return;
    const active=jobs.filter(jobActive).length;
    $('jobs-count').textContent='活动 '+active+' · 历史 '+jobs.length;
    $('jobs-empty').hidden=jobs.length>0;
    const list=$('jobs-list'), ordered=[...jobs].reverse(), visible=new Set(ordered.map(job=>job.id));
    for(const [id,row] of rows)if(!visible.has(id)){row.node.remove();rows.delete(id);}
    ordered.forEach((job,index)=>{
      let row=rows.get(job.id);
      if(!row){row=createRow(job.id);rows.set(job.id,row);}
      renderRow(row,job);
      if(list.children[index]!==row.node)list.insertBefore(row.node,list.children[index]??null);
    });
    $('jobs-refresh-btn').disabled=!state.capabilities.has('job.list');
  }
  async function refresh() {
    const ctx=context(state);
    try {await reconcile();}
    catch(error){if(current(state,ctx))onError(error,'jobs-status');}
  }
  function note(job) {syncEpoch();upsert(job);onChange();}
  return {render,reconcile,refresh,note,operate};
}
