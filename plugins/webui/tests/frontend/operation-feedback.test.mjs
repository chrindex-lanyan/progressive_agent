import test from 'node:test';
import assert from 'node:assert/strict';
import {webcrypto} from 'node:crypto';
import {createState,selectSession,pendingApprovalId} from '../../static/state.mjs';
import {createActions} from '../../static/actions.mjs';
import {errorDiagnostic,humanizeError,RpcError} from '../../static/rpc.mjs';
import {createOperationFeedback} from '../../static/views/operation-feedback.mjs';
import {status} from '../../static/views/dom.mjs';
import {Node,doc,descendants} from './fake-dom.mjs';

function fixture(t){
  const oldDoc=globalThis.document,oldCrypto=Object.getOwnPropertyDescriptor(globalThis,'crypto');
  const nodes=new Map(),node=id=>{if(!nodes.has(id))nodes.set(id,Object.assign(new Node('div'),{value:''}));return nodes.get(id);};
  // Real chat-status writes replace a text node even when the new copy is identical.
  Object.defineProperty(node('chat-status'),'textContent',{
    get(){return this.childNodes.map(child=>child.textContent).join('');},
    set(value){this.replaceChildren(...(value?[doc.createTextNode(value)]:[]));},
  });
  globalThis.document={...doc,getElementById:node};
  Object.defineProperty(globalThis,'crypto',{value:webcrypto,configurable:true});
  t.after(()=>{globalThis.document=oldDoc;if(oldCrypto)Object.defineProperty(globalThis,'crypto',oldCrypto);else delete globalThis.crypto;});
  const state=createState();state.authenticated=true;selectSession(state,{id:'here'});
  state.data={session:{id:'here'},metadata:{lifecycle:'active'},controls:{}};
  state.info={model_runtime:{configured:true,ready:true}};
  state.capabilities=new Set(['session.submit','approval.window','approval.decide']);
  const root=node('operation-feedback'),feedback=createOperationFeedback(state,doc,root),reads=[],errors=[];
  const view=createActions({state,rpc:{call(method,args){const req=Promise.withResolvers();reads.push({method,args,...req});return req.promise;}},
    feedback,render:()=>feedback.render(),refresh(){},loadSessions(){},onError(error,target){
      errors.push(error);
      node(target).title=errorDiagnostic(error);
      status(target,humanizeError(error)+'；没有自动重试。','is-error');
    }});
  return {state,node,root,feedback,view,reads,errors};
}

test('a definitive refusal removes the stale card without losing the draft or actionable error',async t=>{
  const f=fixture(t),draft=f.node('composer-input');
  const image=f.feedback.start('input','image',{text:'draft',attachments:1});
  f.feedback.render();
  assert.match(f.root.textContent,/附件 1 项/);
  f.feedback.update(image,'failed');f.feedback.render();
  assert.equal(f.root.hidden,true);
  draft.value='draft';
  const send=f.view.send(),request=f.reads[0];
  request.reject(Object.assign(Error('selected model has not activated image input'),{code:-32602}));
  await send;
  assert.equal(f.root.hidden,true);
  assert.equal(draft.value,'draft');
  assert.match(f.node('chat-status').textContent,/激活视觉/);
  assert.match(humanizeError({data:{code:'image_upload_unavailable'}}),/移除/);
});

test('an attachment check keeps a single feedback card for the original receipt',t=>{
  const f=fixture(t);
  const handle=f.feedback.start('input','same',{text:'draft',attachments:1});
  f.feedback.start('input','same',{text:'draft',attachments:1});
  f.feedback.update(handle,'queued');f.feedback.render();
  assert.match(f.root.textContent,/排队中/);
  assert.equal(f.root.children.length,1);
});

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

const timeout=()=>new RpcError('fixture deadline',0,'timeout');

