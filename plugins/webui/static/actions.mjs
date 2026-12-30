import {context,current,operationId,submission,eligibility,clearPreview,retainInterruptedPreview,hasUnconfirmedUploadSubmit,outcomeAcknowledgementEligible,approvalScope,approvalChecks,pendingApprovalId,isTerminalApprovalStatus,sessionSettingBlock,LIVE_SESSION_SETTINGS,settleModelOptimistic} from './state.mjs';
import {clipped} from './renderers/safe.mjs';
import {isNetworkUnreachableText,isTransientBannerText} from './rpc.mjs';
import {$,status,STATUS_AUTO_CLEAR_MS} from './views/dom.mjs';
import {questionOperationId} from './views/questions.mjs';
import {imageInputAvailable,imageSources} from './images.mjs';
import {imageInputProblem} from './image-uploads.mjs';
import {fitComposerTextarea} from './composer-sizing.mjs';

const HASH=/^[0-9a-f]{64}$/;
const UUID=/^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/;
function attachmentAckMatches(result,session,pending){
  const input=result?.input,expected=pending.params.images??[];
  const images=input?.images===undefined?[]:input.images;
  if(result?.session_id!==session||input?.session_id!==session||input?.operation_id!==pending.operation
    ||typeof input.id!=='string'||!UUID.test(input.id)||typeof result.queued!=='boolean'
    ||input.content!==pending.params.text||!Array.isArray(images)||images.length!==expected.length)return false;
  return images.every((image,index)=>{
    const source=expected[index],actual=image?.source,asset=image?.asset;
    const key=Object.hasOwn(source,'upload_id')?'upload_id':'path';
    if(!actual||Object.keys(actual).length!==1||!Object.hasOwn(actual,key)||actual[key]!==source[key]
      ||!asset||Object.keys(asset).length!==2||typeof asset.sha256!=='string'||!HASH.test(asset.sha256)
      ||!Number.isSafeInteger(asset.bytes)||asset.bytes<1||asset.bytes>1048576
      ||!['image/png','image/jpeg'].includes(image.media_type)
      ||![image.width,image.height].every(side=>Number.isSafeInteger(side)&&side>=1&&side<=4096))return false;
    if(key==='path')return true;
    const ready=pending.uploadMetadata.find(entry=>entry.upload_id===source.upload_id);
    return !!ready&&ready.sha256===asset.sha256&&ready.bytes===asset.bytes
      &&ready.media_type===image.media_type&&ready.width===image.width&&ready.height===image.height;
  });
}

export function confirmLogout(state,dirty,confirm){
  const pending=hasUnconfirmedUploadSubmit(state);
  if(!pending&&!dirty)return true;
  const messages=[];
  if(dirty)messages.push('还有未保存的系统提示或设置草稿。');
  if(pending)messages.push('有附件发送结果待核对。退出会清除这次重试记录。重新登录后请先检查会话记录，再决定是否重新发送。');
  return confirm(messages.join('')+'继续退出？');
}

export const RESUME_STATUS_CLEAR_MS=STATUS_AUTO_CLEAR_MS;

