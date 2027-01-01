import {el,clipped,patchChildren} from '../renderers/safe.mjs';
import {TURN_LIVE_TAIL,selectLiveTailRange,messageNode,messageReasoningNode,renderPreview,followReasoningOnOpen,syncReasoningSummary,transcriptRows,toolCard} from '../renderers/messages.mjs';
import {decimal,mergeRecords,TRANSCRIPT_WINDOW,eligibility,workspaceWritable,context,current,operationId,activeSession,pendingApprovalId,permissionScope,outcomeAcknowledgementSupported,outcomeAcknowledgementEligible,sessionSettingBlock,LIVE_SESSION_SETTINGS,SESSION_PERMISSION_SET,currentModelSelection,settleModelOptimistic} from '../state.mjs';
import {$,status,setText,setValue,markBusy,option,capabilityControls,STATUS_AUTO_CLEAR_MS} from './dom.mjs';
import {formatLocalTime,formatTimeRange} from '../time.mjs';
import {matchesSession} from '../search-match.mjs';
import {imageInputAvailable,imageMetadataNodes} from '../images.mjs';
import {artifactDeliveryAvailable} from '../artifacts.mjs';
import {imageUploadSupported} from '../image-uploads.mjs';
import {createTranscriptPreview} from './transcript-preview.mjs';
import {createTurnChanges} from './turn-changes.mjs';
import {modelFailureTags,runNotices,renderActivitySignal,runNoticeNode} from './run-notices.mjs';
import {compactionReason} from './usage.mjs';
export const TRANSCRIPT_ROW_LIMIT=1000;
export const TURN_FOLD_BATCH=80;
export const TURN_FOLD_WINDOW=240;
export {TURN_LIVE_TAIL,selectLiveTailRange};
export const TURN_RULER_LIMIT=10;
export const HISTORY_EDGE_THRESHOLD=192;
const THINKING_SET='session.thinking.set';
const THINKING_LEVEL_LABELS={none:'关闭',minimal:'最低',low:'低',medium:'中',high:'高',xhigh:'很高',max:'最高',ultra:'极高'};
const LIFECYCLE_LABELS={active:'活跃',archived:'已归档',deleted:'已删除'};
const RUN_STATUS_LABELS={active:'运行中',running:'运行中',waiting_approval:'等待审批',waiting_question:'等待回答',completed:'已完成',stopped:'已停止',failed:'失败',cancelled:'已取消',budget_exhausted:'预算耗尽',needs_review:'待核对',orphaned:'已中断'};
const HEADER_STATUS_ICONS={running:'running',paused:'paused','waiting-approval':'paused','waiting-answer':'paused',waiting_approval:'paused',waiting_question:'paused',budget_exhausted:'paused',stopping:'paused',stopped:'stopped',cancelled:'stopped'};
const labelFor=(labels,value,fallback)=>Object.hasOwn(labels,value)?labels[value]:fallback;
const thinkingLevelText=value=>labelFor(THINKING_LEVEL_LABELS,value,clipped(String(value),60));
const lifecycleText=value=>labelFor(LIFECYCLE_LABELS,value,'状态未知');
const sessionStatusText=value=>labelFor(LIFECYCLE_LABELS,value,value==='idle'?'空闲':labelFor(RUN_STATUS_LABELS,value,'状态未知'));
const yesNo=value=>value===true?'是':value===false?'否':'未知';
function modelStateText(configuration){
  if(!configuration)return '配置尚未读取';
  return '已声明：'+yesNo(configuration.declared)+' · 已配置：'+yesNo(configuration.configured)
    +' · 就绪：'+yesNo(configuration.ready)+' · 连接已验证：'+yesNo(configuration.connectivity_verified);
}
// Prefer the human label, then the real wire model, and only then the internal
// catalog id: several ids can share one wire model, and a gateway deployment
// makes the internal id useless for identifying the model actually requested.
export function modelBindingDisplay(binding,provider,model){
  if(!binding)return {text:'尚未绑定模型',title:'尚未绑定模型'};
  const wire=typeof model?.wire_model==='string'?model.wire_model.trim():'';
  const label=typeof model?.label==='string'?model.label.trim():'';
  return {
    text:label||wire||binding.model_id,
    title:'服务商：'+(provider?.name?provider.name+'（'+binding.provider_id+'）':binding.provider_id)
      +' · 请求模型：'+(wire||'未知')+' · 模型 ID：'+binding.model_id,
  };
}

export function createThinkingControls(state,{rpc,render,onError,refresh}){
  let panelKey, panelModel, draft, reading, options, optimistic, rebaseRevision, queuedSave = false;
  const supported=()=>state.capabilities.has(THINKING_SET);
  const configuration=()=>state.data?.configuration;
  const binding=()=>state.data?.metadata?.selection??configuration()?.selection;
  const revision=()=>state.data?.metadata?.revision;
  const modelKey=()=>JSON.stringify([state.epoch,state.connectionEpoch,state.session?.id,supported(),binding()?.provider_id,binding()?.model_id]);
  const key=()=>JSON.stringify([modelKey(),revision()]);
  const levels=()=>{
    const values=configuration()?.thinking?.selectable_levels??configuration()?.thinking_levels;
    return Array.isArray(values)&&values.every(value=>typeof value==='string')?values:null;
  };
  const saved=()=>state.data?.metadata?.thinking_level??'';
  const committed=()=>optimistic!==undefined?optimistic:saved();
  const writable=(block=sessionSettingBlock(state,THINKING_SET))=>{
    const available=levels();
    return !block&&!!binding()&&Number.isSafeInteger(revision())&&revision()>=0&&!!available
      &&(available.length>0||!!saved())&&!state.busy.has('model')&&reading!==key();
  };
  const settingBusy=()=>state.busy.has('model')||state.busy.has('thinking');
  const readable=()=>state.authenticated&&!!state.session&&supported()&&!state.busy.has('action')&&!settingBusy()&&reading!==key();
  function sync(){
    const nextKey=key(),nextModel=modelKey(),available=levels();
    if(panelKey!==nextKey){
      // A save advances the session revision itself. Keep a newer draft only
      // for that exact own revision; an external or model change still drops it.
      const keepDraft=rebaseRevision!==null&&panelModel===nextModel&&revision()===rebaseRevision;
      if(!keepDraft){draft=undefined;optimistic=undefined;}
      rebaseRevision=null;
      panelKey=nextKey;
    }
    if(panelModel!==nextModel){panelModel=nextModel;status('thinking-status','');}
    if(draft&& !available?.includes(draft))draft=undefined;
    if(optimistic!==undefined&&optimistic!==''&&!available?.includes(optimistic))optimistic=undefined;
    if(optimistic!==undefined&&saved()===optimistic)optimistic=undefined;
    const select=$('thinking-level'), values=supported()?available??[]:[];
    const unavailable=supported()&&saved()&&!values.includes(saved())?saved():null;
    const nextOptions=JSON.stringify([values,unavailable]);
    if(options!==nextOptions){
      options=nextOptions;
      const retained=unavailable?option(unavailable,`已失效：${thinkingLevelText(unavailable)}`):null;
      if(retained)retained.disabled=true;
      select.replaceChildren(option('','继承模型默认'),...values.map(level=>option(level,thinkingLevelText(level))),...(retained?[retained]:[]));
    }
    const value=draft??committed();
    select.value=values.includes(value)||value===unavailable?value:'';
    const block=sessionSettingBlock(state,THINKING_SET),running=!!state.data?.active_run_id;
    select.disabled=!writable(block);
    $('thinking-read-btn').disabled=!readable();
    $('thinking-save-btn').disabled=select.disabled||settingBusy()||draft===undefined||draft===saved();
    const effective=configuration()?.effective_thinking_level;
    const provider=state.catalog?.providers?.[binding()?.provider_id];
    const authority=configuration()?.thinking;
    const declared=authority?.declared_levels??configuration()?.capabilities?.thinking_levels;
    const missing=Array.isArray(declared)&&available ? declared.filter(level=>typeof level==='string'&&!available.includes(level)) : [];
    const selected=binding(), modelId=selected?.model_id, providerId=selected?.provider_id;
    const model=provider?.models?.[modelId];
    const modelName=(provider?.name||providerId)+' / '+(model?.label||modelId);
    const profile=authority?.profile??provider?.profile;
    const mappingHelp=(profile==='open_ai_responses'
      ?'请到「设置 → 服务商 → Responses 推理强度」添加挡位并保存。'
      :profile==='anthropic_messages'?'请到「设置 → 服务商 → Anthropic 思考模式」配置挡位并保存。'
      :'请在「设置 → 服务商」为该模型配置思考挡位并保存。')+' 当前会话模型：'+modelName+'。';
    $('thinking-effective').textContent=supported()&&available
      ?(running?'后续步骤配置：':'当前生效：')+(effective==null?'未设置':thinkingLevelText(effective))
        +(saved()?' · 已保存覆盖：'+thinkingLevelText(saved()):' · 继承模型默认')
        +(running?' · 当前步骤的冻结挡位不可得':''):'';
    const note=!state.session?'选择会话后可设置思考挡位。'
      :!supported()?'当前 Core 不支持会话思考挡位。'
      :!state.data?'正在读取会话状态。'
      :!binding()?'请先保存会话模型。'
      :!available?'当前 Core 未提供该模型的可选挡位，请重读挡位或检查 Core 版本。'
      :block==='needs_review'?'先处理未确认的工具结果，再保存思考挡位。'
      :block==='legacy_active'?'运行期间不能保存思考挡位。'
      :block?'当前会话暂不可保存思考挡位。'
      :unavailable?'已保存挡位不再可用，请选择「继承模型默认」或有效挡位后保存。'
      :!available.length?(authority?.mode==='unsupported'?'当前会话模型使用的协议不提供思考挡位。当前会话模型：'+modelName+'。'
        :'当前模型没有通过 Core 校验的挡位。'+mappingHelp)
      :state.busy.has('model')?'请等待模型切换完成后再设置思考挡位。'
      :select.disabled?'当前会话暂不可保存思考挡位。'
      :'挡位只应用于当前已保存的模型；切换模型会恢复继承。'+(missing.length?' 未提供给会话的挡位：'+missing.map(thinkingLevelText).join('、')+'。'+mappingHelp:'');
    $('thinking-note').textContent=note+(running&&!select.disabled?' 保存从下一个推理步骤生效，不改变已冻结的请求。':'');
  }
  function change(){
    if(panelKey!==key()||!writable())return;
    const value=$('thinking-level').value;
    if(value===''||levels().includes(value))draft=value===committed()?undefined:value;
    sync();
  }
  async function read(){
    if(!readable())return;
    const ctx=context(state),scope=key(),before=state.data;
    reading=scope;render();status('thinking-status','正在重读…');
    try{
      const data=await rpc.call('session.state',{session_id:ctx.session_id,...(state.capabilities.has('session.state.window')?{window:true}:{})});
      if(!current(state,ctx)||scope!==key())return;
      if(data?.session?.id!==ctx.session_id)throw Error('会话响应不匹配');
      // An intervening reconciliation or mutation owns the newer projection.
      if(state.data===before&&!state.busy.has('action')&&!settingBusy())state.data=data;
      draft=undefined;optimistic=undefined;render();status('thinking-status','已重读会话挡位','is-ok');
    }catch(error){if(current(state,ctx)&&scope===key())onError(error,'thinking-status');}
    finally{if(reading===scope)reading=undefined;if(current(state,ctx))render();}
  }
  function saveHint(error){
    const code=error?.data?.code??error?.data?.kind;
    if(code==='continuation_configuration_changed')return '该会话的受保护续接历史绑定了思考模式（不只是挡位）：服务商要求回传签名/加密的思考块，模式一变就无法在不改写历史的前提下继续。请保持原挡位，或新建会话后再选这个挡位。';
    return null;
  }
  async function save({queue=false}={}){
    if(queue&&state.busy.has('thinking')&&!state.busy.has('model')&&!state.busy.has('action')&&panelKey===key()&&writable()&&draft!==undefined){
      queuedSave=true;return;
    }
    if(panelKey!==key()||!writable()||settingBusy()||state.busy.has('action')||draft===undefined||draft===committed())return;
    if(draft!==''&&!levels().includes(draft))return;
    const ctx=context(state),scope=key(),level=draft||null,savingDraft=draft;
    const expected_revision=Number.isSafeInteger(rebaseRevision)&&rebaseRevision>revision()?rebaseRevision:revision();
    const connection=state.connectionEpoch,live=state.capabilities.has(LIVE_SESSION_SETTINGS);
    const sameSession=()=>current(state,ctx)&&connection===state.connectionEpoch;
    let shouldFlushQueued=false;
    queuedSave=false;
    state.busy.add('thinking');render();status('thinking-status','保存中…');
    try{
      const result=await rpc.call(THINKING_SET,{session_id:ctx.session_id,operation_id:operationId(),expected_revision,level});
      if(!sameSession())return;
      // A notice can reconcile before the RPC resolves. Do not rewind the
      // form or project a live receipt over an independently refreshed state.
      if(scope===key()){
        const response=result?.state??result;
        const savedRevision=live?result?.metadata?.revision:(response?.metadata?.revision??result?.metadata?.revision);
        if(!live){
          if(response?.session?.id===ctx.session_id){
            if(state.capabilities.has('session.state.window')&&!response.window){
              state.data={...state.data,metadata:response.metadata,configuration:response.configuration};
            }else state.data=response;
          }
          else if(result?.metadata&&state.data)state.data.metadata=result.metadata;
        }
        if(draft===savingDraft)draft=undefined;
        if(draft===undefined){
          const savedNow=state.data?.metadata?.thinking_level??'';
          optimistic=savedNow===savingDraft?undefined:savingDraft;
        }
        if(Number.isSafeInteger(savedRevision))rebaseRevision=savedRevision;
      }
      render();
      const message=level===null?'已恢复继承模型默认':'已保存会话思考挡位';
      status('thinking-status',message+(live?'；从下一个推理步骤生效，不改变已冻结的请求。':''),'is-ok');
      refresh();
      shouldFlushQueued=queuedSave&&draft!==undefined&&draft!==committed();
    }catch(error){
      queuedSave=false;
      if(!sameSession())return;
      const hint=saveHint(error);
      if(!hint){onError(error,'thinking-status');}
      else{
        const detail=String(error?.message??error).slice(0,240);
        status('thinking-status',hint+'（Core 返回：'+detail+'） 没有自动重试。','is-error');
      }
    }
    finally{
      if(current(state,ctx)){state.busy.delete('thinking');render();}
      if(shouldFlushQueued&&sameSession()){queuedSave=false;void save({queue:true});}
    }
  }
  return {sync,change,read,save};
}

const PERMISSION_MODES=new Set(['read-only','workspace-write','danger-full-access']);
const DANGEROUS_PERMISSION='danger-full-access';
const PERMISSION_CONFIRM='将当前会话切换为「完全权限（本地）」？\n\n本地工具不再受工作区隔离限制，可能读取或修改工作区外的文件。远端和附加根授权不会扩大。';
const PERMISSION_BLOCK_TITLE={
  unsupported:'当前连接不支持切换权限',loading:'正在读取会话状态',
  workspace:'当前工作区不可写',inactive:'仅活跃会话可切换权限',
  running:'运行或等待审批期间不可切换权限',needs_review:'需先确认待核对结果',
  busy:'请等待当前操作结束',
};
function permissionView(configuration){
  const {permission_mode:mode,revision}=configuration??{};
  return PERMISSION_MODES.has(mode)&&Number.isSafeInteger(revision)&&revision>=0?{mode,revision}:null;
}
function permissionRevisionConflict(error){
  return error?.code===-32020&&error.data?.code==='session_permission_revision_conflict';
}
function permissionRejectedBeforeWrite(error){
  // These Core/ingress replies are pre-dispatch or pre-commit for this RPC.
  // Transport errors, storage errors and generic conflicts are not proof.
  return error?.status===401||[-32601,-32602,-32012,-32040].includes(error?.code)||
    (error?.code===-32020&&['session is not active','session has an active or waiting approval run','workspace is archived'].includes(error.message));
}
function adoptPermission(entry,observed){
  if(!observed)return false;
  // A state read begun before a successful write can arrive after its receipt.
  if(!entry.known||observed.revision>entry.known.revision)entry.known=observed;
  const wasUnsettled=!!entry.pending||entry.requiredRevision!=null;
  if(entry.pending&&observed.revision>entry.pending.revision)entry.pending=null;
  if(entry.requiredRevision!=null&&observed.revision>=entry.requiredRevision)entry.requiredRevision=null;
  return wasUnsettled&&!entry.pending&&entry.requiredRevision==null;
}
export function createPermissionControls(state,{rpc,render,refresh,onError,confirm=message=>globalThis.confirm(message)}){
  let selection,placeholderShown=false;
  const target='composer-permission-status';
  const select=$('composer-permission-mode'),wrap=$('composer-permission');
  const warning=$('composer-permission-warning'),note=$('composer-permission-note');
  const choices=[...select.children],placeholder=option('','权限模式待确认',true);
  function sync(){
    const scope=permissionScope(state),key=JSON.stringify([scope,state.epoch,state.connectionEpoch]);
    if(selection?.key!==key)status(target,'');
    const workspace=state.workspaceId??state.session?.workspace_id, data=state.data;
    const observed=scope&&data?.session?.id===state.session.id&&
      (workspace==null||data.session.workspace_id===workspace)&&data.configuration?.storage_poisoned!==true?permissionView(data.configuration):null;
    let entry=state.permissionUpdates.get(scope);
    if(!entry&&observed){entry={known:null,pending:null,requiredRevision:null};state.permissionUpdates.set(scope,entry);}
    if(entry&&adoptPermission(entry,observed))status(target,'');
    const {known,pending,requiredRevision}=entry??{};
    selection={key,scope,entry,known,pending};
    const block=sessionSettingBlock(state,SESSION_PERMISSION_SET),checking=requiredRevision!=null;
    const waiting=!observed||!!pending&&observed.revision<pending.revision;
    // A normal CAS write is nearly always accepted. Keep the chosen mode on
    // screen while it is in flight; ambiguous or conflicted results still fall
    // back to the placeholder and their durable warning below.
    const optimistic=!checking&&pending?.writing===true&&PERMISSION_MODES.has(pending.mode)?pending.mode:null;
    const value=optimistic??(observed&&!pending&&!checking?known.mode:'');
    wrap.hidden=!state.session;
    if(placeholderShown!==!value){
      placeholderShown=!value;select.replaceChildren(...(placeholderShown?[placeholder,...choices]:choices));
    }
    select.value=value;select.dataset.mode=value;
    select.disabled=!!block||waiting||checking||!!pending?.writing||!Number.isSafeInteger(known?.revision+1);
    warning.hidden=value!==DANGEROUS_PERMISSION;
    const blockedTitle=PERMISSION_BLOCK_TITLE[block]??(!observed?'当前权限模式未确认':select.disabled?'当前不可切换权限':'');
    select.title=select.disabled?blockedTitle:'';
    note.textContent=checking?'核对权限中…'
      :pending?.writing?''
      :pending?'上次权限更新待确认，请重新选择'
      :block==='needs_review'?'需先确认待核对结果'
      :'';
    note.hidden=!note.textContent;
  }
  async function change(){
    const mode=select.value,before=selection;
    const stillSelectable=()=>{
      sync(); // Restore the committed or unknown display before handling a selection.
      return before?.key===selection.key&&before.known===selection.known&&before.pending===selection.pending&&!select.disabled;
    };
    if(!stillSelectable()||!PERMISSION_MODES.has(mode)||(!before.pending&&mode===before.known.mode))return;
    const {key,scope,entry,known,pending:previous}=before,session_id=state.session.id;
    const dangerous=mode===DANGEROUS_PERMISSION;
    if(dangerous){
      let accepted=false;
      try{accepted=confirm(PERMISSION_CONFIRM)===true;}catch{/* no trustworthy confirmation */}
      const selectable=stillSelectable();
      if(key!==selection.key)return;
      if(!accepted){status(target,previous?'已取消这次选择；上次更新仍待确认。':'已取消，权限未改变。','',{autoClearMs:previous?0:STATUS_AUTO_CLEAR_MS});return;}
      if(!selectable){status(target,'会话状态已变化，未切换权限。','is-error');return;}
    }
    let operation_id;
    try{operation_id=operationId();}catch(error){onError(error,target);return;}
    const attempt={revision:known.revision,writing:true,mode};
    const selected=()=>state.authenticated&&permissionScope(state)===scope;
    entry.pending=attempt;render();status(target,'');
    try{
      const result=await rpc.call(SESSION_PERMISSION_SET,{session_id,operation_id,expected_revision:attempt.revision,mode,
        ...(dangerous?{confirm_dangerous:true}:{})});
      if(selected())sync();
      if(entry.pending!==attempt)return;
      // rpc checks request identity and captures the workspace route. A fresh
      // CAS commits exactly the selected mode at the next revision.
      const receipt=permissionView(result);
      if(receipt?.mode!==mode||receipt.revision!==attempt.revision+1)throw Error('权限切换回执不匹配，请核对会话权限');
      if(adoptPermission(entry,receipt)&&selected())status(target,'');
    }catch(error){
      if(selected())sync();
      const ownAttempt=entry.pending===attempt;
      if(permissionRevisionConflict(error)){
        // A rejection proves only this attempt failed, not a previous
        // uncertainty at the same CAS revision. A revision hint is not a read.
        if(ownAttempt)entry.pending=previous??null;
        const hinted=error.data.revision;
        const required=Number.isSafeInteger(hinted)&&hinted>attempt.revision?hinted:attempt.revision+1;
        // Even a late conflict can prove the already observed state is stale,
        // without changing ownership of a newer in-flight CAS.
        if(required>entry.known.revision&&required>(entry.requiredRevision??-1)){
          entry.requiredRevision=required;
          if(selected())status(target,'会话配置已变化，请核对最新模式后重选。','is-error');
        }
      }else if(ownAttempt){
        entry.pending=permissionRejectedBeforeWrite(error)?previous??null:{revision:attempt.revision,writing:false};
        if(selected()){
          // An old HTTP request may no longer belong to the active login.
          if(error?.status===401&&selection.key!==key)status(target,'此前的权限请求未通过身份验证。','is-error');
          else onError(error,target);
        }
      }
    }finally{
      if(selected()){render();refresh();}
    }
  }
  return {sync,change};
}

