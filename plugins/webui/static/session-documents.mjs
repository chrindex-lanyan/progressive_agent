import {activeSession,context,current,operationId} from './state.mjs';
import {sha256} from './sha256.mjs';
import {el} from './renderers/safe.mjs';
import {validInputDocuments} from './document-uploads.mjs';
import {uploadId} from './upload-drafts.mjs';
import {inputDocumentPreviewFormats} from './artifacts.mjs';

const METHOD='session.input.documents.page', PAGE_SIZE=32;
const closed=(value,fields)=>value&&typeof value==='object'&&!Array.isArray(value)
  &&Object.keys(value).length===fields.length&&fields.every(field=>Object.hasOwn(value,field));
const cursor=value=>typeof value==='string'&&value.length>0&&value.length<=1024
  &&new TextEncoder().encode(value).length<=1024;
const key=(input,document)=>input+':'+document;

function checkedPage(result,requested){
  if(!closed(result,['items','next_cursor'])||!Array.isArray(result.items)||result.items.length>PAGE_SIZE
    ||(result.next_cursor!==null&&(!cursor(result.next_cursor)||result.next_cursor===requested||!result.items.length))
    ||!result.items.every(item=>closed(item,['input_id','operation_id','consumed_by','document'])
      &&uploadId(item.input_id)&&uploadId(item.operation_id)&&(item.consumed_by===null||uploadId(item.consumed_by))
      &&validInputDocuments([item.document]))
    ||new Set(result.items.map(item=>item.document.document_id)).size!==result.items.length){
    throw Error('会话文档列表无效');
  }
  return result;
}

