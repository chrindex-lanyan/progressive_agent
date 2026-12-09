import test from 'node:test';
import assert from 'node:assert/strict';
import {createHash} from 'node:crypto';
import {Node,descendants} from './fake-dom.mjs';
import {createRevisionDetail,REVISION_GET,REVISION_CONTENT} from '../../static/views/kb-revision-detail.mjs';
const item = '11111111-1111-4111-8111-111111111111';
const revision = '22222222-2222-4222-8222-222222222222';
const proposal = '33333333-3333-4333-8333-333333333333';
function response(changes = {body:{before:'old',after:'<script>saved</script>'},status:'active'}) {
  const raw = JSON.stringify(changes), bytes = Buffer.byteLength(raw);
  return {scope:'workspace',item_id:item,revision:{id:revision,item_id:item,seq:2,change_summary:'saved body',
    confidence_before:0.5,confidence_after:0.8,actor:'<img src=x>',created_at:'2026-11-09T00:00:00Z'},
  coverage:'recorded_changes',changes:{state:bytes>65536?'paged':'inline',value:bytes>65536?null:changes,
    fingerprint:{sha256:createHash('sha256').update(raw).digest('hex'),bytes}},
  reviews:{relationship:'applied_version_reference',total:1,limit:10,truncated:false,entries:[{
    proposal_id:proposal,base_revision:1,applied_revision:2,reviewed_by:'reviewer',reviewed_at:'2026-11-09T00:00:00Z',
    reason_excerpt:'reason <svg>',review_note_excerpt:'note',reason_truncated:true,review_note_truncated:false}]}};
}
function partOf(raw, params) {
  const bytes=Buffer.from(raw), end=Math.min(bytes.length,params.offset+params.limit);
  let next=end;
  while(next<bytes.length&&(bytes[next]&0xc0)===0x80)next--;
  return {...params,coverage:'recorded_changes',format:'stored_json_text',next_offset:next,eof:next===bytes.length,
    text:bytes.subarray(params.offset,next).toString('utf8')};
}
function fixture(t, handler = method => {if(method===REVISION_GET)return response();throw Error('unexpected');}) {
  const nodes=new Map(), node=name=>{
    const id='settings-kb-revision-detail'+(name?'-'+name:'');
    if(!nodes.has(id))nodes.set(id,new Node('div'));
    return nodes.get(id);
  };
  const original=Object.getOwnPropertyDescriptor(globalThis,'document');
  Object.defineProperty(globalThis,'document',{configurable:true,value:{createElement:tag=>new Node(tag),getElementById:id=>{
    if(!nodes.has(id))nodes.set(id,new Node('div'));return nodes.get(id);
  }}});
  t.after(()=>original?Object.defineProperty(globalThis,'document',original):delete globalThis.document);
  const ctx={key:'context-1',scope:'workspace',item_id:item,revisionIds:[revision],ready:true,get:true,content:true},calls=[];
  const view=createRevisionDetail({context:()=>ctx,rpc:{call(method,params){calls.push({method,params});return handler(method,params);}}});
  return {ctx,calls,node,view};
}

test('saved changes render recorded pairs and scalar values as text with honest review references',async t=>{
  const f=fixture(t);f.view.render();assert.equal(f.calls.length,0);
  assert.equal(await f.view.open(revision),true);
  assert.deepEqual(f.calls,[{method:REVISION_GET,params:{scope:'workspace',item_id:item,revision_id:revision}}]);
  const changes=f.node('changes');
  assert.match(changes.textContent,/变更前old变更后<script>saved<\/script>/);
  assert.match(changes.textContent,/status记录值active/);
  assert.equal(descendants(changes).some(n=>['SCRIPT','IMG','SVG'].includes(n.tagName)),false);
  assert.doesNotMatch(f.node('summary').textContent,/缺失字段不代表当时为空/);
  assert.match(f.node('reviews').textContent,/不能据此认定它创建了本修订/);
  assert.match(f.node('reviews').textContent,/reason <svg>…（节选）/);
  f.view.render();assert.equal(f.calls.length,1,'render must not read content');
  f.view.clear();assert.equal(f.node('').hidden,true);assert.equal(f.node('changes').textContent,'');
});

test('large raw records use exact UTF-8 fragment offsets and previous offsets without automatic accumulation',async t=>{
  const changes={body:{before:'old',after:'你好🌍'.repeat(7000)}}, raw=JSON.stringify(changes), detail=response(changes);
  const f=fixture(t,(method,params)=>method===REVISION_GET?detail:partOf(raw,params));
  assert.equal(await f.view.open(revision),true);
  assert.equal(f.calls.length,1);assert.match(f.node('changes').textContent,/较大/);
  assert.equal(await f.view.readPart(),true);const first=f.node('content').textContent;
  assert.equal(Buffer.byteLength(first),16383);assert.equal(f.node('prev').disabled,true);
  assert.equal(await f.view.readPart('next'),true);
  assert.equal(f.calls.at(-1).params.offset,Buffer.byteLength(first));
  assert.notEqual(f.node('content').textContent,first);
  assert.ok(Buffer.byteLength(f.node('content').textContent)<=16384);
  assert.equal(await f.view.readPart('prev'),true);
  assert.equal(f.node('content').textContent,first);assert.equal(f.node('prev').disabled,true);
  assert.equal(f.calls.length,4);
});

