import test from 'node:test';
import assert from 'node:assert/strict';
import {createHash} from 'node:crypto';
import {createState,selectSession} from '../../static/state.mjs';
import {createArtifactViews} from '../../static/artifacts.mjs';
import {createEvents} from '../../static/events.mjs';
import {messageNode,toolCard} from '../../static/renderers/messages.mjs';
import {doc,descendants} from './fake-dom.mjs';

const data=Buffer.from('<script>untrusted</script>\n'+ '中文成果\n'.repeat(13000));
function record(bytes=data,media='text/plain; charset=utf-8'){
  return {type:'tool.result',event_id:'event',seq:'8',message:{role:'tool',content:'truncated result'},
    artifact_display:{version:1,tool:'command.execute',items:[{artifact_index:0,asset:{bytes:bytes.length,sha256:createHash('sha256').update(bytes).digest('hex')},
      media_type:media,filename:'command-execute-123-1.'+(media==='text/plain; charset=utf-8'?'txt':'pdf'),source_path:'<unsafe>.pdf'}]}};
}
const find=(root,text)=>descendants(root).find(node=>node.tagName==='BUTTON'&&node.textContent===text);
function fixture({bytes=data,handler,media}={}){
  const state=createState();state.authenticated=true;selectSession(state,{id:'one'});
  state.capabilities=new Set(['session.asset','session.transcript.artifacts']);
  const calls=[],created=[],revoked=[];
  const part=params=>{const end=Math.min(bytes.length,params.offset+params.limit);return {data_base64:bytes.subarray(params.offset,end).toString('base64'),bytes:bytes.length,next_offset:end,eof:end===bytes.length};};
  const view=createArtifactViews(state,{rpc:{async call(method,params){calls.push({method,params});return handler?handler(params,part):part(params);}},
    urlApi:{createObjectURL(blob){created.push(blob);return 'blob:artifact-'+created.length;},revokeObjectURL(url){revoked.push(url);}}});
  const row=record(bytes,media),root=view.nodes(doc,row)[0],button=find(root,'准备下载')??find(root,'下载到本机打开');
  return {state,calls,created,revoked,view,row,root,button};
}
test('download is explicit, paged, hash verified and text preview cannot execute content',async()=>{
  const f=fixture();assert.equal(f.calls.length,0);assert.match(f.root.textContent,/<unsafe>/);
  await f.button.onclick();assert.ok(f.calls.length>1);assert.ok(f.calls.every(call=>call.method==='session.asset'&&call.params.session_id==='one'));
  assert.deepEqual(f.calls[0].params.reference,f.row.artifact_display.items[0].asset);
  assert.equal(f.created[0].type,'application/octet-stream');assert.deepEqual(Buffer.from(await f.created[0].arrayBuffer()),data);
  assert.equal(descendants(f.root).some(node=>node.tagName==='PRE'),false);
  find(f.root,'预览文本').onclick();assert.ok(descendants(f.root).some(node=>node.tagName==='PRE'&&node.textContent.startsWith('<script>')));
  assert.equal(descendants(f.root).some(node=>node.tagName==='SCRIPT'),false);assert.match(f.root.textContent,/32 KiB/);
  assert.equal(descendants(f.root).find(node=>node.tagName==='A').download,'command-execute-123-1.txt');
  find(f.root,'收起成果').onclick();assert.deepEqual(f.revoked,['blob:artifact-1']);assert.equal(f.button.disabled,false);
});
test('paired file.read snapshots preview Markdown and scripts without changing download bytes or filename',async()=>{
  for(const [path,source,tag] of [['notes.MD','- **hello**\n- <script>bad</script>','UL'],['scripts/setup.ps1','function Test { "# safe" } # comment','CODE']]){
    const bytes=Buffer.from(source),f=fixture({bytes});
    f.row.artifact_display.tool='file.read';
    const item=f.row.artifact_display.items[0];item.filename='file-read-123-1.txt';delete item.source_path;
    const root=toolCard(doc,{call:{function:{name:'file_read',arguments:JSON.stringify({path})}},result:f.row},{artifactNodes:f.view.nodes});
    await find(root,'准备下载').onclick();find(root,'预览文本').onclick();
    const nodes=descendants(root);
    assert.ok(nodes.some(node=>node.tagName===tag));assert.ok(!nodes.some(node=>node.tagName==='SCRIPT'));
    if(tag==='CODE')assert.ok(nodes.some(node=>node.className==='code-comment'&&node.textContent==='# comment'));
    assert.equal(nodes.find(node=>node.tagName==='A').download,'file-read-123-1.txt');
    assert.deepEqual(Buffer.from(await f.created[0].arrayBuffer()),bytes);
    assert.deepEqual(f.calls[0].params.reference,item.asset);
  }
});
test('empty text and binary documents download exact bytes without an embedded viewer',async()=>{
  for(const [bytes,media] of [[Buffer.alloc(0),'text/plain; charset=utf-8'],[Buffer.from('%PDF-1.7\nbinary'),'application/pdf']]){
    const f=fixture({bytes,media});await f.button.onclick();assert.equal(f.created.length,1);assert.deepEqual(Buffer.from(await f.created[0].arrayBuffer()),bytes);
    assert.equal(descendants(f.root).some(node=>['OBJECT','EMBED','IFRAME','IMG'].includes(node.tagName)),false);
    assert.equal(!!find(f.root,'预览文本'),media.startsWith('text/'));f.view.clear();assert.equal(f.revoked.length,1);
  }
});
test('published Office and PDF documents download with their Core-generated filenames',async()=>{
  for(const [extension,media_type,bytes] of [
    ['docx','application/vnd.openxmlformats-officedocument.wordprocessingml.document',Buffer.from('published Office bytes')],
    ['pdf','application/pdf',Buffer.from('%PDF-1.7\npublished PDF bytes')],
  ]){
    const f=fixture({bytes});
    const filename='document-write-123-1.'+extension,source_path='exports/result.'+extension;
    f.row.artifact_display.tool='document.write';
    Object.assign(f.row.artifact_display.items[0],{media_type,filename,source_path});
    const [root]=f.view.nodes(doc,f.row);
    assert.ok(root.textContent.includes('已生成的文档 · '+extension.toUpperCase()));
    assert.ok(root.textContent.includes(source_path));
    await find(root,'下载到本机打开').onclick();
    assert.deepEqual(Buffer.from(await f.created[0].arrayBuffer()),bytes);
    const link=descendants(root).find(node=>node.tagName==='A');
    assert.equal(link.download,filename);assert.equal(link.clicked,true);assert.equal(f.created[0].type,media_type);
  }
});
test('forged hash and inconsistent paging never create a download link',async()=>{
  for(const change of [p=>p.bytes++,p=>p.next_offset++,p=>p.eof='true',p=>p.eof=true,p=>p.data_base64='eA==',p=>{p.data_base64=Buffer.alloc(49153).toString('base64');p.next_offset=49153;}]){
    const f=fixture({handler:(params,part)=>{const p=part(params);change(p);return p;}});await f.button.onclick();
    assert.equal(f.created.length,0);assert.match(f.root.textContent,/读取失败/);assert.equal(f.button.disabled,false);
  }
  const f=fixture({bytes:Buffer.from('same-size'),handler:(params,part)=>({...part(params),data_base64:Buffer.from('tampered!').toString('base64')})});
  await f.button.onclick();assert.equal(f.created.length,0);assert.match(f.root.textContent,/SHA-256/);
});
test('cancel and stale session connection capability login or DOM discard late replies',async()=>{
  for(const change of [f=>find(f.root,'取消读取').onclick(),f=>selectSession(f.state,{id:'two'}),f=>f.state.connectionEpoch++,
    f=>f.state.capabilities.delete('session.transcript.artifacts'),f=>f.state.capabilities.delete('session.asset'),f=>f.state.authenticated=false,f=>f.root.isConnected=false]){
    let resolve;const f=fixture({handler:(params,part)=>new Promise(done=>{resolve=()=>done(part(params));})});
    const pending=f.button.onclick();change(f);f.view.sync();resolve();await pending;assert.equal(f.created.length,0);assert.equal(f.calls.length,1);
  }
});
test('one retained download at a time and old completion cannot erase its replacement',async()=>{
  let resolve;const f=fixture({bytes:Buffer.from('one'),handler:(params,part)=>new Promise(done=>{resolve=()=>done(part(params));})});
  const first=f.button.onclick(),old=resolve;find(f.root,'取消读取').onclick();const second=f.button.onclick(),fresh=resolve;
  fresh();await second;const link=descendants(f.root).find(node=>node.tagName==='A');old();await first;
  assert.equal(descendants(f.root).find(node=>node.tagName==='A'),link);assert.equal(f.created.length,1);
  const other=f.view.nodes(doc,f.row)[0];const pending=find(other,'准备下载').onclick();assert.deepEqual(f.revoked,['blob:artifact-1']);resolve();await pending;
  assert.equal(descendants(f.root).some(node=>node.tagName==='A'),false);f.view.clear();assert.equal(f.revoked.length,2);
});
test('only versioned Core tool metadata is rendered, never user assistant or nested JSON',()=>{
  const f=fixture();
  for(const change of [x=>x.type='user.message',x=>x.message.role='assistant',x=>x.artifact_display.version=2,
    x=>x.artifact_display.tool='team.member.tool',x=>x.artifact_display.items=Array(129).fill(x.artifact_display.items[0]),
    x=>x.artifact_display.items[0].asset.bytes=16*1024*1024+1,x=>x.artifact_display.items[0].asset.sha256='bad',
    x=>x.artifact_display.items[0].filename='../bad.txt',x=>x.artifact_display.items[0].filename='run.exe']){
    const row=structuredClone(f.row);change(row);assert.deepEqual(f.view.nodes(doc,row),[]);
  }
  const nested={...f.row};delete nested.artifact_display;nested.message={role:'tool',content:JSON.stringify(f.row)};
  assert.deepEqual(f.view.nodes(doc,nested),[]);
  for(const role of ['user','assistant']){
    const node=messageNode(doc,{...f.row,message:{role,content:JSON.stringify(f.row)}},{artifactNodes:()=>assert.fail('must not mint cards')});
    assert.equal(descendants(node).some(n=>n.className==='tool-artifact'),false);
  }
  const node=messageNode(doc,f.row,{artifactNodes:f.view.nodes});assert.equal(descendants(node).filter(n=>n.className==='tool-artifact').length,1);
});
test('capability downgrade releases bytes and leaves only inert metadata',async()=>{
  const f=fixture({bytes:Buffer.from('text')});await f.button.onclick();f.state.capabilities.delete('session.transcript.artifacts');f.view.sync();
  assert.deepEqual(f.revoked,['blob:artifact-1']);assert.equal(descendants(f.view.nodes(doc,f.row)[0]).some(n=>n.tagName==='BUTTON'),false);
  await f.button.onclick();assert.equal(f.calls.length,1);
});

