import test from 'node:test';
import assert from 'node:assert/strict';
import {createReviewRelations} from '../../static/views/kb-review-relations.mjs';

const row=n=>({id:String(n).padStart(5,'0'),from_item_id:'target',to_item_id:'other',created_at:'now',process_note:'p',structure_note:'s'});
function setup({count=201,reply=null,finalRevision=7}={}){
  const ctx={key:'session/proposal',ready:true,supported:true,scope:'workspace',target:{id:'target',revision:7}},calls=[];
  const source=Array.from({length:count},(_,i)=>row(i));
  const rpc={async call(method,params){
    calls.push({method,params});
    if(reply){const value=await reply(method,params);if(value!==undefined)return value;}
    if(method==='kb.item.get')return {scope:ctx.scope,item:{id:'target',revision:finalRevision}};
    return {scope:ctx.scope,item_id:'target',offset:params.offset,limit:100,total:count,snapshot:'same_snapshot',
      relations:source.slice(params.offset,params.offset+100)};
  }};
  const controller=createReviewRelations({rpc,context:()=>ctx,validPage:(result,scope,id,offset,limit,params)=>
    result.scope===scope&&result.item_id===id&&result.offset===offset&&result.limit===limit
    &&(!params.snapshot||params.snapshot===result.snapshot)
    &&result.relations.length===Math.min(limit,result.total-offset)?result:null});
  return {ctx,calls,source,controller};
}
test('proposal relations explicitly read every consistent page and verify the displayed item revision',async()=>{
  const f=setup();assert.equal(f.calls.length,0);assert.equal(await f.controller.read(),true);
  assert.equal(f.controller.snapshot().complete,true);assert.deepEqual(f.controller.snapshot().rows,f.source);
  assert.deepEqual(f.calls.map(c=>c.method),['kb.relation.query','kb.relation.query','kb.relation.query','kb.item.get']);
  assert.deepEqual(f.calls.filter(c=>c.method==='kb.relation.query').map(c=>c.params.offset),[0,100,200]);
  assert.equal(f.calls[0].params.snapshot,undefined);assert.equal(f.calls[1].params.snapshot,'same_snapshot');
  assert.ok(f.calls.every(c=>!c.method.includes('approve')));
});
test('proposal relations discard all pages on scope snapshot or target revision changes',async()=>{
  for(const changed of ['snapshot','target']){
    const f=setup({finalRevision:changed==='target'?8:7,reply:(method,params)=>{
      if(changed==='snapshot'&&params.offset===100)throw {data:{code:'kb_relation_snapshot_changed'}};
    }});
    assert.equal(await f.controller.read(),false);assert.equal(f.controller.snapshot().rows,null);
    assert.equal(f.controller.snapshot().complete,false);assert.equal(f.controller.snapshot().busy,false);
    assert.match(f.controller.snapshot().message,/变化/);
  }
});
test('proposal relations reject duplicate pages, changed totals and oversized collections',async()=>{
  for(const invalid of ['duplicate','total','count','bytes']){
    const f=setup({count:invalid==='count'?10001:201,reply:(method,params)=>{
      if(method!=='kb.relation.query')return;
      if(invalid==='bytes')return {scope:'workspace',item_id:'target',offset:0,limit:100,total:1,snapshot:'same_snapshot',relations:[{...row(0),process_note:'x'.repeat(16*1024*1024)}]};
      if(params.offset!==100)return;
      if(invalid==='duplicate')return {scope:'workspace',item_id:'target',offset:100,limit:100,total:201,snapshot:'same_snapshot',relations:Array.from({length:100},(_,i)=>row(i))};
      if(invalid==='total')return {scope:'workspace',item_id:'target',offset:100,limit:100,total:202,snapshot:'same_snapshot',relations:Array.from({length:100},(_,i)=>row(i+100))};
    }});
    assert.equal(await f.controller.read(),false,invalid);assert.equal(f.controller.snapshot().complete,false,invalid);
    assert.equal(f.calls.some(c=>c.method==='kb.item.get'),false,invalid);
  }
});
test('proposal relations cancel and invalidate late reads across authority and proposal changes',async()=>{
  for(const action of ['cancel','authority','proposal']){
    let release;
    const f=setup({count:0,reply:(method)=>method==='kb.relation.query'?new Promise(resolve=>{release=resolve;}):undefined});
    const pending=f.controller.read();assert.equal(f.controller.snapshot().busy,true);
    assert.equal(await f.controller.read(),false);
    if(action==='cancel')f.controller.cancel();else{f.ctx.key+=' changed';if(action==='authority')f.ctx.ready=false;f.controller.sync();}
    release({scope:'workspace',item_id:'target',offset:0,limit:100,total:0,snapshot:'same_snapshot',relations:[]});
    assert.equal(await pending,false);assert.equal(f.controller.snapshot().rows,null);assert.equal(f.calls.length,1);
  }
});
test('proposal relations clear completed results after capability, scope or revision changes',async()=>{
  for(const action of ['capability','scope','revision']){
    const f=setup({count:0});assert.equal(await f.controller.read(),true);
    if(action==='capability')f.ctx.supported=false;
    if(action==='scope')f.ctx.scope='global';
    if(action==='revision')f.ctx.target.revision++;
    assert.equal(f.controller.snapshot().rows,null);assert.equal(f.controller.snapshot().complete,false);
    assert.equal(f.calls.length,2);
  }
});
