import test from 'node:test';
import assert from 'node:assert/strict';
import {createHash} from 'node:crypto';
import {createState,selectSession} from '../../static/state.mjs';
import {createSessionDocuments} from '../../static/session-documents.mjs';
import {createEvents} from '../../static/events.mjs';
import {doc,descendants} from './fake-dom.mjs';

const id=n=>`00000000-0000-4000-a000-${String(n).padStart(12,'0')}`;
const [SOURCE,CONSUMER,DOCUMENT,GRANT,DOWNLOAD,INPUT,UPLOAD,OP]=Array.from({length:8},(_,i)=>id(i+1));
const CAP='session.document_grant',PAGE='session.input.documents.page';
const bytes=Buffer.from('PDF contents');
const reference={sha256:createHash('sha256').update(bytes).digest('hex'),bytes:bytes.length};
const grant={grant_id:GRANT,source_session_id:SOURCE,consumer_session_id:CONSUMER,document_id:DOCUMENT,
  format:'pdf',reference,created_at:'2026-11-24T00:00:00Z'};
function part(offset){
  const next_offset=offset===0?3:bytes.length;
  return {download_id:DOWNLOAD,bytes:bytes.length,next_offset,eof:next_offset===bytes.length,
    data_base64:bytes.subarray(offset,next_offset).toString('base64')};
}
function fixture(session,handler,{shown=[],page=false}={}){
  const state=createState(),host=doc.createElement('section'),calls=[],urls=[],released=[];
  state.authenticated=true;state.workspaceId=id(30);state.capabilities.add(CAP);
  if(page)state.capabilities.add(PAGE);
  selectSession(state,{id:session});state.data={metadata:{lifecycle:'active'}};
  const transcript={querySelectorAll:()=>shown};
  const render=()=>manager.render(doc,host,transcript);
  const manager=createSessionDocuments(state,{rpc:{async call(method,params){
    calls.push({method,params});return handler(method,params);
  },async host(method,params){
    calls.push({method,params});return handler(method,params);
  }},documentNodes:()=>[doc.createElement('article')],onChange:render,urlApi:{
    createObjectURL(blob){urls.push(blob);return `blob:${urls.length}`;},revokeObjectURL(url){released.push(url);},
  }});
  const button=label=>descendants(host).find(node=>node.tagName==='BUTTON'&&node.textContent===label);
  const click=label=>button(label).onclick();
  render();
  return {state,host,calls,urls,released,render,manager,button,click};
}
const listMethod=CAP+'.list',readMethod=CAP+'.read';

test('only consumed sources are grantable, even when their transcript cards are already displayed',async()=>{
  const document={document_id:DOCUMENT,upload_id:UPLOAD,format:'pdf',media_type:'application/pdf',asset:reference};
  const f=fixture(SOURCE,(method)=>{
    if(method===PAGE)return {items:[{input_id:INPUT,operation_id:OP,consumed_by:OP,document},
      {input_id:id(20),operation_id:OP,consumed_by:null,document:{...document,document_id:id(21)}}],next_cursor:null};
    return {grant};
  },{page:true,shown:[{dataset:{documentId:DOCUMENT},closest:()=>({dataset:{eventId:INPUT}})}]});
  await f.click('会话文档');
  assert.match(f.host.textContent,/待处理输入/);
  assert.match(f.host.textContent,/不会自动提供给模型，也不会被继承/);
  assert.equal(descendants(f.host).filter(n=>n.tagName==='BUTTON'&&n.textContent==='授予只读下载').length,1);
  await f.click('授予只读下载');
  await f.click('确认授权');
  assert.equal(f.calls.length,1);
  const input=descendants(f.host).find(node=>node.tagName==='INPUT');
  input.value=' '+CONSUMER.toUpperCase()+' ';input.oninput();
  await f.click('确认授权');
  assert.deepEqual(f.calls[1],{method:CAP+'.create',params:{source_session_id:SOURCE,consumer_session_id:CONSUMER,document_id:DOCUMENT}});
  assert.ok(f.button('撤销授权'));
  assert.equal(f.button('准备下载'),undefined);
});

test('recipient reads with the server download ID, verifies bytes, and revokes the prepared URL',async()=>{
  const f=fixture(CONSUMER,(method,params)=>{
    if(method===listMethod)return {grants:[grant]};
    if(method===readMethod)return part(params.offset);
    if(method===CAP+'.revoke')return {revoked:true};
    assert.fail('unexpected RPC '+method);
  });
  await f.click('会话文档');await f.click('查看文档授权');await f.click('准备下载');
  assert.deepEqual(f.calls.slice(1),[
    {method:readMethod,params:{session_id:CONSUMER,grant_id:GRANT,offset:0,limit:49152}},
    {method:readMethod,params:{session_id:CONSUMER,grant_id:GRANT,offset:3,limit:49152,download_id:DOWNLOAD}},
  ]);
  assert.deepEqual(Buffer.from(await f.urls[0].arrayBuffer()),bytes);
  assert.ok(f.button('保存到本地'));
  await f.click('撤销授权');
  assert.deepEqual(f.calls.at(-1),{method:CAP+'.revoke',params:{session_id:CONSUMER,grant_id:GRANT}});
  assert.deepEqual(f.released,['blob:1']);
  assert.equal(f.button('保存到本地'),undefined);
});

