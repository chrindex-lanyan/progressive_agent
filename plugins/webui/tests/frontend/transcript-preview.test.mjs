import test from 'node:test';
import assert from 'node:assert/strict';
import {createState,selectSession} from '../../static/state.mjs';
import {createRpc} from '../../static/rpc.mjs';
import {createTranscriptPreview,TRANSCRIPT_PREVIEW,TRANSCRIPT_PREVIEW_RETAINED_WINDOWS} from '../../static/views/transcript-preview.mjs';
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

test('truncated user messages have one short preview and read the body only when opened',async()=>{
  const f=fixture(),card=messageNode(doc,{event_id:'u',display_content:'一\n二\n三\n四\n五',display_truncated:true,
    message:{role:'user',content:'private wrapper'}},f.options);
  const [body]=f.add(card);
  assert.equal(f.reads.length,0);assert.doesNotMatch(card.textContent,/五|private wrapper/);
  const read=fold(body,true);
  assert.deepEqual(f.reads[0].params,{session_id:'s',event_id:'u',section:'body'});
  await resolve(f,read,payload('完整正文'));
  assert.equal(box(body).textContent,'完整正文');
  await fold(body,false);assert.equal(box(body).textContent,'');
});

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
  await resolve(f,fold(body,true),payload('甲',0,30));
  pre.scrollTop=200;await pre.dispatch('wheel',{deltaY:50});assert.equal(f.reads.length,1);
  const glyphs=['甲','乙','丙','丁','戊','己','庚','辛','壬','癸'];
  const total=glyphs.length*3;
  for(const [page,text] of glyphs.slice(1).entries()){
    const at=(page+1)*3;
    pre.scrollTop=450;const pending=pre.dispatch('wheel',{deltaY:50});
    const count=f.reads.length;await pre.dispatch('wheel',{deltaY:50});assert.equal(f.reads.length,count);
    assert.equal(f.reads.at(-1).params.from_byte,at);
    await resolve(f,pending,payload(text,at,total));
    assert.ok(pre.children.length<=TRANSCRIPT_PREVIEW_RETAINED_WINDOWS);
  }
  assert.equal(pre.textContent,glyphs.slice(glyphs.length-TRANSCRIPT_PREVIEW_RETAINED_WINDOWS).join(''));
  assert.equal(buttons(body)[1].getAttribute('aria-disabled'),'true');
  pre.scrollTop=0;const back=pre.dispatch('wheel',{deltaY:-50});
  const oldestStart=(glyphs.length-TRANSCRIPT_PREVIEW_RETAINED_WINDOWS)*3;
  assert.equal(f.reads.at(-1).params.before_byte,oldestStart);
  await resolve(f,back,payload('乙',3,total));
  assert.equal(pre.textContent,'乙'+glyphs.slice(glyphs.length-TRANSCRIPT_PREVIEW_RETAINED_WINDOWS,-1).join(''));
});

test('discard a speculative result on reversal and retry a broken adjacent page explicitly',async()=>{
  const f=fixture(),[thinking]=f.add(messageNode(doc,assistant,f.options)),pre=box(thinking);
  pre.scrollHeight=500;pre.clientHeight=50;
  const retained=TRANSCRIPT_PREVIEW_RETAINED_WINDOWS,total=retained+5;
  const charAt=n=>String.fromCharCode(65+n);
  await resolve(f,fold(thinking,true),payload(charAt(total-1),total-1,total));
  for(let remaining=1;remaining<retained;remaining++){
    const cursor=total-remaining;
    const pending=buttons(thinking)[0].onclick();
    assert.equal(f.reads.at(-1).params.before_byte,cursor);
    await resolve(f,pending,payload(charAt(cursor-1),cursor-1,total));
  }
  assert.equal(pre.children.length,retained);
  const beforeSpeculation=pre.textContent;
  pre.scrollTop=0;const speculate=pre.dispatch('wheel',{deltaY:-50});pre.scrollTop=300;
  const cursor=total-retained;
  assert.equal(f.reads.at(-1).params.before_byte,cursor);
  await resolve(f,speculate,payload(charAt(cursor-1),cursor-1,total));
  assert.equal(pre.textContent,beforeSpeculation,'speculative result is discarded on reversal');
  pre.scrollTop=0;let pending=pre.dispatch('wheel',{deltaY:-50});
  await resolve(f,pending,payload('abc',0,total));
  assert.match(thinking.textContent,/可用上方按钮重试/);
  const count=f.reads.length;await pre.dispatch('wheel',{deltaY:-50});assert.equal(f.reads.length,count);
  pending=buttons(thinking)[0].onclick();assert.equal(f.reads.at(-1).params.before_byte,cursor);
  await resolve(f,pending,payload(charAt(cursor-1),cursor-1,total));
  assert.equal(pre.children.length,retained);
  assert.equal(pre.textContent,Array.from({length:retained},(_,i)=>charAt(cursor-1+i)).join(''));
});