const GRANT='session.document_grant', ASSETS='session.asset_grant', CHUNK=49152, MAX_BYTES=8*1024*1024;
const CROSS='workbench.asset_grant';
const textOriginal=item=>item?.source?.kind==='tool_artifact'&&item.media_type==='text/plain; charset=utf-8';
const modelRead=grant=>grant?.lifetime==='model_read_once';
const crossGrant=grant=>grant?.lifetime==='login_once'||modelRead(grant);
function grantCall(rpc,grant,operation,params,workspace){
  if(crossGrant(grant))return rpc.host(CROSS+'.'+operation,{workspace_id:workspace,...params});
  return rpc.call((grant.source?ASSETS:GRANT)+'.'+operation,params);
}
const GRANT_FIELDS=['grant_id','source_session_id','consumer_session_id','document_id','format','reference','created_at'];
const FORMATS=new Set(['pdf','docx','xlsx','pptx']);
function validGrant(grant){
  return closed(grant,GRANT_FIELDS)
    &&['grant_id','source_session_id','consumer_session_id','document_id'].every(field=>uploadId(grant[field]))
    &&grant.source_session_id!==grant.consumer_session_id&&FORMATS.has(grant.format)
    &&closed(grant.reference,['sha256','bytes'])&&typeof grant.reference.sha256==='string'
    &&/^[0-9a-f]{64}$/.test(grant.reference.sha256)&&Number.isSafeInteger(grant.reference.bytes)
    &&grant.reference.bytes>0&&grant.reference.bytes<=MAX_BYTES
    &&typeof grant.created_at==='string'&&Number.isFinite(Date.parse(grant.created_at));
}
const ASSET_FIELDS=['grant_id','source_session_id','consumer_session_id','source','media_type','reference','created_at'];
function validAsset(item){
  const source=item?.source,ref=item?.reference;
  const document=closed(source,['kind','document_id'])&&source.kind==='input_document'&&uploadId(source.document_id);
  const indexed=closed(source,['kind','source_id','ordinal'])&&['input_image','tool_artifact'].includes(source.kind)
    &&uploadId(source.source_id)&&Number.isInteger(source.ordinal)&&source.ordinal>=0&&source.ordinal<128;
  return (document||indexed)
    &&typeof item.media_type==='string'&&item.media_type.length<=128&&closed(ref,['sha256','bytes'])
    &&typeof ref.sha256==='string'&&/^[0-9a-f]{64}$/.test(ref.sha256)&&Number.isSafeInteger(ref.bytes)&&ref.bytes>=0&&ref.bytes<=16*1024*1024;
}
function validAssetGrant(grant,cross=false,withStatus=false,includeModel=false){
  const downloadStatus=withStatus&&!modelRead(grant);
  const fields=cross?[...ASSET_FIELDS,'source_workspace_id','consumer_workspace_id','lifetime',...(downloadStatus?['can_start']:[])]:ASSET_FIELDS;
  return closed(grant,fields)&&(!modelRead(grant)||(includeModel&&textOriginal(grant)))
    &&(!downloadStatus||typeof grant.can_start==='boolean')&&(!cross||(crossGrant(grant)&&uploadId(grant.source_workspace_id)&&uploadId(grant.consumer_workspace_id)
    &&grant.source_workspace_id!==grant.consumer_workspace_id))&&['grant_id','source_session_id','consumer_session_id'].every(key=>uploadId(grant[key]))
    &&(cross||grant.source_session_id!==grant.consumer_session_id)&&validAsset(grant)&&(cross||grant.source.kind!=='input_document')&&typeof grant.created_at==='string'&&Number.isFinite(Date.parse(grant.created_at));
}
function checkedGrants(result,session,asset=false,workspace=null,withStatus=false,includeModel=false){
  if(!closed(result,['grants'])||!Array.isArray(result.grants)||!result.grants.every(grant=>(asset?validAssetGrant(grant,workspace!==null,withStatus,includeModel):validGrant(grant))
    &&((grant.source_session_id===session&&(!workspace||grant.source_workspace_id===workspace))||(grant.consumer_session_id===session&&(!workspace||grant.consumer_workspace_id===workspace))))
    ||new Set(result.grants.map(grant=>grant.grant_id)).size!==result.grants.length)throw Error('授权列表无效');
  return result.grants;
}
const sameSource=(a,b)=>a?.kind===b?.kind&&a?.source_id===b?.source_id&&a?.ordinal===b?.ordinal&&a?.document_id===b?.document_id;
const sameGrant=(a,b)=>a&&b&&a.grant_id===b.grant_id&&a.source_session_id===b.source_session_id
  &&a.consumer_session_id===b.consumer_session_id&&a.document_id===b.document_id&&a.format===b.format&&a.created_at===b.created_at
  &&a.lifetime===b.lifetime&&a.source_workspace_id===b.source_workspace_id&&a.consumer_workspace_id===b.consumer_workspace_id
  &&a.media_type===b.media_type&&sameSource(a.source,b.source)&&a.reference.sha256===b.reference.sha256&&a.reference.bytes===b.reference.bytes;
const label=item=>item.source?.kind==='input_document'?'上传原件 · '+item.media_type+' · '+item.source.document_id
  :item.source?(item.source.kind==='input_image'?'原图':'工具成果')+' '+(item.source.ordinal+1)+' · '+item.media_type+' · '+item.source.source_id
  :item.format.toUpperCase()+' · '+item.document_id;
const sourceKey=item=>item.source?[item.source.kind,item.source.source_id,item.source.ordinal].join(':'):item.document.document_id;
const extension=mime=>({'image/png':'png','image/jpeg':'jpg','image/webp':'webp','text/plain; charset=utf-8':'txt','application/pdf':'pdf',
  'application/vnd.openxmlformats-officedocument.wordprocessingml.document':'docx','application/vnd.openxmlformats-officedocument.spreadsheetml.sheet':'xlsx',
  'application/vnd.openxmlformats-officedocument.presentationml.presentation':'pptx'}[mime]??'bin');

