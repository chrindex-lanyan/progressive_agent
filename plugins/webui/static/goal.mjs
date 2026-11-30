import {activeSession,context,current} from './state.mjs';

const GET='session.goal.get', UPDATE='session.goal.update', CREATE='session.goal.create';
const PHASES=new Map(Object.entries({active:'进行中',paused:'已暂停',completed:'已完成',blocked:'已阻塞',exhausted:'轮次已用完'}));
const MAX_ROUNDS=1000, MAX_TEXT_BYTES=4096;
const goalKey=goal=>goal?`${goal.id}:${goal.revision}`:null;

function snapshot(result){
  const goal=result?.goal;
  if(typeof result?.armed!=='boolean'||!(goal===null||goal&&typeof goal.id==='string'&&goal.id
    &&Number.isSafeInteger(goal.revision)&&goal.revision>0&&typeof goal.objective==='string'
    &&typeof goal.phase==='string'&&Number.isSafeInteger(goal.rounds_started)&&goal.rounds_started>=0
    &&Number.isSafeInteger(goal.max_rounds)&&goal.max_rounds>0))throw Error('目标响应不完整');
  return result;
}

export function createGoalView(state,{rpc,onError,onWrite=()=>{},doc=globalThis.document}){
  const $=name=>doc.getElementById('goal-'+name);
  const panel=$('panel'), inspector=doc.getElementById('inspector');
  const form=$('form'), objective=$('objective'), rounds=$('rounds');
  let scope=null, connection=null, caps='', generation=0, data=null, draft=null, pending=null;
  let reload=false, needsCheck=false, message='', eventCursor=null, eventGoalKey=null, observedGoal=null;
  const has=cap=>state.capabilities.has(cap);
  const supported=()=>state.authenticated&&!!state.session&&has(GET);
  const visible=()=>supported()&&panel.dataset.tabActive==='true'&&!inspector.hidden;
  let wasVisible=false;
  const signature=()=>[GET,UPDATE,CREATE].filter(has).join(',');
  const writable=cap=>supported()&&activeSession(state)&&has(cap);
  const baselineMatches=()=>draft&&data&&goalKey(draft.base)===goalKey(data.goal);
  const editable=goal=>!!goal&&PHASES.has(goal.phase)&&goal.phase!=='completed';
  const creatable=goal=>!goal||['completed','exhausted'].includes(goal.phase);
  const editingBase=()=>draft?.creating?null:draft?.base;
  const hasDraft=()=>!!draft&&(objective.value!==(editingBase()?.objective??'')
    ||rounds.value!==(editingBase()?String(editingBase().max_rounds):''));
  function startBlock(){
    const d=state.data, controls=d?.controls;
    if(controls?.user_stopped)return '会话已手动停止，请先解除停止。';
    if(controls?.budget_exhausted)return '会话预算已耗尽，请先处理预算限制。';
    if(controls?.needs_review)return '会话有待核验的结果，请先完成核验。';
    if(!controls||d.control_persistence_pending||d.management_pending)return '会话状态未就绪，请稍后再试。';
    return '';
  }

  function setFields(){
    const base=editingBase();
    objective.value=base?.objective??'';
    rounds.value=base?String(base.max_rounds):'';
  }
  function sync(){
    const nextScope=JSON.stringify([state.authenticated,state.workbench,state.workspaceId,state.session?.id,state.epoch]);
    if(scope!==nextScope){
      scope=nextScope;connection=state.connectionEpoch;caps=signature();generation++;
      data=draft=pending=null;reload=true;needsCheck=false;message='';eventCursor=eventGoalKey=observedGoal=null;
      setFields();
    }else if(connection!==state.connectionEpoch||caps!==signature()){
      connection=state.connectionEpoch;caps=signature();generation++;
      if(pending==='write'){needsCheck=true;message='连接或能力已变更，请核对上次操作；没有自动重试。';}
      pending=null;data=null;reload=true;
    }
    // Stop and budget fences can revoke arming without writing a goal revision.
    if(visible()&&typeof state.data?.goal_armed==='boolean'){
      const key=JSON.stringify([goalKey(state.data.goal),state.data.goal_armed]);
      if(key!==observedGoal&&key!==JSON.stringify([goalKey(data?.goal),data?.armed]))reload=true;
      observedGoal=key;
    }
    // Reconcile against Core, not the possibly lossy websocket notification.
    if(visible()&&eventCursor!==state.eventCursor){
      eventCursor=state.eventCursor;
      let latest=null;
      for(const e of state.events.values())if(e.type==='goal.changed'||e.type==='goal.round')latest=e;
      const key=goalKey(latest?.payload?.goal);
      if(eventGoalKey!==key&&key!==goalKey(data?.goal))reload=true;
      eventGoalKey=key;
    }
  }
  function paint(){
    const goal=data?.goal, working=!!pending, ready=!!data&&!working&&!reload&&!needsCheck;
    const hidden=!supported();
    if(panel.hidden!==hidden)panel.hidden=hidden;
    $('status').textContent=message||(pending==='read'?'正在读取目标…':pending==='write'?'正在提交目标操作…':'');
    $('empty').hidden=!data||!!goal;
    $('empty').textContent=writable(CREATE)?'当前会话暂无目标。':'当前会话暂无目标；此会话不可创建目标。';
    $('details').hidden=!goal;
    $('phase').textContent=goal?(PHASES.get(goal.phase)??'未知状态'):'';
    $('armed').textContent=data?.armed?'自动续轮已启用':'自动续轮未启用';
    $('used').textContent=goal?`${goal.rounds_started} / ${goal.max_rounds}`:'';
    $('body').textContent=goal?.objective??'';
    $('blocked').hidden=!goal?.blocked_reason;
    $('reason').textContent=goal?.blocked_reason??'';
    $('refresh').disabled=working;
    $('edit').hidden=!writable(UPDATE)||!editable(goal)||!!draft;
    $('new').hidden=!writable(CREATE)||!data||!creatable(goal)||!!draft;
    $('pause').hidden=!writable(UPDATE)||goal?.phase!=='active';
    $('resume').hidden=!writable(UPDATE)||!['active','paused','blocked'].includes(goal?.phase)
      ||(goal.phase==='active'&&data.armed)||goal.rounds_started>=goal.max_rounds;
    for(const name of ['edit','new','pause','resume'])$(name).disabled=!ready||!!draft;
    form.hidden=!draft;
    const blocked=startBlock(), starting=!!draft?.creating;
    $('resume').disabled||=!!blocked;
    $('resume').textContent=state.data?.active_run_id?'在本轮结束后继续':'启动目标';
    $('save').textContent=starting?'创建并启动':'保存目标';
    $('save').disabled=!ready||!baselineMatches()||!writable(starting?CREATE:UPDATE)||(starting&&!!blocked);
    const startNote=starting||!$('resume').hidden;
    $('start-note').hidden=!startNote;
    $('start-note').textContent=blocked||(state.data?.active_run_id
      ?'会话当前正在运行；启动后会在本轮自然结束时续轮。'
      :'启动目标会为此会话安排目标轮。');
    objective.readOnly=rounds.readOnly=pending==='write';
    $('discard').disabled=pending==='write';
    const changed=!!draft&&!!data&&!baselineMatches();
    $('draft-note').textContent=changed?'服务端目标已变化。你的草稿仍在，请核对上方最新目标，再决定是否保留或放弃草稿。':'';
    $('rebase').hidden=!changed||draft.creating||!draft.base||draft.base.id!==goal?.id||!editable(goal)||!writable(UPDATE);
    $('rebase').disabled=!ready;
  }
  function ticket(){
    const ctx=context(state), epoch=state.connectionEpoch, capSignature=signature(), stamp=++generation;
    return {ctx,valid:()=>current(state,ctx)&&epoch===state.connectionEpoch&&capSignature===signature()&&stamp===generation&&supported()};
  }
  function render(){
    const active=visible();
    if(active&&!wasVisible)reload=true;
    wasVisible=active;
    sync();paint();
    if(active&&reload&&!pending&&!needsCheck)void read();
  }
  async function read(){
    sync();if(!visible()||pending)return;
    const {ctx,valid}=ticket();
    pending='read';reload=false;message='';paint();
    try{
      const result=snapshot(await rpc.call(GET,{session_id:ctx.session_id}));
      if(valid()){data=result;needsCheck=false;}
    }catch(error){
      if(!valid())return;
      needsCheck=true;message='无法读取目标，请手动刷新。';
      if(error.status===401)onError?.(error);
    }finally{
      if(valid()){pending=null;render();}
    }
  }
  async function write(action,fields={}){
    sync();
    const isCreate=action==='create', cap=isCreate?CREATE:UPDATE, goal=data?.goal;
    if(!visible()||!data||pending||reload||needsCheck||!writable(cap)||(isCreate?!creatable(goal):!goal)
      ||((isCreate||action==='resume')&&startBlock()))return;
    const {ctx,valid}=ticket();
    const params={session_id:ctx.session_id,...(isCreate?{}:{goal_id:goal.id,revision:goal.revision,action}),...fields};
    pending='write';message='';paint();
    try{
      const result=snapshot(await rpc.call(cap,params));
      if(!valid())return;
      data=result;
      if(action==='edit'||isCreate){draft=null;setFields();}
      message='目标操作已保存。';
      onWrite();
    }catch(error){
      if(!valid())return;
      needsCheck=true;
      message='目标操作未获确认；请先刷新核对，再决定是否提交。没有自动重试。';
      if(error.status===401)onError?.(error);
    }finally{
      if(valid()){pending=null;render();}
    }
  }
  function begin(creating){
    sync();
    if(!visible()||!data||draft||pending||reload||needsCheck
      ||!(creating?creatable(data.goal)&&writable(CREATE):editable(data.goal)&&writable(UPDATE)))return;
    draft={base:data.goal,creating};setFields();paint();objective.focus();
  }
  function rebase(){
    sync();
    const goal=data?.goal, base=draft?.base;
    if(!visible()||!base||draft.creating||base.id!==goal?.id||!editable(goal)||!writable(UPDATE)||pending||reload||needsCheck)return;
    if(objective.value===base.objective)objective.value=goal.objective;
    if(rounds.value===String(base.max_rounds))rounds.value=String(goal.max_rounds);
    draft={base:goal};message='已保留改动并按最新目标版本核对，请检查后再保存。';paint();
  }
  function save(event){
    event.preventDefault();sync();
    if(!visible()||!baselineMatches()||pending||reload||needsCheck||!writable(draft.creating?CREATE:UPDATE))return;
    const base=editingBase(), text=objective.value, raw=rounds.value;
    const fields={};
    if(!base||text!==base.objective){
      if(!text.trim()||new TextEncoder().encode(text).length>MAX_TEXT_BYTES){message='请输入非空目标正文（最多 4096 字节）。';paint();return;}
      fields.objective=text;
    }
    if(base?raw!==String(base.max_rounds):raw!==''){
      const n=Number(raw);
      if(!/^[0-9]+$/.test(raw)||!Number.isSafeInteger(n)||n<Math.max(1,base?.rounds_started??0)||n>MAX_ROUNDS){
        message='轮次上限须为 1–1000 的整数，且不能小于已用轮次。';paint();return;
      }
      if(n!==base?.max_rounds)fields.max_rounds=n;
    }
    if(!Object.keys(fields).length){message='目标没有改动。';paint();return;}
    void write(base?'edit':'create',fields);
  }
  function move(action){
    sync();const goal=data?.goal;
    if(draft||!goal)return;
    if(action==='pause'?goal.phase==='active':(['active','paused','blocked'].includes(goal.phase)
      &&!(goal.phase==='active'&&data.armed)&&goal.rounds_started<goal.max_rounds))void write(action);
  }
  // Tab selection and inspector visibility change without repainting the app.
  const observer=typeof globalThis.MutationObserver==='function'?new globalThis.MutationObserver(render):null;
  observer?.observe(panel,{attributes:true,attributeFilter:['data-tab-active']});
  observer?.observe(inspector,{attributes:true,attributeFilter:['hidden']});
  $('refresh').onclick=()=>void read();
  $('edit').onclick=()=>begin(false);
  $('new').onclick=()=>begin(true);
  $('discard').onclick=()=>{sync();if(pending==='write')return;draft=null;setFields();paint();};
  $('rebase').onclick=rebase;
  $('pause').onclick=()=>move('pause');
  $('resume').onclick=()=>move('resume');
  form.onsubmit=save;
  return {render,hasDraft};
}
