import test from 'node:test';
import assert from 'node:assert/strict';
import {createState, selectSession} from '../../static/state.mjs';
import {createBrowserView, previewUrl} from '../../static/views/browser.mjs';
import {createInspectorSpaceController} from '../../static/views/workspace-files.mjs';
import {installFakeDocument} from './fake-document.mjs';

const settle = () => new Promise(resolve => setImmediate(resolve));

function setup(t, frame = {active:false}, desktop = null) {
  const byId = installFakeDocument(t);
  const node = key => byId('browser-' + key);
  const state = createState();
  state.authenticated = true;
  state.capabilities.add('browser.control');
  selectSession(state, {id:'session-a'});
  state.data = {metadata:{lifecycle:'active'}};
  const calls = [], drawn = [], timers = new Set();
  const clock = {
    setTimeout(callback, delay) {timers.add(callback); callback.delay = delay; return callback;},
    clearTimeout(callback) {timers.delete(callback);},
  };
  function tick() {
    const pending = [...timers]; timers.clear();
    for (const callback of pending) callback();
  }
  const rpc = {async call(method, params, _timeout, signal) {
    assert.equal(method, 'browser.control');
    calls.push({params,signal});
    switch (params.action) {
      case 'frame': return typeof frame === 'function' ? frame() : frame;
      case 'takeover': case 'show': frame.takeover = true; break;
      case 'release': frame.takeover = false; break;
      case 'close': frame.active = false; break;
    }
    return {ok:true};
  }};
  const decode = async jpeg => ({jpeg,naturalWidth:640,naturalHeight:360});
  node('pointer').style = {};
  node('ime').style = {};
  node('frame').getContext = () => ({drawImage:image=>drawn.push(image.jpeg)});
  node('frame').getBoundingClientRect = () => ({left:32,top:20,width:320,height:180});
  const view = createBrowserView(state,{rpc,clock,decode,...desktop?.(node,byId)});
  t.after(view.reset);
  return {state,view,byId,node,calls,drawn,timers,tick,rpc};
}

function nativeHost() {
  const messages=[], listeners=new Map();
  const observer=key=>class {
    constructor(callback) { this.callback=callback; }
    observe() { listeners.set(key,this.callback); }
    disconnect() { listeners.delete(key); }
  };
  const win={
    __PA_DESKTOP_BROWSER__:true, innerWidth:900, innerHeight:600, devicePixelRatio:1.25,
    chrome:{webview:{postMessage(value){
      assert.ok(value.startsWith('paBrowser:'));
      messages.push(JSON.parse(value.slice('paBrowser:'.length)));
    }}},
    ResizeObserver:observer('slot'), MutationObserver:observer('dialog'),
    addEventListener:(key,callback)=>listeners.set(key,callback),
    removeEventListener:key=>listeners.delete(key),
  };
  const box={left:240,top:60,width:480,height:320};
  function attach(node,byId) {
    const slot=node('native');
    slot.getBoundingClientRect=()=>box;
    return {window:win,document:{getElementById:byId,
      querySelector:()=>box.modal,elementFromPoint:()=>box.covered?null:slot}};
  }
  return {attach,box,win,messages,listeners};
}

