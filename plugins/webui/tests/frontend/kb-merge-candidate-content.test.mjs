import test from 'node:test';
import assert from 'node:assert/strict';
import {createMergeCandidateContent,validCandidateContent,CANDIDATE_CONTENT,CANDIDATE_CONTENT_BYTES} from '../../static/views/kb-merge-candidate-content.mjs';
import {candidateContentFixtures,candidateId} from './kb-merge-candidate-fixtures.mjs';

function setup(handler=null){
  const fixture=candidateContentFixtures(),calls=[],stale=[];
  const selected=[{kind:'draft',id:candidateId(1),expected_revision:1},
    {kind:'proposal',id:candidateId(100),expected_revision:1,expected_candidate_digest:'b'.repeat(64)}];
  let ctx={key:'authority/session',supported:true,locked:false,source_workspace_id:undefined,preview:fixture.preview(selected)};
  const rpc={async call(method,params){calls.push({method,params});return handler?handler(params,fixture):fixture.content(params);}};
  const reader=createMergeCandidateContent({rpc,context:()=>ctx,onStale:message=>{stale.push(message);ctx={...ctx,preview:null};}});
  return {fixture,calls,stale,reader,get ctx(){return ctx;},set ctx(value){ctx=value;}};
}

test('candidate original content reconstructs UTF-8 pages with explicit next previous and first reads',async()=>{
  const f=setup(),r=f.reader;assert.equal(f.calls.length,0);
  assert.equal(await r.open('draft',candidateId(1),'body'),true);
  const first=r.snapshot().part;assert.ok(Buffer.byteLength(first.text)<=CANDIDATE_CONTENT_BYTES);
  assert.equal(first.eof,false);assert.equal(await r.read('prev'),false);
  const pages=[first.text];
  while(!r.snapshot().part.eof){assert.equal(await r.read('next'),true);pages.push(r.snapshot().part.text);}
  assert.equal(pages.join(''),f.fixture.body);assert.equal(await r.read('next'),false);
  assert.equal(await r.read('prev'),true);assert.equal(r.snapshot().part.offset,first.next_offset);
  assert.equal(await r.read('first'),true);assert.deepEqual(r.snapshot().part,first);
  const params=f.calls[0].params;
  assert.deepEqual(params.expected_source_policy,f.ctx.preview.source_policy);assert.equal(params.candidate.kind,'draft');
  assert.equal(params.expected_source_scope_id,f.ctx.preview.source_scope_id);
  assert.ok(f.calls.every(c=>c.method===CANDIDATE_CONTENT));
});

test('candidate original content treats proposal reasons and collections as explicit source fields',async()=>{
  const f=setup(),r=f.reader;
  assert.equal(await r.open('proposal',candidateId(100),'reason'),true);assert.equal(r.snapshot().part.text,f.fixture.reason);
  assert.equal(f.calls.at(-1).params.candidate.expected_candidate_digest,'b'.repeat(64));
  assert.equal(await r.open('proposal',candidateId(100),'body'),false,'omitted proposal patch fields cannot be filled in');
  assert.equal(await r.open('draft',candidateId(1),'related_labels'),true);
  assert.equal(r.snapshot().part.format,'json');assert.equal(r.snapshot().part.text,f.fixture.labels);
  assert.equal(await r.open('draft',candidateId(1),'reason'),false);
  f.ctx={...f.ctx,source_workspace_id:f.fixture.policy.workspace_id};
  assert.equal(await r.open('draft',candidateId(1),'body'),true);
  assert.equal(f.calls.at(-1).params.source_workspace_id,f.fixture.policy.workspace_id);
});

test('candidate original pages reject identity digest policy ranges extra fields and isolated surrogates',async()=>{
  const f=setup();await f.reader.open('draft',candidateId(1),'body');
  const args=f.calls[0].params,value=f.reader.snapshot().part;
  assert.equal(validCandidateContent(value,args),true);
  for(const mutate of [v=>v.candidate.expected_revision++,v=>v.field='title',v=>v.source_digest='f'.repeat(64),
    v=>v.source_workspace_id=candidateId(999),v=>v.source_scope_id=candidateId(998),v=>v.source_policy.workspace_revision++,
    v=>v.fingerprint.sha256='f'.repeat(64),v=>v.offset++,v=>v.next_offset--,v=>v.limit--,v=>v.eof=true,
    v=>v.text='x',v=>v.text='\ud800'+v.text.slice(1),v=>v.read_only=false,v=>v.requires_review=false,v=>v.format='json',v=>v.extra=true]){
    const bad=structuredClone(value);mutate(bad);assert.equal(validCandidateContent(bad,args),false);
  }
});

test('candidate original pages discard late first and next responses after authority selection or capability changes',async()=>{
  for(const stage of ['first','next'])for(const change of [ctx=>({...ctx,key:'revoked'}),ctx=>({...ctx,supported:false}),
    ctx=>({...ctx,preview:null}),ctx=>({...ctx,preview:{...ctx.preview,preview_digest:'f'.repeat(64)}})]){
    let release,hold=stage==='first';const f=setup((params,fixture)=>hold?new Promise(resolve=>{release=()=>resolve(fixture.content(params));}):fixture.content(params));
    if(stage==='next'){await f.reader.open('draft',candidateId(1),'body');hold=true;}
    const pending=stage==='first'?f.reader.open('draft',candidateId(1),'body'):f.reader.read('next');
    f.ctx=change(f.ctx);assert.equal(f.reader.snapshot().part,null);release();assert.equal(await pending,false);
    assert.equal(f.reader.snapshot().chosen,null);assert.equal(f.reader.snapshot().busy,false);
  }
});

test('candidate original read failures clear pages and stale sources require a new parent preview without retries',async()=>{
  for(const code of ['kb_merge_candidate_stale','kb_merge_candidate_content_stale','kb_merge_candidate_policy_stale','kb_merge_candidate_source_mismatch','kb_scope_archived']){
    const f=setup(()=>{throw {message:'Source changed',data:{code}};});
    assert.equal(await f.reader.open('draft',candidateId(1),'body'),false);assert.equal(f.stale.length,1);
    assert.equal(f.reader.snapshot().part,null);assert.equal(f.reader.snapshot().chosen,null);assert.equal(f.calls.length,1);
  }
  const f=setup((params,fixture)=>({...fixture.content(params),offset:1}));
  assert.equal(await f.reader.open('draft',candidateId(1),'body'),false);assert.equal(f.reader.snapshot().part,null);assert.equal(f.stale.length,0);
  f.ctx={...f.ctx,supported:false};assert.equal(await f.reader.open('draft',candidateId(1),'body'),false);assert.equal(await f.reader.read(),false);
  f.ctx={...f.ctx,supported:true,locked:true};assert.equal(await f.reader.open('draft',candidateId(1),'body'),false);
  assert.equal(f.calls.length,1);
});
