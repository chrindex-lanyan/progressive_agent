import {candidateId} from './kb-merge-candidate-fixtures.mjs';
export const organizationSelection={provider_id:'fixture',model_id:'organizer'};
export function organizationRecord(job,operation=candidateId(8000),overrides={}){
  return {version:1,operation_id:operation,source_workspace_id:job.selection.source_policy.workspace_id,source_scope_id:job.source_scope_id,
    session_id:candidateId(9000),parent_job_id:job.id,parent_plan_digest:job.plan_digest,parent_revision:job.revision,selection:{...organizationSelection},
    status:'prepared',created_at:'2026-11-09T08:00:00Z',updated_at:'2026-11-09T08:00:00Z',input_digest:'b'.repeat(64),
    request_fingerprint:null,response_fingerprint:null,candidate_job_id:null,failure_code:null,requires_review:true,source_unchanged:true,automatic_retry:false,...overrides};
}
export function completedOrganization(record){return {...record,status:'completed',request_fingerprint:{bytes:500,sha256:'c'.repeat(64)},
  response_fingerprint:{bytes:300,sha256:'d'.repeat(64)},candidate_job_id:candidateId(8100)};}
export function organizationPage(rows,params={},overrides={}){
  return {version:1,source_workspace_id:rows[0]?.source_workspace_id??candidateId(1001),source_scope_id:rows[0]?.source_scope_id??candidateId(1002),
    read_only:true,after:params.after??null,limit:params.limit??20,total:rows.length,next_after:null,operations:structuredClone(rows),...overrides};
}
