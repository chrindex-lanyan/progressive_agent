import test from 'node:test';
import assert from 'node:assert/strict';
import {createCandidateConfirmations,candidateApplyMatches,candidateReconciliationMatches} from '../../static/views/kb-merge-candidate-apply.mjs';
import {createMergeCandidateReview,CANDIDATE_REVIEW} from '../../static/views/kb-merge-candidate-review.mjs';
import {validCandidateJob} from '../../static/views/kb-merge-candidate-plan.mjs';
import {candidateReviewFixtures,candidateApplyFixture,candidateId} from './kb-merge-candidate-fixtures.mjs';

function setup(count=1){
  const f=candidateReviewFixtures(count);let ctx={key:'session/read/write',ready:true,supported:true,readGranted:true,writeGranted:true,
    contentSupported:true,locked:false,job:f.job};
  const confirmations=createCandidateConfirmations({context:()=>ctx});
  const reader=createMergeCandidateReview({context:()=>ctx,rpc:{async call(method,p){return method===CANDIDATE_REVIEW?f.review(p):f.content(p);}},
    onInvalidate:target=>confirmations.invalidate(target)});
  return {f,reader,confirmations,get ctx(){return ctx;},set ctx(value){ctx=value;}};
}
function request(f){return {job_id:f.job.id,plan_digest:f.job.plan_digest,expected_revision:f.job.revision,operation_id:candidateId(9000),confirm:true,
  target_reviews:f.job.units.map(u=>({target_item_id:u.target_id,review_digest:f.review({target_item_id:u.target_id}).review_digest}))};}

test('candidate confirmation requires complete contiguous fields and explicit review of every target',async()=>{
  const {f,reader,confirmations:c}=setup();await reader.open(f.target);
  assert.deepEqual(reader.snapshot().remaining,['body','related_labels']);assert.equal(c.confirm(reader.snapshot()),false);
  await reader.read('body');assert.equal(c.canConfirm(reader.snapshot()),false);
  while(!reader.snapshot().part.eof)await reader.read('body','next');
  assert.deepEqual(reader.snapshot().remaining,['related_labels']);assert.equal(c.complete(),false);
  await reader.read('related_labels');assert.equal(c.canConfirm(reader.snapshot()),true);assert.equal(c.complete(),false);
  assert.equal(c.confirm(reader.snapshot()),true);assert.equal(c.complete(),true);
  assert.deepEqual(c.snapshot().reviews,request(f).target_reviews);
  await reader.open(f.target);assert.equal(c.complete(),false);assert.deepEqual(c.snapshot().reviews,[]);
});

test('candidate confirmation retains other targets while rechecking one and holds no target bodies',async()=>{
  const {f,reader,confirmations:c}=setup(2),targets=f.job.units.map(u=>u.target_id);
  await reader.open(targets[0]);assert.equal(c.confirm(reader.snapshot()),true);assert.equal(c.complete(),false);
  await reader.open(targets[1]);assert.equal(c.confirm(reader.snapshot()),true);assert.equal(c.complete(),true);
  assert.deepEqual(Object.keys(c.snapshot().reviews[0]),['target_item_id','review_digest']);
  await reader.open(targets[0]);assert.deepEqual(c.snapshot().reviews.map(r=>r.target_item_id),[targets[1]]);
  assert.equal(c.confirm(reader.snapshot()),true);c.invalidate(targets[1]);assert.equal(c.complete(),false);
});

test('candidate confirmation invalidates authority job and capability changes while a transient busy state preserves proofs',async()=>{
  for(const mutate of [c=>c.key='new-connection',c=>c.ready=false,c=>c.supported=false,c=>c.readGranted=false,c=>c.writeGranted=false,
    c=>c.source_workspace_id=candidateId(999),c=>c.job={...c.job,revision:2},c=>c.job={...c.job,status:'cancelled'}]){
    const s=setup(2);for(const u of s.f.job.units){await s.reader.open(u.target_id);s.confirmations.confirm(s.reader.snapshot());}
    assert.equal(s.confirmations.complete(),true);s.ctx.locked=true;assert.equal(s.confirmations.complete(),false);
    assert.equal(s.confirmations.snapshot().reviews.length,2);s.ctx.locked=false;assert.equal(s.confirmations.complete(),true);
    mutate(s.ctx);assert.equal(s.confirmations.snapshot().reviews.length,0);assert.equal(s.confirmations.complete(),false);
  }
});