export function createActions({state,rpc,render,refresh,loadSessions,onError,imageUploads=null,feedback=null,confirm=message=>globalThis.confirm?.(message)===true,clock=globalThis}) {
  let inputTimeout=null;
  function clearInputBanner(node){
    const banner=$('chat-status');
    // Status writes replace the text node even if the new error says the same thing.
    if(node&&banner.childNodes[0]===node){
      banner.title='';status('chat-status','');
    }
  }
  function projectMetadata(target,metadata){
    if(!target||!metadata||typeof metadata!=='object')return false;
    const currentRevision=target.metadata?.revision,incomingRevision=metadata.revision;
    if(Number.isSafeInteger(currentRevision)&&Number.isSafeInteger(incomingRevision)&&incomingRevision<currentRevision)return false;
    target.metadata=metadata;return true;
  }
  function projectState(projection){
    if(!projection)return false;
    const currentRevision=state.data?.metadata?.revision,incomingRevision=projection.metadata?.revision;
    if(Number.isSafeInteger(currentRevision)&&Number.isSafeInteger(incomingRevision)&&incomingRevision<currentRevision)return false;
    state.data=projection;return true;
  }
  async function action(method,params,{target='chat-status',busy='action',operation=false,accept=null,reject=null,observe=null,project=true,lifecycleChange=false,message='已记录',autoClearMs=undefined,showSubmitting=true}={}) {
    if(!state.session||state.busy.has(busy))return;
    if(!state.capabilities.has(method))return status(target,'服务端未声明 '+method+' 能力','is-error');
    const ctx=context(state);state.busy.add(busy);if(lifecycleChange)state.busy.add('lifecycle');render();
    let submittingNode;
    try{
      if(typeof params==='function'){
        params=await params(ctx);
        if(!params||!current(state,ctx))return;
      }
      if(showSubmitting){
        status(target,'提交中…');
        submittingNode=$(target).childNodes[0];
      }else{
        const live=$(target);
        if(live&&String(live.className??'').includes('is-error')){live.title='';status(target,'');}
      }
      const result=await rpc.call(method,{session_id:ctx.session_id,...(operation?{operation_id:typeof operation==='string'?operation:operationId()}:{}),...params});
      observe?.(result);
      if(!current(state,ctx))return;
      if(project){
        const projection=result?.state?.session?result.state:result?.session?result:null;
        // A legacy action can return the complete state; let the bounded refresh replace it.
        if(projection&&(!state.capabilities.has('session.state.window')||projection.window)){
          if(!projectState(projection)&&result?.metadata&&state.data)projectMetadata(state.data,result.metadata);
        }else if(result?.metadata&&state.data)projectMetadata(state.data,result.metadata);
      }
      if(accept)accept(result,ctx);
      const finalText=typeof message==='function'?message(result):message;
      const clearMs=typeof autoClearMs==='function'?autoClearMs(result):autoClearMs;
      status(target,finalText,finalText?'is-ok':'',{...(clearMs===undefined?{}:{autoClearMs:clearMs}),clock});
      refresh();return result;
    }catch(error){
      observe?.(null,error);
      if(current(state,ctx)){if(reject)reject(error,target,submittingNode);else onError(error,target);}
    }
    finally{if(current(state,ctx)){state.busy.delete(busy);if(lifecycleChange)state.busy.delete('lifecycle');render();}}
  }
  function clearSentDraft(session,pending){
    if(state.session?.id===session){
      const input=$('composer-input'),paths=$('composer-images');
      if(input.value===pending.text){input.value='';state.drafts.set(session,'');fitComposerTextarea(input,undefined,{force:true});}
      if(paths?.value===pending.paths){paths.value='';state.imageDrafts.set(session,'');}
    }else{
      if(state.drafts.get(session)===pending.text)state.drafts.delete(session);
      if(state.imageDrafts.get(session)===pending.paths)state.imageDrafts.delete(session);
    }
    const files=state.pasteDrafts.get(session);
    if(!files||!pending.pastes?.length)return;
    // Pasting again while a request is in flight creates a new draft entry,
    // even when the text happens to be identical.
    const remaining=files.filter(file=>!pending.pastes.includes(file));
    if(remaining.length)state.pasteDrafts.set(session,remaining);
    else state.pasteDrafts.delete(session);
  }
  function submitDraft(pending,retry=false){
    const ctx=context(state),session=ctx.session_id;
    let superseded=false;
    function clearAcceptedDraft(){
      imageUploads?.accept(pending.params.images);
      clearSentDraft(session,pending);
    }
    const local=feedback?.start('input',pending.operation,{text:pending.params.text,attachments:pending.params.images?.length??0});
    const matches=result=>result?.session_id===session&&result.input?.session_id===session&&
      result.input.operation_id===pending.operation&&typeof result.input.id==='string';
    const definitivelyRejected=error=>['image_upload_unavailable','image_upload_submit_rejected'].includes(error?.data?.code);
    return action('session.submit',pending.params,{
      operation:pending.operation,project:!pending.hasUploads,showSubmitting:false,autoClearMs:0,
      observe(result,error){
        const accepted=!error&&matches(result)&&(!pending.hasUploads||attachmentAckMatches(result,session,pending));
        // Retries share the immutable request. Either attempt can prove acceptance,
        // but only the latest attempt can report a failure.
        const latest=state.pendingSubmissions.get(session);
        if(pending.hasUploads&&latest!==pending&&!(accepted&&latest?.params===pending.params)){
          superseded=true;return;
        }
        const rejected=pending.hasUploads?(!retry&&definitivelyRejected(error)):error?.code===-32602;
        if(accepted)feedback?.update(local,result.queued===true?'queued':'accepted',{inputId:result.input.id});
        else feedback?.update(local,rejected?'failed':'unknown');
        if(!pending.hasUploads&&(!accepted||latest!==pending||current(state,ctx)))return;
        if(!accepted&&!rejected)return;
        state.pendingSubmissions.delete(session);
        if(accepted&&inputTimeout?.operation===pending.operation){
          clearInputBanner(inputTimeout.node);inputTimeout=null;
        }
        if(rejected)imageUploads?.reject?.(session,pending.uploadMetadata);
        else if(state.session?.id!==session)clearSentDraft(session,pending);
        if(state.authenticated&&state.session?.id===session&&!current(state,ctx)){
          if(accepted)clearAcceptedDraft();
          render();
        }
      },
      // A stopped session queues the message; say so near the composer instead
      // of leaving the cleared input looking lost (WDC-002).
      message:()=>state.data?.controls?.user_stopped?'会话已停止：消息已排队；点「恢复运行」继续。':'',
      accept(result){
        if(superseded)return;
        if(pending.hasUploads&&!attachmentAckMatches(result,session,pending)){
          if(!feedback)refresh();
          throw Error('发送响应与原来的附件草稿不匹配，请核对上次发送');
        }
        if(feedback&&!matches(result))throw Error('发送响应身份不匹配，请核对上次发送');
        if(state.pendingSubmissions.get(session)===pending)state.pendingSubmissions.delete(session);
        clearAcceptedDraft();
        // The send button is re-rendered after submit; keep the caret in the
        // composer instead of dropping focus to BODY (WDC-006).
        $('composer-input').focus?.();
      },
      reject(error,target,submittingNode){
        if(superseded)return;
        if(feedback)refresh();
        const timedOut=error?.code==='timeout';
        // If timeline reconciliation already removed this send, do not paint an obsolete error.
        if(timedOut&&state.pendingSubmissions.get(session)!==pending){
          clearInputBanner(submittingNode);return;
        }
        onError(error,target);
        if(timedOut)inputTimeout={operation:pending.operation,node:$(target).childNodes[0]};
      },
    });
  }
  function captureDraft(uploadSources=[]){
    const text=$('composer-input').value,paths=$('composer-images')?.value??'';
    const pastes=state.pasteDrafts.get(state.session.id);
    const images=[...imageSources(paths),...uploadSources];
    if(images.length&&!text.trim()&&!pastes?.length)throw Error('请补充图片说明后发送。');
    const spec=submission(text,pastes);
    if(images.length){
      if(spec.method!=='session.submit')throw Error('控制命令不能携带图片');
      spec.params.images=Object.freeze(images.map(source=>Object.freeze(source)));
    }
    return {text,paths,pastes,spec};
  }
  async function send(){
    if($('send-btn').disabled||!state.session||!eligibility(state).send||state.busy.has('action'))return;
    try{
      const previous=state.pendingSubmissions.get(state.session.id);
      if(previous?.hasUploads)throw Error('请先核对上次附件发送结果');
      const uploadSources=imageUploads?.readySources()??[];
      const {text,paths,pastes,spec}=captureDraft(uploadSources);
      const images=spec.params.images;
      if(images){
        const issue=imageInputProblem(state);
        if(issue)throw Error(issue);
        if(images.some(image=>image.path)&&!imageInputAvailable(state))throw Error('当前 Core 未提供图片输入，请先移除图片路径');
        if(images.length>4)throw Error('工作区路径和上传图片合计最多 4 张');
      }
      if(spec.method==='session.command'){
        return action(spec.method,spec.params,{message:result=>{
          if(result?.command!=='/compact')return '命令已处理';
          if(result.running)return result.already_queued?'上下文正在压缩，无需重复提交。':'已开始压缩上下文。';
          return (result.already_queued?'压缩已在队列中':'已安排压缩')+'，当前步骤结束后处理。';
        },accept(){
          state.pendingSubmissions.delete(state.session.id);
          if($('composer-input').value===text){$('composer-input').value='';state.drafts.set(state.session.id,'');fitComposerTextarea($('composer-input'),undefined,{force:true});}
          if($('composer-images')?.value===paths){$('composer-images').value='';state.imageDrafts.set(state.session.id,'');}
          if(/^\/stop\b/.test(text.trim())){
            retainInterruptedPreview(state);
            clearPreview(state);
          }
          $('composer-input').focus?.();
        }});
      }
      const signature=JSON.stringify(spec.params);
      const operation=previous?.signature===signature?previous.operation:operationId();
      const uploadMetadata=Object.freeze(uploadSources.length?imageUploads.readyMetadata(uploadSources):[]);
      const documentMetadata=Object.freeze([]);
      const pending=Object.freeze({signature,operation,params:Object.freeze(spec.params),text,paths,pastes,
        hasUploads:uploadSources.length>0,uploadMetadata,documentMetadata});
      state.pendingSubmissions.set(state.session.id,pending);
      return submitDraft(pending);
    }catch(error){return onError(error);}
  }
  function retrySubmission(){
    if(!eligibility(state).retrySubmission||state.busy.has('action')||!state.capabilities.has('session.submit'))return;
    const pending=state.pendingSubmissions.get(state.session.id);
    if(!pending?.hasUploads)return;
    // Keep the operation and immutable payload, but distinguish this attempt
    // from a still in-flight request on a previously selected session.
    const retry=Object.freeze({...pending});
    state.pendingSubmissions.set(state.session.id,retry);
    return submitDraft(retry,true);
  }
  function stop(mode){const e=eligibility(state);if(!e.active||!e.settled)return;return action('session.stop',{mode},{busy:'stop',accept:()=>{retainInterruptedPreview(state);clearPreview(state);},message:mode==='boundary'?'已请求本步结束后停止':'已请求立即停止'});}
  function resume(){
    if(!eligibility(state).resume)return;
    const reset=$('reset-budget').checked;
    return action('session.resume',{reset_budget:reset},{accept(result){
      clearPreview(state);$('reset-budget').checked=false;
      // A context retry can resume without resetting the budget, but a plain
      // non-context budget stop preserves budget_exhausted and never starts a
      // run. Report that no-op honestly instead of claiming the run resumed.
      if(!reset&&result?.controls?.budget_exhausted===true)
        throw Error('预算仍然耗尽，运行未恢复；请开启「重置预算」后再恢复');
    },message:'恢复请求已记录',autoClearMs:RESUME_STATUS_CLEAR_MS});
  }
  function acknowledgeUnknown(){
    if(!outcomeAcknowledgementEligible(state)||state.busy.has('action'))return;
    let request, receipt;
    return action('tool.verification.acknowledge',async ctx=>{
      status('chat-status','正在读取待处理的工具结果…');
      const snapshot=await rpc.call('tool.verification.list',{session_id:ctx.session_id});
      if(!current(state,ctx))return;
      if(!outcomeAcknowledgementEligible(state)){
        status('chat-status','会话状态已更新；未提交确认。','',{autoClearMs:STATUS_AUTO_CLEAR_MS,clock});return;
      }
      if(snapshot?.session_id!==ctx.session_id||!Array.isArray(snapshot.unresolved)
        ||!Number.isSafeInteger(snapshot.unresolved_total)||snapshot.unresolved_total<0){
        throw Error('待处理的工具结果与当前会话不匹配');
      }
      const total=snapshot.unresolved_total;
      // A write may have committed just before a disconnect or a Core restart.
      // Reconcile that exact receipt; do not acknowledge a different call by retry.
      const recorded=total===0?snapshot.verifications?.find?.(item=>item?.resolution==='acknowledged_unknown'):null;
      const call=total>0?snapshot.unresolved[0]:recorded;
      if(!call){refresh();status('chat-status','没有可记录的未知结果；已请求刷新会话状态','',{autoClearMs:STATUS_AUTO_CLEAR_MS,clock});return;}
      if(!UUID.test(call.call_id??'')||!UUID.test(call.primary_event_id??'')||
        (recorded&&!UUID.test(recorded.operation_id??'')))throw Error('未知结果缺少有效的记录标识');
      if(!recorded){
        const tool=typeof call.tool==='string'?clipped(call.tool,80):'工具';
        const seq=typeof call.primary_seq==='string'&&/^[1-9][0-9]{0,19}$/.test(call.primary_seq)?' #'+call.primary_seq:'';
        if(!confirm('共有 '+total+' 个待处理结果。将 '+tool+seq+' 仍记为未知（既不认定成功，也不认定未执行）？\n\n请先核对受影响的文件或外部系统，不要直接重复该操作。记录不会启动模型或重跑命令。')){
          status('chat-status','未记录；会话状态不变','',{autoClearMs:STATUS_AUTO_CLEAR_MS,clock});return;
        }
      }
      const params={operation_id:recorded?.operation_id??operationId(),call_id:call.call_id,primary_event_id:call.primary_event_id};
      request={session_id:ctx.session_id,...params};
      return params;
    },{project:false,autoClearMs:0,
      accept(result){
        const record=result?.verification;
        // Older Core advertises the same RPC. Allow only its complete receipt,
        // never a mixed envelope or a legacy alias with no echoed request ID.
        const legacy=result&&typeof result==='object'&&['session_id','operation_id','controls'].every(key=>!Object.hasOwn(result,key));
        const session=legacy?result.state?.session?.id:result?.session_id;
        const operation=legacy?record?.operation_id:result?.operation_id;
        const controls=legacy?result.state?.controls:result?.controls;
        let alreadyRecorded=result?.already_recorded;
        if(legacy&&alreadyRecorded!==true){
          alreadyRecorded=!Object.hasOwn(result,'already_recorded')&&result.requires_resume===true?false:undefined;
        }
        if(session!==request.session_id||operation!==request.operation_id
          ||record?.session_id!==request.session_id||record.call_id!==request.call_id
          ||record.primary_event_id!==request.primary_event_id||record.resolution!=='acknowledged_unknown'
          ||typeof alreadyRecorded!=='boolean'||(!alreadyRecorded&&record.operation_id!==request.operation_id)
          ||![record.operation_id,record.event_id,record.input_id].every(id=>typeof id==='string'&&UUID.test(id))
          ||![controls?.needs_review,controls?.user_stopped,controls?.budget_exhausted].every(flag=>typeof flag==='boolean')){
          throw Error('确认回执与本次请求不匹配，请刷新会话核对记录');
        }
        receipt={alreadyRecorded,controls};
      },
      message(){
        const prefix=receipt.alreadyRecorded?'已核对原来的未知结果记录。':'已保留未知结果。';
        const {needs_review,user_stopped,budget_exhausted}=receipt.controls;
        if(needs_review)return prefix+'还有待处理的未知结果。';
        if(user_stopped)return prefix+(budget_exhausted?'核对时会话仍暂停且预算已耗尽；本次未恢复运行。'
          :'核对时会话仍暂停。可先发送新的任务，再从「活动」选择「恢复运行」。');
        return prefix+(budget_exhausted?'核对时会话未手动暂停，但预算已耗尽；本次未启动运行。'
          :'核对时会话未暂停；本次未恢复或启动运行。');
      },
      reject(error,target){refresh();onError(error,target);}});
  }
  async function lifecycle(kind){const e=eligibility(state);if(!e.manage||!['archive','restore','delete'].includes(kind)||(kind==='archive'&&!e.active)||(kind==='restore'&&e.active)||(kind==='delete'&&e.life==='deleted'))return;if(kind==='delete'&&$('delete-confirm').hidden)return;
    return action('session.'+kind,{}, {operation:true,lifecycleChange:true,target:'management-status',accept(){ $('delete-confirm').hidden=true;loadSessions();},autoClearMs:result=>kind==='restore'&&result?.requires_resume?0:STATUS_AUTO_CLEAR_MS,message:result=>kind==='restore'?(result?.requires_resume?'会话已恢复；仍需显式 Resume，停止、预算与 unknown 不会自动清除':'会话已恢复'):'生命周期操作已记录'});
  }
  function projectModelReceipt(result,ctx){
    if(!current(state,ctx)||!state.data)return false;
    const projection=result?.state?.session?result.state:result?.session?result:null;
    const validProjection=!!projection&&projection.session?.id===ctx.session_id;
    const metadata=validProjection?(projection.metadata??result?.metadata):result?.metadata;
    const selection=metadata?.selection;
    if(!metadata||typeof metadata!=='object'
      ||typeof selection?.provider_id!=='string'||typeof selection?.model_id!=='string')return false;
    const currentRevision=state.data.metadata?.revision,revision=metadata.revision;
    if(Number.isSafeInteger(currentRevision)&&Number.isSafeInteger(revision)&&revision<currentRevision)
      return true; // A newer projection already won; the receipt is still authoritative.
    if(validProjection&&(!state.capabilities.has('session.state.window')||projection.window))
      state.data=projection;
    else
      state.data.metadata=metadata;
    return true;
  }
  function model(){
    const method='session.model.select';
    if(sessionSettingBlock(state,method)||state.busy.has('model')||state.busy.has('thinking'))return;
    const pid=$('model-provider').value,mid=$('model-select').value,p=state.catalog?.providers?.[pid],m=p?.models?.[mid];
    if(!p||!m||p.enabled===false||m.enabled===false)
      return onError(new Error('请选择目录中已启用的服务商和模型。'),'chat-status',{modelSwitch:true});
    const live=state.capabilities.has(LIVE_SESSION_SETTINGS);
    state.modelOptimistic={selection:{provider_id:pid,model_id:mid}};
    // Model/thinking saves stay out of the global action gate so the composer
    // and its floating pickers do not flash the blocked warning or close.
    // The live receipt carries enough metadata to project immediately; a newer
    // read still wins because it has a strictly later revision.
    return action(method,{selection:{provider_id:pid,model_id:mid}},{operation:true,busy:'model',target:'model-status',project:!live,
      accept:(result,ctx)=>{
        if(!live)state.modelOptimistic=null;
        else if(projectModelReceipt(result,ctx))state.modelOptimistic=null;
        settleModelOptimistic(state);
        if($('model-provider').value===pid&&$('model-select').value===mid)state.modelDirty=false;
      },
      reject:error=>{state.modelOptimistic=null;onError(error,'chat-status',{modelSwitch:true});},
      message:live?'模型已保存（下一步生效）':'模型已保存'});
  }
  function prompt(clear){const e=eligibility(state);if(!e.manage||!e.active||state.busy.has('action'))return;const beforeValue=$('prompt-override').value,beforeMode=$('prompt-mode').value;const value=clear?null:beforeValue,mode=clear?'override':beforeMode;const params=mode==='append'?{prompt:value,mode:'append'}:{prompt:value};return action('session.prompt.set',params,{operation:true,busy:'prompt',target:'prompt-status',accept(result){if(result.metadata&&state.data)projectMetadata(state.data,result.metadata);if($('prompt-override').value===beforeValue&&$('prompt-mode').value===beforeMode)state.promptDirty=false;},message:clear?'已清除会话提示（null），恢复继承':mode==='append'?(value===''?'已保存空追加：继承提示不变，来源为 session_append':'已保存继承提示 + 空行 + 会话追加原文'):'已保存原文覆盖（空字符串也是有效覆盖）'});}
  function acceptQuestion(result){
    const question=result?.question;if(!question||typeof question.id!=='string'||typeof question.status!=='string')return;
    state.questionMutation=(state.questionMutation??0)+1;
    const index=state.questions.findIndex(item=>item.id===question.id);
    if(index>=0)state.questions[index]=question;else state.questions.unshift(question);
    const pending=state.data?.pending_question_id??state.data?.session?.pending_question_id;
    if(question.status!=='pending'&&pending===question.id&&state.data){
      state.data.pending_question_id=null;state.data.pending_question=null;
      if(state.data.session?.pending_question_id===question.id)state.data.session.pending_question_id=null;
    }
  }
  function questionActionable(id){const e=eligibility(state),controls=state.data?.controls??{},pending=state.data?.pending_question_id??state.data?.session?.pending_question_id;
    const fallback=state.data?.pending_question;
    const question=state.questions.find(item=>item.id===id)??(fallback?.id===id?fallback:null);
    return e.active&&e.settled&&!controls.user_stopped&&!controls.budget_exhausted&&!controls.needs_review&&pending===id&&question?.status==='pending';}
  async function answerQuestion(id,answer){
    if(!questionActionable(id)||state.busy.has('question:'+id))return;
    if(!state.capabilities.has('question.answer'))return status('questions-status','服务端未声明 question.answer 能力','is-error');
    const ctx=context(state),busy='question:'+id;state.busy.add(busy);render();status('questions-status','提交中…');
    try{
      const operation_id=await questionOperationId(id,answer);if(!current(state,ctx))return;
      const result=await rpc.call('question.answer',{session_id:ctx.session_id,question_id:id,operation_id,text:answer.text??null,option_ids:answer.option_ids??[]});
      if(!current(state,ctx))return;
      acceptQuestion(result);
      status('questions-status',result.late===true?'回答已过期':result.already_answered===true||result.replayed===true?'已记录（未重复提交）':'已回答',result.late===true?'is-error':'is-ok',{clock});
      refresh();return result;
    }catch(error){if(current(state,ctx)){refresh();onError(error,'questions-status');}}
    finally{if(current(state,ctx)){state.busy.delete(busy);render();}}
  }
  function cancelQuestion(id){if(!questionActionable(id))return;
    return action('question.cancel',{question_id:id},{busy:'question:'+id,target:'questions-status',accept:acceptQuestion,
      message:result=>result.already_closed===true?'问题已关闭（'+String(result.question?.status??'终态')+'）':'已取消'});}
  async function decide(id,approved,reason,options){
    let e=eligibility(state),pending=pendingApprovalId(state);
    let scope=approvalScope(state),lifetime=state.approvalChecks;
    let checks=approvalChecks(state,scope);
    let previous=checks?.get(id);
    const guard=()=>!e.active||!e.settled||id!==pending||state.busy.has('action')||(previous&&previous.result!=='pending');
    const refuse=()=>{
      // A duplicate click stays silent; every other refusal explains itself.
      if(state.busy.has('action'))return;
      if(id!==pending)return status('approvals-status','该审批已不待处理；请查看审批历史确认结果。','is-error');
      status('approvals-status','当前会话或审批状态不允许提交；请查看活动面板后重试。','is-error');
    };
    if(guard()){refuse();return;}
    if(!state.capabilities.has('approval.decide'))return status('approvals-status','服务端未声明 approval.decide 能力','is-error');
    const ctx=context(state);
    if(approved&&!state.approvals.some(a=>a.id===id&&a.status==='pending')){
      // The dock renders from pending_approval_id before the approvals feed
      // lands. Re-read the exact approval once (bounded) instead of silently
      // discarding the click; never allow without a confirmed pending record
      // (PA-RA-2).
      state.busy.add('action');render();
      status('approvals-status','审批摘要尚未同步；正在核对最新审批状态，请稍候…');
      let record=null,failed=false;
      try{
        if(!state.capabilities.has('approval.window'))throw Error('服务端未声明 approval.window 能力，无法核对审批摘要');
        const read=await rpc.call('approval.window',{session_id:ctx.session_id,approval_id:id},5000);
        if(current(state,ctx)&&read?.session_id===ctx.session_id&&read?.approval?.id===id){
          record=read.approval;
          if(!state.approvals.some(a=>a.id===id)){state.approvals=[...state.approvals,record];state.approvalMutation++;}
        }
      }catch(error){
        failed=true;
        if(current(state,ctx))onError(error,'approvals-status');
      }finally{if(current(state,ctx)){state.busy.delete('action');render();}}
      if(!current(state,ctx))return;
      if(!record)return failed?undefined:status('approvals-status','未收到该审批的最新状态，已停止提交；请刷新或稍后重试。','is-error');
      if(record.status!=='pending')return status('approvals-status','该审批已不处于待处理状态；请查看审批历史确认结果。','is-error');
      e=eligibility(state);pending=pendingApprovalId(state);scope=approvalScope(state);
      lifetime=state.approvalChecks;checks=approvalChecks(state,scope);previous=checks?.get(id);
      if(guard()){refuse();return;}
    }
    if(!checks){checks=new Map();lifetime.set(scope,checks);}
    const rememberSession=approved===true&&options?.rememberSession===true&&state.capabilities.has('approval.session_grant');
    const local=feedback?.start('approval',id,{verb:rememberSession?'本会话允许':approved?'批准':'拒绝'});
    checks.set(id,{id,inFlight:true,approved,rememberSession,result:null});
    state.approvalMutation++;
    state.busy.add('action');render();status('approvals-status','提交中…');
    const selected=()=>state.authenticated&&state.approvalChecks===lifetime&&approvalScope(state)===scope;
    try {
      const decision={session_id:ctx.session_id,approval_id:id,reason};
      const result=await rpc.call('approval.decide',{
        ...decision,
        approved,
        ...(state.capabilities.has('approval.window')?{summary:true}:{}),
        ...(rememberSession?{remember_session:true}:{}),
      });
      const record=result?.approval;
      if(record?.id!==id||record.status!==(approved?'approved':'denied'))throw Error('审批响应未确认决定');
      feedback?.update(local,result.effective===true?'effective':'recorded');
      if(!current(state,ctx)||!selected())return;
      checks.set(id,{id,result:record.status,direct:true});
      for(const [older,check] of checks)if(older!==id&&isTerminalApprovalStatus(check.result))checks.delete(older);
      state.approvalMutation++;
      state.approvals=state.approvals.map(a=>a.id!==id?a:state.capabilities.has('approval.window')
        ?{...a,status:record.status,updated_at:record.updated_at}:record);
      status('approvals-status',result.already_decided?'已处理':result.effective?(rememberSession&&result.remembered!==false?'已记录（本会话记住允许）':'已记录'):'已记录（未生效）','is-ok',{clock});
      // A successful decision proves the link is healthy; drop a stale
      // "无法连接本地 Core" banner left by an earlier failure (PA-RA-3).
      {const b=$('chat-status');if(b&&(b.dataset?.transient==='true'||isNetworkUnreachableText(b.textContent)||isTransientBannerText(b.textContent))){b.title='';status('chat-status','');}}
      refresh();return result;
    } catch(error) {
      feedback?.update(local,'unknown');
      if(selected())onError(error,'approvals-status');
    } finally {
      if(state.approvalChecks===lifetime&&checks.get(id)?.inFlight){
        checks.set(id,{id,result:null});
        if(selected()){state.approvalMutation++;refresh();}
      }
      if(current(state,ctx)&&selected())state.busy.delete('action');
      if(selected())render();
    }
  }
  async function probe(){const binding=state.data?.metadata?.selection??state.data?.configuration?.selection;if(!binding||!state.capabilities.has('provider.test')||state.busy.has('probe'))return;
    const ctx=context(state);state.busy.add('probe');render();status('model-probe-status','手动 GET 模型列表… 不调用推理');
    try{const r=await rpc.call('provider.test',binding);if(!current(state,ctx))return;$('model-probe-result').textContent=clipped(r,16000);$('model-probe-result').hidden=false;status('model-probe-status',`已完成连接探测，不代表推理可用。是否调用推理：${r.inference_called===false?'否':r.inference_called===true?'是':'不可得'}`,'is-ok',{autoClearMs:0});}
    catch(e){if(current(state,ctx))onError(e,'model-probe-status');}finally{if(current(state,ctx)){state.busy.delete('probe');render();}}
  }
  function reconcileLocalInput(){
    const session=state.session?.id,pending=state.pendingSubmissions.get(session);
    if(!pending||pending.hasUploads)return;
    for(const row of state.messages.values())if(row.type==='user.message'&&row.input_operation_id===pending.operation){
      state.pendingSubmissions.delete(session);
      if(inputTimeout?.operation===pending.operation){
        clearInputBanner(inputTimeout.node);inputTimeout=null;
      }
      if(pending.params)clearSentDraft(session,pending);
      else{
        // Tab restoration retains only the operation and request signature.
        // A new draft, including a partially edited one, must survive a late receipt.
        let draft;
        try{draft=captureDraft();}catch{return;}
        if(JSON.stringify(draft.spec.params)===pending.signature)clearSentDraft(session,draft);
      }
      return;
    }
  }
  return {send,retrySubmission,reconcileLocalInput,stop,resume,acknowledgeUnknown,lifecycle,model,prompt,answerQuestion,cancelQuestion,decide,probe};
}
