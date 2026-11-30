import test from 'node:test';
import assert from 'node:assert/strict';
import {createMergeMappingDraft,validMappingSelection,validTargetChanges,validMappingUnits} from '../../static/views/kb-merge-mapping.mjs';
const uuid = n => '12345678-1234-4234-8234-' + n.toString(16).padStart(12,'0');
const item = n => ({id:uuid(n),title:'Item '+n,revision:3,status:'active'});
const clone = value => structuredClone(value);
function setup({items=[item(101),item(102)],sources=[item(1),item(2)],handler}={}) {
  const ctx={key:'workspace-session-1',enabled:true,supported:true,ready:true,readGranted:true,locked:false,sources};
  const calls=[];let changes=0,renders=0;
  const draft=createMergeMappingDraft({context:()=>ctx,onChange:()=>changes++,onRender:()=>renders++,rpc:{call:async(method,params)=>{
    calls.push({method,params});return handler ? handler(method,params) : {scope:'global',total:items.length,
      offset:params.offset,limit:20,items:clone(items.slice(params.offset,params.offset+20))};
  }}});
  return {ctx,draft,calls,changes:()=>changes,renders:()=>renders};
}
const summary = text => ({excerpt:text,bytes:new TextEncoder().encode(text).length,sha256:'a'.repeat(64),truncated:false});

test('primary groups require an explicit member and invalidate that choice when membership changes',async()=>{
  const s=setup();s.ctx.grouped=true;await s.draft.read();
  assert.equal(s.draft.add(uuid(1),uuid(101)),true);
  assert.equal(s.draft.add(uuid(2),uuid(101)),true);assert.equal(s.draft.params(),null);
  assert.equal(s.draft.choosePrimary(uuid(101),uuid(9)),false);
  assert.equal(s.draft.choosePrimary(uuid(101),uuid(2)),true);
  assert.deepEqual(s.draft.params(),{item_ids:[uuid(1),uuid(2)],item_groups:[{source_item_ids:[uuid(1),uuid(2)],
    primary_source_item_id:uuid(2),target_item_id:uuid(101),expected_target_revision:3}]});
  s.ctx.locked=true;assert.equal(s.draft.choosePrimary(uuid(101),uuid(1)),false);s.ctx.locked=false;
  const copy=s.draft.params();copy.item_groups[0].source_item_ids.push(uuid(9));
  assert.equal(s.draft.params().item_groups[0].source_item_ids.length,2);
  s.draft.remove(uuid(2));assert.equal(s.draft.params().item_groups[0].primary_source_item_id,uuid(1));
  s.draft.add(uuid(2),uuid(101));assert.equal(s.draft.params(),null);
  assert.equal(s.calls.length,1);
});

test('group mode and authority changes discard primary choices and late reads',async()=>{
  for(const [field,value] of [['grouped',false],['readGranted',false],['supported',false],['key','new workspace']]){
    const s=setup();s.ctx.grouped=true;await s.draft.read();s.draft.add(uuid(1),uuid(101));s.draft.add(uuid(2),uuid(101));s.draft.choosePrimary(uuid(101),uuid(1));
    s.ctx[field]=value;assert.equal(s.draft.params(),null);assert.deepEqual(s.draft.snapshot().primaries,{});
  }
  let finish;const s=setup({handler:()=>new Promise(resolve=>finish=resolve)});s.ctx.grouped=true;
  const pending=s.draft.read();s.ctx.grouped=false;finish({scope:'global',offset:0,total:1,limit:20,items:[item(101)]});
  assert.equal(await pending,false);assert.deepEqual(s.draft.snapshot().targets,[]);
});

test('group drafts reject conflicting target revisions and cap contributors rather than groups',async()=>{
  let revision=3;const sources=Array.from({length:65},(_,n)=>item(n+1));
  const s=setup({sources,handler:()=>({scope:'global',offset:0,total:1,limit:20,items:[{...item(101),revision}]})});
  s.ctx.grouped=true;await s.draft.read();s.draft.add(uuid(1),uuid(101));revision=4;await s.draft.read();
  assert.equal(s.draft.add(uuid(2),uuid(101)),false);revision=3;await s.draft.read();
  for(let n=2;n<=64;n++)assert.equal(s.draft.add(uuid(n),uuid(101)),true);
  assert.equal(s.draft.add(uuid(65),uuid(101)),false);s.draft.choosePrimary(uuid(101),uuid(64));
  assert.equal(s.draft.params().item_groups.length,1);assert.equal(s.draft.params().item_ids.length,64);
});