test('wrong download ID, cursor, encoding, EOF, total or SHA fail closed without retry',async()=>{
  for(const transform of [
    p=>({...p,download_id:id(50)}),p=>({...p,download_id:undefined}),p=>({...p,next_offset:3}),
    p=>({...p,data_base64:p.data_base64+'\n'}),p=>({...p,eof:false}),p=>({...p,bytes:p.bytes+1}),
    p=>({...p,data_base64:Buffer.alloc(bytes.length-3,5).toString('base64')}),
  ]){
    const f=fixture(CONSUMER,(method,{offset})=>method===listMethod?{grants:[grant]}:offset?transform(part(offset)):part(0));
    await f.click('会话文档');await f.click('查看文档授权');await f.click('准备下载');
    assert.match(f.host.textContent,/手动重试/);
    assert.equal(f.urls.length,0);
    assert.equal(f.calls.length,3);
  }
});

test('notifications invalidate in-flight reads; connection and workspace changes release prepared URLs',async()=>{
  for(const reason of ['notification','connection','workspace','session','counterparty archive']){
    let resolve,listed=true;
    const f=fixture(CONSUMER,(method,{offset})=>{
      if(method===listMethod)return {grants:listed?[grant]:[]};
      if(reason==='notification')return new Promise(done=>resolve=done);
      return part(offset);
    });
    await f.click('会话文档');await f.click('查看文档授权');
    const pending=f.click('准备下载');
    if(reason==='notification'){
      listed=false;f.manager.noteChanged({session_id:CONSUMER});resolve(part(0));await pending;
      assert.equal(f.urls.length,0);
      assert.deepEqual(f.calls.map(c=>c.method),[listMethod,readMethod,listMethod]);
    }else{
      await pending;
      if(reason==='connection')f.state.connectionEpoch++;
      if(reason==='workspace')f.state.workspaceId=id(31);
      if(reason==='session')selectSession(f.state,{id:SOURCE});
      if(reason==='counterparty archive'){
        listed=false;f.manager.noteChanged({session_id:SOURCE},{participant:true});
      }
      f.render();
      assert.deepEqual(f.released,['blob:1']);
    }
    assert.equal(f.button('保存到本地'),undefined);
  }
});

test('final save rechecks the grant if revocation notification was missed',async()=>{
  let listed=true;
  const f=fixture(CONSUMER,(method,{offset})=>method===listMethod?{grants:listed?[grant]:[]}:part(offset));
  await f.click('会话文档');await f.click('查看文档授权');await f.click('准备下载');
  listed=false;await f.click('保存到本地');
  assert.deepEqual(f.released,['blob:1']);
  assert.equal(f.button('保存到本地'),undefined);
});

test('WS routes only selected document-grant change notices and rejects stale sockets',()=>{
  const f=fixture(CONSUMER,()=>assert.fail('no data RPC expected'));
  const sockets=[],notices=[];
  const controller=createEvents({state:f.state,rpc:{},WebSocketClass:class{
    constructor(){sockets.push(this);}
    close(){}
  },location:{protocol:'http:',host:'example.test'},clock:{setInterval(){},clearInterval(){},clearTimeout(){}},
  onConnection(){},onDocumentGrantChanged:(...args)=>notices.push(args)});
  const emit=(socket,method,params)=>socket.onmessage({data:JSON.stringify({method,params})});
  const changed=CAP+'.changed';
  controller.start();
  emit(sockets[0],changed,{session_id:SOURCE});
  emit(sockets[0],changed,{session_id:CONSUMER,grants:[grant]});
  emit(sockets[0],changed,{session_id:CONSUMER});
  emit(sockets[0],'session.state',{session_id:SOURCE,metadata:{lifecycle:'archived'}});
  controller.reconnect();
  emit(sockets[0],changed,{session_id:CONSUMER});
  f.state.authenticated=false;
  emit(sockets[1],changed,{session_id:CONSUMER});
  assert.deepEqual(notices,[[{session_id:CONSUMER}],[{session_id:SOURCE},{participant:true}]]);
  controller.stop();
});