test('desktop positions the child view in physical pixels and yields to overlays and clipping',async t=>{
  const host=nativeHost();
  const frame={active:true,takeover:true,origin:'http://localhost',native_view:'a'};
  const {view,node,calls,tick,drawn}=setup(t,frame,host.attach);
  const {box,win,messages,listeners}=host;
  view.sync(true); await settle();
  assert.equal(calls[0].params.native,true);
  assert.deepEqual(messages,[{view:'a',rect:[300,75,600,400]}]);
  assert.equal(node('frame').hidden,true);
  assert.equal(node('native').hidden,false);
  assert.equal(node('inputs').hidden,true);
  assert.equal(node('ime').disabled,true);
  assert.equal(node('zoom').hidden,true);
  assert.equal(node('origin').textContent,frame.origin);
  assert.deepEqual(drawn,[]);
  tick(); await settle();
  assert.equal(messages.length,1);
  box.width=400;
  listeners.get('slot')();
  assert.deepEqual(messages.at(-1).rect,[300,75,500,400]);
  win.devicePixelRatio=1.5;
  listeners.get('resize')();
  assert.deepEqual(messages.at(-1).rect,[360,90,600,480]);
  for(const key of ['covered','modal']) {
    box[key]=true;
    listeners.get(key==='covered'?'scroll':'dialog')();
    assert.deepEqual(messages.at(-1),{view:'a',rect:null});
    box[key]=false;
    listeners.get('dialog')();
    assert.ok(messages.at(-1).rect);
  }
  box.top=-10;
  listeners.get('scroll')();
  assert.equal(messages.at(-1).rect,null);
  box.top=10;
  listeners.get('scroll')();
  assert.deepEqual(messages.at(-1).rect,[360,15,600,480]);
  await node('control').onclick();
  assert.equal(calls.at(-2).params.action,'release');
  assert.equal(node('control').textContent,'接管交互');
  view.sync(false);
  assert.deepEqual(messages.at(-1),{view:'a',rect:null});
  assert.equal(listeners.size,0);
  assert.equal(node('native').hidden,true);
});

test('desktop detaches on session switch, blocked navigation, image fallback and frame error',async t=>{
  const host=nativeHost();
  const frame={active:true,takeover:true,origin:'http://localhost',native_view:'first'};
  const {view,state,node,tick,rpc,drawn}=setup(t,frame,host.attach);
  const {messages}=host;
  view.sync(true); await settle();
  selectSession(state,{id:'session-b'});
  state.data={metadata:{lifecycle:'active'}};
  frame.native_view='second';
  view.sync(true);
  assert.deepEqual(messages.at(-1),{view:'first',rect:null});
  await settle();
  assert.equal(messages.at(-1).view,'second');
  frame.blocked=true;
  tick(); await settle();
  assert.deepEqual(messages.at(-1),{view:'second',rect:null});
  assert.equal(node('native').hidden,true);
  frame.blocked=false;
  tick(); await settle();
  assert.ok(messages.at(-1).rect);
  delete frame.native_view;
  Object.assign(frame,{width:1280,height:800,image_base64:'jpeg'});
  tick(); await settle();
  assert.equal(messages.at(-1).rect,null);
  assert.deepEqual(drawn,['jpeg']);
  frame.native_view='third';
  tick(); await settle();
  assert.equal(messages.at(-1).view,'third');
  assert.equal(node('frame').hidden,true);
  rpc.call=async()=>{throw new Error('lost');};
  tick(); await settle();
  assert.deepEqual(messages.at(-1),{view:'third',rect:null});
  assert.equal(node('native').hidden,true);
  assert.equal(host.listeners.size,0);
});

test('browser tab follows workspace capability and keyboard navigation', t => {
  const {state, view, byId, calls} = setup(t);
  const tab = byId('inspector-space-browser');
  const session = byId('inspector-space-session');
  for (const element of [tab,session]) element.classList = {toggle(){}};
  const controller = createInspectorSpaceController({sessionBtn:session,browserBtn:tab,
    browserSpace:byId('inspector-browser-space'),onChange:space=>view.sync(space==='browser')});
  state.capabilities.clear();
  view.sync(true);
  assert.equal(tab.hidden,true);
  assert.equal(controller.select('browser'),'session');
  state.capabilities.add('browser.control');
  view.sync(false);
  assert.equal(tab.hidden,false);
  assert.equal(calls.length,0);
  session.dispatch('keydown',{key:'End',preventDefault(){}});
  assert.equal(controller.current(),'browser');
  assert.equal(byId('inspector-browser-space').hidden,false);
  assert.deepEqual(calls[0].params,{session_id:'session-a',action:'frame'});
});