test('group replies bind all contributors primary revisions and atomic unit status',async()=>{
  const s=setup();s.ctx.grouped=true;await s.draft.read();s.draft.add(uuid(1),uuid(101));s.draft.add(uuid(2),uuid(101));s.draft.choosePrimary(uuid(101),uuid(2));
  const request=s.draft.params(), group=request.item_groups[0];
  const selection={active_only:true,item_ids:request.item_ids,update:{item_groups:clone(request.item_groups)}};
  const primary={source_item_id:uuid(2),target_item_id:uuid(101),expected_target_revision:3};
  const changes=response({item_mappings:[primary]}).target_changes;
  changes[0].group_sources=[1,2].map(n=>({source_item_id:uuid(n),source_revision:1,append_source:true}));
  const units=[1,2].map(n=>({kind:'item',source_ref:uuid(n),action:'update',target_id:uuid(101),base_target_revision:3,status:'applied',applied_revision:4}));
  assert.equal(validMappingSelection(selection,request),true);assert.equal(validTargetChanges(changes,request),true);assert.equal(validMappingUnits(units,request),true);
  for(const mutate of [r=>r.update.item_groups[0].primary_source_item_id=uuid(1),r=>r.update.item_groups[0].source_item_ids.pop(),
    r=>r.item_ids.pop(),r=>r.update.item_mappings=[],r=>r.update.item_groups.push(clone(group))]){
    const bad=clone(selection);mutate(bad);assert.equal(validMappingSelection(bad,request),false);
  }
  for(const mutate of [r=>r[0].group_sources.pop(),r=>r[0].group_sources[1].source_item_id=uuid(1),
    r=>r[0].group_sources[1].source_revision=2,r=>r[0].append_source=false,r=>r[0].target_item_id=uuid(102),
    r=>r[0].group_sources[0].extra=true]){const bad=clone(changes);mutate(bad);assert.equal(validTargetChanges(bad,request),false);}
  for(const mutate of [r=>r[1].status='pending',r=>r[1].applied_revision=5,r=>r[1].target_id=uuid(102),r=>r.pop(),r=>r.push(clone(r[0]))]){
    const bad=clone(units);mutate(bad);assert.equal(validMappingUnits(bad,request),false);
  }
});

test('saved group API jobs can retain all-active selection while explicit UI requests cannot broaden their selection',()=>{
  const groups=[{source_item_ids:[uuid(1),uuid(2)],primary_source_item_id:uuid(1),target_item_id:uuid(101),expected_target_revision:3}];
  const request={item_groups:groups};const selection={active_only:true,item_ids:[],update:request};
  assert.equal(validMappingSelection(selection,request),true);
  assert.equal(validMappingSelection(selection,{...request,item_ids:[uuid(1),uuid(2)]}),false);
  const invalid=clone(selection);invalid.update.item_groups[0].primary_source_item_id=uuid(9);
  assert.equal(validMappingSelection(invalid,request),false);
  const units=[1,2].map(n=>({kind:'item',source_ref:uuid(n),action:'update',target_id:uuid(101),base_target_revision:3,status:'pending',applied_revision:null}));
  assert.equal(validMappingUnits(units,request),true);assert.equal(validMappingUnits(units.slice(0,1),request),false);
});
function response(request) {
  return {selection:{active_only:true,item_ids:request.item_ids,update:{item_mappings:request.item_mappings}},
    target_changes:request.item_mappings.map(row=>({...row,source_revision:1,append_source:true,
      replacements:[{field:'body',before:summary('Before'),after:summary('界🙂')}],
      collection_policy:{tags:'union',related_labels:'union',evidence:'upsert',relations:'upsert'}}))};
}

