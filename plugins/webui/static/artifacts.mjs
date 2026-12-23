import {context,current} from './state.mjs';
import {el,filePreview,clipped} from './renderers/safe.mjs';
import {collectArchive} from './exports.mjs';

const MAX_TEXT_PREVIEW_BYTES=256*1024;
const tools=new Map([['file.read','已保存的文件片段'],['command.execute','已保存的命令输出'],['document.inspect','文档原件'],['document.write','已生成的文档']]);
const formats=new Map([
  ['text/plain; charset=utf-8','文本'],['application/pdf','PDF'],
  ['application/vnd.openxmlformats-officedocument.wordprocessingml.document','DOCX'],
  ['application/vnd.openxmlformats-officedocument.spreadsheetml.sheet','XLSX'],
  ['application/vnd.openxmlformats-officedocument.presentationml.presentation','PPTX'],
  ['image/png','PNG 图片'],['image/jpeg','JPEG 图片'],['image/webp','WebP 图片'],['image/gif','GIF 图片'],
  ['application/octet-stream','文件'],
]);
function toolLabel(tool){
  if(tools.has(tool))return tools.get(tool);
  if(typeof tool==='string'&&tool.startsWith('mcp__')&&tool.length>5)return 'MCP 工具成果';
  if(typeof tool==='string'&&tool.startsWith('plugin_')&&tool.includes('__'))return '插件成果';
  return null;
}
function isImageMediaType(mediaType){
  return mediaType==='image/png'||mediaType==='image/jpeg'||mediaType==='image/webp'||mediaType==='image/gif';
}
export function artifactDeliveryAvailable(state){
  return state.capabilities.has('session.transcript.artifacts')&&state.capabilities.has('session.asset');
}

function validArtifact(item){
  return item&&Number.isSafeInteger(item.artifact_index)&&item.artifact_index>=0&&item.artifact_index<128
    &&Number.isSafeInteger(item.asset?.bytes)&&item.asset.bytes>=0&&item.asset.bytes<=16*1024*1024
    &&/^[0-9a-f]{64}$/.test(item.asset?.sha256??'')&&formats.has(item.media_type)
    &&typeof item.filename==='string'&&/^[a-z0-9][a-z0-9._-]{0,179}$/.test(item.filename)
    &&/\.(txt|pdf|docx|xlsx|pptx|png|jpg|webp|gif|bin)$/.test(item.filename);
}
function documentFormat(mediaType){
  const format=formats.get(mediaType);
  return format==='PDF'||format==='DOCX'||format==='XLSX'||format==='PPTX'?format:null;
}

export function createArtifactViews(state,{rpc,urlApi=globalThis.URL}={}){
  let active=null;
  function live(entry){return !entry.cancelled&&current(state,entry.ctx)&&entry.connection===state.connectionEpoch
    &&entry.available()&&entry.root.isConnected!==false;}
  function release(entry,message=''){
    entry.cancelled=true;if(entry.url)urlApi.revokeObjectURL(entry.url);entry.url=null;
    entry.actions.replaceChildren();entry.preview.replaceChildren();entry.button.disabled=false;entry.status.textContent=message;
    if(active===entry)active=null;
  }
  function clear(){if(active)release(active);}
  function sync(){if(active&&!live(active))release(active);}
  function addDownload(doc,root,container,ctx,connection,item,available,previewPath){
    const format=documentFormat(item.media_type),image=isImageMediaType(item.media_type);
    const button=el(doc,'button','',format?'下载到本机打开':(image?'预览图片':'准备下载')),status=el(doc,'p','hint'),actions=el(doc,'div','artifact-actions'),preview=el(doc,'div');
    button.type='button';container.append(button,status,actions,preview);
    button.onclick=async()=>{
      if(button.disabled)return;
      const entry={ctx,connection,root,button,status,actions,preview,available,url:null,cancelled:false};
      if(!live(entry))return;
      clear();active=entry;button.disabled=true;status.textContent='正在读取并校验成果…';
      const close=el(doc,'button','','取消读取');close.type='button';close.onclick=()=>{if(active===entry)release(entry,'已取消读取');};actions.append(close);
      try{
        const bytes=await collectArchive({rpc,meta:{archive:item.asset},ctx,isCurrent:()=>live(entry),strictPages:true,
          onProgress:(n,total)=>{if(live(entry))status.textContent=`正在读取并校验：${n} / ${total} 字节`;}});
        if(!bytes||!live(entry))return;
        entry.url=urlApi.createObjectURL(new Blob([bytes],{type:(format||image)?item.media_type:'application/octet-stream'}));
        const link=el(doc,'a','','下载 '+item.filename);link.href=entry.url;link.download=item.filename;
        link.onclick=event=>{if(!live(entry)){event.preventDefault();if(active===entry)release(entry);}};
        close.textContent='收起成果';close.onclick=()=>{if(active===entry)release(entry);};
        actions.replaceChildren(link,close);
        if(item.media_type==='text/plain; charset=utf-8'){
          const show=el(doc,'button','','预览文本');show.type='button';
          show.onclick=()=>{
            if(!live(entry))return;
            const text=new TextDecoder().decode(bytes.subarray(0,MAX_TEXT_PREVIEW_BYTES));
            preview.replaceChildren(filePreview(doc,text,previewPath));
            if(bytes.length>MAX_TEXT_PREVIEW_BYTES)preview.append(el(doc,'p','hint','仅预览前 256 KiB，完整内容请下载。'));
            show.disabled=true;
          };actions.append(show);
        }else if(image){
          const box=el(doc,'div','artifact-preview-image'),img=el(doc,'img','');
          img.src=entry.url;img.alt=item.filename;
          box.append(img);preview.replaceChildren(box);
        }
        if(format){
          status.textContent='已校验并请求下载到此设备。可从浏览器下载列表用默认应用打开；需要再次保存时点击文件链接。';
          link.click();
        }else status.textContent='SHA-256 校验通过，可下载执行时保存的版本。';
      }catch(error){if(live(entry))release(entry,'成果读取失败：'+String(error.message??error).slice(0,300));}
      finally{if(!live(entry)&&active===entry)release(entry);}
    };
  }
  function nodes(doc,record,fileReadPath){
    const display=record?.artifact_display,label=toolLabel(display?.tool);
    if(record?.type!=='tool.result'||record?.message?.role!=='tool'||display?.version!==1||!label
      ||!Array.isArray(display.items)||display.items.length>128)return [];
    const ctx=context(state),connection=state.connectionEpoch;
    return display.items.filter(validArtifact).map(item=>{
      const root=el(doc,'details','tool-artifact');root.dataset.artifactIndex=String(item.artifact_index);root.open=false;
      root.addEventListener?.('toggle',()=>{if(!root.open&&active?.root===root)release(active);});
      const summary=el(doc,'summary','tool-artifact-summary');
      summary.append(el(doc,'strong','',`${label} · ${formats.get(item.media_type)}`));
      summary.append(el(doc,'span','artifact-summary-meta',`${item.filename} · ${item.asset.bytes} 字节`));
      root.append(summary);
      const body=el(doc,'div','tool-artifact-body');
      if(typeof item.source_path==='string')body.append(el(doc,'p','artifact-source',clipped(item.source_path,1000)));
      body.append(el(doc,'p','hint',`${item.filename} · ${item.asset.bytes} 字节`));
      if(artifactDeliveryAvailable(state))addDownload(doc,root,body,ctx,connection,item,()=>artifactDeliveryAvailable(state),
        display.tool==='file.read'?fileReadPath:undefined);
      root.append(body);
      return root;
    });
  }
  return {nodes,sync,clear};
}
