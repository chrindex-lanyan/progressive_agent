import test from 'node:test';
import assert from 'node:assert/strict';
import {createHash} from 'node:crypto';
import {createState,selectSession} from '../../static/state.mjs';
import {createDocumentUploads,documentUploadSupported} from '../../static/document-uploads.mjs';
import {createSessionDocuments} from '../../static/session-documents.mjs';
import {createArtifactViews} from '../../static/artifacts.mjs';
import {doc,descendants} from './fake-dom.mjs';

const SESSION='37c2c51d-17df-420f-a25a-1abfa332dbcb';
const INPUT='db2e6639-9f89-4fcf-8f57-6d7017a4aedd';
const OP='e9b43ac3-5ca5-4f0e-895b-60f980c5f669';
const UPLOAD='634302b5-a7b3-4e04-b76f-6747269d7598';
const DOCUMENT='9d2ffcc4-b266-4a75-8a4e-03d8d6079914';
const OTHER='56cb5d0b-54ab-4c71-8a5a-618cf6773cd4';
const PREFIX='session.document_upload.', PAGE='session.input.documents.page';
const MEDIA='application/pdf';
const bytes=Buffer.from('%PDF-1.4\noriginal');
const digest=value=>createHash('sha256').update(value).digest('hex');
const metadata={document_id:DOCUMENT,upload_id:UPLOAD,format:'pdf',media_type:MEDIA,
  asset:{sha256:digest(bytes),bytes:bytes.length}};
const limits={version:1,formats:['docx','xlsx','pptx','pdf'],max_documents:2,max_document_bytes:65536,
  max_total_bytes:16*1024*1024,chunk_bytes:49152,ttl_seconds:600};
function stateFixture(){
  const state=createState();
  state.authenticated=true;selectSession(state,{id:SESSION});
  state.data={metadata:{lifecycle:'active'},configuration:{capabilities:{vision:false}}};
  state.info={document_upload_limits:{...limits}};
  state.capabilities=new Set(['session.submit','session.asset',PAGE,'session.input.document_uploads',
    ...['begin','chunk','finish','status','list','cancel'].map(name=>PREFIX+name)]);
  return state;
}
function file(name,body){
  return {name,type:'application/octet-stream',size:body.length,reads:0,
    async arrayBuffer(){this.reads++;return Uint8Array.from(body).buffer;}};
}
function draftFixture(transform=value=>value){
  const state=stateFixture(),calls=[],errors=[];
  let upload=null;
  const rpc={async call(method,params){
    calls.push({method,params});
    if(method===PREFIX+'list')return {uploads:upload?[upload.status]:[]};
    if(method===PREFIX+'cancel'){upload=null;return {cancelled:true,state:'cancelled'};}
    if(method===PREFIX+'begin'){
      const {bytes,sha256,upload_id,session_id,format}=params;
      upload={data:Buffer.alloc(0),status:{session_id,upload_id,format,state:'receiving',received:0,bytes,sha256,expires_in_ms:600000}};
    }
    if(method===PREFIX+'chunk'){
      assert.equal(params.offset,upload.data.length);
      upload.data=Buffer.concat([upload.data,Buffer.from(params.data_base64,'base64')]);
      upload.status.received=upload.data.length;
    }
    if(method===PREFIX+'finish'){
      assert.equal(digest(upload.data),upload.status.sha256);
      assert.equal(upload.data.length,upload.status.bytes);
      Object.assign(upload.status,{state:'ready',media_type:MEDIA});
    }
    return transform({...upload.status},method);
  }};
  const manager=createDocumentUploads(state,{rpc,makeId:()=>UPLOAD,onError:value=>errors.push(value)});
  return {state,calls,errors,manager};
}
const find=(node,label)=>descendants(node).find(child=>child.tagName==='BUTTON'&&child.textContent===label);
test('document draft honors Core file ceiling, preserves original chunks, and does not need vision or conversion',async()=>{
  const f=draftFixture(),large=file('large.pdf',Buffer.alloc(limits.max_document_bytes+1)),bad=file('x.doc',bytes);
  assert.equal(documentUploadSupported(f.state),true);
  await f.manager.select([large]);
  await f.manager.select([bad]);
  assert.deepEqual([large.reads,bad.reads,f.calls.length],[0,0,0]);
  const original=Buffer.alloc(54000,9),selected=file('<literal>.PDF',original);
  await f.manager.select([selected]);
  assert.deepEqual(f.calls.map(call=>call.method),['begin','chunk','chunk','finish'].map(name=>PREFIX+name));
  assert.deepEqual(f.calls[0].params,{session_id:SESSION,upload_id:UPLOAD,format:'pdf',sha256:digest(original),bytes:54000});
  assert.deepEqual(f.calls.slice(1,3).map(call=>call.params.offset),[0,49152]);
  assert.deepEqual(f.manager.readySources(),[{upload_id:UPLOAD}]);
  assert.deepEqual(f.manager.readyMetadata(f.manager.readySources()),[{upload_id:UPLOAD,sha256:digest(original),bytes:54000,
    format:'pdf',media_type:MEDIA,locallyInitiated:true}]);
  assert.match(f.manager.rows(doc)[0].textContent,/<literal>/);
});

