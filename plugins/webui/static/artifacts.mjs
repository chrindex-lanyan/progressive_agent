import {context,current,operationId,activeSession} from './state.mjs';
import {el,filePreview,clipped} from './renderers/safe.mjs';
import {collectArchive} from './exports.mjs';
import {sha256} from './sha256.mjs';
import {validInputDocuments} from './document-uploads.mjs';
import {uploadId} from './upload-drafts.mjs';

const tools=new Map([['file.read','已保存的文件片段'],['command.execute','已保存的命令输出'],['document.inspect','文档原件'],['document.write','已生成的文档']]);
const formats=new Map([
  ['text/plain; charset=utf-8','文本'],['application/pdf','PDF'],
  ['application/vnd.openxmlformats-officedocument.wordprocessingml.document','DOCX'],
  ['application/vnd.openxmlformats-officedocument.spreadsheetml.sheet','XLSX'],
  ['application/vnd.openxmlformats-officedocument.presentationml.presentation','PPTX'],
  ['application/octet-stream','文件'],
]);
export function artifactDeliveryAvailable(state){
  return state.capabilities.has('session.transcript.artifacts')&&state.capabilities.has('session.asset');
}
function validArtifact(item){
  return item&&Number.isSafeInteger(item.artifact_index)&&item.artifact_index>=0&&item.artifact_index<128
    &&Number.isSafeInteger(item.asset?.bytes)&&item.asset.bytes>=0&&item.asset.bytes<=16*1024*1024
    &&/^[0-9a-f]{64}$/.test(item.asset?.sha256??'')&&formats.has(item.media_type)
    &&typeof item.filename==='string'&&/^[a-z0-9][a-z0-9._-]{0,179}$/.test(item.filename)
    &&/\.(txt|pdf|docx|xlsx|pptx|bin)$/.test(item.filename);
}
const PREVIEW_SOURCE_MAX=8*1024*1024, PNG_MAX=512*1024, PREVIEW_PAGE_MAX=1000;
const SHA256=/^[0-9a-f]{64}$/;
const UUID=/^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/;
const PDF_PREVIEW_METHOD='session.artifact.preview';
const OFFICE_PREVIEW_METHOD='session.artifact.office_preview';
const INPUT_PREVIEW_METHOD='session.input.documents.preview';
const INPUT_PDF_FORMATS=Object.freeze(['pdf']);
const INPUT_OFFICE_FORMATS=Object.freeze(['pdf','docx','xlsx','pptx']);
const NO_INPUT_FORMATS=Object.freeze([]);
const OFFICE_FORMATS=new Set(['DOCX','XLSX','PPTX']);
function documentFormat(mediaType){
  const format=formats.get(mediaType);
  return format==='PDF'||OFFICE_FORMATS.has(format)?format:null;
}
function previewSetup(format){
  return '如需内置预览，请在部署预览插件的 Linux 主机进入发布包或源码目录，执行 '
    +'python3 scripts/setup_documents.py '+(format==='PDF'?'pdf':'office')+'，查看所需组件后再确认安装。';
}

const CANCEL_METHOD='session.artifact.preview.cancel';
const TERMINAL_PREVIEW_FAILURES=new Set([
  'pdf_preview_busy','pdf_preview_cancelled','pdf_preview_renderer_unavailable','pdf_preview_source_unavailable',
  'pdf_preview_renderer_failed','pdf_preview_invalid_pdf','pdf_preview_page_out_of_range','pdf_preview_limit',
  'pdf_preview_renderer_version_mismatch','pdf_preview_source_mismatch',
  'office_preview_source_mismatch','office_preview_invalid_office','office_preview_active_document',
  'office_preview_limit','office_preview_cancelled','office_preview_converter_unavailable',
  'office_preview_converter_version_mismatch','office_preview_converter_failed',
]);
const PREVIEW_FIELDS=['preview_id','session_id','source_sha256','page',
  'pages','mime','width','height','bytes','sha256','data_base64'];
const PNG_HEADER=[137,80,78,71,13,10,26,10,0,0,0,13,73,72,68,82];
const PNG_END=[0,0,0,0,73,69,78,68,174,66,96,130];

function hasArtifactPreview(state,office){
  return ['session.transcript.artifacts',PDF_PREVIEW_METHOD,CANCEL_METHOD].every(cap=>state.capabilities.has(cap))
    &&(!office||state.capabilities.has(OFFICE_PREVIEW_METHOD));
}
export function artifactPreviewAvailable(state,office=false){
  return state.authenticated&&activeSession(state)&&hasArtifactPreview(state,office);
}

