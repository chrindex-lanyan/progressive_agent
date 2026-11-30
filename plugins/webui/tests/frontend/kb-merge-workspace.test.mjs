import test from 'node:test';
import assert from 'node:assert/strict';
import {createMergeWorkspaceSource,sourceMetadataValid,sourceGrantValid} from '../../static/views/kb-merge-workspace.mjs';
const uuid=n=>'12345678-1234-4234-8234-'+n.toString(16).padStart(12,'0');
const source=(n=2)=>({workspace_id:uuid(n),source_scope_id:uuid(n+10),revision:1,lifecycle:'active',kb_archived:false,workspace_dir:'/source/'+n,path_utf8:true,path_truncated:false});
const grant=(n=2,g=99)=>({grant_id:uuid(g),subject:'client',created_by:'client',created_at:'2026-11-09T00:00:00Z',scope:'read',target:'workspace_kb',consumer_workspace_id:uuid(1),source_workspace_id:uuid(n),source_scope_id:uuid(n+10),source_workspace_revision:1});
function fixture(handler) {
  const ctx={key:'a',supported:true,locked:false},calls=[],invalidations=[];
  const rpc={call:async(method,params)=>{calls.push({method,params});if(handler){const r=handler(method,params);if(r!==undefined)return await r;}
    if(method==='kb.merge.sources')return {current_workspace_id:uuid(1),limit:20,sources:[source()],next_after:null};
    if(method==='grant.grant')return {target:'workspace_kb',grants:[grant()]};
    if(method==='grant.revoke')return {revoked:true,grant:grant()};
    if(method==='kb.merge.source.items')return {source_workspace_id:uuid(2),source_scope_id:uuid(12),offset:0,limit:20,total:1,next_offset:null,items:[{id:uuid(20),title:'Private title',revision:1,status:'active'}]};
    throw Error(method);
  }};
  const view=createMergeWorkspaceSource({rpc,context:()=>ctx,onInvalidate:m=>invalidations.push(m)});
  return {ctx,calls,view,invalidations};
}
async function choose(f){assert.equal(await f.view.catalog(),true);assert.equal(f.view.choose(uuid(2)),true);}

test('source choice does not read contents or issue grants; authorization and item reads are explicit',async()=>{
  const f=fixture();await choose(f);assert.equal(f.view.ready(),false);assert.deepEqual(f.calls.map(c=>c.method),['kb.merge.sources']);
  assert.equal(await f.view.readItems(),false);assert.equal(await f.view.grant(),true);assert.equal(f.view.ready(),true);
  const params=f.calls.find(c=>c.method==='grant.grant').params;
  assert.equal(params.confirm,true);assert.equal(params.source_workspace_id,uuid(2));assert.equal(params.source_scope_id,uuid(12));assert.equal(params.expected_source_revision,1);assert.deepEqual(params.scopes,['read']);assert.ok(params.operation_id);
  assert.equal(await f.view.readItems(),true);assert.equal(f.view.snapshot().items[0].title,'Private title');
  assert.equal(await f.view.revoke(),true);assert.equal(f.view.ready(),false);assert.deepEqual(f.view.snapshot().items,[]);assert.equal(f.view.snapshot().selected.workspace_id,uuid(2));
  // The RPC acknowledgment is enough even when its notification arrives late.
  f.view.setGrants({grants:[grant()]});assert.equal(f.view.ready(),false);
  f.view.setGrants({grants:[grant(2,100)]});assert.equal(f.view.ready(),true);
});

test('source metadata and grant identity validators reject substitution and unsupported scope',()=>{
  assert.equal(sourceMetadataValid(source()),true);assert.equal(sourceGrantValid(grant()),true);
  for(const change of [{revision:0},{lifecycle:'restoring'},{workspace_dir:'x'.repeat(1025)},{kb_archived:'false'}])assert.equal(sourceMetadataValid({...source(),...change}),false);
  for(const change of [{scope:'write'},{target:'global'},{source_scope_id:''},{consumer_workspace_id:uuid(2)},{source_workspace_revision:0}])assert.equal(sourceGrantValid({...grant(),...change}),false);
});

