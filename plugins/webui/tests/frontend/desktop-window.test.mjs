import test from 'node:test';
import assert from 'node:assert/strict';
import {desktopWindowHandler,installDesktopWindowChrome} from '../../static/desktop-window.mjs';

function fakeNode(id){
  const listeners=new Map();
  return {id,hidden:true,attrs:{},dataset:{},
    addEventListener(type,fn){listeners.set(type,fn);},
    dispatch(type,event={}){listeners.get(type)?.(event);},
    closest(selector){return this.interactive&&selector.includes('button')?this:null;}};
}

test('plain browsers keep the native titlebar and no window controls',()=>{
  const doc={documentElement:{dataset:{}},getElementById:()=>null};
  assert.equal(desktopWindowHandler({webkit:{}}),null);
  assert.equal(installDesktopWindowChrome(doc,{webkit:{}}),null);
  assert.equal(doc.documentElement.dataset.desktopShell,undefined);
});

test('desktop bridge exposes only fixed window actions and draggable titlebar',()=>{
  const sent=[];
  const handler={postMessage:action=>sent.push(action)};
  const controls=fakeNode('window-controls');
  const minimize=fakeNode('window-minimize-btn'),maximize=fakeNode('window-maximize-btn'),close=fakeNode('window-close-btn');
  const topbar=fakeNode('app-topbar'),login=fakeNode('login-view');
  const byId={ 'window-controls':controls,'window-minimize-btn':minimize,'window-maximize-btn':maximize,'window-close-btn':close,'app-topbar':topbar,'login-view':login };
  const doc={documentElement:{dataset:{}},getElementById:id=>byId[id]??null};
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
  topbar.dispatch('mousedown',{button:0,detail:1,target:{closest:()=>null},preventDefault(){}});
  assert.equal(sent.at(-1),'drag');
  topbar.dispatch('mousedown',{button:0,detail:2,target:{closest:()=>null},preventDefault(){}});
  assert.equal(sent.at(-1),'toggle-maximize');
  let prevented=false;
  topbar.dispatch('mousedown',{button:0,detail:1,target:{closest:()=>({})},preventDefault(){prevented=true;}});
  assert.equal(prevented,false,'interactive children never start a window drag');
  login.dispatch('mousedown',{button:0,detail:1,target:{closest:()=>null},preventDefault(){}});
  assert.equal(sent.at(-1),'drag');
  let cardPrevented=false;
  login.dispatch('mousedown',{button:0,detail:1,
    target:{closest:selector=>selector.includes('.login-card')?{}:null},
    preventDefault(){cardPrevented=true;}});
  assert.equal(cardPrevented,false,'login card text remains selectable instead of dragging the window');
});

test('desktop bridge treats unified chat-header and inspector header as drag regions',()=>{
  const sent=[];
  const handler={postMessage:action=>sent.push(action)};
  const chatHead=fakeNode('chat-header'),inspHead=fakeNode('inspector-header');
  const doc={
    documentElement:{dataset:{}},
    getElementById:()=>null,
    querySelector:sel=>sel==='.chat-header'?chatHead:sel==='#inspector > header.section-heading'?inspHead:null,
  };
  const win={webkit:{messageHandlers:{paDesktopWindow:handler}}};
  installDesktopWindowChrome(doc,win);
  chatHead.dispatch('mousedown',{button:0,detail:1,target:{closest:()=>null},preventDefault(){}});
  assert.equal(sent.at(-1),'drag');
  inspHead.dispatch('mousedown',{button:0,detail:2,target:{closest:()=>null},preventDefault(){}});
  assert.equal(sent.at(-1),'toggle-maximize');
  let prevented=false;
  chatHead.dispatch('mousedown',{button:0,detail:1,target:{closest:()=>({})},preventDefault(){prevented=true;}});
  assert.equal(prevented,false);
});

test('Windows WebView2 bridge activates only when __PA_DESKTOP_WINDOW__ is true',()=>{
  const sent=[];
  const webview={postMessage:msg=>sent.push(msg)};
  assert.equal(desktopWindowHandler({chrome:{webview}}),null);
  const controls=fakeNode('window-controls');
  const close=fakeNode('window-close-btn');
  const topbar=fakeNode('app-topbar');
  const byId={'window-controls':controls,'window-close-btn':close,'app-topbar':topbar};
  const doc={documentElement:{dataset:{}},getElementById:id=>byId[id]??null};
  installDesktopWindowChrome(doc,{chrome:{webview},__PA_DESKTOP_WINDOW__:true});
  assert.equal(doc.documentElement.dataset.desktopShell,'true');
  assert.equal(controls.hidden,false);
  close.dispatch('click',{preventDefault(){},stopPropagation(){}});
  assert.equal(sent.at(-1),'paDesktopWindow:close');
  topbar.dispatch('mousedown',{button:0,detail:1,target:{closest:()=>null},preventDefault(){}});
  assert.equal(sent.at(-1),'paDesktopWindow:drag');
});