test('detail validates identity, record projection, bounds and noncausal review association',async t=>{
  let next=response();const f=fixture(t,()=>next);
  for(const mutate of [r=>r.item_id=proposal,r=>r.coverage='full_snapshot',r=>r.revision.id=proposal,
    r=>r.changes.fingerprint.bytes=MAX_SAFE(),r=>r.reviews.relationship='caused_revision',
    r=>r.reviews.entries[0].applied_revision=3,r=>r.reviews.entries.push(r.reviews.entries[0]),
    r=>r.changes.value=Array(10).fill('x')]) {
    next=response();mutate(next);assert.equal(await f.view.open(revision),false);
    assert.equal(f.node('changes').textContent,'');assert.match(f.node('status').textContent,/不一致/);
  }
  function MAX_SAFE(){return 16*1024*1024+1;}
});

test('raw content rejects fingerprint, identity, byte-count, progress, EOF and malformed Unicode changes',async t=>{
  const raw=JSON.stringify({body:'你好🌍'.repeat(7000)}),detail=response(JSON.parse(raw));
  let mutate=()=>{};
  const f=fixture(t,(method,params)=>{if(method===REVISION_GET)return detail;const r=partOf(raw,params);mutate(r);return r;});
  await f.view.open(revision);
  for(const fn of [r=>r.fingerprint={...r.fingerprint,sha256:'0'.repeat(64)},r=>r.revision_id=proposal,
    r=>r.next_offset++,r=>r.eof=true,r=>{r.text='';r.next_offset=0;},r=>r.text='\ud800']) {
    mutate=fn;assert.equal(await f.view.readPart(),false);assert.equal(f.node('content').textContent,'');
    assert.equal(f.node('next').disabled,true);
  }
});

test('late detail and fragment responses cannot repopulate a changed scope, session, selection or authority',async t=>{
  let resolve;const f=fixture(t,()=>new Promise(r=>resolve=r));
  const pending=f.view.open(revision);f.ctx.key='new-context';f.view.render();resolve(response());
  assert.equal(await pending,false);assert.equal(f.node('').hidden,true);assert.equal(f.node('changes').textContent,'');
  let raw=JSON.stringify({status:'active'});
  f.ctx.key='next';const load=f.view.open(revision);resolve(response(JSON.parse(raw)));assert.equal(await load,true);
  const fragment=f.view.readPart();const args=f.calls.at(-1).params;
  f.ctx.ready=false;f.view.render();resolve(partOf(raw,args));
  assert.equal(await fragment,false);assert.equal(f.node('content').textContent,'');
});

test('capability loss, unavailable selection and closed view block new reads and erase content',async t=>{
  const f=fixture(t);await f.view.open(revision);
  f.ctx.get=false;f.view.render();assert.equal(f.node('').hidden,true);assert.equal(await f.view.open(revision),false);
  f.ctx.get=true;f.ctx.revisionIds=[];assert.equal(await f.view.open(revision),false);
  f.ctx.revisionIds=[revision];await f.view.open(revision);f.ctx.content=false;
  assert.equal(await f.view.readPart(),false);assert.equal(f.calls.length,2);
  f.view.clear();assert.equal(await f.view.readPart(),false);
});

test('pruned or changed saved content clears detail and requires an explicit fresh read',async t=>{
  let code='kb_revision_not_found';
  const f=fixture(t,method=>{if(method===REVISION_GET)return response();throw Object.assign(Error('saved record unavailable'),{data:{code}});});
  for(const next of ['kb_revision_not_found','kb_revision_content_changed']) {
    code=next;await f.view.open(revision);assert.equal(await f.view.readPart(),false);
    assert.equal(f.node('changes').textContent,'');assert.equal(f.node('reviews').textContent,'');
    assert.equal(f.node('read').disabled,true);assert.match(f.node('status').textContent,/重新读取变更/);
  }
  assert.equal(f.calls.length,4);
});

test('detail allows creation references at base version zero and exposes the final fragment without another request',async t=>{
  const changes={status:'active'},raw=JSON.stringify(changes),detail=response(changes);detail.reviews.entries[0].base_revision=0;
  const f=fixture(t,(method,params)=>method===REVISION_GET?detail:partOf(raw,params));
  assert.equal(await f.view.open(revision),true);assert.equal(await f.view.readPart(),true);
  assert.equal(f.node('content').textContent,raw);assert.equal(f.node('next').disabled,true);
  assert.match(f.node('range').textContent,/已到末尾/);assert.equal(await f.view.readPart('next'),false);
  assert.equal(f.calls.length,2);
});