test('plugin changes refresh browser access from the current Core and clear revoked frames', async t => {
  const {state,view,rpc,byId,node,timers} = setup(t,{
    active:true,takeover:true,origin:'http://localhost',image_base64:'jpeg',width:800,height:450,
  });
  state.capabilities.add('session.list');
  view.sync(true);
  await settle();
  assert.equal(node('frame').hidden,false);
  const requests = [];
  rpc.call = method => {
    assert.equal(method,'system.info');
    return new Promise(resolve=>requests.push(resolve));
  };
  const stale = view.refreshCapability(), active = view.refreshCapability();
  requests[1]({capabilities:[]});
  requests[0]({capabilities:['browser.control']});
  await Promise.all([active,stale]);
  view.sync(true);
  assert.equal(byId('inspector-space-browser').hidden,true);
  assert.equal(node('frame').hidden,true);
  assert.equal(timers.size,0);
  assert.equal(state.capabilities.has('session.list'),true);
  const previousWorkspace = view.refreshCapability();
  state.workspaceId = 'another';
  requests[2]({capabilities:['browser.control']});
  await previousWorkspace;
  assert.equal(state.capabilities.has('browser.control'),false);
  const enabled = view.refreshCapability();
  requests[3]({capabilities:['browser.control']});
  await enabled;
  view.sync(false);
  assert.equal(byId('inspector-space-browser').hidden,false);
});

test('manual navigation accepts HTTP(S) sites and workspace previews, without navigation on view', async t => {
  for (const invalid of ['file:///tmp/a','javascript:test','file://example.org','http://localhost@external.test',
    'http://user:pwd@127.0.0.1:8000','https://@example.org','https:example.org','ftp://example.org']) assert.equal(previewUrl(invalid),null);
  for (const valid of ['http://localhost:8000/','http://127.0.0.1:1234/a','https://[::1]/','http://intranet:8080/','https://example.org/a?q=x','http://192.168.1.8/'])
    assert.equal(previewUrl(valid),valid);
  const {view,node,calls} = setup(t);
  view.sync(true);
  await settle();
  assert.equal(calls.length,1);
  node('url').value = 'file:///tmp/a';
  await node('open').onclick();
  assert.equal(calls.length,1);
  assert.match(node('error').textContent,/HTTP/);
  node('url').value = 'http://localhost:8080';
  await node('open').onclick();
  assert.deepEqual(calls[1].params,{session_id:'session-a',action:'navigate',url:'http://localhost:8080/'});
  assert.equal(node('error').textContent,'');
});

test('a model-opened origin can be opened directly and updates without replacing drafts', async t => {
  const frame = {active:true,takeover:false,origin:'https://first.test',image_base64:'frame',width:800,height:600};
  const {view,node,calls,tick} = setup(t,frame);
  view.sync(true);
  await settle();
  assert.equal(node('url').value,'https://first.test/');
  await node('open').onclick();
  assert.equal(calls[1].params.url,'https://first.test/');
  assert.equal(node('error').textContent,'');
  await node('control').onclick();
  frame.origin = 'https://second.test';
  tick(); await settle();
  assert.equal(node('url').value,'https://second.test/');
  node('url').value='https://draft.test/path';
  node('url').oninput();
  frame.origin = 'https://third.test';
  tick(); await settle();
  assert.equal(node('url').value,'https://draft.test/path');
  assert.equal(node('origin').hidden,false);
  assert.equal(node('origin').textContent,frame.origin);
});

test('a redirect back to the current site replaces the requested alias in the address bar', async t => {
  const frame={active:true, takeover:true, origin:'https://www.example.org', image_base64:'img', width:800, height:600};
  const {view,node,rpc}=setup(t,frame);
  const call=rpc.call;
  rpc.call=async (...args)=>args[1].action==='navigate' ? {ok:true,origin:frame.origin} : call(...args);
  view.sync(true);
  await settle();
  node('url').value='https://example.org';
  node('url').oninput();
  await node('open').onclick();
  assert.equal(node('url').value,'https://www.example.org/');
  assert.equal(node('origin').hidden,true);
});

