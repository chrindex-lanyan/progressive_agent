import test from 'node:test';
import assert from 'node:assert/strict';
import {createMergeCandidates,validCandidateList,validCandidatePreview,CANDIDATE_LIST,CANDIDATE_PREVIEW} from '../../static/views/kb-merge-candidates.mjs';
import {candidateFixtures,candidateId} from './kb-merge-candidate-fixtures.mjs';

function setup(count=1,handler=null){
  const fixture=candidateFixtures(count),calls=[];
  let context={key:'session/authority',ready:true,supported:true,allowArchived:false,source:null,locked:false};
  const rpc={async call(method,params){calls.push({method,params});if(handler)return handler(method,params,fixture);return method===CANDIDATE_LIST?fixture.list(params.kind,params.offset):fixture.preview(params.candidates);}};
  const controller=createMergeCandidates({rpc,context:()=>context});
  return {fixture,calls,controller,get context(){return context;},set context(next){context=next;}};
}

test('candidate selection combines explicit source kinds across pages and only reads',async()=>{
  const f=setup(22),c=f.controller;assert.equal(f.calls.length,0);
  assert.equal(await c.read(),true);assert.equal(c.choose('draft',candidateId(1)),true);
  assert.equal(await c.read(20),true);assert.equal(c.choose('draft',candidateId(22)),true);
  assert.equal(c.setKind('proposal'),true);assert.equal(await c.read(),true);assert.equal(c.choose('proposal',candidateId(100)),true);
  assert.equal(await c.inspect(),true);const result=c.snapshot().preview;
  assert.equal(result.candidates.length,3);assert.equal(result.requires_review,true);
  const request=f.calls.at(-1);assert.equal(request.method,CANDIDATE_PREVIEW);assert.equal(request.params.expected_source_scope_id,f.fixture.policy.scope_id);
  assert.deepEqual(request.params.candidates.at(-1),{kind:'proposal',id:candidateId(100),expected_revision:1,expected_candidate_digest:'b'.repeat(64)});
  assert.ok(f.calls.every(call=>[CANDIDATE_LIST,CANDIDATE_PREVIEW].includes(call.method)));
  c.choose('proposal',candidateId(100));assert.equal(c.snapshot().preview,null);assert.equal(c.snapshot().selected.length,2);
});

test('candidate metadata and preview reject scope versions digests states and malformed rows',()=>{
  const f=setup(),page=f.fixture.list(),ctx=f.context;
  assert.equal(validCandidateList(page,ctx,'draft',0),true);
  for(const change of [v=>v.candidates.push(v.candidates[0]),v=>v.candidates[0].status='active',v=>v.source_scope_id=candidateId(999),
    v=>v.candidates[0].title.bytes=-1,v=>v.next_offset=20,v=>v.extra=true,v=>v.candidates[0]=null]){
    const bad=structuredClone(page);change(bad);assert.equal(validCandidateList(bad,ctx,'draft',0),false);
  }
  const selected=[...f.fixture.drafts,...f.fixture.proposals];
  const refs=selected.map(row=>({kind:row.kind,id:row.id,expected_revision:row.revision,...(row.kind==='proposal'?{expected_candidate_digest:row.candidate_digest}:{})}));
  const preview=f.fixture.preview(refs);assert.equal(validCandidatePreview(preview,ctx,selected,page),true);
  for(const change of [v=>v.selection[0].expected_revision=2,v=>v.selection[0]=null,v=>v.candidates[0]=null,v=>v.requires_review=false,
    v=>v.candidates[1].candidate_digest='f'.repeat(64),v=>v.candidates[0].status='active',v=>v.candidates[1].base.consistent=false,
    v=>v.candidates[0].fields.body.excerpt='x'.repeat(129),v=>v.candidates[0].review_issues=['unknown'],v=>v.source_workspace_id=candidateId(999),v=>v.snapshot_bytes=1048577]){
    const bad=structuredClone(preview);change(bad);assert.equal(validCandidatePreview(bad,ctx,selected,page),false);
  }
});

test('candidate reads clear selected content and discard late results after context or authority changes',async()=>{
  for(const change of [ctx=>({...ctx,key:'new authority'}),ctx=>({...ctx,ready:false}),ctx=>({...ctx,supported:false}),
    ctx=>({...ctx,allowArchived:true}),ctx=>({...ctx,source:{workspace_id:candidateId(2000)}})]){
    let release;const f=setup(1,(_method,params,fixture)=>new Promise(resolve=>{release=()=>resolve(fixture.list(params.kind,params.offset));}));
    const pending=f.controller.read();f.context=change(f.context);assert.equal(f.controller.snapshot().page,null);release();assert.equal(await pending,false);
    assert.equal(f.controller.snapshot().selected.length,0);assert.equal(f.controller.snapshot().busy,null);
  }
  let release;const f=setup(1,(method,params,fixture)=>method===CANDIDATE_LIST?fixture.list(params.kind,params.offset):new Promise(resolve=>{release=()=>resolve(fixture.preview(params.candidates));}));
  await f.controller.read();f.controller.choose('draft',candidateId(1));const pending=f.controller.inspect();
  f.context={...f.context,key:'revoked'};assert.equal(f.controller.snapshot().selected.length,0);release();assert.equal(await pending,false);assert.equal(f.controller.snapshot().preview,null);
});

