import {operationId} from '../state.mjs';
import {validCandidateJob} from './kb-merge-candidate-plan.mjs';

export const ORGANIZE='kb.merge.candidate.organize';
export const ORGANIZATION_GET=ORGANIZE+'.get',ORGANIZATION_CANCEL=ORGANIZE+'.cancel',ORGANIZATION_LIST=ORGANIZE+'.list';
export const ORGANIZATION_CAPABILITIES=[ORGANIZE,ORGANIZATION_GET,ORGANIZATION_CANCEL,ORGANIZATION_LIST];
const plain=v=>!!v&&typeof v==='object'&&!Array.isArray(v);
const keys=(v,names)=>plain(v)&&Object.keys(v).length===names.length&&names.every(k=>Object.hasOwn(v,k));
const id=v=>typeof v==='string'&&/^[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}$/.test(v)&&v!=='00000000-0000-0000-0000-000000000000';
const digest=v=>typeof v==='string'&&/^[0-9a-f]{64}$/.test(v);
const integer=v=>Number.isSafeInteger(v)&&v>=0;
const bytes=v=>new TextEncoder().encode(v).length;
const selection=v=>keys(v,['provider_id','model_id'])&&[v.provider_id,v.model_id].every(x=>typeof x==='string'&&x.length>0&&x.length<=200);
const sameSelection=(a,b)=>a?.provider_id===b?.provider_id&&a?.model_id===b?.model_id;
const fingerprint=v=>v===null||keys(v,['sha256','bytes'])&&digest(v.sha256)&&integer(v.bytes)&&v.bytes<=16777216;
const statuses=['prepared','requesting','ready','completed','cancelled','failed','interrupted'];
const pending=v=>['prepared','requesting','ready'].includes(v?.status);
const timestamp=v=>typeof v==='string'&&v.length<=40&&/^\d{4}-\d{2}-\d{2}T/.test(v)&&Number.isFinite(Date.parse(v));
const recordKeys=['version','operation_id','source_workspace_id','source_scope_id','session_id','parent_job_id','parent_plan_digest','parent_revision','selection',
  'status','created_at','updated_at','input_digest','request_fingerprint','response_fingerprint','candidate_job_id','failure_code','requires_review','source_unchanged','automatic_retry'];
const matches=(value,before)=>!before||['session_id','parent_job_id','parent_plan_digest','parent_revision','source_workspace_id','source_scope_id','input_digest','created_at']
  .every(field=>before[field]===undefined||value[field]===before[field])&&(!before.selection||sameSelection(value.selection,before.selection))
  &&['request_fingerprint','response_fingerprint'].every(field=>!before[field]||value[field]?.bytes===before[field].bytes&&value[field]?.sha256===before[field].sha256)
  &&(!before.candidate_job_id||value.candidate_job_id===before.candidate_job_id);

export function validOrganization(v,source={}){
  return keys(v,recordKeys)&&v.version===1&&[v.operation_id,v.source_workspace_id,v.source_scope_id,v.session_id,v.parent_job_id].every(id)
    &&(!source.workspace_id||v.source_workspace_id===source.workspace_id)&&(!source.scope_id||v.source_scope_id===source.scope_id)
    &&digest(v.parent_plan_digest)&&integer(v.parent_revision)&&v.parent_revision>0&&selection(v.selection)&&statuses.includes(v.status)
    &&timestamp(v.created_at)&&timestamp(v.updated_at)&&digest(v.input_digest)&&fingerprint(v.request_fingerprint)&&fingerprint(v.response_fingerprint)
    &&(v.candidate_job_id===null||id(v.candidate_job_id))&&(v.status==='completed'?(!!v.candidate_job_id&&v.candidate_job_id!==v.parent_job_id&&!!v.request_fingerprint&&!!v.response_fingerprint&&v.failure_code===null):v.candidate_job_id===null)
    &&(v.failure_code===null||typeof v.failure_code==='string'&&v.failure_code.length<=100)
    &&v.requires_review===true&&v.source_unchanged===true&&v.automatic_retry===false&&bytes(JSON.stringify(v))<=8192;
}

