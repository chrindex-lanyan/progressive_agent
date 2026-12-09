import {context,current,operationId} from './state.mjs';
import {$,status} from './views/dom.mjs';
import {el} from './renderers/safe.mjs';

export function scheduleTime(value,timezone) {
  if(value===null)return '—';
  const date=new Date(value);if(!Number.isFinite(date.getTime()))throw new Error('无效时间');
  try{
    const parts=Object.fromEntries(new Intl.DateTimeFormat('en-GB',{
      timeZone:timezone,year:'numeric',month:'2-digit',day:'2-digit',
      hour:'2-digit',minute:'2-digit',second:'2-digit',hour12:false,
    }).formatToParts(date).filter(p=>p.type!=='literal').map(p=>[p.type,p.value]));
    const hh=parts.hour==='24'?'00':parts.hour;
    const stamp=`${parts.year}-${parts.month}-${parts.day} ${hh}:${parts.minute}:${parts.second}`;
    const local=Intl.DateTimeFormat().resolvedOptions().timeZone;
    return timezone&&local&&timezone!==local?`${stamp} · ${timezone}`:stamp;
  }
  catch{return date.toISOString().slice(0,19).replace('T',' ')+' · UTC（未知时区）';}
}
export function scheduleDefinition(draft,session,id,revision) {
  const date=new Date(draft.due_at);
  const interval=draft.interval_seconds===''?null:Number(draft.interval_seconds);
  if(!draft.title.trim()||!draft.prompt.trim()||!Number.isFinite(date.getTime())||(interval!==null&&(!Number.isSafeInteger(interval)||interval<60||interval>31536000)))throw new Error('请填写名称、任务、有效到期时间；周期间隔为 60～31536000 秒');
  // Explicit offset/Z avoids silently interpreting a timestamp in the wrong zone.
  if(!/(Z|[+-]\d{2}:\d{2})$/i.test(draft.due_at))throw new Error('到期时间须包含 Z 或 +08:00 等时区偏移');
  new Intl.DateTimeFormat('zh-CN',{timeZone:draft.timezone}).format(date);
  return {id,session_id:session,expected_revision:revision,title:draft.title,prompt:draft.prompt,due_at:date.toISOString(),interval_seconds:interval,timezone:draft.timezone,enabled:draft.enabled};
}
const labels={queued:'已入队',running:'运行中',completed:'运行已完成',needs_attention:'待处理'};
export function createAutomationsView(state,{rpc,onError}) {
  let epoch=-1,connection=-1,rows=[],selected=null,id=null,revision=0,busy=false,needsReload=false,loaded=false,listAttempt=0,resultAttempt=0,resultId=null,offset=0;
  let renderedRows=null, renderedDisabled=null;
  const fields=['title','prompt','due_at','interval_seconds','timezone','enabled'];
  const field=name=>$('automation-'+name);
  function supported(){return state.authenticated&&state.session&&state.capabilities.has('automation.list');}
  function valid(ctx,cap='automation.list'){return current(state,ctx)&&state.capabilities.has(cap);}
  function clearDraft(){
    id=null;revision=0;selected=null;
    field('title').value='';field('prompt').value='';field('due_at').value=new Date(Date.now()+3600000).toISOString();field('interval_seconds').value='';
    field('timezone').value=Intl.DateTimeFormat().resolvedOptions().timeZone??'UTC';field('enabled').checked=true;
    $('automation-editing').textContent='新任务';
  }
  function sync(){
    if(epoch!==state.epoch){epoch=state.epoch;rows=[];renderedRows=null;loaded=false;busy=false;needsReload=false;listAttempt++;resultAttempt++;resultId=null;offset=0;clearDraft();$('automations-list').replaceChildren();$('automation-results').replaceChildren();status('automations-status','显式读取任务；时间按保存的显示时区呈现。');}
  }
  function edit(row){
    if(busy||needsReload)return;
    id=row.id;revision=row.revision;selected=row.id;
    for(const name of fields)if(name==='enabled')field(name).checked=row.enabled;else field(name).value=row[name]??'';
    // Editing a completed one-shot must deliberately set a new due time.
    $('automation-editing').textContent='编辑：'+row.title;
    needsReload=false;render();
  }
  function renderRows(disabled){
    if(renderedRows===rows&&Object.keys(disabled).every(cap=>renderedDisabled[cap]===disabled[cap]))return;
    $('automations-list').replaceChildren(...rows.map(row=>{
      const item=el(document,'li','card');item.dataset.automationId=row.id;
      item.append(el(document,'strong','',row.title),el(document,'p','hint',(row.enabled?'已启用':'已暂停/结束')+' · '+scheduleTime(row.next_due_at,row.timezone)),el(document,'p','hint',row.interval_seconds===null?'一次性':'每 '+row.interval_seconds+' 秒'));
      if(row.status_reason)item.append(el(document,'p','notice','待处理：'+row.status_reason));
      const actions=el(document,'div','actions');
      for(const [label,cap,fn] of [
        ['编辑','automation.save',()=>edit(row)],
        [row.enabled?'暂停':'恢复','automation.set_enabled',()=>mutate('automation.set_enabled',{id:row.id,expected_revision:row.revision,enabled:!row.enabled})],
        ['查看结果','automation.runs',()=>results(row.id,0)],
        ['删除','automation.delete',()=>{if(globalThis.confirm('删除此自动化？已入队或运行中的任务保留，可用会话停止控制。'))return mutate('automation.delete',{id:row.id,expected_revision:row.revision,confirm:true});}],
      ]){const button=el(document,'button','',label);button.type='button';button.disabled=disabled[cap];button.onclick=fn;actions.append(button);}
      item.append(actions);return item;
    }));
    renderedRows=rows;renderedDisabled=disabled;
  }
  function render(){
    sync();const available=!!supported(),writesBlocked=busy||needsReload;
    const canSave=(available||rows.length>0)&&!writesBlocked&&state.capabilities.has('automation.save');
    const disabled=rows.length?{
      'automation.save':!canSave,
      'automation.set_enabled':writesBlocked||!state.capabilities.has('automation.set_enabled'),
      'automation.runs':busy||!state.capabilities.has('automation.runs'),
      'automation.delete':writesBlocked||!state.capabilities.has('automation.delete'),
    }:{};
    $('automations-unavailable').hidden=available;$('automations-controls').hidden=!available;
    $('automation-save').disabled=!available||!canSave;
    $('automations-refresh').disabled=busy||!available;$('automation-new').disabled=writesBlocked||!available;
    for(const name of fields)field(name).disabled=busy||!available;
    if(connection!==(state.connectionEpoch??0)) {connection=state.connectionEpoch??0;if(loaded)status('automations-status','连接已变化，请刷新任务和结果以对账。');}
    renderRows(disabled);
  }
  async function refresh(){
    sync();if(!supported()||busy)return;
    const ctx=context(state),attempt=++listAttempt;
    try{
      const result=await rpc.call('automation.list',{session_id:ctx.session_id});
      if(!valid(ctx)||attempt!==listAttempt)return;
      if(result.session_id!==ctx.session_id||!Array.isArray(result.automations)||result.automations.length>32||result.automations.some(row=>row.session_id!==ctx.session_id||typeof row.id!=='string'||!Number.isSafeInteger(row.revision)||row.revision<1||typeof row.title!=='string'||typeof row.enabled!=='boolean')||new Set(result.automations.map(r=>r.id)).size!==result.automations.length)throw new Error('自动化列表身份或格式不匹配');
      rows=result.automations;loaded=true;
      if(needsReload){needsReload=false;const same=rows.find(row=>row.id===id);if(same)edit(same);}
      status('automations-status',rows.length+' 个任务。暂停/删除仅阻止后续领取；停止当前执行请用会话停止。');render();
    }catch(error){if(valid(ctx)&&attempt===listAttempt)onError(error,'automations-status');}
  }
  async function mutate(method,params){
    sync();if(!supported()||busy||needsReload||!state.capabilities.has(method))return;
    const ctx=context(state);busy=true;listAttempt++;resultAttempt++;render();
    try{
      const value=await rpc.call(method,{session_id:ctx.session_id,...params});
      if(!valid(ctx,method))return;
      if(value.session_id!==ctx.session_id||value.id!==params.id||!Number.isSafeInteger(value.revision))throw new Error('自动化保存结果身份不匹配');
      busy=false;if(method==='automation.save'){edit(value);}else if(selected===value.id){clearDraft();}
      await refresh();
    }catch(error){if(valid(ctx,method)){needsReload=true;onError(error,'automations-status');}}
    finally{if(current(state,ctx)){busy=false;render();}}
  }
  async function save(){
    sync();if(needsReload||busy)return;
    try{
      const draft=Object.fromEntries(fields.map(name=>[name,name==='enabled'?field(name).checked:field(name).value]));
      id??=operationId();
      const params=scheduleDefinition(draft,state.session?.id,id,revision);
      await mutate('automation.save',params);
    }catch(error){onError(error,'automations-status');}
  }
  async function results(target,start=0){
    sync();if(!supported()||!state.capabilities.has('automation.runs')||busy)return;
    const ctx=context(state),attempt=++resultAttempt;resultId=target;offset=start;$('automation-results').replaceChildren();
    try{
      const result=await rpc.call('automation.runs',{session_id:ctx.session_id,id:target,offset:start,limit:20});
      if(!valid(ctx,'automation.runs')||attempt!==resultAttempt||resultId!==target)return;
      if(result.session_id!==ctx.session_id||result.automation_id!==target||result.offset!==start||!Array.isArray(result.runs)||result.runs.length>20||result.runs.some(row=>row.session_id!==ctx.session_id||row.automation_id!==target||!Object.hasOwn(labels,row.status)))throw new Error('自动化结果身份或格式不匹配');
      const list=$('automation-results'),zone=rows.find(r=>r.id===target)?.timezone??'UTC';
      list.append(el(document,'p','hint','执行输出见当前会话记录；已入队不代表已执行。'));
      for(const row of result.runs)list.append(el(document,'p','',scheduleTime(row.scheduled_at,zone)+' · '+labels[row.status]+(row.reason?' · '+row.reason:'')+(row.run_id?' · 运行 ID：'+row.run_id:'')));
      const runtime=result.session_state;
      if(runtime?.pending_question_id||runtime?.pending_approval_id||runtime?.controls?.user_stopped||runtime?.controls?.needs_review||runtime?.controls?.budget_exhausted)list.append(el(document,'p','notice','会话需要处理：请查看提问、审批、停止或预算状态。'));
      if(result.runs.length===0)list.append(el(document,'p','empty','暂无执行结果。'));
      for(const [label,next,disabled] of [['上一页',Math.max(0,start-20),start===0],['下一页',start+20,!result.has_more],['刷新结果',start,false]]){const button=el(document,'button','',label);button.type='button';button.disabled=disabled;button.onclick=()=>results(target,next);list.append(button);}
    }catch(error){if(valid(ctx,'automation.runs')&&attempt===resultAttempt)onError(error,'automations-status');}
  }
  $('automations-refresh').onclick=refresh;$('automation-new').onclick=()=>{if(!busy&&!needsReload){clearDraft();render();}};
  $('automation-form').onsubmit=event=>{event.preventDefault();return save();};
  return {render,refresh,save,results,edit};
}
