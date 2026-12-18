import test from 'node:test';
import assert from 'node:assert/strict';
import {installFieldHelp} from '../../static/views/field-help.mjs';

function element(rect){
  const handlers=new Map(), attributes=new Map();
  return {hidden:true,style:{},keyboard:false,getBoundingClientRect:()=>rect,
    getClientRects:()=>rect?[rect]:[],
    closest(selector){return selector==='[data-field-help]'&&this.help?this:null;},
    contains(other){return other===this;},matches(){return this.keyboard;},
    setAttribute:(name,value)=>attributes.set(name,value),getAttribute:name=>attributes.get(name)??null,
    addEventListener:(name,fn)=>handlers.set(name,fn),emit(name,props={}){handlers.get(name)?.(props);}};
}
function fixture(){
  const button=element({left:288,top:169,bottom:189,right:306}); button.help=true;
  const note=element({width:186,height:80});
  button.setAttribute('aria-controls','note');
  button.setAttribute('aria-expanded','false');
  const nodes=new Set([button,note]), panels=new Map([['note',note]]);
  const root=element({});
  Object.assign(root,{documentElement:{clientWidth:320,clientHeight:200},
    getElementById:id=>panels.get(id)??null,contains:node=>nodes.has(node)});
  installFieldHelp(root,element({}));
  return {root,button,note,nodes,panels};
}

test('hover positions help within the viewport; Escape closes only the help',()=>{
  const {root,button,note}=fixture();
  root.emit('pointerover',{target:button,pointerType:'mouse'});
  assert.equal(note.hidden,false);
  assert.equal(note.style.left,'128px');assert.equal(note.style.top,'83px');
  assert.equal(button.getAttribute('aria-expanded'),'true');
  let prevented=false,stopped=false;
  root.emit('keydown',{key:'Escape',preventDefault(){prevented=true;},stopPropagation(){stopped=true;}});
  assert.equal(note.hidden,true);assert.ok(prevented&&stopped);
  assert.equal(button.getAttribute('aria-expanded'),'false');
});

test('keyboard focus opens and touch can toggle or dismiss help',()=>{
  const {root,button,note}=fixture();
  root.emit('pointerover',{target:button,pointerType:'touch'});
  assert.equal(note.hidden,true);
  button.keyboard=true;root.emit('focusin',{target:button});assert.equal(note.hidden,false);
  root.emit('focusout',{target:button});assert.equal(note.hidden,true);button.keyboard=false;
  let prevented=false;
  root.emit('click',{target:button,preventDefault(){prevented=true;}});
  assert.equal(note.hidden,false);assert.equal(prevented,true);
  root.emit('click',{target:{}});assert.equal(note.hidden,true);
  root.emit('click',{target:button,preventDefault(){}});assert.equal(note.hidden,false);
  root.emit('click',{target:button,preventDefault(){}});assert.equal(note.hidden,true);
});

test('triggers added after installation use the same delegated help behavior',()=>{
  const {root,button,note,nodes,panels}=fixture();
  const dynamic=element({left:10,top:10,bottom:28,right:28}); dynamic.help=true;
  const dynamicNote=element({width:110,height:60});
  dynamic.setAttribute('aria-controls','dynamic-note');
  dynamic.setAttribute('aria-expanded','false');
  nodes.add(dynamic);nodes.add(dynamicNote);panels.set('dynamic-note',dynamicNote);
  root.emit('pointerover',{target:dynamic,pointerType:'mouse'});
  assert.equal(dynamicNote.hidden,false);
  assert.equal(dynamic.getAttribute('aria-expanded'),'true');
  assert.equal(note.hidden,true);
  root.emit('pointerover',{target:button,pointerType:'mouse'});
  assert.equal(note.hidden,false);
  assert.equal(dynamicNote.hidden,true);
  assert.equal(dynamic.getAttribute('aria-expanded'),'false');
  root.emit('keydown',{key:'Escape',preventDefault(){},stopPropagation(){}});
});

test('clicking inside an open help panel prevents toggling ancestor disclosure without closing the panel',()=>{
  const {root,button,note}=fixture();
  root.emit('click',{target:button,preventDefault(){}});
  assert.equal(note.hidden,false);
  let prevented=false;
  root.emit('click',{target:note,preventDefault(){prevented=true;}});
  assert.equal(prevented,true);
  assert.equal(note.hidden,false);
  root.emit('click',{target:{}});
  assert.equal(note.hidden,true);
});

test('field help compensates when an ancestor creates a transformed fixed containing block',()=>{
  const {root,button,note}=fixture();
  const offsetX=300, offsetY=90;
  note.getBoundingClientRect=()=>({
    width:160,
    height:72,
    left:offsetX+(parseFloat(note.style.left)||0),
    top:offsetY+(parseFloat(note.style.top)||0),
  });
  root.emit('pointerover',{target:button,pointerType:'mouse'});
  assert.equal(note.hidden,false);
  assert.equal(note.style.left,'-146px');
  assert.equal(note.style.top,'1px');
  const finalRect=note.getBoundingClientRect();
  assert.equal(finalRect.left,154);
  assert.equal(finalRect.top,91);
});