export function inputDocumentPreviewFormats(state){
  return state.authenticated&&activeSession(state)?advertisedDocumentFormats(state):NO_INPUT_FORMATS;
}
function advertisedDocumentFormats(state){
  if(!state.capabilities.has(INPUT_PREVIEW_METHOD)||!state.capabilities.has(CANCEL_METHOD))return NO_INPUT_FORMATS;
  const contract=state.info?.input_document_preview;
  if(!contract||Array.isArray(contract)||typeof contract!=='object'||Object.keys(contract).length!==2
    ||!Object.hasOwn(contract,'version')||contract.version!==1
    ||!Object.hasOwn(contract,'formats')||!Array.isArray(contract.formats))return NO_INPUT_FORMATS;
  for(const formats of [INPUT_PDF_FORMATS,INPUT_OFFICE_FORMATS]){
    if(contract.formats.length===formats.length&&formats.every((format,index)=>contract.formats[index]===format))return formats;
  }
  return NO_INPUT_FORMATS;
}

const positive=(value,max)=>Number.isSafeInteger(value)&&value>0&&value<=max;
const hasBytes=(bytes,pattern,offset=0)=>pattern.every((value,index)=>bytes[offset+index]===value);

async function previewBytes(result,request,identity,pages,isCurrent){
  const fields=[...PREVIEW_FIELDS,...Object.keys(identity)];
  if(!result||typeof result!=='object'||Array.isArray(result)
    ||Object.keys(result).length!==fields.length||!fields.every(key=>Object.hasOwn(result,key))
    ||result.preview_id!==request.preview_id||result.session_id!==request.session_id
    ||!Object.entries(identity).every(([key,value])=>result[key]===value)
    ||result.source_sha256!==request.expected_sha256||result.page!==request.page
    ||!positive(result.pages,PREVIEW_PAGE_MAX)||result.pages<request.page||(pages!==null&&result.pages!==pages)
    ||result.mime!=='image/png'||!positive(result.width,1600)||!positive(result.height,1600)
    ||result.width*result.height>1500000||!positive(result.bytes,PNG_MAX)
    ||typeof result.sha256!=='string'||!SHA256.test(result.sha256)
    ||typeof result.data_base64!=='string'||result.data_base64.length!==4*Math.ceil(result.bytes/3)){
    throw Error('预览响应不匹配');
  }
  const raw=atob(result.data_base64);
  if(raw.length!==result.bytes||btoa(raw)!==result.data_base64)throw Error('预览数据长度或编码不正确');
  const bytes=Uint8Array.from(raw,char=>char.charCodeAt(0));
  if(bytes.length<45||!hasBytes(bytes,PNG_HEADER)||!hasBytes(bytes,PNG_END,bytes.length-PNG_END.length)){
    throw Error('预览图片格式不正确');
  }
  const view=new DataView(bytes.buffer);
  if(view.getUint32(16)!==result.width||view.getUint32(20)!==result.height)throw Error('预览图片尺寸不匹配');
  const digest=await sha256(bytes,{isCurrent});
  if(digest===null||!isCurrent())return null;
  if(digest!==result.sha256)throw Error('预览图片校验失败');
  return bytes;
}

function previewFailure(error,format){
  switch(error?.data?.code){
    case 'pdf_preview_busy':return '预览服务正忙，请稍后手动重试。';
    case 'office_preview_timeout':
    case 'pdf_preview_timeout':return '预览超时，请重试或下载文件。';
    case 'office_preview_cancelled':
    case 'pdf_preview_cancelled':return '预览已取消。';
    case 'office_preview_converter_unavailable':
    case 'office_preview_converter_version_mismatch':
    case 'pdf_preview_renderer_version_mismatch':
    case 'pdf_preview_renderer_unavailable':return '当前无法预览 '+format+'。'+previewSetup(format);
    case 'office_preview_source_mismatch':
    case 'pdf_preview_source_unavailable':return '这份 '+format+' 已无法预览。';
    case 'pdf_preview_page_out_of_range':return '所选页码超出 '+format+' 范围。';
    case 'pdf_preview_invalid_pdf':return '这份 PDF 无法生成页面预览。';
    case 'office_preview_invalid_office':
    case 'office_preview_active_document':return '这份 '+format+' 无法生成页面预览。';
    case 'office_preview_limit':return '文档超出预览范围，请下载文件查看。';
    default:return '无法显示 '+format+' 预览，请重试或下载文件。';
  }
}

