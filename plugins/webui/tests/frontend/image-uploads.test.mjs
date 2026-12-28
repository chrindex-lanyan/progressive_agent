import test from 'node:test';
import assert from 'node:assert/strict';
import {createHash} from 'node:crypto';
import {context,createState,selectSession} from '../../static/state.mjs';
import {createImageUploads,imageUploadSupported,imageInputProblem,canUploadImages} from '../../static/image-uploads.mjs';
import {doc,descendants} from './fake-dom.mjs';

const SESSION='37c2c51d-17df-420f-a25a-1abfa332dbcb';
const PNG=Buffer.from('89504e470d0a1a0a','hex');
const JPEG=Buffer.from('ffd8ff','hex');
const PREFIX='session.image_upload.';
const methods=['begin','chunk','finish','status','cancel','list'];
const limits={version:1,formats:['image/png','image/jpeg'],max_images:4,max_image_bytes:1048576,
  max_total_bytes:4194304,chunk_bytes:49152,ttl_seconds:600};
function file(bytes=PNG,name='a.png',type='image/png'){
  let reads=0;
  return {name,type,size:bytes.length,get reads(){return reads;},
    async arrayBuffer(){reads++;return Uint8Array.from(bytes).buffer;}};
}
function fixture(intercept,uploads=new Map()){
  const state=createState();
  state.authenticated=true;
  selectSession(state,{id:SESSION});
  state.data={metadata:{lifecycle:'active'},configuration:{capabilities:{vision:true}}};
  state.info={image_upload_limits:{...limits}};
  state.capabilities=new Set(['session.submit','session.input.image_uploads',...methods.map(name=>PREFIX+name)]);
  const calls=[],errors=[];
  let ordinal=0;
  const rpc={async call(name,params){
    const method=name.slice(PREFIX.length);
    assert.equal(name,PREFIX+method);
    calls.push({method,params});
    const handle=()=>{
      if(method==='list'){
        assert.deepEqual(params,{});
        return {uploads:[...uploads.values()].map(entry=>({...entry.status}))};
      }
      const {session_id,upload_id}=params;
      if(method==='cancel'){
        uploads.delete(upload_id);
        return {cancelled:true,state:'cancelled'};
      }
      if(method==='begin'){
        const existing=uploads.get(upload_id);
        if(existing)return existing.status;
        const {bytes,sha256}=params;
        const status={session_id,upload_id,state:'receiving',received:0,bytes,sha256,expires_in_ms:600000};
        uploads.set(upload_id,{status,data:Buffer.alloc(0)});
        return status;
      }
      const entry=uploads.get(upload_id);
      if(!entry)throw Object.assign(Error('missing'),{data:{code:'image_upload_unavailable'}});
      const status=entry.status;
      if(method==='chunk'){
        assert.equal(params.offset,status.received);
        const bytes=Buffer.from(params.data_base64,'base64');
        assert.ok(bytes.length<=49152);
        entry.data=Buffer.concat([entry.data,bytes]);
        status.received=entry.data.length;
      }
      if(method==='finish'){
        assert.equal(entry.data.length,status.bytes);
        assert.equal(createHash('sha256').update(entry.data).digest('hex'),status.sha256);
        Object.assign(status,{state:'ready',media_type:entry.data[0]===255?'image/jpeg':'image/png',width:1,height:1});
      }
      return {...status};
    };
    return intercept?intercept(method,params,handle):handle();
  }};
  const manager=createImageUploads(state,{rpc,onError:message=>errors.push(message),
    makeId:()=>('a0000000-0000-4000-8000-'+String(++ordinal).padStart(12,'0'))});
  const rows=()=>manager.rows(doc);
  const button=label=>rows().flatMap(descendants).find(node=>node.tagName==='BUTTON'&&node.textContent===label);
  return {state,calls,errors,uploads,manager,rows,button};
}
function gate(){
  let resolve;
  const promise=new Promise(done=>{resolve=done;});
  return {promise,resolve};
}