const PDF_PREVIEW='session.artifact.preview', PDF_CANCEL=PDF_PREVIEW+'.cancel';
const OFFICE_PREVIEW='session.artifact.office_preview';
const INPUT_PREVIEW='session.input.documents.preview';
const OFFICE_FORMATS={
  DOCX:'application/vnd.openxmlformats-officedocument.wordprocessingml.document',
  XLSX:'application/vnd.openxmlformats-officedocument.spreadsheetml.sheet',
  PPTX:'application/vnd.openxmlformats-officedocument.presentationml.presentation',
};
const PDF_SESSION='37c2c51d-17df-420f-a25a-1abfa332dbcb';
const PDF_EVENT='d9237c4a-adb2-41cb-b822-790eb103554c';
const PDF_DATA=Buffer.from('%PDF-1.7\nimmutable result');
const PNG=Buffer.from('iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+aWH0AAAAASUVORK5CYII=','base64');
const promiseGate=()=>{
  let resolve;
  const promise=new Promise(done=>{resolve=done;});
  return {promise,resolve};
};
function pdfResult(params){
  const {expected_sha256,...binding}=params;
  return {...binding,source_sha256:expected_sha256,pages:3,mime:'image/png',
    width:1,height:1,bytes:PNG.length,sha256:createHash('sha256').update(PNG).digest('hex'),
    data_base64:PNG.toString('base64')};
}
function previewFixture({handlePreview=pdfResult,handleInputPreview,handleCancel=()=>({cancelled:true}),office=false}={}){
  const state=createState();
  state.authenticated=true;
  selectSession(state,{id:PDF_SESSION});
  state.data={metadata:{lifecycle:'active'}};
  state.capabilities=new Set(['session.asset','session.transcript.artifacts',PDF_PREVIEW,PDF_CANCEL]);
  if(office)state.capabilities.add(OFFICE_PREVIEW);
  const calls=[],timeouts=[],created=[],revoked=[];
  const rpc={async call(method,params,timeout){
    calls.push({method,params});timeouts.push(timeout);
    if(method===PDF_PREVIEW||method===OFFICE_PREVIEW)return handlePreview(params);
    if(method===INPUT_PREVIEW&&handleInputPreview)return handleInputPreview(params);
    if(method===PDF_CANCEL)return handleCancel(params);
    if(method==='session.asset')return {
      data_base64:PDF_DATA.toString('base64'),bytes:PDF_DATA.length,next_offset:PDF_DATA.length,eof:true,
    };
    assert.fail('Unexpected RPC: '+method);
  }};
  const view=createArtifactViews(state,{rpc,urlApi:{
    createObjectURL(blob){created.push(blob);return 'blob:test-'+created.length;},
    revokeObjectURL(url){revoked.push(url);},
  }});
  const row=record(PDF_DATA,'application/pdf');
  row.event_id=PDF_EVENT;
  row.artifact_display.tool='document.write';
  row.artifact_display.items[0].filename='document-write-123-1.pdf';
  const root=view.nodes(doc,row)[0];
  const image=()=>descendants(root).find(node=>node.tagName==='IMG');
  return {state,view,row,root,image,calls,timeouts,created,revoked};
}
const drainMicrotasks=async()=>{for(let i=0;i<8;i++)await Promise.resolve();};

