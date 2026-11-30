import test from 'node:test';
import assert from 'node:assert/strict';
import {createMergeCandidateReview,validCandidateReview,validCandidateReviewContent,CANDIDATE_REVIEW,CANDIDATE_REVIEW_CONTENT} from '../../static/views/kb-merge-candidate-review.mjs';
import {candidateReviewFixtures,candidateId} from './kb-merge-candidate-fixtures.mjs';

function setup(handler){
  const f=candidateReviewFixtures(),calls=[];
  let ctx={key:'session/authority',ready:true,supported:true,contentSupported:true,locked:false,job:f.job};
  const rpc={async call(method,params){calls.push({method,params});return handler?handler(method,params,f):method===CANDIDATE_REVIEW?f.review():f.content(params);}};
  const reader=createMergeCandidateReview({rpc,context:()=>ctx});
  return {f,calls,reader,get ctx(){return ctx;},set ctx(v){ctx=v;}};
}

test('organized target review must match every edited field fingerprint while original projections remain separate',()=>{
  const f=candidateReviewFixtures(),review=f.review(),params={job_id:f.job.id,plan_digest:f.job.plan_digest,target_item_id:f.target};
  const original=structuredClone(f.job.candidate_review.projections);
  f.job.selection.candidate_source.content_edits={version:1,sha256:'e'.repeat(64),items:[{source_item_id:review.primary_source_item_id,
    fields:{body:structuredClone(review.fields.body)}}]};
  assert.equal(validCandidateReview(review,params,f.job),true);
  for(const key of ['bytes','sha256','excerpt','truncated']){
    const bad=structuredClone(review);bad.fields.body[key]=key==='sha256'?'f'.repeat(64):key==='bytes'?review.fields.body.bytes+1:key==='excerpt'?'other':false;
    assert.equal(validCandidateReview(bad,params,f.job),false);
  }
  assert.deepEqual(f.job.candidate_review.projections,original);
});

test('target review binds saved sources targets primary fields and version identities',async()=>{
  const {f,calls,reader}=setup();assert.equal(calls.length,0);
  assert.equal(await reader.open(f.target),true);
  const v=reader.snapshot().review,p=calls[0].params;
  assert.equal(validCandidateReview(v,p,f.job),true);
  for(const mutate of [v=>v.target_item_id=candidateId(998),v=>v.primary_source_item_id=candidateId(999),v=>v.source_item_ids.push(candidateId(1)),
    v=>v.source_policy.workspace_revision++,v=>v.source_digest='f'.repeat(64),v=>v.target_digest='f'.repeat(64),v=>v.plan_digest='f'.repeat(64),
    v=>v.action='update',v=>v.expected_target_revision=1,v=>v.conflicts.push({code:'unexpected'}),
    v=>v.fields.body.sha256='bad',v=>v.fields.body.excerpt='x'.repeat(129),v=>v.read_only=false,v=>v.extra=true]){
    const bad=structuredClone(v);mutate(bad);
    assert.equal(validCandidateReview(bad,p,f.job),false);
  }
});

test('target content uses explicit UTF-8 page navigation and no background reads',async()=>{
  const {f,calls,reader:r}=setup();await r.open(f.target);assert.equal(calls.length,1);
  assert.equal(await r.read('body'),true);const first=r.snapshot().part,pages=[first.text];assert.equal(calls.length,2);
  assert.equal(await r.read('body','prev'),false);
  while(!r.snapshot().part.eof){assert.equal(await r.read('body','next'),true);pages.push(r.snapshot().part.text);}
  assert.equal(pages.join(''),f.body);assert.equal(await r.read('body','next'),false);
  assert.equal(await r.read('body','prev'),true);assert.equal(await r.read('body','first'),true);assert.deepEqual(r.snapshot().part,first);
  assert.equal(await r.read('related_labels'),true);assert.equal(r.snapshot().part.format,'json');
  assert.ok(calls.every(c=>[CANDIDATE_REVIEW,CANDIDATE_REVIEW_CONTENT].includes(c.method)));
});

test('target content rejects mismatched binding fingerprints encoding and byte ranges',async()=>{
  const {f,calls,reader:r}=setup();await r.open(f.target);await r.read('body');
  const v=r.snapshot().part,p=calls.at(-1).params;assert.equal(validCandidateReviewContent(v,p),true);
  for(const mutate of [v=>v.review.target_item_id=candidateId(998),v=>v.review.plan_digest='f'.repeat(64),v=>v.review_digest='f'.repeat(64),
    v=>v.field='title',v=>v.fingerprint.sha256='f'.repeat(64),v=>v.offset++,v=>v.next_offset--,v=>v.limit--,v=>v.eof=true,
    v=>v.text='x',v=>v.text='\ud800'+v.text.slice(1),v=>v.read_only=false,v=>v.requires_review=false,v=>v.format='json',v=>v.extra=true]){
    const bad=structuredClone(v);mutate(bad);assert.equal(validCandidateReviewContent(bad,p),false);
  }
});

test('target review and late content replies are discarded after authority job or capability changes',async()=>{
  for(const stage of ['review','content'])for(const change of [ctx=>({...ctx,key:'revoked'}),ctx=>({...ctx,ready:false}),
    ctx=>({...ctx,supported:false}),ctx=>({...ctx,contentSupported:false}),ctx=>({...ctx,job:null}),ctx=>({...ctx,job:{...ctx.job,revision:2}})]){
    let release,hold=stage==='review';const f=setup((method,p,fixture)=>{
      const value=method===CANDIDATE_REVIEW?fixture.review():fixture.content(p);
      return hold?new Promise(resolve=>{release=()=>resolve(value);}):value;
    });
    if(stage==='content'){await f.reader.open(f.f.target);hold=true;}
    const pending=stage==='review'?f.reader.open(f.f.target):f.reader.read('body');
    f.ctx=change(f.ctx);assert.equal(f.reader.snapshot().review,null);release();assert.equal(await pending,false);
    assert.equal(f.reader.snapshot().part,null);assert.equal(f.reader.snapshot().busy,false);
  }
});

test('target read failures clear content require explicit recheck and never retry or approve',async()=>{
  const f=setup((method,p,fixture)=>{if(method===CANDIDATE_REVIEW_CONTENT)throw Error('target changed');return fixture.review();});
  await f.reader.open(f.f.target);assert.equal(await f.reader.read('body'),false);assert.equal(f.reader.snapshot().review,null);
  assert.equal(await f.reader.read('body'),false);assert.equal(f.calls.length,2);
  assert.equal(await f.reader.open(candidateId(999)),false);assert.equal(f.calls.length,2);
  for(const field of ['ready','supported']){f.ctx={...f.ctx,[field]:false};assert.equal(await f.reader.open(f.f.target),false);}
  f.ctx={...f.ctx,ready:true,supported:true,job:null};assert.equal(f.reader.available(),false);
  assert.equal(validCandidateReview(f.f.review(),{},null),false);
});

test('target read failure invalidates a prior explicit confirmation without keeping partial field coverage',async()=>{
  const f=candidateReviewFixtures();let invalidated=[];
  const reader=createMergeCandidateReview({context:()=>({ready:true,supported:true,contentSupported:true,job:f.job}),
    onInvalidate:target=>invalidated.push(target),rpc:{call(method){if(method===CANDIDATE_REVIEW)return f.review();throw Error('source changed');}}});
  await reader.open(f.target);invalidated=[];assert.equal(await reader.read('body'),false);
  assert.deepEqual(invalidated,[f.target]);assert.deepEqual(reader.snapshot().coverage,{});assert.equal(reader.snapshot().review,null);
});
