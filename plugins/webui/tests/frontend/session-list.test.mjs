import test from 'node:test';
import assert from 'node:assert/strict';
import {createSessionList} from '../../static/session-list.mjs';
import {createEvents} from '../../static/events.mjs';
import {createState,selectSession,sessionIdFromHash} from '../../static/state.mjs';
import {Node} from './fake-dom.mjs';

function fixture(t,handler,paged=true) {
  const nodes=new Map(),node=id=>{if(!nodes.has(id))nodes.set(id,new Node('div'));return nodes.get(id);};
  const old=Object.getOwnPropertyDescriptor(globalThis,'document');
  Object.defineProperty(globalThis,'document',{configurable:true,value:{getElementById:node}});
  const state=createState();state.authenticated=true;state.capabilities=new Set(paged?['session.list','session.list.page']:['session.list']);
  const calls=[],errors=[],changes=[],loads=[];
  const view=createSessionList(state,{rpc:{call(method,params){calls.push({method,params});return handler(method,params);}},onChange:q=>changes.push(q),onLoaded:value=>loads.push(value),onError:e=>errors.push(e)});
  t.after(()=>{view.clear();if(old)Object.defineProperty(globalThis,'document',old);else delete globalThis.document;});
  return {state,node,calls,errors,changes,loads,view};
}
const page=(rows,next=null)=>({sessions:rows.map(id=>({id,title:'Title '+id})),metadata:{},has_more:next!==null,next_cursor:next});
const deferred=()=>{let resolve;const promise=new Promise(done=>{resolve=done;});return {promise,resolve};};

test('first WebSocket connection replaces an in-flight bootstrap list with current data',async t=>{
  const pending=deferred();let reads=0,fresh;
  const f=fixture(t,()=>++reads===1?pending.promise:page(['fresh']));
  const beforeConnection=f.view.load(),sockets=[];
  class WS {constructor(){sockets.push(this);}close(){}}
  const clock={setTimeout:()=>1,clearTimeout(){},setInterval:()=>2,clearInterval(){}};
  const controller=createEvents({state:f.state,rpc:{call(){throw Error('unexpected session RPC');}},
    WebSocketClass:WS,clock,location:{protocol:'http:',host:'localhost'},onError:error=>{throw error;},
    onConnection(){},onChange:()=>f.view.render(),onConnectionReady:()=>{fresh=f.view.load();}});
  controller.start();sockets[0].onopen();await fresh;
  pending.resolve(page(['obsolete']));await beforeConnection;
  assert.deepEqual(f.state.sessions.map(row=>row.id),['fresh']);
  assert.equal(f.calls.length,2);assert.match(f.node('sessions-status').textContent,/已加载 1/);
  const old=sockets[0];controller.reconnect();old.onopen();assert.equal(f.calls.length,2);
  sockets[1].onopen();await fresh;assert.equal(f.calls.length,3);
  controller.stop();
});

test('history pages append all rows, preserve selection and request the returned cursor',async t=>{
  const responses=[page(['a','b'],'second'),page(['b','c'])];
  const f=fixture(t,()=>responses.shift());
  assert.equal(f.calls.length,0);
  f.state.session={id:'selected-on-another-page'};
  await f.view.load();
  assert.equal(f.node('sessions-more').hidden,false);
  await f.view.load(true);
  assert.deepEqual(f.state.sessions.map(row=>row.id),['a','b','c']);
  assert.deepEqual(f.calls.map(call=>call.method),['session.list.page','session.list.page']);
  assert.equal(f.calls[1].params.cursor,'second');
  assert.equal(f.state.session.id,'selected-on-another-page');
  assert.equal(f.node('sessions-more').hidden,true);
  assert.match(f.node('sessions-status').textContent,/已到末页/);
  await f.view.load(true);assert.equal(f.calls.length,2);
});

test('new server query rejects a late previous page and searches beyond loaded rows',async t=>{
  const old=deferred(),fresh=deferred();let index=0;
  const f=fixture(t,()=>++index===1?old.promise:fresh.promise);
  const pending=f.view.load();
  f.view.search('校验 100%_');
  const search=f.view.load();
  fresh.resolve(page(['needle']));await search;
  old.resolve(page(['stale'],'old-cursor'));await pending;
  assert.deepEqual(f.state.sessions.map(row=>row.id),['needle']);
  assert.equal(f.calls[1].params.query,'校验 100%_');
  assert.equal(f.calls[1].params.cursor,undefined);
  assert.equal(f.node('sessions-more').hidden,true);
  assert.equal(f.errors.length,0);
});

test('session, connection, capability and logout changes discard stale pages',async t=>{
  const f=fixture(t,()=>pending.promise);let pending;
  for(const change of [()=>selectSession(f.state,{id:'other'}),()=>f.state.connectionEpoch++,()=>f.state.capabilities.delete('session.list.page'),()=>{f.state.authenticated=false;}]) {
    f.state.authenticated=true;f.state.capabilities.add('session.list.page');f.state.sessions=[];f.view.render();
    pending=deferred();const request=f.view.load();change();f.view.render();pending.resolve(page(['stale'],'cursor'));await request;
    assert.deepEqual(f.state.sessions,[]);assert.equal(f.node('sessions-more').disabled,false);
  }
  assert.equal(f.errors.length,0);
});

test('older Core keeps local filtering during an in-flight legacy list and explains truncation',async t=>{
  const pending=deferred(),f=fixture(t,()=>pending.promise,false);
  const load=f.view.load();f.view.search('title');
  pending.resolve({sessions:[{id:'a',title:'Title a'}],truncated:true});await load;
  assert.deepEqual(f.calls,[{method:'session.list',params:{lifecycle:'active'}}]);
  assert.equal(f.state.sessions.length,1);assert.equal(f.changes.at(-1),'title');
  assert.match(f.node('sessions-status').textContent,/仅限已加载项/);
  assert.equal(f.node('sessions-more').hidden,true);
});

test('invalid or repeating cursor responses preserve the loaded page and require explicit retry',async t=>{
  const responses=[page(['a'],'cursor'),page(['b'],'cursor'),{sessions:[],has_more:true,next_cursor:null}];
  const f=fixture(t,()=>responses.shift());await f.view.load();await f.view.load(true);
  assert.deepEqual(f.state.sessions.map(row=>row.id),['a']);assert.equal(f.errors.length,1);
  await f.view.load(true);assert.equal(f.errors.length,2);assert.equal(f.calls.length,3);
  assert.equal(f.node('sessions-more').disabled,false);
});

test('remembered session lookup accepts only an isolated UUID hash',()=>{
  const id='aaaaaaaa-1111-2222-3333-444444444444';
  assert.equal(sessionIdFromHash('#session='+id.toUpperCase()),id);
  assert.equal(sessionIdFromHash('#session='+id+'&token=secret'),null);
  assert.equal(sessionIdFromHash('#session=../../data'),null);
});
