import test from 'node:test';
import assert from 'node:assert/strict';
import {createMergeCandidateTargets,candidateTargetSources} from '../../static/views/kb-merge-candidate-targets.mjs';
import {candidateFixtures,candidateId} from './kb-merge-candidate-fixtures.mjs';

test('active candidate target sources preserve their real status and reject the same item selected through its proposal',()=>{
  const f=candidateFixtures(),active={kind:'active',id:candidateId(101),expected_revision:1};
  const both=f.preview([active,{kind:'draft',id:candidateId(1),expected_revision:1}]);
  const sources=candidateTargetSources(both);assert.equal(sources.issue,'');assert.equal(sources.sources[0].status,'active');
  assert.equal(sources.sources[0].id,candidateId(101));assert.equal(sources.sources[1].status,'draft');
  const duplicate=f.preview([active,{kind:'proposal',id:candidateId(100),expected_revision:1,expected_candidate_digest:'b'.repeat(64)}]);
  assert.match(candidateTargetSources(duplicate).issue,/一种来源表示/);
});

function setup(handler){
  const fixture=candidateFixtures(),preview=fixture.preview([{kind:'draft',id:candidateId(1),expected_revision:1},
    {kind:'proposal',id:candidateId(100),expected_revision:1,expected_candidate_digest:'b'.repeat(64)}]);
  let ctx={key:'authority',preview,mode:'new',ready:true,readGranted:true,mappingSupported:true,groupsSupported:true,locked:false};
  const targets=Array.from({length:22},(_,n)=>({id:candidateId(500+n),title:'Target '+n,revision:3,status:'active'})),calls=[];
  const response=params=>({scope:'global',total:targets.length,offset:params.offset,limit:20,items:targets.slice(params.offset,params.offset+20)});
  const model=createMergeCandidateTargets({context:()=>ctx,rpc:{async call(method,params){calls.push({method,params});return handler?handler(params,response):response(params);}}});
  return {model,calls,targets,get ctx(){return ctx;},set ctx(value){ctx=value;}};
}

test('candidate target choices retain draft and proposal identity without approving their status',async()=>{
  const f=setup();assert.deepEqual(f.model.params(),{});assert.equal(await f.model.read(),false);assert.equal(f.calls.length,0);
  const sources=f.model.snapshot().sources;assert.equal(sources[0].status,'draft');assert.equal(sources[1].status,'pending_review');
  assert.equal(sources[1].id,candidateId(101));assert.equal(sources[1].candidate_id,candidateId(100));
  f.ctx={...f.ctx,mode:'existing'};await f.model.read();assert.equal(f.calls.length,1);
  assert.equal(f.model.add(candidateId(1),candidateId(500)),true);assert.equal(f.model.params(),null);
  assert.equal(f.model.add(candidateId(101),candidateId(500)),false);
  await f.model.read(20);assert.equal(f.model.snapshot().rows.length,1);assert.equal(f.model.add(candidateId(101),candidateId(520)),true);
  assert.deepEqual(f.model.params(),{item_mappings:[{source_item_id:candidateId(1),target_item_id:candidateId(500),expected_target_revision:3},
    {source_item_id:candidateId(101),target_item_id:candidateId(520),expected_target_revision:3}]});
  assert.ok(f.calls.every(c=>c.method==='kb.item.list'&&c.params.scope==='global'&&c.params.status==='active'));
});

test('candidate groups require complete selected membership and an explicit primary',async()=>{
  const f=setup();f.ctx={...f.ctx,mode:'grouped'};await f.model.read();
  f.model.add(candidateId(1),candidateId(500));assert.equal(f.model.params(),null);
  f.model.add(candidateId(101),candidateId(500));assert.equal(f.model.params(),null);
  assert.equal(f.model.choosePrimary(candidateId(500),candidateId(999)),false);
  assert.equal(f.model.choosePrimary(candidateId(500),candidateId(101)),true);
  assert.deepEqual(f.model.params(),{item_groups:[{source_item_ids:[candidateId(1),candidateId(101)],target_item_id:candidateId(500),expected_target_revision:3,primary_source_item_id:candidateId(101)}]});
  const signature=f.model.signature();f.model.choosePrimary(candidateId(500),candidateId(1));assert.notEqual(f.model.signature(),signature);
  f.model.remove(candidateId(101));assert.equal(f.model.params(),null);f.model.add(candidateId(101),candidateId(500));assert.equal(f.model.params(),null);
});

test('candidate target selection rejects duplicate logical representations and stale proposal bases',()=>{
  const f=setup(),duplicate=structuredClone(f.ctx.preview);duplicate.candidates[1].base.item_id=candidateId(1);
  assert.match(candidateTargetSources(duplicate).issue,/同时选了当前版本和提案/);
  f.ctx={...f.ctx,preview:duplicate};assert.equal(f.model.params(),null);
  const stale=structuredClone(f.ctx.preview);stale.candidates[1].base.consistent=false;
  assert.match(candidateTargetSources(stale).issue,/基准已变化/);
});

test('candidate mappings and late target pages clear on preview authority mode and capability changes',async()=>{
  for(const change of [ctx=>({...ctx,key:'new session'}),ctx=>({...ctx,readGranted:false}),ctx=>({...ctx,mappingSupported:false}),
    ctx=>({...ctx,mode:'new'}),ctx=>({...ctx,preview:{...ctx.preview,preview_digest:'f'.repeat(64)}}),ctx=>({...ctx,preview:null})]){
    let finish;const f=setup((params,response)=>new Promise(resolve=>{finish=()=>resolve(response(params));}));f.ctx={...f.ctx,mode:'existing'};
    const pending=f.model.read();f.ctx=change(f.ctx);finish();assert.equal(await pending,false);assert.deepEqual(f.model.snapshot().targets,[]);
  }
  const f=setup();f.ctx={...f.ctx,mode:'existing'};await f.model.read();f.model.add(candidateId(1),candidateId(500));
  f.ctx={...f.ctx,readGranted:false};assert.deepEqual(f.model.snapshot().rows,[]);assert.equal(f.model.params(),null);
});
