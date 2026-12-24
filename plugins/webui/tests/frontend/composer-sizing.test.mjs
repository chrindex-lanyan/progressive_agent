import test from 'node:test';
import assert from 'node:assert/strict';
import {fitComposerTextarea,supportsFieldSizing} from '../../static/composer-sizing.mjs';

const fieldWin = supports => ({CSS:{supports:(property,value)=>supports&&property==='field-sizing'&&value==='content'}});

test('field-sizing detection never throws without CSS.supports', () => {
  assert.equal(supportsFieldSizing(fieldWin(true)),true);
  assert.equal(supportsFieldSizing(fieldWin(false)),false);
  assert.equal(supportsFieldSizing({}),false);
  assert.equal(supportsFieldSizing({CSS:{supports(){throw new Error('probe failed');}}}),false);
});

test('textarea fallback grows to content, caps via CSS, keeps scroll offset, and leaves supporting browsers alone', () => {
  const writes=[];
  const input={
    style:new Proxy({}, {set(target,key,value){writes.push([key,value]);target[key]=value;return true;},get(target,key){return target[key];}}),
    dataset:{},value:'line 1\nline 2',scrollTop:17,scrollHeight:270,
    getBoundingClientRect:()=>({width:800,height:46}),
  };
  const computed={display:'block',visibility:'visible',minHeight:'46px',maxHeight:'196.8px',fontSize:'14.5px',lineHeight:'22.91px',
    paddingTop:'2px',paddingBottom:'4px',borderTopWidth:'0px',borderBottomWidth:'0px'};
  const win={...fieldWin(false),getComputedStyle:()=>computed};
  assert.equal(fitComposerTextarea(input,win),true);
  assert.equal(input.style.height,'270px');
  assert.deepEqual(input.dataset,{},'draft text should not be copied into HTML attributes');
  assert.equal(input.scrollTop,17);
  const before=writes.length;
  assert.equal(fitComposerTextarea(input,win),true);
  assert.equal(writes.length,before,'unchanged width and typography do not touch layout again');
  input.scrollHeight=46;
  assert.equal(fitComposerTextarea(input,win,{force:true}),true);
  assert.equal(input.style.height,'46px');
  assert.equal(input.scrollTop,17);

  const bordered={...input,dataset:{},style:{},scrollHeight:100,scrollTop:0,getBoundingClientRect:()=>({width:800,height:46})};
  const borderedWin={...fieldWin(false),getComputedStyle:()=>({...computed,borderTopWidth:'1px',borderBottomWidth:'1px'})};
  assert.equal(fitComposerTextarea(bordered,borderedWin),true);
  assert.equal(bordered.style.height,'102px','border-box height includes borders');

  const untouched={...input,dataset:{},style:{},getBoundingClientRect:()=>({width:800,height:46})};
  assert.equal(fitComposerTextarea(untouched,{...win,...fieldWin(true)}),false);
  assert.equal(untouched.style.height,undefined);
});
