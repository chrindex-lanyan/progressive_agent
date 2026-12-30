import {context,current,operationId,activeSession} from './state.mjs';
import {el,clipped} from './renderers/safe.mjs';
import {sha256} from './sha256.mjs';

const PHASES=['receiving','validating','ready','submitting'];
const BASIC=['session_id','upload_id','state','received','bytes','sha256','expires_in_ms'];
export const UPLOAD_METHODS=['begin','chunk','finish','status','cancel','list'];
export const CHUNK_BYTES=49152, UPLOAD_TTL=600;
export const SHA256=/^[0-9a-f]{64}$/;
const UUID=/^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/;
export const uploadId=value=>typeof value==='string'&&value!=='00000000-0000-0000-0000-000000000000'&&UUID.test(value);
export const boundedUploadNumber=(value,min,max)=>Number.isSafeInteger(value)&&value>=min&&value<=max;
const bounded=boundedUploadNumber;

export function uploadCapability(state,feature,prefix){
  return state.capabilities.has(feature)&&UPLOAD_METHODS.every(method=>state.capabilities.has(prefix+method));
}

function encoded(bytes){
  let raw='';
  for(const byte of bytes)raw+=String.fromCharCode(byte);
  return btoa(raw);
}

export function createUploadDrafts(state,{rpc,onChange=()=>{},onError=()=>{},makeId=operationId}={},policy){
  const {sourceKey,prefix,maxCount,maxTotal,maxFile,canUpload,supported,choose,verify,beginFields,
    sourceFields,readyFields,validFields,matches,readyMetadata:readReadyMetadata,fromStatus,readyDescription,
    recoveredName,words}=policy;
  const {noun,thing,original,limits,invalid,unavailable,removed,countError}=words;
  const entries=new Map();
  // Finished uploads no longer hold file bytes. Keep their references in
  // this document only, separate from the active session's send payload.
  const parked=new Map();
  let detachedBytes=0,recovery=null;

  function parseStatus(result){
    if(!result||typeof result!=='object'||Array.isArray(result)||!PHASES.includes(result.state))throw Error('上传状态无效');
    const complete=result.state==='ready'||result.state==='submitting';
    const fields=[...BASIC,...sourceFields,...(complete?readyFields:[])];
    if(Object.keys(result).length!==fields.length||!fields.every(key=>Object.hasOwn(result,key))
      ||!uploadId(result.session_id)||!uploadId(result.upload_id)||!bounded(result.bytes,1,maxFile(state))
      ||typeof result.sha256!=='string'||!SHA256.test(result.sha256)
      ||!bounded(result.received,0,result.bytes)||!bounded(result.expires_in_ms,0,UPLOAD_TTL*1000)
      ||(result.state!=='receiving'&&result.received!==result.bytes)||!validFields(result,complete)){
      throw Error('上传状态无效');
    }
    return result;
  }
  function checkedStatus(result,entry){
    const status=parseStatus(result);
    if(status.session_id!==entry.ctx.session_id||status.upload_id!==entry.id
      ||status.bytes!==entry.size||status.sha256!==entry.digest||!matches(status,entry)){
      throw Error('上传响应与'+original+'不匹配');
    }
    return status;
  }
  function uploadError(error){
    switch(error?.data?.code){
      case policy.errorPrefix+'busy':return '暂时无法继续，请手动核对后重试。';
      case policy.errorPrefix+'offset_conflict':return '接收进度已变化，请手动核对后继续。';
      case policy.errorPrefix+'unavailable':return unavailable;
      case policy.errorPrefix+'invalid':return '服务端拒绝了'+thing+'。';
      default:return '上传未完成。请手动核对并继续，或移除'+noun+'。';
    }
  }
  function applyReadyStatus(entry,status){
    Object.assign(entry,fromStatus(status));
    entry.workspace=state.workspaceId;
    entry.expiresAt=Date.now()+status.expires_in_ms;
  }
  function live(entry){
    // A changed model can block sending without invalidating a session's staged bytes.
    return entries.get(entry.id)===entry&&current(state,entry.ctx)
      &&state.connectionEpoch===entry.connection&&activeSession(state)
      &&supported(state)&&state.capabilities.has('session.submit');
  }
  function pinned(entry){
    const pending=state.pendingSubmissions.get(entry.ctx.session_id);
    return pending?.hasUploads&&(pending.params[sourceKey]??[]).some(source=>source.upload_id===entry.id);
  }
  function request(entry,method,extra={}){
    return rpc.call(prefix+method,{session_id:entry.ctx.session_id,upload_id:entry.id,...extra});
  }
  function discard(entry,consumed=false,explicit=false){
    if(entries.get(entry.id)!==entry)return;
    const preserve=pinned(entry);
    entries.delete(entry.id);
    if(recovery)recovery.items=recovery.items.filter(item=>item.upload_id!==entry.id);
    if(entry.running){entry.detached=true;detachedBytes+=entry.size;}
    entry.file=null;entry.bytes=null;
    if(entry.began&&!consumed&&!preserve&&(entry.locallyInitiated||explicit))void request(entry,'cancel').catch(()=>{});
  }
  function clear(){for(const entry of entries.values())discard(entry);parked.clear();recovery=null;}
  function sync(){
    for(const entry of entries.values()){
      if(live(entry))continue;
      if(entry.phase==='ready'&&entry.ctx.epoch!==state.epoch
        &&!state.pendingSubmissions.get(entry.ctx.session_id)?.hasUploads){
        entries.delete(entry.id);
        parked.set(entry.id,entry);
      }else discard(entry);
    }
    for(const entry of parked.values()){
      if(!state.authenticated||entry.connection!==state.connectionEpoch||entry.workspace!==state.workspaceId
        ||entry.expiresAt<=Date.now()||!supported(state)){
        parked.delete(entry.id);
      }else if(entry.ctx.session_id===state.session?.id&&state.data?.metadata){
        parked.delete(entry.id);
        if(activeSession(state)&&state.capabilities.has('session.submit')){
          entry.ctx=context(state);
          entries.set(entry.id,entry);
        }
      }
    }
    if(recovery&&!recoveryLive(recovery))recovery=null;
  }
  function accept(sources){
    for(const source of sources??[]){
      const entry=entries.get(source.upload_id);
      if(entry)discard(entry,true);
    }
  }
  function reject(session,metadata){
    for(const ready of metadata){
      if(ready.locallyInitiated&&!entries.has(ready.upload_id)){
        void rpc.call(prefix+'cancel',{session_id:session,upload_id:ready.upload_id}).catch(()=>{});
      }
    }
  }
  function readyMetadata(sources){
    return sources.map(source=>{
      const entry=entries.get(source.upload_id);
      if(!entry||!live(entry)||entry.phase!=='ready')throw Error(noun+'上传还未就绪');
      return Object.freeze({upload_id:entry.id,sha256:entry.digest,bytes:entry.size,...readReadyMetadata(entry),locallyInitiated:entry.locallyInitiated});
    });
  }
  function readySources(){
    const sources=[];
    for(const entry of entries.values()){
      if(!live(entry))throw Error('临时'+noun+'草稿已失效，请重新选择'+original);
      if(entry.phase!=='ready')throw Error(noun+'上传还未就绪，请先继续上传或移除'+noun);
      sources.push({upload_id:entry.id});
    }
    return sources;
  }
  function update(entry,phase,message){
    if(!live(entry))return;
    entry.phase=phase;entry.message=message;onChange();
  }
  async function begin(entry){
    entry.began=true;
    return checkedStatus(await request(entry,'begin',{bytes:entry.size,sha256:entry.digest,...beginFields(entry)}),entry);
  }
  async function transfer(entry,resume){
    if(!live(entry)||entry.running||pinned(entry))return;
    entry.running=true;
    update(entry,'working',resume?'正在核对接收进度…':'正在校验'+original+'…');
    try{
      if(!entry.digest){
        const raw=await entry.file.arrayBuffer();
        if(!live(entry))return;
        const bytes=new Uint8Array(raw);
        const identity=verify(entry.file,bytes,entry);
        if(bytes.length!==entry.size||!identity){
          update(entry,'invalid',invalid);
          entry.file=null;
          return;
        }
        const digest=await sha256(bytes,{isCurrent:()=>live(entry)});
        if(!digest||!live(entry))return;
        entry.bytes=bytes;entry.digest=digest;Object.assign(entry,identity);
        entry.file=null;
      }

      let status;
      if(resume&&entry.began){
        try{
          status=checkedStatus(await request(entry,'status'),entry);
        }catch(error){
          // A lost begin reply can be resumed with its original id and digest.
          if(!live(entry)||entry.beginConfirmed||error?.data?.code!==policy.errorPrefix+'unavailable')throw error;
          status=await begin(entry);
        }
      }else{
        status=await begin(entry);
      }
      if(!live(entry))return;
      entry.beginConfirmed=true;

      if(status.state==='receiving'){
        while(status.received<entry.size){
          const offset=status.received;
          const chunk=entry.bytes.subarray(offset,offset+CHUNK_BYTES);
          update(entry,'working','已上传 '+offset+' / '+entry.size+' 字节');
          status=checkedStatus(await request(entry,'chunk',{offset,data_base64:encoded(chunk)}),entry);
          if(!live(entry))return;
          if(status.state!=='receiving'||status.received!==offset+chunk.length)throw Error('上传进度不匹配');
        }
        update(entry,'working','正在验证上传的'+original+'…');
        status=checkedStatus(await request(entry,'finish'),entry);
        if(!live(entry))return;
      }
      if(status.state!=='ready'){
        update(entry,'error','上传仍在处理中，请稍后手动核对。');
        return;
      }
      entry.bytes=null;
      applyReadyStatus(entry,status);
      update(entry,'ready',original+'已就绪 · '+readyDescription(status)+' · 等待发送');
    }catch(error){
      if(live(entry))update(entry,'error',uploadError(error));
    }finally{
      entry.running=false;
      if(entry.detached)detachedBytes-=entry.size;
      if(live(entry))onChange();
    }
  }
  function fitsDraft(pathCount,added,bytes){
    return bounded(pathCount,0,maxCount)&&pathCount+entries.size+added<=maxCount
      &&detachedBytes+bytes+[...entries.values()].reduce((sum,entry)=>sum+entry.size,0)<=maxTotal;
  }
  async function transferBatch(entries){
    for(const entry of entries)await transfer(entry,false);
  }
  function select(files,pathCount=0){
    if(!canUpload(state)||state.busy.has('action')
      ||state.pendingSubmissions.get(state.session.id)?.hasUploads)return;
    sync();
    const batch=Array.from(files);
    if(!batch.length)return;
    const kinds=batch.map(choose);
    if(batch.some((file,index)=>!bounded(file.size,1,maxFile(state))||!kinds[index])
      ||!fitsDraft(pathCount,batch.length,batch.reduce((bytes,file)=>bytes+file.size,0))){
      onError(limits(state));
      return;
    }
    let selected;
    try{
      const ctx=context(state),connection=state.connectionEpoch;
      selected=batch.map((file,index)=>({id:makeId(),ctx,connection,file,size:file.size,name:file.name,...kinds[index],
        bytes:null,digest:null,phase:'working',message:'等待上传…',running:false,began:false,beginConfirmed:false,locallyInitiated:true}));
    }catch(error){onError(String(error.message??error));return;}
    for(const entry of selected)entries.set(entry.id,entry);
    onChange();
    return transferBatch(selected);
  }

  function recoveryLive(view){
    return recovery===view&&current(state,view.ctx)&&view.connection===state.connectionEpoch
      &&activeSession(state)&&supported(state);
  }
  function closeRecovery(){
    if(recovery){recovery=null;onChange();}
  }
  function recoveryInfo(){
    return recovery&&recoveryLive(recovery)?{busy:recovery.busy,message:recovery.message}:null;
  }
  async function refreshRecovery(){
    if(!state.authenticated||!activeSession(state)||!supported(state))return;
    const view=recovery&&recoveryLive(recovery)?recovery
      :{ctx:context(state),connection:state.connectionEpoch,items:[],busy:false,message:''};
    if(view.busy)return;
    recovery=view;
    view.busy=true;
    view.message='正在查看未提交'+noun+'…';
    onChange();
    try{
      const result=await rpc.call(prefix+'list',{});
      if(!recoveryLive(view))return;
      if(!result||Object.keys(result).length!==1||!Object.hasOwn(result,'uploads')
        ||!Array.isArray(result.uploads)||result.uploads.length>maxCount){
        throw Error('未提交'+noun+'列表无效');
      }
      const items=result.uploads.map(parseStatus);
      if(new Set(items.map(item=>item.upload_id)).size!==items.length
        ||items.reduce((sum,item)=>sum+item.bytes,0)>maxTotal){
        throw Error('未提交'+noun+'列表无效');
      }
      view.items=items;
      view.message=items.length?'':'没有未提交的图片';
    }catch(error){
      if(recoveryLive(view)){
        view.items=[];
        view.message='无法读取未提交'+noun+'，请手动刷新。';
      }
    }finally{
      if(recoveryLive(view)){view.busy=false;onChange();}
    }
  }
  function adoptionBlocked(item){
    return !canUpload(state)||state.busy.has('action')||state.pendingSubmissions.get(item.session_id)?.hasUploads;
  }
  function recoveryLocked(item){
    const pending=state.pendingSubmissions.get(item.session_id);
    return item.state==='submitting'||(pending?.hasUploads
      &&(pending.params[sourceKey]??[]).some(source=>source.upload_id===item.upload_id));
  }
  function dropRecoveryItem(view,item){
    view.items=view.items.filter(row=>row.upload_id!==item.upload_id);
  }
  async function recoverReady(view,item,pathCount){
    if(!recoveryLive(view)||view.busy||!view.items.includes(item)||recoveryLocked(item)||item.state!=='ready'
      ||item.session_id!==view.ctx.session_id||entries.has(item.upload_id)||adoptionBlocked(item))return;
    const entry={id:item.upload_id,ctx:view.ctx,connection:view.connection,size:item.bytes,
      digest:item.sha256,...fromStatus(item),name:recoveredName(item),
      phase:'ready',file:null,bytes:null,running:false,began:true,beginConfirmed:true,locallyInitiated:false};
    view.busy=true;
    view.message='正在核对'+thing+'…';
    onChange();
    try{
      if(!fitsDraft(pathCount(),1,item.bytes))throw Error(countError);
      const status=checkedStatus(await request(entry,'status'),entry);
      if(!recoveryLive(view)||adoptionBlocked(item)||recoveryLocked(item)||entries.has(item.upload_id))return;
      if(status.state!=='ready')throw Error(noun+'已不再就绪，请刷新列表。');
      if(!fitsDraft(pathCount(),1,item.bytes))throw Error(countError);
      applyReadyStatus(entry,status);
      entry.message=original+'已就绪 · '+readyDescription(status)+' · 等待发送';
      entries.set(entry.id,entry);
      dropRecoveryItem(view,item);
      view.message='已加入当前草稿。';
    }catch(error){
      if(recoveryLive(view))view.message=error?.data?uploadError(error):String(error.message??error);
    }finally{
      if(recoveryLive(view)){view.busy=false;onChange();}
    }
  }
  async function discardRecovery(view,item){
    if(!recoveryLive(view)||view.busy||!view.items.includes(item)||recoveryLocked(item)||entries.has(item.upload_id))return;
    view.busy=true;
    view.message='正在移除临时'+noun+'…';
    onChange();
    try{
      const result=await rpc.call(prefix+'cancel',{session_id:item.session_id,upload_id:item.upload_id});
      if(!recoveryLive(view))return;
      if(!result||Object.keys(result).length!==2||typeof result.cancelled!=='boolean'
        ||!['cancelled','submitting','unavailable'].includes(result.state)
        ||result.cancelled!==(result.state==='cancelled')){
        throw Error('取消响应无效');
      }
      if(result.state==='submitting'){
        item.state='submitting';
        view.message=noun+'正在提交，请查看对应会话记录。';
      }else{
        parked.delete(item.upload_id);
        dropRecoveryItem(view,item);
        view.message=result.cancelled?'已移除临时'+noun+'。':removed;
      }
    }catch(error){
      if(recoveryLive(view))view.message=uploadError(error);
    }finally{
      if(recoveryLive(view)){view.busy=false;onChange();}
    }
  }
  function recoveryRows(doc,pathCount=()=>0){
    const view=recovery;
    if(!view||!recoveryLive(view))return [];
    return view.items.map(item=>{
      const currentSession=item.session_id===view.ctx.session_id;
      const inDraft=entries.has(item.upload_id);
      const locked=recoveryLocked(item);
      const row=el(doc,'li',policy.rowClass);
      const title=state.sessions.find(session=>session.id===item.session_id)?.title;
      const sessionLabel=currentSession?'当前会话':'其他会话 · '+clipped(title||item.session_id,160);
      const progress=item.state==='ready'?'已就绪 · '+readyDescription(item)
        :item.state==='validating'?'正在验证 · 已接收 '+item.received+' / '+item.bytes+' 字节'
        :'已接收 '+item.received+' / '+item.bytes+' 字节';
      row.append(el(doc,'strong','',sessionLabel),
        el(doc,'span','hint',locked?'正在提交或等待核对，请查看会话记录。'
          :inDraft?'已在当前草稿中':progress+' · 约 '+Math.ceil(item.expires_in_ms/1000)+' 秒后过期'));
      const addButton=(text,handler,disabled=false)=>{
        const button=el(doc,'button','',text);
        button.type='button';button.disabled=view.busy||disabled;
        button.onclick=handler;row.append(button);
      };
      if(!locked&&!inDraft){
        if(currentSession&&item.state==='ready'){
          addButton('加入当前草稿',()=>recoverReady(view,item,pathCount),adoptionBlocked(item));
        }
        addButton('丢弃临时'+noun,()=>discardRecovery(view,item));
      }
      return row;
    });
  }

  function rows(doc){
    return [...entries.values()].filter(live).map(entry=>{
      const row=el(doc,'li',policy.rowClass);
      const locked=pinned(entry)||state.busy.has('action');
      row.append(el(doc,'strong','',clipped(entry.name,160)),
        el(doc,'span','hint',locked?'等待核对发送结果':entry.message));
      if(entry.phase==='error'){
        const retry=el(doc,'button','','核对并继续');retry.type='button';retry.disabled=locked||entry.running;
        retry.onclick=()=>transfer(entry,true);row.append(retry);
      }
      const remove=el(doc,'button','','移除');remove.type='button';remove.disabled=locked;
      remove.onclick=()=>{if(!pinned(entry)&&!state.busy.has('action')){discard(entry,false,true);onChange();}};
      row.append(remove);
      return row;
    });
  }
  return {select,rows,readySources,readyMetadata,accept,reject,clear,sync,refreshRecovery,closeRecovery,recoveryInfo,recoveryRows,hasDraft:()=>entries.size>0,hasIncomplete:()=>[...entries.values()].some(entry=>entry.phase!=='ready')};
}