test('explicit PDF preview renders only PNG pages and preserves the immutable download',async()=>{
  const f=previewFixture();
  assert.equal(f.calls.length,0);
  assert.equal(f.image(),undefined);
  await find(f.root,'预览 PDF').onclick();
  const request=f.calls[0];
  assert.equal(request.method,PDF_PREVIEW);
  assert.match(request.params.preview_id,/^[0-9a-f-]{36}$/);
  assert.equal(request.params.session_id,PDF_SESSION);
  assert.equal(request.params.event_id,PDF_EVENT);
  assert.equal(request.params.artifact_index,0);
  assert.equal(request.params.expected_sha256,f.row.artifact_display.items[0].asset.sha256);
  assert.equal(request.params.page,1);
  assert.equal(f.image().alt,'PDF 第 1 页');
  assert.equal(f.created[0].type,'image/png');
  assert.deepEqual(Buffer.from(await f.created[0].arrayBuffer()),PNG);
  assert.equal(descendants(f.root).some(node=>['OBJECT','EMBED','IFRAME'].includes(node.tagName)),false);
  assert.equal(find(f.root,'上一页').disabled,true);
  await find(f.root,'下载到本机打开').onclick();
  assert.equal(f.image().alt,'PDF 第 1 页');
  assert.equal(f.created[1].type,'application/pdf');
  assert.deepEqual(Buffer.from(await f.created[1].arrayBuffer()),PDF_DATA);
  assert.equal(f.revoked.length,0);

  const next=find(f.root,'下一页').onclick();
  assert.equal(f.image(),undefined);
  assert.deepEqual(f.revoked,['blob:test-1']);
  await next;
  assert.equal(f.calls[2].method,PDF_PREVIEW);
  assert.equal(f.calls[2].params.page,2);
  assert.equal(f.image().alt,'PDF 第 2 页');
  const input=descendants(f.root).find(node=>node.tagName==='INPUT');
  const jump=find(f.root,'跳转');
  input.value='4';
  jump.onclick();
  assert.equal(f.calls.length,3);
  assert.match(f.root.textContent,/请输入 1 到 3 的页码/);
  input.value='3';
  await jump.onclick();
  assert.equal(f.image().alt,'PDF 第 3 页');
  assert.equal(find(f.root,'下一页').disabled,true);
  find(f.root,'关闭预览').onclick();
  assert.equal(f.image(),undefined);
  assert.equal(find(f.root,'预览 PDF').focused,true);
  assert.deepEqual(f.revoked,['blob:test-1','blob:test-3','blob:test-4']);
  assert.ok(descendants(f.root).some(node=>node.download==='document-write-123-1.pdf'));
  assert.equal(f.calls.filter(call=>call.method===PDF_CANCEL).length,0);
  f.view.clear();
  assert.equal(f.revoked.at(-1),'blob:test-2');
});