test('file choice uploads original bytes in order and never submits model input',async()=>{
  const f=fixture();
  const original=Buffer.concat([PNG,Buffer.alloc(100000,11)]);
  const a=file(original,'<img src=x onerror=alert(1)>.png');
  const b=file(JPEG,'b.jpg','image/jpeg');
  assert.equal(imageUploadSupported(f.state),true);
  assert.deepEqual(f.calls,[]);
  await f.manager.select([a,b],2);
  assert.deepEqual(f.calls.map(call=>call.method),['begin','chunk','chunk','chunk','finish','begin','chunk','finish']);
  const [begin,first,second,third]=f.calls;
  assert.equal(begin.params.bytes,original.length);
  assert.equal(begin.params.sha256,createHash('sha256').update(original).digest('hex'));
  assert.deepEqual([first,second,third].map(call=>call.params.offset),[0,49152,98304]);
  assert.equal(a.reads,1);
  assert.equal(b.reads,1);
  assert.deepEqual(f.manager.readySources(),[
    {upload_id:begin.params.upload_id},{upload_id:f.calls[5].params.upload_id},
  ]);
  assert.match(f.rows()[0].textContent,/<img src=x/);
  assert.equal(descendants(f.rows()[0]).some(node=>node.tagName==='IMG'),false);
  assert.equal(f.calls.some(call=>JSON.stringify(call.params).includes('<img')),false);
  assert.match(f.rows()[0].textContent,/等待发送/);
  f.manager.accept(f.manager.readySources());
  assert.equal(f.calls.some(call=>call.method==='cancel'),false);
  assert.deepEqual(f.rows(),[]);
});

test('limits reject count, size and unsupported media before reading any files',async()=>{
  const f=fixture();
  const oversized=file(Buffer.alloc(1048577));
  const a=file(),svg=file(PNG,'danger.svg','image/svg+xml');
  await f.manager.select([a,oversized]);
  await f.manager.select([svg]);
  await f.manager.select([a],4);
  assert.deepEqual([a.reads,oversized.reads,svg.reads],[0,0,0]);
  assert.deepEqual(f.calls,[]);
  assert.equal(f.errors.length,3);
  f.state.data.configuration.capabilities.vision=false;
  await f.manager.select([a]);
  assert.equal(a.reads,0);
  f.state.data.configuration.capabilities.vision=true;
  const disguised=file(Buffer.from('not a png'),'a.png');
  await f.manager.select([disguised]);
  assert.equal(disguised.reads,1);
  assert.equal(f.calls.length,0);
  assert.match(f.rows()[0].textContent,/请选择原始 PNG 或 JPEG/);
  assert.throws(()=>f.manager.readySources(),/还未就绪/);
});

test('model activation is separate from support and changing models keeps staged bytes removable',async()=>{
  const f=fixture();
  f.state.data.metadata.selection={provider_id:'p',model_id:'m'};
  f.state.catalog={providers:{p:{models:{m:{vision_enabled:false}}}}};
  assert.equal(canUploadImages(f.state),false);
  assert.match(imageInputProblem(f.state),/激活视觉能力/);
  f.state.data.configuration.vision_enabled=true;
  await f.manager.select([file()]);
  assert.equal(f.rows().length,1);
  f.state.data.configuration.capabilities.vision=false;
  f.manager.sync();
  assert.match(imageInputProblem(f.state),/不支持图片/);
  assert.equal(f.manager.readySources().length,1);
  f.button('移除').onclick();
  assert.deepEqual(f.rows(),[]);
  assert.equal(f.calls.at(-1).method,'cancel');
});

test('ambiguous chunk waits for explicit status and continues same id and original bytes',async()=>{
  let fail=true;
  const f=fixture((method,params,handle)=>{
    const response=handle();
    if(method==='chunk'&&fail){fail=false;throw Error('timeout after accepting chunk');}
    return response;
  });
  const original=file(Buffer.concat([PNG,Buffer.alloc(60000,22)]));
  await f.manager.select([original]);
  assert.deepEqual(f.calls.map(call=>call.method),['begin','chunk']);
  assert.match(f.rows()[0].textContent,/手动核对/);
  await f.button('核对并继续').onclick();
  assert.deepEqual(f.calls.map(call=>call.method),['begin','chunk','status','chunk','finish']);
  assert.ok(f.calls.every(call=>call.params.upload_id===f.calls[0].params.upload_id));
  assert.equal(f.calls[3].params.offset,49152);
  assert.equal(original.reads,1);
  assert.equal(f.manager.readySources().length,1);
});

