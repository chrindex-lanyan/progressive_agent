import test from 'node:test';
import assert from 'node:assert/strict';
import {createMergeCollectionPages,validCollectionMetadata,MERGE_COLLECTION_QUERY} from '../../static/views/kb-merge-collections.mjs';
const uuid=n=>'12345678-1234-4234-8234-'+n.toString(16).padStart(12,'0');
function setup(handler) {
  const entries=Array.from({length:23},(_,i)=>({source_ref:null,target_ref:null,action:'add',before:null,
    after:{excerpt:'Label '+i,bytes:('Label '+i).length,sha256:i.toString(16).padStart(64,'0'),truncated:false}}));
  const counts={add:23,update:0,unchanged:0,retain:0,conflict:0};
  const row={source_item_id:uuid(3),source_revision:2,target_item_id:uuid(4),expected_target_revision:5,
    collection_changes:{related_labels:{total:23,counts,entries:entries.slice(0,20)}}};
  const job={id:uuid(1),plan_digest:'a'.repeat(64),collection_details:{version:1,digest:'b'.repeat(64)},
    source_scope_id:uuid(6),target_scope_id:uuid(7),target_changes:[row]};
  const ctx={key:'authority-session-workspace',ready:true,supported:true,job,source_workspace_id:uuid(8)};
  const reply=offset=>({version:1,job_id:job.id,plan_digest:job.plan_digest,details_digest:job.collection_details.digest,
    source_workspace_id:uuid(8),source_scope_id:job.source_scope_id,target_scope_id:job.target_scope_id,
    source_item_id:row.source_item_id,source_revision:2,target_item_id:row.target_item_id,expected_target_revision:5,
    collection:'related_labels',counts,total:23,offset,limit:20,next_offset:offset===0?20:null,entries:entries.slice(offset,offset+20)});
  const calls=[];const pages=createMergeCollectionPages({context:()=>ctx,rpc:{call:async(method,params)=>{
    calls.push({method,params});return handler?handler(reply(params.offset),params):structuredClone(reply(params.offset));
  }}});
  return {ctx,pages,calls,reply,read:(offset=0)=>pages.read(uuid(3),'related_labels',offset)};
}

test('collection pages explicitly bind saved identities and preserve the exact last page',async()=>{
  const s=setup();assert.equal(s.calls.length,0);assert.equal(await s.read(),true);
  assert.deepEqual(s.calls[0],{method:MERGE_COLLECTION_QUERY,params:{source_workspace_id:uuid(8),job_id:uuid(1),
    plan_digest:'a'.repeat(64),expected_details_digest:'b'.repeat(64),source_item_id:uuid(3),collection:'related_labels',offset:0,limit:20}});
  assert.equal(s.pages.snapshot().page.next_offset,20);assert.equal(await s.read(20),true);
  assert.equal(s.pages.snapshot().page.entries.length,3);assert.equal(s.pages.snapshot().page.next_offset,null);
  assert.equal(await s.read(24),false);assert.equal(s.calls.length,2);
});

test('collection pages reject substitutions in identity digest revision counts or page shape',async()=>{
  const changes=[['job_id',uuid(99)],['plan_digest','c'.repeat(64)],['details_digest','c'.repeat(64)],
    ['source_workspace_id',uuid(99)],['source_scope_id',uuid(99)],['target_scope_id',uuid(99)],
    ['source_item_id',uuid(99)],['target_item_id',uuid(99)],['source_revision',3],['expected_target_revision',6],
    ['collection','evidence'],['total',24],['offset',20],['limit',19],['next_offset',null],['extra',true]];
  for(const [key,value] of changes){const s=setup(reply=>({...reply,[key]:value}));assert.equal(await s.read(),false,key);assert.equal(s.pages.snapshot().page,null);}
  for(const change of [r=>r.entries.pop(),r=>r.entries[0].after.excerpt='substituted',r=>r.counts.add=22,
    r=>r.entries[1]=r.entries[0],r=>r.entries[0].source_ref=uuid(2)]){
    const s=setup(reply=>{const r=structuredClone(reply);change(r);return r;});assert.equal(await s.read(),false);
  }
});

test('collection pages discard delayed results across scope session authority source job or capability changes',async()=>{
  const changes=[c=>c.key='revoked-or-reconnected',c=>c.ready=false,c=>c.supported=false,
    c=>c.source_workspace_id=uuid(9),c=>c.job={...c.job,id:uuid(9)},c=>c.job={...c.job,collection_details:{version:1,digest:'c'.repeat(64)}}];
  for(const change of changes){let finish;const s=setup(reply=>new Promise(resolve=>finish=()=>resolve(reply)));
    const pending=s.read();change(s.ctx);finish();assert.equal(await pending,false);
    assert.equal(s.pages.snapshot().page,null);assert.equal(s.pages.snapshot().busy,false);
  }
});

test('old jobs old Core and absent authority never request reconstructed pages',async()=>{
  for(const change of [c=>c.job=null,c=>delete c.job.collection_details,c=>c.job.collection_details=null,
    c=>c.job.collection_details={version:2,digest:'a'.repeat(64)},c=>c.supported=false,c=>c.ready=false]){
    const s=setup();change(s.ctx);assert.equal(await s.read(),false);assert.equal(s.calls.length,0);
  }
  for(const value of [undefined,null,{version:1,digest:'a'.repeat(64)}])assert.equal(validCollectionMetadata(value),true);
  for(const value of [{},false,{version:1,digest:'bad'},{version:1,digest:'a'.repeat(64),record:[]}])assert.equal(validCollectionMetadata(value),false);
});

test('failed page read clears prior page without retry grant or target lookup',async()=>{
  let fail=false;const s=setup(reply=>{if(fail)throw {data:{code:'kb_merge_collection_unavailable'}};return structuredClone(reply);});
  await s.read();fail=true;assert.equal(await s.read(20),false);assert.equal(s.pages.snapshot().page,null);
  assert.match(s.pages.snapshot().message,/不能从当前目标重建历史/);assert.equal(s.calls.length,2);
  assert.ok(s.calls.every(call=>call.method===MERGE_COLLECTION_QUERY));
});
