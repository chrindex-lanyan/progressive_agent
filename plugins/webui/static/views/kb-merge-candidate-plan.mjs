import {validSourcePolicy,sameSourcePolicy} from './kb-merge-source.mjs';
import {validMappingSelection,validMappingUnits,validTargetChanges} from './kb-merge-mapping.mjs';

export const CANDIDATE_PLAN='kb.merge.candidate.plan';
export const CANDIDATE_EDITS='kb.merge.candidate.edits';
const plain=v=>!!v && typeof v==='object' && !Array.isArray(v);
const keys=(v,names)=>plain(v) && Object.keys(v).length===names.length && names.every(k=>Object.hasOwn(v,k));
const id=v=>typeof v==='string' && /^[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}$/.test(v) && v!=='00000000-0000-0000-0000-000000000000';
const digest=v=>typeof v==='string' && /^[0-9a-f]{64}$/.test(v);
const revision=v=>Number.isSafeInteger(v) && v>0;
const key=r=>r?.kind+':'+r?.id;
const fields=['title','body','process','structure','relation_summary','confidence','status','category_path','tags','related_labels','evidence','relations'];
const same=(a,b)=>a?.kind===b?.kind && a?.id===b?.id && a?.expected_revision===b?.expected_revision && a?.expected_candidate_digest===b?.expected_candidate_digest;
function reference(r){return keys(r,r?.kind==='proposal'?['kind','id','expected_revision','expected_candidate_digest']:['kind','id','expected_revision'])
  && ['draft','proposal','active'].includes(r.kind) && id(r.id) && revision(r.expected_revision) && (r.kind!=='proposal'||digest(r.expected_candidate_digest));}
function summary(v){
  if(!keys(v,['excerpt','bytes','sha256','truncated']) || typeof v.excerpt!=='string' || !Number.isSafeInteger(v.bytes) || v.bytes<0 || !digest(v.sha256))return false;
  const n=new TextEncoder().encode(v.excerpt).length;return n<=128 && n<=v.bytes && v.truncated===(n<v.bytes);
}
function base(v,ref){
  return ref.kind!=='proposal' ? v===null : keys(v,['item_id','expected_revision','current_revision','status','consistent'])
    && id(v.item_id) && (v.expected_revision===null || revision(v.expected_revision))
    && v.expected_revision===v.current_revision && v.consistent===true && (v.status===null || ['draft','active'].includes(v.status));
}
function validContentEdits(value,selection){
  if(value===undefined)return true;
  if(!keys(value,['version','sha256','items'])||value.version!==1||!digest(value.sha256)
    ||!Array.isArray(value.items)||!value.items.length||value.items.length>selection.item_ids.length)return false;
  const seen=new Set(),groups=selection.update?.item_groups;
  if(groups!==undefined&&!Array.isArray(groups))return false;
  return value.items.every(row=>keys(row,['source_item_id','fields'])&&selection.item_ids.includes(row.source_item_id)
    &&!seen.has(row.source_item_id)&&!!seen.add(row.source_item_id)
    &&(!groups||groups.some(group=>group?.primary_source_item_id===row.source_item_id))
    &&plain(row.fields)&&Object.keys(row.fields).length>0&&Object.entries(row.fields).every(([name,value])=>
      ['title','body','process','structure','relation_summary'].includes(name)&&summary(value)&&value.bytes<=1048576
      &&(name==='body'||value.bytes>0)&&(name!=='title'||value.bytes<=1024)));
}
export function validCandidateApplication(job){
  const receipt=job?.candidate_application;
  if(!job?.selection?.candidate_source)return receipt===undefined;
  if(!['planned','cancelled','completed'].includes(job.status))return false;
  if(job.status!=='completed')return receipt===undefined;
  const targets=new Set(job.units?.filter(u=>u.kind==='item').map(u=>u.target_id));
  return keys(receipt,['version','operation_id','plan_digest','source_digest','target_digest','expected_revision','job_revision','target_reviews','confirmed_at','atomic','source_unchanged'])
    && receipt.version===1 && id(receipt.operation_id) && receipt.atomic===true && receipt.source_unchanged===true
    && receipt.plan_digest===job.plan_digest && receipt.source_digest===job.source_digest && receipt.target_digest===job.target_digest
    && revision(receipt.expected_revision) && revision(job.revision) && receipt.expected_revision+1===job.revision && receipt.job_revision===job.revision
    && typeof receipt.confirmed_at==='string' && Number.isFinite(Date.parse(receipt.confirmed_at))
    && receipt.confirmed_at===job.confirmed_at && receipt.confirmed_at===job.completed_at
    && job.cancel_requested===false && job.error===null && Array.isArray(job.conflicts) && job.conflicts.length===0
    && Array.isArray(job.units) && job.units.length>0 && job.units.every(u=>['applied','skipped'].includes(u.status) && u.error===null
      && (u.kind!=='item'||revision(u.applied_revision)))
    && Array.isArray(job.mappings) && job.mappings.every(m=>['applied','skipped'].includes(m.status) && m.error===null)
    && job.counts?.units===job.units.length && job.counts.mappings===job.mappings.length
    && ['applied','skipped'].every(name=>job.counts[name]===job.units.filter(u=>u.status===name).length)
    && ['pending','failed','conflict'].every(name=>job.counts[name]===0)
    && targets.size>0 && targets.size<=64 && Array.isArray(receipt.target_reviews) && receipt.target_reviews.length===targets.size
    && receipt.target_reviews.every(r=>keys(r,['target_item_id','review_digest']) && id(r.target_item_id) && digest(r.review_digest) && targets.delete(r.target_item_id));
}
export function validCandidateJob(job,full=false){
  const selection=job?.selection,source=selection?.candidate_source;
  if(source===undefined)return selection?.active_only!==false && job?.candidate_review===undefined && job?.candidate_application===undefined;
  if(!keys(source,['version','preview_digest','candidates','origins',...(source.content_edits!==undefined?['content_edits']:[])]) || source.version!==1 || !digest(source.preview_digest)
    || selection.active_only!==false || !validSourcePolicy(selection.source_policy,job.source_scope_id) || selection.source_policy.version!==2
    || !Array.isArray(source.candidates) || !source.candidates.length || source.candidates.length>64 || !source.candidates.every(reference)
    || new Set(source.candidates.map(key)).size!==source.candidates.length || !Array.isArray(source.origins)
    || source.origins.length!==source.candidates.length || !Array.isArray(selection.item_ids) || selection.item_ids.length!==source.origins.length
    || new Set(selection.item_ids).size!==selection.item_ids.length || !selection.item_ids.every(id))return false;
  const refs=new Map(source.candidates.map(r=>[key(r),r])),ids=new Set(selection.item_ids),seen=new Set();
  for(const origin of source.origins){
    if(!keys(origin,['source_ref','candidate','source_digest','base']) || !ids.delete(origin.source_ref) || !digest(origin.source_digest)
      || !reference(origin.candidate) || !same(origin.candidate,refs.get(key(origin.candidate))) || seen.has(key(origin.candidate)) || !base(origin.base,origin.candidate)
      || origin.source_ref!==(origin.candidate.kind==='proposal'?origin.base.item_id:origin.candidate.id))return false;
    seen.add(key(origin.candidate));
  }
  if(!validContentEdits(source.content_edits,selection))return false;
  if(!['planned','cancelled','completed'].includes(job.status))return false;
  if(!full)return job.status==='completed' || job.candidate_application===undefined;
  if(!validCandidateApplication(job))return false;
  const units=job.units?.filter(unit=>unit?.kind==='item');
  if(!Array.isArray(units) || units.length!==selection.item_ids.length || new Set(units.map(unit=>unit.source_ref)).size!==units.length
    || units.some(unit=>!selection.item_ids.includes(unit.source_ref)))return false;
  const review=job.candidate_review;
  if(!keys(review,['version','status','requires_review','active_apply_allowed','preview_digest','origins','projections']) || review.version!==1
    || review.status!=='pending_review' || review.requires_review!==true || review.active_apply_allowed!==false || review.preview_digest!==source.preview_digest
    || JSON.stringify(review.origins)!==JSON.stringify(source.origins) || !Array.isArray(review.projections) || review.projections.length!==selection.item_ids.length)return false;
  const projected=new Set(selection.item_ids);
  return review.projections.every(row=>keys(row,['source_ref','fields']) && projected.delete(row.source_ref) && keys(row.fields,fields) && fields.every(name=>summary(row.fields[name])));
}