test('a desktop shell using external Chromium also sends the sidebar viewport', async t => {
  const frame = {active:true,takeover:false,desktop:true,origin:'https://example.org',image_base64:'old',width:1280,height:800};
  const {view,node,calls} = setup(t,frame,nativeHost().attach);
  Object.assign(node('preview'),{clientWidth:530,clientHeight:680});
  node('developer').offsetHeight=34;
  view.sync(true);
  await settle();
  await node('control').onclick();
  assert.deepEqual(calls[1].params.viewport,{width:530,height:640});
  assert.equal(node('frame').hidden,false);
});

test('opening a website fits the streamed page to the sidebar and preserves the actual origin when editing', async t => {
  const frame = {active:false};
  const {view,node,calls} = setup(t,frame);
  Object.assign(node('preview'),{clientWidth:500,clientHeight:840});
  node('developer').offsetHeight=34;
  view.sync(true);
  await settle();
  node('url').value = 'https://example.org/page';
  Object.assign(frame,{active:true,takeover:true,origin:'https://example.org',width:800,height:1280,image_base64:'preview'});
  await node('open').onclick();
  assert.deepEqual(calls[1].params,{session_id:'session-a',action:'navigate',url:'https://example.org/page',viewport:{width:500,height:800}});
  assert.equal(node('origin').hidden,true);
  assert.equal(node('url').value,'https://example.org/page');
  node('url').value='https://other.test/';
  node('url').oninput();
  assert.equal(node('origin').hidden,false);
  assert.equal(node('origin').textContent,frame.origin);
  await node('frame').onclick({clientX:192,clientY:110});
  const click=calls.find(call=>call.params.action==='click').params;
  assert.deepEqual([click.x,click.y],[400,640]);
  assert.ok(calls.filter(call=>call.params.action==='frame').every(call=>!call.params.viewport));
});

test('takeover disables old coordinates until the resized frame arrives', async t => {
  const frame = {active:true,takeover:false,origin:'https://example.org',image_base64:'old',width:1280,height:800};
  let next = frame;
  const {view,node,calls} = setup(t,()=>next);
  Object.assign(node('preview'),{clientWidth:350,clientHeight:640});
  node('developer').offsetHeight=34;
  view.sync(true);
  await settle();
  assert.equal(node('frame').hidden,false);
  let deliver;
  next = new Promise(resolve=>{deliver=resolve;});
  const takeover = node('control').onclick();
  await settle();
  assert.deepEqual(calls[1].params.viewport,{width:350,height:600});
  assert.equal(node('frame').hidden,true);
  await node('frame').onclick({clientX:192,clientY:110});
  assert.ok(!calls.some(call=>call.params.action==='click'));
  deliver({...frame,takeover:true,image_base64:'new',width:800,height:1371});
  await takeover;
  assert.equal(node('frame').hidden,false);
});

test('preview errors expire independently of polling and clear on pane change', async t => {
  const {view,node,calls,timers} = setup(t);
  view.sync(true);
  await settle();
  assert.equal(node('wait').textContent,'未打开');
  node('url').value = 'file:///tmp/a';
  node('open').onclick();
  const old = [...timers].find(timer=>timer.delay===4000);
  assert.ok(old);
  node('open').onclick();
  assert.equal(timers.has(old),false);
  old();
  assert.match(node('error').textContent,/HTTP/);
  const current = [...timers].find(timer=>timer.delay===4000);
  timers.delete(current);
  current();
  assert.equal(node('error').textContent,'');
  assert.equal(timers.size,1);
  assert.equal(calls.length,1);
  node('open').onclick();
  view.sync(false);
  assert.equal(timers.size,0);
  assert.equal(node('error').textContent,'');
});

test('closing the inspector preserves a browser handoff hint only for its owner', async t => {
  const {state,view,node,calls} = setup(t,{active:true,takeover:true,origin:'https://example.org',image_base64:'jpeg',width:1280,height:720});
  view.sync(true);
  await settle();
  assert.equal(node('resume').hidden,true);
  view.sync(false);
  assert.equal(node('resume').hidden,false);
  assert.deepEqual(calls.map(c=>c.params.action),['frame']);
  selectSession(state,{id:'session-b'});
  view.sync(false);
  assert.equal(node('resume').hidden,true);
});