test('document status rejects bad format, unexpected image fields and mismatched document MIME',async()=>{
  for(const tamper of [
    value=>({...value,format:'docx'}),
    value=>({...value,width:40}),
    value=>({...value,media_type:'image/png'}),
  ]){
    const f=draftFixture((value,method)=>method===PREFIX+'finish'?tamper(value):value);
    await f.manager.select([file('original.pdf',bytes)]);
    assert.throws(()=>f.manager.readySources(),/未就绪/);
    assert.equal(f.calls.length,3);
  }
});

test('same UUID in image pending does not pin document cancellation, document pending does',async()=>{
  for(const sourceKey of ['images','documents']){
    const f=draftFixture();
    await f.manager.select([file('original.pdf',bytes)]);
    f.state.pendingSubmissions.set(SESSION,{hasUploads:true,params:{[sourceKey]:[{upload_id:UPLOAD}]}});
    f.manager.clear();
    assert.equal(f.calls.some(call=>call.method===PREFIX+'cancel'),sourceKey==='images');
  }
});

test('operator listing is explicit, pages archived and pending originals, and deduplicates displayed transcript cards',async()=>{
  const state=stateFixture(),calls=[];
  state.data.metadata.lifecycle='archived';
  const first={input_id:INPUT,operation_id:OP,consumed_by:null,document:metadata};
  const second={input_id:OTHER,operation_id:OP,consumed_by:INPUT,document:{...metadata,document_id:OTHER}};
  const rpc={async call(method,params){
    calls.push({method,params});
    if(method===PAGE)return params.cursor?{items:[second],next_cursor:null}:{items:[first],next_cursor:'opaque'};
    assert.equal(method,'session.asset');
    assert.deepEqual(params.reference,metadata.asset);
    return {bytes:bytes.length,next_offset:bytes.length,eof:true,data_base64:bytes.toString('base64')};
  }};
  const views=createArtifactViews(state,{rpc,urlApi:{createObjectURL:()=> 'blob:original',revokeObjectURL(){}}});
  const list=createSessionDocuments(state,{rpc,documentNodes:views.documentNodes});
  const host=doc.createElement('section');
  let shown=[];
  const transcript={querySelectorAll:()=>shown};
  list.render(doc,host,transcript);
  assert.deepEqual(calls,[]);
  await find(host,'会话文档').onclick();
  list.render(doc,host,transcript);
  assert.match(host.textContent,/待处理输入/);
  assert.equal(find(host,'预览 PDF'),undefined);
  await find(host,'下载到本机打开').onclick();
  assert.equal(descendants(host).find(node=>node.tagName==='A').download,'document-'+metadata.asset.sha256.slice(0,12)+'.pdf');
  shown=[{dataset:{documentId:DOCUMENT},closest:()=>({dataset:{eventId:INPUT}})}];
  list.render(doc,host,transcript);
  assert.match(host.textContent,/已在对话记录中显示/);
  assert.equal(find(host,'下载到本机打开'),undefined);
  await find(host,'下一页').onclick();
  list.render(doc,host,transcript);
  assert.deepEqual(calls.at(-1),{method:PAGE,params:{session_id:SESSION,cursor:'opaque',limit:32}});
  assert.match(host.textContent,/已纳入运行/);
});

