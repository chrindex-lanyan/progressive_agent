import {validSourcePolicy,sameSourcePolicy} from './kb-merge-source.mjs';

export const CANDIDATE_LIST='kb.merge.candidate.list';
export const CANDIDATE_PREVIEW='kb.merge.candidate.preview';
export const CANDIDATE_ACTIVE='kb.merge.candidate.active';
const kinds=['draft','proposal','active'];
const plain=v=>!!v && typeof v==='object' && !Array.isArray(v);
const keys=(v,names)=>plain(v) && Object.keys(v).length===names.length && names.every(k=>Object.hasOwn(v,k));
const id=v=>typeof v==='string' && /^[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}$/.test(v) && v!=='00000000-0000-0000-0000-000000000000';
const digest=v=>typeof v==='string' && /^[0-9a-f]{64}$/.test(v);
const count=v=>Number.isSafeInteger(v) && v>=0;
const revision=v=>count(v) && v>0;
const rowKey=r=>r?.kind+':'+r?.id;
function summary(v){
  if(!keys(v,['excerpt','bytes','sha256','truncated']) || typeof v.excerpt!=='string' || !count(v.bytes) || !digest(v.sha256) || typeof v.truncated!=='boolean')return false;
  const bytes=new TextEncoder().encode(v.excerpt).length;
  return bytes<=128 && bytes<=v.bytes && v.truncated===(bytes<v.bytes);
}
function header(v,ctx,identity=null){
  const p=v?.source_policy;
  return v?.version===1 && v.read_only===true && id(v.source_workspace_id) && id(v.source_scope_id)
    && validSourcePolicy(p,v.source_scope_id) && p.version===2 && p.workspace_id===v.source_workspace_id
    && p.allow_archived_source===!!ctx.allowArchived
    && (!ctx.source || (v.source_workspace_id===ctx.source.workspace_id && v.source_scope_id===ctx.source.source_scope_id
      && p.workspace_revision===ctx.source.revision && p.workspace_lifecycle===ctx.source.lifecycle && p.kb_archived===ctx.source.kb_archived))
    && (!identity || (v.source_workspace_id===identity.source_workspace_id && v.source_scope_id===identity.source_scope_id
      && sameSourcePolicy(p,identity.source_policy)));
}
function metadata(row,kind){
  return keys(row,['kind','id','revision','title','status','target_item_id','base_revision','candidate_digest'])
    && row.kind===kind && id(row.id) && revision(row.revision) && summary(row.title)
    && (kind!=='proposal' ? row.status===kind && row.target_item_id===null && row.base_revision===null && row.candidate_digest===null
      : row.status==='pending_review' && id(row.target_item_id) && (row.base_revision===null || revision(row.base_revision)) && digest(row.candidate_digest));
}
export function validCandidateList(v,ctx,kind,offset,identity=null){
  return keys(v,['version','source_workspace_id','source_scope_id','source_policy','kind','offset','limit','total','next_offset','candidates','read_only'])
    && header(v,ctx,identity) && kinds.includes(kind) && (kind!=='active'||ctx.activeSupported===true) && v.kind===kind && v.offset===offset && v.limit===20 && count(v.total)
    && Array.isArray(v.candidates) && v.candidates.length===Math.min(20,Math.max(0,v.total-offset))
    && v.candidates.every(r=>metadata(r,kind)) && new Set(v.candidates.map(rowKey)).size===v.candidates.length
    && v.next_offset===(offset+v.candidates.length<v.total ? offset+v.candidates.length : null);
}
const ref=row=>({kind:row.kind,id:row.id,expected_revision:row.revision,...(row.kind==='proposal' ? {expected_candidate_digest:row.candidate_digest} : {})});
const refEqual=(a,b)=>keys(a,Object.keys(b)) && Object.keys(b).every(k=>a[k]===b[k]);
const fields=['title','body','process','structure','relation_summary','confidence','status','category_id','category_path','tags','related_labels','evidence','relations','relation_endpoint_revisions'];
export function validCandidatePreview(v,ctx,selected,identity){
  if(!keys(v,['version','source_workspace_id','source_scope_id','source_policy','selection','candidates','snapshot_bytes','read_only','requires_review','excluded','preview_digest'])
      || !header(v,ctx,identity) || v.requires_review!==true || !digest(v.preview_digest) || !revision(v.snapshot_bytes) || v.snapshot_bytes>1048576
      || !Array.isArray(selected) || selected.length<1 || selected.length>64 || !Array.isArray(v.selection) || v.selection.length!==selected.length
      || !Array.isArray(v.candidates) || v.candidates.length!==selected.length
      || !keys(v.excluded,['active_items','draft_items','pending_proposals','other_items','reviewed_proposals']) || !Object.values(v.excluded).every(count))return false;
  const expected=new Map(selected.map(row=>[rowKey(row),row]));
  if(expected.size!==selected.length || new Set(v.selection.map(rowKey)).size!==selected.length || new Set(v.candidates.map(rowKey)).size!==selected.length)return false;
  if(!v.selection.every(r=>expected.has(rowKey(r)) && refEqual(r,ref(expected.get(rowKey(r))))))return false;
  return v.candidates.every(row=>{
    const selectedRow=expected.get(rowKey(row));
    if(!selectedRow || !kinds.includes(row.kind) || row.kind==='active'&&ctx.activeSupported!==true || !keys(row,['kind','id','revision','status','representation','candidate_digest','base','reason','fields','review_issues','requires_review','source_digest'])
        || row.revision!==selectedRow.revision || row.status!==selectedRow.status || !digest(row.source_digest) || row.requires_review!==true
        || !plain(row.fields) || !Object.keys(row.fields).length || !Object.keys(row.fields).every(k=>fields.includes(k)) || !Object.values(row.fields).every(summary)
        || !Array.isArray(row.review_issues) || row.review_issues.length>1 || !row.review_issues.every(x=>x==='kb_proposal_base_mismatch'))return false;
    if(row.kind!=='proposal')return row.representation===row.kind+'_snapshot' && row.status===row.kind && row.candidate_digest===null && row.base===null && row.reason===null && !row.review_issues.length
      && ['title','body','process','structure','relation_summary','confidence','status','category_path','tags','related_labels','evidence','relations'].every(k=>Object.hasOwn(row.fields,k));
    const base=row.base;
    return row.representation==='proposal_patch' && row.candidate_digest===selectedRow.candidate_digest && summary(row.reason)
      && keys(base,['item_id','expected_revision','current_revision','status','consistent']) && base.item_id===selectedRow.target_item_id
      && base.expected_revision===selectedRow.base_revision && (base.current_revision===null || revision(base.current_revision))
      && (base.current_revision===null ? base.status===null : ['active','draft'].includes(base.status))
      && base.consistent===(base.current_revision===base.expected_revision)
      && JSON.stringify(row.review_issues)===JSON.stringify(base.consistent ? [] : ['kb_proposal_base_mismatch']);
  });
}