test('one tool disclosure loads the result first, marks dual truncation, and keeps a call-only fallback',async()=>{
  const f=fixture(), call={arguments_truncated:true,function:{name:'file_read',arguments:'{}'}};
  const [card]=f.add(toolCard(doc,{source:{event_id:'call'},call,index:11,result:{event_id:'result',body_truncated:true,message:{content:'{}'}}},f.options));
  assert.equal(card.open,false,'new tool cards start collapsed');
  const content=card.children[1];
  const callBox=content.children.find(child=>child.dataset.toolPart==='call');
  const resultBox=content.children.find(child=>child.dataset.toolPart==='result');
  const first=fold(card,true);
  assert.deepEqual(f.reads[0].params,{session_id:'s',event_id:'result',section:'body'});
  assert.equal(f.reads.length,1);
  assert.equal(card.open,true);
  assert.equal(callBox.textContent,'{}','truncated call args keep their bounded preview');
  assert.match(content.textContent,/参数预览已截断，完整参数不可由此展开/);
  f.root.replaceChildren();f.preview.sync();assert.equal(f.reads[0].signal.aborted,true);
  f.reads[0].resolve(payload('late result'));await first;assert.equal(resultBox.textContent,'');
  const callOnly={arguments_truncated:true,function:{name:'file_read',arguments:'{}'}};
  const [argsCard]=f.add(toolCard(doc,{source:{event_id:'call-2'},call:callOnly,index:12},f.options));
  const second=fold(argsCard,true);
  assert.deepEqual(f.reads[1].params,{session_id:'s',event_id:'call-2',section:'tool_arguments',tool_call_index:12});
  f.root.replaceChildren();f.preview.sync();assert.equal(f.reads[1].signal.aborted,true);
  f.reads[1].resolve(payload('late args'));await second;assert.equal(argsCard.children[1].children[0].textContent,'');
  const [thinking]=f.add(messageNode(doc,assistant,f.options));
  const third=fold(thinking,true);selectSession(f.state,{id:'s'});f.preview.sync();
  f.reads[2].reject({status:401});await third;
  assert.deepEqual(f.authErrors,[]);assert.equal(box(thinking).textContent,'');
  await fold(thinking,true);assert.equal(f.reads.length,3);
});

test('a truncated call keeps a full-argument path through the one disclosure when the result is complete',async()=>{
  const f=fixture();
  const call={arguments_truncated:true,function:{name:'file_read',arguments:'{"path":"doc.txt"}'}};
  const [card]=f.add(toolCard(doc,{source:{event_id:'args-call'},call,index:7,result:{event_id:'args-result',message:{content:'{"ok":true}'}}},f.options));
  assert.equal(card.open,false,'new tool cards start collapsed');
  assert.equal(card.dataset.lazyPreview,'true');
  const content=card.children[1];
  const callBox=content.children.find(child=>child.dataset.toolPart==='call');
  const resultBox=content.children.find(child=>child.dataset.toolPart==='result');
  assert.equal(content.children.length,2,'no second disclosure or truncation note is needed');
  assert.equal(callBox.className,'transcript-expanded-text');
  assert.equal(callBox.hidden,true);
  assert.match(resultBox.textContent,/"ok": true/);
  const pending=fold(card,true);
  assert.deepEqual(f.reads[0].params,{session_id:'s',event_id:'args-call',section:'tool_arguments',tool_call_index:7});
  assert.equal(f.reads.length,1);
  await resolve(f,pending,payload('full arguments'));
  assert.equal(callBox.textContent,'full arguments');
  assert.match(resultBox.textContent,/"ok": true/);
});

