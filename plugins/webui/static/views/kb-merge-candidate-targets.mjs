import {createMergeMappingDraft} from './kb-merge-mapping.mjs';

const id=v=>typeof v==='string'&&/^[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}$/.test(v)&&v!=='00000000-0000-0000-0000-000000000000';
function candidateSource(v){return !!v&&id(v.id)&&Number.isSafeInteger(v.revision)&&v.revision>0&&typeof v.title==='string'
  &&new TextEncoder().encode(v.title).length<=4096&&(['draft','active'].includes(v.kind)&&v.status===v.kind||v.kind==='proposal'&&v.status==='pending_review');}

export function candidateTargetSources(preview){
  if(!Array.isArray(preview?.candidates)||!preview.candidates.length)return {sources:[],issue:'请先选择候选并读取预览。'};
  const sources=[],seen=new Set();
  for(const row of preview.candidates){
    if(row.kind==='proposal'&&row.base?.consistent!==true)return {sources:[],issue:'源提案的基准已变化，请先调整来源并重新预览。'};
    const source={id:row.kind==='proposal'?row.base?.item_id:row.id,revision:row.revision,
      title:row.fields?.title?.excerpt||'未提供标题',kind:row.kind,status:row.status,candidate_id:row.id};
    if(!candidateSource(source))return {sources:[],issue:'候选身份或状态无效，请重新预览。'};
    if(seen.has(source.id))return {sources:[],issue:'同一源条目同时选了当前版本和提案；请保留一种来源表示。'};
    seen.add(source.id);sources.push(source);
  }
  return {sources,issue:''};
}

export function createMergeCandidateTargets({rpc,context,onChange=()=>{},onRender=()=>{}}){
  function source(){return candidateTargetSources(context().preview);}
  const draft=createMergeMappingDraft({rpc,sourceValid:candidateSource,onChange,onRender,context:()=>{
    const ctx=context(),model=source();
    return {key:JSON.stringify([ctx.key,ctx.preview?.preview_digest]),enabled:ctx.mode!=='new',grouped:ctx.mode==='grouped',
      supported:ctx.mode==='grouped'?ctx.groupsSupported:ctx.mappingSupported,ready:ctx.ready&&!model.issue,
      readGranted:ctx.readGranted,locked:ctx.locked,sources:model.sources};
  }});
  function params(){
    const ctx=context(),model=source();
    if(!ctx.ready||!ctx.readGranted||ctx.locked||model.issue)return null;
    if(ctx.mode==='new')return {};
    const request=draft.params();
    if(!request||request.item_ids.length!==model.sources.length||!model.sources.every(row=>request.item_ids.includes(row.id)))return null;
    return ctx.mode==='grouped'?{item_groups:request.item_groups}:{item_mappings:request.item_mappings};
  }
  return {params,read:draft.read,add:draft.add,remove:draft.remove,choosePrimary:draft.choosePrimary,reset:draft.reset,
    signature(){const s=draft.snapshot();return JSON.stringify([context().mode,s.rows.map(r=>[r.source.id,r.target.id,r.target.revision]),s.primaries]);},
    snapshot(){return {...draft.snapshot(),...source(),mode:context().mode};}};
}
