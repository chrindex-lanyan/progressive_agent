import test from 'node:test';
import assert from 'node:assert/strict';
import {createReviewTextPages} from '../../static/views/kb-review-text.mjs';
import {Node,doc,descendants} from './fake-dom.mjs';

function fixture(source,options={}) {
  const pages=createReviewTextPages(),host=new Node('div');pages.begin('proposal-1');
  const render=()=>{host.replaceChildren();pages.append(doc,host,'body/candidate','候选：',source,options);};render();
  const button=name=>descendants(host).find(n=>n.dataset.reviewTextAction===name);
  const text=()=>descendants(host).find(n=>n.dataset.reviewTextPage==='body/candidate')?.textContent;
  return {pages,host,button,text,render};
}

test('review text pages expose the complete unchanged Unicode text with bounded literal pages',()=>{
  const source='开头'+'x'.repeat(3997)+'🙂'+'e\u0301'.repeat(3500)+'<script>tail()</script>尾部';
  const f=fixture(source);assert.ok(f.button('open'));assert.ok(!f.host.textContent.includes('tail()'));
  f.button('open').onclick();const parts=[];
  for(let i=0;i<10;i++) {
    const part=f.text();assert.ok(part.length<=4000);assert.equal(part.isWellFormed(),true);parts.push(part);
    if(f.button('next').disabled)break;f.button('next').onclick();
  }
  assert.equal(parts.join(''),source);assert.ok(f.button('next').disabled);
  assert.ok(f.host.textContent.includes('<script>tail()</script>'));
  assert.equal(descendants(f.host).some(n=>['SCRIPT','IMG','A'].includes(n.tagName)),false);
  f.button('previous').onclick();assert.equal(f.text(),parts.at(-2));
});

test('review text keeps the selected page across unchanged rendering and resets on new text or binding',()=>{
  const f=fixture('a'.repeat(9000));f.button('open').onclick();f.button('next').onclick();
  f.render();assert.match(f.host.textContent,/第 2 \/ 3 页/);
  f.button('close').onclick();assert.ok(f.button('open'));f.button('open').onclick();
  assert.match(f.host.textContent,/第 2 \/ 3 页/);
  const old=f.button('next');f.pages.begin('proposal-2');f.render();assert.ok(f.button('open'));
  assert.equal(old.onclick(),false);assert.ok(f.button('open'));
  f.button('open').onclick();f.host.replaceChildren();
  f.pages.append(doc,f.host,'body/candidate','候选：','b'.repeat(9000));assert.ok(f.button('open'));
  f.button('open').onclick();assert.match(f.host.textContent,/第 1 \/ 3 页/);
});

test('review text clearing invalidates old controls and bounded new model text stays directly visible',()=>{
  const f=fixture('private'.repeat(1000)),old=f.button('open');f.pages.clear();f.host.replaceChildren();
  assert.equal(old.onclick(),false);assert.equal(f.host.textContent,'');
  const small=fixture('界'.repeat(2700)+'完整结尾',{previewLimit:8192});
  assert.equal(small.button('open'),undefined);assert.ok(small.host.textContent.endsWith('完整结尾'));
});