test('invalid bound responses cannot admit an upload into the draft',async()=>{
  const f=fixture((method,params,handle)=>{
    const result=handle();
    if(method==='finish')return {...result,session_id:'forged'};
    return result;
  });
  await f.manager.select([file()]);
  assert.throws(()=>f.manager.readySources(),/还未就绪/);
  f.button('移除').onclick();
  assert.deepEqual(f.calls.map(call=>call.method),['begin','chunk','finish','cancel']);
});

test('removing or invalidating an unresolved begin independently cancels its chosen id',async()=>{
  for(const invalidate of [
    f=>f.button('移除').onclick(),f=>f.manager.clear(),
    f=>selectSession(f.state,{id:'other'}),f=>{f.state.connectionEpoch++;},
    f=>{f.state.authenticated=false;},f=>{f.state.capabilities.delete(PREFIX+'finish');},
    f=>{f.state.sessionLifecycleRevocation=context(f.state);},
    f=>{f.state.data.metadata.lifecycle='deleted';},
  ]){
    const started=gate(),late=gate();
    const f=fixture((method,params,handle)=>{
      const result=handle();
      if(method==='begin'){started.resolve(result);return late.promise;}
      return result;
    });
    const pending=f.manager.select([file()]);
    const result=await started.promise;
    invalidate(f);
    f.manager.sync();
    assert.deepEqual(f.calls.map(call=>call.method),['begin','cancel']);
    assert.equal(f.calls[1].params.upload_id,f.calls[0].params.upload_id);
    late.resolve(result);
    await pending;
    assert.deepEqual(f.calls.map(call=>call.method),['begin','cancel']);
    assert.deepEqual(f.rows(),[]);
  }
});

test('ready images stay with their original session until the workspace or connection changes',async()=>{
  const f=fixture(), data=f.state.data;
  const switchTo=id=>{
    selectSession(f.state,{id});
    f.manager.sync();
    f.state.data=data;
    f.manager.sync();
  };
  await f.manager.select([file()]);
  const initial=f.manager.readySources();
  switchTo(SESSION);
  assert.deepEqual(f.manager.readySources(),initial,'reselecting the same session preserves its attachment');
  switchTo(OTHER);
  assert.deepEqual(f.manager.readySources(),[]);
  assert.deepEqual(f.rows(),[]);
  await f.manager.select([file(JPEG,'other.jpg','image/jpeg')]);
  const other=f.manager.readySources();
  switchTo(SESSION);
  assert.deepEqual(f.manager.readySources(),initial);
  switchTo(OTHER);
  assert.deepEqual(f.manager.readySources(),other);
  assert.ok(!f.calls.some(call=>call.method==='cancel'));
  f.state.connectionEpoch++;
  switchTo(SESSION);
  assert.deepEqual(f.manager.readySources(),[]);
});

test('lifecycle invalidation preserves ids referenced by an ambiguous submission',async()=>{
  const f=fixture();
  await f.manager.select([file(),file(JPEG,'b.jpg','image/jpeg')]);
  const [first,second]=f.manager.readySources();
  f.state.pendingSubmissions.set(SESSION,{hasUploads:true,params:{images:[first]}});
  selectSession(f.state,{id:'other'});
  f.manager.sync();
  assert.deepEqual(f.calls.filter(call=>call.method==='cancel').map(call=>call.params.upload_id),[second.upload_id]);
  assert.deepEqual(f.state.pendingSubmissions.get(SESSION).params.images,[first]);
  assert.deepEqual(f.rows(),[]);
});

test('closing a reading draft retains its bounded memory reservation until the read settles',async()=>{
  const started=gate(),read=gate();
  const f=fixture();
  const old={name:'slow.png',type:'image/png',size:1048576,
    arrayBuffer(){started.resolve();return read.promise;}};
  const selecting=f.manager.select([old]);
  await started.promise;
  f.manager.clear();
  const candidates=Array.from({length:4},()=>file(Buffer.alloc(1048576)));
  await f.manager.select(candidates);
  assert.ok(candidates.every(file=>file.reads===0));
  assert.equal(f.errors.length,1);
  read.resolve(new ArrayBuffer(1048576));
  await selecting;
  assert.deepEqual(f.calls,[]);
});

