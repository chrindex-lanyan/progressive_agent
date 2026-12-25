import test from 'node:test';
import assert from 'node:assert/strict';
import {createHash} from 'node:crypto';
import {createState,selectSession} from '../../static/state.mjs';
import {createArtifactViews} from '../../static/artifacts.mjs';
import {createEvents} from '../../static/events.mjs';
import {messageNode,toolCard} from '../../static/renderers/messages.mjs';
import {doc,descendants} from './fake-dom.mjs';

const data=Buffer.from('<script>untrusted</script>\n'+ '中文成果\n'.repeat(70000));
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
  assert.equal(f.root.tagName,'DETAILS');assert.equal(f.root.open,false);
  assert.equal(f.root.children[0].className,'tool-artifact-summary');
  await f.button.onclick();assert.ok(f.calls.length>1);assert.ok(f.calls.every(call=>call.method==='session.asset'&&call.params.session_id==='one'));
  assert.deepEqual(f.calls[0].params.reference,f.row.artifact_display.items[0].asset);
  assert.equal(f.created[0].type,'application/octet-stream');assert.deepEqual(Buffer.from(await f.created[0].arrayBuffer()),data);
  assert.equal(descendants(f.root).some(node=>node.tagName==='PRE'),false);
  find(f.root,'预览文本').onclick();assert.ok(descendants(f.root).some(node=>node.tagName==='PRE'&&node.textContent.startsWith('<script>')));
  assert.equal(descendants(f.root).some(node=>node.tagName==='SCRIPT'),false);assert.match(f.root.textContent,/256 KiB/);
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
  const toolFold=descendants(node).find(n=>n.tagName==='DETAILS'&&n.className.includes('tool-fold'));
  const artifact=descendants(node).find(n=>n.className==='tool-artifact');
  assert.ok(toolFold.contains(artifact));
  assert.equal(node.children.some(child=>child.className==='tool-artifact'),false);
});
test('a late result keeps one artifact host inside the reused tool disclosure',()=>{
  const f=fixture();
  const call={id:'call-late',function:{name:'file_read',arguments:JSON.stringify({path:'a.txt'})}};
  const source={event_id:'source-late',seq:'7',created_at:'2026-11-24T10:00:00Z',
    message:{role:'assistant',tool_calls:[call]}};
  const pending=toolCard(doc,{call,source,index:0},{artifactNodes:f.view.nodes});
  const done=toolCard(doc,{call,source,result:f.row,index:0},{artifactNodes:f.view.nodes},pending);
  assert.equal(done,pending,'late result reuses the persisted card');
  const hosts=descendants(done).filter(node=>node.className==='tool-card-extras');
  assert.equal(hosts.length,1);
  assert.equal(hosts[0].hidden,false);
  assert.equal(descendants(hosts[0]).filter(node=>node.className==='tool-artifact').length,1);
  assert.equal(done.children.some(child=>child.className==='tool-artifact'),false);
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

test('large plugin screenshots use verified asset pages and release the thumbnail', async () => {
  const bytes=Buffer.concat([PNG,Buffer.alloc(1024*1024)]);
  const f=fixture({bytes,media:'image/png'});
  f.row.artifact_display.tool='plugin_browser__screenshot';
  f.row.artifact_display.items[0].filename='plugin_browser__screenshot-123-1.png';
  const [root]=f.view.nodes(doc,f.row);
  assert.match(root.textContent,/插件工具成果 · PNG 图片/);
  await find(root,'预览图片').onclick();
  assert.ok(f.calls.length>1);
  assert.equal(f.created[0].size,bytes.length);
  assert.equal(f.created[0].type,'image/png');
  assert.equal(descendants(root).find(node=>node.tagName==='IMG').src,'blob:artifact-1');
  f.view.clear();assert.deepEqual(f.revoked,['blob:artifact-1']);
});

test('MCP image artifacts render verified inline thumbnail preview and revoke blob on collapse', async () => {
  const f = fixture({bytes: PNG, media: 'image/png'});
  f.row.artifact_display.tool = 'mcp__playwright__browser_take_screenshot';
  Object.assign(f.row.artifact_display.items[0], {
    media_type: 'image/png',
    filename: 'mcp__playwright__browser_take_screenshot-123-1.png',
    source_path: null,
  });
  const [root] = f.view.nodes(doc, f.row);
  assert.ok(root, 'MCP tool artifact should be rendered');
  assert.match(root.textContent, /MCP 工具成果 · PNG 图片/);
  const btn = find(root, '预览图片');
  assert.ok(btn, 'image artifact exposes preview button');
  await btn.onclick();
  assert.equal(f.created.length, 1);
  assert.equal(f.created[0].type, 'image/png');
  const img = descendants(root).find(node => node.tagName === 'IMG');
  assert.ok(img, 'inline IMG thumbnail rendered after SHA-256 verification');
  assert.equal(img.src, 'blob:artifact-1');
  find(root, '收起成果').onclick();
  assert.deepEqual(f.revoked, ['blob:artifact-1']);
});
