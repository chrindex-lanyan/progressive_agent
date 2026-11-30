import test from 'node:test';
import assert from 'node:assert/strict';
import {webcrypto} from 'node:crypto';
import {createState,selectSession,pendingApprovalId} from '../../static/state.mjs';
import {createActions} from '../../static/actions.mjs';
import {createOperationFeedback} from '../../static/views/operation-feedback.mjs';
import {Node,doc,descendants} from './fake-dom.mjs';

function fixture(t){
  const oldDoc=globalThis.document,oldCrypto=Object.getOwnPropertyDescriptor(globalThis,'crypto');
  const nodes=new Map(),node=id=>{if(!nodes.has(id))nodes.set(id,Object.assign(new Node('div'),{value:''}));return nodes.get(id);};
  globalThis.document={...doc,getElementById:node};
  Object.defineProperty(globalThis,'crypto',{value:webcrypto,configurable:true});
  t.after(()=>{globalThis.document=oldDoc;if(oldCrypto)Object.defineProperty(globalThis,'crypto',oldCrypto);else delete globalThis.crypto;});
  const state=createState();state.authenticated=true;selectSession(state,{id:'here'});
  state.data={session:{id:'here'},metadata:{lifecycle:'active'},controls:{}};
  state.info={model_runtime:{configured:true,ready:true}};
  state.capabilities=new Set(['session.submit','approval.window','approval.decide']);
  const root=node('operation-feedback'),feedback=createOperationFeedback(state,doc,root),reads=[],errors=[];
  const view=createActions({state,rpc:{call(method,args){const req=Promise.withResolvers();reads.push({method,args,...req});return req.promise;}},
    feedback,render:()=>feedback.render(),refresh(){},loadSessions(){},onError:error=>errors.push(error)});
  return {state,node,root,feedback,view,reads,errors};
}

test('send paints immediately but duplicate text is not evidence of an accepted operation',async t=>{
  const f=fixture(t),draft=f.node('composer-input');draft.value='<img src=x>';
  const send=f.view.send(),request=f.reads[0];assert.equal(request.method,'session.submit');
  assert.match(f.root.textContent,/发送中.*<img src=x>/s);
  assert.ok(!descendants(f.root).some(node=>node.tagName==='IMG'));
  const message={type:'user.message',display_content:draft.value};
  f.state.messages.set('unrelated',{...message,input_operation_id:'old'});f.feedback.render();
  assert.match(f.root.textContent,/发送中/);
  request.resolve({session_id:'here',queued:true,input:{id:'input',session_id:'here',operation_id:request.args.operation_id}});await send;
  assert.match(f.root.textContent,/排队中/);assert.equal(draft.value,'');
  f.state.messages.set('authoritative',{...message,input_operation_id:request.args.operation_id});f.feedback.render();
  assert.equal(f.root.hidden,true);assert.equal(f.root.textContent,'');
});

test('uncertain transport is not success, but replaying the durable row resolves the same input',async t=>{
  const f=fixture(t),draft=f.node('composer-input');draft.value='keep this';
  const send=f.view.send(),request=f.reads[0];request.reject(Error('timed out'));await send;
  assert.match(f.root.textContent,/发送结果待核对/);assert.equal(draft.value,'keep this');
  f.state.messages.set('durable',{type:'user.message',input_operation_id:request.args.operation_id});
  f.view.reconcileLocalInput();f.feedback.render();assert.equal(f.root.hidden,true);assert.equal(draft.value,'');
  assert.equal(f.reads.length,1);
});

test('approval stays pending until a matching reply and closes before full reconciliation',async t=>{
  const f=fixture(t);f.state.data.pending_approval_id='decision';f.state.approvals=[{id:'decision',status:'pending'}];
  const decide=f.view.decide('decision',true,'fixture only'),request=f.reads[0];
  assert.match(f.root.textContent,/批准提交中/);assert.equal(pendingApprovalId(f.state),'decision');
  assert.equal(f.state.approvalChecks.values().next().value.get('decision').inFlight,true);
  await f.view.decide('decision',true,'fixture again');assert.equal(f.reads.length,1);
  request.resolve({approval:{id:'decision',status:'approved'},effective:false});await decide;
  assert.equal(pendingApprovalId(f.state),null,'a stale session.state projection cannot reopen the dock');
  assert.match(f.root.textContent,/已记录.*未确认/);assert.doesNotMatch(f.root.textContent,/已生效/);
});

test('late responses never paint in another session and do not leave an endless spinner on return',async t=>{
  const f=fixture(t);f.node('composer-input').value='first session';
  const send=f.view.send(),request=f.reads[0];
  selectSession(f.state,{id:'other'});f.feedback.render();assert.equal(f.root.hidden,true);
  request.reject(Error('lost connection'));await send;assert.equal(f.root.hidden,true);
  selectSession(f.state,{id:'here'});f.feedback.render();assert.match(f.root.textContent,/待核对/);
});