test('explicit resume retransmits the same bytes at an unaccepted offset',async()=>{
  let fail=true;
  const f=fixture((method,params,handle)=>{
    if(method==='chunk'&&fail){fail=false;throw Error('request lost before acceptance');}
    return handle();
  });
  await f.manager.select([file()]);
  assert.deepEqual(f.calls.map(call=>call.method),['begin','chunk']);
  await f.button('核对并继续').onclick();
  assert.deepEqual(f.calls.map(call=>call.method),['begin','chunk','status','chunk','finish']);
  assert.deepEqual(f.calls[1].params,f.calls[3].params);
  assert.equal(f.manager.readySources().length,1);
});

const OTHER='596122eb-acab-4c74-9723-4cfec9e7d588';
const OTHER_UPLOAD='f801ec8e-8915-48ba-bfa6-573d25f56cc3';
const SUBMITTING='4594b1eb-aa2b-4d25-b2a2-108b31ae29cf';
function savedRow(upload_id,session_id,state,bytes=PNG.length,received=bytes){
  return {upload_id,session_id,state,bytes,received,expires_in_ms:42000,
    sha256:createHash('sha256').update(PNG).digest('hex'),
    ...(state==='ready'||state==='submitting'?{media_type:'image/png',width:1,height:1}:{})};
}
function buttonIn(row,label){
  return descendants(row).find(node=>node.tagName==='BUTTON'&&node.textContent===label);
}

test('reload recovers current ready metadata and lets users explicitly clear other-session uploads',async()=>{
  const original=fixture();
  await original.manager.select([file()]);
  const [existing]=original.manager.readySources();
  original.uploads.set(OTHER_UPLOAD,{status:savedRow(OTHER_UPLOAD,OTHER,'receiving',100,8),data:PNG});
  original.uploads.set(SUBMITTING,{status:savedRow(SUBMITTING,SESSION,'submitting'),data:PNG});
  const f=fixture(undefined,original.uploads);
  assert.deepEqual(f.manager.readySources(),[]);
  assert.equal(f.manager.recoveryInfo(),null);
  assert.deepEqual(f.calls,[]);
  await f.manager.refreshRecovery();
  assert.deepEqual(f.calls,[{method:'list',params:{}}]);
  const [ready,other,submitting]=f.manager.recoveryRows(doc,()=>0);
  assert.match(ready.textContent,/当前会话.*已就绪/);
  assert.match(other.textContent,/其他会话.*已接收 8 \/ 100 字节.*42 秒/);
  assert.equal(buttonIn(other,'加入当前草稿'),undefined);
  assert.match(submitting.textContent,/请查看会话记录/);
  assert.equal(buttonIn(submitting,'丢弃临时图片'),undefined);
  assert.equal(buttonIn(submitting,'加入当前草稿'),undefined);
  assert.deepEqual(f.manager.readySources(),[]);

  await buttonIn(other,'丢弃临时图片').onclick();
  assert.deepEqual(f.calls[1],{method:'cancel',params:{session_id:OTHER,upload_id:OTHER_UPLOAD}});
  assert.equal(f.manager.recoveryRows(doc,()=>0).length,2);
  await buttonIn(ready,'加入当前草稿').onclick();
  assert.deepEqual(f.calls[2],{method:'status',params:{session_id:SESSION,upload_id:existing.upload_id}});
  assert.deepEqual(f.manager.readySources(),[existing]);
  assert.match(f.rows()[0].textContent,/恢复的 PNG 原图.*等待发送/);
  assert.equal(f.manager.recoveryRows(doc,()=>0).length,1);
  f.manager.closeRecovery();
  assert.equal(f.manager.recoveryInfo(),null);
  assert.deepEqual(f.manager.readySources(),[existing]);
  assert.deepEqual(f.calls.map(call=>call.method),['list','cancel','status']);
});

test('recovery requires a fresh ready reply and counts existing workspace paths',async()=>{
  const registry=new Map([[OTHER_UPLOAD,{status:savedRow(OTHER_UPLOAD,SESSION,'ready'),data:PNG}]]);
  const f=fixture(undefined,registry);
  await f.manager.refreshRecovery();
  const [full]=f.manager.recoveryRows(doc,()=>4);
  await buttonIn(full,'加入当前草稿').onclick();
  assert.deepEqual(f.calls.map(call=>call.method),['list']);
  assert.match(f.manager.recoveryInfo().message,/合计最多 4 张/);

  const [ready]=f.manager.recoveryRows(doc,()=>0);
  registry.get(OTHER_UPLOAD).status.state='submitting';
  await buttonIn(ready,'加入当前草稿').onclick();
  assert.deepEqual(f.calls.map(call=>call.method),['list','status']);
  assert.deepEqual(f.manager.readySources(),[]);
  assert.match(f.manager.recoveryInfo().message,/不再就绪/);
});

