export const candidateId=n=>'c0000000-1111-4111-8111-'+String(n).padStart(12,'0');
export const candidateSummary=excerpt=>({excerpt,bytes:new TextEncoder().encode(excerpt).length,sha256:'a'.repeat(64),truncated:false});
export function candidateFixtures(draftCount=1){
  const policy={version:2,workspace_id:candidateId(1001),scope_id:candidateId(1002),workspace_revision:1,
    workspace_lifecycle:'active',kb_archived:false,allow_archived_source:false};
  const header={version:1,source_workspace_id:policy.workspace_id,source_scope_id:policy.scope_id,source_policy:policy,read_only:true};
  const drafts=Array.from({length:draftCount},(_,n)=>({kind:'draft',id:candidateId(n+1),revision:1,title:candidateSummary('<script>草稿 '+n+'</script>'),
    status:'draft',target_item_id:null,base_revision:null,candidate_digest:null}));
  const proposals=[{kind:'proposal',id:candidateId(100),revision:1,title:candidateSummary('待审标题'),status:'pending_review',
    target_item_id:candidateId(101),base_revision:1,candidate_digest:'b'.repeat(64)}];
  const actives=[{kind:'active',id:candidateId(101),revision:1,title:candidateSummary('已生效来源'),status:'active',target_item_id:null,base_revision:null,candidate_digest:null}];
  const all=[...drafts,...proposals,...actives];
  function list(kind='draft',offset=0){const rows=kind==='draft'?drafts:kind==='active'?actives:proposals;return structuredClone({...header,kind,offset,limit:20,total:rows.length,
    next_offset:offset+20<rows.length?offset+20:null,candidates:rows.slice(offset,offset+20)});}
  function preview(selection){
    const candidates=selection.map(ref=>{
      const row=all.find(row=>row.kind===ref.kind&&row.id===ref.id);
      const fields=row.kind!=='proposal'?Object.fromEntries(['title','body','process','structure','relation_summary','confidence','status','category_path','tags','related_labels','evidence','relations'].map(key=>[key,candidateSummary(key==='body'?'<img src=x onerror=unsafe()> 草稿正文':key)])):{title:candidateSummary('待审标题')};
      return {kind:row.kind,id:row.id,revision:row.revision,status:row.status,representation:row.kind==='proposal'?'proposal_patch':row.kind+'_snapshot',
        candidate_digest:row.candidate_digest,base:row.kind!=='proposal'?null:{item_id:row.target_item_id,expected_revision:1,current_revision:1,status:'active',consistent:true},
        reason:row.kind!=='proposal'?null:candidateSummary('review'),fields,review_issues:[],requires_review:true,source_digest:'d'.repeat(64)};
    });
    return structuredClone({...header,selection,candidates,snapshot_bytes:1200,requires_review:true,preview_digest:'e'.repeat(64),
      excluded:{active_items:1-candidates.filter(r=>r.kind==='active').length,draft_items:drafts.length-candidates.filter(r=>r.kind==='draft').length,pending_proposals:1-candidates.filter(r=>r.kind==='proposal').length,other_items:0,reviewed_proposals:0}});
  }
  return {policy,header,drafts,proposals,actives,list,preview};
}
import {createHash} from 'node:crypto';

