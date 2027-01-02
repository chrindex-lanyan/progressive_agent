import {el,clipped,markdown,boundedPre,codePreview,patchChildren,formatBytes,MAX_CHARS} from './safe.mjs';
import {jobExitCode,jobOutcome} from '../jobs.mjs';
const MESSAGE_PREVIEW_CHARS=64*1024;
import {canRenderPretty,commandOutcome,renderToolPretty,toolResultFailed} from './tool-pretty.mjs';
import {uiIcon} from '../ui-icons.mjs';
import {formatLocalTime,formatDuration} from '../time.mjs';

function transcriptTime(doc,raw) {
  const label=formatLocalTime(raw);
  if(label===null)return null;
  const time=el(doc,'time','',label);
  time.setAttribute('datetime',raw);time.setAttribute('title',raw);
  return time;
}
function sequenceLabel(seq) {
  const valid=typeof seq==='string'?/^[1-9]\d*$/.test(seq):Number.isSafeInteger(seq)&&seq>0;
  return valid?'序号 '+seq:'';
}
function messageTime(doc,item,answer=false) {
  const label=formatLocalTime(item.created_at);
  if(label===null)return null;
  const time=el(doc,'time',answer?'msg-answer-time':'msg-time',label.slice(answer?11:5,16));
  time.setAttribute('datetime',item.created_at);
  time.setAttribute('title',[label,sequenceLabel(item.seq)].filter(Boolean).join(' · '));
  return time;
}
function transcriptStamp(doc,item,kind) {
  const seq=sequenceLabel(item?.seq);
  const time=transcriptTime(doc,item?.created_at);
  if(!seq&&!time)return null;
  const label=[kind,seq].filter(Boolean).join(' · ');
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
  if (origin === 'user') return '用户';
  if (origin === 'operator_verification') return '人工核验';
  if (origin === 'job_completion') return '作业通知';
  if (origin === 'team_message') return '团队消息';
  if (origin === 'team_completion') return '团队完成通知';
  if (origin === 'team_manual_completion') return '团队手动完成通知';
  return typeof origin === 'string' && origin ? clipped(origin, 60) : '未知来源';
}
const SVG_NS='http://www.w3.org/2000/svg';
function svgEl(doc,tag,attrs) {
  const node=typeof doc.createElementNS==='function'?doc.createElementNS(SVG_NS,tag):doc.createElement(tag);
  for(const [k,v] of Object.entries(attrs))node.setAttribute(k,String(v));
  return node;
}
function copyIcon(doc,copied) {
  const svg=svgEl(doc,'svg',{class:'ui-icon msg-copy-icon',viewBox:'0 0 16 16','aria-hidden':'true'});
  if(copied)svg.append(svgEl(doc,'path',{d:'M3.2 8.4 6.5 11.7 12.8 4.8'}));
  else svg.append(
    svgEl(doc,'rect',{x:5.5,y:5.5,width:8,height:8,rx:1.5}),
    svgEl(doc,'path',{d:'M10.5 5.5V3.75A1.25 1.25 0 0 0 9.25 2.5H3.75A1.25 1.25 0 0 0 2.5 3.75v5.5A1.25 1.25 0 0 0 3.75 10.5H5.5'}),
  );
  return svg;
}
export async function copyPlainText(doc,value) {
  const text=typeof value==='string'?value:String(value??'');
  const view=doc?.defaultView;
  const clip=view?view.navigator?.clipboard:globalThis.navigator?.clipboard;
  if(typeof clip?.writeText==='function') {
    try{await clip.writeText(text);return true;}catch{}
  }
  try{
    const host=doc?.body??doc?.documentElement;
    if(!host)return false;
    const active=doc.activeElement;
    const area=doc.createElement('textarea');
    area.value=text;
    area.setAttribute('readonly','');
    area.setAttribute('aria-hidden','true');
    area.setAttribute('tabindex','-1');
    if(area.style){
      area.style.position='fixed';
      area.style.top='0';
      area.style.left='-9999px';
      area.style.opacity='0';
    }
    host.append(area);
    try{
      area.focus?.({preventScroll:true});
      area.select?.();
      area.setSelectionRange?.(0,text.length);
      return !!doc.execCommand?.('copy');
    }finally{
      area.remove?.();
      active?.focus?.({preventScroll:true});
    }
  }catch{return false;}
}
export function messageCopyButton(doc,text,{role,clippedBody}={}) {
  const idleTitle=clippedBody?'复制当前预览正文':role==='assistant'?'复制回答':'复制消息';
  return copyTextButton(doc,text,idleTitle);
}
export function copyTextButton(doc,text,idleTitle) {
  const btn=el(doc,'button','msg-copy-btn');
  btn.type='button';
  btn.dataset.copyState='idle';
  btn.setAttribute('aria-label',idleTitle);
  btn.setAttribute('title',idleTitle);
  btn.append(copyIcon(doc,false));
  let resetTimer=null,attempt=0;
  const setState=(state,ariaLabel,copied)=>{
    btn.dataset.copyState=state;
    btn.setAttribute('aria-label',ariaLabel);
    btn.setAttribute('title',ariaLabel);
    btn.replaceChildren(copyIcon(doc,copied));
  };
  btn.onclick=async event=>{
    event?.stopPropagation?.();
    const id=++attempt;
    const ok=await copyPlainText(doc,text);
    if(id!==attempt||btn.isConnected===false)return;
    if(resetTimer)clearTimeout(resetTimer);
    setState(ok?'copied':'failed',ok?'已复制到剪贴板':'复制失败',ok);
    resetTimer=setTimeout(()=>{
      resetTimer=null;
      if(id!==attempt||btn.isConnected===false)return;
      setState('idle',idleTitle,false);
    },ok?1600:2000);
    resetTimer?.unref?.();
  };
  return btn;
}
const messageRoleLabels={assistant:'助手',user:'用户',system:'系统',unknown:'未知角色'};
// Team notices carry a fixed, harness-built JSON payload. Version/kind fields
// are format discriminators and status/error/summary are the outcome, so they
// render in dedicated sections instead of the envelope table.
const noticeTechnicalFields=new Set(['kind','notice_version','manual_notice_version','producer']);
const noticeOutcomeFields=new Set(['status','error_kind','error_code','error_kind_truncated','error_code_truncated','summary','untrusted_summary','untrusted_report','untrusted_report_truncated','untrusted_report_preview']);
function noticeObject(value,origin) {
  if(typeof value!=='string'||!value.trim())return null;
  let parsed;
  try{parsed=JSON.parse(value);}catch{return null;}
  if(!parsed||typeof parsed!=='object'||Array.isArray(parsed))return null;
  // Only the payload a given injection origin actually produces is rendered
  // as a structured notice; member text or job JSON cannot impersonate one.
  if(origin==='team_message'){
    if(parsed.kind!=='member_message_completion')return null;
    return parsed;
  }
  if(origin==='team_completion')return Number.isInteger(parsed.notice_version)?parsed:null;
  if(origin==='team_manual_completion')return Number.isInteger(parsed.manual_notice_version)?parsed:null;
  if(origin==='job_completion')return typeof parsed.job_id==='string'&&typeof parsed.status==='string'?parsed:null;
  return null;
}
// The notice body mirrors the tool card's readable view: labelled sections,
// key/value rows and an explicit raw-JSON switch.
function noticeChip(doc,text,tone='') {
  return el(doc,'span','tool-pretty-chip'+(tone?' '+tone:''),text);
}
function noticeSection(doc,parent,label,chips=[]) {
  const bar=el(doc,'div','tool-pretty-section-head');
  bar.append(el(doc,'span','tool-pretty-label',label),...chips);
  parent.append(bar);
}
function noticeKv(doc,parent,obj) {
  const entries=Object.entries(obj);
  if(!entries.length)return;
  const dl=el(doc,'dl','tool-pretty-kv');
  for(const [key,value] of entries){
    const row=el(doc,'div','tool-pretty-kv-row');
    row.append(el(doc,'dt','',key));
    const dd=el(doc,'dd');
    if(value===null||value===undefined)dd.textContent='null';
    else if(typeof value==='boolean'||typeof value==='number')dd.textContent=String(value);
    else if(typeof value==='string'){
      if(value.includes('\n')||value.length>140)dd.append(boundedPre(doc,value,'tool-pretty-pre'));
      else dd.textContent=value;
    }else{
      const pre=codePreview(doc,value,'json');
      pre.className=(pre.className?pre.className+' ':'')+'tool-pretty-pre';
      dd.append(pre);
    }
    row.append(dd);dl.append(row);
  }
  parent.append(dl);
}
function noticePretty(doc,parsed,origin) {
  const box=el(doc,'div','tool-card-pretty system-notice-pretty');
  if(origin==='job_completion'){
    const {label,tone}=jobOutcome(parsed),exit=jobExitCode(parsed);
    const unknown=tone==='is-ok'&&exit===null&&parsed.result?.business_success!==true;
    const chips=[unknown?noticeChip(doc,'已结束，命令结果未知'):noticeChip(doc,label,tone)];
    if(exit!==null)chips.push(noticeChip(doc,'退出码 '+exit));
    if(Number.isSafeInteger(parsed.result?.signal))chips.push(noticeChip(doc,'信号 '+parsed.result.signal));
    if(Number.isSafeInteger(parsed.output_bytes))chips.push(noticeChip(doc,parsed.output_bytes?formatBytes(parsed.output_bytes):'未记录输出'));
    if(parsed.output_truncated===true)chips.push(noticeChip(doc,'已截断','is-warn'));
    noticeSection(doc,box,'作业结果',chips);
    noticeKv(doc,box,{'作业 ID':parsed.job_id});
    return box;
  }
  const envelope=Object.fromEntries(Object.entries(parsed)
    .filter(([key])=>!noticeTechnicalFields.has(key)&&!noticeOutcomeFields.has(key)));
  if(Object.keys(envelope).length){noticeSection(doc,box,'通知');noticeKv(doc,box,envelope);}
  const status=typeof parsed.status==='string'?parsed.status:'';
  const errorKind=typeof parsed.error_kind==='string'?parsed.error_kind:'';
  const errorCode=typeof parsed.error_code==='string'?parsed.error_code:'';
  if(status) {
    const tone=status==='completed'?'is-ok':status==='failed'?'is-error':'is-warn';
    const label=status==='completed'?'已完成':status==='failed'?'失败':status;
    noticeSection(doc,box,'结果',[noticeChip(doc,label,tone)]);
  }
  if(errorKind||errorCode) {
    const chips=[];
    if(errorCode)chips.push(noticeChip(doc,errorCode,'is-error'));
    if(errorKind&&errorKind!==errorCode)chips.push(noticeChip(doc,errorKind));
    if(parsed.error_code_truncated===true||parsed.error_kind_truncated===true) {
      chips.push(noticeChip(doc,'已截断','is-warn'));
    }
    noticeSection(doc,box,'错误',chips);
  }
  const summary=typeof parsed.untrusted_summary==='string'?parsed.untrusted_summary
    :typeof parsed.summary==='string'?parsed.summary:'';
  if(summary.trim()) {
    noticeSection(doc,box,'成员摘要');
    const body=el(doc,'div','system-notice-summary markdown');
    body.append(markdown(doc,summary));
    box.append(body);
  }
  const report=typeof parsed.untrusted_report==='string'?parsed.untrusted_report:'';
  if(report.trim()) {
    const preview=parsed.untrusted_report_preview===true;
    noticeSection(doc,box,'完整报告',preview?[noticeChip(doc,'预览（完整报告见成员运行详情）','is-warn')]
      :parsed.untrusted_report_truncated===true?[noticeChip(doc,'已截断','is-warn')]:[]);
    // A new member notice can carry only the report. Show its opening once,
    // keeping the rest lazy and treating the report as plain text.
    let excerptNode=null;
    if(!summary.trim()&&parsed.kind==='member_message_completion'){
      const excerpt=report.match(/^.{1,1024}/su)?.[0]??'';
      excerptNode=el(doc,'pre','tool-pretty-pre',excerpt);
      box.append(excerptNode);
      if(excerpt===report)return box;
    }
    const details=el(doc,'details','system-notice-report');
    const label='展开完整报告（'+report.length+' 字符）';
    const toggle=el(doc,'summary','',label);
    const pre=el(doc,'pre','tool-pretty-pre system-notice-report-body','');
    let loaded=false;
    const load=()=>{
      if(excerptNode)excerptNode.hidden=details.open;
      if(!details.open||loaded)return;
      loaded=true;
      // Render the untrusted report only as inert plain text, and only after
      // the user explicitly opens the notice.
      pre.textContent=report;
    };
    details.addEventListener?.('toggle',load);
    details.append(toggle,pre);
    box.append(details);
  }
  return box;
}
function noticeView(doc,value,parsed,body,bar,origin) {
  const toggle=el(doc,'button','tool-raw-toggle');
  toggle.type='button';
  toggle.textContent='原始 JSON';
  toggle.setAttribute('aria-pressed','false');
  toggle.setAttribute('title','切换可读视图与原始 JSON');
  const pretty=noticePretty(doc,parsed,origin);
  const raw=boundedPre(doc,value,'tool-pretty-pre system-notice-raw');
  raw.hidden=true;
  toggle.onclick=event=>{
    event?.stopPropagation?.();
    const showRaw=raw.hidden;
    raw.hidden=!showRaw;
    pretty.hidden=showRaw;
    toggle.textContent=showRaw?'可读视图':'原始 JSON';
    toggle.setAttribute('aria-pressed',String(showRaw));
  };
  bar.append(toggle);
  body.append(pretty,raw);
}
function reasoningDetails(doc,item,options,{roleLabel,sourceBadge=null,stamp}) {
  const message=item.message??{};
  const reasoning=reasoningText(message.reasoning_content);
  const canExpand=!!options?.expandTranscript;
  const largeThinking=canExpand&&item.thinking_truncated===true;
  if(!reasoning&&!largeThinking)return null;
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
  return details;
}
// The same thinking disclosure messageNode owns, exposed so a turn can place
// the final answer's reasoning inside its work history and keep the answer
// itself outside the fold.
export function messageReasoningNode(doc,item,options) {
  const message=item?.message??{};
  const reminderLabel={'progress.reminder':'进展提醒','kb.wrapup.reminder':'资料整理提醒','goal.round':'目标续跑','team.mode.changed':'团队工具变更'}[item?.type];
  const injectionOrigin=typeof item?.injection?.origin==='string'?item.injection.origin:'';
  const machineNotice=!!injectionOrigin&&injectionOrigin!=='user';
  const role=(reminderLabel||machineNotice)?'system':['assistant','user','tool','system'].includes(message.role)?message.role:'unknown';
  if(role!=='assistant')return null;
  const stamp=transcriptStamp(doc,item);
  return reasoningDetails(doc,item,options,{roleLabel:messageRoleLabels.assistant,stamp});
}
export function userMessageBody(doc,value,{eventId=null,truncated=false,expandTranscript=null,cls='message-text'}={}) {
  const text=clipped(value);
  const lazy=truncated&&expandTranscript;
  if(!lazy&&text.length<=200&&text.split(/\r\n?|\n/,5).length<=4)return boundedPre(doc,text,cls);
  const fold=el(doc,'details','user-message-fold'+(lazy?' transcript-long-body':''));
  if(eventId!=null)fold.dataset.foldKey=JSON.stringify([eventId,'body']);
  const summary=el(doc,'summary');
  const preview=text.slice(0,512).split(/\r\n?|\n/,4).join('\n');
  summary.append(el(doc,'span','user-message-preview',preview),
    el(doc,'span','user-message-expand',truncated&&!lazy?'展开预览':'展开全文'),el(doc,'span','user-message-collapse','收起'));
  const body=lazy?el(doc,'pre','transcript-expanded-text'):boundedPre(doc,text,cls);
  fold.append(summary,body);
  body.setAttribute('tabindex','0');body.setAttribute('aria-label','消息正文');
  if(lazy)expandTranscript(doc,fold,body,{event_id:eventId,section:'body'});
  return fold;
}

