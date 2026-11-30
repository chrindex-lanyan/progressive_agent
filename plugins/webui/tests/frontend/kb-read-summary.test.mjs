import test from 'node:test';
import assert from 'node:assert/strict';
import {appendReadSummary} from '../../static/views/kb-read-summary.mjs';
import {Node,doc,descendants} from './fake-dom.mjs';

const id=n=>'00000000-0000-4000-8000-'+String(n).padStart(12,'0');
const field=(text,bytes=new TextEncoder().encode(text).length)=>({text,bytes,truncated:bytes>new TextEncoder().encode(text).length});
const item=()=>({id:id(1),three_elements:{process:field('<script>untrusted()</script>过程'),
  structure:field('结构🙂',1000),relation_summary:field('与其他知识的关系')},
  relations:{active_endpoints_only:true,total:3,limit:3,omitted:2,items:[{id:id(3),from_item_id:id(1),to_item_id:id(2),
    relation_type:'dependency',direction:'reverse',confidence:0.5}]}});

test('search summaries show literal Unicode, truncation, actual counts and logical reverse direction',()=>{
  const host=new Node('div');appendReadSummary(doc,host,item(),{relations:true});
  assert.match(host.textContent,/<script>untrusted\(\)<\/script>过程/);
  assert.match(host.textContent,/结构🙂.*原文 1000 字节/);
  assert.match(host.textContent,/3 条 · 显示 1 条 · 省略 2 条/);
  assert.ok(host.textContent.includes(id(2)+' → '+id(1)));
  assert.equal(descendants(host).some(n=>['SCRIPT','IMG','A','BUTTON'].includes(n.tagName)),false);
});

test('old or malformed projections remain readable without inventing summaries or relation completeness',()=>{
  for(const mutate of [v=>delete v.three_elements,v=>v.three_elements.process.bytes=1,
    v=>v.three_elements.process=field('界'.repeat(100)),v=>v.three_elements.structure.truncated=false]) {
    const value=item();mutate(value);const host=new Node('div');appendReadSummary(doc,host,value,{relations:true});
    assert.match(host.textContent,/三要素摘要不可用/);assert.doesNotMatch(host.textContent,/untrusted/);
  }
  for(const mutate of [v=>delete v.relations,v=>v.relations.omitted=0,
    v=>v.relations.items[0].from_item_id=id(9),v=>v.relations.active_endpoints_only=false,
    v=>v.relations.items.push({...v.relations.items[0]})]) {
    const value=item();mutate(value);const host=new Node('div');appendReadSummary(doc,host,value,{relations:true});
    assert.match(host.textContent,/关系摘要不可用/);assert.doesNotMatch(host.textContent,/已生效端点关系/);
  }
});

test('graph node summaries do not render unfiltered relation samples and clear without retained cache',()=>{
  const host=new Node('div');const value=item();appendReadSummary(doc,host,value);
  assert.match(host.textContent,/过程/);assert.doesNotMatch(host.textContent,/dependency|已生效端点关系/);
  host.replaceChildren();appendReadSummary(doc,host,{id:id(2)});
  assert.doesNotMatch(host.textContent,/untrusted/);assert.match(host.textContent,/摘要不可用/);
});
