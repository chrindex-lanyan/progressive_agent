import {context,current} from './state.mjs';
import {el,clipped,formatBytes} from './renderers/safe.mjs';
import {$,status,markBusy,STATUS_AUTO_CLEAR_MS} from './views/dom.mjs';
import {formatTimeRange} from './time.mjs';

const ACTIVE=new Set(['starting','running','cancelling']);
const MAX_OUTPUT_CHARS=1024*1024;
const MAX_REFRESH_JOBS=8;
export const JOBS_INITIAL_LIMIT=3;
export function selectVisibleJobs(jobs,openJobs,expanded=false,limit=JOBS_INITIAL_LIMIT) {
  const ordered=[...jobs].reverse();
  const prioritized=[...ordered.filter(jobActive),...ordered.filter(job=>!jobActive(job))];
  if(expanded||prioritized.length<=limit)return {ordered:prioritized,visible:prioritized};
  const visible=[];
  const picked=new Set();
  for(const job of prioritized) {
    if(jobActive(job)||openJobs.has(job.id)){visible.push(job);picked.add(job.id);}
  }
  for(const job of prioritized) {
    if(visible.length>=limit)break;
    if(!picked.has(job.id)){visible.push(job);picked.add(job.id);}
  }
  const visibleSet=new Set(visible.map(job=>job.id));
  return {ordered:prioritized,visible:prioritized.filter(job=>visibleSet.has(job.id))};
}
export function jobActive(job) {return ACTIVE.has(job?.status);}
export function jobExitCode(job) {
  const result=job?.result??job;
  const last=Array.isArray(result?.scripts)?result.scripts.at(-1):null;
  // A failed launch can leave only the previous successful step in scripts.
  const prior=job?.status&&job.status!=='completed'&&last?.business_success===true;
  const exit=result?.exit_code??(prior?null:last?.exit_code);
  return Number.isSafeInteger(exit)?exit:null;
}
// A successful read can report a failed job. Legacy SSH receipts have a
// flat state/exit_code, while managed jobs carry the command result inside.
export function jobOutcome(job) {
  const state=job?.status??job?.state;
  const result=job?.result??job;
  const reason=job?.reason??result?.code;
  if(state==='running')return {label:'运行中',tone:'is-running'};
  if(state==='starting')return {label:'启动中',tone:'is-running'};
  if(state==='cancelling')return {label:'取消中',tone:'is-warn'};
  if(state==='cancelled')return {label:'已取消',tone:'is-muted'};
  if(reason==='timeout')return {label:'执行超时',tone:'is-error'};
  if(job?.effect==='unknown'||['remote_disconnected','remote_effect_unknown','core_restarted'].includes(reason)){
    return {label:'执行结果未知',tone:'is-warn'};
  }
  if(state==='interrupted')return {label:'已中断',tone:'is-warn'};
  if(state==='failed'||result?.business_success===false||jobExitCode(job)||result?.signal||
    ['nonzero_exit','command_failed','terminated_by_signal'].includes(reason)){
    return {label:'执行失败',tone:'is-error'};
  }
  if(state==='completed'||state==='exited')return {label:'已完成',tone:'is-ok'};
  return {label:clipped(String(state??'未知'),60),tone:'is-muted'};
}
export function jobStatus(job) {return jobOutcome(job).label;}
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
export function jobOutputText(record,merged=false) {
  if(!record?.chunks?.length)return '暂无输出';
  const stdout=joinedChunks(record,'stdout'),stderr=joinedChunks(record,'stderr');
  let text=[stdout&&(merged?'合并输出\n':'标准输出\n')+stdout,stderr&&'标准错误\n'+stderr].filter(Boolean).join('\n')||'暂无输出';
  if(text.length>MAX_OUTPUT_CHARS)text=`…（仅显示末尾 1 MiB）…
${text.slice(-MAX_OUTPUT_CHARS)}`;
  return text;
}
function reapedText(value) {return value===true?'已回收':value===false?'未回收':'回收状态未知';}
function requestSummary(job) {
  const summary=job?.request?.summary;
  if(typeof summary==='string'&&summary)return clipped(summary,500);
  const scripts=job?.request?.arguments?.scripts;
  return Array.isArray(scripts)?scripts.length+' 条命令':'后台命令';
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
  if(jobActive(incoming)!==jobActive(current))return jobActive(incoming);
  const incomingTime=String(incoming.updated_at??''),currentTime=String(current.updated_at??'');
  if(incomingTime&&currentTime&&incomingTime!==currentTime)return incomingTime<currentTime;
  return !incoming.finished_at&&!!current.finished_at;
}

