import {activeSession} from './state.mjs';
import {createUploadDrafts,uploadCapability,boundedUploadNumber as bounded,CHUNK_BYTES,UPLOAD_TTL} from './upload-drafts.mjs';

const PREFIX='session.image_upload.';
const MIME=['image/png','image/jpeg'];
const MAX_IMAGES=4, MAX_IMAGE=1024*1024, MAX_TOTAL=4*MAX_IMAGE;
export function imageUploadSupported(state){
  const limits=state.info?.image_upload_limits;
  return uploadCapability(state,'session.input.image_uploads',PREFIX)
    &&limits?.version===1&&Array.isArray(limits.formats)&&limits.formats.length===MIME.length
    &&MIME.every(mime=>limits.formats.includes(mime))
    &&limits.max_images===MAX_IMAGES&&limits.max_image_bytes===MAX_IMAGE
    &&limits.max_total_bytes===MAX_TOTAL&&limits.chunk_bytes===CHUNK_BYTES&&limits.ttl_seconds===UPLOAD_TTL;
}

export function imageInputProblem(state){
  const config=state.data?.configuration;
  if(config?.capabilities?.vision===false)return '当前模型不支持图片输入，请切换到视觉模型。';
  // Older cores expose activation only in the catalog.
  const selection=state.data?.metadata?.selection??config?.selection;
  const model=state.catalog?.providers?.[selection?.provider_id]?.models?.[selection?.model_id];
  if((config?.vision_enabled??model?.vision_enabled)===false)
    return '请在「设置 → 服务商与模型」中勾选当前模型的「激活视觉能力」并保存。';
  return '';
}

export function canUploadImages(state){
  return state.authenticated&&activeSession(state)&&imageUploadSupported(state)&&state.capabilities.has('session.submit')
    &&state.data?.configuration?.capabilities?.vision===true&&!imageInputProblem(state);
}

function detectMime(bytes){
  if([137,80,78,71,13,10,26,10].every((byte,index)=>bytes[index]===byte))return MIME[0];
  if([255,216,255].every((byte,index)=>bytes[index]===byte))return MIME[1];
  return null;
}

const imagePolicy={
  sourceKey:'images',prefix:PREFIX,errorPrefix:'image_upload_',rowClass:'image-upload-row',
  maxCount:MAX_IMAGES,maxTotal:MAX_TOTAL,maxFile:()=>MAX_IMAGE,
  supported:imageUploadSupported,canUpload:canUploadImages,
  choose:file=>!file.type||MIME.includes(file.type)?{}:null,
  verify(file,bytes){
    const mime=detectMime(bytes);
    return mime&&(!file.type||file.type===mime)?{mime}:null;
  },
  beginFields:()=>({}),
  sourceFields:[],readyFields:['media_type','width','height'],
  validFields:(status,ready)=>!ready||(MIME.includes(status.media_type)&&bounded(status.width,1,4096)&&bounded(status.height,1,4096)),
  matches:(status,entry)=>status.media_type===undefined||status.media_type===entry.mime,
  readyMetadata:entry=>({media_type:entry.mime,width:entry.width,height:entry.height}),
  fromStatus:status=>({mime:status.media_type,width:status.width,height:status.height}),
  readyDescription:status=>status.width+' × '+status.height,
  recoveredName:status=>status.media_type==='image/png'?'恢复的 PNG 原图':'恢复的 JPEG 原图',
  words:{
    noun:'图片',thing:'这张图片',original:'原图',
    limits:()=> '最多选择 4 张 PNG/JPEG，每张不超过 1 MiB，总计不超过 4 MiB。',
    invalid:'请选择原始 PNG 或 JPEG 图片。',unavailable:'临时上传已不可用，可移除后重新选择原图。',
    removed:'这张临时图片已不可用。',
    countError:'工作区路径和上传图片合计最多 4 张。',
  },
};

export function createImageUploads(state,options){
  return createUploadDrafts(state,options,imagePolicy);
}
