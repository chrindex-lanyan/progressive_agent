import test from 'node:test';
import assert from 'node:assert/strict';
import {createKbOrganization,validOrganization,validOrganizationPage,ORGANIZE,ORGANIZATION_GET,ORGANIZATION_CANCEL,ORGANIZATION_LIST,ORGANIZATION_CAPABILITIES} from '../../static/views/kb-organization.mjs';
import {candidateReviewFixtures,candidateId} from './kb-merge-candidate-fixtures.mjs';
import {organizationRecord,completedOrganization,organizationPage,organizationSelection} from './kb-organization-fixtures.mjs';

function setup(handler){
  const {job}=candidateReviewFixtures(2),record=organizationRecord(job),calls=[],opened=[];
  const ctx={key:'source-generation',ready:true,accountingReady:true,locked:false,job,session_id:record.session_id,
    source:{workspace_id:record.source_workspace_id,scope_id:record.source_scope_id},models:[organizationSelection],capabilities:new Set(ORGANIZATION_CAPABILITIES)};
  let invalidations=0;
  const controller=createKbOrganization({context:()=>ctx,newId:()=>record.operation_id,onInvalidate:()=>invalidations++,onOpen:id=>{opened.push(id);return true;},
    rpc:{call:async(method,params)=>{calls.push({method,params});return handler?handler(method,params,record):structuredClone(record);}}});
  controller.setSelection(organizationSelection);
  return {ctx,record,job,controller,calls,opened,invalidations:()=>invalidations};
}

test('organization metadata rejects body leakage, wrong bindings and invalid completion without exposing private input',()=>{
  const s=setup();assert.equal(validOrganization(s.record,s.ctx.source),true);
  for(const change of [v=>v.source_workspace_id=candidateId(99),v=>v.source_scope_id=candidateId(98),v=>v.version=2,v=>v.instructions='secret',
    v=>v.candidate_job_id=candidateId(44),v=>v.automatic_retry=true,v=>v.parent_revision=0,v=>v.source_unchanged=false,v=>v.requires_review=false,
    v=>v.status='completed',v=>v.request_fingerprint={bytes:1,sha256:'bad'},v=>v.selection.approve=true,v=>v.created_at='bad']){
    const value=structuredClone(s.record);change(value);assert.equal(validOrganization(value,s.ctx.source),false);
  }
  const complete=completedOrganization(s.record);assert.equal(validOrganization(complete,s.ctx.source),true);
  complete.candidate_job_id=complete.parent_job_id;assert.equal(validOrganization(complete,s.ctx.source),false);
});

test('organization requires an enabled explicit model, active accounting session, readable unchanged candidate and bounded instructions',async()=>{
  const s=setup(),c=s.controller;c.setSelection(null);assert.equal(c.canStart(),false);assert.equal(await c.start(),false);assert.equal(s.calls.length,0);
  c.setSelection(organizationSelection);assert.equal(c.canStart(),true);
  c.setInstructions('🙂'.repeat(1025));assert.equal(c.canStart(),false);c.setInstructions('🙂'.repeat(1024));assert.equal(c.canStart(),true);
  for(const field of ['ready','accountingReady','organizeSupported']){s.ctx[field]=false;assert.equal(await c.start(),false);s.ctx[field]=true;c.setSelection(organizationSelection);}
  s.ctx.models=[];assert.equal(c.canStart(),false);s.ctx.models=[organizationSelection];
  s.ctx.job={...s.job,status:'cancelled'};assert.equal(c.canStart(),false);s.ctx.job=s.job;
  s.ctx.locked=true;assert.equal(await c.start(),false);s.ctx.locked=false;
  for(const cap of ORGANIZATION_CAPABILITIES){s.ctx.capabilities.delete(cap);assert.equal(await c.start(),false);s.ctx.capabilities.add(cap);c.setSelection(organizationSelection);}
  assert.equal(s.calls.length,0);
});

test('organization sends one exact request, withdraws confirmation and only opens completed candidates after an explicit action',async()=>{
  let complete=false;
  const s=setup((method,_p,row)=>method===ORGANIZATION_GET&&complete?completedOrganization(row):structuredClone(row)),c=s.controller;
  c.setInstructions('保留原意');const initial=s.invalidations();assert.equal(await c.start(),true);assert.equal(s.invalidations(),initial+1);
  assert.deepEqual(s.calls[0],{method:ORGANIZE,params:{operation_id:s.record.operation_id,session_id:s.record.session_id,job_id:s.job.id,
    plan_digest:s.job.plan_digest,expected_revision:1,selection:organizationSelection,instructions:'保留原意'}});
  assert.equal(c.blocks(s.job),true);assert.equal(await c.start(),false);assert.equal(await c.open(),false);assert.deepEqual(s.opened,[]);
  complete=true;assert.equal(await c.get(),true);assert.equal(c.blocks(s.job),true);assert.deepEqual(s.opened,[]);
  assert.equal(await c.open(),true);assert.deepEqual(s.opened,[candidateId(8100)]);assert.equal(s.calls.length,2);
  s.ctx.job={...s.job,id:candidateId(8100)};assert.equal(c.blocks(s.ctx.job),false);
});