export function messageNode(doc,item,options) {
  const message=item.message??{};
  const reminderLabel={'progress.reminder':'进展提醒','kb.wrapup.reminder':'资料整理提醒','goal.round':'目标续跑','team.mode.changed':'团队工具变更'}[item.type];
  const injectionOrigin=typeof item.injection?.origin==='string'?item.injection.origin:'';
  const machineNotice=!!injectionOrigin&&injectionOrigin!=='user';
  const role=(reminderLabel||machineNotice)?'system':['assistant','user','tool','system'].includes(message.role)?message.role:'unknown';
  const value=typeof item.display_content==='string'?item.display_content:message.content??'';
  const reasoning=role==='assistant'?reasoningText(message.reasoning_content):'';
  if(role==='tool')return toolCard(doc,{result:item},options);
  const canExpand=!!options?.expandTranscript;
  const bodyClipped=(message.role==='user'&&typeof item.display_content==='string'?item.display_truncated:item.body_truncated)===true;
  const largeThinking=role==='assistant'&&canExpand&&item.thinking_truncated===true;
  const hasReasoning=!options?.omitReasoning&&role==='assistant'&&!!(reasoning||largeThinking);
  if(role==='assistant'&&!hasReasoning&&typeof value==='string'&&!value.trim()&&!(canExpand&&item.body_truncated===true))return null;
  const copyableText=(role==='user'||role==='assistant')&&typeof value==='string'&&value.trim().length>0?value:null;
  const article=el(doc,'article','msg-row msg-'+role+(machineNotice?' msg-notice':'')+(hasReasoning?' has-reasoning':'')); article.dataset.eventId=item.event_id;
  const roleLabel=reminderLabel??(machineNotice?inputOriginLabel(injectionOrigin):messageRoleLabels[role]);
  // Collapsed notices stay compact: record sequence and time belong to the
  // expanded body, matching the tool card's meta row.
  const stamp=hasReasoning||machineNotice?transcriptStamp(doc,item,machineNotice?'通知记录':undefined):null;
  let sourceBadge=null;
  if(injectionOrigin) {
    article.setAttribute('data-input-origin',injectionOrigin);
    if(machineNotice) {
      sourceBadge=el(doc,'span','badge source','系统通知');
      sourceBadge.setAttribute('title',injectionOrigin==='operator_verification'
        ?'系统通知（非用户指令）':'系统通知（非用户指令，只读）');
    }
  }
  let noticeFold=null;
  if(hasReasoning) {
    article.append(reasoningDetails(doc,item,options,{roleLabel,sourceBadge,stamp}));
  }else if(machineNotice) {
    noticeFold=el(doc,'details','system-notice-fold');
    noticeFold.dataset.foldKey=JSON.stringify([item.event_id,'notice']);
    const head=el(doc,'summary','msg-head system-notice-head');
    head.append(el(doc,'strong','',roleLabel));
    if(sourceBadge)head.append(sourceBadge);
    const chevron=el(doc,'span','system-notice-chevron');
    chevron.setAttribute('aria-hidden','true');
    head.append(chevron);
    noticeFold.append(head);
    article.append(noticeFold);
  }else {
    const head=el(doc,'div','msg-head'); head.append(el(doc,'strong','',roleLabel));
    const elapsed=role==='assistant'?durationBadge(doc,item.request_duration_ms,'模型请求耗时'):null;
    if(elapsed)head.append(elapsed);
    if(role!=='assistant'||!copyableText){
      const time=messageTime(doc,item);
      if(time)head.append(time);
      else if(sequenceLabel(item.seq))head.title=sequenceLabel(item.seq);
    }
    if(sourceBadge)head.append(sourceBadge);
    if(role==='user'&&copyableText)head.append(messageCopyButton(doc,copyableText,{role,clippedBody:bodyClipped}));
    article.append(head);
  }
  let bodyHost=noticeFold??article;
  const parsedNotice=machineNotice?noticeObject(value,injectionOrigin):null;
  let noticeBody=null;
  if(machineNotice){
    noticeBody=el(doc,'div','tool-card-content system-notice-body');
    // Same meta row as the tool card: plain record text plus the JSON switch.
    const bar=el(doc,'div','msg-head tool-card-meta system-notice-toolbar');
    if(stamp)bar.append(stamp);
    if(stamp||parsedNotice)noticeBody.append(bar);
    if(parsedNotice)noticeView(doc,value,parsedNotice,noticeBody,bar,injectionOrigin);
    bodyHost=noticeBody;
  }
  if(!parsedNotice){
    if(role==='user'){
      bodyHost.append(userMessageBody(doc,value,{eventId:item.event_id,truncated:bodyClipped,expandTranscript:options?.expandTranscript}));
    }else if(canExpand&&bodyClipped){
      const fold=el(doc,'details','transcript-long-body'),body=el(doc,'pre','transcript-expanded-text');
      fold.dataset.foldKey=JSON.stringify([item.event_id,'body']);
      body.setAttribute('tabindex','0');body.setAttribute('aria-label','消息正文，可滚动');
      if(typeof value==='string'&&value)bodyHost.append(boundedPre(doc,clipped(value,MESSAGE_PREVIEW_CHARS),'message-text'));
      fold.append(el(doc,'summary','','展开正文（按需读取）'),body);
      options.expandTranscript(doc,fold,body,{event_id:item.event_id,section:'body'});bodyHost.append(fold);
    }else if(role!=='assistant'||value)bodyHost.append(role==='assistant'?markdown(doc,value,options):boundedPre(doc,value,'message-text'));
  }
  if(noticeBody)noticeFold.append(noticeBody);
  if(role==='assistant'&&copyableText){
    const actions=el(doc,'div','msg-actions');
    actions.append(messageCopyButton(doc,copyableText,{role,clippedBody:bodyClipped}));
    if(options?.forkSession&&item.type==='model.response'&&item.event_id&&!message.tool_calls?.length){
      const fork=el(doc,'button','msg-fork-btn');
      fork.type='button';
      fork.setAttribute('aria-label','从此处新建分支会话');
      fork.setAttribute('title','从此处新建分支会话');
      fork.append(uiIcon(doc,'fork'));
      fork.onclick=async()=>{
        if(fork.disabled)return;
        fork.disabled=true;
        try{await options.forkSession(item.event_id);}
        finally{fork.disabled=false;}
      };
      actions.append(fork);
    }
    const time=messageTime(doc,item,true);
    if(time)actions.append(time);
    else actions.title=sequenceLabel(item.seq);
    article.append(actions);
  }
  if(role==='user'&&options?.imageNodes)article.append(...options.imageNodes(doc,item.images));
  if(role==='user'&&options?.documentNodes)article.append(...options.documentNodes(doc,item));
  if(item.truncated||item.display_truncated)(noticeFold??article).append(el(doc,'p','hint',canExpand&&(bodyClipped||largeThinking)
    ?'预览已截断，展开可滚动加载':'预览已截断，可导出查看全文'));
  if(noticeFold)article.onclick=event=>{
    if(event?.target?.closest?.('summary,button,a,input,select,textarea'))return;
    if(!noticeFold.open)noticeFold.open=true;
  };
  return article;
}
const toolLabels=new Map([
  ['file_search','查找文件中的匹配项'],['file_glob','按模式查找文件'],['file_list','列出目录'],
  ['git_diff','查看 Git 差异'],
  ['file_read','读取文件'],['file_write','写入文件'],['file_edit','编辑文件'],
  ['command_execute','运行命令'],['job_start','启动后台作业'],['job_read','读取作业输出'],
  ['web_search','搜索网页'],['web_fetch','读取网页'],['web_read','读取网页'],['web_extract','提取网页正文'],
  ['plugin_browser__browser','操作浏览器'],
  ['context_search','搜索会话上下文'],['history_search','搜索历史记录'],
  ['history_shared_context_open','申请读取另一工作区的会话'],['history_shared_context_get','读取已授权的会话正文'],
  ['task_plan_get','查看任务计划'],
  ['task_plan_set','更新任务计划'],
  ['auto_continue','自动续跑'],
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
  ['team_spawn','派发子智能体'],
  ['team_message','发送团队消息'],
  ['team_wait','等待团队成员'],
  ['team_archive','归档团队成员'],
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
  let label=toolLabels.get(key);
  if(!label&&name.startsWith('mcp__')){
    const rest=name.slice(5),sep=rest.indexOf('__');
    label=sep>0?'MCP（'+rest.slice(0,sep)+'）：'+rest.slice(sep+2):'MCP：'+rest;
  }
  if(!label)label=name?'调用 '+name:'工具调用';
  // File tools keep the path in the collapsed header so readers can identify
  // the target without opening the call. CSS owns truncation; the full value
  // stays in the title attribute for hover/accessibility.
  const filePath=['file_read','file_write','file_edit'].includes(key)?titlePart(args?.path,512):'';
  if(filePath)return (description?description+' · ':'')+label+'：'+filePath;
  if(description)return opaque?label+'：'+description:description;
  // V2 can hide raw queries and command arguments, but safe workspace targets
  // (directories, skill ids and document paths) still make the card identifiable.
  const targetFields={
    file_list:'path',root_file_list:'path',ssh_list:'path',git_diff:'path',
    root_file_read:'path',root_file_write:'path',root_file_edit:'path',
    ssh_read:'path',ssh_write:'path',
    document_inspect:'path',document_write:'path',root_document_inspect:'path',
    image_read:'path',root_image_read:'path',skill_read:'id',
  };
  const targetField=targetFields[key];
  const target=targetField?titlePart(args?.[targetField],512):'';
  if(target)return label+'：'+target;
  if(optional)return label;
  const query=titlePart(args?.query);
  if(key==='file_search'&&query)return '查找文件中的「'+query+'」匹配项';
  const subject=key==='file_glob'?titlePart(args?.pattern):key.startsWith('file_')?titlePart(args?.path):'';
  return subject?label+'：'+subject:label;
}
export const TURN_LIVE_TAIL=3;
function isPendingToolEntry(entry){
  return !!entry?.row?.call&&!entry?.row?.result;
}
export function selectLiveTailRange(entries,limit=TURN_LIVE_TAIL){
  const total=Array.isArray(entries)?entries.length:0;
  if(limit<=0||total===0)return {start:total,end:total};
  if(total<=limit)return {start:0,end:total};
  // Track the active execution frontier: the latest non-pending entry (model
  // response, notice, or completed tool result) plus at most one immediately
  // following pending tool call so multi-tool batches show executing/completed
  // steps rather than unstarted calls at the end of the batch.
  let lastActive=-1;
  for(let i=total-1;i>=0;i--){
    if(!isPendingToolEntry(entries[i])){lastActive=i;break;}
  }
  let end;
  if(lastActive<0)end=Math.min(total,limit);
  else if(lastActive<total-1&&isPendingToolEntry(entries[lastActive+1]))end=Math.max(limit,lastActive+2);
  else end=total;
  end=Math.min(total,end);
  return {start:Math.max(0,end-limit),end};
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
function paintToolContent(content,{doc,call,args,resultValue,hasResult,outcome,stamps,callKey,resultKey,callParams,resultParams}) {
  const oldMeta=[...content.children].find(child=>child.className==='msg-head tool-card-meta');
  const oldToggle=[...oldMeta?.children??[]].find(child=>child.className==='tool-raw-toggle')??null;
  const oldBoxes=new Map([...content.children]
    .filter(child=>child.dataset?.toolPart)
    .map(child=>[child.dataset.toolKey,child]));
  const callLazy=resultParams?null:callParams;
  const callBox=call?prepareToolBox(doc,oldBoxes.get(callKey),'调用参数',args,callLazy,'call',callKey):null;
  const resultBox=hasResult?prepareToolBox(doc,oldBoxes.get(resultKey),'结果',resultValue,resultParams,'result',resultKey):null;
  const unknown=outcome?.unknown;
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
    const pretty=renderToolPretty(doc,{call,args,resultValue,hasResult,callLazy:!!callLazy,resultLazy:!!resultParams,unknown:hasResult?unknown:null,interruption:outcome?.interruption});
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
function toolDisclosure(doc,{call,args,resultValue,hasResult,outcome,stamps,expand,key,open,callParams,resultParams,callKey,resultKey}) {
  const details=el(doc,'details','tool-fold tool-card-fold');
  details.dataset.foldKey=key;
  const summary=el(doc,'summary','fold-icon');
  summary.setAttribute('title','展开或收起工具调用详情');
  summary.setAttribute('aria-label','工具调用详情');
  const content=el(doc,'div','tool-card-content');
  const lazyBox=paintToolContent(content,{doc,call,args,resultValue,hasResult,outcome,stamps,callKey,resultKey,callParams,resultParams});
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
  label.title=title;
  const controls=previous?.children[1]??el(doc,'div','tool-card-controls');
  controls.setAttribute('role','group');controls.setAttribute('aria-label','工具调用详情');
  // The call inherits the persisted response that contains it, not an inferred start time.
  const stamps=[transcriptStamp(doc,source,'调用记录'),transcriptStamp(doc,result,'结果记录')].filter(Boolean);
  const summaryMeta=result
    ?durationBadge(doc,result.duration_ms,'工具耗时')
    :el(doc,'span','card-duration is-pending','等待结果');
  node.dataset.eventId=result?.event_id??source?.event_id;
  const expand=options?.expandTranscript;
  const callParams=expand&&call?.arguments_truncated===true&&source
    ?{event_id:source.event_id,section:'tool_arguments',tool_call_index:index}:null;
  const resultParams=expand&&result?.body_truncated===true?{event_id:result.event_id,section:'body'}:null;
  let resultValue,outcome=null,failed=false;
  if(result){
    const raw=result.display_content??result.message?.content;
    const parsed=jsonOrText(raw);
    failed=result.tool_failed===true||toolResultFailed(call,parsed);
    // Indenting a fully available JSON string can make it exceed the visual
    // character budget. Prefer the complete compact text over another cut.
    resultValue=typeof raw==='string'&&raw.length<=MAX_CHARS&&typeof parsed==='object'&&JSON.stringify(parsed,null,2).length>MAX_CHARS?raw:parsed;
    const effect=options?.toolEffect?.(result.event_id)??result.tool_effect??parsed?.effect;
    if(result.type==='tool.result')outcome=commandOutcome(call,result.job_receipt??result.command_receipt??parsed,effect);
    if(outcome?.tone==='is-error')failed=true;
    if(!outcome&&result.type==='tool.result'&&effect==='unknown'){
      const code=parsed?.result?.code;
      const reason=code==='timeout'?'执行超时':code==='outcome_unknown'?'未取得最终结果'
        :typeof code==='string'&&/^[a-z][a-z0-9_]{0,63}$/.test(code)?code:'';
      const unknown='结果未确认'+(reason?' · '+reason:'');
      const label=code==='timeout'?'超时 · 结果未确认'
        :code==='cancelled'?'取消 · 结果未确认'
        :['plugin_disconnected','remote_disconnected','remote_effect_unknown'].includes(code)?'断连 · 结果未确认'
        :'结果未确认';
      outcome={label,tone:'is-warn',unknown};
    }
  }
  if(failed)node.dataset.toolFailed='true';
  else delete node.dataset.toolFailed;
  const heading=[label];
  if(outcome){
    const badge=el(doc,'span',`badge ${outcome.tone} tool-outcome`,outcome.label);
    if(outcome.title)badge.title=outcome.title;
    heading.push(badge);
  }
  if(outcome&&!outcome.unknown)node.dataset.toolTone=outcome.tone;
  else delete node.dataset.toolTone;
  if(summaryMeta)heading.push(summaryMeta);
  patchChildren(header,heading);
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
    const lazyBox=paintToolContent(oldContent,{doc,call,args,resultValue,hasResult:!!result,outcome,stamps,callKey,resultKey,callParams,resultParams});
    if(lazyParams&&lazyChanged)expand(doc,details,lazyBox,lazyParams);
    details.dataset.foldKey=key;details.dataset.lazyPreview=String(!!lazyParams);details.dataset.lazyParams=lazyKey;
  }else{
    details=toolDisclosure(doc,{call,args,resultValue,hasResult:!!result,outcome,stamps,expand,key,open:oldDetails?.open,callParams,resultParams,callKey,resultKey});
  }
  patchChildren(controls,[details]);
  header.setAttribute?.('role','button');
  header.setAttribute?.('tabindex','0');
  header.setAttribute?.('title','展开或收起工具调用详情');
  header.setAttribute?.('aria-expanded',String(details.open));
  header.onclick=event=>{
    if(event?.target?.closest?.('button,a,input,select,textarea,summary'))return;
    details.open=!details.open;
  };
  header.onkeydown=event=>{
    if(event.key!=='Enter'&&event.key!==' ')return;
    event.preventDefault?.();
    details.open=!details.open;
  };
  details.ontoggle=()=>header.setAttribute?.('aria-expanded',String(details.open));
  const extras=[];
  if(result?.type==='tool.result') {
    const fileReadPath=call?.function?.name==='file.read'||call?.function?.name==='file_read'?args?.path:undefined;
    extras.push(...(options?.artifactNodes?.(doc,result,fileReadPath)??[]));
  }
  if(source?.truncated||result?.truncated||result?.display_truncated)extras.push(el(doc,'small','','预览已截断；完整记录可导出。'));
  // Artifact summaries and truncation notes belong to the tool disclosure:
  // the collapsed card must not leak a second visible summary row.
  let extraHost=[...details.children].find(child=>child.dataset?.toolExtras==='true');
  if(!extraHost){
    extraHost=el(doc,'div','tool-card-extras');
    extraHost.dataset.toolExtras='true';
    details.append(extraHost);
  }
  patchChildren(extraHost,extras);
  extraHost.hidden=extras.length===0;
  patchChildren(node,[header,controls]);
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
export function latestReasoningLine(value) {
  if(typeof value!=='string'||!value.trim())return '';
  const lines=value.replace(/\r\n?/g,'\n').split('\n');
  for(let i=lines.length-1;i>=0;i--){
    const line=lines[i].replace(/\s+/g,' ').trim();
    if(line)return line.length>240?line.slice(-240):line;
  }
  return '';
}
export function syncReasoningSummary(details,summaryNode,text) {
  if(!summaryNode)return;
  const line=typeof text==='string'?text:summaryNode.dataset?.summaryText??'';
  if(summaryNode.dataset)summaryNode.dataset.summaryText=line;
  const visible=!!line&&!details.hidden&&!details.open;
  summaryNode.hidden=!visible;
  if(!visible){
    if(!line&&summaryNode.textContent)summaryNode.textContent='';
    if(summaryNode.dataset)delete summaryNode.dataset.overflow;
    return;
  }
  if(summaryNode.textContent!==line)summaryNode.textContent=line;
  const overflowing=(summaryNode.scrollWidth??0)>(summaryNode.clientWidth??0)+1;
  if(summaryNode.dataset)summaryNode.dataset.overflow=overflowing?'true':'false';
  if(overflowing)summaryNode.scrollLeft=summaryNode.scrollWidth;
}
export function followReasoningOnOpen(details,body,summaryNode=null) {
  details.addEventListener('toggle',()=>{
    if(details.open&&!details.hidden)body.scrollTop=body.scrollHeight;
    if(summaryNode)syncReasoningSummary(details,summaryNode);
  });
}
export function renderPreview(box,reply,thoughtBox,thinking,meta,frame,{summaryNode=null,preferOpen=false}={}) {
  const message=frame?.preview?.message;
  const content=typeof message?.content==='string'?message.content:'';
  const thought=reasoningText(message?.reasoning_content);
  const hasContent=!!content.trim();
  const active=hasContent||!!thought;
  const reasoningOnly=!!thought&&!hasContent;
  box.hidden=!active;
  if(box.dataset)box.dataset.reasoningOnly=String(reasoningOnly);
  reply.hidden=!hasContent;
  thoughtBox.hidden=!thought;
  const key=frame?JSON.stringify([frame.session_id,frame.run_id,frame.step_id,frame.attempt_id]):'';
  const newAttempt=thoughtBox.getAttribute('data-attempt')!==key;
  // Default live thinking to collapsed single-line with trailing summary so fast
  // models do not rapidly pop open and collapse between steps; preserve an explicit
  // user expand preference across steps of the same run via preferOpen.
  if(newAttempt){thoughtBox.setAttribute('data-attempt',key);thoughtBox.open=!!(key&&preferOpen);}
  const changed=thinking.textContent!==thought;
  const follow=!!thought&&thoughtBox.open&&(newAttempt||!changed||thinking.scrollHeight-thinking.scrollTop-thinking.clientHeight<=8);
  if(changed)thinking.textContent=thought;
  if(thought&&follow&&(changed||newAttempt))thinking.scrollTop=thinking.scrollHeight;
  syncReasoningSummary(thoughtBox,summaryNode,thought?latestReasoningLine(thought):'');
  const preview=content?clipped(content):'';
  if(reply.textContent!==preview)reply.textContent=preview;
  const label=hasContent?'实时预览':'';
  if(meta){
    meta.hidden=!label;
    if(meta.textContent!==label)meta.textContent=label;
  }
}
