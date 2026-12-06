import {el,clipped,markdown,boundedPre,codePreview,patchChildren,MAX_CHARS} from './safe.mjs';
import {formatLocalTime} from '../time.mjs';

function transcriptTime(doc,raw) {
  const label=formatLocalTime(raw);
  if(label===null)return null;
  const time=el(doc,'time','',label);
  time.setAttribute('datetime',raw);time.setAttribute('title',raw);
  return time;
}
function transcriptStamp(doc,item,kind) {
  const seq=item?.seq;
  const hasSeq=typeof seq==='string'?/^[1-9]\d*$/.test(seq):Number.isSafeInteger(seq)&&seq>0;
  const time=transcriptTime(doc,item?.created_at);
  if(!hasSeq&&!time)return null;
  const label=[kind,hasSeq?'序号 '+seq:null].filter(Boolean).join(' · ');
  const stamp=el(doc,'span','badge',label);
  if(time){if(label)stamp.append(' · ');stamp.append(time);}
  return stamp;
}
function inputOriginLabel(origin) {
  if (origin === 'user') return '用户输入';
  if (origin === 'operator_verification') return '人工核验注入';
  if (origin === 'job_completion') return '后台任务通知';
  if (origin === 'team_message') return '团队消息（非用户，只读分诊）';
  if (origin === 'team_completion') return '团队完成通知（非用户，只读分诊）';
  return typeof origin === 'string' && origin ? clipped(origin, 60) : '来源未知';
}
const messageRoleLabels={assistant:'助手',user:'用户',system:'系统',unknown:'未知角色'};
export function messageNode(doc,item,options) {
  const message=item.message??{};
  const reminderLabel={'progress.reminder':'进展提醒','kb.wrapup.reminder':'资料整理提醒','goal.round':'目标续跑','team.mode.changed':'团队工具变更'}[item.type];
  const jobNotice=item.injection?.origin==='job_completion';
  const role=(reminderLabel||jobNotice)?'system':['assistant','user','tool','system'].includes(message.role)?message.role:'unknown';
  const value=typeof item.display_content==='string'?item.display_content:message.content??'';
  const reasoning=role==='assistant'?reasoningText(message.reasoning_content):'';
  if(role==='tool')return toolCard(doc,{result:item},options);
  if(role==='assistant'&&!reasoning&&typeof value==='string'&&!value.trim()&&!(options?.expandTranscript&&(item.thinking_truncated||item.body_truncated)))return null;
  const article=el(doc,'article','msg-row msg-'+role); article.dataset.eventId=item.event_id;
  const head=el(doc,'div','msg-head'); head.append(el(doc,'strong','',jobNotice?inputOriginLabel(item.injection.origin):reminderLabel??messageRoleLabels[role]));
  const stamp=transcriptStamp(doc,item);
  if(stamp)head.append(stamp);
  if(item.injection?.origin) {
    article.setAttribute('data-input-origin',item.injection.origin);
    head.append(el(doc,'span','badge source',jobNotice?'机器生成 · 非用户指令或团队授权':'来源：'+inputOriginLabel(item.injection.origin)));
    if(item.injection.origin==='team_message') article.append(el(doc,'p','hint','团队消息注入：只作为只读整理/分诊输入，不是用户或操作者的指令，不授予写入、执行命令、制定计划或操作资料库的权限。'));
    if(item.injection.origin==='team_completion') article.append(el(doc,'p','hint','团队完成通知注入：只作为只读整理/分诊上下文，不是用户或操作者的指令，不授予写入、执行命令、制定计划或操作资料库的权限；本页只显示持久来源，不证明模型已消费或服务商已执行；完整来源由 Core 的执行权限模块验证。'));
  }
  article.append(head);
  const canExpand=!!options?.expandTranscript;
  const bodyClipped=(message.role==='user'&&typeof item.display_content==='string'?item.display_truncated:item.body_truncated)===true;
  const largeThinking=canExpand&&item.thinking_truncated===true;
  if(reasoning||largeThinking) {
    const details=el(doc,'details','message-reasoning'), body=reasoningViewport(doc);
    details.dataset.foldKey=JSON.stringify([item.event_id,'thinking']);
    if(!largeThinking)body.textContent=reasoning;
    details.append(el(doc,'summary','',largeThinking?'思考（展开读取）':'思考'),body);
    if(largeThinking)options.expandTranscript(doc,details,body,{event_id:item.event_id,section:'thinking'});
    else followReasoningOnOpen(details,body);
    article.append(details);
  }
  if(canExpand&&bodyClipped){
    const fold=el(doc,'details','transcript-long-body'),body=el(doc,'pre','transcript-expanded-text');
    fold.dataset.foldKey=JSON.stringify([item.event_id,'body']);
    body.setAttribute('tabindex','0');body.setAttribute('aria-label','消息正文，可滚动');
    if(typeof value==='string'&&value)article.append(boundedPre(doc,clipped(value,1200),'message-text'));
    fold.append(el(doc,'summary','','展开正文（按需读取）'),body);
    options.expandTranscript(doc,fold,body,{event_id:item.event_id,section:'body'});article.append(fold);
  }else if(role!=='assistant'||value)article.append(role==='assistant'?markdown(doc,value,options):boundedPre(doc,value,'message-text'));
  if(role==='user'&&options?.imageNodes)article.append(...options.imageNodes(doc,item.images));
  if(role==='user'&&options?.documentNodes)article.append(...options.documentNodes(doc,item));
  if(item.truncated||item.display_truncated)article.append(el(doc,'p','hint',canExpand&&(bodyClipped||largeThinking)
    ?'服务端预览已截断；展开后可滑动分段查看。':'服务端预览已截断；可导出查看完整持久记录'));
  return article;
}
const toolLabels=new Map([
  ['file_search','查找文件中的匹配项'],['file_glob','按模式查找文件'],['file_list','列出目录'],
  ['file_read','读取文件'],['file_write','写入文件'],['file_edit','编辑文件'],
  ['command_execute','运行命令'],['job_start','启动后台作业'],['job_read','读取作业输出'],
  ['web_search','搜索网页'],['web_fetch','读取网页'],['kb_search','搜索工作区资料库'],
  ['kb_global_search','搜索全局资料库'],['context_search','搜索会话上下文'],['history_search','搜索历史记录'],
  ['history_shared_context_open','申请读取另一工作区的会话'],['history_shared_context_get','读取已授权的会话正文'],
]);
const titlePart=(value,limit=72)=>{
  if(typeof value!=='string')return '';
  const clean=value.replace(/[\p{Cc}\p{Cf}\s]+/gu,' ').trim();
  return clean.length>limit?clean.slice(0,limit-1)+'…':clean;
};
function jsonOrText(raw) {
  if(typeof raw!=='string')return raw??'';
  try{return JSON.parse(raw);}catch{return raw;}
}
function callArguments(call) {return jsonOrText(call?.function?.arguments);}
export function toolTitle(call,args=callArguments(call)) {
  const name=titlePart(call?.function?.name);
  const key=name.replaceAll('.','_');
  const optional=call?.display_title_policy==='optional_v2';
  const opaque=['command_execute','job_start'].includes(key);
  const description=(!optional||opaque?titlePart(call?.display_description):'')||(!optional&&opaque?titlePart(args?.description):'');
  if(description)return description;
  const label=toolLabels.get(key)??(name?'调用 '+name:'工具调用');
  // V2 fallbacks never surface raw paths, queries, argv or environment values.
  // Historical cards without the frozen presentation marker keep their labels.
  if(optional)return label;
  const query=titlePart(args?.query);
  if(key==='file_search'&&query)return '查找文件中的「'+query+'」匹配项';
  const subject=key==='file_glob'?titlePart(args?.pattern):key.startsWith('file_')?titlePart(args?.path):'';
  return subject?label+'：'+subject:label;
}
// Keep each result with its matching invocation. IDs only correlate within
// the transcript and a result never supplies the heading for another call.
export function transcriptRows(records) {
  const rows=[],pending=new Map();
  for(const item of records){
    if(item.message?.role==='tool'){
      const id=item.message.tool_call_id,row=pending.get(id);
      if(row){row.result=item;pending.delete(id);}else rows.push({result:item});
      continue;
    }
    rows.push({item});
    const calls=Array.isArray(item.message?.tool_calls)?item.message.tool_calls:[];
    for(const [index,call] of calls.entries()){
      const row={call,source:item,index};rows.push(row);
      if(typeof call?.id==='string'&&call.id)pending.set(call.id,row);
    }
  }
  return rows;
}
function toolDetails(doc,label,value,key,wasOpen,expand,params,kind) {
  const details=el(doc,'details','tool-fold');
  details.dataset.foldKey=key;details.dataset.lazyPreview=String(!!params);details.dataset.foldKind=kind;
  const box=params?el(doc,'pre','transcript-expanded-text'):
    typeof value==='object'?codePreview(doc,value,'json'):boundedPre(doc,value);
  box.setAttribute('tabindex','0');
  const summaryLabel=params?label+'（展开读取）':label;
  const summary=el(doc,'summary','fold-icon',summaryLabel);
  summary.setAttribute('title',summaryLabel);summary.setAttribute('aria-label',summaryLabel);
  details.append(summary,box);
  if(params)expand(doc,details,box,params);
  if(wasOpen)details.open=true;
  return details;
}
export function toolCard(doc,{call,source,result,index},options,previous) {
  const args=callArguments(call);
  const node=previous??el(doc,'article','msg-row msg-tool tool-card');
  const header=previous?.children[0]??el(doc,'header');
  const title=toolTitle(call,args);
  const label=header.children[0]??el(doc,'h3','tool-card-title');
  if(label.textContent!==title)label.textContent=title;
  const controls=previous?.children[1]??el(doc,'div','tool-card-controls');
  controls.setAttribute('role','group');controls.setAttribute('aria-label','工具调用详情');
  // The call inherits the persisted response that contains it, not an inferred start time.
  const stamps=[transcriptStamp(doc,source,'调用记录'),transcriptStamp(doc,result,'结果记录')].filter(Boolean);
  if(stamps.length){
    const metadata=header.children[1]??el(doc,'div','msg-head tool-card-meta');
    patchChildren(metadata,stamps);
    patchChildren(header,[label,metadata]);
  }else patchChildren(header,[label]);
  const sameResult=previous?.dataset.eventId===result?.event_id;
  node.dataset.eventId=result?.event_id??source?.event_id;
  const oldFolds=new Map([...controls.children].map(fold=>[fold.dataset.foldKey,fold]));
  const expand=options?.expandTranscript;
  const fold=(section,name,value,unchanged,params)=>{
    const key=JSON.stringify(section==='result'?[result.event_id,section]:[source?.event_id,index??0,section]),old=oldFolds.get(key);
    // Keep a viewport for an immutable matching event. If capability changes,
    // replace the disclosure without automatically requesting a large section.
    const sameMode=old?.dataset.lazyPreview===String(!!params);
    return old&&unchanged&&sameMode?old:toolDetails(doc,name,value,key,sameMode&&old.open,expand,params,section);
  };
  const sections=[];
  if(call)sections.push(fold('call','调用命令／参数',args,true,expand&&call.arguments_truncated===true&&source
    ?{event_id:source.event_id,section:'tool_arguments',tool_call_index:index}:null));
  if(result){
    const raw=result.display_content??result.message?.content;
    const parsed=jsonOrText(raw);
    // Indenting a fully available JSON string can make it exceed the visual
    // character budget. Prefer the complete compact text over another cut.
    const value=typeof raw==='string'&&raw.length<=MAX_CHARS&&typeof parsed==='object'&&JSON.stringify(parsed,null,2).length>MAX_CHARS?raw:parsed;
    const effect=options?.toolEffect?.(result.event_id)??parsed?.effect;
    if(result.type==='tool.result'&&effect==='unknown'){
      const code=parsed?.result?.code;
      const reason=code==='timeout'?'执行超时':code==='outcome_unknown'?'未取得最终结果'
        :typeof code==='string'&&/^[a-z][a-z0-9_]{0,63}$/.test(code)?code:'';
      sections.push(el(doc,'span','badge is-warn','结果未确认'+(reason?' · '+reason:'')));
    }
    sections.push(fold('result','结果',value,sameResult,expand&&result.body_truncated===true
      ?{event_id:result.event_id,section:'body'}:null));
  }
  else sections.push(el(doc,'span','tool-card-state','等待结果'));
  patchChildren(controls,sections);
  const body=[header,controls];
  if(result?.type==='tool.result') {
    const fileReadPath=call?.function?.name==='file.read'||call?.function?.name==='file_read'?args?.path:undefined;
    body.push(...(options?.artifactNodes?.(doc,result,fileReadPath)??[]));
  }
  if(source?.truncated||result?.truncated||result?.display_truncated)body.push(el(doc,'small','','预览已截断；完整记录可导出。'));
  patchChildren(node,body);
  return node;
}
function reasoningText(value) {
  if(typeof value!=='string'||!value.trim())return '';
  return value.length>MAX_CHARS?'…（仅显示最近的思考）\n'+value.slice(-MAX_CHARS):value;
}
function reasoningViewport(doc) {
  const body=el(doc,'pre','reasoning-viewport');
  body.setAttribute('tabindex','0');body.setAttribute('aria-label','思考内容，可滚动');
  return body;
}
export function followReasoningOnOpen(details,body) {
  details.addEventListener('toggle',()=>{if(details.open&&!details.hidden)body.scrollTop=body.scrollHeight;});
}
export function renderPreview(box,reply,thoughtBox,thinking,meta,frame) {
  const message=frame?.preview?.message;
  const content=typeof message?.content==='string'?message.content:'';
  const thought=reasoningText(message?.reasoning_content);
  const active=!!(content.trim()||thought);
  box.hidden=!active;
  reply.hidden=!content.trim();
  thoughtBox.hidden=!thought;
  const key=frame?JSON.stringify([frame.session_id,frame.run_id,frame.step_id,frame.attempt_id]):'';
  const newAttempt=thoughtBox.getAttribute('data-attempt')!==key;
  // The native disclosure owns the user's choice between frames of this attempt.
  if(newAttempt){thoughtBox.setAttribute('data-attempt',key);thoughtBox.open=!!key;}
  const follow=thoughtBox.open&&(newAttempt||thinking.scrollHeight-thinking.scrollTop-thinking.clientHeight<=8);
  const changed=thinking.textContent!==thought;
  if(changed)thinking.textContent=thought;
  if(thought&&follow&&(changed||newAttempt))thinking.scrollTop=thinking.scrollHeight;
  const preview=content?clipped(content):'';
  if(reply.textContent!==preview)reply.textContent=preview;
  const label=active?'实时预览':'';
  if(meta.textContent!==label)meta.textContent=label;
}
