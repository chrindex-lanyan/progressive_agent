import test from 'node:test';
import assert from 'node:assert/strict';
import {validCandidateJob,candidatePlanMatches} from '../../static/views/kb-merge-candidate-plan.mjs';
import {candidateMappedPlanFixture,candidateFixtures,candidatePlanFixture,candidateId,candidateSummary} from './kb-merge-candidate-fixtures.mjs';

test('pending text edits bind selected primary sources and ordinary plan replies cannot introduce unrequested rewritten text',()=>{
  const f=candidateFixtures(),preview=f.preview([{kind:'draft',id:candidateId(1),expected_revision:1}]);
  const plan=candidatePlanFixture(preview),job=plan.job;
  job.selection.candidate_source.content_edits={version:1,sha256:'e'.repeat(64),items:[{source_item_id:candidateId(1),fields:{body:candidateSummary('organized')}}]};
  assert.equal(validCandidateJob(job,true),true);assert.equal(validCandidateJob(job,false),true);
  assert.equal(candidatePlanMatches(plan,preview),false);
  for(const mutate of [v=>v.items=[],v=>v.sha256='bad',v=>v.version=2,v=>v.items.push(structuredClone(v.items[0])),
    v=>v.items[0].source_item_id=candidateId(999),v=>v.items[0].fields={},v=>v.items[0].fields.status=candidateSummary('active'),
    v=>v.items[0].fields.body.bytes=1048577,v=>v.items[0].extra=true,v=>v.extra=true]){
    const bad=structuredClone(job);mutate(bad.selection.candidate_source.content_edits);assert.equal(validCandidateJob(bad,true),false);
  }
  const grouped=structuredClone(job);grouped.selection.update={item_groups:[{primary_source_item_id:candidateId(999)}]};
  assert.equal(validCandidateJob(grouped,true),false);grouped.selection.update.item_groups={};assert.equal(validCandidateJob(grouped,true),false);
});

test('active candidate plans retain the explicit source kind and cannot replace it with a draft identity',()=>{
  const f=candidateFixtures(),preview=f.preview([{kind:'active',id:candidateId(101),expected_revision:1}]);
  const plan=candidatePlanFixture(preview);assert.equal(candidatePlanMatches(plan,preview),true);assert.equal(validCandidateJob(plan.job,true),true);
  const changed=structuredClone(plan);changed.job.selection.candidate_source.candidates[0].kind='draft';
  assert.equal(candidatePlanMatches(changed,preview),false);
  const digest=structuredClone(plan);digest.job.selection.candidate_source.candidates[0].expected_candidate_digest='b'.repeat(64);
  assert.equal(validCandidateJob(digest.job,true),false);
});

test('candidate target plan replies must match requested target versions grouping and primary choice',()=>{
  const f=candidateFixtures(),preview=f.preview([{kind:'draft',id:candidateId(1),expected_revision:1},
    {kind:'proposal',id:candidateId(100),expected_revision:1,expected_candidate_digest:'b'.repeat(64)}]);
  const update={item_groups:[{source_item_ids:[candidateId(1),candidateId(101)],primary_source_item_id:candidateId(101),target_item_id:candidateId(999),expected_target_revision:4}]};
  const result=candidateMappedPlanFixture(preview,update);
  assert.equal(candidatePlanMatches(result,preview,update),true);
  assert.equal(candidatePlanMatches(result,preview),false,'new-target request cannot accept an existing-target reply');
  for(const change of [v=>v.item_groups[0].primary_source_item_id=candidateId(1),v=>v.item_groups[0].target_item_id=candidateId(998),
    v=>v.item_groups[0].expected_target_revision++,v=>v.item_groups[0].source_item_ids.pop()]){
    const wrong=structuredClone(update);change(wrong);assert.equal(candidatePlanMatches(result,preview,wrong),false);
  }
  const wrong=structuredClone(result);wrong.target_changes[0].source_revision=2;
  assert.equal(candidatePlanMatches(wrong,preview,update),false);
});

function fixture(){const f=candidateFixtures();const preview=f.preview([{kind:'draft',id:candidateId(1),expected_revision:1},
  {kind:'proposal',id:candidateId(100),expected_revision:1,expected_candidate_digest:'b'.repeat(64)}]);return {preview,plan:candidatePlanFixture(preview)};}

test('saved candidate plans bind every representation logical source projected field and review state',()=>{
  const {preview,plan}=fixture();assert.equal(validCandidateJob(plan.job,true),true);assert.equal(candidatePlanMatches(plan,preview),true);
  const metadata=structuredClone(plan.job);delete metadata.candidate_review;assert.equal(validCandidateJob(metadata),true);assert.equal(validCandidateJob(metadata,true),false);
  for(const mutate of [j=>j.selection.active_only=true,j=>j.selection.candidate_source.version=2,
    j=>j.selection.candidate_source.candidates[0].expected_revision=2,j=>j.selection.candidate_source.origins[0].source_digest='bad',
    j=>j.selection.item_ids[0]=j.selection.item_ids[1],j=>j.selection.candidate_source.origins[1].base.consistent=false,
    j=>j.candidate_review.active_apply_allowed=true,j=>j.candidate_review.status='approved',j=>j.candidate_review.projections[0].fields.body.bytes=-1,
    j=>j.candidate_review.projections[0].source_ref=candidateId(99),j=>j.candidate_review.projections[0].fields.extra={},
    j=>j.candidate_review.origins.pop(),j=>delete j.selection.candidate_source]){
    const bad=JSON.parse(JSON.stringify(plan.job));mutate(bad);assert.equal(validCandidateJob(bad,true),false,mutate.toString());
  }
});

test('new candidate plan responses must match both saved data and the exact preview',()=>{
  const {preview,plan}=fixture();
  for(const mutate of [v=>v.target_digest='6'.repeat(64),v=>v.source_scope_id=candidateId(99),v=>v.job.selection.source_policy.workspace_revision=2,
    v=>v.job.selection.candidate_source.preview_digest='6'.repeat(64),v=>v.source_snapshot.digest='7'.repeat(64),v=>v.source_snapshot.workspace_id=candidateId(42),
    v=>{v.units=structuredClone(v.units);v.units[0].target_id=candidateId(43);},v=>v.job.status='completed',v=>v.selection.item_ids.pop()]){
    const bad=structuredClone(plan);mutate(bad);assert.equal(candidatePlanMatches(bad,preview),false);
  }
  const wrong=structuredClone(preview);wrong.candidates[0].source_digest='1'.repeat(64);assert.equal(candidatePlanMatches(plan,wrong),false);
  assert.equal(validCandidateJob({selection:{active_only:true}},true),true);
  assert.equal(validCandidateJob({selection:{active_only:false}},true),false);
});