test('PDF preview requires trusted source metadata and both preview capabilities',()=>{
  const f=previewFixture();
  for(const change of [
    row=>{row.event_id='forged';},
    row=>{row.artifact_display.tool='command.execute';},
    row=>{row.artifact_display.items[0].asset.bytes=8*1024*1024+1;},
  ]){
    const row=structuredClone(f.row);
    change(row);
    assert.equal(find(f.view.nodes(doc,row)[0],'预览 PDF'),undefined);
  }
  for(const cap of [PDF_PREVIEW,PDF_CANCEL]){
    f.state.capabilities.delete(cap);
    const root=f.view.nodes(doc,f.row)[0];
    assert.equal(find(root,'预览 PDF'),undefined);
    assert.ok(find(root,'下载到本机打开'));
    f.state.capabilities.add(cap);
  }
  f.state.capabilities.delete('session.asset');
  assert.ok(find(f.view.nodes(doc,f.row)[0],'预览 PDF'));
  assert.equal(f.calls.length,0);
});

test('malformed PDF previews never create a blob URL or render an image',async()=>{
  for(const change of [
    result=>{result.extra=true;},
    result=>{delete result.sha256;},
    result=>{result.preview_id=PDF_EVENT;},
    result=>{result.session_id=PDF_EVENT;},
    result=>{result.event_id=PDF_SESSION;},
    result=>{result.artifact_index=1;},
    result=>{result.source_sha256='0'.repeat(64);},
    result=>{result.page=2;},
    result=>{result.pages=1001;},
    result=>{result.pages=0;},
    result=>{result.mime='application/pdf';},
    result=>{result.width=1601;},
    result=>{result.width=1500;result.height=1001;},
    result=>{result.width=2;},
    result=>{result.bytes=512*1024+1;},
    result=>{result.bytes++;},
    result=>{result.data_base64='!'+result.data_base64.slice(1);},
    result=>{result.data_base64=result.data_base64.slice(0,-1)+' ';},
    result=>{result.data_base64=Buffer.alloc(PNG.length).toString('base64');},
    result=>{result.sha256='0'.repeat(64);},
  ]){
    const f=previewFixture({handlePreview:params=>{const result=pdfResult(params);change(result);return result;}});
    await find(f.root,'预览 PDF').onclick();
    assert.equal(f.created.length,0);
    assert.equal(f.image(),undefined);
    assert.match(f.root.textContent,/无法显示 PDF 预览/);
  }
});

test('PDF busy is reported without automatically retrying',async()=>{
  const f=previewFixture({handlePreview:()=>{throw Object.assign(Error('busy'),{code:-32002,data:{code:'pdf_preview_busy'}});}});
  await find(f.root,'预览 PDF').onclick();
  await drainMicrotasks();
  assert.match(f.root.textContent,/正忙，请稍后手动重试/);
  assert.deepEqual(f.calls.map(call=>call.method),[PDF_PREVIEW]);
  assert.equal(find(f.root,'预览 PDF').disabled,false);
  assert.equal(f.created.length,0);
});

test('PDF navigation waits for cancellation and discards superseded page responses',async()=>{
  const stale=promiseGate(),cancel=promiseGate();
  const f=previewFixture({
    handlePreview:params=>params.page===2?stale.promise:pdfResult(params),
    handleCancel:()=>cancel.promise,
  });
  await find(f.root,'预览 PDF').onclick();
  const second=find(f.root,'下一页').onclick();
  assert.deepEqual(f.revoked,['blob:test-1']);
  await drainMicrotasks();
  assert.equal(f.calls.filter(call=>call.method===PDF_PREVIEW).length,2);
  const secondRequest=f.calls.at(-1);
  assert.equal(secondRequest.params.page,2);
  const third=find(f.root,'下一页').onclick();
  assert.deepEqual(f.calls.at(-1),{method:PDF_CANCEL,params:{preview_id:secondRequest.params.preview_id}});
  await drainMicrotasks();
  assert.equal(f.calls.filter(call=>call.method===PDF_PREVIEW).length,2);
  cancel.resolve({cancelled:true});
  await third;
  assert.equal(f.image().alt,'PDF 第 3 页');
  stale.resolve(pdfResult(secondRequest.params));
  await second;
  assert.equal(f.image().alt,'PDF 第 3 页');
  assert.equal(f.created.length,2);
});

