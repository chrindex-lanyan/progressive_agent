import {context,current} from './state.mjs';
import {el} from './renderers/safe.mjs';
import {collectArchive} from './exports.mjs';

export function imageInputAvailable(state) {
  const limits=state.info?.image_input_limits;
  return state.capabilities.has('session.input.images')&&limits?.version===1&&limits.source==='workspace_path'
    &&Array.isArray(limits.formats)&&limits.formats.includes('image/png')&&limits.formats.includes('image/jpeg');
}
export function imageSources(text) {
  const paths=String(text??'').split(/\r?\n/).filter(path=>path!=='');
  if(paths.length>4||new Set(paths).size!==paths.length)throw Error('最多选择 4 张图片，路径不能重复');
  for(const path of paths)if(new TextEncoder().encode(path).length>4096||/[\x00-\x1f\x7f-\x9f\\:]/.test(path)||path.split('/').some(part=>['','.','..'].includes(part)))
    throw Error('图片路径须相对于当前工作区，使用 / 分隔，不能含 .. 或网址');
  return paths.map(path=>({path}));
}
const UPLOAD_ID=/^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/;
function imageSourceLabel(source){
  return source.path??'上传的原图';
}
export function validImage(image) {
  if(!image||!['image/png','image/jpeg'].includes(image.media_type)||!Number.isSafeInteger(image.width)||image.width<1||image.width>4096
    ||!Number.isSafeInteger(image.height)||image.height<1||image.height>4096||!Number.isSafeInteger(image.asset?.bytes)
    ||image.asset.bytes<1||image.asset.bytes>1048576||!/^[0-9a-f]{64}$/.test(image.asset?.sha256??''))return false;
  const source=image.source;
  if(!source||typeof source!=='object'||Array.isArray(source)||Object.keys(source).length!==1)return false;
  if(typeof source.upload_id==='string')return UPLOAD_ID.test(source.upload_id);
  try{const sources=imageSources(source.path);return sources.length===1&&sources[0].path===source.path;}catch{return false;}
}
export function imageMetadataNodes(doc,images) {
  if(!Array.isArray(images)||images.length>4)return [];
  return images.map(image=>el(doc,'p','image-metadata',validImage(image)
    ?`${imageSourceLabel(image.source)} · ${image.width} × ${image.height} · ${image.asset.bytes} 字节`:'图片记录无效'));
}
export function createImageViews(state,{rpc,urlApi=globalThis.URL}={}) {
  const entries=new Set();
  function release(entry){entry.cancelled=true;if(entry.url)urlApi.revokeObjectURL(entry.url);entry.url=null;entries.delete(entry);}
  function valid(entry){return !entry.cancelled&&current(state,entry.ctx)&&entry.connection===state.connectionEpoch
    &&imageInputAvailable(state)&&state.capabilities.has('session.asset')&&entry.root.isConnected!==false;}
  function sync(){for(const entry of entries)if(!valid(entry)){release(entry);entry.preview.replaceChildren();}}
  function clear(){for(const entry of entries)release(entry);}
  function nodes(doc,images) {
    if(!Array.isArray(images)||images.length>4)return [];
    return images.map(image=>{
      const root=el(doc,'section','input-image');root.append(...imageMetadataNodes(doc,[image]));
      if(!validImage(image)||!imageInputAvailable(state)||!state.capabilities.has('session.asset'))return root;
      const button=el(doc,'button','','查看原图'),status=el(doc,'p','hint'),preview=el(doc,'div','image-preview');button.type='button';
      root.append(button,status,preview);
      button.onclick=async()=>{
        if(button.disabled)return;
        const entry={ctx:context(state),connection:state.connectionEpoch,root,preview,cancelled:false,url:null};entries.add(entry);
        if(!valid(entry)){release(entry);return;}
        button.disabled=true;status.textContent='正在读取并校验原图…';
        try{
          const bytes=await collectArchive({rpc,meta:{archive:image.asset},ctx:entry.ctx,isCurrent:()=>valid(entry)});
          if(!bytes||!valid(entry)){release(entry);return;}
          entry.url=urlApi.createObjectURL(new Blob([bytes],{type:image.media_type}));
          const img=el(doc,'img');img.alt=imageSourceLabel(image.source);img.src=entry.url;
          const download=el(doc,'a','','下载原图');download.href=entry.url;download.download='image-'+image.asset.sha256.slice(0,12)+(image.media_type==='image/png'?'.png':'.jpg');
          const close=el(doc,'button','','收起图片');close.type='button';
          close.onclick=()=>{release(entry);preview.replaceChildren();status.textContent='';button.disabled=false;};
          img.onerror=()=>{if(!valid(entry)){release(entry);return;}release(entry);preview.replaceChildren();status.textContent='浏览器无法显示这张图片';button.disabled=false;};
          preview.replaceChildren(img,download,close);status.textContent='原图校验通过';
        }catch(error){if(valid(entry))status.textContent='原图读取失败：'+String(error.message??error).slice(0,300);release(entry);button.disabled=false;}
      };
      return root;
    });
  }
  return {nodes,sync,clear};
}
