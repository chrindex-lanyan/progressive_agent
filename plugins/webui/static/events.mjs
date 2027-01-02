import {context,current,decimal,mergeRecords,retainRecords,acceptPreview,clearPreview,retainInterruptedPreview,publishedResponse,committedModelResponse,approvalChecks,pendingApprovalId,isTerminalApprovalStatus,TRANSCRIPT_WINDOW,LIVE_EVENTS,LIVE_MESSAGES,HISTORY_MESSAGES} from './state.mjs';
const PAGE_LIMIT=100;
const TRANSCRIPT_PAGE_LIMIT=128;
const POLL_INTERVAL=5000;
// Coalesce same-tick bursts without adding a perceptible pause before
// reconciling a mutation or a durable notification.
const RECONCILE_DELAY_MS=30;
// A reconnect usually completes in a few seconds. Do not flash a technical
// disconnect message for that window; the dialog and polling keep working.
const DISCONNECT_NOTICE_DELAY=3000;
// A WebSocket notification channel is a long-lived subscription. Reconnect
// slowly enough that a transient network/proxy blip does not turn into a loop.
const RECONNECT_BASE_MS=500;
const RECONNECT_FACTOR=2;
const RECONNECT_MAX_MS=10_000;
function pageRecords(result,field,low,high,limit=TRANSCRIPT_PAGE_LIMIT){
  const records=result[field];
  if(!Array.isArray(records)||records.length>limit)throw new Error('分页响应缺少有效的 '+field);
  let previous=low;
  for(const record of records){
    const seq=decimal(record.seq);
    if(seq<=previous||seq>high||typeof record.event_id!=='string'||!record.event_id)throw new Error('分页记录不在游标范围内');
    previous=seq;
  }
  return records;
}
// Retain only positions near visited pages, never their message contents.
function rememberTurnNeighbors(timeline,page){
  if(!Array.isArray(page.turn_neighbors))return false;
  const markers=timeline.turnNeighbors;
  let changed=false;
  for(const marker of page.turn_neighbors){
    const previous=markers.get(marker.turn_index);
    if(!previous||previous.event_id!==marker.event_id||previous.seq!==marker.seq)changed=true;
    markers.delete(marker.turn_index);
    markers.set(marker.turn_index,marker);
  }
  while(markers.size>TRANSCRIPT_PAGE_LIMIT)markers.delete(markers.keys().next().value);
  return changed;
}
function olderCursor(result,max){
  if(typeof result.has_older!=='boolean')throw new Error('分页响应缺少历史分页状态');
  const more=result.has_older===true;
  const before=result.prev_seq;
  if(more&&(decimal(before)===0n||decimal(before)>max))throw new Error('历史分页游标未推进');
  return more?before:null;
}
export async function readPages({rpc,state,ctx,method,field,map,cursor,maxPages=8,legacyBounded=false,now=Date.now,isCurrent=()=>current(state,ctx),onVisibleChange}) {
  const transcript=field==='messages', limits=transcript?LIVE_MESSAGES:LIVE_EVENTS;
  const ready=transcript?'messageReady':'eventReady';
  const windowed=state.capabilities.has(TRANSCRIPT_WINDOW), timeline=state.timeline;
  const limit=windowed&&transcript?TRANSCRIPT_PAGE_LIMIT:PAGE_LIMIT;
  const legacy=!windowed&&legacyBounded;
  if(legacy&&now()<(timeline.legacyNextRead[field]??0))return false;
  let more=false;
  for(let page=0;page<(legacy?1:maxPages);page++) {
    const after=state[cursor],tail=windowed&&!timeline[ready];
    const result=await rpc.call(method,{session_id:ctx.session_id,...tail?{tail:true}:{after_seq:after},limit,
      ...(windowed&&!transcript&&!tail?{window:true}:{})});
    if(!isCurrent()) return false;
    if(result.session_id!==undefined&&result.session_id!==ctx.session_id)throw new Error('会话响应不匹配');
    const high=decimal(result.next_seq),low=tail?0n:decimal(after);
    if(high<low||(Array.isArray(result[field])&&result[field].length&&high===low))throw new Error('分页游标未推进');
    const records=pageRecords(result,field,low,high,limit);
    const before=tail&&transcript?olderCursor(result,high+1n):null;
    more=!tail&&(typeof result.has_more==='boolean'?result.has_more:!transcript&&records.length===PAGE_LIMIT);
    if(more&&high<=low)throw new Error('分页游标未推进');
    // Late records are an additive patch for the already scanned range, not
    // cursor progress. The older path can recover patches outside the window.
    const late=windowed&&transcript&&!tail&&Object.hasOwn(result,'late_messages')
      ?pageRecords(result,'late_messages',0n,low):[];
    const floor=timeline.liveBefore;
    const patch=floor===null?late:late.filter(record=>decimal(record.seq)>=decimal(floor));
    const priorLiveBefore=timeline.liveBefore;
    // A cursor can advance across journal entries that have no visible row.
    const retained=records.length||patch.length?retainRecords(state[map],[...records,...patch],limits):null;
    let changed=!!retained||!timeline[ready];
    state[cursor]=result.next_seq;
    timeline[ready]=true;
    if(transcript){
      if(windowed&&result.late_messages_truncated===true&&!timeline.lateLimited){
        timeline.lateLimited=true;changed=true;
      }
      if(tail)timeline.liveBefore=before;
      if(windowed&&rememberTurnNeighbors(timeline,result))changed=true;
      if(windowed&&Array.isArray(result.recent_turns)){
        // Only the ten ruler positions, never the message bodies.
        changed||=JSON.stringify(timeline.recentTurns)!==JSON.stringify(result.recent_turns);
        timeline.recentTurns=result.recent_turns;
      }
      if(retained?.dropped){
        const nextBoundary=retained.firstSeq??String(high+1n);
        timeline.liveBefore=nextBoundary;
        // Live retention can discard the oldest live rows while the operator
        // is browsing an archive. Open a refill gap instead of silently losing
        // the records between the archive and the remaining live tail.
        const archive=timeline.archive;
        if(archive&&archive.after===null&&priorLiveBefore!==null&&decimal(nextBoundary)>decimal(priorLiveBefore)){
          const newestArchive=mergeRecords(archive.messages,[]).at(-1)?.seq;
          if(newestArchive!==undefined)archive.after=newestArchive;
          else if(decimal(priorLiveBefore)>0n)archive.after=String(decimal(priorLiveBefore)-1n);
        }
      }
    }
    if(changed||(legacy&&more&&!timeline.legacyLimited))onVisibleChange?.();
    // Legacy Core can only walk forward. Advance one page per round and
    // throttle while catching up, even if notifications trigger faster rounds.
    if(legacy){
      if(more)timeline.legacyLimited=true;
      timeline.legacyNextRead[field]=more?now()+POLL_INTERVAL:0;
      return false; // Do not schedule a fast retry; the regular poll will resume.
    }
    if(!more)break;
  }
  return more;
}
export function applyApprovalList(state,records,mutation) {
  if(state.approvalMutation!==mutation)return false;
  if(!Array.isArray(records))throw Error('审批列表响应不完整');
  state.approvals=records;
  const checks=approvalChecks(state);
  for(const record of records){
    const check=checks?.get(record?.id);
    if(check&&!check.inFlight&&!check.result&&(record.status==='pending'||isTerminalApprovalStatus(record.status)))
      checks.set(check.id,{id:check.id,result:record.status});
  }
  return true;
}
export function applyQuestionList(state,records,mutation) {
  if((state.questionMutation??0)!==mutation)return false;
  const previous=state.data?.pending_question_id??state.data?.session?.pending_question_id;
  state.questions=records;
  const pending=state.questions.find(question=>question?.status==='pending');
  if(pending&&state.data){state.data.pending_question_id=pending.id;state.data.pending_question=pending;}
  else if(previous&&state.data){
    const current=state.questions.find(question=>question?.id===previous);
    if(current&&current.status!=='pending'){
      state.data.pending_question_id=null;state.data.pending_question=null;
      if(state.data.session?.pending_question_id===previous)state.data.session.pending_question_id=null;
    }
  }
  return true;
}
export function createEvents({state,rpc,onChange,onPreviewChange=onChange,onError,onHealthy=()=>{},onConnection,onConnectionReady=()=>{},onTeamActivity=()=>{},onWorkspaceChanged=()=>{},onHistoryState=()=>{},onTitleChange=()=>{},onRunActivity=()=>{},reconcileHistory=null,reconcileWorkspace=null,onJob=()=>{},reconcileJobs=async()=>false,reconcilePlan=null,onBlackboardChanged=()=>{},WebSocketClass=globalThis.WebSocket,location=globalThis.location,clock=globalThis,random=Math.random}) {
  let socket=null,connected=false,reconnect=null,tick=null,debounce=null,stopped=true,disconnectNotice=null,lossNotified=false,reconnectAttempt=0;
  let backgroundRead=null, statusRead=null, backgroundRetry=null, statusRetry=null, expired=null;
  let transcriptRead=null, previewHandoff=null, planHint=null, pendingTopics;
  const now=()=>clock.Date?.now()??Date.now();
  function clearDisconnectNotice(){
    if(disconnectNotice!==null){clock.clearTimeout(disconnectNotice);disconnectNotice=null;}
  }
  function noteConnectionLoss(){
    if(disconnectNotice!==null||stopped||lossNotified)return;
    disconnectNotice=clock.setTimeout(()=>{
      disconnectNotice=null;
      if(stopped||connected)return;
      lossNotified=true;
      onConnection('连接中断，正在重连…');
    },DISCONNECT_NOTICE_DELAY);
  }
  function reconnectDelay(attempt){
    const cap=Math.min(RECONNECT_MAX_MS,RECONNECT_BASE_MS*RECONNECT_FACTOR**Math.max(0,attempt-1));
    const roll=Math.min(1,Math.max(0,Number(random())||0));
    return Math.round(cap*(0.5+roll*0.5));
  }
  function scheduleReconnect(){
    if(stopped)return;
    if(reconnect!==null){clock.clearTimeout(reconnect);reconnect=null;}
    reconnect=clock.setTimeout(connect,reconnectDelay(++reconnectAttempt));
  }
  const readingContext=()=>({...context(state),workspace:state.workspaceId});
  const sameSelection=(a,b)=>a?.epoch===b.epoch&&a.session_id===b.session_id&&a.workspace===b.workspace;
  const observing=ctx=>current(state,ctx)&&ctx.workspace===state.workspaceId&&!sameSelection(expired,ctx);
  function cancelStatus(){
    const ticket=statusRead;statusRead=null;ticket?.controller.abort();
  }
  function readError(ctx,error){
    if(!observing(ctx)||error?.code==='aborted')return;
    if(error?.status===401){
      expired=ctx;cancelStatus();
      for(const timer of [debounce,backgroundRetry,statusRetry])if(timer!==null)clock.clearTimeout(timer);
      debounce=backgroundRetry=statusRetry=null;
    }
    onError(error);
  }
  const historyWeights=new WeakMap();
  function historyWeight(record){
    let size=historyWeights.get(record);
    if(size===undefined){size=JSON.stringify(record).length*3+128;historyWeights.set(record,size);}
    return size;
  }
  // Sliding archives retain the side nearest the requested direction: loading
  // older pages keeps the oldest rows, loading newer pages keeps the newest.
  function trimOldest(messages,limits){
    const sorted=mergeHistory(messages);
    const kept=[];let bytes=0;
    for(let i=sorted.length-1;i>=0&&kept.length<limits.count;i--){
      const size=historyWeight(sorted[i]);
      if(bytes+size>limits.bytes)break;
      bytes+=size;kept.push(sorted[i]);
    }
    kept.reverse();
    return {messages:new Map(kept.map(record=>[record.event_id,record])),dropped:sorted.length-kept.length};
  }
  function trimNewest(messages,limits){
    const sorted=mergeHistory(messages);
    const kept=[];let bytes=0;
    for(let i=0;i<sorted.length&&kept.length<limits.count;i++){
      const size=historyWeight(sorted[i]);
      if(bytes+size>limits.bytes)break;
      bytes+=size;kept.push(sorted[i]);
    }
    return {messages:new Map(kept.map(record=>[record.event_id,record])),dropped:sorted.length-kept.length};
  }
  function mergeHistory(messages){
    const list=messages instanceof Map?[...messages.values()]:messages;
    return list.sort((a,b)=>decimal(a.seq)<decimal(b.seq)?-1:decimal(a.seq)>decimal(b.seq)?1:0);
  }
  function mergeArchive(archive,records){
    const messages=new Map(archive?.messages??[]);
    for(const record of records)messages.set(record.event_id,record);
    return messages;
  }
  function openArchiveGap(timeline,boundary){
    const archive=timeline.archive;
    if(!archive||archive.after!==null||boundary===null||timeline.liveBefore===null
      ||decimal(timeline.liveBefore)<=boundary)return;
    const newest=mergeRecords(archive.messages,[]).at(-1)?.seq;
    if(newest!==undefined&&decimal(newest)<decimal(timeline.liveBefore))archive.after=newest;
    else if(boundary>0n)archive.after=String(boundary-1n);
  }
  function applyOlderArchive(archive,records,next){
    const exact=mergeHistory(mergeArchive(archive,records));
    const trimmed=trimNewest(exact,HISTORY_MESSAGES);
    let after=archive?.after??null;
    if(trimmed.dropped){
      const newest=trimmed.messages.size?[...trimmed.messages.values()].reduce((a,b)=>decimal(a.seq)>decimal(b.seq)?a:b).seq:null;
      after=newest;
    }
    return {messages:trimmed.messages,before:next,after};
  }
  function applyNewerArchive(archive,records,result,liveBefore,after){
    const floor=liveBefore===null?null:decimal(liveBefore);
    const incoming=floor===null?records:records.filter(record=>decimal(record.seq)<floor);
    // has_more=false only proves the server snapshot reached its end; older
    // live rows may already have advanced past that snapshot's cursor. Close
    // the gap only when this page overlaps live or truly reaches its boundary.
    const reachedLive=floor===null
      ? result.has_more!==true
      : records.some(record=>decimal(record.seq)>=floor)
        ||decimal(result.next_seq)+1n>=floor;
    const exact=mergeHistory(mergeArchive(archive,incoming));
    const trimmed=trimOldest(exact,HISTORY_MESSAGES);
    let before=archive?.before??null;
    if(trimmed.dropped){
      const oldest=trimmed.messages.size?[...trimmed.messages.values()].reduce((a,b)=>decimal(a.seq)<decimal(b.seq)?a:b).seq:null;
      before=oldest;
    }
    if(!reachedLive&&(typeof result.next_seq!=='string'||result.next_seq===after))throw new Error('分页游标未推进');
    return {messages:trimmed.messages,before,after:reachedLive?null:result.next_seq};
  }
  // A ruler marker is the exact sequence of a direct user message. No need
  // to walk intervening pages or disturb the reader's window on hover.
  async function readTurn(marker,{preview=false,signal}={}){
    const ctx=readingContext(), timeline=state.timeline;
    if(!ctx.session_id||!observing(ctx)||!state.capabilities.has(TRANSCRIPT_WINDOW))return;
    try{
      const low=decimal(marker.seq)-1n,limit=preview?1:TRANSCRIPT_PAGE_LIMIT;
      const page=await rpc.call('session.transcript',{session_id:ctx.session_id,after_seq:String(low),limit},undefined,signal);
      if(signal?.aborted||!observing(ctx)||state.timeline!==timeline)return;
      const records=pageRecords(page,'messages',low,decimal(page.next_seq),limit);
      const item=records[0];
      if(page.session_id!==ctx.session_id||item?.event_id!==marker.event_id||item.seq!==marker.seq||item.turn_index!==marker.turn_index)
        throw new Error('无法定位此轮消息，请刷新会话。');
      if(!preview){
        const archive=applyNewerArchive({before:marker.seq},records,page,timeline.liveBefore,String(low));
        timeline.archive=archive;
        rememberTurnNeighbors(timeline,page);
        timeline.request=null;timeline.requestDirection=null;timeline.error='';timeline.errorDirection=null;
      }
      return item;
    }catch(error){
      if(!signal?.aborted&&(!preview||error?.status===401))readError(ctx,error);
    }
  }
  async function loadOlder(){
    const ctx=readingContext(), timeline=state.timeline;
    if(!ctx.session_id||!observing(ctx)||!state.capabilities.has(TRANSCRIPT_WINDOW)||timeline.request)return;
    const initialArchive=!!timeline.archive;
    const archive=timeline.archive;
    const before=archive?archive.before:timeline.liveBefore;
    if(before===null||before===undefined)return;
    const request={};timeline.request=request;timeline.requestDirection='older';timeline.error='';timeline.errorDirection=null;onChange();
    try{
      const result=await rpc.call('session.transcript',{session_id:ctx.session_id,before_seq:before,limit:TRANSCRIPT_PAGE_LIMIT});
      if(!observing(ctx)||timeline.request!==request)return;
      if(result.session_id!==undefined&&result.session_id!==ctx.session_id)throw new Error('会话响应不匹配');
      const boundary=decimal(before);
      const records=pageRecords(result,'messages',0n,boundary-1n);
      const next=olderCursor(result,boundary-1n);
      timeline.archive=applyOlderArchive(timeline.archive,records,next);
      rememberTurnNeighbors(timeline,result);
      // Live retention may trim the oldest live rows while this first archive
      // page is in flight. Open the refill gap once the archive now exists so
      // the dropped rows are never silently skipped between archive and live.
      if(!initialArchive)openArchiveGap(timeline,boundary);
    }catch(error){
      if(observing(ctx)&&timeline.request===request){
        timeline.error='无法加载更早的消息，请重试。';timeline.errorDirection='older';
        if(error?.status===401)readError(ctx,error);
      }
    }finally{
      if(observing(ctx)&&timeline.request===request){timeline.request=null;timeline.requestDirection=null;onChange();}
    }
  }
  async function loadNewer(){
    const ctx=readingContext(), timeline=state.timeline;
    if(!ctx.session_id||!observing(ctx)||!state.capabilities.has(TRANSCRIPT_WINDOW)||timeline.request||!timeline.archive||timeline.archive.after===null)return;
    const archive=timeline.archive,after=archive.after;
    const request={};timeline.request=request;timeline.requestDirection='newer';timeline.error='';timeline.errorDirection=null;onChange();
    try{
      const result=await rpc.call('session.transcript',{session_id:ctx.session_id,after_seq:after,limit:TRANSCRIPT_PAGE_LIMIT});
      if(!observing(ctx)||timeline.request!==request)return;
      if(result.session_id!==undefined&&result.session_id!==ctx.session_id)throw new Error('会话响应不匹配');
      const low=decimal(after),high=decimal(result.next_seq);
      if(high<low||(Array.isArray(result.messages)&&result.messages.length&&high===low))throw new Error('分页游标未推进');
      const records=pageRecords(result,'messages',low,high);
      timeline.archive=applyNewerArchive(timeline.archive,records,result,timeline.liveBefore,after);
      rememberTurnNeighbors(timeline,result);
    }catch(error){
      if(observing(ctx)&&timeline.request===request){
        timeline.error='无法加载较新的消息，请重试。';timeline.errorDirection='newer';
        if(error?.status===401)readError(ctx,error);
      }
    }finally{
      if(observing(ctx)&&timeline.request===request){timeline.request=null;timeline.requestDirection=null;onChange();}
    }
  }
  async function loadEarliest(){
    const ctx=readingContext(), timeline=state.timeline;
    if(!ctx.session_id||!observing(ctx)||!state.capabilities.has(TRANSCRIPT_WINDOW)||timeline.request)return;
    const start=timeline.archive?timeline.archive.before:timeline.liveBefore;
    if(start===null||start===undefined)return;
    const request={};timeline.request=request;timeline.requestDirection='earliest';timeline.error='';timeline.errorDirection=null;onChange();
    try{
      let after='0',applied=false;
      for(let page=0;page<1000;page++){
        const result=await rpc.call('session.transcript',{session_id:ctx.session_id,after_seq:after,limit:TRANSCRIPT_PAGE_LIMIT});
        if(!observing(ctx)||timeline.request!==request)return;
        if(result.session_id!==undefined&&result.session_id!==ctx.session_id)throw new Error('会话响应不匹配');
        const low=decimal(after),high=decimal(result.next_seq);
        if(high<low||(Array.isArray(result.messages)&&result.messages.length&&high===low))throw new Error('分页游标未推进');
        const records=pageRecords(result,'messages',low,high);
        const floor=timeline.liveBefore===null?null:decimal(timeline.liveBefore);
        const incoming=floor===null?records:records.filter(record=>decimal(record.seq)<floor);
        const reachedLive=floor===null
          ?result.has_more!==true
          :records.some(record=>decimal(record.seq)>=floor)||high+1n>=floor;
        if(!reachedLive&&!incoming.length&&result.has_more===true){
          if(high<=low)throw new Error('分页游标未推进');
          after=result.next_seq;
          continue;
        }
        applied=true;
        rememberTurnNeighbors(timeline,result);
        if(reachedLive&&!incoming.length&&!timeline.archive){
          timeline.liveBefore=null;
          break;
        }
        const existing=timeline.archive;
        const canMergeExisting=!!(existing&&existing.before!==null&&high+1n>=decimal(existing.before));
        if(canMergeExisting){
          const exact=mergeHistory(mergeArchive(existing,incoming));
          const trimmed=trimNewest(exact,HISTORY_MESSAGES);
          let nextAfter=reachedLive
            ?null
            :(existing.after===null?null:(decimal(existing.after)>=high?existing.after:result.next_seq));
          if(trimmed.dropped){
            nextAfter=trimmed.messages.size?[...trimmed.messages.values()].reduce((a,b)=>decimal(a.seq)>decimal(b.seq)?a:b).seq:result.next_seq;
          }
          timeline.archive={messages:trimmed.messages,before:null,after:nextAfter};
        }else{
          if(!reachedLive&&(typeof result.next_seq!=='string'||high<=0n))throw new Error('分页游标未推进');
          const trimmed=trimNewest(mergeHistory(incoming),HISTORY_MESSAGES);
          const nextAfter=reachedLive&&!trimmed.dropped
            ?null
            :(trimmed.dropped&&trimmed.messages.size
              ?[...trimmed.messages.values()].reduce((a,b)=>decimal(a.seq)>decimal(b.seq)?a:b).seq
              :result.next_seq);
          timeline.archive={messages:trimmed.messages,before:null,after:nextAfter};
        }
        break;
      }
      if(!applied&&decimal(after)>0n){
        timeline.archive={messages:new Map(),before:null,after};
      }
    }catch(error){
      if(observing(ctx)&&timeline.request===request){
        timeline.error='无法加载更早的消息，请重试。';timeline.errorDirection='earliest';
        if(error?.status===401)readError(ctx,error);
      }
    }finally{
      if(observing(ctx)&&timeline.request===request){timeline.request=null;timeline.requestDirection=null;onChange();}
    }
  }
  function showLatest(){
    const timeline=state.timeline;
    timeline.request=null;timeline.requestDirection=null;timeline.archive=null;
    timeline.error='';timeline.errorDirection=null;onChange();
  }
  const readTranscript=(ctx,options)=>readPages({rpc,state,ctx,method:'session.transcript',field:'messages',map:'messages',cursor:'transcriptCursor',legacyBounded:true,now,...options,isCurrent:()=>observing(ctx)});
  function settlePreviewHandoff(){
    const handoff=previewHandoff,preview=state.preview;
    if(handoff?.timeline===state.timeline&&state.messages.get(handoff.id)?.type==='model.response'){
      previewHandoff=null;
      if(preview?.run_id===handoff.run&&preview?.step_id===handoff.step){clearPreview(state);return;}
    }
    // HTTP can observe the finished response before a WS notice or even
    // before its corresponding raw event read. Retire it before repainting.
    if(preview&&publishedResponse(state,preview))clearPreview(state);
  }
  function loadIncrementalTranscript(ctx,hintedSeq=null,forcePaint=false){
    if(!observing(ctx))return;
    const timeline=state.timeline;
    if(transcriptRead?.timeline===timeline){
      transcriptRead.changed||=forcePaint;
      if(hintedSeq!==null&&(transcriptRead.hintedSeq===null||hintedSeq>transcriptRead.hintedSeq))transcriptRead.hintedSeq=hintedSeq;
      return transcriptRead.promise;
    }
    const request={timeline,hintedSeq:null,promise:null,changed:forcePaint};transcriptRead=request;
    request.promise=readTranscript(ctx,{onVisibleChange(){request.changed=true;}}).then(more=>{
      if(!observing(ctx)||transcriptRead!==request)return false;
      onHealthy();
      return more;
    }).catch(error=>{
      request.hintedSeq=null; // Regular polling handles failures without an eager retry.
      if(observing(ctx)&&transcriptRead===request)readError(ctx,error);
      return null;
    }).finally(()=>{
      if(transcriptRead!==request)return;
      transcriptRead=null;
      if(!observing(ctx))return;
      const preview=state.preview;
      settlePreviewHandoff();
      // Only a notice received during this read may request one follow-up.
      if(request.hintedSeq!==null&&request.hintedSeq>decimal(state.transcriptCursor))void loadIncrementalTranscript(ctx);
      if(request.changed||preview!==state.preview)onChange();
    }).catch(error=>{
      if(observing(ctx))readError(ctx,error);
      return null;
    });
    return request.promise;
  }
  function noteTranscriptChange(event){
    let seq;try{seq=decimal(event.seq);}catch{schedule();return;}
    if(seq<=decimal(state.transcriptCursor))return;
    const preview=state.preview, payload=event.payload;
    if(event.type==='model.response'&&typeof event.event_id==='string'&&event.event_id&&preview?.run_id===payload.run_id&&preview?.step_id===payload.step_id){
      previewHandoff={timeline:state.timeline,id:event.event_id,run:payload.run_id,step:payload.step_id};
    }
    // A notification is an invalidation hint, never the source of the card or cursor.
    void loadIncrementalTranscript(readingContext(),seq);
  }
  function loadInitialTranscript(ctx){
    const timeline=state.timeline;
    if(timeline.initialRequest)return timeline.initialRequest;
    timeline.initialError=false;
    // Initial history owns only the transcript, never session state or write eligibility.
    timeline.initialRequest=readTranscript(ctx,{maxPages:1}).catch(error=>{
      if(!observing(ctx))return;
      timeline.initialError=true;
      if(error?.status===401)readError(ctx,error);
    }).finally(()=>{
      if(observing(ctx)){timeline.initialRequest=null;onChange();}
    });
    return timeline.initialRequest;
  }
  async function retryHistory(){
    const ctx=readingContext(),timeline=state.timeline;
    if(!ctx.session_id||!observing(ctx)||!timeline.initialError||timeline.initialRequest)return;
    const request=loadInitialTranscript(ctx);
    onChange();
    await request;
    if(observing(ctx)&&timeline.messageReady)await reconcile();
  }
  async function reconcile(topics=null) {
    const ctx=readingContext(), timeline=state.timeline;
    if(!observing(ctx))return;
    const initial=!!ctx.session_id&&!timeline.messageReady;
    // A narrower hint must not replace an already scheduled catch-up.
    const full=!topics||topics.has('all')||initial||timeline.resumed||statusRetry!==null||backgroundRetry!==null;
    const step=full||topics.has('step');
    // First history and current run state can each paint on arrival.
    if(initial&&!timeline.initialError)loadInitialTranscript(ctx);
    const status=step&&refreshStatus(ctx,full);
    const changed=!!planHint&&planHint.connection===state.connectionEpoch&&current(state,planHint.ctx);
    planHint=null;
    if((full||changed)&&ctx.session_id&&reconcilePlan)void Promise.resolve(reconcilePlan({changed})).catch(error=>readError(ctx,error));
    if(!full&&topics.has('jobs'))void Promise.resolve(reconcileJobs()).then(more=>{
      if(more&&observing(ctx))queueRefresh('jobs');
    }).catch(error=>readError(ctx,error));
    if(step)await Promise.all([status,refreshBackground(ctx,initial,full)]);
  }
  async function refreshBackground(ctx,initial,full=true) {
    if(backgroundRetry!==null){clock.clearTimeout(backgroundRetry);backgroundRetry=null;}
    if(!observing(ctx))return;
    if(sameSelection(backgroundRead?.ctx,ctx)){backgroundRead.again=true;return;}
    const ticket={ctx,again:false};backgroundRead=ticket;
    const valid=()=>backgroundRead===ticket&&observing(ctx);
    async function read(task){
      if(!valid()||!task)return false;
      try{return await task();}
      catch(error){if(valid())readError(ctx,error);return false;}
    }
    try {
      // Resume the cached cursor without waiting for the workspace list or raw events.
      const timeline=state.timeline;
      const catchUp=timeline.resumed?loadIncrementalTranscript(ctx):null;
      timeline.resumed=false;
      // These reads must not delay the run and approval projection above.
      if(full){await read(reconcileWorkspace);await read(reconcileHistory);}
      if(!ctx.session_id||!valid())return;
      if(initial&&timeline.initialRequest)await timeline.initialRequest;
      const before=state.eventCursor;
      const moreEvents=await read(()=>readPages({rpc,state,ctx,method:'session.events',field:'events',map:'events',cursor:'eventCursor',legacyBounded:true,now,isCurrent:valid}));
      if(!valid())return;
      const eventsChanged=before!==state.eventCursor;
      if(!full){
        // The model response already requested its transcript directly. Raw
        // events carry retry notices, but cannot retire a preview on their own.
        if(eventsChanged)onChange();
        ticket.again||=moreEvents;
        return;
      }
      const moreMessages=!initial&&await (catchUp??loadIncrementalTranscript(ctx,null,eventsChanged));
      if(!valid())return;
      const preview=state.preview, data=state.data;
      // Do not blank the preview just because the independent state read won
      // the race with the committed transcript. Explicit stop is handled below.
      if(preview&&moreMessages!==null&&timeline.messageReady&&data&&(data.active_run_id!==preview.run_id||[...state.events.values()].some(e=>
        committedModelResponse(e,preview)||(e.type==='model.failed'&&(!e.session_id||e.session_id===preview.session_id)&&
        e.payload?.run_id===preview.run_id&&e.payload?.step_id===preview.step_id&&e.payload?.attempt_id===preview.attempt_id))))clearPreview(state);
      if(initial||catchUp||preview!==state.preview)onChange();
      const moreJobs=await read(reconcileJobs);
      ticket.again=ticket.again||moreEvents||moreMessages||moreJobs;
    } finally {
      if(backgroundRead===ticket){
        backgroundRead=null;
        if(ticket.again&&!stopped&&observing(ctx))backgroundRetry=clock.setTimeout(()=>refreshBackground(ctx,!state.timeline.messageReady),RECONCILE_DELAY_MS);
      }
    }
  }
  async function refreshStatus(ctx,full=true) {
    if(statusRetry!==null){clock.clearTimeout(statusRetry);statusRetry=null;}
    if(!ctx.session_id||!observing(ctx))return;
    const connection=state.connectionEpoch;
    if(sameSelection(statusRead?.ctx,ctx)&&statusRead.connection===connection){statusRead.again=true;return;}
    cancelStatus();
    const ticket={ctx,connection,controller:new AbortController(),again:false};statusRead=ticket;
    const signal=ticket.controller.signal;
    const observationCurrent=()=>statusRead===ticket&&observing(ctx)&&state.connectionEpoch===connection;
    let hadObservationError=false;
    const observationError=error=>{if(error?.code==='aborted')return;hadObservationError=true;if(observationCurrent())readError(ctx,error);};
    try {
      const lifecycleRevocation=state.sessionLifecycleRevocation, before=state.data, metadata=before?.metadata, questionMutation=state.questionMutation;
      let data;
      try{
        data=await rpc.call('session.state',{session_id:ctx.session_id,
          ...(state.capabilities.has('session.state.window')?{window:true}:{})},undefined,signal);
        if(!observationCurrent())return;
        if(data?.session?.id!==ctx.session_id)throw new Error('会话响应不匹配');
      }catch(error){
        if(!observationCurrent())return;
        if(error?.status===401)observationError(error);
        else if(!state.sessionStateStale){state.sessionStateStale=true;onChange();}
        return;
      }
      // A receipt (or a manual re-read) published during this read owns the
      // newer projection. Re-read rather than rewind its title or controls.
      if(state.data!==before||state.data?.metadata!==metadata||state.questionMutation!==questionMutation){ticket.again=true;return;}
      // Only a state read begun after the latest notice can restore attachment eligibility.
      if(state.sessionLifecycleRevocation===lifecycleRevocation&&data.metadata?.lifecycle==='active')state.sessionLifecycleRevocation=null;
      const titleChanged=typeof data.session.title==='string'&&data.session.title!==state.session.title;
      if(titleChanged)state.session={...state.session,title:data.session.title};
      state.data=data;state.sessionStateStale=false;onHistoryState(data);
      if(titleChanged)onTitleChange();
      if(state.preview&&data.controls?.user_stopped){retainInterruptedPreview(state);clearPreview(state);}
      settlePreviewHandoff();onChange();
      if(!full&&!pendingApprovalId(state)&&!data.pending_question_id&&!data.session.pending_question_id)return;
      const hasQuestions=state.capabilities.has('question.list');
      const approvalWindow=state.capabilities.has('approval.window');
      const hasApprovals=approvalWindow||state.capabilities.has('approval.list');
      async function readQuestions(){
        if(!hasQuestions||!observationCurrent())return;
        const mutation=state.questionMutation??0;
        try {
          const questions=await rpc.call('question.list',{session_id:ctx.session_id,limit:50},undefined,signal);
          const hadQuestions=state.questions.length>0;
          if(observationCurrent()&&applyQuestionList(state,questions.questions??[],mutation)
            &&(hadQuestions||state.questions.length))onChange();
        } catch(error){observationError(error);}
      }
      async function readApprovals(){
        if(!hasApprovals||!observationCurrent())return null;
        const mutation=state.approvalMutation;
        try {
          const approvals=await rpc.call(approvalWindow?'approval.window':'approval.list',{session_id:ctx.session_id},undefined,signal);
          if(!observationCurrent())return null;
          if(approvalWindow&&(approvals.session_id!==ctx.session_id||!Object.hasOwn(approvals,'pending')))throw Error('待审批响应范围不匹配');
          const records=approvalWindow?(approvals.pending?[approvals.pending]:[]):approvals.approvals;
          const hadApprovals=state.approvals.length>0;
          if(applyApprovalList(state,records,mutation)&&(hadApprovals||records.length))onChange();
          return mutation;
        } catch(error){observationError(error);return null;}
      }
      let mutation;
      if(hasQuestions&&approvalWindow&&pendingApprovalId(state)){
        // Each summary can publish on arrival; the join only gates follow-up
        // reads. A 401 invalidates both results, even before the caller logs out.
        [,mutation]=await Promise.all([readQuestions(),readApprovals()]);
      }else{
        await readQuestions();
        mutation=await readApprovals();
      }
      if(!observationCurrent()||(hasApprovals&&mutation===null))return;
      if(!hadObservationError)onHealthy();
      // A missing pending ID does not confirm a timed-out decision. Recover
      // only one uncertain decision, without fetching command details/history.
      const checks=approvalWindow&&state.approvalMutation===mutation?approvalChecks(state):null;
      const check=checks && [...checks.values()].find(row=>!row.inFlight&&!row.result);
      if(check){
        let status;
        try{status=await rpc.call('approval.window',{session_id:ctx.session_id,approval_id:check.id},undefined,signal);}
        catch(error){observationError(error);return;}
        if(!observationCurrent())return;
        if(state.approvalMutation===mutation&&approvalChecks(state)===checks&&checks.get(check.id)===check&&
          status.session_id===ctx.session_id&&status.approval?.id===check.id&&
          (status.approval.status==='pending'||isTerminalApprovalStatus(status.approval.status))){
          checks.set(check.id,{id:check.id,result:status.approval.status});onChange();
        }
      }
    } catch(error) {observationError(error);}
    finally {
      if(statusRead===ticket){
        statusRead=null;
        if(ticket.again&&!stopped&&observing(ctx)&&connection===state.connectionEpoch)statusRetry=clock.setTimeout(()=>refreshStatus(ctx),RECONCILE_DELAY_MS);
      }
    }
  }
  function schedule(){queueRefresh('all');}
  function queueRefresh(topic) {
    if(stopped)return;
    if(debounce===null){
      pendingTopics=new Set();
      debounce=clock.setTimeout(()=>{debounce=null;return reconcile(pendingTopics);},RECONCILE_DELAY_MS);
    }
    pendingTopics.add(topic);
  }
  function bumpConnection(){
    state.connectionEpoch=(Number.isSafeInteger(state.connectionEpoch)?state.connectionEpoch:0)+1;
    if(statusRetry!==null){clock.clearTimeout(statusRetry);statusRetry=null;}
    cancelStatus();
    if(state.session?.id)state.sessionStateStale=true;
  }
  function connect() {
    if(stopped||!state.authenticated||(state.workbench&&!state.workspaceId))return;
    if(socket){
      const old=socket;socket=null;old.close();connected=false;
    }
    const ws=new WebSocketClass((location.protocol==='https:'?'wss:':'ws:')+'//'+location.host+'/ws'+(state.workspaceId?'?workspace_id='+encodeURIComponent(state.workspaceId):'')); socket=ws;
    // A quick automatic retry keeps the last "已连接" status visible; only a
    // loss beyond the grace period, or a deliberate manual reconnect, says
    // "连接中". Initial connect still announces it normally.
    if(disconnectNotice===null&&!lossNotified)onConnection('连接中');
    ws.onopen=()=>{if(socket!==ws||!state.authenticated)return;
      clearDisconnectNotice();
      if(reconnect!==null){clock.clearTimeout(reconnect);reconnect=null;}
      connected=true;lossNotified=false;reconnectAttempt=0;
      // A new physical generation cancels reads fenced to the old socket. It
      // never clears the confirmed business snapshots; baseline reads replace
      // them only after a complete successful response.
      bumpConnection();
      onConnection('已连接');onChange?.();onConnectionReady();schedule();};
    ws.onmessage=event=>{
      if(socket!==ws||!state.authenticated)return;
      let frame;try{frame=JSON.parse(event.data);}catch{return;}
      // A gap is an invalidation hint, not cursor progress or a disconnect.
      if(frame.method==='events.lagged'){onBlackboardChanged();schedule();return;}
      const p=frame.params??{};
      if(frame.method==='workspace.changed') {onWorkspaceChanged(p);onChange();schedule();return;}
      // Run observations are workspace-scoped, even when the chat is on a
      // different session. Use frames only as hints to read the live snapshot.
      if(frame.method==='session.state'||(frame.method==='session.event'&&['run.started','run.finished','approval.requested','approval.decided'].includes(p.event?.type)))onRunActivity();
      if(frame.method==='session.state'){
        onHistoryState(p);
      }
      if((p.session_id??p.session?.id)!==state.session?.id){
        // The workspace-scoped socket may report a title for another sidebar row.
        // Only invalidate caches here; the durable list determines the title.
        if(frame.method==='session.event'&&p.event?.type==='session.title.updated')onTitleChange();
        return;
      }
      if(frame.method==='session.state'&&state.session&&['archived','deleted'].includes(p.metadata?.lifecycle)){
        // The notification can revoke ephemeral attachments immediately, but
        // cannot grant access. Keep the durable snapshot for reconciliation.
        state.sessionLifecycleRevocation={...context(state), lifecycle:p.metadata.lifecycle};
        onChange?.();
      }
      if(frame.method==='team.activity') {onTeamActivity(p);return;}
      if(frame.method==='session.blackboard.changed') {onBlackboardChanged();return;}
      if(frame.method==='job.started'||frame.method==='job.finished') {onJob(p);queueRefresh('jobs');return;}
      if(frame.method==='model.preview') {if(acceptPreview(state,p))onPreviewChange(); else schedule();return;}
      if(frame.method==='session.event'||frame.method==='session.state'||frame.method==='tasknode.updated') {
        // The raw event cursor only advances on HTTP reads. A newer sequence
        // here is not proof of loss and must not blank the preview mid-handoff.
        const type=frame.method==='session.event'?p.event?.type:frame.method;
        if(type==='blackboard.updated'){onBlackboardChanged();return;}
        if(type==='tasknode.updated'){
          planHint={ctx:context(state),connection:state.connectionEpoch};
          queueRefresh('plan');return;
        }
        // The live transcript owns visible tool cards. Intermediate journal
        // records have no independent UI and remain covered by cursor reads.
        if(state.capabilities.has(TRANSCRIPT_WINDOW)&&state.timeline.messageReady){
          if(type==='tool.result'||(type==='model.response'&&p.event.payload?.purpose==='main')){
            noteTranscriptChange(p.event);
            if(type==='model.response')queueRefresh('step');
            return;
          }
          if(type==='tool.intent'||type==='tool.started'||type==='budget.admitted'||type==='budget.settled'||
            type==='model.request.started'||(type==='request.snapshot'&&p.event.payload?.purpose==='main'))return;
        }
        schedule();
      }
    };
    // An error normally precedes close. Let the delayed close notice own the
    // user-facing message instead of flashing two technical strings.
    ws.onerror=()=>{if(socket===ws)noteConnectionLoss();};
    ws.onclose=()=>{
      if(socket!==ws||stopped)return;
      socket=null;
      connected=false;
      noteConnectionLoss();
      // The HTTP polling path remains authoritative while notifications are down.
      schedule();
      scheduleReconnect();
    };
  }
  return {reconcile,schedule,loadOlder,loadNewer,loadEarliest,readTurn,showLatest,retryHistory,start(){if(!stopped)return;stopped=false;connect();tick=clock.setInterval(reconcile,POLL_INTERVAL);},
    stop(){
      stopped=true;if(tick!==null){clock.clearInterval(tick);tick=null;}
      for(const timer of [reconnect,debounce,statusRetry,backgroundRetry,disconnectNotice])if(timer!==null)clock.clearTimeout(timer);
      reconnect=debounce=statusRetry=backgroundRetry=disconnectNotice=null;lossNotified=false;reconnectAttempt=0;
      const ws=socket;socket=null;connected=false;ws?.close();cancelStatus();
      backgroundRead=transcriptRead=previewHandoff=planHint=expired=null;
    },
    reconnect(){if(stopped)return;clearDisconnectNotice();lossNotified=false;if(reconnect!==null){clock.clearTimeout(reconnect);reconnect=null;}reconnectAttempt=0;connect();}};
}
