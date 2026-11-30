import test from 'node:test';
import assert from 'node:assert/strict';
import {createState,selectSession} from '../../static/state.mjs';
import {createRpc} from '../../static/rpc.mjs';
import {createTranscriptPreview,TRANSCRIPT_PREVIEW} from '../../static/views/transcript-preview.mjs';
import {messageNode,toolCard} from '../../static/renderers/messages.mjs';
import {Node,doc,descendants} from './fake-dom.mjs';

function fixture(){
  const root=new Node('div'), state=createState(), reads=[], authErrors=[];
  state.authenticated=true;state.capabilities.add(TRANSCRIPT_PREVIEW);state.workspaceId='w';selectSession(state,{id:'s'});
  const preview=createTranscriptPreview(state,root,{rpc:{call(method,params,timeout,signal){const read=Promise.withResolvers();reads.push({method,params,timeout,signal,...read});return read.promise;}},onUnauthorized:error=>authErrors.push(error)});
  const options={expandTranscript:preview.bind};
  const add=node=>{root.append(node);return descendants(node).filter(n=>n.dataset.lazyPreview==='true');};
  return {root,state,reads,authErrors,preview,options,add};
}
const fold=(node,open)=>{node.open=open;return node.dispatch('toggle');};
const payload=(content,start=0,total=start+new TextEncoder().encode(content).length)=>({content,start_byte:start,end_byte:start+new TextEncoder().encode(content).length,total_bytes:total});
const assistant={event_id:'e',message:{role:'assistant',content:'small bounded body',reasoning_content:'short tail'},body_truncated:true,thinking_truncated:true,truncated:true};
const box=node=>node.children[1];
const buttons=node=>node.children[2].children;

async function resolve(f, pending, value){f.reads.at(-1).resolve(value);await pending;}

test('long sections read only after disclosure and discard the text on close',async()=>{
  const f=fixture(),[thinking,body]=f.add(messageNode(doc,assistant,f.options));
  assert.equal(f.reads.length,0);assert.equal(box(thinking).textContent,'');assert.equal(box(body).textContent,'');
  box(thinking).scrollHeight=240;box(thinking).clientHeight=40;
  const first=fold(thinking,true);
  assert.deepEqual(f.reads[0].params,{session_id:'s',event_id:'e',section:'thinking'});
  await resolve(f,first,payload('<script>思考</script>',30));
  assert.equal(box(thinking).textContent,'<script>思考</script>');assert.equal(box(thinking).scrollTop,240);
  assert.equal(buttons(thinking)[0].getAttribute('aria-disabled'),'false');
  const second=fold(body,true);
  assert.equal(thinking.open,false);assert.equal(box(thinking).textContent,'');assert.equal(box(thinking).hidden,true);
  assert.deepEqual(f.reads[1].params,{session_id:'s',event_id:'e',section:'body'});
  await resolve(f,second,payload('long body'));
  assert.equal(box(body).textContent,'long body');
  await fold(body,false);assert.equal(box(body).textContent,'');assert.equal(box(body).hidden,true);
  const reopened=fold(body,true);assert.equal(f.reads.length,3);
  await resolve(f,reopened,payload('fresh'));assert.equal(box(body).textContent,'fresh');
});

test('scrolling loads adjacent UTF-8 windows, evicts the far end and can read it again',async()=>{
  const f=fixture(),[,body]=f.add(messageNode(doc,assistant,f.options)),pre=box(body);
  pre.scrollHeight=500;pre.clientHeight=50;
  await resolve(f,fold(body,true),payload('甲',0,15));
  pre.scrollTop=200;await pre.dispatch('wheel',{deltaY:50});assert.equal(f.reads.length,1);
  for(const [at,text] of [[3,'乙'],[6,'丙'],[9,'丁'],[12,'戊']]){
    pre.scrollTop=450;const pending=pre.dispatch('wheel',{deltaY:50});
    const count=f.reads.length;await pre.dispatch('wheel',{deltaY:50});assert.equal(f.reads.length,count);
    assert.equal(f.reads.at(-1).params.from_byte,at);
    await resolve(f,pending,payload(text,at,15));
    assert.ok(pre.children.length<=3);
  }
  assert.equal(pre.textContent,'丙丁戊');
  assert.equal(buttons(body)[1].getAttribute('aria-disabled'),'true');
  pre.scrollTop=0;const back=pre.dispatch('wheel',{deltaY:-50});
  assert.equal(f.reads.at(-1).params.before_byte,6);
  await resolve(f,back,payload('乙',3,15));assert.equal(pre.textContent,'乙丙丁');
});