export function createJobsView(state,{rpc,onChange,onError}) {
  let epoch=-1,jobs=[],outputs=new Map(),openJobs=new Set(),busy=new Set(),jobVersions=new Map(),reconcileId=0;
  let outputRequests=new Map(),outputRequestId=0,rows=new Map(),jobsExpanded=false,refreshing=null;
  function syncEpoch() {
    if(epoch===state.epoch)return;
    epoch=state.epoch;jobs=[];outputs=new Map();openJobs=new Set();busy=new Set();jobVersions=new Map();reconcileId=0;
    outputRequests=new Map();outputRequestId=0;jobsExpanded=false;refreshing=null;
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
    const note=$('jobs-refresh-note');
    const throttled=wanted.length<jobs.filter(job=>jobActive(job)||openJobs.has(job.id)).length;
    note.textContent=throttled?'仅刷新前 '+MAX_REFRESH_JOBS+' 个作业':'';
    note.hidden=!throttled;
    onChange();
    return more;
  }
  async function operate(job,method) {
    if(!job||busy.has(job.id)||!state.capabilities.has(method))return;
    const ctx=context(state);busy.add(job.id);onChange();
    status('jobs-status',method==='job.cancel'?'正在取消…':'等待中…');
    try {
      const params={session_id:ctx.session_id,job_id:job.id};
      if(method==='job.wait')params.timeout_ms=5000;
      const result=await rpc.call(method,params);
      if(!current(state,ctx))return;
      upsert(result.job);
      await loadOutput(ctx,job.id);
      if(!current(state,ctx))return;
      const visible=jobs.find(item=>item.id===job.id);
      if(!visible)return;
      const feedback={autoClearMs:STATUS_AUTO_CLEAR_MS};
      if(jobActive(visible)){
        status('jobs-status',method==='job.cancel'?'已请求取消，等待回收':'仍在运行','is-warn',feedback);
      }else if(visible.status==='cancelled'){
        status('jobs-status','已取消（'+reapedText(visible.result?.reaped)+'）',visible.result?.reaped===true?'is-ok':'is-warn',feedback);
      }else{
        const {label,tone}=jobOutcome(visible);
        status('jobs-status','作业'+label,tone,feedback);
      }
      onChange();
    } catch(error) {if(current(state,ctx))onError(error,'jobs-status');}
    finally {if(current(state,ctx)){busy.delete(job.id);onChange();}}
  }
  function createRow(id) {
    const node=el(document,'li','card job-item');node.dataset.jobId=id;
    const head=el(document,'div','job-head'), title=el(document,'strong','job-title'), badge=el(document,'span');
    head.append(title,badge);
    const meta=el(document,'p','job-meta');
    const actions=el(document,'div','actions job-actions');
    const wait=el(document,'button','','等待');wait.type='button';wait.dataset.cap='job.wait';
    const cancel=el(document,'button','danger','取消');cancel.type='button';cancel.dataset.cap='job.cancel';
    const details=el(document,'details','job-output-details');details.open=openJobs.has(id);
    const outputTitle=el(document,'summary','','输出'), hint=el(document,'p','hint'), pre=el(document,'pre','job-output');
    details.append(outputTitle,hint,pre);
    details.ontoggle=()=>{
      if(!details.isConnected||details.open===openJobs.has(id))return;
      if(details.open){openJobs.add(id);void refresh();}else openJobs.delete(id);
    };
    actions.append(wait,cancel);node.append(head,meta,actions,details);
    return {node,title,badge,meta,actions,wait,cancel,details,outputTitle,hint,pre,outputSeq:null};
  }
  function renderRow(row,job) {
    const active=jobActive(job),isBusy=busy.has(job.id),record=outputs.get(job.id);
    const text=(node,value)=>{if(node.textContent!==value)node.textContent=value;};
    const {label,tone}=jobOutcome(job);
    row.node.className='card job-item'+(active?' is-active':tone==='is-error'?' is-failed':' is-finished');
    row.node.title='作业 ID：'+job.id;
    const summaryText=requestSummary(job);
    text(row.title,summaryText);row.title.title=summaryText;
    text(row.badge,label);
    row.badge.className='badge '+tone;
    const facts=[formatTimeRange(job.created_at,job.finished_at)??'—'];
    const size=Math.max(job.output_bytes??0,record?.output_bytes??0);
    if(size)facts.push(formatBytes(size));
    if(job.output_truncated||record?.output_truncated)facts.push('已截断');
    if(job.reason&&!['timeout','cancelled','user_cancelled','nonzero_exit','command_failed','remote_effect_unknown'].includes(job.reason)){
      facts.push(({remote_disconnected:'SSH 已断开',terminated_by_signal:'进程被信号终止',
        job_not_found:'远端作业已不可查',wait_failed:'未取得退出状态',remote_job_unavailable:'远端作业不可用',
        core_restarted:'服务已重启',core_shutdown:'服务已退出',session_stopped:'会话已停止'})[job.reason]??String(job.reason));
    }
    const exit=jobExitCode(job);
    if(exit)facts.push('退出码 '+exit);
    if(job.result?.reaped===false)facts.push('回收未确认');
    text(row.meta,facts.join(' · '));
    row.actions.hidden=!active;
    for(const [button,method] of [[row.wait,'job.wait'],[row.cancel,'job.cancel']]){
      const disabled=!active||isBusy||!state.capabilities.has(method);
      if(disabled&&document.activeElement===button)row.outputTitle.focus({preventScroll:true});
      button.disabled=disabled;button.onclick=()=>void operate(job,method);
    }
    if(!row.details.open)return;
    text(row.hint,record?.has_more?'还有输出，刷新后继续读取':'');
    row.hint.hidden=!record?.has_more;
    if(!record){
      text(row.pre,size?(refreshing?'正在读取…':'尚未读取输出'):'暂无输出');
      return;
    }
    // Output chunks are append-only for each job. Decode the visible tail
    // once per cursor, even if a poll returned a new page with no new chunks.
    if(row.outputSeq!==record.next_seq){
      row.outputSeq=record.next_seq;
      row.outputTitle.title='输出序号 '+record.next_seq;
      text(row.pre,jobOutputText(record,job.request?.source==='ssh'));
    }
  }
  function render() {
    syncEpoch();
    const supported=!!state.session&&state.capabilities.has('job.list');
    $('jobs-section').hidden=!supported;
    const button=$('jobs-refresh-btn');
    button.disabled=!supported||refreshing!==null;
    markBusy(button,refreshing!==null);
    if(!supported)return;
    const active=jobs.filter(jobActive).length;
    $('jobs-count').hidden=!jobs.length;
    $('jobs-count').textContent=active>0?active+' 运行中 · 共 '+jobs.length:'共 '+jobs.length+' 项';
    $('jobs-count').dataset.state=active?'active':'idle';
    $('jobs-empty').hidden=jobs.length>0;
    const list=$('jobs-list');
    const collapsedCount=selectVisibleJobs(jobs,openJobs,false).visible.length;
    if(collapsedCount>=jobs.length)jobsExpanded=false;
    const {ordered,visible:shown}=selectVisibleJobs(jobs,openJobs,jobsExpanded);
    const visibleIds=new Set(shown.map(job=>job.id));
    for(const [id,row] of rows)if(!visibleIds.has(id)){row.node.remove();rows.delete(id);}
    shown.forEach((job,index)=>{
      let row=rows.get(job.id);
      if(!row){row=createRow(job.id);rows.set(job.id,row);}
      renderRow(row,job);
      if(list.children[index]!==row.node)list.insertBefore(row.node,list.children[index]??null);
    });
    const toggle=$('jobs-toggle-btn');
    if(toggle){
      const hiddenCount=ordered.length-shown.length;
      const canFold=collapsedCount<ordered.length;
      toggle.hidden=!canFold;
      toggle.setAttribute('aria-expanded',String(jobsExpanded));
      toggle.textContent=jobsExpanded
        ?'收起'
        :`展开其余 ${hiddenCount} 项`;
      toggle.onclick=()=>{jobsExpanded=!jobsExpanded;render();};
    }
  }
  async function refresh() {
    syncEpoch();
    const ctx=context(state);
    refreshing=ctx;onChange();
    try {await reconcile();}
    catch(error){if(current(state,ctx))onError(error,'jobs-status');}
    finally{if(refreshing===ctx){refreshing=null;onChange();}}
  }
  function note(job) {syncEpoch();upsert(job);onChange();}
  return {render,reconcile,refresh,note,operate};
}