export function filterSessions(sessions, query) {
  const source = Array.isArray(sessions) ? sessions : [];
  if (!String(query ?? '').trim()) return source.slice();
  return source.filter(session => matchesSession(session, query));
}
export function inputOrigin(origin) {
  if (origin === 'user') return '用户';
  if (origin === 'operator_verification') return '人工核验';
  if (origin === 'job_completion') return '作业通知';
  if (origin === 'team_message') return '团队消息';
  if (origin === 'team_completion') return '团队完成通知';
  if (origin === 'team_manual_completion') return '团队手动完成通知';
  return typeof origin === 'string' && origin ? clipped(origin, 60) : '未知来源';
}
export function inputNode(document, input) {
  const pending = !input?.consumed_by;
  const li = el(document, 'li', 'queue-item');
  const origin = typeof input?.origin === 'string' ? input.origin : '';
  li.setAttribute('data-input-origin', origin);
  li.append(el(document, 'strong', 'queue-title', pending ? '待处理' : '已入步'));
  const badge = el(document, 'span', 'badge ' + (pending ? 'is-warn' : 'is-ok'), inputOrigin(origin));
  if (origin === 'team_message' || origin === 'team_completion'
    || origin === 'team_manual_completion' || origin === 'job_completion') {
    badge.title = '系统通知（非用户指令）';
  }
  li.append(badge);
  const content = typeof input?.content === 'string' ? input.content : '';
  li.append(el(document, 'p', 'queue-summary', clipped(content, 240) || '无文字内容'));
  li.append(...imageMetadataNodes(document,input?.images));
  li.append(el(document, 'p', 'queue-meta', formatLocalTime(input?.created_at) ?? '—'));
  const details = el(document, 'details', 'queue-ids');
  details.append(el(document, 'summary', '', 'ID'));
  details.append(el(document, 'p', '', 'input ' + String(input?.id ?? '—') + ' · op ' + String(input?.operation_id ?? '—')));
  li.append(details);
  return li;
}
function runNode(document, run, active, open) {
  const status = run.status;
  const tone = status === 'completed' ? 'finished' : ['failed','orphaned'].includes(status) ? 'failed'
    : ['needs_review','budget_exhausted','waiting_approval','waiting_question'].includes(status) ? 'warning'
    : active || status === 'running' ? 'running' : 'stopped';
  const li = el(document, 'li', 'run-item is-' + tone + (active ? ' is-active' : ''));
  li.dataset.runId = run.id;
  const details = el(document, 'details', 'run-details');
  details.open = open;
  const summary = el(document, 'summary', 'run-head');
  const icon = el(document, 'span', 'run-mark', {finished:'✓',failed:'×',warning:'!',running:'●',stopped:'■'}[tone]);
  icon.setAttribute('aria-hidden','true');
  const label = run.reason === 'unknown_effects' ? '工具结果待确认' : labelFor(RUN_STATUS_LABELS,status,'状态未知');
  const start = formatLocalTime(run.created_at);
  const duration = formatWorkDuration(zonedMillis(run.finished_at) - zonedMillis(run.created_at));
  const meta = [duration, Number(run.steps ?? 0) + ' 步', Number(run.requests ?? 0) + ' 次请求'].filter(Boolean);
  summary.append(icon, el(document,'strong','run-title',label),
    el(document,'span','run-time',start?.slice(5,16) ?? '—'),
    el(document,'span','run-meta',meta.join(' · ')));
  details.append(summary,
    el(document,'p','run-range',formatTimeRange(run.created_at,run.finished_at) ?? '—'),
    el(document,'p','run-id','运行 ID：' + String(run.id ?? '—')));
  if (run.reason || !Object.hasOwn(RUN_STATUS_LABELS,status)) {
    details.append(el(document,'p','run-reason','诊断码：' + clipped(String(run.reason || status || '—'),160)));
  }
  li.append(details);
  return li;
}
// Correlate by run, then explain only structured, safe fields; never display a provider body.
function latestModelFailure(events, runId) {
  if (!runId || !events) return null;
  const relevant=[...events.values()].filter(event=>event?.payload?.run_id===runId);
  const newer=(a,b)=>!b||decimal(a.seq)>decimal(b.seq);
  let finished;
  for(const event of relevant)if(event.type==='run.finished'&&newer(event,finished))finished=event;
  if(finished&&Object.hasOwn(finished.payload,'model_failure_attempt_id')) {
    const attempt=finished.payload.model_failure_attempt_id;
    return attempt ? relevant.find(event=>event.type==='model.failed'&&event.payload.attempt_id===attempt&&decimal(event.seq)<decimal(finished.seq))?.payload??null : null;
  }
  // Older runs did not persist an attempt link. Only use a failed main request,
  // never an auxiliary approval or summary that could fail without ending the run.
  let snapshot, latest;
  for(const event of relevant)if(event.type==='request.snapshot'&&event.payload.purpose==='main'&&newer(event,snapshot))snapshot=event;
  if(!snapshot)return null;
  for(const event of relevant)if((event.type==='model.failed'||event.type==='model.response')&&event.payload.snapshot_event_id===snapshot.event_id&&newer(event,latest))latest=event;
  return latest?.type==='model.failed' ? latest.payload : null;
}
function latestRunFinished(events, runId) {
  if (!runId || !events) return null;
  let finished = null;
  for (const event of events.values()) {
    if (event?.type !== 'run.finished' || event?.payload?.run_id !== runId) continue;
    if (!finished || decimal(event.seq) > decimal(finished.seq)) finished = event;
  }
  return finished?.payload ?? null;
}
// Request-construction failures end the run without a model.failed event.
// Core puts the static provider kind/code on the newest run.finished; render it
// only as a validated diagnostic tag, never as message body text (WDC-005).
function runFinishedProviderTags(events, runId) {
  const payload = latestRunFinished(events, runId);
  return payload ? modelFailureTags({kind: payload.provider_kind, code: payload.provider_code}) : '';
}
function contextBlockMessage(run, events, block) {
  const blocked = run.context_block_reason ? run : latestRunFinished(events, run.id);
  const reason = blocked?.context_block_reason || block?.reason;
  const explanation = block && block.reason === reason ? block.cause : compactionReason({reason});
  if (!explanation) return '';
  const input = blocked?.context_input_tokens, limit = blocked?.context_input_limit_tokens;
  const detail = reason !== 'request_wire_limit' && Number.isSafeInteger(input) && input >= 0 && Number.isSafeInteger(limit) && limit >= 0
    ? `主请求初始估算 ${input.toLocaleString('en-US')} tok，本地发送上限 ${limit.toLocaleString('en-US')} tok。` : '';
  let next = '请缩短输入或换用更大窗口的模型后恢复。也可在同一工作区新建会话，查询原会话继续。';
  if (reason === 'compaction_disabled') next = '可开启上下文压缩后点「恢复运行」。';
  else if (reason === 'l2_disabled') next = '可开启 L2 摘要压缩后点「恢复运行」。';
  else if (reason === 'l2_protected_tool') next = '可在同一工作区新建会话，查询原会话继续。';
  else if (reason === 'request_wire_limit') next = '请减少输入或附件大小。';
  else if (reason === 'l2_summary_request_failed' || reason === 'l2_summary_invalid_output') next = '请查看压缩记录，核对模型和服务状态后恢复。也可在同一工作区新建会话，查询原会话继续。';
  return `Core 未发送本次主请求。${explanation}。${detail}${next}`;
}
export function explainRunFailure(run, events, block=null, reportDetails=null) {
  function describe(message,tags,provider=true) {
    if (reportDetails) {
      reportDetails(tags,provider);
      return message;
    }
    return tags ? message+'（'+tags+'）' : message;
  }
  const reason=run?.reason??latestRunFinished(events,run?.id)?.reason;
  if (block || ['context_window_exceeded', 'context_input_budget_exceeded', 'l2_summary_insufficient'].includes(reason)) {
    const message = contextBlockMessage(run, events, block);
    if (message) return message;
  }
  const reasons = {
    budget_exhausted: '运行已达到会话限制。请查看用量和运行设置，再决定是否恢复。',
    turn_tool_call_limit: '本轮已达到「最大工具调用数」。可在高级运行参数中调高上限，然后在活动面板勾选「重置预算」并恢复运行。',
    tool_call_batch_limit: '模型一次返回的工具调用过多，本批次未执行。请让模型分批操作后重试。',
    skill_selection_changed: '发送请求前，所选技能已变更。请确认当前技能后重试。',
    turn_step_limit: '本轮已达到「最大步数」。可在高级运行参数中调高上限，然后在活动面板勾选「重置预算」并恢复运行。',
    turn_request_limit: '本轮已达到「最大模型请求数」。可在高级运行参数中调高上限，然后在活动面板勾选「重置预算」并恢复运行。',
    context_window_exceeded: 'Core 在发送前估算主请求超出本地发送限制，服务商未收到主请求。请查看压缩记录，缩短输入或改用更大的上下文窗口后恢复。',
    context_input_budget_exceeded: '主请求超过 Core 配置的输入上限，未发送。请查看压缩记录和输入预算设置后恢复。',
    l2_summary_insufficient: 'L2 摘要已生成，但压缩后的主请求仍超出本地放行上限，未发送。历史未删除。请改用更大的上下文窗口后再恢复。',
    active_time_budget: '本次运行超过可用运行时长。请核对运行时长限制后再恢复。',
    empty_reply_limit: '模型连续返回空回复，运行已暂停。请核对模型与协议配置后再恢复。',
    provider_continuation_incompatible: '当前模型不支持续接这段历史。请换回兼容模型，或用当前模型开启新会话。',
    image_request_limit: '图片超过当前模型请求允许的大小或数量。请减少图片后重试。',
    invalid_model_request: '当前模型无法构建这次请求。请核对模型是否支持本次输入或工具。',
    transport_admission_refused: '模型请求未获准发出。请检查当前会话和服务商配置。',
  };
  if (Object.hasOwn(reasons,reason)) {
    const message = reasons[reason];
    if (reason === 'invalid_model_request' || reason === 'provider_continuation_incompatible') {
      const tags = runFinishedProviderTags(events, run?.id);
      return describe(message,tags);
    }
    return message;
  }
  const failure=latestModelFailure(events,run?.id);
  if (failure) {
    const status=failure.http_status, tags=modelFailureTags(failure);
    let message;
    if (status===401) message='模型服务商拒绝了认证。请核对 API Key 是否有效、是否被当前模型使用。';
    else if (status===403) message='模型服务商拒绝了访问。请核对该账号是否有权调用所选模型。';
    else if (status===404) message='模型服务商找不到请求的地址或模型。请核对 Base URL、协议和模型 ID。';
    else if (status===429) message='模型服务商限制了请求。请检查限流、余额或额度，再决定是否重试。';
    else if (Number.isInteger(status)&&status>=500&&status<=599) message='模型服务商暂时无法处理请求。可稍后重试。';
    else if (failure.code==='context_window_exceeded') message='模型服务商判定主请求超出上下文窗口。请缩短输入或换用更大的上下文窗口。';
    else if (status===413) message='模型服务商拒绝了主请求的大小。请缩短输入后重试。';
    else if (status===400||status===422) message='模型服务商不接受本次请求。请核对模型协议、输入和模型能力。';
    else if (failure.code==='plugin_session_expired') message='服务商的远程会话已过期，本地历史已保留。请先在「服务商与模型」中重新登录该账号。若仍无法继续，可新建会话或切换模型。';
    else if (failure.code==='output_length') message='模型已达到单次输出上限。请提高最大输出长度或降低思考挡位后恢复运行。';
    else if (failure.code==='responses_empty_output'||(failure.kind==='incomplete'&&failure.code==='continuation_missing_visible_output')) {
      const output=failure.responses_output;
      const reasoning=output?.completed_reasoning===true||output?.terminal?.reasoning>0||output?.done?.reasoning>0;
      message=reasoning?'Responses 仅返回了推理，未收到正文或工具调用。':'模型请求已结束，未收到正文或工具调用。';
      if(Number.isSafeInteger(failure.empty_reply_limit)&&failure.empty_replies>=failure.empty_reply_limit){
        message+='已达到空回复上限（'+failure.empty_reply_limit+' 次，含首次）。';
      }else if(Number.isSafeInteger(failure.max_attempts)&&failure.attempt===failure.max_attempts-1){
        message+='已达到模型重试上限。';
      }
      message+='可稍后恢复运行。';
    }
    else if (failure.code==='continuation_missing_visible_output'||failure.code==='continuation_output_missing') message='模型续接缺少完整的正文或工具调用。已保留原会话，请检查网关转发的输出项是否完整。';
    else if (failure.code==='duplicate_input_item_id') message='Responses 会话历史中仍有重复的输出项 ID，本次请求未发送。请保留原会话，可先在新会话中继续。不要重复执行已完成的工具。';
    else if (failure.code==='duplicate_output_item') message='Responses 输出项 ID 重复。冲突可能来自会话历史或本次响应。请保留原会话，确认 Core 已更新后再继续。';
    else if (failure.code==='response_continuation_not_supported') message='Responses 返回了当前模式无法续接的思考或压缩状态。若该模型支持思考，请在模型设置中声明思考能力、选定端点支持的默认思考挡位后开启新会话。接口必须返回可用于续接的加密思考状态。';
    else if (failure.code==='continuation_encrypted_content_missing') message='Responses 未返回续接所需的有效加密推理状态。若需要加密续接，请让服务商确认当前模型、端点和推理挡位能返回 reasoning.encrypted_content。若已验证该端点接受原样回放，可在对应模型的高级配置开启「允许 Responses 回放未加密推理」，保存后新开会话；这不等同于加密续接。若已开启仍报错，请核对当前会话所选模型及运行版本。不要重复执行已完成的工具。';
    else if (['continuation_thinking_signature','continuation_thinking_signature_start','continuation_thinking_signature_delta','continuation_thinking_signature_missing','continuation_duplicate_signature'].includes(failure.code)) {
      const missing=failure.code==='continuation_thinking_signature_missing';
      message=(missing
        ?'Anthropic Messages 响应中的思考块结束时没有签名，无法安全续接工具结果。'
        :'Anthropic Messages 的思考签名不完整或格式不符，无法安全续接工具结果。')
        +'若需要签名思考，请让服务商或网关确认在思考块结束前完整返回签名事件，或在新会话选用已验证支持签名续接的端点。'
        +(missing?'仅当已验证网关接受空签名回放时，可在对应模型的高级配置显式开启「允许 Anthropic 回放空签名思考」，保存后新建会话；空签名不是有效签名。':'')
        +'若只需文本和函数工具，请改用文本模式：在「设置 → 服务商与模型」选用未勾选「声明模型支持配置思考挡位」的 Anthropic Messages 配置，再用它开启新会话。不要在原会话切换模式，也不要重复执行已完成的工具。';
    } else if (failure.code==='missing_terminal') message='模型响应流提前结束：未收到这个协议要求的结束事件。请核对协议和接口地址（包括网关前缀或 /v1），以及网关是否完整转发 SSE。';
    else if (failure.code==='content_block_type'||failure.code==='delta_type') message='端点返回了当前 Anthropic Messages 适配器不支持的内容块。请核对服务商协议与模型；若只需对话，可在模型设置中关闭工具调用后用新会话试用。这与强制 JSON 回复无关。';
    else if (failure.code==='provider_error'||failure.code==='provider_error_event') message='模型服务商在响应流中返回了错误。请检查服务商状态、模型配置或稍后重试。';
    else if (failure.code==='invalid_tool_arguments') message='模型返回的工具参数不是有效的 JSON。本次响应中的工具调用未执行，可以重试。';
    else if (failure.code==='tool_arguments_must_be_object') message='模型返回的工具参数缺少有效的 JSON 对象。本次响应中的工具调用未执行，可以重试。';
    else if (failure.code==='conflicting_tool_arguments') message='模型分段返回的工具参数互相冲突。本次响应中的工具调用未执行，可以重试。';
    else if (failure.kind==='protocol') message='模型响应未通过协议校验，Core 已丢弃该响应，未提交其中的助手消息或工具调用。请重试；若持续出现，请检查服务商或网关是否完整转发响应流。';
    else if (failure.kind==='transport') message='未能完成与模型服务商的连接或响应读取。请检查网络、Base URL 和超时设置。';
    else message='模型请求失败。服务商未提供更具体的可安全展示的原因。';
    return describe(message,tags);
  }
  const providerTags=runFinishedProviderTags(events,run?.id);
  const tags=providerTags||modelFailureTags({code:reason});
  const message=run?.requests===0 ? '运行在发出模型请求前失败。' : '运行未完成。';
  return tags ? describe(message,tags,!!providerTags) : message+'Core 没有记录更具体的原因。';
}
const zonedMillis = value => {
  const match=typeof value==='string'&&/^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.(\d{1,9}))?(?:Z|[+-]\d{2}:\d{2})$/.exec(value);
  // Date.parse truncates to milliseconds; the Core's durable time has microseconds.
  return match?Date.parse(value)+Number('0.'+(match[1]?.slice(3)||'0')):NaN;
};
function transcriptRowKey(row) {
  return JSON.stringify([row.item?'item':row.source?'call':'result',
    row.item?.event_id??row.source?.event_id??row.result?.event_id,row.index??null]);
}
function isDirectUserRow(row) {
  return !!(row.item?.type==='user.message'
    &&(!row.item.injection?.origin||row.item.injection.origin==='user'));
}
function isTurnWorkRow(row) {
  if(row.call||row.result)return true;
  return row.item?.message?.role==='assistant';
}
function itemAnswerText(item) {
  if(typeof item?.display_content==='string')return item.display_content;
  return typeof item?.message?.content==='string'?item.message.content:'';
}
function hasReasoningContent(item,canExpand) {
  const reasoning=typeof item?.message?.reasoning_content==='string'&&item.message.reasoning_content.trim();
  return !!(reasoning||(canExpand&&item?.thinking_truncated===true));
}
function formatWorkDuration(ms) {
  if(typeof ms!=='number'||!Number.isFinite(ms)||ms<0)return '';
  const seconds=Math.max(1,Math.round(ms/1000));
  if(seconds<60)return seconds+' 秒';
  const minutes=Math.floor(seconds/60),rest=seconds%60;
  if(minutes<60)return minutes+' 分'+(rest?' '+rest+' 秒':'');
  const hours=Math.floor(minutes/60),mins=minutes%60;
  return hours+' 小时'+(mins?' '+mins+' 分':'');
}
function turnWorkDuration(rows,workRegion,finalIndex) {
  let start=Infinity,end=-Infinity,total=0;
  const observe=index=>{
    if(index<0)return;
    const row=rows[index];
    if(!row||(!isTurnWorkRow(row)&&index!==finalIndex))return;
    const item=row.item??row.result;
    if(!item)return;
    const assistant=item.message?.role==='assistant';
    const rawDuration=assistant?item.request_duration_ms:item.duration_ms;
    const duration=Number.isSafeInteger(rawDuration)&&rawDuration>=0?rawDuration:null;
    if(duration!==null)total+=duration;
    const endAt=zonedMillis(item.created_at);
    if(Number.isFinite(endAt)){
      end=Math.max(end,endAt);
      if(duration!==null)start=Math.min(start,endAt-duration);
      else if(assistant)start=Math.min(start,endAt);
    }
  };
  for(const index of workRegion)observe(index);
  observe(finalIndex);
  if(Number.isFinite(start)&&Number.isFinite(end)&&end>=start)return Math.max(0,end-start);
  return total>0?total:null;
}
function turnRunOutcome(state,older,runIds,isLastTurn) {
  const runs=Array.isArray(state.data?.runs)?state.data.runs:[];
  const byId=new Map(runs.map(run=>[run?.id,run]));
  let latest=null;
  for(const id of runIds){const run=byId.get(id);if(run)latest=run;}
  if(latest){
    if(latest.status==='active'||latest.status==='waiting_approval')return state.data?.controls?.user_stopped?'stopping':'running';
    if(['stopped','cancelled','interrupted'].includes(latest.status)||latest.reason==='stopped')return 'stopped';
    if(['failed','needs_review','orphaned'].includes(latest.status))return 'failed';
    if(latest.status==='completed')return 'completed';
  }
  if(!older&&isLastTurn&&state.data?.controls?.user_stopped)return 'stopped';
  return null;
}
function isAnswerRow(row) {
  if(row.call||row.result)return false;
  if(row.item?.message?.role!=='assistant')return false;
  const calls=row.item.message?.tool_calls;
  if(Array.isArray(calls)&&calls.length)return false;
  return !!itemAnswerText(row.item).trim();
}
function transcriptRunIds(rows,indexes) {
  const runIds=[];
  for(const index of indexes){
    const row=rows[index];
    if(!row)continue;
    for(const candidate of [row.item,row.source,row.result]){
      const id=candidate?.run_id;
      if(typeof id==='string'&&id&&!runIds.includes(id))runIds.push(id);
    }
  }
  return runIds;
}
function transcriptRowRenders(row,annotation,canExpand) {
  if(row.call||row.result)return true;
  const item=row.item,message=item?.message??{};
  if(message.role!=='assistant')return true;
  const value=typeof item.display_content==='string'?item.display_content:message.content??'';
  const reasoning=typeof message.reasoning_content==='string'&&!!message.reasoning_content.trim();
  const hasReasoning=!annotation?.omitReasoning&&!!(reasoning||(canExpand&&item.thinking_truncated===true));
  return !(!hasReasoning&&typeof value==='string'&&!value.trim()&&!(canExpand&&item.body_truncated===true));
}
function annotateTranscriptTurns(rows,{state,older,canExpand}) {
  const annotations=new Map();
  const lastUserIndex=rows.reduce((last,row,index)=>isDirectUserRow(row)?index:last,-1);
  const hasUserRow=lastUserIndex>=0;
  const segments=[];
  let open=null;
  const closeSegment=finalIndex=>{
    if(!open)return;
    segments.push({work:open.work,finalIndex});
    open=null;
  };
  rows.forEach((row,index)=>{
    if(row.item?.type==='runtime.notice'&&row.item.tone==='error'){closeSegment(-1);return;}
    if(isDirectUserRow(row)){closeSegment(-1);return;}
    if(isAnswerRow(row)){
      if(!open&&hasReasoningContent(row.item,canExpand))open={work:[]};
      if(open)closeSegment(index);
      return;
    }
    if(isTurnWorkRow(row)){
      if(!open)open={work:[]};
      open.work.push(index);
      return;
    }
    // A notice between process rows stays with that process, but a trailing
    // notice after an answer remains an ordinary transcript row.
    if(open)open.work.push(index);
  });
  closeSegment(-1);
  segments.forEach((segment,segmentIndex)=>{
    const {work,finalIndex}=segment;
    const hasFinal=finalIndex>=0;
    const finalRow=hasFinal?rows[finalIndex]:null;
    const finalItem=finalRow?.item??null;
    const hasWorkRow=work.some(index=>isTurnWorkRow(rows[index]));
    const splitReasoning=hasFinal&&hasReasoningContent(finalItem,canExpand);
    if(!hasWorkRow&&!splitReasoning)return;
    const allIndexes=hasFinal?[...work,finalIndex]:work;
    const runIds=transcriptRunIds(rows,allIndexes);
    const isLastSegment=segmentIndex===segments.length-1;
    // A trailing plain-answer turn has no work segment, so the final work
    // segment above it is not the latest turn and must not inherit active-run/
    // stop labels from a run that belongs to a later user boundary.
    const isLastTurn=!hasUserRow||allIndexes.some(index=>index>lastUserIndex);
    const activeRunId=state.data?.active_run_id??null;
    const matchesActiveRun=!!activeRunId&&(!runIds.length||runIds.includes(activeRunId));
    let status;
    if(!isLastSegment&&hasFinal)status='completed';
    else if(!older&&isLastSegment&&isLastTurn&&matchesActiveRun)status=state.data?.controls?.user_stopped?'stopping':'running';
    else status=turnRunOutcome(state,older,runIds,isLastTurn)??(hasFinal?'completed':'stopped');
    const renderedWorkSteps=work.filter(index=>transcriptRowRenders(rows[index],null,canExpand)).length+(splitReasoning?1:0);
    const collapsible=status==='completed'||renderedWorkSteps>TURN_LIVE_TAIL;
    // In a tail/history window that starts mid-turn there is no user boundary.
    // Keep short (<=3 step) live/failed work flat; longer live/failed segments
    // and completed work fold cleanly behind a collapsible summary.
    if(!collapsible&&!hasUserRow)return;
    const durationMs=turnWorkDuration(rows,work,finalIndex);
    const anchorIndex=work.find(index=>isTurnWorkRow(rows[index]))??finalIndex;
    const spec={key:'turn-work:'+transcriptRowKey(rows[anchorIndex]),
      finalRowKey:hasFinal?transcriptRowKey(finalRow):null,
      finalItem,splitReasoning,status,collapsible,durationMs};
    for(const index of work){
      // The final answer's reasoning is rendered inside this fold; the answer
      // row itself is annotated below as the visible final row.
      annotations.set(index,{group:spec,role:'work'});
    }
    if(hasFinal)annotations.set(finalIndex,{group:spec,role:'final',omitReasoning:splitReasoning});
  });
  return annotations;
}
export function activityStatus(data, life = 'active', pendingApproval = data?.pending_approval_id ?? data?.session?.pending_approval_id) {
  if (!data) return {state: 'unavailable', label: '—', warning: false, title: '选择会话后显示活动状态。'};
  const controls = data.controls ?? {};
  const flags = [
    controls.user_stopped && '用户停止',
    controls.budget_exhausted && '预算耗尽',
    controls.needs_review && '待确认结果',
  ].filter(Boolean);
  const title = [...flags, lifecycleText(life)].join(' · ');
  // A recycle-bin session stays "deleted" even if its last run was stopped;
  // otherwise the most prominent badge hides the restore path (WDA-013).
  if (life === 'deleted') return {state: 'deleted', label: '已删除', warning: true,
    title: title + ' · 会话在回收站，仅可查看历史；可在「会话工具 → 会话 → 归档与回收站」中恢复。'};
  if (life !== 'active') return {state: life === 'archived' ? life : 'unavailable', label: lifecycleText(life), warning: false, title};
  if (data.usage?.compaction?.manual_running) return {state:'compacting',label:'正在压缩上下文',warning:false,title};
  if (controls.user_stopped&&data.active_run_id) return {state: 'stopping', label: '正在停止', warning: true, title};
  if (data.pending_question_id ?? data.session?.pending_question_id) return {state: 'waiting-answer', label: '等待回答', warning: true, title: title + ' · 会话滚动区有结构化问题'};
  if (pendingApproval) return {state: 'waiting-approval', label: '等待审批', warning: true, title};
  if (data.active_run_id) return {state: 'running', label: '运行中', warning: false, title};
  if (controls.needs_review) return {state: 'needs-review', label: '工具结果未确认', warning: true, title};
  if (controls.budget_exhausted) return {state: 'paused', label: '运行已暂停', warning: true, title};
  if (controls.user_stopped) return {state: 'stopped', label: '已停止', warning: true, title};
  const last = data.runs?.at(-1);
  if (last?.status === 'failed') {
    const finished = zonedMillis(last.finished_at);
    // A failed run can leave its own inputs unconsumed. Only later durable
    // input is evidence of new queued work, not an implicit retry of that run.
    if (!data.inputs?.some(input=>!input.consumed_by&&zonedMillis(input.created_at)>finished))
      return {state: 'failed', label: '最近运行失败', warning: true, title};
  }
  if (data.window?.pending_inputs>0||data.inputs?.some(input=>!input.consumed_by)) return {state: 'queued', label: '等待处理', warning: false, title};
  // The durable record and the live owner can be observed on opposite sides
  // of a run boundary. An absent owner does not prove that the run failed.
  if (['running','waiting_approval','waiting_question'].includes(last?.status??data.session?.status))
    return {state: 'confirming', label: '正在确认运行状态', warning: false, title};
  return {state: 'idle', label: '空闲', warning: false, title};
}
function observedLife(state) {
  const revoked=state.sessionLifecycleRevocation;
  if(revoked&&current(state,revoked))return revoked.lifecycle??'unknown';
  const life=state.data?.metadata?.lifecycle;
  if(life==='deleted')return life;
  return (state.workspaceLifecycle?.lifecycle??(state.workbenchArchived?'archived':null))==='archived'?'archived':life;
}
const selectedActivity = state => activityStatus(state.data,observedLife(state),pendingApprovalId(state));
const statusStale = state => !!state.sessionStateStale || (!!state.data && observedLife(state)==='active' && !workspaceWritable(state));
function sessionHeader(state, activity=selectedActivity(state)) {
  const d=state.data, stale=statusStale(state);
  if(!d?.session||d.session.id!==state.session?.id)return {state:'loading',label:stale?'状态待同步':'加载中'};
  if(activity.state==='idle'){
    const durable=d.runs?.at(-1)?.status??d.session.status??'idle';
    return {state:durable,label:sessionStatusText(durable),stale};
  }
  return {state:activity.state,label:activity.label,stale};
}
const headerText = header => header.stale?header.label+'（待同步）':header.label;
// A visible, read-only run signal: ticks never poll Core or re-render the transcript.
export function createRunActivityView(state,{clock=globalThis.window,now=()=>Date.now()}={}) {
  const root=$('run-activity'),icon=$('run-activity-icon'),label=$('run-activity-label'),elapsed=$('run-activity-elapsed'),sync=$('run-activity-sync');
  const labels={running:'正在处理请求…',queued:'请求已排队，等待运行…',compacting:'正在压缩上下文…',
    'waiting-approval':'等待审批，确认后继续','waiting-answer':'等待你的回答，回答后继续',
    paused:'运行已暂停',stopped:'运行已停止',stopping:'正在停止，等待当前步骤结束…',
    'needs-review':'工具结果待确认，请先核对',failed:'运行失败，请查看错误提示',
    idle:'空闲',loading:'正在读取运行状态…',confirming:'正在确认运行状态…'};
  let timer=null,scope='',observedAt=null,summaryRunId=null,retry=null;
  function stopTimer(){if(timer!==null){clock.clearInterval(timer);timer=null;}}
  function clear(){stopTimer();scope='';observedAt=null;if(root)root.hidden=true;if(sync)sync.hidden=true;setText(label,'');if(elapsed){elapsed.hidden=true;setText(elapsed,'');}}
  function update(){
    if(!root||!icon||!label||!elapsed)return;
    const d=state.data,session=state.session,life=observedLife(state);
    const activity=d?selectedActivity(state).state:'loading';
    const mode=activity==='running'&&summaryRunId===d.active_run_id?'compacting':activity;
    if(!state.authenticated||!session||(state.workbench&&!state.workspaceId)||(life&&life!=='active')
      ||(d?.session?.id&&d.session.id!==session.id)||!Object.hasOwn(labels,mode)){clear();return;}
    const runId=d?.active_run_id,key=JSON.stringify([state.workspaceId,session.id,state.epoch,runId]);
    if(key!==scope){stopTimer();scope=key;observedAt=null;}
    const time=now();if(runId&&observedAt===null)observedAt=time;
    const stale=statusStale(state),running=(mode==='running'||mode==='compacting')&&!stale;
    // A stale read must not turn a previously running turn into the paused glyph.
    // Keep the last stable mode glyph and show the separate "状态待同步" marker.
    const kind=['running','compacting'].includes(mode)?'running':['stopped','failed'].includes(mode)?'stopped':'paused';
    root.hidden=mode==='failed'&&!!$('run-failure-notice')?.textContent;
    if(root.dataset.state!==mode)root.dataset.state=mode;
    if(root.dataset.stale!==String(stale))root.dataset.stale=String(stale);
    if(sync)sync.hidden=!stale;
    const retrying=running&&mode==='running'&&retry?.runId===d.active_run_id;
    const title=retrying?'正在重试':(stale&&d?'上次确认：':'')+labels[mode];
    renderActivitySignal(icon,label,title,running,retrying?retry.detail:'');
    if(icon.dataset.kind!==kind)icon.dataset.kind=kind;
    icon.hidden=['idle','loading','confirming'].includes(mode);
    elapsed.hidden=!running;
    if(running){
      const run=Array.isArray(d.runs)?d.runs.find(row=>row.id===runId&&(!row.session_id||row.session_id===session.id)):null;
      const raw=run?.created_at;
      const started=zonedMillis(raw);
      const durable=Number.isFinite(started)&&started<=time;
      const seconds=Math.max(0,Math.floor((time-(durable?started:observedAt))/1000));
      const hours=Math.floor(seconds/3600),minutes=Math.floor(seconds%3600/60);
      const duration=(hours?hours+' 小时 ':'')+(hours||minutes?minutes+' 分 ':'')+seconds%60+' 秒';
      setText(elapsed,'· '+(durable?'用时 ':'本页已观察 ')+duration);
      elapsed.title=durable?'自本轮运行创建起的墙钟时间，包含工具执行和等待；不是模型纯推理时长。'
        :'Core 未提供可用的本轮开始时间；仅从本页首次观察该运行起计时，不代表完整运行时长。';
    }else setText(elapsed,'');
    // Keep checking connection/selection while an active run is observed, even
    // when approval pauses the animation. Only the elapsed span changes per second.
    if(runId&&typeof clock?.setInterval==='function'&&timer===null)timer=clock.setInterval(update,1000);
    else if(!runId)stopTimer();
  }
  // A failed attempt's partial preview can still be on screen. Only live
  // output from another attempt of this step ends the retry indicator.
  function resumed(item){
    const frame=state.preview;
    if(!item?.stepId||!frame?.attempt_id||item.failedAttempts.has(frame.attempt_id)
      ||frame.session_id!==state.session?.id||frame.run_id!==item.runId||frame.step_id!==item.stepId)return false;
    const message=frame.preview?.message;
    return [message?.reasoning_content,message?.content].some(value=>typeof value==='string'&&value.trim());
  }
  function preview(){
    if(resumed(retry)){retry=null;update();}
  }
  function render(activeSummary=null,activeRetry=null){
    summaryRunId=activeSummary;
    retry=resumed(activeRetry)?null:activeRetry;
    update();
  }
  return {render,clear,preview};
}