async function readGrant(rpc,session,grant,isCurrent,workspace){
  const bytes=new Uint8Array(grant.reference.bytes);
  let offset=0,downloadId=null;
  for(let page=0;!downloadId||offset<bytes.length;page++){
    if(!isCurrent())return null;
    if(page===4096)throw Error('文档分页超过上限');
    const part=await grantCall(rpc,grant,'read',{session_id:session,grant_id:grant.grant_id,offset,limit:CHUNK,
      ...(downloadId?{download_id:downloadId}:{})},workspace);
    if(!isCurrent())return null;
    if(!closed(part,['data_base64','next_offset','eof','bytes','download_id'])||part.bytes!==bytes.length
      ||!uploadId(part.download_id)||(downloadId&&part.download_id!==downloadId)
      ||!Number.isSafeInteger(part.next_offset)||(bytes.length?part.next_offset<=offset:part.next_offset!==0)||part.next_offset>bytes.length
      ||part.next_offset-offset>CHUNK||part.eof!==(part.next_offset===bytes.length)
      ||typeof part.data_base64!=='string'||part.data_base64.length!==4*Math.ceil((part.next_offset-offset)/3)){
      throw Error('文档分块元数据无效');
    }
    const raw=atob(part.data_base64);
    if(raw.length!==part.next_offset-offset||btoa(raw)!==part.data_base64)throw Error('文档分块编码无效');
    for(let i=0;i<raw.length;i++)bytes[offset+i]=raw.charCodeAt(i);
    offset=part.next_offset;downloadId=part.download_id;
  }
  const hash=await sha256(bytes,{isCurrent});
  if(!isCurrent())return null;
  if(hash!==grant.reference.sha256)throw Error('文档 SHA-256 校验失败');
  return bytes;
}

