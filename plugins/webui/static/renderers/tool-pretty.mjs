// Human-readable expanded views for tool calls & results.
// Strictly DOM-safe (textContent only, never HTML parsing) and rendered ONLY
// inside expanded <details>; collapsed headers stay governed by toolTitle().
import {el,clipped,boundedPre,codePreview,formatBytes} from './safe.mjs';
import {browserErrors} from '../browser-errors.mjs';
import {remoteConnectionErrors} from '../workspace-copy.mjs';
import {jobExitCode,jobOutcome} from '../jobs.mjs';
import {gitGroups,gitStatuses} from './change-diff.mjs';

function isObject(value){
  return !!value&&typeof value==='object'&&!Array.isArray(value);
}
function parseObject(value){
  if(isObject(value))return value;
  if(typeof value==='string'){
    const trimmed=value.trim();
    if(trimmed.startsWith('{')&&trimmed.endsWith('}')){
      try{const parsed=JSON.parse(trimmed);return isObject(parsed)?parsed:null;}catch{return null;}
    }
  }
  return null;
}
function toolKey(call){
  const raw=typeof call?.function?.name==='string'?call.function.name:'';
  return raw.trim().replaceAll('.','_');
}
function extOf(path){
  if(typeof path!=='string')return null;
  const match=/\.([a-z0-9]+)$/i.exec(path.trim());
  return match?match[1].toLowerCase():null;
}
function shellQuote(part){
  const s=String(part??'');
  if(!s)return "''";
  if(/^[A-Za-z0-9_./:=,@+-]+$/.test(s))return s;
  return "'"+s.replaceAll("'","'\\''")+"'";
}
function chip(doc,text,tone=''){
  return el(doc,'span','tool-pretty-chip'+(tone?' '+tone:''),text);
}
const commandTools=new Set(['command_execute','root_command_execute','job_start','job_read','ssh_exec']);

export function toolResultFailed(call,parsed){
  if(!isObject(parsed))return false;
  const {ok,payload}=unwrapResult(parsed);
  if(ok===false)return true;
  return commandTools.has(toolKey(call))&&commandBusinessFailed(payload);
}

function commandBusinessFailed(payload){
  if(typeof payload.business_success==='boolean')return !payload.business_success;
  const exit=payload.exit_code??payload.status_code;
  return (Number.isSafeInteger(exit)&&exit!==0)||
    (Array.isArray(payload.scripts)&&payload.scripts.some(s=>Number.isSafeInteger(s?.exit_code)&&s.exit_code!==0));
}

// A timeout describes the process. The effect describes possible changes left behind.
export function commandOutcome(call,parsed,effect){
  const key=toolKey(call);
  if(!commandTools.has(key))return null;
  const {payload:p}=unwrapResult(parsed);
  if(!p)return null;
  if(key==='job_read'||key==='job_start'||p.code==='job_accepted'){
    const job=p.job??p;
    if(job.status||job.state){
      const outcome=jobOutcome(job);
      if(key!=='job_read'&&outcome.tone==='is-running')return {label:'已受理',tone:'is-running'};
      if(key==='job_read'&&outcome.tone==='is-running')return {...outcome,title:'读取时的作业状态'};
      return outcome;
    }
    if(key==='job_read'&&p.code==='remote_disconnected')return {label:'作业状态未知',tone:'is-warn'};
    if(effect==='unknown')return {label:'执行结果未知',tone:'is-warn'};
    return null;
  }
  const last=Array.isArray(p.scripts)?p.scripts.at(-1):p;
  const code=p.code??(last?.timed_out?'timeout':last?.cancelled?'cancelled':null);
  if(code==='timeout'||code==='cancelled'){
    const timeout=code==='timeout';
    // A completed step's receipt says nothing about a subsequent interrupted command.
    const interrupted=last?.code===code||(timeout?last?.timed_out:last?.cancelled)===true;
    if(!interrupted&&effect!=='unknown'&&(p.not_started?.length||p.has_not_started)){
      return {label:timeout?'批次超时':'批次已取消',tone:timeout?'is-warn':'is-muted',interruption:code};
    }
    const reaped=p.reaped===true||(interrupted&&last.reaped===true);
    if(!reaped&&(effect==='unknown'||interrupted)){
      return {label:timeout?'超时 · 进程状态未知':'取消 · 进程状态未知',tone:'is-error',interruption:code};
    }
    return {label:timeout?'执行超时':'已取消',tone:timeout?'is-warn':'is-muted',interruption:code,
      title:reaped&&effect==='unknown'?'进程已回收，可能留下部分改动，请在重试前核对产物。':null};
  }
  if(effect==='unknown')return {label:'执行结果未知',tone:'is-warn'};
  if(commandBusinessFailed(p)){
    return {label:'执行失败',tone:'is-error'};
  }
  return null;
}