test('closing or invalidating a PDF card independently cancels and drops late images',async()=>{
  for(const change of [
    f=>find(f.root,'关闭预览').onclick(),
    f=>selectSession(f.state,{id:PDF_EVENT}),
    f=>{f.state.authenticated=false;},
    f=>{f.state.connectionEpoch++;},
    f=>{f.root.isConnected=false;},
    f=>{f.state.data.metadata.lifecycle='archived';},
    f=>{f.state.data.metadata.lifecycle='deleted';},
    f=>{f.state.capabilities.add('workspace.get');f.state.workspaceLifecycle={execution_available:false};},
    f=>f.state.capabilities.delete(PDF_PREVIEW),
    f=>f.state.capabilities.delete(PDF_CANCEL),
  ]){
    const late=promiseGate();
    const f=previewFixture({handlePreview:()=>late.promise});
    const pending=find(f.root,'预览 PDF').onclick();
    await drainMicrotasks();
    const request=f.calls[0];
    assert.equal(request.method,PDF_PREVIEW);
    change(f);
    f.view.sync();
    assert.deepEqual(f.calls[1],{method:PDF_CANCEL,params:{preview_id:request.params.preview_id}});
    late.resolve(pdfResult(request.params));
    await pending;
    assert.equal(f.created.length,0);
    assert.equal(f.image(),undefined);
    assert.equal(f.calls.length,2);
  }
});

test('PDF navigation reports a failed cancel without sending a replacement automatically',async()=>{
  const late=promiseGate();
  const f=previewFixture({
    handlePreview:params=>params.page===2?late.promise:pdfResult(params),
    handleCancel:()=>{throw Object.assign(Error('timeout'),{code:-32000,data:{code:'pdf_preview_timeout'}});},
  });
  await find(f.root,'预览 PDF').onclick();
  const second=find(f.root,'下一页').onclick();
  await drainMicrotasks();
  const secondRequest=f.calls.at(-1);
  assert.equal(secondRequest.params.page,2);
  await find(f.root,'下一页').onclick();
  assert.match(f.root.textContent,/预览超时/);
  assert.equal(f.calls.filter(call=>call.method===PDF_PREVIEW).length,2);
  late.resolve(pdfResult(secondRequest.params));
  await second;
  assert.equal(f.created.length,1);
  assert.equal(f.image(),undefined);
});

test('seven completed PDF pages do not use cancellation slots',async()=>{
  const f=previewFixture({handlePreview:params=>({...pdfResult(params),pages:7})});
  await find(f.root,'预览 PDF').onclick();
  for(let page=2;page<=7;page++){
    await find(f.root,'下一页').onclick();
    assert.equal(f.image().alt,'PDF 第 '+page+' 页');
  }
  find(f.root,'关闭预览').onclick();
  assert.deepEqual(f.calls.map(call=>call.method),Array(7).fill(PDF_PREVIEW));
  assert.equal(f.revoked.length,7);
});

test('uncertain PDF preview transport failures still send independent cancellation',async()=>{
  for(const error of [Error('transport timeout'),Object.assign(Error('bridge timeout'),{code:-32098}),
    Object.assign(Error('Core timeout'),{code:-32000,data:{code:'pdf_preview_timeout'}})]){
    const f=previewFixture({handlePreview:()=>{throw error;}});
    await find(f.root,'预览 PDF').onclick();
    assert.deepEqual(f.calls.map(call=>call.method),[PDF_PREVIEW,PDF_CANCEL]);
    assert.equal(f.calls[1].params.preview_id,f.calls[0].params.preview_id);
    assert.equal(f.created.length,0);
  }
});

test('remote lifecycle notifications immediately retire displayed and pending PDF previews',async()=>{
  for(const pending of [false,true]){
    const previewReply=promiseGate(),staleState=promiseGate(),stateReadStarted=promiseGate();
    const f=previewFixture({handlePreview:params=>pending?previewReply.promise:pdfResult(params)});
    const sockets=[];
    class Socket {
      constructor(){sockets.push(this);}
      close(){}
    }
    const activeState={session:{id:PDF_SESSION},metadata:{lifecycle:'active'},controls:{}};
    let reads=0;
    const controller=createEvents({
      state:f.state,WebSocketClass:Socket,location:{protocol:'http:',host:'localhost'},
      clock:{setTimeout:()=>1,clearTimeout(){},setInterval:()=>1,clearInterval(){}},
      onChange:()=>f.view.sync(),onError:error=>assert.fail(error),onConnection(){},
      rpc:{async call(method,params){
        if(method==='session.events')return {events:[],next_seq:params.after_seq};
        if(method==='session.transcript')return {messages:[],next_seq:params.after_seq};
        if(method==='session.state'){
          if(++reads===1){stateReadStarted.resolve();return staleState.promise;}
          return activeState;
        }
        assert.fail('Unexpected reconciliation RPC '+method);
      }},
    });
    controller.start();
    const ws=sockets[0];
    ws.onopen();
    const root=f.view.nodes(doc,f.row)[0];
    const open=find(root,'预览 PDF');
    const preview=open.onclick();
    await drainMicrotasks();
    if(!pending)await preview;
    const previewId=f.calls[0].params.preview_id;
    const reconcile=controller.reconcile();
    await stateReadStarted.promise;
    function notify(id,lifecycle){
      ws.onmessage({data:JSON.stringify({method:'session.state',params:{session:{id},metadata:{lifecycle}}})});
    }

    notify(PDF_EVENT,'archived');
    assert.equal(f.calls.length,1);
    assert.equal(descendants(root).some(node=>node.tagName==='IMG'),!pending);
    notify(PDF_SESSION,pending?'deleted':'archived');
    assert.equal(f.state.data.metadata.lifecycle,'active');
    assert.equal(descendants(root).some(node=>node.tagName==='IMG'),false);
    assert.equal(find(f.view.nodes(doc,f.row)[0],'预览 PDF'),undefined);
    if(pending){
      assert.deepEqual(f.calls[1],{method:PDF_CANCEL,params:{preview_id:previewId}});
      previewReply.resolve(pdfResult(f.calls[0].params));
      await preview;
      assert.equal(f.created.length,0);
    }else{
      assert.deepEqual(f.revoked,['blob:test-1']);
      assert.equal(f.calls.length,1);
    }

    notify(PDF_SESSION,'active');
    assert.equal(find(f.view.nodes(doc,f.row)[0],'预览 PDF'),undefined);
    staleState.resolve(activeState);
    await reconcile;
    assert.equal(find(f.view.nodes(doc,f.row)[0],'预览 PDF'),undefined);
    await controller.reconcile();
    assert.ok(find(f.view.nodes(doc,f.row)[0],'预览 PDF'));
    assert.equal(f.calls.filter(call=>call.method===PDF_PREVIEW).length,1);
    controller.stop();
  }
});

