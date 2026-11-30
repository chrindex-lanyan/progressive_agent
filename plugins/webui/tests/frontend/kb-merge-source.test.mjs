import test from 'node:test';
import assert from 'node:assert/strict';
import {validSourcePolicy,sameSourcePolicy,validSourcePreview,sourcePolicyText} from '../../static/views/kb-merge-source.mjs';
const uuid=n=>'12345678-1234-4234-8234-'+n.toString(16).padStart(12,'0');
const policy=()=>({version:1,allow_archived_source:true,workspace_id:uuid(1),scope_id:uuid(2),workspace_revision:3,workspace_lifecycle:'active',kb_archived:true});
function preview(){const p=policy();return {source_scope_id:p.scope_id,source_digest:'a'.repeat(64),selection:{source_policy:p},
  source_snapshot:{workspace_id:p.workspace_id,scope_id:p.scope_id,digest:'a'.repeat(64),selection:{source_policy:structuredClone(p)}}};}

test('archive source policy accepts only complete versioned policy bound to this scope',()=>{
  const p=policy();assert.equal(validSourcePolicy(p,p.scope_id),true);
  for(const [field,value] of [['version',3],['allow_archived_source',false],['workspace_id',uuid(0).replace('12345678-1234-4234-8234','00000000-0000-0000-0000')],
    ['workspace_revision',0],['workspace_revision',Number.MAX_SAFE_INTEGER+1],['workspace_lifecycle','restoring'],['kb_archived','true'],['extra',true]]) {
    assert.equal(validSourcePolicy({...p,[field]:value},p.scope_id),false,field);
  }
  for(const field of Object.keys(p)){const v={...p};delete v[field];assert.equal(validSourcePolicy(v,p.scope_id),false,field);}
  assert.equal(validSourcePolicy(p,uuid(9)),false);assert.equal(validSourcePolicy(null,p.scope_id),false);
});

test('foreign source policy binds selected identity and active or archived opt-in without changing legacy preview',()=>{
  const r=preview(),p=r.selection.source_policy;
  p.version=2;p.allow_archived_source=false;p.kb_archived=false;
  r.source_snapshot.selection.source_policy=structuredClone(p);
  const source={workspace_id:p.workspace_id,source_scope_id:p.scope_id,revision:p.workspace_revision,lifecycle:'active',kb_archived:false};
  assert.equal(validSourcePreview(r,false,false,source),true);
  assert.equal(validSourcePreview(r,false,false),false);
  for(const [key,value] of [['workspace_id',uuid(9)],['source_scope_id',uuid(9)],['revision',4],['lifecycle','archived'],['kb_archived',true]]) {
    assert.equal(validSourcePreview(r,false,false,{...source,[key]:value}),false,key);
  }
  assert.equal(validSourcePreview(r,true,false,source),false);
  for(const item of [r.selection.source_policy,r.source_snapshot.selection.source_policy])item.allow_archived_source=true;
  assert.equal(validSourcePreview(r,true,false,source),true);
});

test('archive source preview binds workspace scope digest state and nested selection',()=>{
  assert.equal(validSourcePreview(preview(),true,true),true);
  for(const change of [r=>r.source_snapshot.workspace_id=uuid(9),r=>r.source_snapshot.scope_id=uuid(9),
    r=>r.source_snapshot.digest='b'.repeat(64),r=>r.source_snapshot.selection.source_policy.workspace_revision++,
    r=>delete r.selection.source_policy]) {const r=preview();change(r);assert.equal(validSourcePreview(r,true,true),false);}
  assert.equal(validSourcePreview(preview(),true,false),false);
  assert.equal(validSourcePreview(preview(),false,true),false);
  assert.equal(validSourcePreview({selection:{}},false,true),true);
});

test('archive source full workspace and KB archive are separate facts',()=>{
  const r=preview();for(const p of [r.selection.source_policy,r.source_snapshot.selection.source_policy]){p.kb_archived=false;p.workspace_lifecycle='archived';}
  assert.equal(validSourcePreview(r,true,true),true);assert.match(sourcePolicyText(r.selection.source_policy),/工作区已归档.*知识库未单独归档/);
  for(const p of [r.selection.source_policy,r.source_snapshot.selection.source_policy])p.workspace_lifecycle='active';
  assert.equal(validSourcePreview(r,true,false),true);assert.equal(validSourcePreview(r,true,true),false);
});

test('archive source policy comparison rejects substitution and downgrade without depending on key order',()=>{
  const p=policy();assert.equal(sameSourcePolicy(p,Object.fromEntries(Object.entries(p).reverse())),true);
  assert.equal(sameSourcePolicy(undefined,undefined),true);
  assert.equal(sameSourcePolicy(p,undefined),false);assert.equal(sameSourcePolicy(undefined,p),false);
  assert.equal(sameSourcePolicy(p,{...p,workspace_revision:4}),false);assert.equal(sameSourcePolicy(null,null),false);
  assert.equal(sourcePolicyText({}), '');
});