function unwrapResult(raw){
  const obj=parseObject(raw);
  if(!obj)return {obj:null,payload:null,ok:null,error:null,effect:null};
  const effect=typeof obj.effect==='string'?obj.effect:null;
  const ok=typeof obj.ok==='boolean'?obj.ok:(obj.status==='error'||obj.status==='failed'?false:(obj.status==='ok'||obj.status==='completed')?true:null);
  const error=obj.error??(ok===false?obj.result:null);
  const payload=isObject(obj.result)?obj.result:obj;
  return {obj,payload,ok,error,effect};
}
function appendSectionLabel(doc,parent,label,extraChips=[]){
  const bar=el(doc,'div','tool-pretty-section-head');
  bar.append(el(doc,'span','tool-pretty-label',label),...extraChips.filter(Boolean));
  parent.append(bar);
}
function appendErrorCallout(doc,parent,error,fallbackObj){
  if(!error&&fallbackObj?.ok!==false)return false;
  const box=el(doc,'div','tool-pretty-error');
  const code=isObject(error)?error.code:fallbackObj?.code;
  const preflight=error?.preflight;
  const step=Number.isSafeInteger(preflight?.ordinal)&&preflight.ordinal>=0?preflight.ordinal+1:null;
  const message=typeof error==='string'?error
    :isObject(error)?(error.message??error.reason??error.detail??error.error??preflight?.hint??error.hint??'')
    :fallbackObj?.message??'';
  const head=el(doc,'div','tool-pretty-chips');
  head.append(chip(doc,step?'步骤 #'+step+' 预检未通过':'失败','is-error'));
  if(typeof code==='string'&&code)head.append(chip(doc,code));
  box.append(head);
  if(message)box.append(el(doc,'pre','tool-pretty-pre is-stderr',clipped(String(message))));
  parent.append(box);
  return true;
}
function unpackStream(value){
  if(typeof value==='string')return {text:value,truncated:false};
  if(isObject(value)&&typeof value.preview==='string'){
    return {text:value.preview,truncated:value.preview_truncated===true};
  }
  return {text:null,truncated:false};
}
function appendStreamBlock(doc,parent,label,raw,cls=''){
  const {text,truncated}=unpackStream(raw);
  if(typeof text!=='string'||!text.length)return false;
  const chips=[chip(doc,text.split('\n').length+' 行')];
  if(truncated)chips.push(chip(doc,'已截断','is-warn'));
  appendSectionLabel(doc,parent,label,chips);
  parent.append(boundedPre(doc,text,'tool-pretty-pre'+(cls?' '+cls:'')));
  return true;
}
function formatCmdParts(spec){
  const parts=[];
  if(typeof spec?.executor==='string'&&spec.executor)parts.push(shellQuote(spec.executor));
  if(Array.isArray(spec?.argv))parts.push(...spec.argv.map(shellQuote));
  else if(Array.isArray(spec?.args))parts.push(...spec.args.map(shellQuote));
  else if(typeof spec?.command==='string'&&spec.command){
    if(['bash','sh','zsh'].includes(spec.executor))parts.push('-c',shellQuote(spec.command));
    else parts.push(spec.command);
  }
  else if(Array.isArray(spec?.command))parts.push(...spec.command.map(shellQuote));
  return parts;
}
function networkChip(doc,result){
  const network=result?.network;
  if(typeof network?.isolated!=='boolean')return null;
  const boundary=Array.isArray(result.scripts)?result.scripts.at(-1)?.execution_boundary:null;
  if(result.business_success!==false && boundary!=='host_no_os_sandbox')return null;
  let target;
  if(network.execution==='ssh')target=boundary==='host_no_os_sandbox'?'SSH 宿主':'SSH 沙箱';
  else if(network.execution==='local'){
    target='本机';
    if(boundary==='host_no_os_sandbox')target='本机宿主';
    else if(boundary==='bubblewrap_masked_host')target='本机受限宿主';
    else if(typeof boundary==='string'&&boundary.startsWith('bubblewrap_'))target='本机沙箱';
  }else return null;
  return chip(doc,target+' · '+(network.isolated?'网络隔离':'使用宿主网络'));
}
function formatLimit(ms){
  return ms<1000?ms+'ms':(ms/1000)+'s';
}
function renderCommand(doc,parent,key,args,env,interruption){
  const a=parseObject(args),p=env.payload;
  const jobId=p?.job?.id??p?.job?.job_id??p?.job_id??a?.job_id;
  const reqScripts=Array.isArray(a?.scripts)?a.scripts.filter(isObject):
    ['command_execute','job_start'].includes(key)&&typeof a?.executor==='string'?[a]:null;
  const resScripts=Array.isArray(p?.scripts)?p.scripts.filter(isObject):null;
  const receipt=key==='job_read'?p?.job?.result:p;
  const network=networkChip(doc,receipt);
  // Older single-command receipts keep exit_code and streams at the top level.
  if(resScripts?.length||Array.isArray(a?.scripts)||(key==='job_start'&&reqScripts?.length)){
    const topChips=[];
    if(network)topChips.push(network);
    if(typeof jobId==='string'&&jobId)topChips.push(chip(doc,'作业 '+jobId));
    if(typeof p?.status==='string'&&key.startsWith('job_'))topChips.push(chip(doc,p.status));
    const total=resScripts?.[0]?.batch_timeout_ms;
    if(Number.isFinite(total))topChips.push(chip(doc,'总限时 '+formatLimit(total)));
    else if(Number.isFinite(a?.timeout_ms))topChips.push(chip(doc,'请求限时 '+formatLimit(a.timeout_ms)));
    else if(Number.isFinite(a?.timeout_seconds))topChips.push(chip(doc,'请求限时 '+a.timeout_seconds+'s'));
    if(!interruption&&p?.output_complete===false)topChips.push(chip(doc,'输出不完整','is-warn'));
    if(topChips.length){
      const row=el(doc,'div','tool-pretty-chips');row.append(...topChips);parent.append(row);
    }
    if(!interruption||env.error?.message){
      if(env.ok===false)appendErrorCallout(doc,parent,env.error,env.obj);
      else if(p?.business_success===false&&p.code)appendErrorCallout(doc,parent,p,env.obj);
      else if(p?.business_success===false&&typeof p.hint==='string')parent.append(el(doc,'p','hint',clipped(p.hint)));
    }
    const count=Math.max(reqScripts?.length??0,resScripts?.length??0);
    for(let i=0;i<count;i++){
      const req=reqScripts?.[i]??null;
      const res=resScripts?.find(r=>r.ordinal===i)??resScripts?.[i]??null;
      const label=res?.id??req?.id;
      if(count>1||label)appendSectionLabel(doc,parent,`步骤 #${i+1}`+(typeof label==='string'&&label?' · '+label:''));
      const parts=formatCmdParts(req);
      if(parts.length){
        const bar=el(doc,'div','tool-pretty-cmd');
        bar.append(el(doc,'span','tool-pretty-prompt','$'),el(doc,'code','',parts.join(' ')));
        parent.append(bar);
      }
      const sChips=[];
      if(req?.continue_on_error===true&&i+1<count)sChips.push(chip(doc,'非零退出时继续'));
      if(!res&&Array.isArray(p?.not_started)&&p.not_started.some(row=>row?.ordinal===i))sChips.push(chip(doc,'未执行'));
      if(Number.isFinite(res?.timeout_ms)){
        if(res.timeout_ms!==total)sChips.push(chip(doc,'步骤限时 '+formatLimit(res.timeout_ms)));
      }else if(Array.isArray(a?.scripts)&&Number.isFinite(req?.timeout_ms)){
        sChips.push(chip(doc,'步骤请求限时 '+formatLimit(req.timeout_ms)));
      }
      if(typeof req?.cwd==='string'&&req.cwd)sChips.push(chip(doc,'cwd: '+req.cwd));
      if(res?.timed_out===true&&(count>1||!interruption))sChips.push(chip(doc,'已超时','is-warn'));
      if(res?.cancelled===true&&(count>1||!interruption))sChips.push(chip(doc,'已取消','is-warn'));
      if(res?.stdout_truncated||res?.stderr_truncated)sChips.push(chip(doc,'输出已截断','is-warn'));
      const exitCode=Number.isSafeInteger(res?.exit_code)?res.exit_code:null;
      if(exitCode!==null)sChips.push(chip(doc,'exit '+exitCode,exitCode===0?'is-ok':'is-error'));
      if(typeof res?.code==='string'&&res.code&&res.code!==interruption)sChips.push(chip(doc,res.code,'is-warn'));
      if(sChips.length){
        const row=el(doc,'div','tool-pretty-chips');row.append(...sChips);parent.append(row);
      }
      const wroteOut=appendStreamBlock(doc,parent,'stdout',res?.stdout);
      const wroteErr=appendStreamBlock(doc,parent,'stderr',res?.stderr,'is-stderr');
      if(res&&!wroteOut&&!wroteErr&&exitCode!==null){
        parent.append(el(doc,'p','tool-pretty-empty','（无标准输出）'));
      }
    }
    return;
  }
  const cmdParts=formatCmdParts(a);
  if(cmdParts.length){
    const bar=el(doc,'div','tool-pretty-cmd');
    bar.append(el(doc,'span','tool-pretty-prompt','$'),el(doc,'code','',cmdParts.join(' ')));
    parent.append(bar);
  }
  const chips=[];
  if(network)chips.push(network);
  const cwd=a?.cwd??p?.cwd;
  if(typeof cwd==='string'&&cwd)chips.push(chip(doc,'cwd: '+cwd));
  if(typeof a?.host==='string'&&a.host)chips.push(chip(doc,'host: '+a.host));
  if(typeof a?.root_id==='string'&&a.root_id)chips.push(chip(doc,'root: '+a.root_id));
  if(typeof jobId==='string'&&jobId)chips.push(chip(doc,'作业 '+jobId));
  const exitCode=jobExitCode(p?.job??p)??(Number.isSafeInteger(p?.status_code)?p.status_code:null);
  if(exitCode!==null)chips.push(chip(doc,'exit '+exitCode,exitCode===0?'is-ok':'is-error'));
  if(typeof p?.signal==='string'&&p.signal)chips.push(chip(doc,'signal '+p.signal,'is-warn'));
  // job.read timed_out only marks the end of this wait, not a process timeout.
  if(key!=='job_read'&&!interruption&&p?.timed_out===true)chips.push(chip(doc,'已超时','is-warn'));
  if(typeof p?.status==='string'&&key.startsWith('job_'))chips.push(chip(doc,p.status));
  if(key==='job_read'){
    const steps=receipt?.scripts;
    const limit=steps?.[0]?.batch_timeout_ms;
    if(Number.isFinite(limit)){
      const step=steps.length===1?steps[0].timeout_ms:null;
      chips.push(chip(doc,'作业限时 '+formatLimit(Number.isFinite(step)?Math.min(step,limit):limit)));
    }
    const wait=p?.effective?.timeout_ms??a?.timeout_ms;
    if(Number.isFinite(wait)&&wait>0)chips.push(chip(doc,'读取等待上限 '+formatLimit(wait)));
  }else if(Number.isFinite(a?.timeout_ms))chips.push(chip(doc,'请求限时 '+formatLimit(a.timeout_ms)));
  else if(Number.isFinite(a?.timeout_seconds))chips.push(chip(doc,'请求限时 '+a.timeout_seconds+'s'));
  if(p?.truncated===true||p?.stdout_truncated===true||p?.stderr_truncated===true||p?.job?.output_truncated===true||p?.output?.output_truncated===true)chips.push(chip(doc,'输出已截断','is-warn'));
  if(chips.length){
    const row=el(doc,'div','tool-pretty-chips');row.append(...chips);parent.append(row);
  }
  if((!interruption||env.error?.message)&&env.ok===false)appendErrorCallout(doc,parent,env.error,env.obj);
  const jobHint=receipt?.hint??p?.hint;
  if(key==='job_read'&&env.ok!==false&&typeof jobHint==='string'){
    parent.append(el(doc,'p','hint',clipped(jobHint)));
  }
  if(key==='job_read'&&Array.isArray(p?.output?.chunks)){
    for(const stream of ['stdout','stderr']){
      const text=p.output.chunks.filter(c=>c?.stream===stream&&typeof c.text==='string').map(c=>c.text).join('');
      const label=stream==='stderr'?'标准错误':p.job?.request?.source==='ssh'?'合并输出':'标准输出';
      appendStreamBlock(doc,parent,label,text,stream==='stderr'?'is-stderr':'');
    }
    return;
  }
  const wroteOut=appendStreamBlock(doc,parent,'stdout',p?.stdout);
  const wroteErr=appendStreamBlock(doc,parent,'stderr',p?.stderr,'is-stderr');
  const wroteCombined=!wroteOut&&appendStreamBlock(doc,parent,'输出',p?.output??p?.content??p?.text);
  if(p&&!wroteOut&&!wroteErr&&!wroteCombined&&env.ok!==false&&exitCode!==null){
    parent.append(el(doc,'p','tool-pretty-empty','（无标准输出）'));
  }
}
function renderFileRead(doc,parent,args,env){
  const a=parseObject(args),p=env.payload;
  const path=p?.path??a?.path??'';
  const chips=[];
  if(path)chips.push(chip(doc,String(path),'is-path'));
  const totalLines=[p?.total_lines,p?.line_count,p?.lines].find(Number.isSafeInteger)??null;
  const byteSize=Number.isSafeInteger(p?.bytes)?p.bytes:Number.isSafeInteger(p?.size)?p.size:null;
  const emptyFile=byteSize===0||totalLines===0;
  const truncated=p?.truncated===true||p?.preview_truncated===true;
  const content=typeof p?.content==='string'?p.content:typeof p?.text==='string'?p.text:typeof p?.preview==='string'?p.preview:null;
  // Older successful reads can have text but no range in the receipt.
  const legacy=content&&!truncated&&env.ok!==false?a:null;
  const start=emptyFile?null:p?.start_line??legacy?.start_line;
  const end=p?.end_line===undefined?legacy?.end_line:p.end_line;
  const offset=p?.offset??legacy?.offset;
  const limit=legacy?.max_lines;
  if(Number.isSafeInteger(start)&&Number.isSafeInteger(end))chips.push(chip(doc,`L${start}–L${end}`));
  else if(Number.isSafeInteger(start)&&end===null)chips.push(chip(doc,`L${start}（部分）`));
  else if(Number.isSafeInteger(start)&&Number.isSafeInteger(limit))chips.push(chip(doc,`L${start} (+${limit})`));
  else if(Number.isSafeInteger(start))chips.push(chip(doc,`从 L${start}`));
  else if(Number.isSafeInteger(offset)&&offset>0)chips.push(chip(doc,`字节偏移 ${offset}`));
  if(totalLines!==null)chips.push(chip(doc,`共 ${totalLines} 行`));
  if(byteSize!==null)chips.push(chip(doc,formatBytes(byteSize)));
  if(truncated)chips.push(chip(doc,'已截断','is-warn'));
  if(chips.length){const row=el(doc,'div','tool-pretty-chips');row.append(...chips);parent.append(row);}
  if(env.ok===false){appendErrorCallout(doc,parent,env.error,env.obj);return;}
  if(content!==null){
    if(!content.length)parent.append(el(doc,'p','tool-pretty-empty',emptyFile?'（空文件）':'（本页无内容）'));
    else{
      const ext=extOf(path);
      const pre=ext?codePreview(doc,content,ext):boundedPre(doc,content,'tool-pretty-pre');
      pre.className=(pre.className?pre.className+' ':'')+'tool-pretty-pre';
      parent.append(pre);
    }
  }
}
function renderFileEdit(doc,parent,args,env){
  const a=parseObject(args),p=env.payload;
  const path=p?.path??a?.path??'';
  const chips=[];
  if(path)chips.push(chip(doc,String(path),'is-path'));
  if(Number.isSafeInteger(p?.replacements))chips.push(chip(doc,`替换 ${p.replacements} 处`,'is-ok'));
  else if(Number.isSafeInteger(p?.edits_applied))chips.push(chip(doc,`应用 ${p.edits_applied} 处`,'is-ok'));
  else if(Number.isSafeInteger(p?.change_count))chips.push(chip(doc,`修改 ${p.change_count} 处`,'is-ok'));
  else if(env.ok===true)chips.push(chip(doc,'已更新','is-ok'));
  if(chips.length){const row=el(doc,'div','tool-pretty-chips');row.append(...chips);parent.append(row);}
  if(env.ok===false)appendErrorCallout(doc,parent,env.error,env.obj);
  if(env.ok===false && (env.effect==='none'||p?.published===false)){
    const number=p?.edit_number??(Number.isInteger(p?.edit_index)?p.edit_index+1:null);
    parent.append(el(doc,'span','tool-pretty-label',number?'第 '+number+' 处匹配失败 · 本次修改未应用':'本次修改未应用'));
  }
  const rawEdits=Array.isArray(a?.edits)?a.edits:a?[a]:[];
  const edits=rawEdits.filter(isObject).map(e=>({
    old:e.old??e.old_string??e.old_text??e.target??e.search??null,
    next:e.new??e.new_string??e.new_text??e.replacement??e.replace??null,
  })).filter(e=>typeof e.old==='string'||typeof e.next==='string');
  for(const [idx,edit] of edits.entries()){
    const block=el(doc,'div','tool-pretty-diff');
    if(edits.length>1)block.append(el(doc,'span','tool-pretty-label',`修改 #${idx+1}`));
    if(typeof edit.old==='string'&&edit.old.length){
      block.append(boundedPre(doc,edit.old,'tool-pretty-pre is-diff-del'));
    }
    if(typeof edit.next==='string'){
      block.append(boundedPre(doc,edit.next.length?edit.next:'（删除）','tool-pretty-pre is-diff-add'));
    }
    parent.append(block);
  }
}
function renderFileWrite(doc,parent,args,env){
  const a=parseObject(args),p=env.payload;
  const path=p?.path??a?.path??'';
  const chips=[];
  if(path)chips.push(chip(doc,String(path),'is-path'));
  const bytes=p?.bytes_written??p?.bytes??(typeof a?.content==='string'?new TextEncoder().encode(a.content).length:null);
  if(Number.isSafeInteger(bytes))chips.push(chip(doc,formatBytes(bytes)));
  if(env.ok===true)chips.push(chip(doc,'已写入','is-ok'));
  if(chips.length){const row=el(doc,'div','tool-pretty-chips');row.append(...chips);parent.append(row);}
  if(env.ok===false)appendErrorCallout(doc,parent,env.error,env.obj);
  if(typeof a?.content==='string'){
    const ext=extOf(path);
    const pre=ext?codePreview(doc,a.content,ext):boundedPre(doc,a.content,'tool-pretty-pre');
    pre.className=(pre.className?pre.className+' ':'')+'tool-pretty-pre';
    parent.append(pre);
  }
}
function renderGitDiff(doc,parent,args,env){
  const p=env.payload;
  const base=args?.base??p?.base,head=args?.head??p?.head;
  const label=base?`${base} → ${head??'HEAD'}`:gitGroups[args?.group??p?.group]||'工作区';
  const files=p?.files;
  const more=Number.isSafeInteger(p?.next_offset);
  appendSectionLabel(doc,parent,label,[
    Array.isArray(files)&&chip(doc,`${files.length} 项`),
    more&&chip(doc,'还有下一页'),
    p?.list_truncated&&chip(doc,'文件列表已截断','is-warn')
  ]);
  if(env.ok===false){appendErrorCallout(doc,parent,env.error,env.obj);return;}
  if(Array.isArray(files)){
    const lines=files.map(file=>{
      const group=gitGroups[file.group],status=gitStatuses[file.status]??file.status;
      const path=file.old_path?`${file.old_path} → ${file.path}`:file.path;
      const stats=file.lines?`+${file.lines.added} −${file.lines.removed}`:'';
      return [group,group!==status&&status,path,stats].filter(Boolean).join('  ');
    });
    parent.append(lines.length?boundedPre(doc,lines.join('\n'),'tool-pretty-pre tool-pretty-list')
      :el(doc,'p','tool-pretty-empty','没有可显示的改动'));
  }else if(p?.binary){
    parent.append(el(doc,'p','tool-pretty-empty','二进制文件'));
  }else if(typeof p?.patch==='string'){
    // A page can start inside a hunk. Keep its leading lines intact.
    parent.append(boundedPre(doc,p.patch,'tool-pretty-pre'));
  }
}
function renderListing(doc,parent,key,args,env){
  const a=parseObject(args),p=env.payload;
  const chips=[];
  if(typeof a?.query==='string'&&a.query)chips.push(chip(doc,'查询: '+a.query));
  if(p?.code==='invalid_range'){
    for(const field of ['offset','limit','context_lines']){
      if(Number.isFinite(a?.[field]))chips.push(chip(doc,field+'='+a[field]));
    }
  }
  if(typeof a?.pattern==='string'&&a.pattern)chips.push(chip(doc,'模式: '+a.pattern));
  if(typeof (a?.path??p?.path)==='string'&&(a?.path??p?.path))chips.push(chip(doc,String(a?.path??p?.path),'is-path'));
  const list=Array.isArray(p?.matches)?p.matches:Array.isArray(p?.files)?p.files:Array.isArray(p?.entries)?p.entries:Array.isArray(p?.items)?p.items:null;
  if(list)chips.push(chip(doc,`${list.length} 项`));
  if(p?.truncated===true)chips.push(chip(doc,'已截断','is-warn'));
  if(chips.length){const row=el(doc,'div','tool-pretty-chips');row.append(...chips);parent.append(row);}
  if(env.ok===false){appendErrorCallout(doc,parent,env.error,env.obj);return;}
  if(!list)return;
  if(!list.length){parent.append(el(doc,'p','tool-pretty-empty','没有匹配项'));return;}
  const lines=list.map(entry=>{
    if(typeof entry==='string')return entry;
    if(!isObject(entry))return String(entry??'');
    if(key.includes('search')){
      const file=entry.path??entry.file??'';
      if(Number.isSafeInteger(entry.count)&&entry.line===undefined&&entry.text===undefined){
        return `${file}  (${entry.count} 处)`;
      }
      const line=entry.line??entry.line_number;
      const text=String(entry.text??entry.line_text??entry.snippet??'').replace(/\r?\n$/,'');
      return text?`${file}${line!==undefined?':'+line:''}  ${text}`:`${file}${line!==undefined?':'+line:''}`;
    }
    const name=entry.path??entry.name??'';
    const isDir=entry.kind==='dir'||entry.kind==='directory'||entry.type==='dir'||entry.type==='directory'||entry.is_dir===true;
    const size=Number.isSafeInteger(entry.bytes??entry.size)?'  '+formatBytes(entry.bytes??entry.size):'';
    return `${name}${isDir&&!String(name).endsWith('/')?'/':''}${size}`;
  });
  parent.append(boundedPre(doc,lines.join('\n'),'tool-pretty-pre tool-pretty-list'));
}
const TASK_STATUS_LABEL={pending:'待处理',in_progress:'进行中',completed:'已完成',done:'已完成',blocked:'阻塞',cancelled:'已取消'};
const TASK_STATUS_TONE={completed:'is-ok',done:'is-ok',in_progress:'is-warn',blocked:'is-error'};
function renderTaskPlan(doc,parent,args,env){
  const a=parseObject(args),p=env.payload;
  const tasks=Array.isArray(p?.tasks)?p.tasks:Array.isArray(p?.items)?p.items:Array.isArray(a?.tasks)?a.tasks:Array.isArray(a?.items)?a.items:null;
  if(env.ok===false)appendErrorCallout(doc,parent,env.error,env.obj);
  if(!tasks){renderGenericKv(doc,parent,a,p);return;}
  if(!tasks.length){parent.append(el(doc,'p','tool-pretty-empty','暂无任务'));return;}
  const ul=el(doc,'ul','tool-pretty-tasks');
  for(const task of tasks){
    if(!isObject(task))continue;
    const li=el(doc,'li','tool-pretty-task');
    const st=String(task.status??'pending');
    li.append(chip(doc,TASK_STATUS_LABEL[st]??st,TASK_STATUS_TONE[st]??''));
    li.append(el(doc,'span','tool-pretty-task-title',String(task.title??task.subject??task.name??'')));
    const detail=task.detail??task.details??task.notes??task.description;
    if(typeof detail==='string'&&detail.trim())li.append(el(doc,'span','tool-pretty-task-note',detail.trim()));
    ul.append(li);
  }
  parent.append(ul);
}
function appendKvTable(doc,parent,title,obj){
  if(!isObject(obj))return;
  const entries=Object.entries(obj).filter(([,v])=>v!==undefined);
  if(!entries.length)return;
  appendSectionLabel(doc,parent,title);
  const dl=el(doc,'dl','tool-pretty-kv');
  for(const [k,v] of entries){
    const row=el(doc,'div','tool-pretty-kv-row');
    row.append(el(doc,'dt','',k));
    const dd=el(doc,'dd');
    if(v===null)dd.textContent='null';
    else if(typeof v==='boolean'||typeof v==='number')dd.textContent=String(v);
    else if(typeof v==='string'){
      if(v.includes('\n')||v.length>140)dd.append(boundedPre(doc,v,'tool-pretty-pre'));
      else dd.textContent=v;
    }else if(Array.isArray(v)&&v.every(item=>typeof item==='string'||typeof item==='number')&&v.length<=12&&v.join(', ').length<=140){
      dd.textContent=v.length?v.join(', '):'[]';
    }else{
      const pre=codePreview(doc,v,'json');
      pre.className=(pre.className?pre.className+' ':'')+'tool-pretty-pre';
      dd.append(pre);
    }
    row.append(dd);
    dl.append(row);
  }
  parent.append(dl);
}
function renderGenericKv(doc,parent,argsObj,payloadObj){
  if(argsObj)appendKvTable(doc,parent,'参数',argsObj);
  if(payloadObj)appendKvTable(doc,parent,'结果',payloadObj);
}