test('late or malformed list responses cannot mint an attachment download',async()=>{
  const state=stateFixture(),host=doc.createElement('section'),transcript={querySelectorAll:()=>[]};
  let resolve;
  const list=createSessionDocuments(state,{rpc:{call:()=>new Promise(done=>resolve=done)},
    documentNodes(){assert.fail('must not create a download');}});
  const pending=list.load();
  selectSession(state,{id:OTHER});list.sync();
  resolve({items:[{input_id:INPUT,operation_id:OP,consumed_by:null,document:metadata}],next_cursor:null});
  await pending;
  list.render(doc,host,transcript);
  assert.ok(find(host,'会话文档'));
  const malformed=list.load();
  resolve({items:[{input_id:INPUT,operation_id:OP,consumed_by:null,document:{...metadata,path:'foo.pdf'}}],next_cursor:null});
  await malformed;
  list.render(doc,host,transcript);
  assert.match(host.textContent,/无法读取/);
  assert.equal(find(host,'下载到本机打开'),undefined);
  for(const cursor of ['a'.repeat(1025),'é'.repeat(513)]){
    const oversized=list.load();
    resolve({items:[{input_id:INPUT,operation_id:OP,consumed_by:null,document:metadata}],next_cursor:cursor});
    await oversized;
    list.render(doc,host,transcript);
    assert.match(host.textContent,/无法读取/);
    assert.equal(find(host,'下一页').disabled,true);
  }
});

test('user attachment rendering requires direct provenance and never enables preview',()=>{
  const state=stateFixture();
  for(const method of ['session.transcript.artifacts','session.artifact.preview','session.artifact.preview.cancel',
    'session.artifact.office_preview'])state.capabilities.add(method);
  const view=createArtifactViews(state,{rpc:{call(){assert.fail('explicit action required');}}});
  const row={type:'user.message',event_id:INPUT,injection:{origin:'user'},message:{role:'user'},documents:[metadata]};
  const card=view.documentMessageNodes(doc,row)[0];
  assert.ok(find(card,'下载到本机打开'));
  assert.equal(find(card,'预览 PDF'),undefined);
  assert.deepEqual(view.documentMessageNodes(doc,{...row,injection:{origin:'team_message'}}),[]);
  assert.deepEqual(view.documentMessageNodes(doc,{...row,documents:[{...metadata,path:'fake'}]}),[]);
  assert.deepEqual(view.documentMessageNodes(doc,{...row,documents:[{...metadata,document_id:UPLOAD}]}),[]);
  state.capabilities.delete('session.asset');
  assert.equal(find(view.documentMessageNodes(doc,row)[0],'下载到本机打开'),undefined);
});

test('an open accepted-document pager updates preview actions when only format capability or lifecycle changes',async()=>{
  const state=stateFixture(),host=doc.createElement('section'),transcript={querySelectorAll:()=>[]};
  const calls=[];
  const rpc={async call(method,params){
    calls.push({method,params});
    assert.equal(method,PAGE);
    return {items:[{input_id:INPUT,operation_id:OP,consumed_by:null,document:metadata}],next_cursor:null};
  }};
  const views=createArtifactViews(state,{rpc});
  const list=createSessionDocuments(state,{rpc,documentNodes:views.documentNodes});
  await list.load();
  list.render(doc,host,transcript);
  assert.equal(find(host,'预览 PDF'),undefined);
  state.capabilities.add('session.input.documents.preview');
  state.capabilities.add('session.artifact.preview.cancel');
  state.info.input_document_preview={version:1,formats:['pdf']};
  list.render(doc,host,transcript);
  assert.ok(find(host,'预览 PDF'));
  assert.match(host.textContent,/待处理输入/);
  state.data.metadata.lifecycle='archived';
  list.render(doc,host,transcript);
  assert.equal(find(host,'预览 PDF'),undefined);
  assert.ok(find(host,'下载到本机打开'));
  assert.equal(calls.length,1);
});