test('model views are read-only until takeover, then map coordinates and input to the presented origin', async t => {
  const frame = {active:true,takeover:false,origin:'https://example.org',image_base64:'jpeg',width:1280,height:720};
  const {view,node,calls,drawn,tick,timers} = setup(t,frame);
  const canvas = node('frame');
  view.sync(true);
  await settle();
  assert.deepEqual(drawn,['jpeg']);
  await canvas.onclick({clientX:192,clientY:110});
  assert.equal(calls.length,1);
  await node('control').onclick();
  assert.equal(calls[1].params.action,'takeover');
  assert.equal(node('error').textContent,'');
  assert.equal(node('inputs').hidden,false);
  await canvas.onclick({clientX:192,clientY:110});
  const scope = {origin:'https://example.org',session_id:'session-a'};
  assert.deepEqual(calls.at(-2).params,{...scope,action:'click',x:640,y:360});
  node('text').value = '本地输入';
  await node('type').onclick();
  assert.deepEqual(calls.at(-2).params,{...scope,action:'type',text:'本地输入'});
  assert.equal(node('text').value,'');
  await canvas.onkeydown({key:'Enter',preventDefault(){}});
  assert.deepEqual(calls.at(-2).params,{...scope,action:'key',key:'Enter'});
  canvas.dispatch('wheel',{clientX:192,clientY:110,deltaX:0,deltaY:50,deltaMode:0,preventDefault(){}});
  await settle();
  assert.deepEqual(calls.at(-2).params,{...scope,action:'scroll',x:640,y:360,delta_x:0,delta_y:50});
  node('text').value = 'draft';
  frame.origin = 'https://second.example';
  tick();
  await settle();
  assert.equal(node('text').value,'');
  await node('control').onclick();
  assert.equal(calls.at(-2).params.action,'release');
  assert.equal(node('inputs').hidden,true);
  await node('show').onclick();
  assert.equal(node('inputs').hidden,false);
  node('text').value = 'clear-on-hide';
  view.sync(false);
  assert.equal(timers.size,0);
  assert.equal(node('text').value,'');
  assert.equal(canvas.hidden,true);
  assert.equal(frame.takeover,true);
});

test('blocked navigation hides the frame and inputs without trapping a human takeover', async t => {
  const frame = {active:true,takeover:true,origin:'https://example.org',image_base64:'jpeg',width:1280,height:720};
  const {view,node,calls,tick,drawn} = setup(t,frame);
  view.sync(true);
  await settle();
  node('text').value = 'draft input';
  delete frame.image_base64;
  frame.blocked = true;
  tick();
  await settle();
  assert.equal(node('frame').hidden,true);
  assert.equal(node('text').value,'');
  assert.equal(node('text').disabled,true);
  assert.equal(node('inputs').hidden,true);
  assert.equal(node('enter').disabled,true);
  assert.equal(node('actions').hidden,false);
  assert.match(node('wait').textContent,/跨站跳转.*地址栏/);
  assert.equal(node('control').textContent,'交还模型');
  assert.equal(node('control').disabled,false);
  assert.equal(node('close').disabled,false);
  await node('frame').onclick({clientX:72,clientY:61});
  assert.ok(calls.every(c=>c.params.action==='frame'));
  await node('control').onclick();
  assert.equal(calls.at(-2).params.action,'release');
  assert.equal(node('actions').hidden,false);
  assert.equal(node('close').disabled,false);
  await node('close').onclick();
  assert.equal(calls.at(-2).params.action,'close');
  assert.equal(node('actions').hidden,true);
  assert.deepEqual(drawn,['jpeg']);
});