test('discard a speculative result on reversal and retry a broken adjacent page explicitly',async()=>{
  const f=fixture(),[thinking]=f.add(messageNode(doc,assistant,f.options)),pre=box(thinking);
  pre.scrollHeight=500;pre.clientHeight=50;
  await resolve(f,fold(thinking,true),payload('e',4,5));
  for(const [at,text] of [[4,'d'],[3,'c']]){
    const pending=buttons(thinking)[0].onclick();assert.equal(f.reads.at(-1).params.before_byte,at);
    await resolve(f,pending,payload(text,at-1,5));
  }
  pre.scrollTop=0;const speculate=pre.dispatch('wheel',{deltaY:-50});pre.scrollTop=300;
  await resolve(f,speculate,payload('b',1,5));assert.equal(pre.textContent,'cde');
  pre.scrollTop=0;let pending=pre.dispatch('wheel',{deltaY:-50});
  await resolve(f,pending,payload('abc',0,9));assert.match(thinking.textContent,/可用上方按钮重试/);
  const count=f.reads.length;await pre.dispatch('wheel',{deltaY:-50});assert.equal(f.reads.length,count);
  pending=buttons(thinking)[0].onclick();await resolve(f,pending,payload('b',1,5));
  assert.equal(pre.textContent,'bcd');
});

test('tool args and results have separate anchors; cancel on scope or removal',async()=>{
  const f=fixture(), call={arguments_truncated:true,function:{name:'file_read',arguments:'{}'}};
  const [args,result]=f.add(toolCard(doc,{source:{event_id:'call'},call,index:11,result:{event_id:'result',body_truncated:true,message:{content:'{}'}}},f.options));
  const first=fold(args,true);assert.deepEqual(f.reads[0].params,{session_id:'s',event_id:'call',section:'tool_arguments',tool_call_index:11});
  const second=fold(result,true);assert.deepEqual(f.reads[1].params,{session_id:'s',event_id:'result',section:'body'});
  assert.equal(f.reads[0].signal.aborted,true);
  f.reads[0].resolve(payload('late args'));await first;assert.equal(box(args).textContent,'');
  f.root.replaceChildren();f.preview.sync();assert.equal(f.reads[1].signal.aborted,true);
  f.reads[1].resolve(payload('late result'));await second;assert.equal(box(result).textContent,'');
  const [thinking]=f.add(messageNode(doc,assistant,f.options));
  const third=fold(thinking,true);selectSession(f.state,{id:'s'});f.preview.sync();
  f.reads[2].reject({status:401});await third;
  assert.deepEqual(f.authErrors,[]);assert.equal(box(thinking).textContent,'');
  await fold(thinking,true);assert.equal(f.reads.length,3);
});

test('reject oversized or inconsistent windows and route only current 401',async()=>{
  const f=fixture(),[thinking]=f.add(messageNode(doc,assistant,f.options));
  await resolve(f,fold(thinking,true),payload('字'.repeat(11000)));
  assert.match(thinking.textContent,/无法读取/);assert.equal(box(thinking).textContent,'');
  await fold(thinking,false);
  const second=fold(thinking,true),error={status:401};f.reads[1].reject(error);await second;
  assert.deepEqual(f.authErrors,[error]);assert.equal(thinking.open,false);
});

test('RPC transport forwards cancellation into fetch without changing the workspace header',async()=>{
  const controller=new AbortController();let signal;
  const rpc=createRpc((_url,options)=>{signal=options.signal;assert.equal(options.headers['X-PA-Workspace'],'w');return new Promise((_,reject)=>signal.addEventListener('abort',()=>reject(signal.reason),{once:true}));},{workspace:()=> 'w'});
  const pending=rpc.call(TRANSCRIPT_PREVIEW,{event_id:'e'},undefined,controller.signal);
  controller.abort();await assert.rejects(pending);assert.equal(signal.aborted,true);
});