test('malformed recovery list responses are rejected as a whole',async()=>{
  for(const change of [
    result=>{result.extra=true;},
    result=>{result.uploads[0].data_base64=PNG.toString('base64');},
    result=>{result.uploads[0].session_id='invalid';},
    result=>{result.uploads[0].upload_id='00000000-0000-0000-0000-000000000000';},
    result=>{result.uploads[0].state='unknown';},
    result=>{result.uploads[0].sha256='not a digest';},
    result=>{result.uploads[0].received=0;},
    result=>{result.uploads[0].width=4097;},
    result=>{result.uploads[0].expires_in_ms=600001;},
    result=>{result.uploads.push({...result.uploads[0]});},
    result=>{result.uploads=Array(5).fill(result.uploads[0]);},
  ]){
    const f=fixture((method,_params,handle)=>{
      const result=handle();
      if(method==='list')change(result);
      return result;
    },new Map([[OTHER_UPLOAD,{status:savedRow(OTHER_UPLOAD,SESSION,'ready'),data:PNG}]]));
    await f.manager.refreshRecovery();
    assert.deepEqual(f.manager.recoveryRows(doc,()=>0),[]);
    assert.deepEqual(f.manager.readySources(),[]);
    assert.match(f.manager.recoveryInfo().message,/无法读取/);
    assert.deepEqual(f.calls.map(call=>call.method),['list']);
  }
});

test('recovery list drops late replies and cannot auto-cancel shared client drafts',async()=>{
  const late=gate();
  const f=fixture((method,_params,handle)=>method==='list'?late.promise:handle());
  const pending=f.manager.refreshRecovery();
  selectSession(f.state,{id:OTHER});
  f.manager.sync();
  late.resolve({uploads:[savedRow(OTHER_UPLOAD,SESSION,'ready')]});
  await pending;
  assert.equal(f.manager.recoveryInfo(),null);
  assert.deepEqual(f.manager.readySources(),[]);
  assert.deepEqual(f.calls,[{method:'list',params:{}}]);
});

test('passively closing an adopted upload leaves the originating tab ready until explicit discard',async()=>{
  for(const dismiss of [f=>f.manager.clear(),f=>{selectSession(f.state,{id:OTHER});f.manager.sync();}]){
    const original=fixture();
    await original.manager.select([file()]);
    const [source]=original.manager.readySources();
    const f=fixture(undefined,original.uploads);
    await f.manager.refreshRecovery();
    await buttonIn(f.manager.recoveryRows(doc,()=>0)[0],'加入当前草稿').onclick();
    assert.equal(f.manager.readyMetadata([source])[0].locallyInitiated,false);
    dismiss(f);
    assert.deepEqual(f.calls.map(call=>call.method),['list','status']);
    assert.equal(original.uploads.get(source.upload_id).status.state,'ready');

    const cleaner=fixture(undefined,original.uploads);
    await cleaner.manager.refreshRecovery();
    await buttonIn(cleaner.manager.recoveryRows(doc,()=>0)[0],'加入当前草稿').onclick();
    cleaner.button('移除').onclick();
    assert.deepEqual(cleaner.calls.map(call=>call.method),['list','status','cancel']);
    assert.equal(original.uploads.has(source.upload_id),false);
  }
});

test('closing the panel does not start reads of queued files',async()=>{
  const started=gate(),read=gate();
  const f=fixture();
  const first={name:'slow.png',type:'image/png',size:1048576,
    arrayBuffer(){started.resolve();return read.promise;}};
  const queued=Array.from({length:3},()=>file(Buffer.alloc(1048576)));
  const selecting=f.manager.select([first,...queued]);
  await started.promise;
  f.manager.clear();
  read.resolve(new ArrayBuffer(1048576));
  await selecting;
  assert.ok(queued.every(file=>file.reads===0));
  assert.deepEqual(f.calls,[]);
});