test('late source reads and grant responses cannot repopulate a new connection',async()=>{
  for(const method of ['grant.grant','kb.merge.source.items']) {
    let resolve;const deferred=new Promise(r=>resolve=r);let hold=false;
    const f=fixture(m=>m===method && hold ? deferred : undefined);await choose(f);if(method!=='grant.grant')await f.view.grant();
    hold=true;const pending=method==='grant.grant'?f.view.grant():f.view.readItems();f.ctx.key='new-connection';
    resolve(method==='grant.grant'?{target:'workspace_kb',grants:[grant()]}:{source_workspace_id:uuid(2),source_scope_id:uuid(12),offset:0,limit:20,total:0,next_offset:null,items:[]});
    assert.equal(await pending,false);assert.equal(f.view.ready(),false);assert.equal(f.view.snapshot().selected.workspace_id,uuid(2));assert.equal(f.view.snapshot().selectedCurrent,false);assert.deepEqual(f.view.snapshot().items,[]);
  }
});

test('source revocation defeats an already issued grant response and stale grant list',async()=>{
  let resolve;const pending=new Promise(r=>resolve=r);const f=fixture(m=>m==='grant.grant'?pending:undefined);await choose(f);
  const issued=f.view.grant();f.view.noteRevoked({target:'workspace_kb',scope:'read',grant_id:uuid(99)});resolve({target:'workspace_kb',grants:[grant()]});
  assert.equal(await issued,false);f.view.setGrants({grants:[grant()]});assert.equal(f.view.ready(),false);
  f.view.setGrants({grants:[grant(2,100)]});assert.equal(f.view.ready(),true);
  f.view.setGrants({grants:[]});assert.equal(f.view.ready(),false);assert.ok(f.invalidations.length>=3);
});

test('source choice is immutable while a job needs reconciliation but regrant is still explicit',async()=>{
  const f=fixture();await choose(f);f.ctx.locked=true;
  assert.equal(f.view.choose(''),false);assert.equal(await f.view.grant(),true);
  assert.equal(await f.view.readItems(),false);assert.equal(f.view.snapshot().selected.workspace_id,uuid(2));
  assert.equal(await f.view.revoke(),true);
});

test('source failure and older Core retain the selected workspace instead of falling back',async()=>{
  let fail=false;const f=fixture(m=>m==='kb.merge.sources'&&fail?Promise.reject(Error('offline')):undefined);await choose(f);fail=true;
  assert.equal(await f.view.catalog(),false);assert.equal(f.view.snapshot().selected.workspace_id,uuid(2));
  f.ctx.supported=false;assert.equal(await f.view.grant(),false);assert.equal(f.view.ready(),false);
  f.ctx.locked=true;assert.equal(f.view.choose(''),false);
  f.ctx.locked=false;assert.equal(f.view.choose(''),true);assert.equal(f.view.ready(),true);
});

test('source item page rejects wrong source and content-bearing oversized metadata',async()=>{
  for(const change of [r=>r.source_workspace_id=uuid(3),r=>r.source_scope_id=uuid(3),r=>r.items[0].title='x'.repeat(4097),r=>r.items[0].revision=0,r=>r.next_offset=1]) {
    const f=fixture(m=>{if(m!=='kb.merge.source.items')return;const r={source_workspace_id:uuid(2),source_scope_id:uuid(12),offset:0,limit:20,total:1,next_offset:null,items:[{id:uuid(20),title:'Private',revision:1,status:'active'}]};change(r);return r;});
    await choose(f);await f.view.grant();assert.equal(await f.view.readItems(),false);assert.deepEqual(f.view.snapshot().items,[]);
  }
});

test('grant response cannot replace the selected source or imply global read',async()=>{
  const f=fixture(m=>m==='grant.grant'?{target:'workspace_kb',grants:[grant(3)]}:undefined);await choose(f);
  assert.equal(await f.view.grant(),false);assert.equal(f.view.ready(),false);assert.equal(f.calls.filter(c=>c.method==='grant.grant').length,1);
  assert.equal(f.view.snapshot().selected.workspace_id,uuid(2));
});