function officeRow(f,format){
  const row=structuredClone(f.row);
  const item=row.artifact_display.items[0];
  item.media_type=OFFICE_FORMATS[format];item.filename='original.'+format.toLowerCase();
  item.asset.sha256='4'.repeat(64);
  return row;
}

test('each Office format uses its original OOXML binding and shares strict PNG handling',async()=>{
  const f=previewFixture({office:true});
  for(const format of Object.keys(OFFICE_FORMATS)){
    const row=officeRow(f,format);
    const card=f.view.nodes(doc,row)[0];
    assert.ok(find(card,'下载到本机打开'));
    await find(card,'预览 '+format).onclick();
    assert.equal(f.calls.at(-1).method,OFFICE_PREVIEW);
    assert.equal(f.timeouts.at(-1),45000);
    assert.equal(f.calls.at(-1).params.expected_sha256,row.artifact_display.items[0].asset.sha256);
    assert.equal(descendants(card).find(node=>node.tagName==='IMG').alt,format+' 第 1 页');
    assert.deepEqual(Buffer.from(await f.created.at(-1).arrayBuffer()),PNG);
    assert.equal(f.created.at(-1).type,'image/png');
  }
  assert.equal(f.revoked.length,2);
  await find(f.root,'预览 PDF').onclick();
  assert.equal(f.calls.at(-1).method,PDF_PREVIEW);
  assert.equal(f.timeouts.at(-1),15000);
  assert.equal(f.calls.some(call=>call.method===PDF_CANCEL),false);
});

test('Office capability enables only trusted Office cards and leaves download on downgrade',async()=>{
  const f=previewFixture();
  const row=officeRow(f,'DOCX');
  assert.equal(find(f.view.nodes(doc,row)[0],'预览 DOCX'),undefined);
  f.state.capabilities.add(OFFICE_PREVIEW);
  f.state.capabilities.delete(PDF_CANCEL);
  assert.equal(find(f.view.nodes(doc,row)[0],'预览 DOCX'),undefined);
  f.state.capabilities.add(PDF_CANCEL);
  const oversized=structuredClone(row);
  oversized.artifact_display.items[0].asset.bytes=8*1024*1024+1;
  assert.equal(find(f.view.nodes(doc,oversized)[0],'预览 DOCX'),undefined);
  const forged=structuredClone(row);
  forged.artifact_display.tool='command.execute';
  assert.equal(find(f.view.nodes(doc,forged)[0],'预览 DOCX'),undefined);
  const card=f.view.nodes(doc,row)[0];
  await find(card,'预览 DOCX').onclick();
  assert.ok(descendants(card).find(node=>node.tagName==='IMG'));
  f.state.capabilities.delete(OFFICE_PREVIEW);
  f.view.sync();
  assert.equal(descendants(card).some(node=>node.tagName==='IMG'),false);
  assert.deepEqual(f.revoked,['blob:test-1']);
  const download=f.view.nodes(doc,row)[0];
  assert.ok(find(download,'下载到本机打开'));assert.match(download.textContent,/setup_documents\.py office/);
  assert.ok(find(f.root,'预览 PDF'));
});

test('switching Office to PDF waits on the shared cancellation and ignores late Office bytes',async()=>{
  const late=promiseGate(),cancel=promiseGate();
  const f=previewFixture({office:true,
    handlePreview:params=>params.expected_sha256==='4'.repeat(64)?late.promise:pdfResult(params),
    handleCancel:()=>cancel.promise,
  });
  const card=f.view.nodes(doc,officeRow(f,'PPTX'))[0];
  const old=find(card,'预览 PPTX').onclick();
  await drainMicrotasks();
  const request=f.calls[0].params;
  const next=find(f.root,'预览 PDF').onclick();
  await drainMicrotasks();
  assert.deepEqual(f.calls.map(call=>call.method),[OFFICE_PREVIEW,PDF_CANCEL]);
  assert.equal(f.calls[1].params.preview_id,request.preview_id);
  assert.equal(f.timeouts[1],45000);
  cancel.resolve({cancelled:true});
  await next;
  assert.equal(f.image().alt,'PDF 第 1 页');
  late.resolve(pdfResult(request));
  await old;
  assert.equal(descendants(card).some(node=>node.tagName==='IMG'),false);
  assert.equal(f.created.length,1);
});

