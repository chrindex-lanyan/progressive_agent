import test from 'node:test';
import assert from 'node:assert/strict';
import {createHash} from 'node:crypto';
import {createState,selectSession} from '../../static/state.mjs';
import {imageSources,imageInputAvailable,validImage,createImageViews} from '../../static/images.mjs';
import {doc,descendants} from './fake-dom.mjs';

const bytes=Buffer.from('iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=','base64');
const record=()=>({source:{path:'images/<unsafe>.png'},asset:{sha256:createHash('sha256').update(bytes).digest('hex'),bytes:bytes.length},media_type:'image/png',width:1,height:1});
function fixture(handler=async()=>({data_base64:bytes.toString('base64'),eof:true})){
  const state=createState();state.authenticated=true;selectSession(state,{id:'one'});
  state.capabilities=new Set(['session.input.images','session.asset']);state.info={image_input_limits:{version:1,source:'workspace_path',formats:['image/png','image/jpeg']}};
  const calls=[],created=[],revoked=[];const view=createImageViews(state,{rpc:{async call(method,params){calls.push({method,params});return handler(method,params);}},
    urlApi:{createObjectURL(blob){created.push(blob);return 'blob:fixture-'+created.length;},revokeObjectURL(url){revoked.push(url);}}});
  const source=record();
  const root=view.nodes(doc,[source])[0];const button=descendants(root).find(node=>node.tagName==='BUTTON');
  return {state,calls,created,revoked,view,root,button,source};
}
test('image paths preserve names and reject traversal URLs duplicates controls and count',()=>{
  assert.deepEqual(imageSources('中文/a b.png\nother.jpg\n'),[{path:'中文/a b.png'},{path:'other.jpg'}]);
  assert.deepEqual(imageSources(''),[]);
  for(const path of ['../x.png','/x.png','a//b.png','https://host/x.png','C:\\x.png','a\t.png','a\u0085.png','a\na','a\nb\nc\nd\ne'])assert.throws(()=>imageSources(path));
});
test('image metadata is closed to unsupported formats bad hashes dimensions and paths',()=>{
  assert.equal(validImage(record()),true);
  for(const change of [x=>x.media_type='image/svg+xml',x=>x.width=4097,x=>x.asset.bytes=1048577,x=>x.asset.sha256='bad',x=>x.source.path='../x.png',x=>x.source.path+='\n']){
    const image=record();change(image);assert.equal(validImage(image),false);
  }
});
test('image preview is explicit verifies bytes and releases local URL on close',async()=>{
  const f=fixture();assert.equal(f.calls.length,0);assert.equal(descendants(f.root).some(n=>n.tagName==='IMG'),false);
  assert.equal(descendants(f.root).find(node=>node.className==='image-metadata').textContent,
    'images/<unsafe>.png · 1 × 1 · '+bytes.length+' 字节');
  await f.button.onclick();assert.equal(f.calls.length,1);assert.equal(f.calls[0].method,'session.asset');assert.equal(f.calls[0].params.session_id,'one');
  assert.deepEqual(f.calls[0].params.reference,record().asset);assert.equal(f.created[0].type,'image/png');
  assert.deepEqual(Buffer.from(await f.created[0].arrayBuffer()),bytes);
  const img=descendants(f.root).find(node=>node.tagName==='IMG');
  assert.equal(img.src,'blob:fixture-1');
  assert.equal(img.alt,'images/<unsafe>.png');
  assert.deepEqual(f.source.source,{path:'images/<unsafe>.png'});
  assert.equal(descendants(f.root).find(node=>node.tagName==='A').download,
    'image-'+f.source.asset.sha256.slice(0,12)+'.png');
  descendants(f.root).find(n=>n.textContent==='收起图片').onclick();assert.deepEqual(f.revoked,['blob:fixture-1']);assert.equal(f.button.disabled,false);
});
test('tampered image bytes never produce a display URL',async()=>{
  const bad=Buffer.from(bytes);bad[10]^=1;
  const f=fixture(async()=>({data_base64:bad.toString('base64'),eof:true}));await f.button.onclick();assert.equal(f.created.length,0);assert.match(f.root.textContent,/SHA-256/);
});

test('a late decode error from a closed image cannot clear its replacement preview',async()=>{
  const f=fixture();await f.button.onclick();
  const old=descendants(f.root).find(n=>n.tagName==='IMG');
  descendants(f.root).find(n=>n.textContent==='收起图片').onclick();
  await f.button.onclick();const replacement=descendants(f.root).find(n=>n.tagName==='IMG');
  old.onerror();
  assert.equal(descendants(f.root).find(n=>n.tagName==='IMG'),replacement);
  assert.deepEqual(f.revoked,['blob:fixture-1']);assert.equal(f.button.disabled,true);
  assert.match(f.root.textContent,/原图校验通过/);
  replacement.onerror();assert.equal(descendants(f.root).some(n=>n.tagName==='IMG'),false);
  assert.deepEqual(f.revoked,['blob:fixture-1','blob:fixture-2']);assert.equal(f.button.disabled,false);
});
test('late image replies cannot display after session or connection changes',async()=>{
  for(const change of [s=>selectSession(s,{id:'two'}),s=>s.connectionEpoch++,s=>s.capabilities.delete('session.input.images')]){
    let resolve;const f=fixture(()=>new Promise(r=>resolve=r));const pending=f.button.onclick();change(f.state);f.view.sync();
    resolve({data_base64:bytes.toString('base64'),eof:true});await pending;assert.equal(f.created.length,0);
  }
});
test('image support needs Core capability and versioned source limits; downgrade revokes URLs',async()=>{
  const f=fixture();await f.button.onclick();f.state.info=null;assert.equal(imageInputAvailable(f.state),false);f.view.sync();assert.deepEqual(f.revoked,['blob:fixture-1']);
  assert.equal(descendants(f.view.nodes(doc,[record()])[0]).some(n=>n.tagName==='BUTTON'),false);
});

test('uploaded historical image retains a closed source label and exact asset download',async()=>{
  const f=fixture();
  const image=record();
  image.source={upload_id:'37c2c51d-17df-420f-a25a-1abfa332dbcb'};
  assert.equal(validImage(image),true);
  assert.equal(validImage({...image,source:{...image.source,path:'forged.png'}}),false);
  const root=f.view.nodes(doc,[image])[0];
  assert.match(root.textContent,/上传的原图/);
  await descendants(root).find(node=>node.tagName==='BUTTON').onclick();
  assert.equal(f.calls[0].method,'session.asset');
  assert.deepEqual(f.calls[0].params.reference,image.asset);
  const link=descendants(root).find(node=>node.tagName==='A');
  assert.match(link.download,/^image-[a-f0-9]{12}\.png$/);
  assert.equal(descendants(root).find(node=>node.tagName==='IMG').alt,'上传的原图');
});
