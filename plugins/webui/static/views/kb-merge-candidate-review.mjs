import {validCandidateJob} from './kb-merge-candidate-plan.mjs';
import {sameSourcePolicy} from './kb-merge-source.mjs';

export const CANDIDATE_REVIEW='kb.merge.candidate.review';
export const CANDIDATE_REVIEW_CONTENT='kb.merge.candidate.review.content';
export const TARGET_FIELDS=['title','body','process','structure','relation_summary','confidence','status','category_path','tags','related_labels','evidence','relations'];
const textFields=['title','body','process','structure','relation_summary','status'];
const plain=v=>!!v&&typeof v==='object'&&!Array.isArray(v);
const keys=(v,names)=>plain(v)&&Object.keys(v).length===names.length&&names.every(k=>Object.hasOwn(v,k));
const digest=v=>typeof v==='string'&&/^[0-9a-f]{64}$/.test(v);
const integer=v=>Number.isSafeInteger(v)&&v>=0;
const bytes=v=>new TextEncoder().encode(v).length;
const validText=v=>typeof v==='string'&&[...v].every(char=>{const c=char.codePointAt(0);return c<0xd800||c>0xdfff;});
const fingerprint=v=>keys(v,['bytes','sha256'])&&integer(v.bytes)&&v.bytes<=1048576&&digest(v.sha256);
function summary(v){return keys(v,['excerpt','bytes','sha256','truncated'])&&validText(v.excerpt)&&integer(v.bytes)&&v.bytes<=1048576
  &&digest(v.sha256)&&bytes(v.excerpt)<=128&&bytes(v.excerpt)<=v.bytes&&v.truncated===(bytes(v.excerpt)<v.bytes);}
const sameIds=(a,b)=>Array.isArray(a)&&a.length===b.length&&new Set(a).size===a.length&&b.every(id=>a.includes(id));

export function validCandidateReview(v,params,job){
  if(!job?.selection?.candidate_source||!validCandidateJob(job,true)||!keys(v,['version','job_id','plan_digest','source_workspace_id','source_scope_id','target_scope_id',
    'source_digest','target_digest','source_policy','target_item_id','primary_source_item_id','source_item_ids','action','expected_target_revision','fields','conflicts','read_only','requires_review','review_digest'])
    ||v.version!==1||v.read_only!==true||v.requires_review!==true||!digest(v.review_digest)
    ||v.job_id!==params.job_id||v.job_id!==job.id||v.plan_digest!==params.plan_digest||v.plan_digest!==job.plan_digest
    ||v.target_item_id!==params.target_item_id||v.source_scope_id!==job.source_scope_id||v.target_scope_id!==job.target_scope_id
    ||v.source_workspace_id!==job.selection.source_policy.workspace_id||(params.source_workspace_id!==undefined&&params.source_workspace_id!==v.source_workspace_id)||!sameSourcePolicy(v.source_policy,job.selection.source_policy)
    ||v.source_digest!==job.source_digest||v.target_digest!==job.target_digest||JSON.stringify(v.conflicts)!==JSON.stringify(job.conflicts)
    ||!keys(v.fields,TARGET_FIELDS)||!TARGET_FIELDS.every(field=>summary(v.fields[field])))return false;
  const units=job.units.filter(unit=>unit.kind==='item'&&unit.target_id===v.target_item_id);
  if(!units.length||!sameIds(v.source_item_ids,units.map(unit=>unit.source_ref))
    ||units.some(unit=>unit.action!==v.action||unit.base_target_revision!==v.expected_target_revision))return false;
  const group=job.selection.update?.item_groups?.find(group=>group.target_item_id===v.target_item_id);
  const edits=job.selection.candidate_source.content_edits?.items.find(row=>row.source_item_id===v.primary_source_item_id);
  if(edits&&Object.entries(edits.fields).some(([name,field])=>
    ['bytes','sha256','excerpt','truncated'].some(key=>field[key]!==v.fields[name][key])))return false;
  return group ? v.primary_source_item_id===group.primary_source_item_id&&sameIds(v.source_item_ids,group.source_item_ids)
    : units.length===1&&v.primary_source_item_id===units[0].source_ref;
}

export function validCandidateReviewContent(v,p){
  if(!keys(v,['version','review','review_digest','field','fingerprint','format','offset','limit','next_offset','eof','text','read_only','requires_review'])
    ||v.version!==1||v.read_only!==true||v.requires_review!==true||!keys(v.review,Object.keys(p.review))
    ||Object.keys(p.review).some(k=>v.review[k]!==p.review[k])||v.review_digest!==p.expected_review_digest
    ||v.field!==p.field||!TARGET_FIELDS.includes(v.field)||!fingerprint(v.fingerprint)||v.fingerprint.bytes!==p.fingerprint.bytes||v.fingerprint.sha256!==p.fingerprint.sha256
    ||v.offset!==p.offset||v.limit!==p.limit||!integer(v.next_offset)||v.next_offset<v.offset||v.next_offset>v.fingerprint.bytes
    ||v.eof!==(v.next_offset===v.fingerprint.bytes)||!validText(v.text)||v.format!==(textFields.includes(v.field)?'text':'json'))return false;
  const size=bytes(v.text);
  return size===v.next_offset-v.offset&&size<=v.limit&&(v.eof||size>=v.limit-3)&&bytes(JSON.stringify(v))<=131072;
}