test('explicit draft only reads global metadata and submits exact selected identities with server revisions',async()=>{
  const s=setup();assert.equal(s.draft.params(),null);assert.equal(s.calls.length,0);
  assert.equal(await s.draft.read(),true);assert.equal(s.draft.add(uuid(1),uuid(101)),true);
  const request=s.draft.params();assert.deepEqual(request,{item_ids:[uuid(1)],item_mappings:[{
    source_item_id:uuid(1),target_item_id:uuid(101),expected_target_revision:3}]});
  assert.deepEqual(s.calls,[{method:'kb.item.list',params:{scope:'global',status:'active',offset:0,limit:20}}]);
  assert.equal(s.changes(),1);const state=s.draft.snapshot();state.rows[0].target.revision=999;
  request.item_mappings[0].expected_target_revision=999;assert.equal(s.draft.params().item_mappings[0].expected_target_revision,3);
});

test('explicit draft requires current source metadata and distinct source and target choices',async()=>{
  const s=setup();await s.draft.read();assert.equal(s.draft.add(uuid(9),uuid(101)),false);
  assert.equal(s.draft.add(uuid(1),uuid(999)),false);assert.equal(s.draft.add(uuid(1),uuid(101)),true);
  assert.equal(s.draft.add(uuid(1),uuid(102)),false);assert.equal(s.draft.add(uuid(2),uuid(101)),false);
  assert.equal(s.draft.add(uuid(2),uuid(102)),true);assert.equal(s.draft.remove(uuid(1)),true);
  assert.deepEqual(s.draft.params().item_ids,[uuid(2)]);assert.equal(s.draft.remove(uuid(99)),false);
});

test('explicit draft fails before RPC or mutation without capability, loaded context, read Grant or mode',async()=>{
  for(const field of ['enabled','supported','ready','readGranted']){
    const s=setup();s.ctx[field]=false;assert.equal(await s.draft.read(),false);
    assert.equal(s.draft.add(uuid(1),uuid(101)),false);assert.equal(s.draft.params(),null);assert.equal(s.calls.length,0);
  }
});

test('explicit draft drops stored choices on context or authority loss even without a render',async()=>{
  for(const [field,value] of [['key','another'],['enabled',false],['supported',false],['ready',false],['readGranted',false]]){
    const s=setup();await s.draft.read();s.draft.add(uuid(1),uuid(101));s.ctx[field]=value;
    assert.equal(s.draft.params(),null);assert.deepEqual(s.draft.snapshot().rows,[]);assert.deepEqual(s.draft.snapshot().targets,[]);
  }
});

test('explicit draft ignores target responses after context or Grant changes',async()=>{
  for(const [field,value] of [['key','another'],['enabled',false],['readGranted',false]]){
    let finish;const s=setup({handler:()=>new Promise(resolve=>finish=resolve)});const pending=s.draft.read();
    s.ctx[field]=value;finish({scope:'global',offset:0,total:1,limit:20,items:[item(101)]});
    assert.equal(await pending,false);assert.deepEqual(s.draft.snapshot().targets,[]);assert.equal(s.draft.snapshot().busy,false);
  }
});

test('an older target request cannot overwrite a newer request after reset',async()=>{
  let finish;const s=setup({handler:(_method,params)=>params.offset===0?new Promise(resolve=>finish=resolve)
    :{scope:'global',offset:20,total:21,limit:20,items:[item(121)]}});
  const old=s.draft.read();s.draft.reset();assert.equal(await s.draft.read(20),true);
  finish({scope:'global',offset:0,total:1,limit:20,items:[item(101)]});assert.equal(await old,false);
  assert.deepEqual(s.draft.snapshot().targets.map(row=>row.id),[uuid(121)]);
});

test('target page validation rejects wrong scope, counts, IDs, status and unsafe revisions',async()=>{
  const good={scope:'global',offset:0,total:2,limit:20,items:[item(101),item(102)]};
  const bad=[];for(const [field,value] of [['scope','workspace'],['offset',20],['total',3],['limit',19]]){
    const page=clone(good);page[field]=value;bad.push(page);
  }
  for(const [field,value] of [['id',uuid(101)],['revision',0],['revision',Number.MAX_SAFE_INTEGER+1],
      ['status','draft'],['title','x'.repeat(4097)]]){const page=clone(good);page.items[1][field]=value;bad.push(page);}
  for(const page of bad){const s=setup({handler:()=>page});assert.equal(await s.draft.read(),false);assert.deepEqual(s.draft.snapshot().targets,[]);}
});