test('explicitly grant one tool product to the recipient main model from the source',async()=>{
  const asset={source:{kind:'tool_artifact',source_id:INPUT,ordinal:0},reference,media_type:'text/plain; charset=utf-8'};
  const selected={source:asset.source,expected_sha256:reference.sha256};
  const f=fixture(SOURCE,(method,params)=>{
    if(method==='session.asset_grant.sources')return {items:[asset],next_cursor:null};
    assert.equal(method,'grant.grant');
    assert.deepEqual(params,{target:'session_artifacts',scopes:['read'],source_session_id:SOURCE,consumer_session_id:CONSUMER,selected});
    return {grants:[{grant_id:GRANT,source_session_id:SOURCE,consumer_session_id:CONSUMER,selected}]};
  });
  f.state.capabilities.add('session.asset_grant');f.state.capabilities.add('grant.session_artifacts.selected');f.render();
  await f.click('会话文档');await f.click('查看可共享原图和工具成果');await f.click('选择接收会话与授权用途');
  const input=descendants(f.host).find(node=>node.tagName==='INPUT');input.value=CONSUMER;input.oninput();
  assert.equal(f.calls.length,1);
  await f.click('允许接收会话的主模型读取此项');
  assert.match(f.host.textContent,/已允许接收会话的主模型读取此项/);
});

test('cross-workspace model text is a single confirmed grant with source identity and no download',async()=>{
  const workspace=id(30),recipient=id(31),asset={source:{kind:'tool_artifact',source_id:INPUT,ordinal:0},
    reference,media_type:'text/plain; charset=utf-8'};
  let issued=null,rejectOnce=true;
  const f=fixture(SOURCE,(method,params)=>{
    if(method==='session.asset_grant.sources')return {items:[asset],next_cursor:null};
    if(method==='workbench.asset_grant.model_create'){
      assert.deepEqual(params,{source_workspace_id:workspace,source_session_id:SOURCE,consumer_workspace_id:recipient,
        consumer_session_id:CONSUMER,source:asset.source,expected_sha256:reference.sha256,confirmed:true,operation_id:params.operation_id});
      assert.match(params.operation_id,/^[a-f0-9-]{36}$/);
      if(rejectOnce){rejectOnce=false;throw Error('select a file.read text result');}
      issued={...asset,grant_id:params.operation_id,source_workspace_id:workspace,consumer_workspace_id:recipient,
        source_session_id:SOURCE,consumer_session_id:CONSUMER,lifetime:'model_read_once',created_at:grant.created_at};
      return {grant:issued};
    }
    if(method==='workbench.asset_grant.list'){
      assert.deepEqual(params,{workspace_id:recipient,session_id:CONSUMER,with_download_status:true,include_model:true});
      return {grants:[issued]};
    }
    if(method==='workbench.asset_grant.revoke'){
      assert.deepEqual(params,{workspace_id:recipient,session_id:CONSUMER,grant_id:issued.grant_id});
      return {revoked:true};
    }
    return {grants:[]};
  });
  f.state.workbench=true;f.state.capabilities.add('session.asset_grant');
  f.state.hostCapabilities.add('workbench.asset_grant');f.render();
  await f.click('会话文档');await f.click('查看可共享原图和工具成果');
  assert.equal(f.button('选择跨工作区授权用途'),undefined);
  f.state.hostCapabilities.add('workbench.asset_grant.model_text');
  const result=tool=>({type:'tool.result',artifact_display:{version:1,tool}});
  f.state.messages.set(INPUT,result('command.execute'));f.render();
  assert.equal(f.button('选择跨工作区授权用途'),undefined);
  assert.ok(f.button('授予另一工作区单次下载'));
  f.state.messages.set(INPUT,result('file.read'));f.render();assert.ok(f.button('选择跨工作区授权用途'));
  f.state.messages.delete(INPUT);f.render();await f.click('选择跨工作区授权用途');
  assert.match(f.host.textContent,/仅适用于源主会话直接用 file.read/);
  for(const [name,value] of [['接收工作区 UUID',recipient],['接收会话 UUID',CONSUMER]]){
    const input=descendants(f.host).find(node=>node.getAttribute('aria-label')===name);
    input.value=value;input.oninput();
  }
  assert.equal(issued,null);
  await f.click('允许另一工作区主模型读取此文本一次');
  assert.equal(issued,null);
  assert.match(f.host.textContent,/选择源主会话直接用 file.read 保存的文本/);
  await f.click('允许另一工作区主模型读取此文本一次');
  assert.ok(issued);
  f.state.workspaceId=recipient;selectSession(f.state,{id:CONSUMER});f.state.data={metadata:{lifecycle:'active'}};
  f.state.hostCapabilities.add('workbench.asset_grant.download_status');f.render();await f.click('会话文档');await f.click('查看共享授权');
  assert.match(f.host.textContent,/主模型单次文本读取/);
  assert.ok(f.host.textContent.includes(INPUT)&&f.host.textContent.includes(workspace));
  assert.equal(f.button('准备下载'),undefined);
  await f.click('撤销授权');assert.equal(f.button('撤销授权'),undefined);
});