export function validOrganizationPage(v,p,source){
  if(!keys(v,['version','source_workspace_id','source_scope_id','read_only','after','limit','total','next_after','operations'])
    ||v.version!==1||v.read_only!==true||!id(v.source_workspace_id)||!id(v.source_scope_id)
    ||source.workspace_id&&v.source_workspace_id!==source.workspace_id||source.scope_id&&v.source_scope_id!==source.scope_id
    ||v.after!==(p.after??null)||v.limit!==p.limit||!integer(v.total)||v.total>128
    ||!Array.isArray(v.operations)||v.operations.length>p.limit||v.operations.length>v.total||bytes(JSON.stringify(v))>180224)return false;
  const rows=v.operations;
  if(!rows.every((row,i)=>validOrganization(row,{workspace_id:v.source_workspace_id,scope_id:v.source_scope_id})
    &&row.operation_id>(i?rows[i-1].operation_id:p.after??'')))return false;
  return v.next_after===null||rows.length===p.limit&&v.next_after===rows.at(-1).operation_id&&v.total>rows.length;
}

export function createKbOrganization({rpc,context,onRender=()=>{},onInvalidate=()=>{},onOpen=()=>false,newId=operationId}){
  let binding=null,sequence=0,busy=null,record=null,page=null,unknown=null,message='',choice=null,instructions='';
  const key=ctx=>JSON.stringify([ctx.key,!!ctx.ready,ctx.source_workspace_id,ctx.source?.workspace_id,ctx.source?.scope_id,
    ctx.session_id,ORGANIZATION_CAPABILITIES.map(cap=>!!ctx.capabilities?.has(cap))]);
  function clear(){sequence++;busy=null;record=null;page=null;unknown=null;message='';choice=null;instructions='';}
  function sync(){const next=key(context());if(next!==binding){clear();binding=next;onInvalidate();}}
  function available(){sync();const ctx=context();return !!ctx.ready&&ORGANIZATION_CAPABILITIES.every(cap=>ctx.capabilities?.has(cap));}
  const current=(token,expected)=>token===sequence&&expected===key(context());
  const reference=operation_id=>({...context().source_workspace_id?{source_workspace_id:context().source_workspace_id}:{},operation_id});
  function blocks(job){sync();return !!job&&job.status==='planned'&&(unknown?.parent_job_id===job.id
    ||[record,...(page?.operations??[])].some(row=>row?.parent_job_id===job.id&&(pending(row)||row.status==='completed')));}
  function canStart(){
    if(!available())return false;const ctx=context(),job=ctx.job;
    return !busy&&!ctx.locked&&!!ctx.accountingReady&&ctx.organizeSupported!==false&&id(ctx.session_id)&&!!job?.selection?.candidate_source
      &&job.status==='planned'&&job.cancel_requested!==true&&job.conflicts?.length===0&&validCandidateJob(job,true)
      &&(!ctx.source.workspace_id||job.selection.source_policy.workspace_id===ctx.source.workspace_id)
      &&(!ctx.source.scope_id||job.source_scope_id===ctx.source.scope_id)&&!blocks(job)
      &&selection(choice)&&(ctx.models??[]).some(m=>sameSelection(m,choice))&&bytes(instructions)<=4096;
  }
  function accept(value){
    record=value;unknown=null;
    if(page)page={...page,operations:page.operations.map(row=>row.operation_id===value.operation_id?value:row)};
  }
  async function start(){
    if(!canStart())return false;
    const ctx=context(),job=ctx.job,params={...reference(newId()),session_id:ctx.session_id,job_id:job.id,plan_digest:job.plan_digest,
      expected_revision:job.revision,selection:{...choice},instructions};
    if(!id(params.operation_id))return false;
    const token=++sequence,expected=binding,source={workspace_id:job.selection.source_policy.workspace_id,scope_id:job.source_scope_id};
    unknown={operation_id:params.operation_id,parent_job_id:job.id,parent_plan_digest:job.plan_digest,parent_revision:job.revision,
      session_id:params.session_id,selection:params.selection,source_workspace_id:source.workspace_id,source_scope_id:source.scope_id};
    record=null;busy='start';message='正在发起一次整理；原目标确认已清空。';onInvalidate();onRender();
    try{
      const value=await rpc.call(ORGANIZE,params);if(!current(token,expected))return false;
      if(!validOrganization(value,source)||value.operation_id!==params.operation_id||value.session_id!==params.session_id
        ||value.parent_job_id!==job.id||value.parent_plan_digest!==job.plan_digest||value.parent_revision!==job.revision||!sameSelection(value.selection,params.selection))throw Error('整理记录与请求的来源、会话或方案不匹配');
      accept(value);message='已保存整理请求；刷新状态后可查看结果。';return true;
    }catch(error){if(current(token,expected))message=String(error?.message??error).slice(0,500)+'；结果尚未核对，请查询此操作或读取记录，不会自动重发。';return false;}
    finally{if(current(token,expected)){busy=null;onRender();}}
  }
  async function get(operation){
    if(!available()||busy||context().locked)return false;
    operation??=unknown?.operation_id??record?.operation_id;
    if(!id(operation)||![unknown,record,...(page?.operations??[])].some(row=>row?.operation_id===operation))return false;
    const before=[unknown,record,...(page?.operations??[])].find(row=>row?.operation_id===operation);
    const token=++sequence,expected=binding,source={...context().source};busy='get';message='正在读取整理状态。';onRender();
    try{
      const value=await rpc.call(ORGANIZATION_GET,reference(operation));if(!current(token,expected))return false;
      if(!validOrganization(value,source)||value.operation_id!==operation||!matches(value,before))throw Error('整理状态的来源或操作编号不匹配');
      accept(value);message=value.status==='completed'?'新方案已保存，需明确打开并重新审核。':'已读取整理状态。';return true;
    }catch(error){if(current(token,expected)){
      if(error?.data?.code==='kb_organization_not_found'&&unknown?.operation_id===operation){unknown=null;record=null;message='服务端未找到此操作；可重新打开原方案核对后，再明确发起新的整理。';}
      else message=String(error?.message??error).slice(0,500)+'；未自动重试。';
    }return false;}
    finally{if(current(token,expected)){busy=null;onRender();}}
  }
  async function read(after=null){
    if(!available()||busy||context().locked||after!==null&&(!id(after)||after!==page?.next_after))return false;
    const params={...context().source_workspace_id?{source_workspace_id:context().source_workspace_id}:{},...(after?{after}:{}),limit:20};
    const token=++sequence,expected=binding,source={...context().source};busy='list';message='正在读取整理记录。';onRender();
    try{
      const value=await rpc.call(ORGANIZATION_LIST,params);if(!current(token,expected))return false;
      if(!validOrganizationPage(value,params,source))throw Error('整理记录分页、来源或元数据无效');
      const before=unknown??record,found=value.operations.find(row=>row.operation_id===before?.operation_id);
      if(found&&!matches(found,before))throw Error('列表中的记录与已知操作不匹配');
      page=value;if(found)accept(found);
      message='已读取本页记录；选择记录后可刷新、停止或打开新方案。';return true;
    }catch(error){if(current(token,expected))message=String(error?.message??error).slice(0,500)+'；未自动重试。';return false;}
    finally{if(current(token,expected)){busy=null;onRender();}}
  }
  async function cancel(){
    if(!available()||busy||context().locked||!pending(record))return false;
    const before=record,token=++sequence,expected=binding,source={...context().source};busy='cancel';message='正在停止整理。';onRender();
    try{
      const value=await rpc.call(ORGANIZATION_CANCEL,reference(before.operation_id));if(!current(token,expected))return false;
      if(!validOrganization(value,source)||value.operation_id!==before.operation_id||!matches(value,before)
        ||!['cancelled','completed','failed','interrupted'].includes(value.status))throw Error('停止结果尚未核对');
      accept(value);message=value.status==='completed'?'新方案已在停止前保存；请打开审核。':'已停止整理；没有应用目标。';return true;
    }catch(error){if(current(token,expected))message=String(error?.message??error).slice(0,500)+'；请刷新状态，不自动重发。';return false;}
    finally{if(current(token,expected)){busy=null;onRender();}}
  }
  async function open(){
    if(!available()||busy||context().locked||record?.status!=='completed')return false;
    onInvalidate();return onOpen(record.candidate_job_id);
  }
  return {sync,available,canStart,blocks,start,get,read,cancel,open,
    setSelection(value){sync();if(busy||value!==null&&(!selection(value)||(context().models??[]).every(m=>!sameSelection(m,value))))return false;choice=value===null?null:{...value};onRender();return true;},
    setInstructions(value){sync();if(busy||typeof value!=='string')return false;instructions=value;onRender();return true;},
    reset(){clear();binding=key(context());onInvalidate();},
    snapshot(){sync();return {busy,record,page,unknown,message,selection:choice,instructions,canCancel:pending(record),canOpen:record?.status==='completed'};},
  };
}