test('ambiguous organization is queried by its saved operation, never regenerated automatically or accepted with a changed parent',async()=>{
  let wrong=true;
  const s=setup((method,_p,row)=>{if(method===ORGANIZE)throw Error('response lost');return completedOrganization({...row,...wrong?{parent_job_id:candidateId(1)}:{}});}),c=s.controller;
  assert.equal(await c.start(),false);assert.equal(c.blocks(s.job),true);assert.equal(await c.start(),false);assert.equal(s.calls.length,1);
  assert.equal(await c.get(),false);assert.ok(c.snapshot().unknown);assert.deepEqual(s.opened,[]);
  wrong=false;assert.equal(await c.get(),true);assert.equal(c.snapshot().unknown,null);assert.equal(c.snapshot().record.status,'completed');
  assert.equal(s.calls.filter(c=>c.method===ORGANIZE).length,1);
});

test('discoverable organization history pages survive page reload through server reads without a model request',async()=>{
  const rows=Array.from({length:21},(_,i)=>organizationRecord(candidateReviewFixtures(2).job,candidateId(8000+i),{status:'cancelled'}));
  const s=setup((method,p)=>{assert.equal(method,ORGANIZATION_LIST);const selected=p.after?rows.slice(20):rows.slice(0,20);
    return organizationPage(selected,p,{total:21,next_after:p.after?null:rows[19].operation_id});}),c=s.controller;
  assert.equal(await c.read(),true);const first=c.snapshot().page;assert.equal(first.operations.length,20);assert.equal(s.calls.length,1);
  assert.equal(await c.read(candidateId(3)),false);assert.equal(await c.read(first.next_after),true);assert.equal(c.snapshot().page.operations.length,1);
  c.reset();assert.equal(c.snapshot().page,null);assert.equal(await c.read(),true);assert.equal(s.calls.every(x=>x.method===ORGANIZATION_LIST),true);
  const p={limit:20},page=organizationPage(rows.slice(0,20),p,{total:21,next_after:rows[19].operation_id});
  for(const mutate of [v=>v.after=candidateId(1),v=>v.operations[0].instructions='secret',v=>v.operations.reverse(),v=>v.operations.push(rows[20]),
    v=>v.total=129,v=>v.next_after=rows[20].operation_id,v=>v.source_scope_id=candidateId(2)]){
    const bad=structuredClone(page);mutate(bad);assert.equal(validOrganizationPage(bad,p,s.ctx.source),false);
  }
});

test('late organization replies cannot restore records or instructions after source session connection grant or capability changes',async()=>{
  for(const change of [ctx=>ctx.key='connection-2',ctx=>ctx.ready=false,ctx=>ctx.source_workspace_id=candidateId(55),
    ctx=>ctx.session_id=candidateId(77),ctx=>ctx.capabilities.delete(ORGANIZATION_LIST)]){
    let resolve;const s=setup(()=>new Promise(r=>resolve=r)),c=s.controller;c.setInstructions('private draft');
    const pending=c.start();assert.equal(await c.start(),false);change(s.ctx);c.sync();resolve(s.record);
    assert.equal(await pending,false);assert.equal(c.snapshot().record,null);assert.equal(c.snapshot().unknown,null);assert.equal(c.snapshot().instructions,'');
    assert.equal(c.snapshot().busy,null);assert.equal(s.calls.length,1);assert.equal(s.opened.length,0);
  }
});

test('cancellation reconciles the completion race without opening or applying the saved result',async()=>{
  for(const done of [false,true]){
    const s=setup((method,_p,row)=>method===ORGANIZATION_CANCEL?(done?completedOrganization(row):{...row,status:'cancelled'}):row),c=s.controller;
    assert.equal(await c.start(),true);assert.equal(await c.cancel(),true);assert.equal(s.calls.length,2);
    assert.equal(c.snapshot().record.status,done?'completed':'cancelled');assert.equal(c.blocks(s.job),done);assert.equal(s.opened.length,0);
    assert.equal(await c.cancel(),false);assert.equal(s.calls.length,2);
  }
});

test('list and refresh reject mutated operation identity and completed asset fingerprints',async()=>{
  let mode='start';const s=setup((method,p,row)=>{
    const done=completedOrganization(row);
    if(mode==='changed'){done.response_fingerprint.sha256='e'.repeat(64);return method===ORGANIZATION_LIST?organizationPage([done],p):done;}
    return mode==='complete'?done:row;
  }),c=s.controller;
  await c.start();mode='complete';assert.equal(await c.get(),true);mode='changed';
  assert.equal(await c.get(),false);assert.equal(await c.read(),false);assert.equal(c.snapshot().record.response_fingerprint.sha256,'d'.repeat(64));
  assert.equal(c.blocks(s.job),true);assert.equal(s.opened.length,0);
});

test('a confirmed missing operation resolves uncertainty without sending another organization request',async()=>{
  const s=setup((method)=>{throw Object.assign(Error('missing'),method===ORGANIZATION_GET?{data:{code:'kb_organization_not_found'}}:{});});
  await s.controller.start();assert.equal(s.controller.blocks(s.job),true);await s.controller.get();
  assert.equal(s.controller.blocks(s.job),false);assert.equal(s.controller.snapshot().record,null);assert.equal(s.calls.length,2);
});