test('Office converter failure and bad source binding do not create URLs or retry',async()=>{
  for(const error of [null,'office_preview_converter_unavailable']){
    const f=previewFixture({office:true,handlePreview:params=>{
      if(error)throw Object.assign(Error(error),{data:{code:error}});
      return {...pdfResult(params),source_sha256:'2'.repeat(64)};
    }});
    const card=f.view.nodes(doc,officeRow(f,'XLSX'))[0];
    await find(card,'预览 XLSX').onclick();
    assert.equal(f.created.length,0);
    assert.deepEqual(f.calls.map(call=>call.method),[OFFICE_PREVIEW]);
    assert.match(card.textContent,/无法(显示|预览).*XLSX/);
    assert.ok(find(card,'下载到本机打开'));
  }
});

const DOCUMENT_ID='d0cb2089-2b31-40e1-90ea-afb56c7c6506';
const UPLOAD_ID='e013d748-0a7e-4df9-9bee-2b324072c202';

function attached(f,format='pdf'){
  return {document_id:DOCUMENT_ID,upload_id:UPLOAD_ID,format,
    media_type:format==='pdf'?'application/pdf':OFFICE_FORMATS[format.toUpperCase()],
    asset:f.row.artifact_display.items[0].asset};
}
function inputPreviewFixture(overrides={}){
  const f=previewFixture({handleInputPreview:pdfResult,...overrides});
  f.state.capabilities.add(INPUT_PREVIEW);
  f.state.info={input_document_preview:{version:1,formats:['pdf']}};
  f.state.data.configuration={capabilities:{vision:false},configured:false,ready:false};
  return f;
}

test('accepted but unconsumed input attachment previews and downloads without a model or tool event',async()=>{
  const f=inputPreviewFixture();
  f.state.capabilities.delete(PDF_PREVIEW);
  f.state.capabilities.delete('session.transcript.artifacts');
  const input=attached(f);
  const card=f.view.documentNodes(doc,[input])[0];
  assert.equal(f.calls.length,0);
  assert.equal(card.dataset.artifactIndex,undefined);
  await find(card,'预览 PDF').onclick();
  const request=f.calls[0];
  assert.equal(request.method,INPUT_PREVIEW);
  assert.equal(f.timeouts[0],45000);
  assert.deepEqual(request.params,{
    preview_id:request.params.preview_id,session_id:PDF_SESSION,document_id:DOCUMENT_ID,
    expected_sha256:input.asset.sha256,page:1,
  });
  assert.equal(descendants(card).find(node=>node.tagName==='IMG').alt,'PDF 第 1 页');
  assert.equal(f.created[0].type,'image/png');
  assert.deepEqual(Buffer.from(await f.created[0].arrayBuffer()),PNG);
  await find(card,'下载到本机打开').onclick();
  assert.equal(f.calls[1].method,'session.asset');
  assert.deepEqual(f.calls[1].params.reference,input.asset);
  assert.equal(f.created[1].type,'application/pdf');
  assert.deepEqual(Buffer.from(await f.created[1].arrayBuffer()),PDF_DATA);
  assert.equal(descendants(card).find(node=>node.tagName==='IMG').alt,'PDF 第 1 页');
  await find(card,'下一页').onclick();
  assert.equal(f.calls[2].params.page,2);
  assert.deepEqual(f.revoked,['blob:test-1']);
  assert.equal(f.calls.some(call=>call.method===PDF_CANCEL),false);
});

test('input preview capabilities are closed, format-specific and preserve archived download',()=>{
  const f=inputPreviewFixture();
  const pdf=attached(f),docx=attached(f,'docx');
  const card=input=>f.view.documentNodes(doc,[input])[0];
  assert.ok(find(card(pdf),'预览 PDF'));
  assert.equal(find(card(docx),'预览 DOCX'),undefined);
  const metadata=f.state.data.metadata;
  f.state.data.metadata=null;
  assert.match(card(docx).textContent,/setup_documents\.py office/);
  assert.doesNotMatch(card(pdf).textContent,/setup_documents\.py pdf/);
  f.state.data.metadata=metadata;
  for(const contract of [
    null, {version:2,formats:['pdf']}, {version:1,formats:['pdf'],extra:true},
    {version:1,formats:['pdf','docx']}, {version:1,formats:['pdf','pdf','xlsx','pptx']},
    {version:1,formats:['docx','xlsx','pptx','pdf']}, {version:1,formats:'pdf'},
  ]){
    f.state.info.input_document_preview=contract;
    assert.equal(find(card(pdf),'预览 PDF'),undefined);
    assert.ok(find(card(pdf),'下载到本机打开'));assert.match(card(pdf).textContent,/setup_documents\.py pdf/);
  }
  f.state.info.input_document_preview={version:1,formats:['pdf','docx','xlsx','pptx']};
  assert.ok(find(card(docx),'预览 DOCX'));
  f.state.capabilities.delete(PDF_CANCEL);
  assert.equal(find(card(docx),'预览 DOCX'),undefined);
  f.state.capabilities.add(PDF_CANCEL);
  f.state.data.metadata.lifecycle='archived';
  assert.equal(find(card(docx),'预览 DOCX'),undefined);
  assert.ok(find(card(docx),'下载到本机打开'));
  assert.equal(f.calls.length,0);
});