test('a send timeout stays visible until the durable row confirms the same input',async t=>{
  const f=fixture(t),draft=f.node('composer-input'),banner=f.node('chat-status');draft.value='keep this';
  const send=f.view.send(),request=f.reads[0];request.reject(timeout());await send;
  assert.match(f.root.textContent,/发送结果待核对/);assert.equal(draft.value,'keep this');
  f.state.messages.set('unrelated',{type:'user.message',input_operation_id:'other',display_content:draft.value});
  f.view.reconcileLocalInput();f.feedback.render();
  assert.match(banner.textContent,/请求超时/);assert.equal(draft.value,'keep this');
  f.state.messages.set('durable',{type:'user.message',input_operation_id:request.args.operation_id});
  f.view.reconcileLocalInput();f.feedback.render();assert.equal(f.root.hidden,true);assert.equal(draft.value,'');
  assert.equal(banner.textContent,'');assert.equal(banner.title,'');assert.equal(banner.className,'status ');
  assert.equal(f.reads.length,1);
});

test('a late send timeout does not leave a banner if its durable row arrived first',async t=>{
  const f=fixture(t);f.node('composer-input').value='receipt first';
  const send=f.view.send(),request=f.reads[0];
  f.state.messages.set('durable',{type:'user.message',input_operation_id:request.args.operation_id});
  f.view.reconcileLocalInput();f.feedback.render();
  request.reject(timeout());await send;
  assert.equal(f.node('chat-status').textContent,'');assert.equal(f.root.hidden,true);
});

test('a late send timeout for a confirmed input does not overwrite another error',async t=>{
  const f=fixture(t),banner=f.node('chat-status');f.node('composer-input').value='receipt first';
  f.state.capabilities.add('session.stop');
  const send=f.view.send(),request=f.reads[0];
  f.state.messages.set('durable',{type:'user.message',input_operation_id:request.args.operation_id});
  f.view.reconcileLocalInput();f.feedback.render();
  const stop=f.view.stop('immediate');assert.equal(f.reads[1].method,'session.stop');
  f.reads[1].reject(new RpcError('stop denied',403));await stop;
  const stopError=banner.textContent;assert.match(stopError,/请求被拒绝/);
  request.reject(timeout());await send;
  assert.equal(banner.textContent,stopError);assert.equal(banner.title,'HTTP 403 · stop denied');
});

test('reconciling a send preserves a newer timeout banner for a different action',async t=>{
  const f=fixture(t),banner=f.node('chat-status');f.node('composer-input').value='submit first';
  f.state.capabilities.add('session.stop');
  const send=f.view.send(),request=f.reads[0];request.reject(timeout());await send;
  const sendError=banner.textContent;assert.match(sendError,/请求超时/);
  const stop=f.view.stop('graceful');assert.equal(f.reads[1].method,'session.stop');
  f.reads[1].reject(timeout());await stop;
  assert.equal(banner.textContent,sendError,'both timeouts use identical copy');
  f.state.messages.set('durable',{type:'user.message',input_operation_id:request.args.operation_id});
  f.view.reconcileLocalInput();f.feedback.render();
  assert.equal(banner.textContent,sendError);assert.equal(banner.className,'status is-error');
  assert.equal(f.root.hidden,true);assert.equal(f.reads.length,2);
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

test('effective approval clears transient feedback card instead of occupying chat space',async t=>{
  const f=fixture(t);f.state.data.pending_approval_id='decision';f.state.approvals=[{id:'decision',status:'pending'}];
  const decide=f.view.decide('decision',true,'fixture ok'),request=f.reads[0];
  assert.match(f.root.textContent,/批准提交中/);
  request.resolve({approval:{id:'decision',status:'approved'},effective:true});await decide;
  assert.equal(f.root.hidden,true);
  assert.equal(f.root.textContent,'');
});

test('late responses never paint in another session and do not leave an endless spinner on return',async t=>{
  const f=fixture(t);f.node('composer-input').value='first session';
  const send=f.view.send(),request=f.reads[0];
  selectSession(f.state,{id:'other'});f.feedback.render();assert.equal(f.root.hidden,true);
  request.reject(Error('lost connection'));await send;assert.equal(f.root.hidden,true);
  selectSession(f.state,{id:'here'});f.feedback.render();assert.match(f.root.textContent,/待核对/);
});