export function createMergeCandidates({rpc,context,onRender=()=>{}}){
  let binding=null,sequence=0,kind='draft',page=null,identity=null,preview=null,busy=null,message='';
  const selected=new Map();
  const key=ctx=>JSON.stringify([ctx.key,!!ctx.ready,!!ctx.supported,!!ctx.activeSupported,ctx.source,!!ctx.allowArchived]);
  function clear(){sequence++;page=null;identity=null;preview=null;busy=null;selected.clear();message='';}
  function sync(){const next=key(context());if(next!==binding){clear();binding=next;}}
  function available(){sync();const ctx=context();return !!ctx.ready && !!ctx.supported;}
  function usable(){return available() && !busy && !context().locked;}
  const current=(token,expected)=>token===sequence && expected===key(context());
  function params(ctx){return {...(ctx.source ? {source_workspace_id:ctx.source.workspace_id} : {}),...(ctx.allowArchived ? {allow_archived_source:true} : {})};}
  async function read(offset=0){
    if(!usable() || kind==='active'&&!context().activeSupported || !count(offset) || offset>1000000)return false;
    const ctx=context(),token=++sequence,expected=binding;busy='list';page=null;preview=null;message='正在读取候选列表。';onRender();
    try{
      const result=await rpc.call(CANDIDATE_LIST,{...params(ctx),kind,offset,limit:20});
      if(!current(token,expected))return false;
      if(!validCandidateList(result,ctx,kind,offset,identity))throw Error('候选列表的身份、状态或分页不匹配');
      identity={source_workspace_id:result.source_workspace_id,source_scope_id:result.source_scope_id,source_policy:result.source_policy};page=result;
      for(const row of result.candidates){const old=selected.get(rowKey(row));if(old && !refEqual(ref(old),ref(row)))selected.delete(rowKey(row));}
      message='逐项选择需要整理的来源；选择不会改写来源或批准提案。';return true;
    }catch(error){if(current(token,expected)){page=null;preview=null;identity=null;selected.clear();message=String(error?.message??error).slice(0,600)+'；请重新读取并选择候选。';}return false;}
    finally{if(current(token,expected)){busy=null;onRender();}}
  }
  function choose(candidateKind,candidateId){
    if(!usable())return false;
    const k=candidateKind+':'+candidateId;
    if(selected.has(k))selected.delete(k);else{const row=page?.candidates.find(r=>rowKey(r)===k);if(!row || selected.size>=64)return false;selected.set(k,structuredClone(row));}
    sequence++;preview=null;message='候选选择已变化，请重新预览。';onRender();return true;
  }
  async function inspect(){
    if(!usable() || !identity || !selected.size)return false;
    const ctx=context(),rows=[...selected.values()].map(r=>structuredClone(r)),token=++sequence,expected=binding;
    busy='preview';preview=null;message='正在核对候选版本并读取预览。';onRender();
    try{
      const result=await rpc.call(CANDIDATE_PREVIEW,{...params(ctx),expected_source_scope_id:identity.source_scope_id,candidates:rows.map(ref)});
      if(!current(token,expected))return false;
      if(!validCandidatePreview(result,ctx,rows,identity))throw Error('候选预览与所选来源、版本或审核状态不匹配');
      preview=result;message='只读预览；草稿和源提案保持原状态，内容仍需单独审核。';return true;
    }catch(error){if(current(token,expected)){preview=null;selected.clear();page=null;identity=null;message=String(error?.message??error).slice(0,600)+'；请重新读取并选择后预览。';}return false;}
    finally{if(current(token,expected)){busy=null;onRender();}}
  }
  return {sync,read,choose,inspect,available,
    setKind(next){if(!usable() || !kinds.includes(next) || next==='active'&&!context().activeSupported)return false;kind=next;sequence++;page=null;preview=null;message='已切换来源类型，请读取列表。';onRender();return true;},
    reset(){clear();binding=key(context());},
    invalidate(reason){clear();binding=key(context());message=String(reason).slice(0,600);onRender();},
    snapshot(){sync();return {kind,page,preview,selected:[...selected.values()].map(r=>structuredClone(r)),busy,message};},
  };
}
