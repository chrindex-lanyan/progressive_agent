import {validCandidateJob} from './kb-merge-candidate-plan.mjs';
import {validCandidateReview,TARGET_FIELDS} from './kb-merge-candidate-review.mjs';

export const CANDIDATE_APPLY='kb.merge.candidate.apply';
const plain=v=>!!v&&typeof v==='object'&&!Array.isArray(v);
const canonical=v=>Array.isArray(v)?v.map(canonical):plain(v)?Object.fromEntries(Object.keys(v).sort().map(k=>[k,canonical(v[k])])):v;
const same=(a,b)=>JSON.stringify(canonical(a))===JSON.stringify(canonical(b));
const ordered=reviews=>[...reviews].sort((a,b)=>a.target_item_id.localeCompare(b.target_item_id));
const pick=(value,fields)=>Object.fromEntries(fields.map(name=>[name,value[name]]));
const unitFields=['id','job_id','ordinal','kind','action','source_ref','source_digest','target_id','base_target_revision','unit_digest'];
const mappingFields=['job_id','kind','source_ref','source_key','target_id','target_key','digest'];

export function candidateReconciliationMatches(job,expected){
  if(!job?.selection?.candidate_source||!validCandidateJob(job,true)||job.id!==expected.job_id||job.plan_digest!==expected.plan_digest
    ||job.source_digest!==expected.source_digest||job.target_digest!==expected.target_digest)return false;
  if(job.status==='completed')return job.candidate_application.expected_revision===expected.expected_revision
    &&same(ordered(job.candidate_application.target_reviews),ordered(expected.target_reviews));
  return (job.status==='planned'?job.revision===expected.expected_revision:job.status==='cancelled'&&job.revision>expected.expected_revision)
    &&job.units.every(u=>u.applied_revision===null&&['pending','skipped'].includes(u.status));
}

export function candidateApplyMatches(result,before,request){
  const job=result?.job,receipt=job?.candidate_application;
  if(!plain(result)||Object.keys(result).length!==8||result.scope!=='workspace'||result.source_scope!=='workspace'||result.target_scope!=='global'
    ||result.version!==1||result.applied!==true||result.atomic!==true||result.operation_id!==request.operation_id
    ||!before?.selection?.candidate_source||!validCandidateJob(before,true)||before.status!=='planned'
    ||!job?.selection?.candidate_source||!validCandidateJob(job,true)||job.status!=='completed'
    ||before.id!==request.job_id||job.id!==request.job_id||before.revision!==request.expected_revision
    ||before.plan_digest!==request.plan_digest||job.plan_digest!==request.plan_digest||job.source_digest!==before.source_digest||job.target_digest!==before.target_digest
    ||job.source_scope_id!==before.source_scope_id||job.target_scope_id!==before.target_scope_id
    ||!same(job.selection,before.selection)||!same(job.target_changes,before.target_changes)||!same(job.collection_details,before.collection_details)
    ||!same(job.candidate_review,before.candidate_review)||receipt.operation_id!==request.operation_id||receipt.expected_revision!==request.expected_revision
    ||!Array.isArray(request.target_reviews)||!same(ordered(receipt.target_reviews),ordered(request.target_reviews)))return false;
  return same(job.units.map(u=>pick(u,unitFields)),before.units.map(u=>pick(u,unitFields)))
    && same(job.mappings.map(m=>pick(m,mappingFields)),before.mappings.map(m=>pick(m,mappingFields)));
}

// Proofs contain only target identities and reviewed digests, never target bodies.
export function createCandidateConfirmations({context,onRender=()=>{}}){
  let binding=null,proofs=new Map();
  const key=ctx=>JSON.stringify([ctx.key,!!ctx.ready,!!ctx.supported,!!ctx.readGranted,!!ctx.writeGranted,
    ctx.source_workspace_id,ctx.job?.id,ctx.job?.plan_digest,ctx.job?.revision,ctx.job?.status]);
  function sync(){const next=key(context());if(binding!==next){proofs.clear();binding=next;}}
  function available(){sync();const ctx=context();return !!ctx.ready&&!!ctx.supported&&!!ctx.readGranted&&!!ctx.writeGranted
    &&!!ctx.job?.selection?.candidate_source&&ctx.job.status==='planned'&&ctx.job.cancel_requested!==true
    &&ctx.job.conflicts?.length===0&&validCandidateJob(ctx.job,true);}
  function canConfirm(data){
    if(!available()||context().locked||data?.busy||!data?.review||!plain(data.coverage))return false;
    const ctx=context(),params={job_id:ctx.job.id,plan_digest:ctx.job.plan_digest,target_item_id:data.target,
      ...(ctx.source_workspace_id?{source_workspace_id:ctx.source_workspace_id}:{})};
    return validCandidateReview(data.review,params,ctx.job)&&TARGET_FIELDS.every(name=>data.coverage[name]===data.review.fields[name].bytes);
  }
  function confirm(data){if(!canConfirm(data))return false;proofs.set(data.target,data.review.review_digest);onRender();return true;}
  function invalidate(target){sync();if(target===null)proofs.clear();else proofs.delete(target);}
  function reviews(){sync();return ordered([...proofs].map(([target_item_id,review_digest])=>({target_item_id,review_digest})));}
  function complete(){if(!available()||context().locked)return false;
    const targets=new Set(context().job.units.filter(u=>u.kind==='item').map(u=>u.target_id));
    return targets.size===proofs.size&&[...targets].every(id=>proofs.has(id));}
  return {sync,available,canConfirm,confirm,invalidate,complete,
    reset(){proofs.clear();binding=key(context());},
    binding(){sync();return binding;},
    snapshot(){return {reviews:reviews(),complete:complete()};}};
}
