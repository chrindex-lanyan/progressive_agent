import {el,boundedPre} from '../renderers/safe.mjs';
import {eligibility} from '../state.mjs';
import {$,status} from './dom.mjs';
import {sha256} from '../sha256.mjs';
import {formatLocalTime} from '../time.mjs';

const questionStatusLabels={pending:'待回答',answered:'已回答',cancelled:'已取消',expired:'已过期',interrupted:'已中断',needs_input:'需要输入'};
const HISTORY_GROUP_THRESHOLD=3;

function requestOf(question) {
  const request=question?.request;
  return request&&typeof request==='object'&&!Array.isArray(request)?request:{};
}
function validText(value) {
  return typeof value==='string'&&value.trim().length>0&&new TextEncoder().encode(value).length<=8000;
}
function singleLine(value,max) {
  const text=String(value??'').replace(/\s+/g,' ').trim();
  if(!text)return '';
  return text.length>max?text.slice(0,Math.max(1,max-1))+'…':text;
}
function isResolved(question) {
  const status=question?.status;
  return status!=='pending'&&status!=='needs_input';
}
function parseTimestamp(value) {
  if(typeof value!=='string'||!value)return null;
  const ms=Date.parse(value);
  return Number.isFinite(ms)?ms:null;
}
function shortTime(value) {
  const formatted=formatLocalTime(value);
  if(!formatted)return '';
  const match=formatted.match(/\b(\d{2}:\d{2})(?::\d{2})?\b/);
  return match?match[1]:formatted;
}
// Core returns newest-first (rowid DESC). Order resolved questions oldest-first
// and keep any active pending question at the bottom right above the composer.
export function sortQuestionsChronologically(list,currentPending) {
  return list.map((question,index)=>({question,index})).sort((a,b)=>{
    const qa=a.question,qb=b.question;
    const rank=q=>q?.status==='pending'&&String(q?.id??'')===currentPending?2:isResolved(q)?0:1;
    const ra=rank(qa),rb=rank(qb);
    if(ra!==rb)return ra-rb;
    const ta=parseTimestamp(qa?.created_at??requestOf(qa).deadline_utc);
    const tb=parseTimestamp(qb?.created_at??requestOf(qb).deadline_utc);
    if(ta!==null&&tb!==null&&ta!==tb)return ta-tb;
    const sa=typeof qa?.created_at==='string'?qa.created_at:'';
    const sb=typeof qb?.created_at==='string'?qb.created_at:'';
    if(sa&&sb&&sa!==sb)return sa<sb?-1:1;
    // Tie-break by reversing Core's DESC order so earlier rows appear first.
    return b.index-a.index;
  }).map(entry=>entry.question);
}
export function normalizeQuestionAnswer(question,draft) {
  const request=requestOf(question),kind=request.kind;
  const mode=kind==='text'?'text':draft?.mode;
  if(mode==='text') {
    if(kind!=='text'&&request.allow_text!==true)throw new Error('此问题不允许自定义文本');
    if(!validText(draft?.text))throw new Error('请输入 1–8000 字节的非空文本');
    return {text:draft.text,option_ids:[]};
  }
  const selected=draft?.selected instanceof Set?draft.selected:new Set(draft?.selected??[]);
  const optionIds=(Array.isArray(request.options)?request.options:[])
    .map(option=>option?.id).filter(id=>typeof id==='string'&&selected.has(id));
  if(kind==='single_choice'&&optionIds.length!==1)throw new Error('请明确选择一个选项；没有默认选择');
  if(kind==='multi_choice'&&optionIds.length<1)throw new Error('请至少选择一个选项，或使用允许的自定义文本');
  if(!['single_choice','multi_choice'].includes(kind))throw new Error('问题类型不可用');
  return {text:null,option_ids:optionIds};
}
export async function questionOperationId(questionId,answer) {
  const canonical=JSON.stringify({text:answer.text??null,option_ids:answer.option_ids??[]});
  const digest=await sha256(new TextEncoder().encode('pa-user-question-v1\0'+questionId+'\0'+canonical));
  if(!digest)throw new Error('会话已变化，未生成回答操作标识');
  const bytes=new Uint8Array(16);
  for(let index=0;index<16;index++)bytes[index]=Number.parseInt(digest.slice(index*2,index*2+2),16);
  bytes[6]=(bytes[6]&15)|64;bytes[8]=(bytes[8]&63)|128;
  const hex=Array.from(bytes,value=>value.toString(16).padStart(2,'0')).join('');
  return hex.slice(0,8)+'-'+hex.slice(8,12)+'-'+hex.slice(12,16)+'-'+hex.slice(16,20)+'-'+hex.slice(20);
}
function answerText(question) {
  const stored=question?.answer?.answer;
  if(!stored||typeof stored!=='object')return '未记录答案';
  if(typeof stored.text==='string')return stored.text;
  const selected=new Set(Array.isArray(stored.option_ids)?stored.option_ids:[]);
  const labels=(Array.isArray(requestOf(question).options)?requestOf(question).options:[])
    .filter(option=>selected.has(option?.id)).map(option=>String(option?.label??option?.id??''));
  return labels.length?labels.join('、'):'未记录答案';
}
function initialDraft(question) {
  return {mode:requestOf(question).kind==='text'?'text':'options',text:'',selected:new Set()};
}
function statusBadge(question) {
  const tone=question.status==='answered'?'is-ok':['pending','needs_input'].includes(question.status)?'is-warn':'is-error';
  const label=Object.hasOwn(questionStatusLabels,question.status)?questionStatusLabels[question.status]:String(question.status??'未知状态');
  return el(document,'span','badge '+tone,label);
}

