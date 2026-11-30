import {validCollectionEntries} from './kb-merge-mapping.mjs';

export const MERGE_COLLECTION_QUERY = 'kb.merge.collection.query';
const names = ['tags','related_labels','evidence','relations'];
const actions = ['add','update','unchanged','retain','conflict'];
const id = value => typeof value === 'string' && /^[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}$/i.test(value)
  && value !== '00000000-0000-0000-0000-000000000000';
const digest = value => typeof value === 'string' && /^[0-9a-f]{64}$/.test(value);
const count = value => Number.isSafeInteger(value) && value >= 0;
const keys = (value, expected) => !!value && !Array.isArray(value) && typeof value === 'object'
  && Object.keys(value).length === expected.length && expected.every(key => Object.hasOwn(value,key));

export function validCollectionMetadata(value) {
  return value === undefined || value === null || (keys(value,['version','digest']) && value.version === 1 && digest(value.digest));
}

function validPage(page, job, row, collection, offset, workspace) {
  const fields = ['version','job_id','plan_digest','details_digest','source_workspace_id','source_scope_id','target_scope_id',
    'source_item_id','source_revision','target_item_id','expected_target_revision','collection','total','counts','offset','limit','next_offset','entries'];
  const saved = row.collection_changes?.[collection];
  if (!keys(page,fields) || page.version !== 1 || page.job_id !== job.id || page.plan_digest !== job.plan_digest
      || page.details_digest !== job.collection_details.digest || page.source_scope_id !== job.source_scope_id
      || page.target_scope_id !== job.target_scope_id || !id(page.source_workspace_id)
      || (workspace && page.source_workspace_id !== workspace) || page.collection !== collection
      || ['source_item_id','source_revision','target_item_id','expected_target_revision'].some(key => page[key] !== row[key])
      || !saved || page.total !== saved.total || !count(page.total) || page.offset !== offset || page.limit !== 20
      || offset > page.total || !keys(page.counts,actions) || actions.some(key => page.counts[key] !== saved.counts[key])
      || !Array.isArray(page.entries) || page.entries.length !== Math.min(20,page.total-offset)
      || page.next_offset !== (offset+page.entries.length < page.total ? offset+page.entries.length : null)
      || !validCollectionEntries(collection,page.entries,page.counts,page.entries.length===page.total)) return false;
  return offset !== 0 || JSON.stringify(page.entries) === JSON.stringify(saved.entries);
}

export function createMergeCollectionPages({rpc,context,onRender=()=>{}}) {
  let binding = null, sequence = 0, selected = null, page = null, busy = false, message = '';
  const key = ctx => JSON.stringify([ctx.key,!!ctx.ready,!!ctx.supported,ctx.source_workspace_id,
    ctx.job?.id,ctx.job?.plan_digest,ctx.job?.collection_details,ctx.job?.source_scope_id,ctx.job?.target_scope_id]);
  function clear() { sequence++; selected=null;page=null;busy=false;message=''; }
  function sync() { const next=key(context());if(next===binding)return false;clear();binding=next;return true; }
  function eligible() {
    sync(); const ctx=context();
    return ctx.ready && ctx.supported && id(ctx.job?.id) && digest(ctx.job?.plan_digest)
      && validCollectionMetadata(ctx.job?.collection_details) && !!ctx.job?.collection_details;
  }
  async function read(sourceItemId, collection, offset=0) {
    if (!eligible() || busy || !names.includes(collection) || !count(offset)) return false;
    const ctx=context(), job=ctx.job, row=job.target_changes?.find(row=>row.source_item_id===sourceItemId);
    if (!row || !row.collection_changes || offset>row.collection_changes[collection].total) return false;
    const token=++sequence, expected=binding;
    selected={sourceItemId,collection};page=null;busy=true;message='正在读取计划保存的集合明细。';onRender();
    const current=()=>token===sequence && expected===key(context());
    try {
      const result=await rpc.call(MERGE_COLLECTION_QUERY,{
        ...(ctx.source_workspace_id ? {source_workspace_id:ctx.source_workspace_id} : {}),
        job_id:job.id,plan_digest:job.plan_digest,expected_details_digest:job.collection_details.digest,
        source_item_id:sourceItemId,collection,offset,limit:20,
      });
      if (!current()) return false;
      if (!validPage(result,job,row,collection,offset,ctx.source_workspace_id ?? job.selection?.source_policy?.workspace_id)) {
        message='集合明细的身份、指纹、计数或分页不匹配；整页已拒绝。';return false;
      }
      page=result;message='显示计划创建时保存的明细；后续内容变化不会改写此页。';return true;
    } catch(error) {
      if (!current()) return false;
      message=error?.data?.code==='kb_merge_collection_unavailable'
        ? '此任务没有可用的保存明细，不能从当前目标重建历史。'
        : String(error?.message ?? error).slice(0,600)+'；没有自动重试或授权。';
      return false;
    } finally { if(current()){busy=false;onRender();} }
  }
  return {sync,read,available:eligible,
    reset(){clear();binding=key(context());},
    snapshot(){sync();return {selected:selected&&{...selected},page,busy,message};},
  };
}
