// Read a bounded, consistent collection for an explicit proposal comparison.
export const REVIEW_RELATION_QUERY='kb.relation.query';
const LIMIT=100,MAX_ROWS=10000,MAX_BYTES=16*1024*1024;
const byteLength=value=>new TextEncoder().encode(JSON.stringify(value)).length;
export function createReviewRelations({rpc,context,validPage,onRender=()=>{}}) {
  let binding=null,sequence=0,busy=false,rows=null,message='',readCount=0;
  const key=ctx=>JSON.stringify([ctx.key,!!ctx.ready,!!ctx.supported,ctx.scope,ctx.target?.id,ctx.target?.revision]);
  function clear(){sequence++;busy=false;rows=null;message='';readCount=0;}
  function sync(){const next=key(context());if(next===binding)return false;clear();binding=next;return true;}
  function available(){sync();const ctx=context();return !!(ctx.ready&&ctx.supported&&ctx.target&&Number.isSafeInteger(ctx.target.revision));}
  async function read(){
    if(!available()||busy)return false;
    const ctx=context(),expected=binding,token=++sequence,target=ctx.target;
    busy=true;rows=null;readCount=0;message='正在读取当前关系集合…';onRender();
    const current=()=>token===sequence&&expected===key(context());
    const gathered=[],ids=new Set();let snapshot=null,total=null,used=0,last=null;
    try {
      for(let offset=0;;offset+=LIMIT){
        if(!current())return false;
        const params={scope:ctx.scope,item_id:target.id,relation_type:null,direction:'all',offset,limit:LIMIT,
          ...(snapshot?{snapshot}:{})};
        const result=await rpc.call(REVIEW_RELATION_QUERY,params);
        if(!current())return false;
        const page=validPage(result,ctx.scope,target.id,offset,LIMIT,params);
        if(!page||(total!==null&&page.total!==total))throw Error('关系响应的身份、分页或快照不匹配。');
        if(page.total>MAX_ROWS)throw Error('关系超过 10000 条，无法在此处形成完整差异；请分批整理。');
        total=page.total;snapshot=page.snapshot;
        for(const row of page.relations){
          if(ids.has(row.id)||(last&&(last.created_at>row.created_at||(last.created_at===row.created_at&&last.id>=row.id))))
            throw Error('关系分页出现重复或顺序变化，已丢弃本次读取。');
          ids.add(row.id);last=row;
        }
        used+=byteLength(page.relations);
        if(used>MAX_BYTES)throw Error('关系说明超过 16 MiB，无法在此处形成完整差异；请分批整理。');
        gathered.push(...page.relations);readCount=gathered.length;
        if(readCount===total)break;
        message='已读取 '+readCount+' / '+total+' 条关系…';onRender();
      }
      // The first query may have started after the displayed item changed.
      // Every relation/evidence write advances the affected item revisions.
      const item=await rpc.call('kb.item.get',{scope:ctx.scope,id:target.id});
      if(!current())return false;
      if(item?.scope!==ctx.scope||item?.item?.id!==target.id||item.item.revision!==target.revision)
        throw Error('目标版本已变化，请重新打开提案后比较。');
      rows=gathered;message='已完整读取 '+rows.length+' 条当前关系；入边保留，仅比较存储出边。';return true;
    } catch(error){
      if(!current())return false;
      rows=null;readCount=0;
      message=error?.data?.code==='kb_relation_snapshot_changed'
        ? '资料库在读取期间变化，本次关系已清空；请重新读取。'
        : String(error?.message??error).slice(0,500);
      return false;
    } finally {if(current()){busy=false;onRender();}}
  }
  return {sync,available,read,
    reset(){clear();binding=key(context());},
    cancel(){clear();binding=key(context());message='关系读取已取消。';onRender();},
    snapshot(){sync();return {busy,rows,message,readCount,complete:rows!==null};},
  };
}
