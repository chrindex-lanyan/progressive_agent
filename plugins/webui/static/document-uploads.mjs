import {activeSession} from './state.mjs';
import {createUploadDrafts,uploadCapability,boundedUploadNumber as bounded,uploadId,SHA256,CHUNK_BYTES,UPLOAD_TTL} from './upload-drafts.mjs';

const PREFIX='session.document_upload.';
const MIB=1024*1024, MAX_DOCUMENT=8*MIB, MAX_DOCUMENTS=2, MAX_TOTAL=16*MIB;
const MEDIA=new Map([
  ['docx','application/vnd.openxmlformats-officedocument.wordprocessingml.document'],
  ['xlsx','application/vnd.openxmlformats-officedocument.spreadsheetml.sheet'],
  ['pptx','application/vnd.openxmlformats-officedocument.presentationml.presentation'],
  ['pdf','application/pdf'],
]);
const DOCUMENT_FIELDS=['document_id','upload_id','format','media_type','asset'];
const exact=(value,fields)=>value&&typeof value==='object'&&!Array.isArray(value)
  &&Object.keys(value).length===fields.length&&fields.every(field=>Object.hasOwn(value,field));

export function documentUploadSupported(state){
  const limits=state.info?.document_upload_limits;
  return uploadCapability(state,'session.input.document_uploads',PREFIX)
    &&limits?.version===1&&Array.isArray(limits.formats)&&limits.formats.length===MEDIA.size
    &&[...MEDIA.keys()].every(format=>limits.formats.includes(format))
    &&limits.max_documents===MAX_DOCUMENTS&&bounded(limits.max_document_bytes,1,MAX_DOCUMENT)
    &&limits.max_total_bytes===MAX_TOTAL&&limits.chunk_bytes===CHUNK_BYTES&&limits.ttl_seconds===UPLOAD_TTL;
}

export function canUploadDocuments(state){
  return state.authenticated&&activeSession(state)&&documentUploadSupported(state)&&state.capabilities.has('session.submit');
}
const maxFile=state=>state.info?.document_upload_limits?.max_document_bytes??0;

export function validInputDocuments(documents){
  return Array.isArray(documents)&&documents.length<=MAX_DOCUMENTS
    &&documents.every(value=>exact(value,DOCUMENT_FIELDS)&&uploadId(value.document_id)&&uploadId(value.upload_id)&&value.document_id!==value.upload_id
      &&MEDIA.has(value.format)&&value.media_type===MEDIA.get(value.format)
      &&exact(value.asset,['sha256','bytes'])&&typeof value.asset.sha256==='string'&&SHA256.test(value.asset.sha256)
      &&bounded(value.asset.bytes,1,MAX_DOCUMENT))
    &&new Set(documents.map(value=>value.document_id)).size===documents.length
    &&new Set(documents.map(value=>value.upload_id)).size===documents.length;
}

const documentPolicy={
  sourceKey:'documents',prefix:PREFIX,errorPrefix:'document_upload_',rowClass:'document-upload-row',
  maxCount:MAX_DOCUMENTS,maxTotal:MAX_TOTAL,maxFile,
  supported:documentUploadSupported,canUpload:canUploadDocuments,
  choose(file){
    const format=file.name?.split('.').pop()?.toLowerCase();
    return file.name?.includes('.')&&MEDIA.has(format)?{format}:null;
  },
  verify(_file,_bytes,entry){return {mime:MEDIA.get(entry.format)};},
  beginFields:entry=>({format:entry.format}),
  sourceFields:['format'],readyFields:['media_type'],
  validFields:(status,ready)=>MEDIA.has(status.format)&&(!ready||status.media_type===MEDIA.get(status.format)),
  matches:(status,entry)=>status.format===entry.format&&(status.media_type===undefined||status.media_type===entry.mime),
  readyMetadata:entry=>({format:entry.format,media_type:entry.mime}),
  fromStatus:status=>({format:status.format,mime:status.media_type}),
  readyDescription:status=>status.format.toUpperCase(),
  recoveredName:status=>'恢复的 '+status.format.toUpperCase()+' 文档',
  words:{
    noun:'文档',thing:'这份文档',original:'文档',
    limits:state=>'最多选择 2 份 DOCX、XLSX、PPTX 或 PDF。每份不超过 '+maxFile(state)+' 字节。',
    invalid:'请选择原始 DOCX、XLSX、PPTX 或 PDF 文档。',
    unavailable:'临时文档已不可用，可移除后重新选择原件。',
    removed:'这份临时文档已不可用。',
    countError:'最多附加 2 份文档。',
  },
};

export function createDocumentUploads(state,options){
  return createUploadDrafts(state,options,documentPolicy);
}
