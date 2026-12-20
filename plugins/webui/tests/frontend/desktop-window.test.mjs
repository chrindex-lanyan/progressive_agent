import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import {fileURLToPath} from 'node:url';
import path from 'node:path';
import {desktopWindowHandler,installDesktopWindowChrome} from '../../static/desktop-window.mjs';

const STATIC_DIR = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../../static');

function fakeNode(id){
  const listeners=new Map();
  return {id,hidden:true,attrs:{},dataset:{},
    addEventListener(type,fn){listeners.set(type,fn);},
    dispatch(type,event={}){listeners.get(type)?.(event);}};
}

function fakeDoc(byId={}){
  const listeners=new Map();
  return {
    documentElement:{dataset:{}},
    getElementById:id=>byId[id]??null,
    addEventListener(type,fn){listeners.set(type,fn);},
    dispatch(type,event={}){listeners.get(type)?.(event);},
  };
}

function dragTarget({inRegion=true,interactive=false}={}){
  return {
    closest(selector){
      if(selector.includes('data-desktop-drag-region')) return inRegion?{}:null;
      if(interactive) return {};
      return null;
    },
  };
}

test('plain browsers keep the native titlebar and no window controls',()=>{
  const doc=fakeDoc();
  assert.equal(desktopWindowHandler({webkit:{}}),null);
  assert.equal(installDesktopWindowChrome(doc,{webkit:{}}),null);
  assert.equal(doc.documentElement.dataset.desktopShell,undefined);
});

test('desktop bridge exposes only fixed window actions and delegated drag regions',()=>{
  const sent=[];
  const handler={postMessage:action=>sent.push(action)};
  const controls=fakeNode('window-controls');
  const minimize=fakeNode('window-minimize-btn'),maximize=fakeNode('window-maximize-btn'),close=fakeNode('window-close-btn');
  const doc=fakeDoc({'window-controls':controls,'window-minimize-btn':minimize,'window-maximize-btn':maximize,'window-close-btn':close});
  const win={webkit:{messageHandlers:{paDesktopWindow:handler}}};
  installDesktopWindowChrome(doc,win);
  assert.equal(doc.documentElement.dataset.desktopShell,'true');
  assert.equal(controls.hidden,false);
  for(const [node,action] of [[minimize,'minimize'],[maximize,'toggle-maximize'],[close,'close']]){
    let prevented=false,stopped=false;
    node.dispatch('click',{preventDefault(){prevented=true;},stopPropagation(){stopped=true;}});
    assert.equal(sent.at(-1),action);
    assert.equal(prevented,true);assert.equal(stopped,true);
  }
  doc.dispatch('mousedown',{button:0,detail:1,target:dragTarget({inRegion:true}),preventDefault(){}});
  assert.equal(sent.at(-1),'drag');
  doc.dispatch('mousedown',{button:0,detail:2,target:dragTarget({inRegion:true}),preventDefault(){}});
  assert.equal(sent.at(-1),'toggle-maximize');

  // Text node targets inside a drag region fall back to parentElement.
  sent.length=0;
  doc.dispatch('mousedown',{button:0,detail:1,target:{parentElement:dragTarget({inRegion:true})},preventDefault(){}});
  assert.deepEqual(sent,['drag']);

  // Non-region or interactive targets never start a drag.
  sent.length=0;
  let prevented=false;
  doc.dispatch('mousedown',{button:0,detail:1,target:dragTarget({inRegion:false}),preventDefault(){prevented=true;}});
  doc.dispatch('mousedown',{button:0,detail:1,target:dragTarget({inRegion:true,interactive:true}),preventDefault(){prevented=true;}});
  doc.dispatch('mousedown',{button:2,detail:1,target:dragTarget({inRegion:true}),preventDefault(){prevented=true;}});
  assert.equal(prevented,false);
  assert.deepEqual(sent,[]);

  // Specific interactive selectors inside a drag region stay interactive:
  // login card text remains selectable and window controls never start a drag.
  for(const interactiveSelector of ['.login-card','.window-controls']){
    sent.length=0;
    let selectorPrevented=false;
    const target={
      closest(selector){
        if(selector.includes('data-desktop-drag-region')) return {};
        return selector.includes(interactiveSelector)?{}:null;
      },
    };
    doc.dispatch('mousedown',{button:0,detail:1,target,preventDefault(){selectorPrevented=true;}});
    assert.equal(selectorPrevented,false,`${interactiveSelector} must not start a window drag`);
    assert.deepEqual(sent,[],`${interactiveSelector} must not send a drag action`);
  }
});

test('index.html marks all unified top headers (including main chat header) as drag regions',()=>{
  const html=fs.readFileSync(path.join(STATIC_DIR,'index.html'),'utf8');
  assert.match(html,/<section id="login-view"[^>]*data-desktop-drag-region/);
  assert.match(html,/<header[^>]*id="app-topbar"[^>]*data-desktop-drag-region/);
  assert.match(html,/<header class="chat-header team-observer-head"[^>]*data-desktop-drag-region/);
  assert.match(html,/<\/dialog><header class="chat-header"[^>]*data-desktop-drag-region/);
  assert.match(html,/<aside id="inspector"[^>]*><header class="section-heading"[^>]*data-desktop-drag-region/);
});

test('Windows WebView2 bridge activates only when __PA_DESKTOP_WINDOW__ is true',()=>{
  const sent=[];
  const webview={postMessage:msg=>sent.push(msg)};
  assert.equal(desktopWindowHandler({chrome:{webview}}),null);
  const controls=fakeNode('window-controls');
  const close=fakeNode('window-close-btn');
  const doc=fakeDoc({'window-controls':controls,'window-close-btn':close});
  installDesktopWindowChrome(doc,{chrome:{webview},__PA_DESKTOP_WINDOW__:true});
  assert.equal(doc.documentElement.dataset.desktopShell,'true');
  assert.equal(controls.hidden,false);
  close.dispatch('click',{preventDefault(){},stopPropagation(){}});
  assert.equal(sent.at(-1),'paDesktopWindow:close');
  doc.dispatch('mousedown',{button:0,detail:1,target:dragTarget({inRegion:true}),preventDefault(){}});
  assert.equal(sent.at(-1),'paDesktopWindow:drag');
});