const TITLE_SET='session.title.set';
const TITLE_INACCESSIBLE=/[\p{Cc}\u2028-\u202e\u2066-\u2069]/u;

export function createTitleControls(state,{rpc,refresh,render,onError,document}) {
  const icon=kind=>{
    const make=tag=>typeof document.createElementNS==='function'
      ? document.createElementNS('http://www.w3.org/2000/svg',tag)
      : document.createElement(tag);
    const svg=make('svg');svg.setAttribute('class','wf-icon');svg.setAttribute('viewBox','0 0 16 16');svg.setAttribute('aria-hidden','true');
    const paths=kind==='reload'
      ?['M13.2 8a5.2 5.2 0 1 1-1.7-3.9','M13.2 3v3.2H10']
      :['m3 13 1-3 7.6-7.6a1.4 1.4 0 0 1 2 2L6 12l-3 1Z','m10.6 3.4 2 2'];
    for(const d of paths){const path=make('path');path.setAttribute('d',d);svg.append(path);}
    return svg;
  };
  const action=(kind,label)=>{
    const button=el(document,'button','icon-button title-editor-action');
    button.type=kind==='reload'?'button':'submit';
    button.setAttribute('aria-label',label);button.title=label;button.append(icon(kind));
    return button;
  };
  const form=el(document,'form','title-editor'), row=el(document,'div','actions');
  const label=el(document,'label','sr-only','会话标题'),input=el(document,'input');
  input.id='manage-session-title';input.autocomplete='off';input.maxLength=1024;
  label.htmlFor=input.id;
  const save=action('edit','保存标题');
  const reload=action('reload','重读标题');
  const note=el(document,'p','hint'),status=el(document,'p','status');
  note.id='manage-title-note';status.id='manage-title-status';status.setAttribute('role','status');
  input.setAttribute('aria-describedby',note.id+' '+status.id);
  row.append(label,input,save,reload);form.append(row,note,status);
  let scope,base,draft,pending,needsRead;
  const scopeKey=()=>JSON.stringify([state.authenticated,state.workspaceId,state.epoch,state.connectionEpoch,state.capabilities.has(TITLE_SET)]);
  const selectedTitle=()=>state.data?.session?.id===state.session?.id&&state.data?.session?.title;
  const available=()=>state.authenticated&&state.capabilities.has(TITLE_SET);
  const readable=()=>available()&&!!state.session?.id&&!pending;
  const valid=()=>typeof draft==='string'&&draft.trim()!==''&&[...draft].length<=512&&!TITLE_INACCESSIBLE.test(draft);
  function inform(message,kind=''){status.textContent=message;status.className='status '+kind;}
  function sync(){
    const key=scopeKey(), title=selectedTitle();
    if(scope!==key){scope=key;base=undefined;draft=undefined;pending=undefined;needsRead=false;inform('');}
    if(draft===undefined&&!needsRead)base=typeof title==='string'?title:undefined;
    const shown=draft??base??'';
    if(input.value!==shown)input.value=shown;
    const blocked=!state.session?.id?'选择会话后可修改标题。'
      :typeof title!=='string'?'正在读取会话标题。'
      :!workspaceWritable(state)?'当前工作区不可写，不能修改标题。'
      :!activeSession(state)?'只有活跃会话可以修改标题。'
      :state.data?.configuration?.storage_poisoned?'存储需要恢复，不能修改标题。'
      :state.data?.management_pending?'会话管理操作正在进行。':'';
    const busy=state.busy.has('action');
    const changed=draft!==undefined&&base!==title;
    form.hidden=!available();
    input.disabled=!!blocked||busy||!!pending||needsRead;
    save.disabled=input.disabled||!valid()||draft.trim()===base||changed;
    reload.disabled=!readable();
    note.textContent=blocked||(needsRead?'请先重读标题核对结果'
      :changed?'标题已更新。按 Escape 放弃草稿，或重读当前标题后重新编辑。'
      :draft!==undefined&&!valid()?'请输入 1–512 个字符的单行标题。'
      :'');
  }
  function updateTitle(ctx,title,before){
    // A more recent projection has priority over this request's response.
    if(selectedTitle()!==before&&selectedTitle()!==title)return;
    state.session={...state.session,title};
    if(state.data?.session?.id===ctx.session_id){
      state.data={...state.data,session:{...state.data.session,title}};
    }
  }
  function inScope(ctx,key){return scopeKey()===key&&current(state,ctx);}
  async function submit(event){
    event.preventDefault();sync();if(save.disabled)return;
    const ctx=context(state),key=scope,before=base,title=draft.trim();
    const request={};pending=request;sync();inform('正在保存标题…');
    try{
      const result=await rpc.call(TITLE_SET,{session_id:ctx.session_id,operation_id:operationId(),expected_title:before,title});
      if(!inScope(ctx,key))return;
      if(result?.session_id!==ctx.session_id||typeof result.title!=='string'||result.replayed!==false)throw Error('没有收到有效的改名结果');
      if(activeSession(state))updateTitle(ctx,result.title,before);
      draft=undefined;needsRead=false;render();inform('已保存会话标题。','is-ok');refresh();
    }catch(error){
      if(inScope(ctx,key)){
        needsRead=true;
        inform('未能确认标题已保存：'+clipped(String(error.message??error),160),'is-error');
        if(error?.status===401)onError?.(error);
      }
    }finally{if(pending===request)pending=undefined;if(inScope(ctx,key))sync();}
  }
  async function read(){
    sync();if(reload.disabled)return;
    const ctx=context(state),key=scope,before=selectedTitle(),request={};pending=request;sync();inform('正在重读标题…');
    try{
      const result=await rpc.call('session.state',{session_id:ctx.session_id,...(state.capabilities.has('session.state.window')?{window:true}:{})});
      if(!inScope(ctx,key))return;
      if(result?.session?.id!==ctx.session_id||typeof result.session.title!=='string')throw Error('没有收到有效的会话标题');
      updateTitle(ctx,result.session.title,before);
      draft=undefined;needsRead=false;render();inform('已重读会话标题。','is-ok');refresh();
    }catch(error){
      if(inScope(ctx,key)){
        inform('无法重读标题：'+clipped(String(error.message??error),160),'is-error');
        if(error?.status===401)onError?.(error);
      }
    }finally{if(pending===request)pending=undefined;if(inScope(ctx,key))sync();}
  }
  form.addEventListener('submit',submit);
  input.addEventListener('input',()=>{draft=input.value===base?undefined:input.value;inform('');sync();});
  form.addEventListener('keydown',event=>{
    if(event.key!=='Escape')return;
    if(event.isComposing||event.keyCode===229){event.stopPropagation();return;}
    if(draft!==undefined&&!needsRead&&!pending){event.preventDefault();event.stopPropagation();draft=undefined;inform('已放弃标题修改。');sync();}
  });
  reload.addEventListener('click',read);
  function focus(){
    input.focus();
    input.select?.();
    input.scrollIntoView?.({block:'nearest'});
  }
  return {form,sync,focus};
}