export function createQuestionsView(state,{answerQuestion,cancelQuestion}) {
  const drafts=new Map(),expandedIds=new Set();
  let epoch=-1,signature='',announcedPending=null,historyGroupOpen=false;

  function resolvedCard(question) {
    const id=String(question?.id??''),request=requestOf(question);
    drafts.delete(id);
    const details=el(document,'details','question-card is-resolved');
    details.dataset.questionId=id;
    details.open=expandedIds.has(id);
    details.ontoggle=()=>{if(details.open)expandedIds.add(id);else expandedIds.delete(id);};
    const summary=el(document,'summary','question-summary');
    const promptSnippet=singleLine(request.question??'问题文本不可得',72)||'问题';
    const rawAnswer=answerText(question);
    const reason=question.reason??null;
    const answerPreview=question.status==='answered'
      ? singleLine(rawAnswer,48)
      : singleLine(reason||questionStatusLabels[question.status]||'',40);
    summary.append(statusBadge(question),el(document,'span','question-summary-prompt',promptSnippet));
    if(answerPreview)summary.append(el(document,'span','question-summary-answer','→ '+answerPreview));
    const when=shortTime(question.updated_at??question.created_at??request.deadline_utc);
    if(when)summary.append(el(document,'span','question-summary-time',when));
    details.append(summary);

    const body=el(document,'div','question-body');
    body.append(boundedPre(document,request.question??'问题文本不可得','question-text'));
    body.append(el(document,'p','question-answer','结果：'+rawAnswer+(reason?' · '+String(reason):'')));
    const metaParts=[];
    const deadline=formatLocalTime(question.updated_at??question.created_at??request.deadline_utc);
    if(deadline)metaParts.push(deadline);
    if(id)metaParts.push('ID '+id);
    if(question.answer?.answer_id)metaParts.push('回答 ID '+question.answer.answer_id);
    if(metaParts.length)body.append(el(document,'p','question-meta',metaParts.join(' · ')));
    const raw=el(document,'details','question-raw');
    raw.append(el(document,'summary','','原始 JSON'),boundedPre(document,question,'question-json'));
    body.append(raw);
    details.append(body);
    return details;
  }

  function activeCard(question,currentPending,onPendingTitle) {
    const id=String(question?.id??''),request=requestOf(question),kind=request.kind;
    const article=el(document,'article','question-card');article.dataset.questionId=id;
    const titleId='question-title-'+id;
    article.setAttribute('aria-labelledby',titleId);
    const head=el(document,'div','question-head');
    const titleText=question.status==='needs_input'?'非交互会话需要用户输入':kind==='text'?'需要文本回答':kind==='multi_choice'?'需要多选回答':'需要单选回答';
    const title=el(document,'strong','question-title',titleText);title.id=titleId;
    if(id)title.title='问题 ID：'+id;
    if(question.status==='pending'&&id===currentPending)onPendingTitle(title);
    head.append(title,statusBadge(question));
    article.append(head,boundedPre(document,request.question??'问题文本不可得','question-text'));
    const deadline=formatLocalTime(request.deadline_utc);
    if(deadline)article.append(el(document,'p','question-meta','截止 '+deadline));
    const e=eligibility(state),controls=state.data?.controls??{},stopped=controls.user_stopped===true;
    const busy=state.busy.has('question:'+id);
    const actionable=question.status==='pending'&&id===currentPending&&e.active&&e.settled&&!stopped
      &&controls.budget_exhausted!==true&&controls.needs_review!==true;
    if(question.status!=='pending') {
      drafts.delete(id);
      const reason=question.reason??(question.status==='needs_input'?'non_interactive':null);
      article.append(el(document,'p','question-answer','结果：'+answerText(question)+(reason?' · '+String(reason):'')));
    } else {
      if(!drafts.has(id))drafts.set(id,initialDraft(question));
      const draft=drafts.get(id),options=Array.isArray(request.options)?request.options.slice(0,8):[];
      const fieldset=el(document,'fieldset','question-options');
      fieldset.append(el(document,'legend','',kind==='text'?'输入回答':kind==='multi_choice'?'选择一个或多个选项':'选择一个选项'));
      const optionInputs=[],inputType=kind==='multi_choice'?'checkbox':'radio';
      const text=el(document,'textarea','question-custom-text');text.rows=3;
      text.value=draft.text;text.disabled=!actionable||busy;
      text.setAttribute('aria-label',(kind==='text'?'问题回答文本':'自定义回答文本；输入后不使用选项')+'；最多 8000 UTF-8 字节');
      let customInput=null;
      const sync=()=>{
        for(const input of optionInputs){input.checked=draft.selected.has(input.value)&&draft.mode==='options';input.disabled=!actionable||busy;}
        if(customInput){customInput.checked=draft.mode==='text';customInput.disabled=!actionable||busy;}
        text.disabled=!actionable||busy;
      };
      if(kind!=='text')for(const option of options) {
        const label=el(document,'label','question-option'),input=el(document,'input');
        input.type=inputType;input.name='question-'+id;input.value=String(option?.id??'');
        input.checked=draft.mode==='options'&&draft.selected.has(input.value);
        input.disabled=!actionable||busy;
        input.onchange=()=>{
          if(kind==='single_choice')draft.selected.clear();
          if(input.checked)draft.selected.add(input.value);else draft.selected.delete(input.value);
          if(draft.selected.size){draft.mode='options';draft.text='';text.value='';}
          sync();
        };
        optionInputs.push(input);label.append(input,el(document,'span','question-option-label',String(option?.label??option?.id??'')));
        fieldset.append(label);
      }
      if(kind==='text'||request.allow_text===true) {
        if(kind!=='text') {
          const label=el(document,'label','question-option question-custom-choice');customInput=el(document,'input');
          customInput.type=kind==='multi_choice'?'checkbox':'radio';customInput.name='question-'+id;customInput.value='__custom_text__';
          customInput.checked=draft.mode==='text';customInput.disabled=!actionable||busy;
          customInput.onchange=()=>{draft.mode=customInput.checked||kind==='single_choice'?'text':'options';if(draft.mode==='text')draft.selected.clear();sync();};
          label.append(customInput,el(document,'span','question-option-label','使用自定义文本（不选择选项）'));fieldset.append(label);
        }
        text.oninput=()=>{draft.text=text.value;if(kind!=='text'){draft.mode='text';draft.selected.clear();sync();}};
        fieldset.append(text);
      }
      article.append(fieldset);
      sync();
      const actionBar=el(document,'div','question-actions'),submit=el(document,'button','primary','提交回答'),cancel=el(document,'button','question-cancel','取消问题');
      submit.type='button';cancel.type='button';
      submit.disabled=!actionable||busy||!state.capabilities.has('question.answer');
      cancel.disabled=!actionable||busy||!state.capabilities.has('question.cancel');
      submit.setAttribute('aria-label','提交当前问题的明确回答');cancel.setAttribute('aria-label','取消当前问题');
      submit.onclick=async()=>{
        let answer;try{answer=normalizeQuestionAnswer(question,draft);}catch(error){status('questions-status',error.message,'is-error');return;}
        const result=await answerQuestion(id,answer);
        if(result?.accepted===true)drafts.delete(id);
      };
      cancel.onclick=async()=>{const result=await cancelQuestion(id);if(result&&typeof result==='object')drafts.delete(id);};
      actionBar.append(submit,cancel);article.append(actionBar);
      if(!actionable)article.append(el(document,'p','hint','当前问题暂不可回答（会话已停止、非当前 Owner 或正在同步）。'));
    }
    const raw=el(document,'details','question-raw');raw.append(el(document,'summary','','原始 JSON'),boundedPre(document,question,'question-json'));
    article.append(raw);return article;
  }

  return function render({autoScroll=true}={}) {
    if(epoch!==state.epoch){
      epoch=state.epoch;drafts.clear();expandedIds.clear();historyGroupOpen=false;
      signature='';announcedPending=null;status('questions-status','');
    }
    const session=state.session,currentPending=state.data?.pending_question_id??state.data?.session?.pending_question_id??null;
    const rawList=state.questions.slice(),fallback=state.data?.pending_question;
    if(currentPending&&!rawList.some(question=>question?.id===currentPending)&&fallback?.id===currentPending)rawList.unshift(fallback);
    const questions=sortQuestionsChronologically(rawList,currentPending);
    const known=new Set(questions.map(question=>question?.id));
    for(const id of drafts.keys())if(!known.has(id))drafts.delete(id);
    for(const id of expandedIds)if(!known.has(id))expandedIds.delete(id);
    const pending=!!session&&questions.some(question=>question?.status==='pending'&&question?.id===currentPending);
    const chip=$('question-chip');chip.hidden=!session;chip.textContent=!session?'':pending?'等待回答':'无待回答问题';
    chip.className='badge status-chip '+(pending?'is-warn':'is-ok');
    chip.title=pending?'有待回答的结构化问题':'无待回答问题';
    const panel=$('questions-panel');panel.hidden=!session||!questions.length;
    const next=JSON.stringify([state.epoch,questions,fallback,currentPending,state.data?.controls,eligibility(state),[...state.busy],[...state.capabilities]]);
    if(next===signature)return;signature=next;
    let scrollTarget=null;
    const resolved=questions.filter(isResolved);
    const active=questions.filter(question=>!isResolved(question));
    const rendered=[];
    if(resolved.length>=HISTORY_GROUP_THRESHOLD){
      const group=el(document,'details','questions-history-group');
      group.open=historyGroupOpen;
      group.ontoggle=()=>{historyGroupOpen=group.open;};
      const latest=resolved[resolved.length-1];
      const latestHint=latest?.status==='answered'?singleLine(answerText(latest),40):'';
      const label='历史提问（'+resolved.length+' 条）'+(latestHint?' · 最近：'+latestHint:'');
      group.append(el(document,'summary','questions-history-summary',label));
      const inner=el(document,'div','questions-history-list');
      inner.append(...resolved.map(resolvedCard));
      group.append(inner);
      rendered.push(group);
    }else{
      rendered.push(...resolved.map(resolvedCard));
    }
    for(const question of active){
      rendered.push(activeCard(question,currentPending,title=>{if(pending)scrollTarget=title;}));
    }
    $('questions-list').replaceChildren(...rendered);
    const pendingId=pending?currentPending:null;
    if(pendingId!==announcedPending){
      announcedPending=pendingId;
      $('questions-announcement').textContent=pendingId?'新的结构化问题需要明确回答；问题卡已显示。':'';
      if(autoScroll&&pendingId&&typeof scrollTarget?.scrollIntoView==='function')scrollTarget.scrollIntoView({block:'start'});
    }
  };
}