function createPagePreviewViews(state,{rpc,urlApi}){
  let active=null,cancellation=null;
  function live(view){
    return current(state,view.ctx)&&view.connection===state.connectionEpoch
      &&view.available()&&view.root.isConnected!==false;
  }
  function releasePage(view){
    if(view.url)urlApi.revokeObjectURL(view.url);
    view.url=null;
    view.image.replaceChildren();
    const request=view.request;
    view.request=null;
    if(request?.sent&&!request.settled){
      // Cancellation is a separate RPC even after losing the view or socket.
      const pending=rpc.call(CANCEL_METHOD,{preview_id:request.params.preview_id},request.timeout).then(result=>{
        if(!result||Object.keys(result).length!==1||!Object.hasOwn(result,'cancelled')||typeof result.cancelled!=='boolean'){
          throw Error('取消响应不匹配');
        }
      }).catch(error=>error);
      cancellation=pending;
      void pending.then(()=>{if(cancellation===pending)cancellation=null;});
    }
  }
  function clear(){
    if(!active)return;
    const view=active;
    active=null;
    releasePage(view);
    view.panel.hidden=true;
    view.open.disabled=false;
  }
  function sync(){if(active&&!live(active))clear();}
  function addArtifact(doc,root,ctx,connection,record,item){
    const format=documentFormat(item.media_type);
    const office=OFFICE_FORMATS.has(format);
    if(!format||!UUID.test(record.event_id??'')
      ||!['document.inspect','document.write'].includes(record.artifact_display.tool))return;
    add(doc,root,ctx,connection,item.asset,{
      format,method:office?OFFICE_PREVIEW_METHOD:PDF_PREVIEW_METHOD,timeout:office?45000:15000,
      identity:{event_id:record.event_id,artifact_index:item.artifact_index},
      supported:()=>hasArtifactPreview(state,office),
    });
  }
  function addDocument(doc,root,ctx,connection,item){
    if(!uploadId(ctx.session_id))return;
    add(doc,root,ctx,connection,item.asset,{
      format:item.format.toUpperCase(),method:INPUT_PREVIEW_METHOD,timeout:45000,
      identity:{document_id:item.document_id},
      supported:()=>advertisedDocumentFormats(state).includes(item.format),
    });
  }
  function add(doc,root,ctx,connection,asset,{format,method,timeout,identity,supported}){
    if(!UUID.test(ctx.session_id??'')||!positive(asset.bytes,PREVIEW_SOURCE_MAX))return;
    if(!supported()){
      if(state.authenticated&&state.capabilities.has('session.asset')){
        const setup=el(doc,'details','hint');
        setup.append(el(doc,'summary','','如何启用内置预览'),el(doc,'p','',previewSetup(format)));
        root.append(setup);
      }
      return;
    }
    const available=()=>state.authenticated&&activeSession(state)&&supported();
    if(!available())return;
    const panel=el(doc,'div','artifact-preview');
    panel.hidden=true;
    const button=(text,handler)=>{
      const control=el(doc,'button','',text);
      control.type='button';
      control.onclick=handler;
      return control;
    };
    const open=button('预览 '+format,()=>show(1));
    const close=button('关闭预览',()=>{
      if(active===view){clear();if(live(view))open.focus();}
    });
    const status=el(doc,'p','hint');
    status.setAttribute('role','status');
    const navigation=el(doc,'div','artifact-actions artifact-preview-navigation');
    navigation.setAttribute('role','group');
    navigation.setAttribute('aria-label',format+' 页面导航');
    const previous=button('上一页',()=>show(view.page-1));
    const next=button('下一页',()=>show(view.page+1));
    const page=el(doc,'input');
    page.type='number';page.min='1';page.step='1';page.setAttribute('aria-label',format+' 页码');
    const go=button('跳转',jump);go.dataset.previewJump='';
    const total=el(doc,'span','hint');
    navigation.append(previous,page,total,go,next);
    page.onkeydown=event=>{
      if(event.key!=='Enter')return;
      event.preventDefault();
      event.stopPropagation();
      if(!event.isComposing&&!event.repeat)return jump();
    };
    function jump(){
      const text=page.value;
      if(!/^[1-9][0-9]{0,3}$/.test(text)||!positive(Number(text),view.pages)){
        status.textContent='请输入 1 到 '+view.pages+' 的页码。';
        return;
      }
      return show(Number(text));
    }
    const image=el(doc,'div','artifact-preview-image');
    const hint=OFFICE_FORMATS.has(format)?'预览由格式转换生成，排版可能与原文件不同。请下载原文件查看完整文档。'
      :'每次显示一页。请下载原文件查看完整文档。';
    panel.append(close,el(doc,'p','hint',hint),status,navigation,image);
    root.append(open,panel);
    const view={root,ctx,connection,panel,open,image,available,request:null,url:null,page:0,pages:null};
    function updateNavigation(){
      navigation.hidden=view.pages===null;
      page.value=String(view.page);
      if(view.pages===null)return;
      page.max=String(view.pages);
      total.textContent='共 '+view.pages+' 页';
      previous.disabled=view.page<=1;
      next.disabled=view.page>=view.pages;
    }
    async function show(number){
      if(!live(view)||!positive(number,view.pages??1))return;
      if(active===view&&number===view.page&&(view.request||view.url))return;
      const opening=active!==view;
      if(!opening)releasePage(view);
      else{
        clear();
        view.pages=null;
      }
      active=view;
      view.page=number;
      panel.hidden=false;
      open.disabled=true;
      if(opening)close.focus();
      status.textContent='正在准备第 '+number+' 页…';
      updateNavigation();
      let request;
      try{
        const params={preview_id:operationId(),session_id:ctx.session_id,...identity,expected_sha256:asset.sha256,page:number};
        request={params,timeout,sent:false,settled:false};
        view.request=request;
        const valid=()=>active===view&&view.request===request&&live(view);
        const cancellationFailure=await cancellation;
        if(!valid())return;
        if(cancellationFailure)throw cancellationFailure;
        request.sent=true;
        let result;
        try{
          result=await rpc.call(method,params,timeout);
          request.settled=true;
        }catch(error){
          // An explicit Core reply is terminal. Transport errors may hide an active render.
          request.settled=TERMINAL_PREVIEW_FAILURES.has(error?.data?.code);
          throw error;
        }
        if(!valid())return;
        const bytes=await previewBytes(result,params,identity,view.pages,valid);
        if(!bytes||!valid())return;
        view.url=urlApi.createObjectURL(new Blob([bytes],{type:'image/png'}));
        const img=el(doc,'img');
        img.alt=format+' 第 '+number+' 页';
        img.width=result.width;img.height=result.height;
        img.onerror=()=>{
          if(!valid())return;
          releasePage(view);
          status.textContent='浏览器无法显示这一页，请重试或下载文件。';
          open.disabled=false;
        };
        img.src=view.url;
        image.replaceChildren(img);
        view.pages=result.pages;
        updateNavigation();
        status.textContent='第 '+number+' 页，共 '+view.pages+' 页。';
      }catch(error){
        if(active!==view||!live(view)||(request&&view.request!==request))return;
        releasePage(view);
        status.textContent=previewFailure(error,format);
        open.disabled=false;
      }finally{
        if(active===view&&!live(view))clear();
      }
    }
  }
  return {addArtifact,addDocument,clear,sync};
}

