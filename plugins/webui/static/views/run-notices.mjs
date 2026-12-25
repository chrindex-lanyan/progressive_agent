import {decimal} from '../state.mjs';
import {compactionReason,compactionSize} from './usage.mjs';

const tag=value=>typeof value==='string'&&/^[a-z][a-z0-9_]{0,79}$/.test(value)?value:'';
export function modelFailureTags(failure) {
  if (!failure) return '';
  const {http_status,kind,code}=failure;
  return [Number.isInteger(http_status)&&http_status>=400&&http_status<=599?'HTTP '+http_status:'',tag(kind),tag(code)].filter(Boolean).join(' · ');
}

// Only the display layer merges these rows. Their sequence numbers come from
// the journal, but they never participate in transcript paging or model input.
export function runNotices(state) {
  const notices=[],retries=new Map(),failures=new Map();
  const active=state.data?.active_run_id, compaction=state.data?.usage?.compaction;
  const floor=decimal(state.timeline.liveBefore??'0');
  const add=(id,seq,text,tone='',run_id=null)=>{
    if(typeof seq!=='string'||!/^(0|[1-9]\d*)$/.test(seq)||decimal(seq)<floor)return;
    notices.push({type:'runtime.notice',event_id:'notice:'+id,seq,run_id,text,tone});
  };
  let summary=null,finished=false;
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
        add(event.event_id,event.seq,'主请求未发送 · '+blocked,'error',p.run_id);
        continue;
      }
      const linked=failures.get(p.model_failure_attempt_id);
      const failure=linked?.run_id===p.run_id?linked:{kind:p.provider_kind,code:p.provider_code};
      const count=Number.isSafeInteger(failure.attempt)&&failure.attempt>0?'已重试 '+failure.attempt+' 次':'';
      const detail=modelFailureTags(failure)||tag(p.reason);
      add(event.event_id,event.seq,['本轮运行失败',count,detail].filter(Boolean).join(' · '),'error',p.run_id);
    }
  }
  for(const [id,{seq,payload:p}] of retries){
    if(finished||p.run_id!==active||state.data.controls?.user_stopped)continue;
    // Core counts attempts from zero. The first failed attempt schedules retry 1.
    const count=Number.isSafeInteger(p.attempt)&&Number.isSafeInteger(p.max_attempts)&&p.attempt>=0&&p.attempt+1<p.max_attempts
      ?'（'+(p.attempt+1)+'/'+(p.max_attempts-1)+'）':'';
    const detail=modelFailureTags(p);
    add(id,seq,'正在重试'+count+'…'+(detail?' · '+detail:''),'pending',active);
  }
  for(const row of Array.isArray(compaction?.history)?compaction.history:[]){
    // Passive reuse and per-step tool previews would repeat on every request.
    if(!row||(row.mode!=='manual'&&(row.projection_version!==4||row.outcome!=='applied')))continue;
    const applied=row.outcome==='applied'||row.outcome==='reused';
    const failed=!applied&&row.outcome!=='skipped'&&row.reason!=='cancelled';
    const label=applied?'上下文已压缩':failed?'压缩失败':row.reason==='cancelled'?'压缩已取消':'已跳过压缩';
    const detail=applied?compactionSize(row):compactionReason(row);
    add('compact:'+row.seq,row.seq,label+(detail?' · '+detail:''),failed?'error':'');
  }
  if(!finished&&(compaction?.manual_running||(summary&&!state.data.controls?.user_stopped))){
    const tail=decimal(state.eventCursor)>decimal(state.transcriptCursor)?state.eventCursor:state.transcriptCursor;
    add('compacting',summary?.seq??tail,'正在压缩上下文…','pending',active);
  }
  return notices;
}
