import test from 'node:test';
import assert from 'node:assert/strict';
import {createBlackboardView} from '../../static/views/task-plan.mjs';
import {Node,doc,descendants} from './fake-dom.mjs';
const method='session.blackboard.list';
function fixture(){
  const panel=new Node('details'),list=new Node('ul'),status=new Node('p');
  const state={authenticated:true,workspaceId:'w',session:{id:'a'},epoch:1,connectionEpoch:1,capabilities:new Set([method])};
  const reads=[],errors=[];
  const view=createBlackboardView(state,{document:{...doc,getElementById:id=>({'blackboard-panel':panel,'blackboard-entries':list,'blackboard-status':status})[id]},rpc:{call:(...args)=>new Promise((resolve,reject)=>reads.push({args,resolve,reject}))},onUnauthorized:e=>errors.push(e)});
  return {view,panel,list,state,reads,errors};
}
const board=(session_id,text)=>({session_id,entries:[{key:'z',text,revision:3},{key:'a',text:'first',revision:1}]});
test('literal sorted board; changed hints coalesce without polling; reconnect clears and reads',async()=>{
  const {view,list,state,reads}=fixture();const ready=view.sync();view.sync();
  assert.deepEqual(reads[0].args.slice(0,3),[method,{session_id:'a'},undefined]);assert.ok(reads[0].args[3] instanceof AbortSignal);
  view.invalidate();view.invalidate();assert.equal(reads.length,1);
  const text='<img src=x>\nhttps://example.test/';reads[0].resolve(board('a',text));await ready;
  assert.equal(list.children[0].children[0].textContent,'a');assert.equal(list.children[1].children[1].textContent,text);
  assert.ok(descendants(list).every(n=>['UL','LI','STRONG','P'].includes(n.tagName)));
  assert.equal(reads.length,2);reads[1].resolve(board('a','updated'));await Promise.resolve();assert.match(list.textContent,/updated/);
  view.sync();assert.equal(reads.length,2);state.connectionEpoch++;const reconnect=view.sync();assert.equal(list.textContent,'');reads[2].resolve(board('a','restored'));await reconnect;assert.match(list.textContent,/restored/);
});
test('late completions cannot cross sessions, same-id workspaces or lost capability',async()=>{
  const {view,panel,list,state,reads}=fixture();const a=view.sync();state.session={id:'b'};const b=view.sync();state.workspaceId='other';const other=view.sync();
  assert.ok(reads.slice(0,2).every(r=>r.args[3].aborted));reads[0].resolve(board('a','old'));reads[1].resolve(board('b','old'));await Promise.all([a,b]);assert.equal(list.textContent,'');
  state.capabilities.clear();view.sync();reads[2].resolve(board('b','late'));await other;assert.equal(list.textContent,'');assert.equal(panel.hidden,true);
});
test('deletion clears the board before refresh and invalidates a pending read',async()=>{
  const {view,panel,list,state,reads}=fixture();const first=view.sync();reads[0].resolve(board('a','private'));await first;
  const changed=view.invalidate();
  state.sessionLifecycleRevocation={session_id:'a',epoch:state.epoch,lifecycle:'deleted'};
  view.sync();view.invalidate();
  assert.equal(panel.hidden,true);assert.equal(list.textContent,'');assert.ok(reads[1].args[3].aborted);
  reads[1].resolve(board('a','late'));await changed;assert.equal(list.textContent,'');assert.equal(reads.length,2);
});
for(const code of [401,403,404])test('access error '+code+' clears previous text',async()=>{
  const {view,list,reads,errors}=fixture();const first=view.sync();reads[0].resolve(board('a','private'));await first;
  const changed=view.invalidate();reads[1].reject({status:code});await changed;assert.equal(list.textContent,'');assert.equal(errors.length,code===401?1:0);
});