export function createArtifactViews(state,{rpc,urlApi=globalThis.URL}={}){
  // At most one downloaded object is retained, including requests in flight.
  let active=null;
  const pages=createPagePreviewViews(state,{rpc,urlApi});
  function live(entry){return !entry.cancelled&&current(state,entry.ctx)&&entry.connection===state.connectionEpoch
    &&entry.available()&&entry.root.isConnected!==false;}
  function release(entry,message=''){
    entry.cancelled=true;if(entry.url)urlApi.revokeObjectURL(entry.url);entry.url=null;
    entry.actions.replaceChildren();entry.preview.replaceChildren();entry.button.disabled=false;entry.status.textContent=message;
    if(active===entry)active=null;
  }
  function clearDownload(){if(active)release(active);}
  function clear(){clearDownload();pages.clear();}
  function sync(){if(active&&!live(active))release(active);pages.sync();}
  function addDownload(doc,root,ctx,connection,item,available,previewPath){
    const format=documentFormat(item.media_type);
    const button=el(doc,'button','',format?'下载到本机打开':'准备下载'),status=el(doc,'p','hint'),actions=el(doc,'div','artifact-actions'),preview=el(doc,'div');
    button.type='button';root.append(button,status,actions,preview);
    button.onclick=async()=>{
      if(button.disabled)return;
      const entry={ctx,connection,root,button,status,actions,preview,available,url:null,cancelled:false};
      if(!live(entry))return;
      clearDownload();active=entry;button.disabled=true;status.textContent='正在读取并校验成果…';
      const close=el(doc,'button','','取消读取');close.type='button';close.onclick=()=>{if(active===entry)release(entry,'已取消读取');};actions.append(close);
      try{
        const bytes=await collectArchive({rpc,meta:{archive:item.asset},ctx,isCurrent:()=>live(entry),strictPages:true,
          onProgress:(n,total)=>{if(live(entry))status.textContent=`正在读取并校验：${n} / ${total} 字节`;}});
        if(!bytes||!live(entry))return;
        entry.url=urlApi.createObjectURL(new Blob([bytes],{type:format?item.media_type:'application/octet-stream'}));
        const link=el(doc,'a','','下载 '+item.filename);link.href=entry.url;link.download=item.filename;
        link.onclick=event=>{if(!live(entry)){event.preventDefault();if(active===entry)release(entry);}};
        close.textContent='收起成果';close.onclick=()=>{if(active===entry)release(entry);};
        actions.replaceChildren(link,close);
        if(item.media_type==='text/plain; charset=utf-8'){
          const show=el(doc,'button','','预览文本');show.type='button';
          show.onclick=()=>{
            if(!live(entry))return;
            const text=new TextDecoder().decode(bytes.subarray(0,32768));
            preview.replaceChildren(filePreview(doc,text,previewPath));
            if(bytes.length>32768)preview.append(el(doc,'p','hint','仅预览前 32 KiB，完整内容请下载。'));
            show.disabled=true;
          };actions.append(show);
        }
        if(format){
          status.textContent='已校验并请求下载到此设备。可从浏览器下载列表用默认应用打开；需要再次保存时点击文件链接。';
          link.click();
        }else status.textContent='SHA-256 校验通过，可下载执行时保存的版本。';
      }catch(error){if(live(entry))release(entry,'成果读取失败：'+String(error.message??error).slice(0,300));}
      finally{if(!live(entry)&&active===entry)release(entry);}
    };
  }
  function documentNodes(doc,documents){
    if(!validInputDocuments(documents))return [];
    const ctx=context(state),connection=state.connectionEpoch;
    const available=()=>state.authenticated&&state.capabilities.has('session.asset');
    return documents.map(item=>{
      const root=el(doc,'section','tool-artifact input-document');
      root.dataset.documentId=item.document_id;
      root.append(el(doc,'strong','',item.format.toUpperCase()+' 原件'),
        el(doc,'p','hint','文档 '+item.document_id.slice(0,8)+' · '+item.asset.bytes+' 字节'));
      const filename='document-'+item.asset.sha256.slice(0,12)+'.'+item.format;
      if(available())addDownload(doc,root,ctx,connection,{asset:item.asset,filename,media_type:item.media_type},available);
      pages.addDocument(doc,root,ctx,connection,item);
      return root;
    });
  }
  function documentMessageNodes(doc,item){
    if(item?.type!=='user.message'||item?.message?.role!=='user'||item?.injection?.origin!=='user'||!uploadId(item.event_id))return [];
    return documentNodes(doc,item.documents);
  }
  function nodes(doc,record,fileReadPath){
    const display=record?.artifact_display;
    if(record?.type!=='tool.result'||record?.message?.role!=='tool'||display?.version!==1||!tools.has(display.tool)
      ||!Array.isArray(display.items)||display.items.length>128)return [];
    const ctx=context(state),connection=state.connectionEpoch;
    return display.items.filter(validArtifact).map(item=>{
      const root=el(doc,'section','tool-artifact');root.dataset.artifactIndex=String(item.artifact_index);
      root.append(el(doc,'strong','',`${tools.get(display.tool)} · ${formats.get(item.media_type)}`));
      if(typeof item.source_path==='string')root.append(el(doc,'p','artifact-source',clipped(item.source_path,1000)));
      root.append(el(doc,'p','hint',`${item.filename} · ${item.asset.bytes} 字节`));
      // The paired invocation path is only a format hint for verified file snapshots.
      // Core's generated filename, asset reference and authorization are unchanged.
      if(artifactDeliveryAvailable(state))addDownload(doc,root,ctx,connection,item,()=>artifactDeliveryAvailable(state),
        display.tool==='file.read'?fileReadPath:undefined);
      pages.addArtifact(doc,root,ctx,connection,record,item);
      return root;
    });
  }
  return {nodes,documentNodes,documentMessageNodes,sync,clear};
}