export function createMergeCandidateReview({rpc,context,onRender=()=>{},onInvalidate=()=>{}}){
  let binding=null,sequence=0,target=null,review=null,field=null,part=null,offsets=[],coverage={},busy=false,message='';
  const key=ctx=>JSON.stringify([ctx.key,!!ctx.ready,!!ctx.supported,!!ctx.contentSupported,ctx.source_workspace_id,
    ctx.job?.id,ctx.job?.plan_digest,ctx.job?.revision,ctx.job?.status]);
  function clear(){sequence++;target=null;review=null;field=null;part=null;offsets=[];coverage={};busy=false;message='';onInvalidate(null);}
  function sync(){const next=key(context());if(next!==binding){clear();binding=next;}}
  function available(){sync();const ctx=context();return !!ctx.ready&&!!ctx.supported&&!!ctx.job?.selection?.candidate_source
    &&['planned','cancelled'].includes(ctx.job.status)&&validCandidateJob(ctx.job,true);}
  const current=(token,expected)=>token===sequence&&expected===key(context());
  const params=()=>{const ctx=context();return {...(ctx.source_workspace_id?{source_workspace_id:ctx.source_workspace_id}:{}),
    job_id:ctx.job.id,plan_digest:ctx.job.plan_digest,target_item_id:target};};
  async function open(targetId){
    if(!available()||busy||context().locked||!context().job.units.some(u=>u.kind==='item'&&u.target_id===targetId))return false;
    onInvalidate(targetId);
    target=targetId;review=null;field=null;part=null;offsets=[];coverage={};busy=true;message='正在核对保存方案的完整目标内容。';
    const token=++sequence,expected=binding,request=params(),job=context().job;onRender();
    try{
      const value=await rpc.call(CANDIDATE_REVIEW,request);
      if(!current(token,expected))return false;
      if(!validCandidateReview(value,request,job))throw Error('目标内容与保存方案的身份、版本或来源不匹配');
      review=value;coverage=Object.fromEntries(TARGET_FIELDS.map(name=>[name,value.fields[name].truncated?0:value.fields[name].bytes]));
      message='已核对目标内容；可逐字段读取全文，方案仍待审核。';return true;
    }catch(error){if(current(token,expected))message=String(error?.message??error).slice(0,600)+'；请重新核对或保存新方案。';return false;}
    finally{if(current(token,expected)){busy=false;onRender();}}
  }
  async function fetchPart(offset,nextOffsets){
    const summary=review.fields[field],request={review:params(),expected_review_digest:review.review_digest,field,
      fingerprint:{bytes:summary.bytes,sha256:summary.sha256},offset,limit:16384};
    const token=++sequence,expected=binding;busy=true;part=null;offsets=[];message='正在重新核对版本并读取目标内容分片。';onRender();
    try{
      const value=await rpc.call(CANDIDATE_REVIEW_CONTENT,request);
      if(!current(token,expected))return false;
      if(!validCandidateReviewContent(value,request))throw Error('目标内容分片的身份、指纹或字节范围不匹配');
      if(value.offset<=coverage[field])coverage[field]=Math.max(coverage[field],value.next_offset);
      part=value;offsets=nextOffsets;message='已读取本片目标内容；尚未批准或应用。';return true;
    }catch(error){if(current(token,expected)){review=null;part=null;coverage={};onInvalidate(target);message=String(error?.message??error).slice(0,600)+'；请重新核对目标。';}return false;}
    finally{if(current(token,expected)){busy=false;onRender();}}
  }
  function read(name,direction='first'){
    if(!available()||!context().contentSupported||busy||context().locked||!review||!TARGET_FIELDS.includes(name)
      ||!['first','prev','next'].includes(direction))return Promise.resolve(false);
    if(direction!=='first'&&(field!==name||!part)||direction==='prev'&&!offsets.length||direction==='next'&&part?.eof)return Promise.resolve(false);
    const offset=direction==='first'?0:direction==='next'?part.next_offset:offsets.at(-1);
    const history=direction==='first'?[]:direction==='next'?[...offsets,part.offset]:offsets.slice(0,-1);
    field=name;return fetchPart(offset,history);
  }
  return {open,read,available,sync,reset(){clear();binding=key(context());},
    snapshot(){sync();return {target,review,field,part,busy,message,coverage:{...coverage},hasPrevious:offsets.length>0,
      remaining:review?TARGET_FIELDS.filter(name=>coverage[name]!==review.fields[name].bytes):[]};}};
}