test('candidate limits old Core and stale source errors never publish or retry',async()=>{
  const f=setup(65),c=f.controller;
  for(let offset=0;offset<65;offset+=20){await c.read(offset);for(const row of c.snapshot().page.candidates)c.choose(row.kind,row.id);}
  assert.equal(c.snapshot().selected.length,64);assert.equal(c.choose('draft',candidateId(65)),false);
  f.context={...f.context,supported:false};assert.equal(await c.read(),false);assert.equal(await c.inspect(),false);assert.equal(c.snapshot().selected.length,0);
  const stale=setup(1,(method,params,fixture)=>{if(method===CANDIDATE_LIST)return fixture.list(params.kind,params.offset);throw {message:'stale',data:{code:'kb_merge_candidate_stale'}};});
  await stale.controller.read();stale.controller.choose('draft',candidateId(1));assert.equal(await stale.controller.inspect(),false);
  assert.equal(stale.controller.snapshot().selected.length,0);assert.equal(stale.controller.snapshot().page,null);assert.equal(stale.calls.length,2);
});

test('candidate foreign inventory must match the explicitly selected source policy',async()=>{
  const f=setup(),p=f.fixture.policy;
  f.context={...f.context,source:{workspace_id:p.workspace_id,source_scope_id:p.scope_id,revision:p.workspace_revision,lifecycle:p.workspace_lifecycle,kb_archived:p.kb_archived}};
  assert.equal(await f.controller.read(),true);assert.equal(f.calls[0].params.source_workspace_id,p.workspace_id);
  f.controller.choose('draft',candidateId(1));assert.equal(await f.controller.inspect(),true);
  const wrong={...f.context,source:{...f.context.source,revision:2}};
  assert.equal(validCandidateList(f.fixture.list(),wrong,'draft',0),false);
});

test('active candidate selection requires its capability and preserves status identity and exclusions',async()=>{
  const s=setup(),c=s.controller;assert.equal(c.setKind('active'),false);assert.equal(s.calls.length,0);
  s.context={...s.context,activeSupported:true};assert.equal(c.setKind('active'),true);assert.equal(await c.read(),true);
  const page=c.snapshot().page;assert.equal(page.candidates[0].status,'active');assert.equal(c.snapshot().selected.length,0);
  c.choose('active',candidateId(101));assert.equal(await c.inspect(),true);const preview=c.snapshot().preview;
  assert.equal(preview.candidates[0].representation,'active_snapshot');assert.equal(preview.excluded.active_items,0);
  assert.equal(preview.excluded.draft_items,1);assert.equal(preview.excluded.pending_proposals,1);
  const reference=s.calls.at(-1).params.candidates[0];assert.deepEqual(reference,{kind:'active',id:candidateId(101),expected_revision:1});
  assert.equal(validCandidateList(page,{...s.context,activeSupported:false},'active',0),false);
  for(const change of [v=>v.candidates[0].status='draft',v=>v.candidates[0].representation='draft_snapshot',v=>v.candidates[0].base={item_id:candidateId(101)}]){
    const bad=structuredClone(preview);change(bad);assert.equal(validCandidatePreview(bad,s.context,[page.candidates[0]],page),false);
  }
  s.context={...s.context,activeSupported:false};assert.equal(c.snapshot().selected.length,0);assert.equal(await c.read(),false);
  assert.equal(c.snapshot().kind,'active','capability loss must not silently switch the selected source type');
});

test('candidate recovery drops stale selection bindings before an explicit fresh read',async()=>{
  for(const phase of ['list','preview']){
    const f=setup(),c=f.controller;
    assert.equal(await c.read(),true);c.choose('draft',candidateId(1));
    f.fixture.policy.workspace_revision=2;
    assert.equal(await (phase==='list'?c.read():c.inspect()),false);
    assert.equal(c.snapshot().selected.length,0,'failed identity check must drop stale selected references');
    assert.equal(c.snapshot().page,null);assert.equal(c.snapshot().preview,null);assert.equal(c.snapshot().busy,null);
    assert.equal(f.calls.length,2,'failed read must not retry or silently adopt a newer source');
    assert.equal(await c.read(),true,'the next explicit read can accept the refreshed source identity');
    assert.equal(c.snapshot().page.source_policy.workspace_revision,2);
    c.choose('draft',candidateId(1));assert.equal(await c.inspect(),true);
  }
});
