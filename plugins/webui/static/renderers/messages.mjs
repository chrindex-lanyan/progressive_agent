import {el,clipped,markdown,boundedPre,codePreview,patchChildren,MAX_CHARS} from './safe.mjs';
import {canRenderPretty,renderToolPretty} from './tool-pretty.mjs';
import {formatLocalTime,formatDuration} from '../time.mjs';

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
function durationBadge(doc,ms,title) {
  const text=formatDuration(ms);
  if(text===null)return null;
  const node=el(doc,'span','card-duration',text);
  if(title)node.setAttribute('title',title);
  return node;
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
  const canExpand=!!options?.expandTranscript;
  const bodyClipped=(message.role==='user'&&typeof item.display_content==='string'?item.display_truncated:item.body_truncated)===true;
  const largeThinking=canExpand&&item.thinking_truncated===true;
  const hasReasoning=!!(reasoning||largeThinking);
  const article=el(doc,'article','msg-row msg-'+role+(hasReasoning?' has-reasoning':'')); article.dataset.eventId=item.event_id;
  const roleLabel=jobNotice?inputOriginLabel(item.injection.origin):reminderLabel??messageRoleLabels[role];
  const stamp=transcriptStamp(doc,item);
  let sourceBadge=null;
  if(item.injection?.origin) {
    article.setAttribute('data-input-origin',item.injection.origin);
    sourceBadge=el(doc,'span','badge source',jobNotice?'机器生成 · 非用户指令或团队授权':'来源：'+inputOriginLabel(item.injection.origin));
    if(item.injection.origin==='team_message') article.append(el(doc,'p','hint','团队消息注入：只作为只读整理/分诊输入，不是用户或操作者的指令，不授予写入、执行命令、制定计划或操作资料库的权限。'));
    if(item.injection.origin==='team_completion') article.append(el(doc,'p','hint','团队完成通知注入：只作为只读整理/分诊上下文，不是用户或操作者的指令，不授予写入、执行命令、制定计划或操作资料库的权限；本页只显示持久来源，不证明模型已消费或服务商已执行；完整来源由 Core 的执行权限模块验证。'));
  }
  if(hasReasoning) {
    const details=el(doc,'details','message-reasoning'), body=reasoningViewport(doc);
    details.dataset.foldKey=JSON.stringify([item.event_id,'thinking']);
    if(!largeThinking)body.textContent=reasoning;
    const summary=el(doc,'summary','reasoning-summary');
    const roleNode=el(doc,'strong','msg-role',roleLabel);
    const keepSelectable=event=>{event.preventDefault();};
    roleNode.onclick=keepSelectable;
    const trigger=el(doc,'span','reasoning-trigger',largeThinking?'思考（展开读取）':'思考');
    summary.append(roleNode,trigger);
    if(sourceBadge) {
      sourceBadge.onclick=keepSelectable;
      summary.append(sourceBadge);
    }
    const elapsed=durationBadge(doc,item.request_duration_ms,'主请求耗时（请求快照至响应落盘）');
    if(elapsed) {
      elapsed.onclick=keepSelectable;
      summary.append(elapsed);
    }
    const foldIcon=el(doc,'span','reasoning-fold-icon');
    foldIcon.setAttribute('aria-hidden','true');
    summary.append(foldIcon);
    if(stamp) {
      const meta=el(doc,'div','msg-head reasoning-meta');
      meta.append(stamp);
      details.append(summary,meta,body);
    }else details.append(summary,body);
    if(largeThinking)options.expandTranscript(doc,details,body,{event_id:item.event_id,section:'thinking'});
    else followReasoningOnOpen(details,body);
    article.append(details);
  }else {
    const head=el(doc,'div','msg-head'); head.append(el(doc,'strong','',roleLabel));
    const elapsed=role==='assistant'?durationBadge(doc,item.request_duration_ms,'主请求耗时（请求快照至响应落盘）'):null;
    if(elapsed)head.append(elapsed);
    if(stamp)head.append(stamp);
    if(sourceBadge)head.append(sourceBadge);
    article.append(head);
  }
  if(canExpand&&bodyClipped){
    const fold=el(doc,'details','transcript-long-body'),body=el(doc,'pre','transcript-expanded-text');
    fold.dataset.foldKey=JSON.stringify([item.event_id,'body']);
    body.setAttribute('tabindex','0');body.setAttribute('aria-label','消息正文，可滚动');
    if(typeof value==='string'&&value)article.append(boundedPre(doc,clipped(value,4000),'message-text'));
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
  ['task_plan_get','查看任务计划'],
  ['task_plan_set','更新任务计划'],
  ['goal_get','查看目标'],
  ['goal_create','创建目标'],
  ['goal_update','更新目标'],
  ['progress_get','查看进展'],
  ['progress_update','更新进展'],
  ['skill_read','读取技能'],
  ['document_capabilities','查看文档能力'],
  ['document_inspect','检查文档'],
  ['document_write','写入文档'],
  ['ssh_sources','查看 SSH 主机'],
  ['ssh_read','读取远程文件'],
  ['ssh_list','列出远程目录'],
  ['ssh_exec','执行远程命令'],
  ['ssh_write','写入远程文件'],
  ['root_sources','查看附加目录'],
  ['root_file_read','读取附加目录文件'],
  ['root_file_list','列出附加目录'],
  ['root_file_glob','按模式查找附加目录'],
  ['root_file_search','搜索附加目录'],
  ['root_file_write','写入附加目录文件'],
  ['root_file_edit','编辑附加目录文件'],
  ['root_command_execute','在附加目录运行命令'],
  ['root_document_inspect','检查附加目录文档'],
  ['root_image_read','读取附加目录图片'],
  ['subagent_run','运行子代理'],
  ['blackboard_get','读取共享板'],
  ['blackboard_put','更新共享板'],
  ['team_member_create','创建团队成员'],
  ['team_message_send','发送团队消息'],
  ['team_member_wait','等待团队成员'],
  ['context_event_get','读取上下文事件'],
  ['history_sources','查看历史来源'],
  ['history_event_get','读取历史事件'],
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
function prepareToolBox(doc,oldBox,label,value,params,part,key) {
  const lazy=!!params;
  let box=oldBox??(lazy?el(doc,'pre','transcript-expanded-text'):
    typeof value==='object'?codePreview(doc,value,'json'):boundedPre(doc,value));
  if(oldBox&&(oldBox.dataset.toolLazy==='true')!==lazy){
    // The same content node can change between bounded preview and lazy
    // viewport when a late result appears. Keep the node (and its focus) while
    // resetting only the presentation owned by the old mode.
    if(lazy){box.className='transcript-expanded-text';box.textContent='';box.hidden=true;}
    else{box.className='';box.textContent=clipped(value);box.hidden=false;box.removeAttribute?.('data-preview-viewport');}
  }
  box.setAttribute('tabindex','0');box.setAttribute('aria-label',label);
  box.dataset.toolPart=part;box.dataset.toolKey=key;box.dataset.toolLazy=String(lazy);
  return box;
}
// Paint the one content surface without replacing the persisted nodes that
// already belong to this card. A late call must slot in beside the result and
// metadata updates must not take the result viewport, scroll offset or focus
// away from the reader.
function syncToolViewMode(content,rawMode,toggleNode=null){
  content.dataset.viewMode=rawMode?'raw':'pretty';
  for(const child of content.children){
    if(child.className==='tool-card-pretty')child.hidden=rawMode;
    else if(child.dataset?.toolPart&&child.dataset.toolLazy!=='true')child.hidden=!rawMode;
    else if(child.className==='badge is-warn'&&child.dataset?.rawOnly==='true')child.hidden=!rawMode;
  }
  const meta=[...content.children].find(child=>child.className==='msg-head tool-card-meta');
  const toggle=toggleNode??[...meta?.children??[]].find(child=>child.className==='tool-raw-toggle');
  if(toggle){
    toggle.textContent=rawMode?'可读视图':'原始 JSON';
    toggle.setAttribute('aria-pressed',String(rawMode));
  }
}
function paintToolContent(content,{doc,call,args,resultValue,hasResult,unknown,stamps,callKey,resultKey,callParams,resultParams}) {
  const oldMeta=[...content.children].find(child=>child.className==='msg-head tool-card-meta');
  const oldToggle=[...oldMeta?.children??[]].find(child=>child.className==='tool-raw-toggle')??null;
  const oldBoxes=new Map([...content.children]
    .filter(child=>child.dataset?.toolPart)
    .map(child=>[child.dataset.toolKey,child]));
  const callLazy=resultParams?null:callParams;
  const callBox=call?prepareToolBox(doc,oldBoxes.get(callKey),'调用参数',args,callLazy,'call',callKey):null;
  const resultBox=hasResult?prepareToolBox(doc,oldBoxes.get(resultKey),'结果',resultValue,resultParams,'result',resultKey):null;
  const prettySupported=canRenderPretty({call,args,resultValue,hasResult,callLazy:!!callLazy,resultLazy:!!resultParams});
  const rawMode=content.dataset.viewMode==='raw';
  const next=[];
  if(stamps?.length||prettySupported){
    const metadata=oldMeta??el(doc,'div','msg-head tool-card-meta');
    const metaChildren=[...(stamps??[])];
    if(prettySupported){
      const toggle=oldToggle??el(doc,'button','tool-raw-toggle');
      toggle.type='button';
      toggle.textContent=rawMode?'可读视图':'原始 JSON';
      toggle.setAttribute('aria-pressed',String(rawMode));
      toggle.setAttribute('title','切换可读视图与原始 JSON');
      toggle.onclick=()=>syncToolViewMode(content,content.dataset.viewMode!=='raw',toggle);
      metaChildren.push(toggle);
    }
    patchChildren(metadata,metaChildren);
    next.push(metadata);
  }
  if(prettySupported){
    const pretty=renderToolPretty(doc,{call,args,resultValue,hasResult,callLazy:!!callLazy,resultLazy:!!resultParams,unknown:hasResult?unknown:null});
    pretty.hidden=rawMode;
    next.push(pretty);
  }
  if(call){
    if(!callLazy)callBox.hidden=prettySupported&&!rawMode;
    next.push(callBox);
    if(callParams&&resultParams)next.push(el(doc,'span','tool-card-note','参数预览已截断，完整参数不可由此展开。'));
  }
  if(hasResult){
    if(unknown){
      const warnBadge=el(doc,'span','badge is-warn',unknown);
      if(prettySupported){warnBadge.dataset.rawOnly='true';warnBadge.hidden=!rawMode;}
      next.push(warnBadge);
    }
    if(!resultParams)resultBox.hidden=prettySupported&&!rawMode;
    next.push(resultBox);
  }
  if(prettySupported)content.dataset.viewMode=rawMode?'raw':'pretty';
  else delete content.dataset.viewMode;
  patchChildren(content,next);
  return resultParams?resultBox:callParams?callBox:null;
}
function toolDisclosure(doc,{call,args,resultValue,hasResult,unknown,stamps,expand,key,open,callParams,resultParams,callKey,resultKey}) {
  const details=el(doc,'details','tool-fold tool-card-fold');
  details.dataset.foldKey=key;
  const summary=el(doc,'summary','fold-icon');
  summary.setAttribute('title','展开或收起工具调用详情');
  summary.setAttribute('aria-label','工具调用详情');
  const content=el(doc,'div','tool-card-content');
  const lazyBox=paintToolContent(content,{doc,call,args,resultValue,hasResult,unknown,stamps,callKey,resultKey,callParams,resultParams});
  details.append(summary,content);
  const lazy=resultParams??callParams;
  details.dataset.lazyPreview=String(!!lazy);
  details.dataset.lazyParams=JSON.stringify(lazy??null);
  if(lazy)expand(doc,details,lazyBox,lazy);
  details.open=open??false;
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
  const summaryMeta=result
    ?durationBadge(doc,result.duration_ms,'执行耗时（tool.started 至 tool.result）')
    :el(doc,'span','card-duration is-pending','等待结果');
  patchChildren(header,summaryMeta?[label,summaryMeta]:[label]);
  node.dataset.eventId=result?.event_id??source?.event_id;
  const expand=options?.expandTranscript;
  const callParams=expand&&call?.arguments_truncated===true&&source
    ?{event_id:source.event_id,section:'tool_arguments',tool_call_index:index}:null;
  const resultParams=expand&&result?.body_truncated===true?{event_id:result.event_id,section:'body'}:null;
  let resultValue,unknown=null;
  if(result){
    const raw=result.display_content??result.message?.content;
    const parsed=jsonOrText(raw);
    // Indenting a fully available JSON string can make it exceed the visual
    // character budget. Prefer the complete compact text over another cut.
    resultValue=typeof raw==='string'&&raw.length<=MAX_CHARS&&typeof parsed==='object'&&JSON.stringify(parsed,null,2).length>MAX_CHARS?raw:parsed;
    const effect=options?.toolEffect?.(result.event_id)??parsed?.effect;
    if(result.type==='tool.result'&&effect==='unknown'){
      const code=parsed?.result?.code;
      const reason=code==='timeout'?'执行超时':code==='outcome_unknown'?'未取得最终结果'
        :typeof code==='string'&&/^[a-z][a-z0-9_]{0,63}$/.test(code)?code:'';
      unknown='结果未确认'+(reason?' · '+reason:'');
    }
  }
  // One disclosure per card. A present result is the stable identity anchor:
  // a late invocation or late outcome metadata updates the same card instead
  // of replacing its result viewport, open state, scroll offset or focus.
  const callKey=JSON.stringify(['call',source?.event_id??null,index??0]);
  const resultKey=result?JSON.stringify(['result',result.event_id]):null;
  const toolId=call?.id??result?.message?.tool_call_id;
  const key=typeof toolId==='string'&&toolId?JSON.stringify(['tool',toolId]):resultKey??callKey;
  const lazyParams=resultParams??callParams;
  const lazyKey=JSON.stringify(lazyParams??null);
  const oldDetails=[...controls.children].find(child=>child.tagName==='DETAILS');
  const oldContent=[...oldDetails?.children??[]].find(child=>child.className==='tool-card-content');
  const oldLazyParams=oldDetails?.dataset.lazyParams;
  const oldLazyPreview=oldDetails?.dataset.lazyPreview==='true';
  const reuse=!!oldContent&&oldDetails.dataset.foldKey===key;
  let details;
  if(reuse){
    details=oldDetails;
    const lazyChanged=oldLazyParams!==lazyKey;
    // Release the old preview before painting any node it owns. A later bind
    // then starts the new section on the same already-open disclosure.
    if(oldLazyPreview&&lazyChanged&&expand)expand(doc,details,null,null);
    const lazyBox=paintToolContent(oldContent,{doc,call,args,resultValue,hasResult:!!result,unknown,stamps,callKey,resultKey,callParams,resultParams});
    if(lazyParams&&lazyChanged)expand(doc,details,lazyBox,lazyParams);
    details.dataset.foldKey=key;details.dataset.lazyPreview=String(!!lazyParams);details.dataset.lazyParams=lazyKey;
  }else{
    details=toolDisclosure(doc,{call,args,resultValue,hasResult:!!result,unknown,stamps,expand,key,open:oldDetails?.open,callParams,resultParams,callKey,resultKey});
  }
  patchChildren(controls,[details]);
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
