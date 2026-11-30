import {sameSourcePolicy,validSourcePolicy} from './kb-merge-source.mjs';

export const CANDIDATE_CONTENT='kb.merge.candidate.content';
export const CANDIDATE_CONTENT_BYTES=16384;
const plain=v=>!!v&&typeof v==='object'&&!Array.isArray(v);
const keys=(v,names)=>plain(v)&&Object.keys(v).length===names.length&&names.every(k=>Object.hasOwn(v,k));
const integer=v=>Number.isSafeInteger(v)&&v>=0;
const digest=v=>typeof v==='string'&&/^[0-9a-f]{64}$/.test(v);
const bytes=v=>new TextEncoder().encode(v).length;
const sameRef=(a,b)=>plain(b)&&keys(a,Object.keys(b))&&Object.keys(b).every(k=>a[k]===b[k]);
const textFields=['title','body','process','structure','relation_summary','status','category_id','reason'];
const jsonFields=['confidence','category_path','tags','related_labels','evidence','relations','relation_endpoint_revisions'];
const fingerprint=v=>keys(v,['bytes','sha256'])&&integer(v.bytes)&&v.bytes<=1048576&&digest(v.sha256);

export function validCandidateContent(v,params){
  if(!keys(v,['version','source_workspace_id','source_scope_id','source_policy','candidate','source_digest','field','format',
    'fingerprint','offset','limit','next_offset','eof','text','read_only','requires_review'])
      || v.version!==1||v.read_only!==true||v.requires_review!==true||v.source_scope_id!==params.expected_source_scope_id
      || v.source_workspace_id!==params.expected_source_policy.workspace_id||v.source_policy?.version!==2
      || !sameSourcePolicy(v.source_policy,params.expected_source_policy)||!sameRef(v.candidate,params.candidate)
      || v.source_digest!==params.expected_source_digest||v.field!==params.field||!fingerprint(v.fingerprint)
      || v.fingerprint.bytes!==params.fingerprint.bytes||v.fingerprint.sha256!==params.fingerprint.sha256
      || v.offset!==params.offset||v.limit!==params.limit||!integer(v.next_offset)||v.next_offset<v.offset
      || v.next_offset>v.fingerprint.bytes||v.eof!==(v.next_offset===v.fingerprint.bytes)||typeof v.text!=='string'
      || v.format!==(textFields.includes(params.field)?'text':jsonFields.includes(params.field)?'json':null))return false;
  for(const char of v.text){const code=char.codePointAt(0);if(code>=0xd800&&code<=0xdfff)return false;}
  const size=bytes(v.text);
  return size===v.next_offset-v.offset&&size<=v.limit&&(v.eof||size>=v.limit-3)&&bytes(JSON.stringify(v))<=131072;
}

export function createMergeCandidateContent({rpc,context,onRender=()=>{},onStale=()=>{}}){
  let binding=null,sequence=0,chosen=null,part=null,offsets=[],busy=false,message='';
  const key=ctx=>JSON.stringify([ctx.key,!!ctx.supported,ctx.source_workspace_id,ctx.preview?.preview_digest]);
  function clear(){sequence++;chosen=null;part=null;offsets=[];busy=false;message='';}
  function sync(){const next=key(context());if(binding!==next){clear();binding=next;}}
  function available(){sync();const ctx=context();return !!ctx.supported&&!!ctx.preview&&validSourcePolicy(ctx.preview.source_policy,ctx.preview.source_scope_id);}
  const current=(token,expected)=>token===sequence&&expected===key(context());
  async function fetchPart(params,nextOffsets){
    const token=++sequence,expected=binding;
    busy=true;part=null;offsets=[];message='正在读取候选原文分片。';onRender();
    try{
      const result=await rpc.call(CANDIDATE_CONTENT,params);
      if(!current(token,expected))return false;
      if(!validCandidateContent(result,params))throw Error('候选原文的身份、指纹或字节范围不匹配');
      part=result;offsets=nextOffsets;message='已读取本片原文；来源和审核状态保持不变。';return true;
    }catch(error){
      if(current(token,expected)){
        part=null;message=String(error?.message??error).slice(0,600)+'；请重新读取并核对。';
        if(['kb_merge_candidate_stale','kb_merge_candidate_content_stale','kb_merge_candidate_policy_stale',
          'kb_merge_candidate_source_mismatch','kb_scope_archived'].includes(error?.data?.code))
          onStale('候选来源已变化，请重新读取列表、选择并预览。');
      }
      return false;
    }finally{if(current(token,expected)){busy=false;onRender();}}
  }
  async function open(kind,id,field){
    if(!available()||busy||context().locked)return false;
    const ctx=context(),preview=ctx.preview,row=preview.candidates.find(r=>r.kind===kind&&r.id===id);
    const reference=preview.selection.find(r=>r.kind===kind&&r.id===id);
    const value=field==='reason'?row?.reason:row?.fields?.[field];
    if(!row||!reference||!value||![...textFields,...jsonFields].includes(field))return false;
    const fieldFingerprint={bytes:value.bytes,sha256:value.sha256};if(!fingerprint(fieldFingerprint))return false;
    chosen={kind,id,field,params:{...(ctx.source_workspace_id?{source_workspace_id:ctx.source_workspace_id}:{}),
      allow_archived_source:preview.source_policy.allow_archived_source,expected_source_scope_id:preview.source_scope_id,
      expected_source_policy:structuredClone(preview.source_policy),candidate:structuredClone(reference),
      expected_source_digest:row.source_digest,field,fingerprint:fieldFingerprint,limit:CANDIDATE_CONTENT_BYTES}};
    return fetchPart({...chosen.params,offset:0},[]);
  }
  function read(direction='first'){
    if(!available()||busy||context().locked||!chosen||!['first','prev','next'].includes(direction))return Promise.resolve(false);
    if(direction==='next'&&(!part||part.eof)||direction==='prev'&&(!part||!offsets.length))return Promise.resolve(false);
    const offset=direction==='first'?0:direction==='next'?part.next_offset:offsets.at(-1);
    const nextOffsets=direction==='first'?[]:direction==='next'?[...offsets,part.offset]:offsets.slice(0,-1);
    return fetchPart({...chosen.params,offset},nextOffsets);
  }
  return {open,read,available,sync,
    reset(){clear();binding=key(context());},
    snapshot(){sync();return {chosen:chosen?{kind:chosen.kind,id:chosen.id,field:chosen.field}:null,part,busy,message,hasPrevious:offsets.length>0};},
  };
}