export function canRenderPretty({call,args,resultValue,hasResult,callLazy,resultLazy}){
  if(callLazy||resultLazy)return false;
  const hasCall=!!call&&parseObject(args)!==null;
  const hasRes=!!hasResult&&parseObject(resultValue)!==null;
  return hasCall||hasRes;
}

export function renderToolPretty(doc,{call,args,resultValue,hasResult,callLazy,resultLazy,unknown=null,interruption=null}){
  const box=el(doc,'div','tool-card-pretty');
  if(unknown)box.append(el(doc,'span','badge is-warn',unknown));
  const key=toolKey(call);
  const activeArgs=call&&!callLazy?parseObject(args):null;
  const env=hasResult&&!resultLazy?unwrapResult(resultValue):{obj:null,payload:null,ok:null,error:null,effect:null};
  const connectionError=env.ok===false&&remoteConnectionErrors.has(env.payload?.code);
  if(connectionError){
    const code=env.payload.code;
    env.error={code,message:remoteConnectionErrors.get(code)};
  }
  if(commandTools.has(key)){
    renderCommand(doc,box,key,activeArgs,env,interruption);
  }else if(['file_read','root_file_read','ssh_read'].includes(key)){
    renderFileRead(doc,box,activeArgs,env);
  }else if(['file_edit','root_file_edit'].includes(key)){
    renderFileEdit(doc,box,activeArgs,env);
  }else if(['file_write','root_file_write','ssh_write'].includes(key)){
    renderFileWrite(doc,box,activeArgs,env);
  }else if(key==='git_diff'){
    renderGitDiff(doc,box,activeArgs,env);
  }else if(['file_search','root_file_search','file_glob','root_file_glob','file_list','root_file_list','ssh_list'].includes(key)){
    renderListing(doc,box,key,activeArgs,env);
  }else if(['task_plan_set','task_plan_get'].includes(key)){
    renderTaskPlan(doc,box,activeArgs,env);
  }else if(key==='plugin_browser__browser'&&env.ok===false&&browserErrors.has(env.payload?.message)){
    const code=env.payload.message;
    appendErrorCallout(doc,box,{code,message:browserErrors.get(code)},env.obj);
    if(activeArgs)appendKvTable(doc,box,'参数',activeArgs);
  }else if(key==='web_extract'&&env.ok!==false&&typeof env.payload?.content==='string'){
    const page=env.payload;
    appendKvTable(doc,box,'网页来源',{网址:page.url??activeArgs?.url,服务商:page.provider,标题:page.title||undefined});
    appendSectionLabel(doc,box,'提取正文',[chip(doc,'外部内容，未经验证','is-warn'),page.truncated&&chip(doc,'已截断','is-warn')]);
    box.append(boundedPre(doc,page.content,'tool-pretty-pre'));
  }else{
    if(env.ok===false)appendErrorCallout(doc,box,env.error,env.obj);
    renderGenericKv(doc,box,activeArgs,connectionError||(env.ok===false&&!isObject(env.obj?.result))?null:env.payload);
  }
  return box;
}
