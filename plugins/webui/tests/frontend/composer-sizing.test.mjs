import test from 'node:test';
import assert from 'node:assert/strict';
import {fitComposerSelect,fitComposerTextarea,supportsFieldSizing} from '../../static/composer-sizing.mjs';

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

test('select fallback measures the selected label, updates on change, and skips cached labels', () => {
  let created=0, appended=0;
  const doc={
    body:{append(node){appended+=1;node.removed=false;}},
    createElement(tag){
      created+=1;
      if(tag==='select') return {
        style:{},attributes:{},option:null,removed:false,
        setAttribute(key,value){this.attributes[key]=value;},
        append(option){this.option=option;},
        getBoundingClientRect(){return {width:20+this.option.textContent.length*10};},
        remove(){this.removed=true;},
      };
      return {value:'',textContent:''};
    },
  };
  const select={
    style:{},dataset:{},ownerDocument:doc,options:[{textContent:'默认'},{textContent:'很长很长的模型名'}],selectedIndex:0,
    getBoundingClientRect:()=>({width:300,height:30}),
  };
  const computed={display:'block',visibility:'visible',fontFamily:'Noto Sans CJK SC',fontSize:'12.5px',fontWeight:'500',
    fontStyle:'normal',letterSpacing:'normal',paddingTop:'2px',paddingRight:'8px',paddingBottom:'2px',paddingLeft:'8px',
    borderTopWidth:'1px',borderRightWidth:'1px',borderBottomWidth:'1px',borderLeftWidth:'1px',borderStyle:'solid'};
  const win={...fieldWin(false),getComputedStyle:()=>computed};
  assert.equal(fitComposerSelect(select,{win}),true);
  assert.equal(select.style.width,'40px');
  assert.equal(appended,1);
  select.selectedIndex=1;
  assert.equal(fitComposerSelect(select,{win}),true);
  assert.equal(select.style.width,'100px');
  assert.equal(appended,2);
  const before=created;
  assert.equal(fitComposerSelect(select,{win}),true);
  assert.equal(created,before,'same label does not create another probe');

  select.options[select.selectedIndex].textContent='';
  assert.equal(fitComposerSelect(select,{win}),false);
  assert.equal(select.style.width,'');

  const supporting={...select,style:{},dataset:{},selectedIndex:1,ownerDocument:doc};
  assert.equal(fitComposerSelect(supporting,{win:{...win,...fieldWin(true)}}),false);
  assert.equal(supporting.style.width,undefined);
});