test('only the current session draws frames, with no overlap or timer after hide', async t => {
  const frames = [];
  const {view,state,drawn,calls,timers} = setup(t,()=>new Promise(resolve=>frames.push(resolve)));
  view.sync(true);
  view.sync(true);
  assert.equal(calls.length,1);
  selectSession(state,{id:'session-b'});
  state.data = {metadata:{lifecycle:'active'}};
  view.sync(true);
  assert.equal(calls[0].signal.aborted,true);
  assert.equal(calls[1].params.session_id,'session-b');
  const frame = {active:true,width:800,height:400,origin:'http://localhost:8080'};
  frames[1]({...frame,image_base64:'b'});
  frames[0]({...frame,image_base64:'a'});
  await settle();
  assert.deepEqual(drawn,['b']);
  assert.equal(timers.size,1);
  state.data.metadata.lifecycle = 'archived';
  view.sync(true);
  assert.equal(timers.size,0);
});

test('a frame failure stops polling and never displays the raw service response',async t=>{
  const {view,node,timers,tick,calls} = setup(t,()=>{throw new Error('private details');});
  view.sync(true);
  await settle();
  assert.equal(timers.size,1);
  assert.ok(node('error').textContent);
  assert.doesNotMatch(node('error').textContent,/private/);
  tick();
  await settle();
  assert.equal(calls.length,1);
  assert.equal(timers.size,0);
  assert.equal(node('error').textContent,'');
  assert.equal(node('wait').textContent,'已断开');
  assert.equal(node('refresh').disabled,false);
});

test('model pointer scales with the preview and clears on takeover, blocking and reset', async t => {
  const frame={active:true,takeover:false,desktop:false,origin:'https://example.org',image_base64:'jpeg',
    width:1280,height:800,pointer:{action:'click',x:320,y:400}};
  const {view,node,tick}=setup(t,frame);
  view.sync(true);
  await settle();
  assert.equal(node('show').hidden,true);
  assert.equal(node('pointer').hidden,false);
  assert.equal(node('pointer').style.left,'25%');
  assert.equal(node('pointer').style.top,'50%');
  node('zoom').onclick();
  assert.equal(node('surface').dataset.native,'true');
  await node('control').onclick();
  assert.equal(node('pointer').hidden,true);
  frame.desktop=true;
  frame.pointer=null;
  await node('control').onclick();
  assert.equal(node('show').hidden,false);
  assert.equal(node('pointer').hidden,true);
  frame.pointer={action:'type',x:960,y:10};
  tick(); await settle();
  assert.equal(node('pointer').dataset.action,'type');
  frame.blocked=true;
  tick(); await settle();
  assert.equal(node('pointer').hidden,true);
  view.reset();
  assert.equal(node('surface').dataset.native,'false');
});

test('concurrent input keeps ordering, coalesces wheel events and drops pending input when hidden',async t=>{
  const frame={active:true,takeover:true,origin:'https://example.org',width:1280,height:800,image_base64:'jpeg'};
  const {view,node,rpc,calls}=setup(t,frame);
  view.sync(true);
  await settle();
  const canvas=node('frame');
  const key=key=>canvas.onkeydown({key,preventDefault(){}});
  const wheel=y=>canvas.dispatch('wheel',{clientX:192,clientY:110,deltaX:0,deltaY:y,deltaMode:0,preventDefault(){}});
  const original=rpc.call;
  let resume;
  rpc.call=async (...args)=>{
    const result=await original(...args);
    if (args[1].action==='click') await new Promise(resolve=>{resume=resolve;});
    return result;
  };
  const click=()=>canvas.onclick({clientX:192,clientY:110});
  const first=click();
  key('a');key('B');key('Enter');wheel(3);wheel(4);
  await settle();resume();await first;
  assert.deepEqual(calls.map(c=>c.params.action),['frame','click','type','key','scroll','frame']);
  assert.equal(calls[2].params.text,'aB');
  assert.equal(calls[4].params.delta_y,7);
  const second=click();
  key('x');
  await settle();
  view.sync(false);
  resume();
  await second;
  assert.equal(calls.at(-1).params.action,'click');
});