export function createSessionDocuments(state,{rpc,documentNodes,onChange=()=>{},onClose=()=>{},urlApi=globalThis.URL}){
  let view=null, rendered='';
  const available=()=>state.authenticated&&!!state.session&&state.capabilities.has(METHOD)
    &&state.data?.metadata?.lifecycle!=='deleted';
  const grantAvailable=()=>state.authenticated&&activeSession(state)&&(state.capabilities.has(GRANT)||state.capabilities.has(ASSETS));
  const live=entry=>view===entry&&current(state,entry.ctx)&&state.connectionEpoch===entry.connection
    &&state.workspaceId===entry.workspace&&(available()||grantAvailable());
  const grantLive=entry=>live(entry)&&grantAvailable();
  const crossAvailable=()=>state.workbench&&state.hostCapabilities?.has(CROSS)&&!!state.workspaceId;
  const crossModelAvailable=()=>crossAvailable()&&state.hostCapabilities.has(CROSS+'.model_text');
  function sourceTool(item){
    const id=item.source?.source_id;
    const record=state.messages.get(id)??state.timeline.older?.messages.get(id);
    const display=record?.type==='tool.result'?record.artifact_display:null;
    return display?.version===1?display.tool:null;
  }
  function crossModelItem(item){
    if(!crossModelAvailable()||!textOriginal(item))return false;
    const tool=sourceTool(item);
    return !tool||tool==='file.read';
  }
  function release(entry){
    if(entry.prepared?.url)urlApi.revokeObjectURL(entry.prepared.url);
    entry.prepared=null;
  }
  function clear(){if(view)release(view);view=null;rendered='';}
  function sync(){if(view&&(!live(view)||view.grantEnabled!==grantAvailable()))clear();}
  function change(entry){entry.revision++;onChange();}
  async function grantAction(entry,run,success,failure='无法完成授权操作，请刷新列表或手动重试。'){
    if(!grantLive(entry)||entry.grantBusy)return;
    const revision=entry.grantRevision;
    const isCurrent=()=>grantLive(entry)&&entry.grantRevision===revision;
    entry.grantBusy=true;entry.grantStatus='正在处理授权…';change(entry);
    try{
      await run(isCurrent);
      if(isCurrent())entry.grantStatus=success;
    }catch{
      if(isCurrent()){release(entry);entry.grantStatus=failure;}
    }finally{
      if(grantLive(entry)){
        entry.grantBusy=false;
        if(entry.refreshPending){entry.refreshPending=false;void refreshGrants(entry);}
        else change(entry);
      }
    }
  }
  async function readGrants(session){
    const methods=[GRANT,ASSETS].filter(method=>state.capabilities.has(method));
    const calls=methods.map(async method=>checkedGrants(await rpc.call(method+'.list',{session_id:session}),session,method===ASSETS));
    if(crossAvailable()){
      const workspace=state.workspaceId, withStatus=state.hostCapabilities.has(CROSS+'.download_status');
      const includeModel=crossModelAvailable();
      calls.push(rpc.host(CROSS+'.list',{workspace_id:workspace,session_id:session,
        ...(withStatus?{with_download_status:true}:{}),...(includeModel?{include_model:true}:{})})
        .then(result=>checkedGrants(result,session,true,workspace,withStatus,includeModel)));
    }
    const groups=await Promise.all(calls);
    return groups.flat();
  }
  async function loadAssets(entry,next=false){
    if(!grantLive(entry)||!state.capabilities.has(ASSETS)||entry.grantBusy||(next&&!entry.assetNext))return;
    return grantAction(entry,async isCurrent=>{
      const requested=next?entry.assetNext:null;
      const page=await rpc.call(ASSETS+'.sources',{session_id:entry.ctx.session_id,...(requested?{cursor:requested}:{})});
      if(!closed(page,['items','next_cursor'])||!Array.isArray(page.items)||page.items.length>16
        ||!page.items.every(item=>closed(item,['source','reference','media_type'])&&validAsset(item))
        ||(page.next_cursor!==null&&(!/^[1-9][0-9]{0,18}$/.test(page.next_cursor)||page.next_cursor===requested)))throw Error('来源页无效');
      if(isCurrent()){entry.assets=page.items;entry.assetNext=page.next_cursor;entry.grantItem=null;}
    },'已读取原图与工具成果。');
  }
  function replaceGrants(entry,grants){
    entry.grants=grants;
    if(!entry.prepared)return;
    const verified=grants.find(row=>sameGrant(row,entry.prepared.grant));
    if(verified)entry.prepared.grant=verified;
    else release(entry);
  }
  async function refreshGrants(entry){
    if(!grantLive(entry)||entry.grantBusy)return;
    return grantAction(entry,async isCurrent=>{
      const grants=await readGrants(entry.ctx.session_id);
      if(isCurrent())replaceGrants(entry,grants);
    },'授权列表已刷新。');
  }
  async function createGrant(entry,item,forModel=false){
    if(!grantLive(entry)||entry.grantBusy||!(entry.items.includes(item)||entry.assets?.includes(item))||item.consumed_by===null)return;
    const consumer=entry.recipient.trim().toLowerCase(), source=entry.ctx.session_id;
    if(forModel&&(!entry.crossWorkspace||!crossModelItem(item)))return;
    const targetWorkspace=entry.crossWorkspace?entry.targetWorkspace.trim().toLowerCase():null;
    if(entry.crossWorkspace&&(!crossAvailable()||!uploadId(targetWorkspace)||targetWorkspace===entry.workspace)){entry.grantStatus='请输入另一已登记工作区的 UUID。';change(entry);return;}
    if(!uploadId(consumer)||(!entry.crossWorkspace&&consumer===source)){entry.grantStatus='请输入另一活动会话的 UUID。';change(entry);return;}
    return grantAction(entry,async isCurrent=>{
      const document=item.document;
      const selected=item.source??{kind:'input_document',document_id:document.document_id};
      const reference=item.source?item.reference:document.asset;
      const params={source_session_id:source,consumer_session_id:consumer,
        ...(item.source||targetWorkspace?{source:selected,expected_sha256:reference.sha256}:{document_id:document.document_id})};
      const result=targetWorkspace?await rpc.host(CROSS+(forModel?'.model_create':'.create'),{...params,source_workspace_id:entry.workspace,consumer_workspace_id:targetWorkspace,
        confirmed:true,operation_id:forModel?(entry.modelConfirmationId??=operationId()):entry.confirmationId}):await rpc.call((item.source?ASSETS:GRANT)+'.create',params);
      if(!grantLive(entry))return;
      const grant=result?.grant;
      const matches=item.source||targetWorkspace?validAssetGrant(grant,!!targetWorkspace,false,forModel)&&sameSource(grant.source,selected)
        &&(!targetWorkspace||(grant.source_workspace_id===entry.workspace&&grant.consumer_workspace_id===targetWorkspace
          &&grant.lifetime===(forModel?'model_read_once':'login_once')&&(!forModel||grant.grant_id===entry.modelConfirmationId)))
        &&grant.media_type===(item.source?item.media_type:document.media_type)
        :validGrant(grant)&&grant.document_id===document.document_id&&grant.format===document.format;
      if(!closed(result,['grant'])||!matches||grant.source_session_id!==source||grant.consumer_session_id!==consumer
        ||grant.reference.sha256!==reference.sha256||grant.reference.bytes!==reference.bytes)throw Error('创建结果不匹配');
      // The subscription may announce our own successful write before the RPC
      // settles. Close the matching draft, but let the refresh own the list.
      if(isCurrent())entry.grants=[...entry.grants.filter(row=>row.grant_id!==grant.grant_id),grant];
      if(entry.grantItem===sourceKey(item)&&entry.recipient.trim().toLowerCase()===consumer){entry.grantItem=null;entry.recipient='';}
    },forModel?'已允许指定会话的主模型分段读取这份文本一次。':'已授予只读下载权限。',
    forModel?'请核对接收工作区和会话，并选择源主会话直接用 file.read 保存的文本。其他工具的成果可授权单次下载。':undefined);
  }
  const modelItem=item=>state.capabilities.has('grant.session_artifacts.selected')&&(item.document?!!item.consumed_by:
    (item.source?.kind==='input_image'&&['image/png','image/jpeg'].includes(item.media_type))
    ||(item.source?.kind==='tool_artifact'&&item.media_type==='text/plain; charset=utf-8'));
  async function allowModel(entry,item){
    if(!grantLive(entry)||entry.grantBusy||!(entry.assets?.includes(item)||entry.items.includes(item))||!modelItem(item))return;
    const consumer=entry.recipient.trim().toLowerCase(),source=entry.ctx.session_id;
    if(!uploadId(consumer)||consumer===source){entry.grantStatus='请输入同一工作区内另一活动会话的 UUID。';change(entry);return;}
    return grantAction(entry,async isCurrent=>{
      const selected=item.document?{source:{kind:'input_document',document_id:item.document.document_id},expected_sha256:item.document.asset.sha256}
        :{source:item.source,expected_sha256:item.reference.sha256};
      const result=await rpc.call('grant.grant',{target:'session_artifacts',scopes:['read'],
        source_session_id:source,consumer_session_id:consumer,selected});
      const grant=result?.grants?.[0];
      if(!uploadId(grant?.grant_id)||grant.source_session_id!==source||grant.consumer_session_id!==consumer
        ||grant.selected?.expected_sha256!==selected.expected_sha256||(item.document
          ?grant.selected?.source?.document_id!==item.document.document_id||grant.selected.format!==item.document.format
          :!sameSource(grant.selected.source,item.source)))throw Error('模型授权不匹配');
      if(isCurrent()){entry.grantItem=null;entry.recipient='';}
    },'已允许接收会话的主模型读取此项。可在接收会话的历史读取授权中撤销。');
  }
  async function revokeGrant(entry,grant){
    if(!grantLive(entry)||entry.grantBusy||!entry.grants.includes(grant))return;
    release(entry);
    return grantAction(entry,async isCurrent=>{
      const result=await grantCall(rpc,grant,'revoke',{session_id:entry.ctx.session_id,grant_id:grant.grant_id},entry.workspace);
      if(!closed(result,['revoked'])||typeof result.revoked!=='boolean')throw Error('撤销结果无效');
      if(isCurrent())entry.grants=entry.grants.filter(row=>row!==grant);
    },modelRead(grant)?'模型读取授权已撤销。':'授权已不可用；已经保存到本地的文件不会被删除。');
  }
  async function prepare(entry,grant){
    if(!grantLive(entry)||entry.grantBusy||!entry.grants.includes(grant)||modelRead(grant)||grant.consumer_session_id!==entry.ctx.session_id)return;
    release(entry);
    return grantAction(entry,async isCurrent=>{
      const bytes=await readGrant(rpc,entry.ctx.session_id,grant,isCurrent,entry.workspace);
      if(bytes&&isCurrent())entry.prepared={grant,url:urlApi.createObjectURL(new Blob([bytes],{type:'application/octet-stream'}))};
    },'内容已校验，可保存到本地。');
  }
  async function save(doc,entry,grant){
    if(!grantLive(entry)||entry.grantBusy||entry.prepared?.grant!==grant)return;
    return grantAction(entry,async isCurrent=>{
      // A separate session may have revoked after the last byte was read.
      const grants=await readGrants(entry.ctx.session_id);
      if(!isCurrent())return;
      replaceGrants(entry,grants);
      if(!entry.prepared)throw Error('授权已变更');
      const link=el(doc,'a');link.href=entry.prepared.url;
      link.download=grant.source?.kind==='input_document'?'shared-document-'+grant.source.document_id+'.'+extension(grant.media_type)
        :grant.source?'shared-'+grant.source.kind+'-'+grant.source.source_id+'-'+(grant.source.ordinal+1)+'.'+extension(grant.media_type)
        :'shared-document-'+grant.document_id+'.'+grant.format;
      doc.body.append(link);
      try{link.click();}finally{link.remove();}
    },'已请求保存到本地。');
  }
  function close(){clear();onChange();onClose();}
  function open(){sync();if(!view)return load();}
  function noteChanged(payload,{participant=false}={}){
    const entry=view,session=payload?.session_id;
    if(!entry||!grantLive(entry)||!uploadId(session)
      ||(session!==entry.ctx.session_id&&(!participant||!entry.grants.some(row=>
        row.source_session_id===session||row.consumer_session_id===session))))return;
    release(entry);entry.grants=[];entry.grantRevision++;
    if(entry.grantBusy){entry.refreshPending=true;change(entry);}
    else void refreshGrants(entry);
  }
  async function load(next=false){
    sync();
    if((!available()&&!grantAvailable())||view?.busy)return;
    const pageCursor=next?view?.next:null;
    if(next&&!pageCursor)return;
    if(!view)view={ctx:context(state),connection:state.connectionEpoch,workspace:state.workspaceId,
      items:[],assets:null,assetNext:null,next:null,busy:false,error:false,revision:0,grantEnabled:grantAvailable(),grants:[],grantBusy:false,
      grantStatus:'',grantItem:null,recipient:'',prepared:null,grantRevision:0,refreshPending:false};
    const entry=view;
    if(!available()){change(entry);return;}
    entry.busy=true;entry.error=false;change(entry);
    try{
      const result=checkedPage(await rpc.call(METHOD,{session_id:entry.ctx.session_id,limit:PAGE_SIZE,
        ...(pageCursor?{cursor:pageCursor}:{})}),pageCursor);
      if(!live(entry))return;
      entry.items=result.items;entry.next=result.next_cursor;
    }catch{
      if(live(entry))entry.error=true;
    }finally{
      if(live(entry)){entry.busy=false;entry.revision++;onChange();}
    }
  }
  function render(doc,host,transcript){
    sync();
    const documents=available(), grants=grantAvailable(), shown=documents||grants, entry=view;
    host.hidden=!shown;
    if(!shown){host.replaceChildren();rendered='';return;}
    const displayed=new Set([...transcript.querySelectorAll('.input-document[data-document-id]')].map(node=>
      key(node.closest('[data-event-id]')?.dataset.eventId,node.dataset.documentId)));
    const signature=JSON.stringify([state.epoch,state.connectionEpoch,state.capabilities.has('session.asset'),
      inputDocumentPreviewFormats(state),documents,grants,crossModelAvailable(),entry?.assets?.filter(textOriginal).map(sourceTool),entry?.revision??null,[...displayed]]);
    if(signature===rendered)return;
    rendered=signature;
    const button=(text,action,disabled=false)=>{
      const element=el(doc,'button','',text);
      element.type='button';element.disabled=disabled;element.onclick=action;return element;
    };
    if(!entry){host.replaceChildren(button('会话文档',()=>load()));return;}
    const actions=el(doc,'div','artifact-actions');
    if(documents)actions.append(button('查看最新文档',()=>load(),entry.busy),
      button('下一页',()=>load(true),entry.busy||!entry.next));
    actions.append(button('收起列表',close));
    const items=entry.items.filter(item=>!displayed.has(key(item.input_id,item.document.document_id)));
    const note=entry.busy?'正在读取会话文档…'
      :entry.error?'无法读取会话文档，请手动重试。'
      :!entry.items.length?'此页没有会话文档。'
      :!items.length?'此页文档已在对话记录中显示。':'会话文档 · 已接受的原件';
    const status=el(doc,'p','hint',note);
    status.setAttribute('role','status');
    function sourceControls(item){
      const controls=el(doc,'div','artifact-actions');
      if(entry.grantItem!==sourceKey(item)){
        controls.append(button(modelItem(item)?'选择接收会话与授权用途':'授予只读下载',()=>{
          if(grantLive(entry)&&!entry.grantBusy&&(entry.items.includes(item)||entry.assets?.includes(item))){
            entry.grantItem=sourceKey(item);entry.recipient='';entry.crossWorkspace=false;change(entry);
          }
        },entry.grantBusy));
        if(crossAvailable())controls.append(button(crossModelItem(item)?'选择跨工作区授权用途':'授予另一工作区单次下载',()=>{
          entry.grantItem=sourceKey(item);entry.recipient='';entry.targetWorkspace='';entry.crossWorkspace=true;entry.confirmationId=operationId();entry.modelConfirmationId=null;change(entry);
        },entry.grantBusy));
      }else{
        if(entry.crossWorkspace){
          const work=el(doc,'input');work.type='text';work.value=entry.targetWorkspace;work.maxLength=80;work.placeholder='接收工作区 UUID';
          work.setAttribute('aria-label','接收工作区 UUID');work.disabled=entry.grantBusy;work.oninput=()=>{entry.targetWorkspace=work.value;};
          controls.append(el(doc,'p','hint',crossModelItem(item)
            ?'模型读取仅适用于源主会话直接用 file.read 保存的文本。确认后，接收主模型可分段读完一次，可在共享授权中撤销。'
            :'本次登录限一次下载。请核对接收工作区和会话，退出登录后授权失效。'),work);
        }
        const input=el(doc,'input');input.type='text';input.maxLength=80;input.value=entry.recipient;
        input.placeholder='接收会话 UUID';input.setAttribute('aria-label','接收会话 UUID');input.disabled=entry.grantBusy;
        input.oninput=()=>{entry.recipient=input.value;};
        const canShareWithModel = !entry.crossWorkspace && modelItem(item);
        const downloadLabel = entry.crossWorkspace ? '确认跨工作区单次下载' : canShareWithModel ? '仅授权下载' : '确认授权';
        controls.append(input,button(downloadLabel,()=>createGrant(entry,item),entry.grantBusy));
        if(canShareWithModel)controls.append(button('允许接收会话的主模型读取此项',()=>allowModel(entry,item),entry.grantBusy));
        if(entry.crossWorkspace&&crossModelItem(item))controls.append(
          button('允许另一工作区主模型读取此文本一次',()=>createGrant(entry,item,true),entry.grantBusy));
        controls.append(
          button('取消授权编辑',()=>{entry.grantItem=null;entry.recipient='';change(entry);},entry.grantBusy));
      }
      return controls;
    }
    const rows=(documents?entry.items:[]).flatMap(item=>{
      const visible=items.includes(item), mayGrant=grants&&state.capabilities.has(GRANT)&&item.consumed_by!==null;
      if(!visible&&!mayGrant)return [];
      const nodes=visible?documentNodes(doc,[item.document]):[el(doc,'div','hint',
        item.document.format.toUpperCase()+' · 对话记录中的原件 · '+item.document.document_id)];
      for(const node of nodes){
        if(visible)node.append(el(doc,'p','hint',item.consumed_by===null?'待处理输入':'已纳入运行'));
        if(mayGrant)node.append(sourceControls(item));
      }
      return nodes;
    });
    const grantPanel=el(doc,'section','');
    if(grants){
      grantPanel.append(el(doc,'p','hint',crossAvailable()
        ?'可授权活动会话只读下载并随时撤销。跨工作区下载限本次登录领取一次。下载授权不会自动提供给模型，也不会被继承。'
        :'可授权同一工作区的另一活动会话只读下载并随时撤销。下载授权不会自动提供给模型，也不会被继承。'));
      grantPanel.append(button(state.capabilities.has(ASSETS)?'查看共享授权':'查看文档授权',()=>refreshGrants(entry),entry.grantBusy));
      if(state.capabilities.has(ASSETS)){
        grantPanel.append(button('查看可共享原图和工具成果',()=>loadAssets(entry),entry.grantBusy));
        if(entry.assetNext)grantPanel.append(button('下一页原图和成果',()=>loadAssets(entry,true),entry.grantBusy));
        if(entry.assets?.length===0)grantPanel.append(el(doc,'p','hint','此页没有可共享的原图或工具成果。'));
        for(const item of entry.assets??[]){
          const row=el(doc,'div','');row.append(el(doc,'p','hint',label(item)+' · '+item.reference.bytes+' 字节'),sourceControls(item));grantPanel.append(row);
        }
      }
      const grantStatus=el(doc,'p','hint',entry.grantStatus);grantStatus.setAttribute('role','status');grantPanel.append(grantStatus);
      for(const grant of entry.grants){
        const incoming=grant.consumer_session_id===entry.ctx.session_id&&(!crossGrant(grant)||grant.consumer_workspace_id===entry.workspace);
        const row=el(doc,'div','artifact-actions');
        row.append(el(doc,'span','hint',label(grant)+' · '
           +(incoming?'来自 '+grant.source_session_id:'授予 '+grant.consumer_session_id)+' · '+grant.reference.bytes+' 字节'
          +(crossGrant(grant)?' · 工作区 '+(incoming?grant.source_workspace_id:grant.consumer_workspace_id)+(modelRead(grant)?' · 主模型单次文本读取':' · 本次登录单次下载'):'')
          +(grant.can_start===false?' · 已领取，无法重新开始下载':'')));
        if(incoming&&entry.prepared?.grant===grant)row.append(button('保存到本地',()=>save(doc,entry,grant),entry.grantBusy));
        else if(incoming&&!modelRead(grant)&&grant.can_start!==false)row.append(button('准备下载',()=>prepare(entry,grant),entry.grantBusy));
        row.append(button('撤销授权',()=>revokeGrant(entry,grant),entry.grantBusy));grantPanel.append(row);
      }
    }
    host.replaceChildren(actions,...(grants?[grantPanel]:[]),...(documents?[status,...rows]:[]));
  }
  return {open,load,close,clear,sync,render,noteChanged};
}