export function createWorkspaceView(state,onSelect,imageViews=null,artifactViews=null,{loadOlder,loadNewer,loadEarliest,showLatest,retryHistory,forkSession,readTurn,titleRpc,refreshTitle,onTitleError,previewRpc,onPreviewUnauthorized,openFile=null,onTurnChanges,openTurnChange}={}) {
  let transcriptSignature='',sessionSignature='',activitySignature='',headerSignature='',sessionEpoch=-1,deletedNoticeEpoch=-1,sessionQuery='';
  let headerIcon,headerLabel,selectedListMeta;
  const runActivity=createRunActivityView(state);
  const activityScroller=()=>{const panel=$('activity-details');return panel?.dataset.tabActive==='true' ? $('inspector') : null;};
  const rowLimit=TRANSCRIPT_ROW_LIMIT,FOLD_BATCH=TURN_FOLD_BATCH,FOLD_WINDOW=TURN_FOLD_WINDOW,EDGE_THRESHOLD=HISTORY_EDGE_THRESHOLD;
  let rowsByKey=new Map(),dividersByKey=new Map(),turnGroupsByKey=new Map(),reasoningNodesByKey=new Map(),turnFoldOpen=new Map(),historyNavigation,historyEdges=null,historyGapNode=null,initialNotice;
  let turnRequest=null;
  let rulerTurns=[],rulerButtons=new Map(),rulerSignature='',activeRulerKey=null,pinnedRuler=null,lastArchiveKey=null;
  let windowRevision=0,windowUnitKeys=[],lastWindow={start:0,end:0,total:0},pendingJump=null,windowShiftDirection=null,foldOps=null;
  const scroller=$('conversation-scroll');
  const lazyPreview=createTranscriptPreview(state,scroller,{rpc:previewRpc,onUnauthorized:onPreviewUnauthorized});
  const changes=createTurnChanges(state,{rpc:previewRpc,onTurnChanges,openTurnChange});
  const previewBox=$('preview-box'),previewReply=$('preview-text'),previewMeta=$('preview-meta');
  const previewThought=$('live-reasoning'),previewThoughtSummary=$('preview-reasoning-summary'),thinking=$('preview-reasoning');
  const previewHomeParent=previewBox.parentNode??null,previewHomeBefore=$('interrupted-preview')??null;
  const MAX_FOLDED_OLDER_CHAIN=4;
  let liveReasoningPref=null,activePreviewRunKey='',expectedThoughtOpen=previewThought.open===true,dockedPreviewGroup=null;
  let olderChainActive=false,olderChainToken=0;
  const previewRunKey=frame=>frame?JSON.stringify([frame.session_id??'',frame.run_id??'']):'';
  const isReasoningOnlyFrame=frame=>{
    const m=frame?.preview?.message;
    const content=typeof m?.content==='string'?m.content:'';
    const thought=typeof m?.reasoning_content==='string'?m.reasoning_content:'';
    return !!thought.trim()&&!content.trim();
  };
  const lastChild=node=>node?.lastElementChild??(node?.children?.length?node.children[node.children.length-1]:null);
  function preservePreviewState(fn){
    const prevParent=previewBox.parentNode??null;
    const activeEl=document.activeElement;
    const keepFocus=!!(activeEl&&previewBox.contains?.(activeEl));
    const wasOpen=previewThought.open===true&&!previewThought.hidden;
    const oldTop=thinking.scrollTop??0;
    const wasAtBottom=wasOpen&&((thinking.scrollHeight??0)-oldTop-(thinking.clientHeight??0)<=8);
    fn();
    if((previewBox.parentNode??null)!==prevParent){
      if(wasOpen){
        thinking.scrollTop=wasAtBottom?(thinking.scrollHeight??oldTop):oldTop;
        liveThinkingTop=thinking.scrollTop;
      }
      syncReasoningSummary(previewThought,previewThoughtSummary);
      if(keepFocus&&!previewBox.hidden&&document.activeElement!==activeEl){
        restoringFocus=true;
        try{activeEl.focus?.({preventScroll:true});}finally{restoringFocus=false;}
      }
    }
  }
  function attachPreviewHome(){
    if(previewHomeParent&&previewBox.parentNode!==previewHomeParent){
      if(typeof previewHomeParent.insertBefore==='function'){
        const ref=previewHomeBefore&&previewHomeBefore.parentNode===previewHomeParent?previewHomeBefore:null;
        previewHomeParent.insertBefore(previewBox,ref);
      }
    }
  }
  function restorePreviewHome(){
    const prev=dockedPreviewGroup;
    dockedPreviewGroup=null;
    if(!prev&&(!previewHomeParent||previewBox.parentNode===previewHomeParent))return;
    preservePreviewState(()=>{
      if(prev&&prev.source){
        if(prev.details.open)prev.render?.();
        else if(prev.source.liveTail)prev.renderTail?.();
        else{
          const tailKids=[...(prev.tail?.children??[])];
          const bodyKids=[...(prev.body?.children??[])];
          if(tailKids.includes(previewBox))patchChildren(prev.tail,tailKids.filter(c=>c!==previewBox));
          if(bodyKids.includes(previewBox))patchChildren(prev.body,bodyKids.filter(c=>c!==previewBox));
        }
      }
      attachPreviewHome();
    });
  }
  function findLivePreviewDockTarget(){
    if(!isReasoningOnlyFrame(state.preview)||previewBox.hidden||!atDataTail())return null;
    const transcript=$('transcript-list');
    const last=lastChild(transcript);
    const turnKey=last?.dataset?.turnKey;
    if(!turnKey)return null;
    const cached=turnGroupsByKey.get(turnKey);
    if(!cached||cached.node!==last)return null;
    const status=cached.source?.spec?.status;
    if(status!=='running'&&status!=='stopping')return null;
    if(cached.details.open){
      const total=cached.source?.entries?.length??0;
      if(cached.foldEnd!==undefined&&cached.foldEnd<total)return null;
    }else if(!cached.source?.liveTail){
      return null;
    }
    return cached;
  }
  function syncPreviewDock(){
    const target=findLivePreviewDockTarget();
    if(target===dockedPreviewGroup){
      if(!target){
        if(previewHomeParent&&previewBox.parentNode!==previewHomeParent)restorePreviewHome();
        return;
      }
      const host=target.details.open?target.body:target.tail;
      if(lastChild(host)===previewBox)return;
    }
    preservePreviewState(()=>{
      const prev=dockedPreviewGroup;
      dockedPreviewGroup=target;
      if(prev&&prev!==target&&prev.source){
        if(prev.details.open)prev.render?.();
        else if(prev.source.liveTail)prev.renderTail?.();
      }
      if(target){
        if(target.details.open)target.render?.();
        else if(target.source?.liveTail)target.renderTail?.();
      }else{
        attachPreviewHome();
      }
    });
  }
  followReasoningOnOpen(previewThought,thinking,previewThoughtSummary);
  previewThought.addEventListener('toggle',()=>{
    const openNow=previewThought.open===true;
    if(openNow&&!previewThought.hidden)liveThinkingTop=thinking.scrollTop;
    if(openNow===expectedThoughtOpen)return;
    expectedThoughtOpen=openNow;
    if(activePreviewRunKey&&!previewThought.hidden)liveReasoningPref={runKey:activePreviewRunKey,open:openNow};
  });
  function renderLivePreview(frame){
    const focusInPreview=previewThought.contains(document.activeElement);
    const thinkingTop=thinking.scrollTop;
    const nextRunKey=previewRunKey(frame);
    // Native <details> dispatches `toggle` asynchronously. Flush any synchronous
    // user flip on the current run before a rapid next-step frame overwrites it.
    if(activePreviewRunKey&&nextRunKey===activePreviewRunKey&&!previewThought.hidden&&(previewThought.open===true)!==expectedThoughtOpen){
      expectedThoughtOpen=previewThought.open===true;
      liveReasoningPref={runKey:activePreviewRunKey,open:expectedThoughtOpen};
    }
    if(nextRunKey){
      activePreviewRunKey=nextRunKey;
      if(liveReasoningPref&&liveReasoningPref.runKey!==nextRunKey)liveReasoningPref=null;
    }else if(!state.data?.active_run_id){
      activePreviewRunKey='';
      liveReasoningPref=null;
    }
    const preferOpen=!!(nextRunKey&&liveReasoningPref?.runKey===nextRunKey&&liveReasoningPref.open);
    renderPreview(previewBox,previewReply,previewThought,thinking,previewMeta,frame,{summaryNode:previewThoughtSummary,preferOpen});
    expectedThoughtOpen=previewThought.open===true;
    syncPreviewDock();
    if(thinkingTop!==thinking.scrollTop)liveThinkingTop=thinking.scrollTop;
    if(focusInPreview&&previewThought.hidden)focusConversation();
  }
  // Show the partial assistant text a stop interrupted. It is local residue
  // only, so it is clearly marked as unsaved instead of pretending to be a
  // durable transcript row (WDC-001).
  function renderInterruptedPreviews(){
    const box=$('interrupted-preview');
    if(!box)return;
    if(!state.session){box.hidden=true;return;}
    const rows=(state.interruptedPreviews??[]).filter(row=>row.session_id===state.session.id);
    const latest=rows.at(-1);
    box.hidden=!latest;
    if(!latest)return;
    const meta=$('interrupted-preview-meta'),text=$('interrupted-preview-text');
    const label='已中断 · 部分内容未保存（'+(rows.length>1?rows.length+' 段，显示最近一段':'停止前模型已输出')+'）';
    if(meta&&meta.textContent!==label)meta.textContent=label;
    const value=latest.content.trim()?latest.content:latest.reasoning;
    if(text&&text.textContent!==value)text.textContent=clipped(value);
  }
  const titles=titleRpc&&createTitleControls(state,{document,rpc:titleRpc,refresh:refreshTitle,render,onError:onTitleError});
  if(titles){
    const panel=$('management-panel'),heading=panel.querySelector('summary');
    if(heading)heading.after(titles.form);else panel.append(titles.form);
  }
  const bottom=()=>Math.max(0,(scroller.scrollHeight??0)-(scroller.clientHeight??0));
  const atBottom=()=>bottom()-scroller.scrollTop<=1; // scrollTop can be fractional
  let following=true,reader,lastTop,lastBottom,liveThinkingTop,restoringFocus=false;
  function rememberScroll(){lastTop=scroller.scrollTop;lastBottom=bottom();}
  function focusConversation(){scroller.setAttribute('tabindex','-1');scroller.focus?.({preventScroll:true});}
  function hold(box){following=false;reader=box??null;}
  function follow(){following=true;reader=null;pinnedRuler=null;}
  const atDataTail=()=>lastWindow.end>=lastWindow.total;
  function observeOuterScroll(){
    const top=scroller.scrollTop,end=bottom();
    if(top!==lastTop&&lastTop!==undefined){
      // A viewport resize or content shrink can clamp the old offset. A
      // movement made by reconciliation is recorded before scroll dispatch.
      if(top<lastTop&&!(end<lastBottom&&atBottom()))hold();
      else if(top>lastTop&&end>=lastBottom&&atBottom()&&atDataTail())follow();
    }
    rememberScroll();
  }
  const disclosureOf=node=>{
    for(let parent=node?.parentElement;parent;parent=parent.parentElement)
      if(parent.tagName==='DETAILS')return parent;
    return null;
  };
  const nestedViewport=target=>{
    let box=target;
    while(box&&box.tagName!=='PRE')box=box.parentElement;
    if(!box||box.hidden)return null;
    return disclosureOf(box)?.open?box:null;
  };
  function holdCard(event){
    if(event.button>0)return;
    const target=event.target;
    if($('transcript-list').contains(target)||previewThought.contains(target))hold(nestedViewport(target));
  }
  // Capture before native disclosure toggles/focus can change scroll geometry.
  scroller.addEventListener('pointerdown',holdCard,{capture:true,passive:true});
  scroller.addEventListener('click',event=>{observeOuterScroll();holdCard(event);syncHistoryControls();rememberScroll();},{capture:true});
  scroller.addEventListener('focusin',event=>{if(!restoringFocus)holdCard(event);});
  let scrollSyncRaf=0;
  function cancelPendingScrollSync(){
    if(scrollSyncRaf&&typeof globalThis.cancelAnimationFrame==='function'){
      globalThis.cancelAnimationFrame(scrollSyncRaf);
      scrollSyncRaf=0;
    }
  }
  function scheduleScrollSync(){
    if(typeof globalThis.requestAnimationFrame!=='function'){
      syncHistoryControls();syncTurnRulerActive();rememberScroll();
      return;
    }
    if(!scrollSyncRaf)scrollSyncRaf=globalThis.requestAnimationFrame(()=>{
      scrollSyncRaf=0;
      observeOuterScroll();syncHistoryControls();syncTurnRulerActive();
    });
  }

  scroller.addEventListener('wheel',event=>{
    if(event.ctrlKey||!(event.deltaY||event.deltaX))return;
    const box=nestedViewport(event.target);
    if(box&&(box.scrollHeight>box.clientHeight||box.scrollWidth>box.clientWidth)){
      hold(box);
    }else if(event.deltaY<0){
      hold();
      maybeScrollLoad('up');
      maybeSlideFoldWindows('up');
    }else if(event.deltaY>0){
      if(atBottom()&&atDataTail())follow();
      else{maybeScrollLoad('down');maybeSlideFoldWindows('down');}
    }else return;
    scheduleScrollSync();
  },{passive:true});
  scroller.addEventListener('scroll',event=>{
    if(event.target===scroller){
      const before=lastTop;
      observeOuterScroll();
      const direction=before===undefined||lastTop===before?null:(scroller.scrollTop<before?'up':scroller.scrollTop>before?'down':null);
      maybeScrollLoad(direction);
      // Jumps and anchor corrections also dispatch scroll after we remember
      // their offset. They must not page an expanded fold back off its edge.
      if(direction)maybeSlideFoldWindows(direction);
    }else if(nestedViewport(event.target)===event.target){
      // Rendering a streaming thought may drive its inner scroll itself.
      const box=event.target;
      if(box!==thinking||box.scrollTop!==liveThinkingTop)hold(box);
      if(box===thinking)liveThinkingTop=box.scrollTop;
    }
    scheduleScrollSync();
  },{capture:true,passive:true});
  scroller.addEventListener('keydown',event=>{
    if(event.ctrlKey||event.altKey||event.metaKey)return;
    if(event.target===scroller&&event.key==='End'&&atBottom()&&atDataTail()){follow();syncHistoryControls();rememberScroll();}
    else if(['Enter',' ','Home','End','ArrowUp','ArrowDown','PageUp','PageDown'].includes(event.key)){
      holdCard(event);
      if(['Home','ArrowUp','PageUp'].includes(event.key)){
        maybeScrollLoad('up');maybeSlideFoldWindows('up');
      }else if(['End','ArrowDown','PageDown'].includes(event.key)){
        maybeScrollLoad('down');maybeSlideFoldWindows('down');
      }
    }
  });
  let previewRaf=0;
  function cancelPendingPreviewFrame(){
    if(previewRaf&&typeof globalThis.cancelAnimationFrame==='function'){
      globalThis.cancelAnimationFrame(previewRaf);
      previewRaf=0;
    }
  }
  function clearTranscript(){turnRequest?.abort();turnRequest=null;changes.clear();displayedMessages=null;cancelPendingPreviewFrame();cancelPendingScrollSync();restorePreviewHome();olderChainActive=false;olderChainToken++;liveReasoningPref=null;activePreviewRunKey='';expectedThoughtOpen=false;runActivity.clear();lazyPreview.release();rowsByKey.clear();dividersByKey.clear();turnGroupsByKey.clear();reasoningNodesByKey.clear();turnFoldOpen.clear();rulerTurns=[];rulerButtons.clear();rulerSignature='';activeRulerKey=null;pinnedRuler=null;lastArchiveKey=null;const ruler=$('turn-ruler');if(ruler){ruler.hidden=true;ruler.replaceChildren();}windowRevision=0;windowUnitKeys=[];lastWindow={start:0,end:0,total:0};pendingJump=null;windowShiftDirection=null;foldOps=null;transcriptSignature='';follow();lastTop=lastBottom=liveThinkingTop=undefined;renderLivePreview(null);}
  // The message map owns the reading position. Eviction releases both;
  // never keep detached nodes, image handles or callbacks from an old epoch.
  const positions=new WeakMap();
  let displayedMessages=null;
  function switchTranscriptView(){
    if(displayedMessages&&rowsByKey.size){
      observeOuterScroll();
      positions.set(displayedMessages,{
        folds:new Map(turnFoldOpen),
        position:following?null:{keys:windowUnitKeys,top:scroller.scrollTop},
      });
    }
    clearTranscript();
    displayedMessages=state.messages;
    const saved=positions.get(displayedMessages);
    if(!saved)return;
    positions.delete(displayedMessages);
    turnFoldOpen=saved.folds;
    if(saved.position){hold();pendingJump=saved.position;}
  }
  function turnPromptSnippet(item){
    const raw=typeof item?.display_content==='string'?item.display_content:typeof item?.message?.content==='string'?item.message.content:'';
    const compact=raw.replace(/\s+/g,' ').trim();
    if(!compact)return '';
    return compact.length>28?compact.slice(0,28)+'…':compact;
  }
  function turnTargetNode(key){
    return dividersByKey.get('div:'+key)??rowsByKey.get(key)?.node??null;
  }
  function paintTurnRulerActive(){
    renderRulerWindow();
    for(const [key,btn] of rulerButtons){
      const active=key===activeRulerKey;
      const nextClass='turn-ruler-item'+(active?' is-active':'');
      if(btn.className!==nextClass)btn.className=nextClass;
      if(active)btn.setAttribute('aria-current','location');
      else btn.removeAttribute?.('aria-current');
    }
  }
  function syncTurnRulerActive(redraw=false){
    if(!rulerTurns.length){activeRulerKey=null;pinnedRuler=null;return;}
    let nextKey=null;
    const pane=scroller.getBoundingClientRect?.();
    const currentTop=scroller.scrollTop??0;
    if(pinnedRuler&&rulerButtons.has(pinnedRuler.key)&&Math.abs(currentTop-pinnedRuler.scrollTop)<=1){
      nextKey=pinnedRuler.key;
    }else{
      pinnedRuler=null;
      if((following||(atBottom()&&bottom()>0))&&atDataTail()){
        nextKey=rulerTurns.at(-1).key;
      }else if(pane&&(pane.height>0||pane.bottom>pane.top)){
        const cutoff=pane.top+Math.min(120,Math.max(48,(pane.bottom-pane.top)*0.3));
        let firstVisible=null;
        for(const [divider,node] of dividersByKey){
          const key=divider.slice(4);
          const rect=node?.getBoundingClientRect?.();
          if(!rect||typeof rect.top!=='number')continue;
          if(firstVisible===null&&rect.bottom>pane.top&&rect.top<pane.bottom)firstVisible=key;
          if(rect.top<=cutoff)nextKey=key;
        }
        if(nextKey===null)nextKey=firstVisible??(atBottom()&&atDataTail()?rulerTurns.at(-1).key:null);
      }else{
        nextKey=activeRulerKey&&rulerButtons.has(activeRulerKey)?activeRulerKey:rulerTurns.at(-1).key;
      }
    }
    if(redraw||nextKey!==activeRulerKey){
      activeRulerKey=nextKey;
      paintTurnRulerActive();
    }
  }
  function scrollToTurnKey(key){
    const target=turnTargetNode(key);
    if(!target)return false;
    const pane=scroller.getBoundingClientRect?.();
    const rect=target.getBoundingClientRect?.();
    if(pane&&rect&&typeof rect.top==='number'&&typeof pane.top==='number'){
      scroller.scrollTop=Math.max(0,(scroller.scrollTop??0)+(rect.top-pane.top)-12);
    }else if(typeof target.scrollIntoView==='function'){
      target.scrollIntoView({block:'start'});
    }
    pinnedRuler={key,scrollTop:scroller.scrollTop??0};
    activeRulerKey=key;
    return true;
  }
  function jumpToTurn(key){
    if(!key)return;
    pendingJump=null;
    following=false;reader=null;
    const target=turnTargetNode(key);
    if(target&&(scroller.contains?.(target)||$('transcript-list')?.contains?.(target))){
      scrollToTurnKey(key);
      paintTurnRulerActive();
      syncHistoryControls();
      rememberScroll();
      return;
    }
    pendingJump={turnKey:key};
    windowRevision++;
    renderConversation();
  }
  function bindTurnMarker(btn,tip,heading,turn){
    let timer,preview,shown=false;
    const cancel=()=>{clearTimeout(timer);preview?.abort();};
    async function peek(){
      if(shown||btn.disabled||rulerButtons.get(turn.key)!==btn)return;
      const own=new AbortController();
      preview=own;
      const item=await readTurn(turn.marker,{preview:true,signal:own.signal});
      if(!item||own.signal.aborted||rulerButtons.get(turn.key)!==btn)return;
      shown=true;
      const text=turnPromptSnippet(item);
      if(text){
        tip.append(el(document,'span','turn-ruler-tip-text',text));
        btn.setAttribute('aria-label',`跳转到${heading} · ${text}`);
      }
    }
    btn.onpointerenter=event=>{
      if(event.pointerType!=='touch'&&!shown){cancel();timer=setTimeout(peek,160);}
    };
    btn.onfocus=()=>{cancel();timer=setTimeout(peek,160);};
    btn.onpointerleave=btn.onblur=cancel;
    btn.onclick=async()=>{
      cancel();
      turnRequest?.abort();
      const own=new AbortController();
      turnRequest=own;
      btn.setAttribute('aria-busy','true');
      try{
        const item=await readTurn(turn.marker,{signal:own.signal});
        if(item&&!own.signal.aborted)jumpToTurn(turn.key);
      }finally{
        if(turnRequest===own)turnRequest=null;
        btn.removeAttribute?.('aria-busy');
      }
    };
  }
  function renderTurnRuler(allEntries){
    const ruler=$('turn-ruler');
    if(!ruler)return;
    if(!state.session){
      rulerTurns=[];rulerButtons.clear();rulerSignature='';activeRulerKey=null;pinnedRuler=null;
      ruler.hidden=true;ruler.replaceChildren();
      return;
    }
    const allTurns=[],allowFallbackNumber=!olderAvailable();
    for(const entry of allEntries){
      if(!entry.turnMeta?.userTurn)continue;
      const number=Number.isSafeInteger(entry.turnMeta.turnIndex)&&entry.turnMeta.turnIndex>0
        ?entry.turnMeta.turnIndex:(allowFallbackNumber?allTurns.length+1:null);
      allTurns.push({key:entry.key,number,snippet:turnPromptSnippet(entry.row?.item)});
    }
    rulerTurns=allTurns;
    if(readTurn&&windowedHistory()&&state.timeline.recentTurns.length){
      const indexed=new Map();
      for(const marker of [...state.timeline.turnNeighbors.values(),...state.timeline.recentTurns]){
        const key=transcriptRowKey({item:marker});
        indexed.set(marker.turn_index,{key,number:marker.turn_index,marker});
      }
      for(const turn of allTurns)if(turn.number!==null)indexed.set(turn.number,turn);
      rulerTurns=[...indexed.values()].sort((a,b)=>a.number-b.number);
    }
    if(rulerTurns.length<2){
      rulerButtons.clear();rulerSignature='';activeRulerKey=null;pinnedRuler=null;
      ruler.hidden=true;ruler.replaceChildren();
      return;
    }
    ruler.hidden=false;
    syncTurnRulerActive(true);
  }
  function renderRulerWindow(){
    const ruler=$('turn-ruler');
    if(!ruler||ruler.hidden)return;
    // A long run can fill the viewport without a single turn divider.
    // Keep the current range while the active highlight is temporarily absent.
    const middle=Math.floor(TURN_RULER_LIMIT/2);
    const anchor=activeRulerKey??ruler.children[middle]?.dataset.turnKey;
    const focus=rulerTurns.findIndex(turn=>turn.key===anchor);
    const center=focus<0?rulerTurns.length-1:focus;
    // Keep the selection in the middle until a real end of the session
    // comes into view. Never join disjoint archive and live ranges.
    const consecutive=(a,b)=>a.number===null||b.number===null||b.number===a.number+1;
    let lo=center,hi=center+1;
    while(lo>0&&center-lo<TURN_RULER_LIMIT-1&&consecutive(rulerTurns[lo-1],rulerTurns[lo]))lo--;
    while(hi<rulerTurns.length&&hi-center<TURN_RULER_LIMIT&&consecutive(rulerTurns[hi-1],rulerTurns[hi]))hi++;
    const start=Math.max(lo,Math.min(center-middle,hi-TURN_RULER_LIMIT));
    const visible=rulerTurns.slice(start,Math.min(hi,start+TURN_RULER_LIMIT));
    ruler.dataset.hasEarlier=String(visible[0].number>1||start>0||olderAvailable());
    ruler.dataset.fadeTop=String(visible.length>=4&&(start>0||hi===rulerTurns.length));
    ruler.dataset.fadeBottom=String(visible.length>=4&&start+visible.length<rulerTurns.length);
    const sig=JSON.stringify(visible.map(t=>[t.key,t.number,t.snippet]));
    if(sig!==rulerSignature){
      rulerSignature=sig;
      const nextButtons=new Map(),nodes=[];
      const previous=[...rulerButtons.keys()];
      for(const turn of visible){
        const retained=rulerButtons.get(turn.key);
        if(retained&&retained.dataset.turnNumber===(turn.number===null?'':String(turn.number))&&retained.dataset.snippet===turn.snippet){
          nextButtons.set(turn.key,retained);
          nodes.push(retained);
          continue;
        }
        const btn=el(document,'button','turn-ruler-item');
        btn.type='button';
        btn.dataset.turnKey=turn.key;
        if(!turn.marker)btn.dataset.snippet=turn.snippet;
        btn.dataset.turnNumber=turn.number===null?'':String(turn.number);
        const heading=turn.number===null?'对话轮次':`第 ${turn.number} 轮`;
        const fullTitle=turn.snippet?`${heading} · ${turn.snippet}`:heading;
        btn.setAttribute('aria-label',`跳转到${fullTitle}`);
        const tick=el(document,'span','turn-ruler-tick');
        tick.setAttribute('aria-hidden','true');
        const tip=el(document,'span','turn-ruler-tip');
        tip.setAttribute('aria-hidden','true');
        tip.append(el(document,'strong','turn-ruler-tip-num',heading));
        if(turn.snippet)tip.append(el(document,'span','turn-ruler-tip-text',turn.snippet));
        btn.append(tick,tip);
        if(turn.marker)bindTurnMarker(btn,tip,heading,turn);
        else btn.onclick=()=>{turnRequest?.abort();jumpToTurn(turn.key);};
        nextButtons.set(turn.key,btn);
        nodes.push(btn);
      }
      const focused=ruler.contains(document.activeElement)?document.activeElement:null;
      rulerButtons=nextButtons;
      patchChildren(ruler,nodes);
      if(focused&&!ruler.contains(focused))nextButtons.get(focused.dataset.turnKey)?.focus({preventScroll:true});
      const shared=visible.findIndex(turn=>previous.includes(turn.key));
      if(shared<0||!ruler.animate||globalThis.matchMedia?.('(prefers-reduced-motion: reduce)').matches)return;
      const shift=previous.indexOf(visible[shared].key)-shared;
      if(!shift||nodes.length<2)return;
      const offset=shift*(nodes[1].offsetTop-nodes[0].offsetTop);
      for(const node of nodes){
        const entering=!previous.includes(node.dataset.turnKey);
        node.animate([{transform:'translateY('+offset+'px)',opacity:entering?0:1},{transform:'translateY(0)',opacity:1}],
          {duration:185,easing:'cubic-bezier(.2,.7,.3,1)'});
      }
    }
  }
  // The host verifies the selection before selectSession starts the first
  // transcript read. Keep one animation across both phases and normal renders.
  let opening=null;
  function syncSessionLoading(){
    const node=$('session-loading');
    if(!node)return;
    const {messageReady,initialError}=state.timeline;
    const loading=opening?.epoch===state.epoch||!!state.session&&!messageReady&&!initialError;
    if(loading&&!node.children.length){
      const icon=el(document,'span'),label=el(document,'span');
      icon.setAttribute('aria-hidden','true');
      renderActivitySignal(icon,label,'正在加载会话…',true);
      node.append(icon,label);
    }
    node.dataset.warm=String(opening?.epoch===state.epoch&&opening.warm);
    node.hidden=!loading;
  }
  function beginSessionOpen(id,workspaceId=state.workspaceId){
    const warm=workspaceId===state.workspaceId&&state.recentTranscripts.has(id);
    const ticket={epoch:state.epoch,warm};
    opening=ticket;
    syncSessionLoading();
    return ()=>{
      if(opening!==ticket)return;
      opening=null;
      syncSessionLoading();
    };
  }
  function initialHistory(scroller,transcript,session){
    syncSessionLoading();
    const welcome=$('transcript-empty');
    welcome.hidden=!!session||rowsByKey.size>0;
    if(!initialNotice&&retryHistory){
      const box=el(document,'div','empty conversation-empty');
      const notice=el(document,'strong');notice.setAttribute('role','status');
      const retry=el(document,'button','','重试加载历史');retry.type='button';
      retry.onclick=()=>{if(state.timeline.initialError)void retryHistory();};
      box.append(notice,retry);scroller.insertBefore(box,welcome);
      initialNotice={box,notice,retry};
    }
    const {messageReady,initialError}=state.timeline;
    transcript.setAttribute('aria-busy',String(!!session&&!messageReady&&!initialError));
    if(!initialNotice)return;
    const {box,notice,retry}=initialNotice;
    // Run notices can arrive independently, even if the transcript request failed.
    const text=!session?'':initialError?'无法加载会话历史，请重试。':messageReady&&!rowsByKey.size?'暂无消息':'';
    if(notice.textContent!==text)notice.textContent=text;
    // Keep keyboard focus on the retry control while it is busy; move it
    // to the conversation once a successful request removes that control.
    const retryVisible=!!session&&(initialError||!!state.timeline.initialRequest&&document.activeElement===retry);
    if(!retryVisible&&document.activeElement===retry){scroller.setAttribute('tabindex','-1');scroller.focus?.({preventScroll:true});}
    retry.hidden=!retryVisible;
    retry.setAttribute('aria-disabled',String(!initialError));
    box.hidden=!text&&!retryVisible;
  }
  function navIcon(kind){
    const ns='http://www.w3.org/2000/svg';
    const svg=typeof document.createElementNS==='function'?document.createElementNS(ns,'svg'):document.createElement('svg');
    for(const [k,v] of Object.entries({class:'history-nav-icon',viewBox:'0 0 16 16',width:16,height:16,fill:'none',stroke:'currentColor','stroke-width':1.8,'stroke-linecap':'round','stroke-linejoin':'round','aria-hidden':'true'}))svg.setAttribute(k,String(v));
    const paths=kind==='earliest'
      ?['M8 13.2V4.2','M4.4 7.8 8 4.2l3.6 3.6','M3.5 2.5h9']
      :['M8 2.8v9','M4.4 8.2 8 11.8l3.6-3.6','M3.5 13.5h9'];
    for(const d of paths){
      const p=typeof document.createElementNS==='function'?document.createElementNS(ns,'path'):document.createElement('path');
      p.setAttribute('d',d);svg.append(p);
    }
    return svg;
  }
  const windowedHistory=()=>state.capabilities.has(TRANSCRIPT_WINDOW);
  function olderAvailable(){
    if(!windowedHistory())return false;
    const archive=state.timeline.archive;
    return archive?archive.before!==null:state.timeline.liveBefore!==null;
  }
  function gapAvailable(){return !!(windowedHistory()&&state.timeline.archive&&state.timeline.archive.after!==null);}
  function ensureHistoryEdges(){
    if(historyEdges)return historyEdges;
    const top=el(document,'div','history-edge history-edge-top');
    top.setAttribute('role','status');top.hidden=true;
    const pill=el(document,'div','history-edge-pill');
    const icon=el(document,'span','history-edge-icon');
    icon.setAttribute('aria-hidden','true');
    const label=el(document,'span','history-edge-label');
    const retry=el(document,'button','history-edge-retry','加载更早');retry.type='button';retry.hidden=true;
    retry.onclick=()=>{
      const dir=state.timeline.errorDirection;
      if(dir==='earliest'&&loadEarliest){jumpToEarliest();return;}
      if(loadOlder){following=false;reader=null;void triggerOlderLoad();}
    };
    pill.append(icon,label,retry);
    top.append(pill);
    const transcript=$('transcript-list');
    if(typeof scroller.insertBefore==='function')scroller.insertBefore(top,transcript);
    else if(typeof scroller.append==='function')scroller.append(top);
    historyEdges={top,pill,icon,label,retry};
    return historyEdges;
  }
  function syncHistoryEdges(){
    if(!scroller.parentNode)return;
    const edges=ensureHistoryEdges(),timeline=state.timeline,dir=timeline.requestDirection;
    const errorOlder=!!timeline.error&&(timeline.errorDirection==='older'||timeline.errorDirection==='earliest');
    const loading=dir==='older'||dir==='earliest';
    const hasOlder=olderAvailable();
    const show=!!state.session&&windowedHistory()&&(hasOlder||loading||errorOlder);
    edges.top.hidden=!show;
    if(!show)return;
    const level=errorOlder?'error':loading?'loading':'idle';
    edges.top.dataset.level=level;
    const label=errorOlder?timeline.error
      :dir==='earliest'?'正在回到最早…'
      :loading?'正在加载更早的历史…':'向上滚动加载更早历史';
    if(edges.label.textContent!==label)edges.label.textContent=label;
    const showAction=errorOlder||(level==='idle'&&!!loadOlder);
    if(!showAction&&document.activeElement===edges.retry)focusConversation();
    edges.retry.hidden=!showAction;
    const actionText=errorOlder?'重试':'加载更早';
    if(edges.retry.textContent!==actionText)edges.retry.textContent=actionText;
  }
  async function triggerOlderLoad(){
    if(!loadOlder||olderChainActive||state.timeline.request||!olderAvailable())return;
    const scopeEpoch=state.epoch,scopeSession=state.session?.id,chainToken=++olderChainToken;
    const transcript=$('transcript-list');
    const measureListHeight=()=>transcript?.getBoundingClientRect?.()?.height??0;
    olderChainActive=true;
    try{
      for(let page=0;page<=MAX_FOLDED_OLDER_CHAIN;page++){
        if(olderChainToken!==chainToken||state.epoch!==scopeEpoch||state.session?.id!==scopeSession||!olderAvailable()||state.timeline.request)break;
        const paneHeight=scroller.getBoundingClientRect?.()?.height??0;
        const beforeListH=measureListHeight();
        const realLayout=paneHeight>0&&beforeListH>0;
        await loadOlder();
        if(olderChainToken!==chainToken||state.epoch!==scopeEpoch||state.session?.id!==scopeSession||state.timeline.error||following||!olderAvailable())break;
        if(!realLayout)break;
        if(measureListHeight()>beforeListH+4)break;
      }
    }finally{
      if(olderChainToken===chainToken){
        olderChainActive=false;
        if(state.epoch===scopeEpoch&&state.session?.id===scopeSession)syncHistoryControls();
      }
    }
  }
  function ensureGapNode(){
    if(historyGapNode)return historyGapNode;
    const node=el(document,'div','history-gap');
    node.setAttribute('role','status');
    const label=el(document,'span','history-gap-label');
    const action=el(document,'button','history-gap-action','加载较新消息');action.type='button';
    action.onclick=()=>{if(loadNewer&&state.timeline.archive?.after!==null)void loadNewer();};
    node.append(label,action);
    historyGapNode=node;
    return node;
  }
  function syncGapNode(){
    const node=ensureGapNode(),timeline=state.timeline;
    const loading=timeline.requestDirection==='newer';
    const error=!!timeline.error&&timeline.errorDirection==='newer';
    node.dataset.state=loading?'loading':error?'error':'idle';
    const label=loading?'正在加载较新的消息…':error?timeline.error:'继续向下查看较新消息';
    if(node.children[0].textContent!==label)node.children[0].textContent=label;
    const action=node.children[1];
    const actionLabel=loading?'加载中…':error?'重试':'加载较新消息';
    if(action.textContent!==actionLabel)action.textContent=actionLabel;
    action.hidden=loading;
    action.setAttribute('aria-disabled',String(loading));
  }
  function maybeScrollLoad(direction){
    if(!state.session)return;
    const view=scroller.clientHeight??0,height=scroller.scrollHeight??0;
    if(!(view>0||height>0))return;
    const top=scroller.scrollTop??0,end=bottom(),timeline=state.timeline;
    const threshold=Math.min(EDGE_THRESHOLD,Math.max(72,view*0.4));
    // Start fetching while there is still text to read. Restoring a scroll
    // anchor also emits scroll events, but must not start another request.
    if(!following&&direction==='up'&&!pendingJump&&top<=Math.min(640,Math.max(72,view*0.75))){
      if(lastWindow.start>0){
        windowShiftDirection='up';
        windowRevision++;renderConversation();return;
      }
      if(olderAvailable()&&!(timeline.error&&(timeline.errorDirection==='older'||timeline.errorDirection==='earliest'))){
        void triggerOlderLoad();
        return;
      }
    }
    if(gapAvailable()&&historyGapNode&&scroller.contains?.(historyGapNode)&&!timeline.request&&!(timeline.error&&timeline.errorDirection==='newer')){
      const gapRect=historyGapNode.getBoundingClientRect?.();
      const pane=scroller.getBoundingClientRect?.();
      if(gapRect&&pane&&(gapRect.width>0||gapRect.height>0)&&gapRect.bottom>=pane.top-threshold&&gapRect.top<=pane.bottom+threshold){
        if(loadNewer)void loadNewer();
        return;
      }
    }
    if(!following&&end-top<=threshold){
      if(lastWindow.end<lastWindow.total&&!pendingJump){
        windowShiftDirection='down';windowRevision++;renderConversation();
        if(atBottom()&&atDataTail()){follow();syncHistoryControls();rememberScroll();}
        return;
      }
      if(gapAvailable()&&!timeline.request&&!(timeline.error&&timeline.errorDirection==='newer')){
        if(loadNewer)void loadNewer();
        return;
      }
    }
  }
  function maybeSlideFoldWindows(direction){
    if(!foldOps||typeof scroller.getBoundingClientRect!=='function')return;
    const pane=scroller.getBoundingClientRect();
    if(!pane)return;
    foldOps.slide(pane,direction);
  }
  function jumpToEarliest(){
    turnRequest?.abort();
    olderChainToken++;
    olderChainActive=false;
    following=false;reader=null;pinnedRuler=null;
    const needsRemote=olderAvailable()&&windowedHistory()&&(loadEarliest||loadOlder);
    if(needsRemote){
      pendingJump='earliest';rememberScroll();
      const scopeEpoch=state.epoch,scopeSession=state.session?.id;
      const op=loadEarliest?loadEarliest():loadOlder();
      Promise.resolve(op).then(()=>{
        if(state.epoch!==scopeEpoch||state.session?.id!==scopeSession)return;
        if(pendingJump==='earliest'&&!state.timeline.request){
          pendingJump=null;
          syncHistoryControls();
        }
      });
      return;
    }
    pendingJump='earliest';
    windowRevision++;
    renderConversation();
    scroller.scrollTop=0;
    syncHistoryControls();
    rememberScroll();
  }
  function syncHistoryControls(){
    const transcript=$('transcript-list');
    if(!historyNavigation&&scroller.parentNode){
      const nav=el(document,'nav','transcript-navigation');nav.setAttribute('aria-label','聊天历史导航');
      const earliest=el(document,'button','history-nav-button history-earliest');
      const latest=el(document,'button','history-nav-button history-latest');
      earliest.append(navIcon('earliest'));
      latest.append(navIcon('latest'));
      earliest.type=latest.type='button';
      earliest.setAttribute('aria-controls',transcript.id);latest.setAttribute('aria-controls',transcript.id);
      latest.setAttribute('aria-label','回到最新');latest.setAttribute('title','回到最新');
      earliest.onclick=()=>{
        if(earliest.getAttribute('aria-disabled')==='true')return;
        jumpToEarliest();
      };
      latest.onclick=()=>{
        turnRequest?.abort();
        olderChainToken++;
        olderChainActive=false;
        pendingJump='latest';following=true;reader=null;pinnedRuler=null;
        // Keep contiguous history and its open disclosures available for the
        // return trip. Only a gap or unfinished request needs cancelling.
        if(gapAvailable()||state.timeline.request||state.timeline.error){
          if(showLatest)void showLatest();
          else{
            state.timeline.archive=null;state.timeline.request=null;state.timeline.requestDirection=null;
            state.timeline.error='';state.timeline.errorDirection=null;
            windowRevision++;renderConversation();
          }
        }else{
          windowRevision++;renderConversation();
        }
        scroller.scrollTop=bottom();
        syncHistoryControls();
        rememberScroll();
      };
      const notice=el(document,'span','muted');notice.setAttribute('role','status');
      nav.append(earliest,latest,notice);scroller.parentNode.insertBefore(nav,scroller);
      historyNavigation={nav,earliest,latest,notice};
    }
    syncHistoryEdges();
    if(!historyNavigation)return;
    const {nav,earliest,latest,notice}=historyNavigation;
    const timeline=state.timeline;
    const paging=windowedHistory(),loading=!!timeline.request||olderChainActive,direction=timeline.requestDirection;
    const focusedEarliest=document.activeElement===earliest;
    const focusedLatest=document.activeElement===latest;
    const canFetchOlder=!!(paging&&(loadEarliest||loadOlder)&&olderAvailable());
    const atEarliestTop=lastWindow.start===0&&(scroller.scrollTop??0)<=4;
    const canLocalTop=lastWindow.start>0||(scroller.scrollTop??0)>4;
    const earliestHidden=!state.session||!(canFetchOlder||canLocalTop||direction==='earliest'||timeline.errorDirection==='earliest');
    const fits=(scroller.clientHeight??0)>0&&bottom()===0&&atDataTail()&&!state.data?.active_run_id;
    const latestHidden=!state.session||((following||fits)&&!pendingJump&&!gapAvailable()&&!timeline.error);
    earliest.hidden=earliestHidden;
    latest.hidden=latestHidden;
    nav.hidden=earliestHidden&&latestHidden&&!timeline.error&&!direction;
    earliest.setAttribute('aria-disabled',String(loading||(!canFetchOlder&&atEarliestTop)));
    latest.setAttribute('aria-disabled','false');
    const earliestLabel=direction==='earliest'?'正在回到最早…':'回到最早';
    earliest.setAttribute('aria-label',earliestLabel);earliest.setAttribute('title',earliestLabel);
    const loadingLabel=direction==='earliest'?'正在回到最早…':direction==='newer'?'正在加载较新的消息…':'';
    const text=timeline.error||loadingLabel;
    if(notice.textContent!==text)notice.textContent=text;
    notice.dataset.level=timeline.error?'error':loadingLabel?'info':'quiet';
    if(((nav.hidden||earliest.hidden)&&focusedEarliest)||((nav.hidden||latest.hidden)&&focusedLatest)){
      if(!nav.hidden&&!earliest.hidden)earliest.focus({preventScroll:true});
      else if(!nav.hidden&&!latest.hidden)latest.focus({preventScroll:true});
      else focusConversation();
    }
  }
  function renderTranscript(session,awaitingQuestion){
    const transcript=$('transcript-list');
    const timeline=state.timeline,archive=timeline.archive;
    const archiveRecords=archive?mergeRecords(archive.messages,[]):[];
    const d=state.data,lastRun=d?.runs?.at(-1),failure=$('run-failure-notice');
    const showFailure=!!failure&&!d?.active_run_id&&lastRun?.status==='failed'&&observedLife(state)==='active'&&selectedActivity(state).state!=='queued';
    const {notices,summaryRunId,retry,failureRetries,failureBlock}=runNotices(state,showFailure?lastRun.id:null);
    if(failure){
      failure.hidden=!showFailure;
      const panel=$('run-failure-panel'), details=$('failure-details');
      let tags='',providerFailure=false;
      const cause=showFailure?explainRunFailure(lastRun,state.events,failureBlock,(value,provider)=>{
        tags=value;providerFailure=provider;
      }):'';
      setText(failure,showFailure?'本轮运行失败 · '+cause:'');
      if(panel){
        panel.hidden=!showFailure;
        panel.dataset.provider=String(providerFailure);
        if(!showFailure||details.dataset.run!==lastRun.id)details.open=false;
        details.dataset.run=showFailure?lastRun.id:'';
        const info=[failureRetries,tags].filter(Boolean).join(' · ');
        details.hidden=!info;
        setText($('failure-code'),info);
      }
    }
    runActivity.render(summaryRunId,retry);
    const liveRecords=mergeRecords(state.messages,[]);
    const gap=!!(archive&&archive.after!==null);
    const records=!archive?liveRecords:gap?[...archiveRecords,...liveRecords]:mergeRecords(new Map([...archive.messages,...state.messages]),[]);
    const effects=new Map();
    for(const record of records)if(record.type==='tool.result'){
      const event=state.events.get(record.event_id);
      const effect=record.tool_effect??(record.truncated&&event?.type==='tool.result'&&event.session_id===session?.id?event.payload?.effect:undefined);
      if(effect!==undefined)effects.set(record.event_id,effect);
    }
    const variant=JSON.stringify([imageInputAvailable(state),artifactDeliveryAvailable(state),state.capabilities.has('session.asset')]);
    const canFork=!!forkSession&&state.capabilities.has('session.fork')&&workspaceWritable(state);
    const canExpand=lazyPreview.available();
    lazyPreview.sync();
    const turnState=JSON.stringify([state.data?.active_run_id??null,state.data?.controls?.user_stopped===true,
      (Array.isArray(state.data?.runs)?state.data.runs:[]).map(run=>[run?.id??null,run?.status??null,run?.reason??null,run?.finished_at??null])]);
    const renderDir=timeline.requestDirection==='older'&&pendingJump!=='earliest'?null:timeline.requestDirection;
    const signature=JSON.stringify([state.epoch,state.connectionEpoch,timeline.recentTurns,gap,archive?.before??null,archive?.after??null,archiveRecords.length,windowRevision,pendingJump,
      renderDir,timeline.error,timeline.errorDirection,variant,canExpand,canFork,turnState,notices,
      records.map(record=>[record.event_id,effects.get(record.event_id),record.request_duration_ms??null,record.duration_ms??null])]);
    if(signature!==transcriptSignature){
      const active=document.activeElement,focusSelector='button,summary,a[href],[tabindex]';
      const pane=scroller.getBoundingClientRect?.();
      const reading=reader&&scroller.contains(reader)&&disclosureOf(reader)?.open?reader:null;
      const visible=rect=>rect&&pane&&rect.bottom>pane.top&&rect.top<pane.bottom;
      const readerRect=reading?.getBoundingClientRect?.();
      const anchors=[],rekeyed=new Map(),oldByResult=new Map();
      let replacementFocus=null,activeKey,activeIndex;
      for(const [key,entry] of rowsByKey){
        if(entry.resultId)oldByResult.set(entry.resultId,key);
        if(!entry.node)continue;
        if(!pendingJump&&(!following||awaitingQuestion)){
          const rect=entry.node.getBoundingClientRect?.();
          if(visible(rect))anchors.push({key,top:rect.top});
          if(visible(readerRect)&&entry.node.contains(reading))anchors.unshift({key,top:readerRect.top,reading});
        }
        if(active&&entry.node.contains?.(active)){
          activeKey=key;
          activeIndex=[...entry.node.querySelectorAll?.(focusSelector)??[]].indexOf(active);
        }
      }
      if(!pendingJump&&(!following||awaitingQuestion)){
        for(const [groupKey,group] of turnGroupsByKey){
          const rect=group.node?.getBoundingClientRect?.();
          if(visible(rect))anchors.push({
            groupKey,
            finalRowKey:group.source?.spec?.finalRowKey??null,
            tailEntryKey:group.source?.entries?.at(-1)?.key??null,
            top:rect.top,
          });
        }
      }
      const options={forkSession:canFork?forkSession:null,imageNodes:imageViews?.nodes,artifactNodes:artifactViews?.nodes,toolEffect:id=>effects.get(id),expandTranscript:canExpand?lazyPreview.bind:null,fileLink:typeof openFile==='function'?(path=>void openFile(path)):null};
      const makeEntries=(segmentRecords,segmentIndex,historical)=>{
        const visibleRecords=historical||!notices.length?segmentRecords:
          mergeRecords(new Map(segmentRecords.map(record=>[record.event_id,record])),notices);
        const rows=transcriptRows(visibleRecords);
        const annotations=annotateTranscriptTurns(rows,{state,older:historical,canExpand});
        const entries=[];
        for(let i=0;i<rows.length;i++){
          const row=rows[i],annotation=annotations.get(i);
          if(!transcriptRowRenders(row,annotation,canExpand))continue;
          const item=row.item??row.result??row.source;
          const key=transcriptRowKey(row);
          const omitReasoning=annotation?.omitReasoning===true;
          const attachments=item?.images?.length||item?.documents?.length||item?.artifact_display?.items?.length;
          const token=JSON.stringify([row.result?.event_id,effects.get(row.result?.event_id),row.item?.request_duration_ms??null,row.result?.duration_ms??null,attachments?variant:null,attachments?state.connectionEpoch:null,canExpand,canFork&&item?.type==='model.response',omitReasoning,item?.type==='runtime.notice'?item.text:null]);
          const resultId=row.result?.event_id;
          const orphanKey=resultId&&JSON.stringify(['result',resultId,null]);
          const priorResultKey=oldByResult.get(resultId);
          const oldKey=!rowsByKey.has(key)&&priorResultKey&&(key===orphanKey||priorResultKey===orphanKey)?priorResultKey:key;
          const old=rowsByKey.get(oldKey);
          if(oldKey!==key)rekeyed.set(oldKey,key);
          entries.push({key,node:null,token,old,oldKey,resultId,row,rowIndex:i,annotation,segmentIndex,
            turnMeta:{userTurn:isDirectUserRow(row),createdAt:item?.created_at??null,turnIndex:Number.isSafeInteger(item?.turn_index)&&item.turn_index>0?item.turn_index:null}});
        }
        return entries;
      };
      const allEntries=[];
      if(gap){
        allEntries.push(...makeEntries(archiveRecords,0,true),...makeEntries(liveRecords,1,false));
      }else{
        allEntries.push(...makeEntries(records,0,false));
      }
      const appendChanges=changes.sync(allEntries,canExpand);
      const includedKeys=new Set(allEntries.map(entry=>entry.key));
      const groups=new Map();
      for(const entry of allEntries){
        const annotation=entry.annotation;if(!annotation?.group)continue;
        const spec=annotation.group;
        let bucket=groups.get(spec.key);
        if(!bucket){bucket={spec,work:[],final:null};groups.set(spec.key,bucket);}
        if(annotation.role==='work')bucket.work.push(entry);
        else if(annotation.role==='final')bucket.final=entry;
      }
      const turnGroupKeys=new Set();
      for(const [key,bucket] of groups){
        if(bucket.spec.finalRowKey===null||bucket.final)turnGroupKeys.add(key);
        // Prepending an older page can change the first step (the fold key).
        // Retain the existing disclosure and its viewport via a shared step.
        if(!turnGroupsByKey.has(key)){
          const shared=bucket.work.find(entry=>entry.old?.annotation?.role==='work');
          const priorKey=shared?.old.annotation.group.key??bucket.final?.old?.annotation?.group?.key;
          const prior=turnGroupsByKey.get(priorKey);
          if(prior&&!groups.has(priorKey)){
            turnGroupsByKey.delete(priorKey);
            turnGroupsByKey.set(key,prior);
            prior.groupKey=key;
            if(turnFoldOpen.delete(priorKey))turnFoldOpen.set(key,prior.details.open);
          }
        }
      }
      const units=[],emittedGroups=new Set();
      for(const entry of allEntries){
        const annotation=entry.annotation,groupKey=annotation?.group?.key;
        const grouped=!!(groupKey&&turnGroupKeys.has(groupKey)&&groups.has(groupKey));
        if(annotation?.role==='work'&&grouped){
          if(emittedGroups.has(groupKey))continue;
          emittedGroups.add(groupKey);
          const bucket=groups.get(groupKey);
          units.push({type:'turn',key:'turn:'+groupKey,spec:bucket.spec,groupKey,entries:bucket.work,final:bucket.final,weight:2,segmentIndex:entry.segmentIndex});
          continue;
        }
        if(annotation?.role==='final'&&grouped){
          if(!emittedGroups.has(groupKey)){
            emittedGroups.add(groupKey);
            const bucket=groups.get(groupKey);
            units.push({type:'turn',key:'turn:'+groupKey,spec:bucket.spec,groupKey,entries:bucket.work,final:bucket.final,weight:2,segmentIndex:entry.segmentIndex});
          }
          continue;
        }
        units.push({type:'entry',key:'row:'+entry.key,entry,weight:1,segmentIndex:entry.segmentIndex});
      }
      if(gap){
        let gapIndex=units.findIndex(unit=>unit.segmentIndex===1);
        if(gapIndex<0)gapIndex=units.length;
        units.splice(gapIndex,0,{type:'gap',key:'gap:'+archive.after,weight:1,segmentIndex:1});
      }
      const indexByKey=new Map(units.map((unit,index)=>[unit.key,index]));
      const entryUnitKey=new Map();
      for(const unit of units){
        if(unit.type==='entry')entryUnitKey.set(unit.entry.key,unit.key);
        else if(unit.type==='turn'){
          for(const entry of unit.entries)entryUnitKey.set(entry.key,unit.key);
          if(unit.final)entryUnitKey.set(unit.final.key,unit.key);
        }
      }
      const tailRange=()=>{let end=units.length,weight=0,start=end;while(start>0){const w=units[start-1].weight;if(weight+w>rowLimit&&start<end)break;weight+=w;start--;}return [start,end];};
      const headRange=(start=0)=>{let weight=0,end=start;while(end<units.length){const w=units[end].weight;if(weight+w>rowLimit&&end>start)break;weight+=w;end++;}return [start,end];};
      const aroundRange=index=>{
        if(index<0||index>=units.length)return tailRange();
        let start=index,end=index+1,weight=units[index].weight,beforeWeight=0;
        const half=Math.floor(rowLimit/2);
        while(start>0){
          const w=units[start-1].weight;
          if(weight+w>rowLimit)break;
          if(beforeWeight+w>half&&end<units.length)break;
          beforeWeight+=w;weight+=w;start--;
        }
        while(end<units.length&&weight+units[end].weight<=rowLimit){weight+=units[end].weight;end++;}
        while(start>0&&weight+units[start-1].weight<=rowLimit){weight+=units[start-1].weight;start--;}
        return [start,end];
      };
      const earliestInFlight=timeline.requestDirection==='earliest'||(!loadEarliest&&timeline.requestDirection==='older');
      let range;
      if(!state.session)range=[0,0];
      else if(pendingJump==='latest')range=tailRange();
      else if(pendingJump?.keys){
        const first=pendingJump.keys.find(key=>indexByKey.has(key));
        range=first===undefined?tailRange():headRange(indexByKey.get(first));
      }
      else if(pendingJump&&typeof pendingJump==='object'&&pendingJump.turnKey){
        const unitKey=entryUnitKey.get(pendingJump.turnKey);
        range=unitKey!==undefined?aroundRange(indexByKey.get(unitKey)):tailRange();
      }
      else if(pendingJump==='earliest'&&!earliestInFlight&&!(timeline.error&&timeline.errorDirection==='earliest'))range=headRange();
      else if(pendingJump==='earliest'){
        const surviving=windowUnitKeys.map(key=>indexByKey.get(key)).filter(index=>index!==undefined);
        range=surviving.length?[Math.min(...surviving),Math.max(...surviving)+1]:headRange();
      }
      else if(following&&!pendingJump)range=tailRange();
      else{
        let anchorKey=null;
        for(const anchor of anchors){const key=entryUnitKey.get(anchor.key);if(key!==undefined){anchorKey=key;break;}}
        if(anchorKey===null){
          const oldKeys=windowUnitKeys;
          if(windowShiftDirection==='down'){
            for(let i=oldKeys.length-1;i>=0;i--)if(indexByKey.has(oldKeys[i])){anchorKey=oldKeys[i];break;}
          }else{
            for(const key of oldKeys)if(indexByKey.has(key)){anchorKey=key;break;}
          }
        }
        if(anchorKey===null)range=following?tailRange():headRange();
        else range=aroundRange(indexByKey.get(anchorKey));
      }
      const nodeForEntry=entry=>{
        if(entry.node)return entry.node;
        const row=entry.row,old=entry.old;
        const rowOptions=entry.annotation?.omitReasoning===true?{...options,omitReasoning:true}:options;
        const reuse=entry.oldKey===entry.key&&!!old?.node&&old.token===entry.token;
        const node=reuse?old.node:row.item?.type==='runtime.notice'?runNoticeNode(document,row.item)
          :row.item?messageNode(document,row.item,rowOptions):toolCard(document,row,options,old?.node??undefined);
        if(!node)return null;
        if(old?.node&&node!==old.node){
          const open=new Set([...old.node.querySelectorAll?.('details[data-fold-key][open]')??[]].map(fold=>fold.dataset.foldKey));
          for(const fold of node.querySelectorAll?.('details[data-fold-key]')??[])if(fold.dataset.lazyPreview!=='true'&&open.has(fold.dataset.foldKey))fold.open=true;
        }
        entry.node=node;
        return node;
      };
      const usedGroupKeys=new Set(),usedReasoningKeys=new Set();
      const makeReasoningNode=(cacheKey,item)=>{
        const token=JSON.stringify([item.event_id,item.seq??null,item.created_at??null,item.thinking_truncated===true,canExpand]);
        const old=reasoningNodesByKey.get(cacheKey);
        if(old&&old.token===token){usedReasoningKeys.add(cacheKey);return old.node;}
        const node=messageReasoningNode(document,item,options);
        if(node&&old?.node){
          const open=new Set([...old.node.querySelectorAll?.('details[data-fold-key][open]')??[]].map(fold=>fold.dataset.foldKey));
          for(const fold of node.querySelectorAll?.('details[data-fold-key]')??[])if(open.has(fold.dataset.foldKey))fold.open=true;
        }
        if(node)reasoningNodesByKey.set(cacheKey,{node,token});
        else reasoningNodesByKey.delete(cacheKey);
        usedReasoningKeys.add(cacheKey);
        return node;
      };
      const releaseGroup=cached=>{
        if(dockedPreviewGroup===cached)restorePreviewHome();
        const source=cached.source;
        if(source){
          for(const entry of source.entries)entry.node=null;
          if(source.reasoningKey)reasoningNodesByKey.delete(source.reasoningKey);
        }
        patchChildren(cached.body,[]);
        patchChildren(cached.tail,[]);
        cached.tail.hidden=true;
        delete cached.tail.dataset.hasEarlier;
        delete cached.tail.dataset.hasQueued;
        cached.foldStart=cached.foldEnd=undefined;
        cached.node.dataset.workSteps='0';
        cached.earlierEdge=cached.laterEdge=null;
      };
      const turnWorkBaseLabel=spec=>{
        if(spec.status==='running')return '正在工作';
        if(spec.status==='stopping')return '正在停止';
        if(spec.status==='stopped')return '已停止';
        if(spec.status==='failed')return '本轮失败';
        if(spec.status==='completed'||spec.finalRowKey===null||includedKeys.has(spec.finalRowKey)){
          const duration=formatWorkDuration(spec.durationMs);
          return duration?`已工作 ${duration}`:'已工作';
        }
        return '过程';
      };
      const turnWorkLabel=(spec,totalSteps,liveTail,open,tailRange=null,entriesLen=0)=>{
        const base=turnWorkBaseLabel(spec);
        if(!liveTail)return base;
        if(open)return `${base} · 共 ${totalSteps} 步`;
        const hiddenBefore=tailRange?tailRange.start:Math.max(0,totalSteps-TURN_LIVE_TAIL);
        const queuedAfter=tailRange?Math.max(0,entriesLen-tailRange.end):0;
        const queuedLabel=spec.status==='stopped'||spec.status==='failed'?'未执行':'待执行';
        if(hiddenBefore>0&&queuedAfter>0)return `${base} · 已收起 ${hiddenBefore} 步 · ${queuedLabel} ${queuedAfter} 步（共 ${totalSteps} 步）`;
        if(queuedAfter>0)return `${base} · ${queuedLabel} ${queuedAfter} 步（共 ${totalSteps} 步）`;
        return `${base} · 已收起 ${hiddenBefore} 步（共 ${totalSteps} 步）`;
      };
      const turnWorkTitle=(spec,collapsible,liveTail,open)=>{
        if(!collapsible)return '本轮当前步骤已全部显示';
        if(liveTail)return open?`收起更早过程，仅显示最新 ${TURN_LIVE_TAIL} 步`:`展开全部过程（当前仅显示最新 ${TURN_LIVE_TAIL} 步）`;
        return '展开或收起本轮过程';
      };
      const renderFoldTail=cached=>{
        const source=cached.source;
        if(!source)return;
        const entries=source.entries,hasReasoning=!!(source.spec.splitReasoning&&source.spec.finalItem&&source.reasoningKey);
        const dockPreview=dockedPreviewGroup===cached&&isReasoningOnlyFrame(state.preview)&&(source.spec.status==='running'||source.spec.status==='stopping');
        const reserved=(hasReasoning?1:0)+(dockPreview?1:0);
        const entryKeepCount=Math.max(0,TURN_LIVE_TAIL-reserved);
        const tailRange=dockPreview?selectLiveTailRange(entries,entryKeepCount):(source.tailRange??selectLiveTailRange(entries,entryKeepCount));
        const tailEntries=entryKeepCount>0?entries.slice(tailRange.start,tailRange.end):[];
        const tailSet=new Set(tailEntries);
        const children=[],steps=[];
        for(const entry of tailEntries){
          const node=nodeForEntry(entry);
          if(node){children.push(node);steps.push(entry);}
        }
        if(hasReasoning){
          const node=makeReasoningNode(source.reasoningKey,source.spec.finalItem);
          if(node)children.push(node);
        }
        if(dockPreview)children.push(previewBox);
        for(const entry of entries)if(!tailSet.has(entry)&&entry.node)entry.node=null;
        const applyTail=()=>{
          patchChildren(cached.body,[]);
          cached.earlierEdge=cached.laterEdge=null;
          cached.foldStart=cached.foldEnd=undefined;
          patchChildren(cached.tail,children);
        };
        if(dockedPreviewGroup===cached||cached.body.contains?.(previewBox)||cached.tail.contains?.(previewBox))preservePreviewState(applyTail);
        else applyTail();
        cached.tail.hidden=!children.length;
        cached.tail.dataset.hasEarlier=String(tailRange.start>0);
        cached.tail.dataset.hasQueued=String(tailRange.end<entries.length);
        cached.node.dataset.workSteps=String(children.length);
      };
      const renderFoldBody=cached=>{
        const source=cached.source;
        if(!source)return;
        const entries=source.entries,total=entries.length;
        if(cached.foldStart===undefined||cached.foldEnd===undefined){
          const tailWindow=source.spec.status!=='completed'&&total>FOLD_BATCH;
          cached.foldStart=tailWindow?total-FOLD_BATCH:0;
          cached.foldEnd=tailWindow?total:Math.min(total,FOLD_BATCH);
        }
        let start=Math.max(0,Math.min(cached.foldStart,total));
        let end=Math.max(start,Math.min(cached.foldEnd,total));
        if(start===end&&total>0){start=0;end=Math.min(total,FOLD_BATCH);}
        cached.foldStart=start;cached.foldEnd=end;
        const windowEntries=entries.slice(start,end),windowSet=new Set(windowEntries);
        const children=[],steps=[];
        if(start>0){
          const edge=cached.earlierEdge??el(document,'button','turn-work-edge turn-work-earlier');
          edge.type='button';edge.onclick=()=>cached.shift?.('earlier');
          edge.textContent=`加载更早过程（还有 ${start} 步）`;
          edge.setAttribute('aria-label','加载更早的过程');
          cached.earlierEdge=edge;children.push(edge);
        }else cached.earlierEdge=null;
        for(const entry of windowEntries){const node=nodeForEntry(entry);if(node){children.push(node);steps.push(entry);}}
        if(source.spec.splitReasoning&&source.spec.finalItem&&source.reasoningKey&&end===total){
          const node=makeReasoningNode(source.reasoningKey,source.spec.finalItem);
          if(node)children.push(node);
        }
        if(dockedPreviewGroup===cached&&isReasoningOnlyFrame(state.preview)&&(source.spec.status==='running'||source.spec.status==='stopping')&&end===total){
          children.push(previewBox);
        }
        if(end<total){
          const edge=cached.laterEdge??el(document,'button','turn-work-edge turn-work-later');
          edge.type='button';edge.onclick=()=>cached.shift?.('later');
          edge.textContent=`继续向下加载过程（还有 ${total-end} 步）`;
          edge.setAttribute('aria-label','加载更多过程');
          cached.laterEdge=edge;children.push(edge);
        }else cached.laterEdge=null;
        for(const entry of entries)if(!windowSet.has(entry)&&entry.node)entry.node=null;
        if(source.reasoningKey&&end!==total)reasoningNodesByKey.delete(source.reasoningKey);
        const applyBody=()=>{
          patchChildren(cached.tail,[]);
          cached.tail.hidden=true;
          delete cached.tail.dataset.hasEarlier;
          delete cached.tail.dataset.hasQueued;
          patchChildren(cached.body,children);
        };
        if(dockedPreviewGroup===cached||cached.body.contains?.(previewBox)||cached.tail.contains?.(previewBox))preservePreviewState(applyBody);
        else applyBody();
        cached.node.dataset.workSteps=String(steps.length);
      };
      const shiftFoldWindow=(cached,direction)=>{
        const source=cached.source;
        if(!source)return;
        const entries=source.entries,total=entries.length;
        if(!total)return;
        let start=cached.foldStart??0,end=cached.foldEnd??Math.min(total,FOLD_BATCH);
        let nextStart=start,nextEnd=end;
        if(direction==='later'){
          if(end>=total)return;
          nextEnd=Math.min(total,end+FOLD_BATCH);
          if(nextEnd-nextStart>FOLD_WINDOW)nextStart=nextEnd-FOLD_WINDOW;
        }else{
          if(start<=0)return;
          nextStart=Math.max(0,start-FOLD_BATCH);
          if(nextEnd-nextStart>FOLD_WINDOW)nextEnd=nextStart+FOLD_WINDOW;
        }
        const focusedEdge=document.activeElement===cached.earlierEdge||document.activeElement===cached.laterEdge?document.activeElement:null;
        const foldPane=scroller.getBoundingClientRect?.();
        let anchor=null;
        if(foldPane){
          for(const entry of entries.slice(start,end)){
            const node=entry.node;
            if(typeof node?.getBoundingClientRect!=='function')continue;
            const rect=node.getBoundingClientRect();
            if(!rect)continue;
            if(rect.bottom>foldPane.top&&rect.top<foldPane.bottom){anchor=entry;break;}
          }
          if(!anchor)anchor=entries.slice(nextStart,nextEnd).find(entry=>entry.node)??null;
        }
        const anchorTop=anchor?.node?.getBoundingClientRect?.()?.top;
        cached.foldStart=nextStart;cached.foldEnd=nextEnd;
        if(dockedPreviewGroup===cached&&nextEnd<total)restorePreviewHome();
        renderFoldBody(cached);
        syncPreviewDock();
        if(foldPane&&anchor?.node&&typeof anchorTop==='number'){
          const nextTop=anchor.node.getBoundingClientRect?.()?.top;
          if(typeof nextTop==='number')scroller.scrollTop=Math.max(0,scroller.scrollTop+(nextTop-anchorTop));
        }
        if(focusedEdge&&!cached.body.contains?.(focusedEdge))cached.summary.focus?.({preventScroll:true});
        lazyPreview.sync();
        syncHistoryControls();
        rememberScroll();
      };
      foldOps={slide:(foldPane,foldDirection)=>{
        for(const cached of turnGroupsByKey.values()){
          if(!cached.details.open||!cached.source)continue;
          const near=edge=>{
            if(typeof edge?.getBoundingClientRect!=='function')return false;
            const rect=edge.getBoundingClientRect();
            return !!rect&&rect.bottom>foldPane.top-EDGE_THRESHOLD&&rect.top<foldPane.bottom+EDGE_THRESHOLD;
          };
          if((foldDirection===null||foldDirection==='down')&&near(cached.laterEdge)){shiftFoldWindow(cached,'later');continue;}
          if((foldDirection===null||foldDirection==='up')&&near(cached.earlierEdge)){shiftFoldWindow(cached,'earlier');continue;}
        }
      }};
      // A plain answer or a gap is a boundary too. Don't reach across either
      // to change the open steps of a different turn.
      const content=unit=>unit.type!=='entry'||unit.entry.row.item?.type!=='runtime.notice';
      const jumpFold=pendingJump==='latest'?units.findLast(content):
        pendingJump==='earliest'&&!earliestInFlight&&!timeline.error
          ?units.find((unit,i)=>content(unit)&&(i>0||!unit.entry?.turnMeta.userTurn)):null;
      const buildTurnGroup=(spec,bucket)=>{
        const reasoningKey=spec.splitReasoning&&spec.finalItem?'turn-reasoning:'+spec.finalItem.event_id:null;
        if(!bucket.work.length&&!reasoningKey)return null;
        const totalSteps=bucket.work.length+(reasoningKey?1:0);
        const liveTail=spec.status!=='completed'&&totalSteps>TURN_LIVE_TAIL;
        const collapsible=spec.status==='completed'||liveTail;
        const open=collapsible?turnFoldOpen.get(spec.key)===true:true;
        let cached=turnGroupsByKey.get(spec.key);
        if(!cached){
          const node=el(document,'section','turn-work');
          node.dataset.turnKey=spec.key;
          const details=el(document,'details','turn-work-details');
          const summary=el(document,'summary','turn-work-summary');
          const label=el(document,'span','turn-work-label');
          const chevron=el(document,'span','turn-work-chevron');
          chevron.setAttribute('aria-hidden','true');
          summary.append(label,chevron);
          const body=el(document,'div','turn-work-body');
          details.append(summary,body);
          const tail=el(document,'div','turn-work-tail');
          tail.hidden=true;
          node.append(details,tail);
          cached={node,details,summary,label,body,tail,groupKey:spec.key,source:null,programmaticOpen:false,render:null,renderTail:null,syncHeader:null,shift:null};
          summary.onclick=event=>{if(details.dataset.collapsible!=='true')event.preventDefault?.();};
          details.addEventListener('toggle',()=>{
            if(turnGroupsByKey.get(cached.groupKey)!==cached)return;
            if(details.open===cached.programmaticOpen)return;
            if(details.dataset.collapsible!=='true'){
              if(details.open!==true){cached.programmaticOpen=true;details.open=true;}
              return;
            }
            const openNow=details.open===true;
            cached.programmaticOpen=openNow;
            turnFoldOpen.set(cached.groupKey,openNow);
            summary.setAttribute('aria-expanded',String(openNow));
            cached.syncHeader?.(openNow);
            if(openNow){
              cached.render?.();
              syncPreviewDock();
              lazyPreview.sync();
            }else{
              const activeEl=document.activeElement;
              const hadFocus=!!cached.source&&cached.source.entries.some(entry=>entry.node?.contains?.(activeEl));
              if(cached.source?.liveTail){
                cached.renderTail?.();
                syncPreviewDock();
                lazyPreview.sync();
                const keptFocus=!!cached.tail.contains?.(activeEl);
                if(hadFocus&&!keptFocus)summary.focus?.({preventScroll:true});
              }else{
                releaseGroup(cached);
                syncPreviewDock();
                lazyPreview.sync();
                if(hadFocus)summary.focus?.({preventScroll:true});
              }
            }
            // The native toggle runs after click and may clamp the viewport.
            // Refresh navigation against the final height, even without scroll.
            syncHistoryControls();
            syncTurnRulerActive();
            rememberScroll();
          });
          turnGroupsByKey.set(spec.key,cached);
        }
        // The <details> toggle and edge listeners persist across renders. Point
        // them at this render's closures so late effect/options updates do not
        // reopen a fold using a stale toolEffect or row renderer.
        cached.render=()=>renderFoldBody(cached);
        cached.renderTail=()=>renderFoldTail(cached);
        cached.syncHeader=isOpen=>{
          const src=cached.source;
          if(!src)return;
          const nextLabel=turnWorkLabel(src.spec,src.totalSteps,src.liveTail,isOpen,src.tailRange,src.entries.length);
          if(cached.label.textContent!==nextLabel)cached.label.textContent=nextLabel;
          cached.summary.setAttribute('title',turnWorkTitle(src.spec,src.collapsible,src.liveTail,isOpen));
        };
        cached.shift=direction=>shiftFoldWindow(cached,direction);
        const previousSource=cached.source;
        const hasReasoning=!!(spec.splitReasoning&&spec.finalItem&&reasoningKey);
        const tailRange=liveTail?selectLiveTailRange(bucket.work,hasReasoning?Math.max(0,TURN_LIVE_TAIL-1):TURN_LIVE_TAIL):null;
        cached.node.dataset.turnKey=spec.key;
        cached.node.dataset.turnStatus=spec.status;
        cached.details.dataset.collapsible=String(collapsible);
        cached.details.dataset.status=spec.status;
        cached.details.dataset.foldKey=JSON.stringify([spec.key,'work']);
        cached.summary.setAttribute('aria-disabled',String(!collapsible));
        cached.source={entries:bucket.work,spec,reasoningKey,totalSteps,liveTail,collapsible,tailRange};
        cached.syncHeader(open);
        cached.programmaticOpen=open;
        cached.details.open=open;
        cached.summary.setAttribute('aria-expanded',String(open));
        const total=bucket.work.length;
        if(open&&total<=FOLD_BATCH){
          cached.foldStart=0;cached.foldEnd=total;
        }else if(open&&cached.foldStart!==undefined&&cached.foldEnd!==undefined){
          const previousLength=previousSource?.entries.length??total;
          if(previousSource&&previousSource.entries[0]?.key!==bucket.work[0]?.key){
            const first=previousSource.entries[cached.foldStart]?.key;
            const next=bucket.work.findIndex(entry=>entry.key===first);
            const span=cached.foldEnd-cached.foldStart;
            cached.foldStart=Math.max(0,next);
            cached.foldEnd=Math.min(total,cached.foldStart+span);
          }else if(previousSource&&cached.foldEnd===previousLength&&total>previousLength){
            cached.foldEnd=total;
            if(cached.foldEnd-cached.foldStart>FOLD_WINDOW)cached.foldStart=cached.foldEnd-FOLD_WINDOW;
          }
          cached.foldStart=Math.max(0,Math.min(cached.foldStart,total));
          cached.foldEnd=Math.max(cached.foldStart,Math.min(cached.foldEnd,total));
          if(cached.foldEnd===cached.foldStart&&total>0){cached.foldStart=0;cached.foldEnd=Math.min(total,FOLD_BATCH);}
        }
        // Jump only the fold at the destination. Keep other reading positions
        // and batches that already include the requested edge.
        if(open&&spec.key===jumpFold?.groupKey){
          if(pendingJump==='latest'&&cached.foldEnd!==total){
            cached.foldStart=Math.max(0,total-FOLD_BATCH);cached.foldEnd=total;
          }else if(pendingJump==='earliest'&&cached.foldStart!==0){
            cached.foldStart=0;cached.foldEnd=Math.min(total,FOLD_BATCH);
          }
        }
        if(open){
          renderFoldBody(cached);
          if(!cached.body.children.length)return null;
        }else if(liveTail){
          renderFoldTail(cached);
          if(!cached.tail.children.length)return null;
        }else{
          releaseGroup(cached);
        }
        usedGroupKeys.add(spec.key);
        return cached.node;
      };
      if(dockedPreviewGroup&&!isReasoningOnlyFrame(state.preview))restorePreviewHome();
      const shortClock=raw=>{
        const label=formatLocalTime(raw);
        const m=label&&label.match(/\b(\d{2}:\d{2})(?::\d{2})?\b/);
        return m?m[1]:'';
      };
      syncGapNode();
      const nextDividers=new Map(),painted=[];
      for(let idx=range[0];idx<range[1];idx++){
        const unit=units[idx];
        if(unit.type==='gap'){
          painted.push(historyGapNode);
          continue;
        }
        if(unit.type==='turn'){
          const groupNode=buildTurnGroup(unit.spec,{work:unit.entries,final:unit.final});
          if(groupNode)painted.push(groupNode);
          if(unit.final){const node=nodeForEntry(unit.final);if(node)painted.push(node);}
          appendChanges(document,unit.final??unit.entries.at(-1),painted);
          continue;
        }
        const entry=unit.entry;
        const meta=entry.turnMeta;
        const userStart=!!meta?.userTurn;
        const backendTurn=Number.isSafeInteger(meta?.turnIndex)&&meta.turnIndex>0?meta.turnIndex:null;
        if(userStart){
          const labelBase=backendTurn?`第 ${backendTurn} 轮开始`:'新一轮对话';
          const clock=shortClock(meta?.createdAt);
          const label=clock?`${labelBase} · ${clock}`:labelBase;
          const divKey='div:'+entry.key;
          let div=dividersByKey.get(divKey);
          if(!div){
            div=el(document,'div','turn-divider');
            div.setAttribute('role','separator');
            div.append(el(document,'span','turn-divider-label',label));
          }else if(div.children[0]&&div.children[0].textContent!==label){
            div.children[0].textContent=label;
          }
          div.setAttribute('aria-label',label);
          nextDividers.set(divKey,div);
          painted.push(div);
        }
        const node=nodeForEntry(entry);
        if(node)painted.push(node);
        appendChanges(document,entry,painted);
      }
      for(const [groupKey,cached] of [...turnGroupsByKey]){
        if(!usedGroupKeys.has(groupKey)){releaseGroup(cached);turnGroupsByKey.delete(groupKey);}
      }
      for(const cacheKey of [...reasoningNodesByKey.keys()])if(!usedReasoningKeys.has(cacheKey))reasoningNodesByKey.delete(cacheKey);
      dividersByKey=nextDividers;
      patchChildren(transcript,painted);
      lazyPreview.sync();
      for(const entry of allEntries)entry.old=null;
      rowsByKey=new Map(allEntries.map(entry=>[entry.key,entry]));
      transcriptSignature=signature;
      windowUnitKeys=units.slice(range[0],range[1]).map(unit=>unit.key);
      lastWindow={start:range[0],end:range[1],total:units.length};
      windowShiftDirection=null;
      const archiveKey=archive?JSON.stringify([archive.before??null,archive.after??null]):null;
      const archiveSwitched=archiveKey!==lastArchiveKey;
      lastArchiveKey=archiveKey;
      if(archiveSwitched&&!pendingJump&&!following)syncHistoryEdges();
      if(reader&&!scroller.contains(reader))reader=null;
      const appliedJump=pendingJump;
      if(appliedJump==='latest'){
        pendingJump=null;following=true;pinnedRuler=null;scroller.scrollTop=bottom();
      }else if(appliedJump?.keys){
        pendingJump=null;scroller.scrollTop=appliedJump.top;
      }else if(appliedJump&&typeof appliedJump==='object'&&appliedJump.turnKey){
        pendingJump=null;following=false;
        scrollToTurnKey(appliedJump.turnKey);
      }else if(appliedJump==='earliest'&&!earliestInFlight){
        pendingJump=null;pinnedRuler=null;
        if(!(timeline.error&&timeline.errorDirection==='earliest'))scroller.scrollTop=0;
      }else if(!pendingJump&&!following&&anchors.length){
        const retained=key=>{const entry=rowsByKey.get(rekeyed.get(key)??key);return entry?.node?entry:null;};
        const matchGroup=item=>{
          const exact=turnGroupsByKey.get(item.groupKey)?.node;
          if(exact)return exact;
          for(const group of turnGroupsByKey.values()){
            if(item.finalRowKey&&group.source?.spec?.finalRowKey===item.finalRowKey)return group.node;
            if(item.tailEntryKey&&group.source?.entries?.some(entry=>entry.key===item.tailEntryKey))return group.node;
          }
          return null;
        };
        const anchorNode=item=>{
          if(item.reading)return scroller.contains(item.reading)&&disclosureOf(item.reading)?.open?item.reading:null;
          if(item.key!==undefined)return retained(item.key)?.node??null;
          if(item.groupKey!==undefined)return matchGroup(item);
          return null;
        };
        const anchor=anchors.find(item=>anchorNode(item));
        const top=anchor?anchorNode(anchor)?.getBoundingClientRect?.().top:undefined;
        if(top!==undefined){
          const nextTop=Math.max(0,(scroller.scrollTop??0)+top-anchor.top);
          scroller.scrollTop=nextTop;
        }
        else if(archiveSwitched)scroller.scrollTop=0;
      }
      if(activeKey){
        const newKey=rekeyed.get(activeKey)??activeKey;
        const activeEntry=allEntries.find(entry=>entry.key===newKey);
        if(activeEntry?.node){
          replacementFocus=activeEntry.node.contains?.(active)?active:activeEntry.node.querySelectorAll?.(focusSelector)?.[activeIndex];
        }
        if(!replacementFocus||document.activeElement!==replacementFocus){
          restoringFocus=true;
          try{if(replacementFocus)replacementFocus.focus?.({preventScroll:true});else focusConversation();}
          finally{restoringFocus=false;}
        }
      }
      renderTurnRuler(allEntries);
    }
    initialHistory(scroller,transcript,session);
    const archiveView=state.timeline.archive&&(!following||gapAvailable());
    let note='';
    if(session&&timeline.messageReady){
      if(archiveView)note='历史记录 · 已加载 '+records.length+' 条';
      if(timeline.legacyLimited||(!archiveView&&timeline.lateLimited)){
        note='仅显示部分历史，可导出完整会话记录。';
      }
    }
    setText($('transcript-status'),note);
  }
  function awaitingQuestion(){
    const d=state.data;
    return !!(d?.pending_question_id??d?.session?.pending_question_id);
  }
  function finishConversation(waiting,beforeTail){
    syncHistoryEdges();
    beforeTail?.({following});
    if(following&&!waiting)scroller.scrollTop=bottom();
    syncHistoryControls();
    syncTurnRulerActive();
    rememberScroll();
  }
  function renderConversation(beforeTail){
    cancelPendingPreviewFrame();
    // Native scroll position changes before the browser delivers its event.
    observeOuterScroll();
    const waiting=awaitingQuestion();
    renderTranscript(state.session,waiting);
    renderLivePreview(state.preview);
    renderInterruptedPreviews();
    finishConversation(waiting,beforeTail);
  }
  function flushPreviewFrame(){
    previewRaf=0;
    observeOuterScroll();
    runActivity.preview();
    renderLivePreview(state.preview);
    finishConversation(awaitingQuestion());
  }
  function renderPreviewFrame(){
    if(!state.preview||typeof globalThis.requestAnimationFrame!=='function'){
      cancelPendingPreviewFrame();
      flushPreviewFrame();
      return;
    }
    if(!previewRaf)previewRaf=globalThis.requestAnimationFrame(flushPreviewFrame);
  }
  function sessions(header=sessionHeader(state)){
    const activePendingId=pendingApprovalId(state)?state.session?.id??null:null;
    const signature=JSON.stringify([state.sessions,state.session?.id,activePendingId,sessionQuery,state.sessionQuery]);
    if(signature!==sessionSignature){
      sessionSignature=signature;selectedListMeta=null;$('session-list').replaceChildren();
      const visible=filterSessions(state.sessions,sessionQuery);
      for(const session of visible){const li=el(document,'li'),isSelected=state.session?.id===session.id;
        const pendingApproval=session.status==='waiting_approval'||(isSelected&&!!activePendingId);
        const b=el(document,'button','session-item'+(isSelected?' is-selected':'')+(pendingApproval?' is-pending-approval':''));
        b.dataset.sessionId=session.id;b.setAttribute('aria-pressed',String(isSelected));
        b.title=session.id;
        const meta=el(document,'span','session-meta',sessionStatusText(session.status));
        if(isSelected)selectedListMeta=meta;
        const titleRow=el(document,'span','session-title-row');
        titleRow.append(el(document,'span','session-title',session.title||'无标题'));
        if(pendingApproval){
          const dot=el(document,'span','session-approval-dot');
          dot.setAttribute('role','img');dot.setAttribute('aria-label','待审批');
          titleRow.append(dot);
        }
        b.append(titleRow,meta);
        b.onclick=()=>onSelect(session);li.append(b);$('session-list').append(li);
      }
      $('sessions-empty').hidden=visible.length>0;
      if(!visible.length)$('sessions-empty').textContent=sessionQuery||state.sessionQuery||(state.sessions?.length??0)>0?'无匹配':'暂无会话';
    }
    if(selectedListMeta&&state.session){
      const text=headerText(header);
      if(selectedListMeta.textContent!==text)selectedListMeta.textContent=text;
    }
  }
  function search(value){const next=String(value??'');if(next===sessionQuery)return;sessionQuery=next;sessionSignature='';sessions();}
  function catalog(){
    const providers=state.catalog?.providers??{};
    $('model-provider').replaceChildren(option('','选择服务商'));
    $('create-selection').replaceChildren(option('','使用服务端默认模型'));
    for(const [pid,p] of Object.entries(providers)){
      $('model-provider').append(option(pid,p.name||pid,p.enabled===false));
      for(const [mid,m] of Object.entries(p.models??{}))$('create-selection').append(option(JSON.stringify({provider_id:pid,model_id:mid}),(p.name||pid)+' / '+(m.label||mid),p.enabled===false||m.enabled===false));
    }
    models();
  }
  function models(){
    const p=state.catalog?.providers?.[$('model-provider').value];
    const old=$('model-select').value;
    $('model-select').replaceChildren(option('','选择模型'));
    for(const [mid,m] of Object.entries(p?.models??{}))$('model-select').append(option(mid,m.label||mid,m.enabled===false||p.enabled===false));
    $('model-select').value=old;
  }
  function syncRunActions(){
    const session=state.session,d=state.data,e=eligibility(state),blocked=state.busy.has('action');
    const reset=!!$('reset-budget')?.checked;
    const runActionsControl=$('run-actions-control');
    if(runActionsControl)runActionsControl.hidden=!session;
    const runActionsToggle=$('run-actions-toggle');
    if(runActionsToggle){
      const stateKey=!session?'idle':d?.active_run_id?(d?.controls?.user_stopped?'stopping':'running')
        :(d?.controls?.needs_review?'review':(e.resume?'resumable':'idle'));
      if(runActionsToggle.dataset){runActionsToggle.dataset.state=stateKey;runActionsToggle.dataset.reset=String(reset);}
    }
    const stopDisabled=!state.capabilities.has('session.stop')||!e.active||!e.settled||state.busy.has('stop');
    for(const id of ['stop-boundary-btn','stop-immediate-btn']){const node=$(id);if(node)node.disabled=stopDisabled||reset;}
    const resumeNode=$('resume-btn');
    const canResume=state.capabilities.has('session.resume')&&e.resume&&!blocked;
    if(resumeNode)resumeNode.disabled=!canResume;
    const shortcut=$('failure-resume');
    if(shortcut)shortcut.hidden=!canResume||reset;
  }
  let lastInstructionEvent;
  function renderProjectInstructions(snapshot){
    const panel=$('project-instructions'),list=$('project-instructions-sources');
    const available=snapshot?.available===true&&(snapshot.valid===false||Array.isArray(snapshot.sources));
    const event=available?snapshot.snapshot_event_id:null;
    if(event!==undefined&&event===lastInstructionEvent)return;
    lastInstructionEvent=event;
    panel.hidden=!available;
    if(panel.hidden){
      panel.open=false;
      list.replaceChildren();
      setText($('project-instructions-summary'),'');
      setText($('project-instructions-note'),'');
      return;
    }
    const summary=$('project-instructions-summary'),note=$('project-instructions-note');
    const failed=snapshot.valid===false;
    if(failed)summary.dataset.error='true';else delete summary.dataset.error;
    if(failed){
      const issue=snapshot.diagnostics?.[0];
      const reason=labelFor({not_utf8:'需要 UTF-8 编码',nul_byte:'包含空字符',file_too_large:'文件过大',
        aggregate_budget_exceeded:'指令总量超限',too_many_sources:'文件数量超限',conflict:'文件已变更'},
        issue?.code,'无法读取指令文件');
      setText(summary,'加载失败');
      setText(note,issue?.source?issue.source+' · '+reason:reason);
      list.replaceChildren();
      return;
    }
    const sources=snapshot.sources.filter(item=>typeof item?.path==='string');
    setText(summary,sources.length?'共 '+sources.length+' 份':'无');
    setText(note,sources.length?'最近一次主请求加载的指令':'最近一次主请求未加载指令文件');
    const labels={user:'用户',project:'工作区根',directory:'子目录'};
    list.replaceChildren(...sources.flatMap(item=>[
      el(document,'dt','',labelFor(labels,item.scope,'其他')),el(document,'dd','',item.path),
    ]));
  }
  function render({beforeTail}={}){
    capabilityControls(state);
    settleModelOptimistic(state);
    const d=state.data,c=d?.configuration??state.info?.model_runtime,e=eligibility(state),session=state.session;
    if(sessionEpoch!==state.epoch){sessionEpoch=state.epoch;deletedNoticeEpoch=-1;switchTranscriptView();const resetNode=$('reset-budget');if(resetNode)resetNode.checked=false;activitySignature='';const viewport=activityScroller();if(viewport)viewport.scrollTop=0;$('delete-confirm').hidden=true;$('model-probe-result').hidden=true;$('model-workspace').textContent='—';$('model-context-note').hidden=true;$('model-context-note').textContent='';for(const id of ['chat-status','model-status','prompt-status','model-probe-status','management-status','export-status'])status(id,'');}
    const title=d?.session?.title??session?.title??'选择或新建会话',titleNode=$('chat-title');
    if(titleNode.textContent!==title){titleNode.textContent=title;titleNode.title=title;}
    setText($('manage-lifecycle'),session?lifecycleText(e.life):'—');
    if(session&&e.life==='deleted'&&deletedNoticeEpoch!==state.epoch){
      deletedNoticeEpoch=state.epoch;
      status('chat-status','该会话在回收站（已删除），仅可查看历史；可在右侧「会话工具 → 会话管理」中恢复。','is-error');
    }
    titles?.sync();
    const binding=currentModelSelection(state);
    const bindingProvider=binding?state.catalog?.providers?.[binding.provider_id]:null;
    const bindingModel=bindingProvider?.models?.[binding.model_id];
    const bindingScope=binding&&d?.active_run_id?'后续步骤模型：':'';
    const bindingDisplay=modelBindingDisplay(binding,bindingProvider,bindingModel);
    setText($('model-binding'),bindingScope+bindingDisplay.text);
    setText($('session-model-summary'),session&&d?bindingDisplay.text:'');
    $('model-binding').title=bindingDisplay.title
      +(binding&&bindingScope?'；不代表当前步骤已冻结的模型。':'');
    const readiness=$('model-readiness-chip');
    if(readiness){readiness.hidden=!session;setText(readiness,!session?'':(c?.ready?'模型就绪':c?.configured?'模型待就绪':'模型未配置'));
      readiness.className='badge status-chip '+(c?.ready?'is-ok':'is-warn');
      readiness.title=modelStateText(c);}
    const pending=!!pendingApprovalId(state);
    const approvalChip=$('approval-chip');
    if(approvalChip){approvalChip.hidden=!session;setText(approvalChip,!session?'':(pending?'待审批':'无待审批'));
      approvalChip.className='badge status-chip '+(pending?'is-warn':'is-ok');
      approvalChip.title=pending?'有审批请求待处理；可从聊天顶部跳转到输入框上方的审批卡。':'当前会话没有待审批请求。';}
    setText($('model-workspace'),d?.session?.workspace_id??'—');
    const legacyBudget=c?.capabilities?.context_window_source==='legacy_harness_budget';
    $('model-context-note').hidden=!legacyBudget;
    setText($('model-context-note'),legacyBudget?'上下文窗口沿用旧版运行预算，模型实际窗口可能不同。':'');
    if(!state.modelDirty&&binding){
      const provider=$('model-provider'),model=$('model-select');
      const previous=provider.value;
      setValue(provider,binding.provider_id);
      if(previous!==provider.value)models();
      setValue(model,binding.model_id);
    }
    const appendOption=$('prompt-mode').querySelector?.('option[value="append"]'),appendSupported=!!d?.metadata&&Object.hasOwn(d.metadata,'prompt_mode');
    if(appendOption)appendOption.disabled=!appendSupported;
    $('prompt-mode').title=appendSupported?'选择覆盖，或继承并追加；合并后的提示由 Core 固定':'当前 Core 的追加不可用；仍可覆盖或清除会话提示';
    const mode=d?.metadata?.prompt_mode==='append'?'append':'override',prompt=d?.metadata?.system_prompt;
    const savedPromptMode=prompt==null?'继承':mode==='append'?'追加':'覆盖';
    setText($('session-prompt-summary'),state.promptDirty?'未保存':session&&d?.metadata?savedPromptMode:'');
    renderProjectInstructions(session&&d?.project_instructions);
    if(!state.promptDirty){
      setValue($('prompt-mode'),mode);
      setValue($('prompt-override'),prompt??'');
      setText($('prompt-dirty'),prompt==null?'继承服务端系统提示':mode==='append'?'已保存，继承服务端提示并追加':'已覆盖会话提示'+(prompt===''?'（空白）':''));
    }
    let notice='';
    if(session){
      if(c?.storage_poisoned)notice='存储需要恢复，写入操作已禁用';
      else if(c?.selection_required)notice='请选择模型并保存';
      else if(!c?.configured||!c.ready)notice='模型未就绪，请检查「设置 → 服务商与模型」';
    }
    if(state.capabilities.has('workspace.get')&&!workspaceWritable(state)) {
      if(state.workspaceLifecycle?.lifecycle==='archived') {
        notice='当前工作区已归档，仍可查看历史和导出。可在「设置 → 已归档工作区」中恢复。';
      } else if(!state.workspaceLifecycleLoading) {
        notice='工作区执行状态尚未就绪，请从左栏的工作区管理刷新状态。';
      }
    }
    // Replacing this sibling's text invalidates styles across the transcript.
    const banner=$('runtime-notice');
    setText(banner,notice);
    if(banner.hidden!==!notice)banner.hidden=!notice;
    const chips=$('control-chips');
    chips.replaceChildren();
    if(d){
      const c=d.controls??{};
      if(c.user_stopped)chips.append(el(document,'span','badge is-warn','用户停止'));
      if(c.budget_exhausted)chips.append(el(document,'span','badge is-error','预算耗尽'));
      if(c.needs_review)chips.append(el(document,'span','badge is-warn','待确认结果'));
      if(e.life!=='active')chips.append(el(document,'span','badge'+(e.life==='deleted'?' is-error':''),lifecycleText(e.life)));
    }
    chips.hidden=chips.children.length===0;
    const activity=selectedActivity(state),activityNode=$('activity-state');
    const header=sessionHeader(state,activity),headerKey=JSON.stringify([session?.id,header.state]);
    const headerKind=labelFor(HEADER_STATUS_ICONS,header.state,null);
    // Sync health updates only the label/icon, not the mounted header status.
    if(headerKey!==headerSignature){
      headerSignature=headerKey;headerLabel=headerIcon=null;
      const meta=$('chat-meta');meta.textContent='';meta.title=session?.id??'';
      if(session){
        const statusNode=el(document,'span','chat-run-status');
        if(headerKind){
          headerIcon=el(document,'span','chat-status-icon');
          headerIcon.setAttribute('aria-hidden','true');statusNode.append(headerIcon);
        }
        headerLabel=el(document,'span');statusNode.append(headerLabel);
        meta.append(statusNode);
      }else meta.textContent='';
    }
    const statusLabel=headerText(header);
    if(headerLabel&&headerLabel.textContent!==statusLabel)headerLabel.textContent=statusLabel;
    if(headerIcon){
      // Keep the last confirmed run glyph while a connection epoch is being
      // reconciled. The label and data-stale already disclose the stale read;
      // do not render a transient pause state or a false spinner.
      const kind=headerKind,stale=String(header.stale);
      if(headerIcon.dataset.kind!==kind||headerIcon.dataset.stale!==stale){
        headerIcon.dataset.kind=kind;headerIcon.dataset.stale=stale;
        headerIcon.className='chat-status-icon'+(kind==='running'&&!header.stale?' operation-spinner':'');
      }
    }
    const toolOutcome=$('tool-outcome-notice');
    if(toolOutcome){
      const blockedByOutcome=!!session&&d?.controls?.needs_review===true;
      toolOutcome.hidden=!blockedByOutcome;
      const supported=outcomeAcknowledgementSupported(state);
      const message=blockedByOutcome?'上次工具可能已经执行，但结果未确认。请先核对受影响的文件或外部系统，不要直接重复操作。'
        +(supported?'仍无法确认时，可以保留未知，再继续使用原会话。':'当前接入不支持记录未知结果，可从左栏新建会话处理其他工作。'):'';
      const text=$('tool-outcome-message'),button=$('tool-outcome-acknowledge-btn');
      if(text.textContent!==message)text.textContent=message;
      button.hidden=!blockedByOutcome||!supported||!e.active;
      button.disabled=!outcomeAcknowledgementEligible(state,e)||state.busy.has('action');
    }
    const activityLabel=$('activity-status-label');
    if(activityLabel.textContent!==activity.label)activityLabel.textContent=activity.label;
    if(activityNode.dataset.state!==activity.state){
      activityNode.dataset.state=activity.state;
      activityNode.className=activity.warning?'is-warn':'';
    }
    activityNode.title=activity.label+' · '+activity.title;
    renderConversation(beforeTail);
    const inputs=d?.inputs??[],runs=d?.runs??[], activeRun=d?.active_run_id??null;
    const pendingCount=d?.window?.pending_inputs??inputs.filter(input=>!input.consumed_by).length;
    const runCount=d?.window?.rounds??runs.length;
    const activityPanel=$('activity-details');
    const renderRunsSection=()=>{
      const expanded=activityPanel.open;
      const hasRuns=runs.length>0||!!activeRun;
      $('runs-history').hidden=!expanded||!hasRuns;
      $('runs-empty').hidden=hasRuns||inputs.length>0||pendingCount>0;
      const runsCount=$('runs-count');
      const displayTotal=Math.max(runCount,runs.length);
      runsCount.hidden=!expanded||displayTotal<=runs.length;
      runsCount.textContent=runsCount.hidden?'':'最近 '+runs.length+' 条 · 共 '+displayTotal+' 条';
      const list=$('runs-list');
      const openIds=new Set(activitySignature
        ? Array.from(list.children).filter(row=>row.children[0]?.open).map(row=>row.dataset.runId)
        : []);
      const visible=expanded?[...runs].reverse():[];
      list.replaceChildren(...visible.map(x=>runNode(document,x,x.id===activeRun,openIds.has(x.id))));
    };
    const nextActivity=JSON.stringify([activeRun,inputs,runs,pendingCount,runCount]);
    if(nextActivity!==activitySignature){
      const body=activityScroller(), lastScroll=body?.scrollTop??0;
      activityPanel.ontoggle=renderRunsSection;
      $('input-queue').hidden=!inputs.length&&!pendingCount;
      $('queue-list').replaceChildren(...inputs.map(x=>inputNode(document,x)));
      $('queue-count').textContent='待处理 '+pendingCount;
      $('queue-count').title=pendingCount>inputs.length?`显示 ${inputs.length} 条待处理输入`:'';
      $('run-active').textContent=activeRun??'—';
      const activeLine=$('run-active-line');if(activeLine)activeLine.hidden=!activeRun||runs.some(x=>x.id===activeRun);
      renderRunsSection();
      if(body&&lastScroll)body.scrollTop=lastScroll;
      activitySignature=nextActivity;
    }
    const blocked=state.busy.has('action'),promptBusy=state.busy.has('prompt');
    $('create-session-btn').disabled=!state.capabilities.has('session.create')||state.busy.has('create')||!workspaceWritable(state);
    $('create-session-toggle').disabled=$('create-session-btn').disabled;
    for(const id of ['prompt-override','prompt-mode'])$(id).disabled=!e.active||!e.manage||blocked||promptBusy||!state.capabilities.has('session.prompt.set');
    const modelBlock=sessionSettingBlock(state,'session.model.select',e);
    const modelBusy=state.busy.has('model')||state.busy.has('thinking');
    const modelSwitchNote={no_session:'选择会话后可切换模型。',unsupported:'当前 Core 不支持会话模型切换。',
      loading:'正在读取会话状态。',workspace:'当前工作区不可写，无法切换模型。',inactive:'只有活跃会话才能切换模型。',
      needs_review:'先处理未确认的工具结果，再切换模型。',legacy_active:'运行期间不能切换模型，请等待本次运行结束。',
      busy:'会话尚不可接受模型切换，请等待操作完成或检查服务状态。'}[modelBlock];
    for(const id of ['model-provider','model-select','model-save-btn'])$(id).disabled=!!modelBlock||modelBusy;
    const switchNote=$('model-switch-note');
    setText(switchNote,modelSwitchNote||(d?.active_run_id?'新模型从下一步生效，当前请求不受影响。':''));
    const modelReady=!!c&&c.configured===true&&c.ready===true&&c.storage_poisoned!==true;
    // The textarea stays editable so a draft survives a missing model; only
    // the submit action is disabled (WDA-007).
    $('composer-input').disabled=!e.compose||blocked||!state.capabilities.has('session.submit');
    $('send-btn').disabled=$('composer-input').disabled||!e.send;
    const composerBlocked=$('composer-blocked-note');
    if(composerBlocked){
      let noteText='';
      if(session){
        if(c?.storage_poisoned)noteText='存储需要恢复，消息不会发送。';
        else if(e.life&&e.life!=='active')noteText='会话当前为「'+lifecycleText(e.life)+'」，只能查看历史，消息不会发送。';
        else if(d?.controls?.user_stopped)noteText='会话已停止：新消息只会排队；点「恢复运行」继续。';
        else if(d?.controls?.needs_review)noteText=toolOutcome?'':'有工具结果待核对，暂不能发送。';
        else if(d?.control_persistence_pending||d?.management_pending)noteText='会话状态正在确认，暂不能发送；草稿会保留。';
        // A reconnect briefly clears the workspace projection. Keep the
        // composer silent during that unconfirmed window: it is not a durable
        // reason to tell the operator that the session is unavailable.
        else if(!workspaceWritable(state)||state.sessionStateStale||state.workspaceLifecycleLoading)noteText='';
        else if(!d)noteText='';
        else if(!e.active)noteText='当前会话不可写，消息不会发送。';
        else if(!modelReady)noteText=(c?.configured===true?'模型未就绪（草稿已保留）':'未配置模型，请到「设置 → 服务商与模型」配置');
        else if(!e.send&&!e.modelPending){
          // A normal permission write disables send for a moment; keep the
          // composer quiet while it is in flight. Ambiguous or stale CAS
          // outcomes still surface a durable warning.
          const update=state.permissionUpdates.get(permissionScope(state));
          if(update?.requiredRevision!=null||update?.pending?.writing!==true)
            noteText='权限确认尚未完成，消息暂不会发送。';
        }
        // Transient action busy state locks controls briefly but is not a
        // durable reason to show a warning below the composer; flashing one
        // also shifts the composer layout during normal saves/requests.
      }
      setText(composerBlocked,noteText);composerBlocked.hidden=!noteText;
      const sendNode=$('send-btn');
      if(sendNode)sendNode.title=noteText||(d?.controls?.needs_review?'请先核对工具结果':e.modelPending?'模型切换确认后可发送':'Ctrl / ⌘ + Enter 发送');
    }
    const composerResume=$('composer-resume-btn');
    if(composerResume){
      composerResume.hidden=!(session&&d?.controls?.user_stopped&&state.capabilities.has('session.resume')&&e.resume);
      composerResume.disabled=!e.resume||blocked;
    }
    if($('composer-image-options'))$('composer-image-options').hidden=!imageInputAvailable(state)&&!imageUploadSupported(state)&&!state.imageDrafts.get(session?.id);
    if($('composer-images'))$('composer-images').disabled=$('composer-input').disabled;
    syncRunActions();
    for(const id of ['prompt-save-btn','prompt-clear-btn'])$(id).disabled=!state.capabilities.has('session.prompt.set')||!e.manage||!e.active||blocked||promptBusy;
    $('archive-btn').hidden=e.life!=='active';
    $('restore-btn').hidden=e.life!=='archived'&&e.life!=='deleted';
    $('delete-btn').hidden=e.life!=='active'&&e.life!=='archived';
    if($('delete-btn').hidden)$('delete-confirm').hidden=true;
    $('archive-btn').disabled=!state.capabilities.has('session.archive')||!e.manage||!e.active||blocked;
    $('delete-btn').disabled=!state.capabilities.has('session.delete')||!e.manage||e.life==='deleted'||blocked;
    $('restore-btn').disabled=!state.capabilities.has('session.restore')||!e.manage||e.active||blocked;
    const exporting=state.busy.has('export'),exportButton=$('export-btn');
    exportButton.disabled=!state.capabilities.has('session.export')||!session||exporting;
    markBusy(exportButton,exporting);
    const exportFormat=/** @type {HTMLSelectElement} */ ($('export-format'));
    if(exportFormat.disabled!==exporting)exportFormat.disabled=exporting;
    $('model-probe-btn').disabled=!state.capabilities.has('provider.test')||!binding
      ||bindingProvider?.provider_version===2||state.busy.has('probe');
    markBusy($('model-probe-btn'),state.busy.has('probe'));
    sessions(header);
  }
  return {render,renderPreviewFrame,syncRunActions,sessions,search,catalog,models,clearTranscript,beginSessionOpen,focusTitle:()=>titles?.focus()};
}