export function candidatePlanFixture(preview){
  const scope={scope:'workspace',source_scope:'workspace',target_scope:'global',source_scope_id:preview.source_scope_id,target_scope_id:candidateId(2001)};
  const origins=preview.candidates.map((row,i)=>({source_ref:row.kind==='proposal'?row.base.item_id:row.id,candidate:preview.selection[i],source_digest:row.source_digest,base:row.base}));
  const selection={active_only:false,item_ids:origins.map(r=>r.source_ref),source_policy:preview.source_policy,
    candidate_source:{version:1,preview_digest:preview.preview_digest,candidates:preview.selection,origins}};
  const projections=origins.map((row,i)=>({source_ref:row.source_ref,fields:Object.fromEntries(['title','body','process','structure','relation_summary','confidence','status','category_path','tags','related_labels','evidence','relations']
    .map(name=>[name,preview.candidates[i].fields[name]??candidateSummary(name)]))}));
  const units=origins.map((row,i)=>({id:candidateId(2200+i),job_id:candidateId(2000),ordinal:i,kind:'item',action:'create',source_ref:row.source_ref,
    target_id:candidateId(2100+i),base_target_revision:null,source_digest:'7'.repeat(64),unit_digest:'8'.repeat(64),status:'pending',applied_revision:null,error:null}));
  const job={...scope,id:candidateId(2000),status:'planned',revision:1,plan_digest:'3'.repeat(64),source_digest:'4'.repeat(64),target_digest:'5'.repeat(64),selection,
    counts:{units:units.length,mappings:0,pending:units.length,applied:0,skipped:0,failed:0,conflict:0},conflicts:[],error:null,units,mappings:[],
    candidate_review:{version:1,status:'pending_review',requires_review:true,active_apply_allowed:false,preview_digest:preview.preview_digest,origins,projections}};
  return structuredClone({...scope,job,plan_digest:job.plan_digest,source_digest:job.source_digest,target_digest:job.target_digest,
    source_snapshot:{scope_id:preview.source_scope_id,workspace_id:preview.source_workspace_id,digest:job.source_digest,selection},selection,units,mappings:[],
    counts:{items:units.length},conflicts:[],excluded:preview.excluded,busy:{busy:false},target_snapshot:{scope_id:scope.target_scope_id}});
}


export function candidateContentFixtures(){
  const f=candidateFixtures();
  const body='<script>window.candidateContentInjected=true</script>\n'+'候选原文🙂\n'.repeat(2000);
  const reason='需要单独审核🙂'.repeat(80),labels=JSON.stringify(['标签','完整集合🙂'.repeat(80)]);
  const raw={['draft:'+candidateId(1)+':body']:body,['draft:'+candidateId(1)+':related_labels']:labels,
    ['proposal:'+candidateId(100)+':reason']:reason};
  const summarize=text=>{let excerpt='';for(const char of text){if(Buffer.byteLength(excerpt+char)>128)break;excerpt+=char;}
    return {excerpt,bytes:Buffer.byteLength(text),sha256:createHash('sha256').update(text).digest('hex'),truncated:excerpt!==text};};
  const original=f.preview;
  f.preview=selection=>{
    const v=original(selection);v.snapshot_bytes=50000;
    for(const row of v.candidates){if(row.kind==='draft'){row.fields.body=summarize(body);row.fields.related_labels=summarize(labels);}else row.reason=summarize(reason);}
    return v;
  };
  f.content=params=>{
    const key=params.candidate.kind+':'+params.candidate.id+':'+params.field;
    if(!Object.hasOwn(raw,key))throw Error('No fixture field '+key);
    const value=Buffer.from(raw[key]);let end=Math.min(params.offset+params.limit,value.length);
    while(end<value.length&&(value[end]&0xc0)===0x80)end--;
    return structuredClone({...f.header,candidate:params.candidate,source_digest:params.expected_source_digest,
      field:params.field,format:params.field==='related_labels'?'json':'text',fingerprint:params.fingerprint,
      offset:params.offset,limit:params.limit,next_offset:end,eof:end===value.length,text:value.subarray(params.offset,end).toString('utf8'),requires_review:true});
  };
  return {...f,body,reason,labels};
}