test('unchanged frames update controls without drawing and request lossless once when still', async t => {
  const frame={active:true,takeover:false,origin:'https://example.org',width:1280,height:800,
    frame_id:'one',image_base64:'jpeg'};
  const {view,node,calls,tick,timers,drawn}=setup(t,frame);
  view.sync(true); await settle();
  const motionDelay=[...timers][0].delay;
  delete frame.image_base64;
  frame.takeover=true;
  for(let i=0;i<4;i++) {
    tick(); await settle();
    assert.equal(calls.at(-1).params.if_frame_id,'one');
    assert.equal(calls.at(-1).params.lossless,undefined);
  }
  assert.equal(node('inputs').hidden,false);
  assert.deepEqual(drawn,['jpeg']);
  frame.image_base64='png';
  frame.image_format='png';
  tick(); await settle();
  assert.equal(calls.at(-1).params.lossless,true);
  assert.ok([...timers][0].delay>motionDelay);
  delete frame.image_base64;
  await node('frame').onclick({clientX:192,clientY:110});
  for(let i=0;i<6;i++) {tick(); await settle();}
  assert.equal(calls.filter(c=>c.params.lossless).length,1);
  assert.deepEqual(drawn,['jpeg','png']);
  frame.frame_id='two';
  frame.image_base64='next';
  tick(); await settle();
  assert.equal([...timers][0].delay,motionDelay);
  assert.deepEqual(drawn,['jpeg','png','next']);
});

test('takeover handles committed text and paste, cancelling composition on origin change', async t => {
  const frame={active:true,takeover:true,origin:'https://example.org',width:1280,height:800,image_base64:'jpeg'};
  const {view,node,calls,tick}=setup(t,frame);
  view.sync(true); await settle();
  await node('frame').onclick({clientX:192,clientY:110});
  const ime=node('ime');
  assert.equal(ime.focused,true);
  assert.equal(ime.style.left,'50%');
  ime.oncompositionstart();
  ime.onkeydown({key:'Enter',isComposing:true});
  ime.value='zhong';
  ime.oninput({isComposing:true});
  await ime.oncompositionend({data:'中文'});
  ime.value='中文';
  await ime.oninput({inputType:'insertFromComposition'});
  ime.value='粘贴';
  await ime.oninput({inputType:'insertFromPaste'});
  ime.oncompositionstart();
  frame.origin='https://next.example.org';
  tick(); await settle();
  await ime.oncompositionend({data:'旧页面输入'});
  assert.deepEqual(calls.filter(c=>c.params.action==='type').map(c=>c.params.text),['中文','粘贴']);
  assert.equal(ime.value,'');
});

test('frame updates continue during input and stop queued keys on ownership change',async t=>{
  const frame={active:true,takeover:true,origin:'https://example.org',width:1280,height:800,image_base64:'first'};
  const {view,node,rpc,calls,tick,drawn}=setup(t,frame);
  view.sync(true); await settle();
  const original=rpc.call;
  let resume;
  rpc.call=(...args)=>args[1].action==='click'?new Promise(resolve=>{resume=resolve;}):original(...args);
  const click=node('frame').onclick({clientX:192,clientY:110});
  node('frame').onkeydown({key:'x',preventDefault(){}});
  frame.image_base64='second';
  frame.takeover=false;
  tick(); await settle();
  assert.deepEqual(drawn,['first','second']);
  resume(); await click;
  assert.equal(calls.some(c=>c.params.action==='type'),false);
});

test('loss of preview during takeover leaves release and close usable without blind input', async t => {
  const frame={active:true,takeover:true,origin:'https://example.org',width:1280,height:800,image_base64:'jpeg'};
  const {view,node,rpc,calls,tick,drawn}=setup(t,frame);
  view.sync(true); await settle();
  tick(); await settle();
  assert.deepEqual(drawn,['jpeg']);
  const original=rpc.call;
  rpc.call=async (...args)=>{
    if(args[1].action==='frame') throw new Error('frame failed');
    return original(...args);
  };
  tick(); await settle();
  assert.equal(node('frame').hidden,true);
  assert.equal(node('inputs').hidden,true);
  assert.equal(node('actions').hidden,false);
  assert.equal(node('control').textContent,'交还模型');
  await node('control').onclick();
  assert.equal(calls.at(-1).params.action,'release');
  assert.equal(node('control').textContent,'接管交互');
});