test('mapping choices survive target pagination and stop at 64 unique rows',async()=>{
  const sources=Array.from({length:65},(_,n)=>item(n+1));const items=Array.from({length:65},(_,n)=>item(n+101));
  const s=setup({sources,items});
  for(let offset=0;offset<65;offset+=20){assert.equal(await s.draft.read(offset),true);
    for(let index=offset;index<Math.min(64,offset+20);index++)assert.equal(s.draft.add(uuid(index+1),uuid(index+101)),true);}
  assert.equal(s.draft.params().item_mappings.length,64);assert.equal(s.draft.add(uuid(65),uuid(165)),false);
  assert.equal(s.calls.length,4);assert.equal(s.changes(),64);
});

test('in-flight merge locks prevent editing, new reads and plan parameters',async()=>{
  const s=setup();await s.draft.read();s.draft.add(uuid(1),uuid(101));s.ctx.locked=true;
  assert.equal(s.draft.params(),null);assert.equal(s.draft.remove(uuid(1)),false);
  assert.equal(s.draft.add(uuid(2),uuid(102)),false);assert.equal(await s.draft.read(),false);
  s.ctx.locked=false;assert.equal(s.draft.params().item_mappings.length,1);
});

test('Core Grant rejection clears selected target data without retry or automatic authorization',async()=>{
  let deny=false;const s=setup({handler:()=>{if(deny)throw Object.assign(Error('read denied'),{data:{code:'kb_grant_denied'}});
    return {scope:'global',total:1,offset:0,limit:20,items:[item(101)]};}});
  await s.draft.read();s.draft.add(uuid(1),uuid(101));deny=true;assert.equal(await s.draft.read(),false);
  assert.deepEqual(s.draft.snapshot().rows,[]);assert.equal(s.calls.length,2);assert.equal(s.draft.params(),null);
});

test('mapping response binds the complete selection and every target revision',async()=>{
  const s=setup();await s.draft.read();s.draft.add(uuid(1),uuid(101));const request=s.draft.params();const good=response(request);
  assert.equal(validMappingSelection(good.selection,request),true);assert.equal(validTargetChanges(good.target_changes,request),true);
  for(const mutate of [r=>r.item_ids.push(uuid(2)),r=>r.active_only=false,r=>r.update.source_item_ids=[uuid(2)],
    r=>r.update.item_mappings[0].expected_target_revision++,r=>r.update.item_mappings[0].target_item_id=uuid(102)]){
    const changed=clone(good.selection);mutate(changed);assert.equal(validMappingSelection(changed,request),false);
  }
});

test('field change summaries reject mismatched identity, malformed hashes, truncation and oversized UTF-8',async()=>{
  const s=setup();await s.draft.read();s.draft.add(uuid(1),uuid(101));const request=s.draft.params();const good=response(request).target_changes;
  const mutations=[r=>r[0].source_item_id=uuid(2),r=>r[0].expected_target_revision++,r=>r[0].source_revision=0,
    r=>r.push(clone(r[0])),r=>r[0].replacements.push(clone(r[0].replacements[0])),
    r=>r[0].replacements[0].field='unknown',r=>r[0].collection_policy.tags='replace',
    r=>r[0].replacements[0].after.sha256='wrong',r=>r[0].replacements[0].after.bytes=-1,
    r=>r[0].replacements[0].after.truncated=true,
    r=>r[0].replacements[0].after=summary('界'.repeat(60))];
  for(const mutate of mutations){const changed=clone(good);mutate(changed);assert.equal(validTargetChanges(changed,request),false);}
});

test('mapped plan units must each retain the selected target and base revision',async()=>{
  const s=setup();await s.draft.read();s.draft.add(uuid(1),uuid(101));const request=s.draft.params();
  const units=[{kind:'item',source_ref:uuid(1),target_id:uuid(101),action:'update',base_target_revision:3}];
  assert.equal(validMappingUnits(units,request,true),true);
  for(const [field,value] of [['target_id',uuid(102)],['base_target_revision',4],['action','create'],['source_ref',uuid(2)]]){
    const changed=clone(units);changed[0][field]=value;assert.equal(validMappingUnits(changed,request,true),false);
  }
  assert.equal(validMappingUnits([...units,...units],request),false);
  assert.equal(validMappingUnits([...units,{kind:'item',source_ref:uuid(2),target_id:uuid(102),action:'create'}],request,true),false);
});