test('candidate completion receipt binds lifecycle versions complete targets and source preservation',()=>{
  const f=candidateReviewFixtures(2),p=request(f),value=candidateApplyFixture(f.job,p);
  assert.equal(validCandidateJob(value.job,true),true);assert.equal(candidateApplyMatches(value,f.job,p),true);
  for(const mutate of [r=>r.version=2,r=>r.applied=false,r=>r.atomic=false,r=>r.operation_id=candidateId(111),r=>r.extra=true,
    r=>r.job.status='partial',r=>r.job.revision++,r=>r.job.completed_at='2026-11-10T00:00:00Z',r=>r.job.units[0].job_id=candidateId(999),
    r=>r.job.units[0].source_digest='f'.repeat(64),r=>r.job.units[0].target_id=candidateId(998),r=>r.job.units[0].status='pending',
    r=>r.job.counts.applied=0,r=>r.job.selection.item_ids.reverse(),r=>r.job.candidate_review.projections[0].fields.body.excerpt='edited',
    r=>r.job.candidate_application.source_unchanged=false,r=>r.job.candidate_application.operation_id=candidateId(9),
    r=>r.job.candidate_application.expected_revision++,r=>r.job.candidate_application.plan_digest='f'.repeat(64),
    r=>r.job.candidate_application.target_reviews.pop(),r=>r.job.candidate_application.target_reviews[0].review_digest='f'.repeat(64),
    r=>r.job.candidate_application.target_reviews[1]=r.job.candidate_application.target_reviews[0]]){
    const bad=structuredClone(value);mutate(bad);assert.equal(candidateApplyMatches(bad,f.job,p),false);
  }
  const planned=structuredClone(value.job);planned.status='planned';assert.equal(validCandidateJob(planned,true),false);
  const active=structuredClone(value.job);delete active.selection.candidate_source;delete active.candidate_review;active.selection.active_only=true;
  assert.equal(validCandidateJob(active,true),false);
});

test('candidate outcome reconciliation accepts persisted completion or unchanged plan but rejects changed confirmation identity',()=>{
  const f=candidateReviewFixtures(2),p=request(f),expected={...p,source_digest:f.job.source_digest,target_digest:f.job.target_digest};
  const completed=candidateApplyFixture(f.job,p).job;
  assert.equal(candidateReconciliationMatches(f.job,expected),true);assert.equal(candidateReconciliationMatches(completed,expected),true);
  const cancelled=structuredClone(f.job);cancelled.status='cancelled';cancelled.revision++;cancelled.units.forEach(u=>u.status='skipped');
  assert.equal(candidateReconciliationMatches(cancelled,expected),true);
  for(const mutate of [j=>j.plan_digest='f'.repeat(64),j=>j.source_digest='f'.repeat(64),j=>j.target_digest='f'.repeat(64),
    j=>j.candidate_application.target_reviews[0].review_digest='f'.repeat(64),j=>delete j.candidate_application]){
    const bad=structuredClone(completed);mutate(bad);assert.equal(candidateReconciliationMatches(bad,expected),false);
  }
  assert.equal(candidateReconciliationMatches({...f.job,revision:2},expected),false);
  const reader=createMergeCandidateReview({context:()=>({ready:true,supported:true,job:completed}),rpc:{call(){throw Error('No historical read');}}});
  assert.equal(reader.available(),false);
});

test('candidate completion accepts versioned unchanged items and reused relations without assuming every unit wrote a revision',()=>{
  const f=candidateReviewFixtures(2),unit=f.job.units[0];unit.action='update';unit.base_target_revision=7;
  const relation={...f.job.units[1],id:candidateId(8801),ordinal:2,kind:'relation',source_ref:candidateId(8802),target_id:candidateId(8803)};
  f.job.units.push(relation);f.job.counts.units=3;f.job.counts.pending=3;
  f.job.mappings.push({job_id:f.job.id,kind:'relation',source_ref:relation.source_ref,target_id:relation.target_id,source_key:'source',target_key:'target',digest:'1'.repeat(64),status:'pending',error:null});
  f.job.counts.mappings=1;
  const p=request(f);p.target_reviews=p.target_reviews.slice(0,2);
  const result=candidateApplyFixture(f.job,p),job=result.job;
  job.units[0].status='skipped';job.units[0].applied_revision=7;job.units[2].status='skipped';job.mappings[0].status='skipped';
  job.counts.applied=1;job.counts.skipped=2;
  assert.equal(candidateApplyMatches(result,f.job,p),true);
  assert.equal(candidateReconciliationMatches(job,{...p,source_digest:f.job.source_digest,target_digest:f.job.target_digest}),true);
  job.units[2].error={code:'failed'};assert.equal(candidateApplyMatches(result,f.job,p),false);
});