export function candidatePlanMatches(result,preview,expectedUpdate={}){
  const job=result?.job,source=job?.selection?.candidate_source;
  if(!job?.selection?.candidate_source || source.content_edits!==undefined || !validCandidateJob(job,true) || !preview || job.source_scope_id!==preview.source_scope_id || result.source_scope_id!==preview.source_scope_id
    || job.status!=='planned' || !sameSourcePolicy(job.selection.source_policy,preview.source_policy) || source.preview_digest!==preview.preview_digest
    || source.candidates.length!==preview.selection?.length || JSON.stringify(result.selection)!==JSON.stringify(job.selection)
    || result.plan_digest!==job.plan_digest || result.source_digest!==job.source_digest || result.target_digest!==job.target_digest
    || result.target_scope_id!==job.target_scope_id || result.source_snapshot?.digest!==job.source_digest
    || result.source_snapshot?.workspace_id!==preview.source_workspace_id || result.source_snapshot?.scope_id!==preview.source_scope_id
    || JSON.stringify(result.source_snapshot?.selection)!==JSON.stringify(job.selection)
    || JSON.stringify(result.units)!==JSON.stringify(job.units) || JSON.stringify(result.mappings)!==JSON.stringify(job.mappings))return false;
  if(!plain(expectedUpdate)||Object.keys(expectedUpdate).some(k=>!['item_mappings','item_groups'].includes(k)))return false;
  if(Object.keys(expectedUpdate).length){
    const request={...expectedUpdate,item_ids:job.selection.item_ids};
    if(!validMappingSelection({...job.selection,active_only:true},request)||!validMappingUnits(job.units,request,true)
      ||!validTargetChanges(result.target_changes,request)||JSON.stringify(result.target_changes)!==JSON.stringify(job.target_changes))return false;
    const revisions=new Map(source.origins.map(row=>[row.source_ref,row.candidate.expected_revision]));
    if(result.target_changes.some(row=>revisions.get(row.source_item_id)!==row.source_revision
      ||row.group_sources?.some(member=>revisions.get(member.source_item_id)!==member.source_revision)))return false;
  }else if(job.selection.update!==undefined||job.units.some(u=>u.kind==='item'&&u.action!=='create'))return false;
  const refs=new Map(preview.selection.map(r=>[key(r),r]));
  return source.origins.every(origin=>same(origin.candidate,refs.get(key(origin.candidate)))
    && preview.candidates.some(row=>key(row)===key(origin.candidate) && row.source_digest===origin.source_digest));
}