test('input preview rejects a hybrid or mismatched response without creating a Blob',async()=>{
  for(const tamper of [
    result=>{result.event_id=PDF_EVENT;},
    result=>{result.artifact_index=0;},
    result=>{delete result.document_id;result.event_id=PDF_EVENT;},
    result=>{result.document_id=UPLOAD_ID;},
    result=>{result.source_sha256='0'.repeat(64);},
    result=>{result.page=2;},
    result=>{result.width=2;},
    result=>{result.data_base64='!'+result.data_base64.slice(1);},
  ]){
    const f=inputPreviewFixture({handleInputPreview:params=>{
      const result=pdfResult(params);tamper(result);return result;
    }});
    const card=f.view.documentNodes(doc,[attached(f)])[0];
    await find(card,'预览 PDF').onclick();
    assert.equal(f.created.length,0);
    assert.equal(descendants(card).some(node=>node.tagName==='IMG'),false);
    assert.deepEqual(f.calls.map(call=>call.method),[INPUT_PREVIEW]);
  }
});

test('artifact replaces pending input preview only after shared cancellation and ignores late input PNG',async()=>{
  const late=promiseGate(),cancel=promiseGate();
  const f=inputPreviewFixture({handleInputPreview:()=>late.promise,handleCancel:()=>cancel.promise});
  const input=f.view.documentNodes(doc,[attached(f)])[0];
  const before=find(input,'预览 PDF').onclick();
  await drainMicrotasks();
  const request=f.calls[0].params;
  const after=find(f.root,'预览 PDF').onclick();
  await drainMicrotasks();
  assert.deepEqual(f.calls.map(call=>call.method),[INPUT_PREVIEW,PDF_CANCEL]);
  assert.deepEqual(f.calls[1].params,{preview_id:request.preview_id});
  assert.equal(f.timeouts[1],45000);
  cancel.resolve({cancelled:true});
  await after;
  assert.equal(f.calls.at(-1).method,PDF_PREVIEW);
  assert.equal(f.timeouts.at(-1),15000);
  late.resolve(pdfResult(request));
  await before;
  assert.equal(f.created.length,1);
  assert.ok(f.image());
  assert.equal(descendants(input).some(node=>node.tagName==='IMG'),false);
});

test('losing active input capability cancels an outstanding request and leaves original download',async()=>{
  const late=promiseGate(),f=inputPreviewFixture({handleInputPreview:()=>late.promise});
  const item=attached(f),card=f.view.documentNodes(doc,[item])[0];
  const pending=find(card,'预览 PDF').onclick();
  await drainMicrotasks();
  const request=f.calls[0].params;
  f.state.data.metadata.lifecycle='archived';
  f.view.sync();
  assert.deepEqual(f.calls[1],{method:PDF_CANCEL,params:{preview_id:request.preview_id}});
  assert.equal(f.timeouts[1],45000);
  late.resolve(pdfResult(request));
  await pending;
  assert.equal(f.created.length,0);
  assert.ok(find(f.view.documentNodes(doc,[item])[0],'下载到本机打开'));
});

test('queued attachment pager Enter and jump never submit the parent composer draft',async()=>{
  const f=inputPreviewFixture();
  const outer=doc.createElement('form');
  const draft=doc.createElement('textarea');
  draft.value='unsubmitted parent composer draft';
  const card=f.view.documentNodes(doc,[attached(f)])[0];
  outer.append(draft,card);
  let submissions=0,keyBubbles=0;
  outer.onsubmit=()=>submissions++;
  outer.onkeydown=()=>keyBubbles++;
  await find(card,'预览 PDF').onclick();
  const navigation=descendants(card).find(node=>node.className.includes('artifact-preview-navigation'));
  assert.equal(navigation.tagName,'DIV');
  assert.equal(descendants(outer).filter(node=>node.tagName==='FORM').length,1);
  const input=descendants(navigation).find(node=>node.tagName==='INPUT');
  const jump=find(navigation,'跳转');
  assert.equal(jump.type,'button');
  assert.ok(Object.hasOwn(jump.dataset,'previewJump'));
  const enter=async flags=>{
    let prevented=false,stopped=false;
    await input.onkeydown({key:'Enter',...flags,preventDefault(){prevented=true;},stopPropagation(){stopped=true;}});
    if(!stopped)outer.onkeydown();
    if(!prevented)outer.onsubmit();
    assert.equal(prevented,true);
    assert.equal(stopped,true);
  };
  input.value='2';
  await enter({isComposing:true});
  await enter({repeat:true});
  assert.deepEqual(f.calls.map(call=>call.params.page),[1]);
  await enter({});
  input.value='3';
  await jump.onclick();
  if(jump.type!=='button')outer.onsubmit();
  assert.deepEqual(f.calls.map(call=>[call.method,call.params.page]),[
    [INPUT_PREVIEW,1],[INPUT_PREVIEW,2],[INPUT_PREVIEW,3],
  ]);
  assert.equal(submissions,0);
  assert.equal(keyBubbles,0);
  assert.equal(draft.value,'unsubmitted parent composer draft');
});
