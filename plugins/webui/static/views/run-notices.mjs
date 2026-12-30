import {el} from '../renderers/safe.mjs';
import {decimal} from '../state.mjs';
import {compactionReason,compactionSize,modelFailureTags} from './usage.mjs';

export {modelFailureTags};

export function runNoticeNode(doc,item) {
  const node=el(doc,'p','run-notice'+(item.tone?' is-'+item.tone:''),item.text);
  if(item.tone==='pending')node.setAttribute('role','status');
  return node;
}

// Keep the sweep and glyphs mounted across elapsed-time ticks and observer polls.
export function renderActivitySignal(icon,label,title,animated,detail='') {
  const text=label.textContent;
  if(text===title+detail&&animated===(icon.className==='run-activity-logo'))return;
  if(!animated){
    icon.className='chat-status-icon';
    icon.replaceChildren();
    label.textContent=title;
    return;
  }
  // Only the retry count and its reason changed. Keep both animations in phase.
  const suffix=label.lastChild;
  if(detail&&suffix?.nodeType===3&&text===title+suffix.textContent){
    suffix.textContent=detail;
    return;
  }
  icon.className='run-activity-logo';
  icon.replaceChildren(el(document,'span','run-activity-sweep'));
  label.textContent='';
  label.append(...Array.from(title,(char,index)=>{
    const glyph=el(document,'span','',char);
    glyph.setAttribute('style','--glyph-index:'+index);
    return glyph;
  }));
  if(detail)label.append(document.createTextNode(detail));
}

// Only the display layer merges these rows. Their sequence numbers come from
// the journal, but they never participate in transcript paging or model input.
export function runNotices(state, displayedFailureId=null) {
  const notices=[],retries=new Map(),failures=new Map();
  const active=state.data?.active_run_id, compaction=state.data?.usage?.compaction;
  const history=Array.isArray(compaction?.history)?compaction.history:[];
  // A terminal block and its audit row can arrive in separate pages. Only
  // match the terminal block of this run, never a recoverable attempt.
  const blocks=new Map();
  for(const row of history){
    if(row?.outcome==='blocked'&&row.run_id)blocks.set(row.run_id,row);
  }
  const floor=decimal(state.timeline.liveBefore??'0');
  const add=(id,seq,text,tone='',run_id=null)=>{
    if(typeof seq!=='string'||!/^(0|[1-9]\d*)$/.test(seq)||decimal(seq)<floor)return;
    notices.push({type:'runtime.notice',event_id:'notice:'+id,seq,run_id,text,tone});
  };
  let summary=null,finished=false,failureRetries='',failureBlock=null;
  for(const event of state.events.values()){
    if(event.session_id&&event.session_id!==state.session?.id)continue;
    const p=event.payload;
    if(!p?.run_id)continue;
    if(event.type==='request.snapshot'&&p.run_id===active){
      if(p.purpose==='context_summary')summary=event;
      if(p.purpose==='main')summary=null;
    }
    if(event.type==='model.failed'){
      if(p.attempt_id)failures.set(p.attempt_id,p);
      if(p.purpose==='main'&&p.snapshot_event_id){
        if(p.retryable===true)retries.set(p.snapshot_event_id,event);
        else retries.delete(p.snapshot_event_id);
      }
    }
    if(event.type==='model.response'&&retries.has(p.snapshot_event_id)){
      const retry=retries.get(p.snapshot_event_id);
      const n=retry.payload.attempt;
      add(p.snapshot_event_id,retry.seq,'重试成功'+(Number.isSafeInteger(n)?'（第 '+(n+1)+' 次）':''),'',p.run_id);
      retries.delete(p.snapshot_event_id);
    }
    if(event.type==='run.finished'||event.type==='run.interrupted'){
      if(p.run_id===active)finished=true;
      if(p.status!=='failed')continue;
      const blocked=compactionReason({reason:p.context_block_reason});
      if(blocked){
        const row=blocks.get(p.run_id);
        const detail=row&&compactionReason(row);
        const cause=row?.reason===p.context_block_reason?detail:[blocked,detail].filter(Boolean).join(' · ');
        if(p.run_id===displayedFailureId)failureBlock={reason:p.context_block_reason,cause};
        else add(event.event_id,event.seq,'主请求未发送 · '+cause,'error',p.run_id);
        blocks.delete(p.run_id);
        continue;
      }
      const linked=failures.get(p.model_failure_attempt_id);
      const failure=linked?.run_id===p.run_id?linked:{kind:p.provider_kind,code:p.provider_code};
      const count=Number.isSafeInteger(failure.attempt)&&failure.attempt>0?'已重试 '+failure.attempt+' 次':'';
      // The current failure already has an actionable explanation below the
      // transcript. Restore its compact history entry once that banner leaves.
      if(p.run_id===displayedFailureId){
        failureRetries=count;
        continue;
      }
      const detail=modelFailureTags(failure)||modelFailureTags({code:p.reason});
      add(event.event_id,event.seq,['本轮运行失败',count,detail].filter(Boolean).join(' · '),'error',p.run_id);
    }
  }
  let retry=null;
  for(const {payload:p} of retries.values()){
    if(finished||p.run_id!==active||state.data.controls?.user_stopped)continue;
    // Core counts attempts from zero. The first failed attempt schedules retry 1.
    let limit=p.max_attempts-1;
    if(Number.isSafeInteger(p.empty_reply_limit)&&Number.isSafeInteger(p.empty_replies)){
      limit=Math.min(limit,p.attempt+p.empty_reply_limit-p.empty_replies);
    }
    const count=Number.isSafeInteger(p.attempt)&&Number.isSafeInteger(p.max_attempts)&&p.attempt>=0&&p.attempt<limit
      ?'（'+(p.attempt+1)+'/'+limit+'）':'';
    const detail=modelFailureTags(p);
    retry={runId:active,stepId:p.step_id,detail:count+'…'+(detail?' · '+detail:'')};
  }
  // The transcript may still be handing off an earlier attempt's preview.
  if(retry)retry.failedAttempts=new Set(failures.keys());
  for(const row of history){
    // Passive reuse and per-step tool previews would repeat on every request.
    if(!row)continue;
    if(summary&&decimal(row.seq)>=decimal(summary.seq))summary=null;
    if(row.outcome==='blocked'){
      if(row.run_id?blocks.has(row.run_id):row.summary_failure){
        const cause=compactionReason(row);
        if(displayedFailureId&&row.run_id===displayedFailureId&&cause)failureBlock={reason:row.reason,cause};
        else add('compact:'+row.seq,row.seq,['主请求未发送',cause].filter(Boolean).join(' · '),'error',row.run_id);
      }
      continue;
    }
    if(row.mode!=='manual'&&row.outcome!=='failed'&&(row.projection_version!==4||row.outcome!=='applied'))continue;
    const applied=row.outcome==='applied'||row.outcome==='reused';
    const failed=!applied&&row.outcome!=='skipped'&&row.reason!=='cancelled';
    const failureLabel=row.summary_failure?.extension?'追加摘要失败':'压缩失败';
    const label=applied?'上下文已压缩':failed?failureLabel:row.reason==='cancelled'?'压缩已取消':'已跳过压缩';
    const detail=applied?compactionSize(row):compactionReason(row);
    add('compact:'+row.seq,row.seq,label+(detail?' · '+detail:''),failed?'error':'');
  }
  // Pending summaries belong to the live activity row, not the history.
  return {notices,retry,summaryRunId:summary&&!finished?active:null,failureRetries,failureBlock};
}
