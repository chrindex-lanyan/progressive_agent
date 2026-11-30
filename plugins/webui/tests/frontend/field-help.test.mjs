import test from 'node:test';
import assert from 'node:assert/strict';
import {installFieldHelp} from '../../static/views/field-help.mjs';

function element(rect){
  const handlers=new Map(), attributes=new Map();
  return {hidden:true,style:{},keyboard:false,getBoundingClientRect:()=>rect,
    getClientRects:()=>[rect],contains(other){return other===this;},matches(){return this.keyboard;},
    setAttribute:(name,value)=>attributes.set(name,value),getAttribute:name=>attributes.get(name),
    addEventListener:(name,fn)=>handlers.set(name,fn),emit(name,props={}){handlers.get(name)?.(props);}};
}
function fixture(){
  const button=element({left:288,top:169,bottom:189}), note=element({width:186,height:80});
  button.setAttribute('aria-controls','note');
  button.setAttribute('aria-expanded','false');
  const root=Object.assign(element({}),{getElementById:()=>note,querySelectorAll:()=>[button],documentElement:{clientWidth:320,clientHeight:200}});
  installFieldHelp(root,element({}));
  return {root,button,note};
}

test('hover positions help within the viewport; Escape closes only the help',()=>{
  const {root,button,note}=fixture();
  button.emit('pointerenter',{pointerType:'mouse'});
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
  button.emit('pointerenter',{pointerType:'touch'});
  assert.equal(note.hidden,true);
  button.keyboard=true;button.emit('focus');assert.equal(note.hidden,false);
  button.emit('blur');assert.equal(note.hidden,true);button.keyboard=false;
  button.emit('click');assert.equal(note.hidden,false);
  root.emit('click',{target:button});assert.equal(note.hidden,false);
  root.emit('click',{target:{}});assert.equal(note.hidden,true);
});
