import test from 'node:test';
import assert from 'node:assert/strict';
import {createRunActionsMenu} from '../../static/run-actions-menu.mjs';

function fakeNode(id,{items=[]}={}){
  const listeners=new Map();
  return {id,hidden:id==='run-actions-menu',attrs:{},focused:0,
    items,
    addEventListener(type,fn){listeners.set(type,fn);},
    dispatch(type,event={}){listeners.get(type)?.(event);},
    setAttribute(name,value){this.attrs[name]=String(value);},
    getAttribute(name){return this.attrs[name];},
    contains(target){return target===this||this.items.includes(target)||target?.inside?.has?.(this);},
    querySelectorAll(){return this.items;},
    focus(){this.focused++;},
    closest(selector){return selector==='button'&&this.tag==='button'?this:null;}};
}

test('run action popover opens near send button, closes on action/outside and restores focus on Escape',()=>{
  const boundary=fakeNode('stop-boundary-btn');boundary.tag='button';
  const stop=fakeNode('stop-immediate-btn');stop.tag='button';
  const resume=fakeNode('resume-btn');resume.tag='button';
  const menu=fakeNode('run-actions-menu',{items:[boundary,stop,resume]});
  const toggle=fakeNode('run-actions-toggle');
  const control=fakeNode('run-actions-control');
  control.items=[toggle,menu];
  const reset=fakeNode('reset-budget');reset.checked=false;
  const changes=[];
  const docListeners=new Map();
  const doc={getElementById:id=>({'run-actions-control':control,'run-actions-toggle':toggle,'run-actions-menu':menu,'reset-budget':reset}[id]??null),
    addEventListener(type,fn){docListeners.set(type,fn);}};
  const api=createRunActionsMenu(doc,{onChange:value=>changes.push(value)});
  assert.equal(api.isOpen(),false);
  toggle.dispatch('click',{stopPropagation(){}});
  assert.equal(api.isOpen(),true);
  assert.equal(menu.hidden,false);
  assert.equal(toggle.getAttribute('aria-expanded'),'true');
  assert.equal(boundary.focused,1,'first enabled action receives focus');
  menu.dispatch('click',{target:stop});
  assert.equal(api.isOpen(),false);
  assert.equal(toggle.getAttribute('aria-expanded'),'false');
  assert.equal(toggle.focused,1,'closing action returns focus to expander');
  toggle.dispatch('click',{stopPropagation(){}});
  docListeners.get('click')?.({target:{}});
  assert.equal(api.isOpen(),false,'outside click closes');
  api.open();
  let prevented=false;
  docListeners.get('keydown')?.({key:'Escape',preventDefault(){prevented=true;},stopImmediatePropagation(){}});
  assert.equal(prevented,true);
  assert.equal(api.isOpen(),false);
  reset.checked=true;reset.dispatch('change');
  assert.deepEqual(changes,[true],'budget reset switch notifies availability sync');
  reset.checked=false;reset.dispatch('change');
  assert.deepEqual(changes,[true,false]);
  api.open();
  control.hidden=true;api.sync();
  assert.equal(api.isOpen(),false,'hiding the control closes an open popover');
});