export function candidateReviewFixtures(draftCount=1){
  const candidates=draftCount===1?candidateContentFixtures():candidateFixtures(draftCount);
  const selection=candidates.drafts.map(draft=>({kind:'draft',id:draft.id,expected_revision:1}));
  const plan=candidatePlanFixture(candidates.preview(selection)),job=plan.job,target=job.units[0].target_id;
  const raw={title:'完整目标',body:candidates.body??'body',process:'steps',structure:'parts',relation_summary:'links',confidence:'0.5',status:'active',
    category_path:'["category"]',tags:'[]',related_labels:candidates.labels??'[]',evidence:'[]',relations:'[]'};
  const fields=Object.fromEntries(Object.entries(raw).map(([name,text])=>{
    let excerpt='';for(const c of text){if(Buffer.byteLength(excerpt+c)>128)break;excerpt+=c;}
    return [name,{excerpt,bytes:Buffer.byteLength(text),sha256:createHash('sha256').update(text).digest('hex'),truncated:excerpt!==text}];
  }));
  const review=(params={})=>{const unit=job.units.find(u=>u.target_id===(params.target_item_id??target));return structuredClone({version:1,job_id:job.id,plan_digest:job.plan_digest,source_workspace_id:job.selection.source_policy.workspace_id,
    source_scope_id:job.source_scope_id,target_scope_id:job.target_scope_id,source_digest:job.source_digest,target_digest:job.target_digest,
    source_policy:job.selection.source_policy,target_item_id:unit.target_id,primary_source_item_id:unit.source_ref,source_item_ids:[unit.source_ref],
    action:'create',expected_target_revision:null,fields,conflicts:[],read_only:true,requires_review:true,review_digest:'6'.repeat(64)});};
  function content(params){
    const value=Buffer.from(raw[params.field]);let end=Math.min(params.offset+params.limit,value.length);
    while(end<value.length&&(value[end]&0xc0)===0x80)end--;
    return structuredClone({version:1,review:params.review,review_digest:params.expected_review_digest,field:params.field,fingerprint:params.fingerprint,
      format:['title','body','process','structure','relation_summary','status'].includes(params.field)?'text':'json',
      offset:params.offset,limit:params.limit,next_offset:end,eof:end===value.length,text:value.subarray(params.offset,end).toString('utf8'),read_only:true,requires_review:true});
  }
  return {candidates,plan,job,target,body:candidates.body,review,content};
}

export function candidateApplyFixture(before,params){
  const job=structuredClone(before),at='2026-11-09T08:00:00Z';
  job.status='completed';job.revision++;job.confirmed_at=at;job.completed_at=at;job.cancel_requested=false;
  for(const unit of job.units){unit.status='applied';unit.applied_revision=unit.kind==='item'?(unit.base_target_revision??0)+1:null;}
  for(const mapping of job.mappings)mapping.status='applied';
  job.counts.pending=0;job.counts.applied=job.units.length;
  job.candidate_application={version:1,operation_id:params.operation_id,plan_digest:job.plan_digest,source_digest:job.source_digest,target_digest:job.target_digest,
    expected_revision:params.expected_revision,job_revision:job.revision,target_reviews:structuredClone(params.target_reviews),confirmed_at:at,atomic:true,source_unchanged:true};
  return {scope:'workspace',source_scope:'workspace',target_scope:'global',job,version:1,applied:true,atomic:true,operation_id:params.operation_id};
}

export function candidateMappedPlanFixture(preview,update){
  const result=candidatePlanFixture(preview),job=result.job;
  result.selection.update=structuredClone(update);job.selection=result.selection;result.source_snapshot.selection=result.selection;
  const groups=update.item_groups??update.item_mappings.map(row=>({source_item_ids:[row.source_item_id],primary_source_item_id:row.source_item_id,
    target_item_id:row.target_item_id,expected_target_revision:row.expected_target_revision}));
  for(const unit of result.units){const group=groups.find(g=>g.source_item_ids.includes(unit.source_ref));
    unit.action='update';unit.target_id=group.target_item_id;unit.base_target_revision=group.expected_target_revision;}
  job.units=result.units;
  result.target_changes=groups.map(group=>{
    const source=job.selection.candidate_source.origins.find(row=>row.source_ref===group.primary_source_item_id);
    const row={source_item_id:source.source_ref,source_revision:source.candidate.expected_revision,target_item_id:group.target_item_id,
      expected_target_revision:group.expected_target_revision,append_source:true,replacements:[{field:'body',before:candidateSummary('before'),after:candidateSummary('primary body')}],
      collection_policy:{tags:'union',related_labels:'union',evidence:'upsert',relations:'upsert'}};
    if(update.item_groups)row.group_sources=group.source_item_ids.map(id=>({source_item_id:id,
      source_revision:job.selection.candidate_source.origins.find(row=>row.source_ref===id).candidate.expected_revision,append_source:true}));
    return row;
  });
  job.target_changes=result.target_changes;return structuredClone(result);
}