function collectionFixture() {
  const empty=()=>({total:0,counts:{add:0,update:0,unchanged:0,retain:0,conflict:0},limit:20,truncated:false,entries:[]});
  const result={version:1,tags:empty(),related_labels:empty(),evidence:empty(),relations:empty()};
  result.tags={...empty(),total:1,counts:{...empty().counts,add:1},entries:[{
    source_ref:uuid(201),target_ref:uuid(202),action:'add',before:null,after:summary('<script>literal</script>')}]};
  return result;
}

test('collection details accept legacy jobs and validate saved counts and exact entry shape',()=>{
  const s=setup();const request={item_ids:[uuid(1)],item_mappings:[{source_item_id:uuid(1),target_item_id:uuid(101),expected_target_revision:3}]};
  const legacy=response(request);assert.equal(validTargetChanges(legacy.target_changes,request),true);
  const complete=clone(legacy);complete.target_changes[0].collection_changes=collectionFixture();
  assert.equal(validTargetChanges(complete.target_changes,request),true);
  for(const mutate of [v=>v.version=2,v=>v.tags.total=2,v=>v.tags.limit=21,v=>v.tags.truncated=true,
    v=>v.tags.counts.add=0,v=>v.tags.entries[0].source_ref=null,v=>v.tags.entries[0].target_ref='',
    v=>v.tags.entries[0].before=summary('wrong'),v=>v.tags.entries[0].after.bytes=999,
    v=>v.tags.entries[0].extra=true,v=>v.extra=true]) {
    const bad=clone(complete);mutate(bad.target_changes[0].collection_changes);
    assert.equal(validTargetChanges(bad.target_changes,request),false);
  }
});

test('collection details distinguish retained content and reject inconsistent or duplicated rows',()=>{
  const request={item_ids:[uuid(1)],item_mappings:[{source_item_id:uuid(1),target_item_id:uuid(101),expected_target_revision:3}]};
  const complete=response(request);complete.target_changes[0].collection_changes=collectionFixture();
  const good=complete.target_changes[0].collection_changes;
  good.tags.entries[0]={source_ref:null,target_ref:uuid(202),action:'retain',before:summary('keep'),after:summary('keep')};
  good.tags.counts={add:0,update:0,unchanged:0,retain:1,conflict:0};
  assert.equal(validTargetChanges(complete.target_changes,request),true);
  for(const mutate of [v=>v.tags.entries[0].source_ref=uuid(201),v=>v.tags.entries[0].after=summary('changed'),
    v=>{v.tags.entries.push(clone(v.tags.entries[0]));v.tags.total=2;v.tags.counts.retain=2;},
    v=>{v.related_labels=clone(v.tags);},v=>v.tags.entries[0].action='delete']) {
    const bad=clone(complete);mutate(bad.target_changes[0].collection_changes);
    assert.equal(validTargetChanges(bad.target_changes,request),false);
  }
});

test('collection truncation reports all counts while bounding each saved section to twenty',()=>{
  const request={item_ids:[uuid(1)],item_mappings:[{source_item_id:uuid(1),target_item_id:uuid(101),expected_target_revision:3}]};
  const complete=response(request);complete.target_changes[0].collection_changes=collectionFixture();
  const page=complete.target_changes[0].collection_changes.tags;
  page.total=21;page.counts.add=21;page.truncated=true;
  page.entries=Array.from({length:20},(_,i)=>({source_ref:uuid(i+201),target_ref:uuid(i+301),action:'add',before:null,after:summary('tag '+i)}));
  assert.equal(validTargetChanges(complete.target_changes,request),true);
  page.entries.push({source_ref:uuid(999),target_ref:uuid(1000),action:'add',before:null,after:summary('overflow')});
  assert.equal(validTargetChanges(complete.target_changes,request),false);
});