test('a late truncated result reuses the open disclosure and call viewport',async()=>{
  const f=fixture();
  const call={id:'stable-call',function:{name:'file_read',arguments:'{"path":"doc.txt"}'}};
  const first=toolCard(doc,{source:{event_id:'late-call'},call,index:5},f.options);
  f.root.append(first);
  const details=descendants(first).find(node=>node.tagName==='DETAILS');
  const content=details.children[1];
  const callBox=content.children.find(child=>child.dataset.toolPart==='call');
  details.open=true;details.dispatch('toggle');
  assert.equal(f.reads.length,0);
  callBox.scrollTop=37;callBox.focus();
  const result={event_id:'late-result',body_truncated:true,message:{role:'tool',tool_call_id:'stable-call',content:'{}'}};
  const updated=toolCard(doc,{source:{event_id:'late-call'},call,index:5,result},f.options,first);
  assert.equal(updated,first);
  assert.equal(descendants(first).find(node=>node.tagName==='DETAILS'),details);
  assert.equal(details.open,true);
  assert.equal(details.children[1],content);
  assert.equal(content.children.find(child=>child.dataset.toolPart==='call'),callBox);
  assert.equal(callBox.scrollTop,37);
  assert.equal(callBox.focused,true);
  assert.equal(details.dataset.lazyPreview,'true');
  assert.equal(f.reads.length,1);
  assert.deepEqual(f.reads[0].params,{session_id:'s',event_id:'late-result',section:'body'});
  f.preview.release();
  assert.equal(f.reads[0].signal.aborted,true);
});

test('a late truncated result converts a call preview without clearing the call node',async()=>{
  const f=fixture();
  const call={id:'swap-call',arguments_truncated:true,function:{name:'file_read',arguments:'{"path":"doc.txt"}'}};
  const first=toolCard(doc,{source:{event_id:'swap-call'},call,index:9},f.options);
  f.root.append(first);
  const details=descendants(first).find(node=>node.tagName==='DETAILS');
  const content=details.children[1];
  const callBox=content.children.find(child=>child.dataset.toolPart==='call');
  details.open=true;
  const firstRead=details.dispatch('toggle');
  assert.deepEqual(f.reads[0].params,{session_id:'s',event_id:'swap-call',section:'tool_arguments',tool_call_index:9});
  await resolve(f,firstRead,payload('full args'));
  assert.equal(callBox.textContent,'full args');
  const result={event_id:'swap-result',body_truncated:true,message:{role:'tool',tool_call_id:'swap-call',content:'{}'}};
  const updated=toolCard(doc,{source:{event_id:'swap-call'},call,index:9,result},f.options,first);
  assert.equal(updated,first);
  assert.equal(descendants(first).find(node=>node.tagName==='DETAILS'),details);
  assert.equal(details.open,true);
  assert.equal(details.children[1],content);
  assert.equal(content.children.find(child=>child.dataset.toolPart==='call'),callBox);
  assert.match(callBox.textContent,/"path": "doc.txt"/,'bounded arguments replace the released preview on the same node');
  assert.equal(f.reads.length,2);
  assert.deepEqual(f.reads[1].params,{session_id:'s',event_id:'swap-result',section:'body'});
  f.preview.release();
  assert.equal(f.reads[1].signal.aborted,true);

  // Re-opening after swap must run only the result listener, not the detached call listener.
  const resultBox=content.children.find(child=>child.dataset.toolPart==='result');
  details.open=true;
  const reopen=details.dispatch('toggle');
  assert.equal(f.reads.length,3);
  assert.deepEqual(f.reads[2].params,{session_id:'s',event_id:'swap-result',section:'body'});
  await resolve(f,reopen,payload('full result body',0,100));
  assert.equal(resultBox.textContent,'full result body');
  assert.equal(resultBox.hidden,false);
  assert.match(callBox.textContent,/"path": "doc.txt"/,'reopening must not overwrite the bounded call preview');
  // Scrolling the recycled call node must not trigger pagination for the result viewport.
  callBox.scrollHeight=240;callBox.clientHeight=40;callBox.scrollTop=200;
  callBox.dispatch('wheel',{deltaY:40});
  assert.equal(f.reads.length,3,'detached call listeners must not paginate the active result');
});

test('reject oversized or inconsistent windows and route only current 401',async()=>{
  const f=fixture(),[thinking]=f.add(messageNode(doc,assistant,f.options));
  await resolve(f,fold(thinking,true),payload('字'.repeat(23000)));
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
