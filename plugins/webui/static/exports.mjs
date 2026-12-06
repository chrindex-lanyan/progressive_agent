import {context,current,operationId} from './state.mjs';
import {sha256} from './sha256.mjs';
import {$,status,option} from './views/dom.mjs';
export async function collectArchive({rpc,meta,ctx,isCurrent,onProgress=()=>{},decode=globalThis.atob,digest=globalThis.crypto?.subtle,strictPages=false}) {
  const ref=meta?.archive;
  if(!ref||!Number.isSafeInteger(ref.bytes)||ref.bytes<0||ref.bytes>128*1024*1024||!/^[0-9a-f]{64}$/i.test(ref.sha256))throw new Error('导出引用不合法或超过 128 MiB 浏览器上限');
  const bytes=new Uint8Array(ref.bytes);let offset=0;
  for(let page=0;page<4096;page++){
    if(!isCurrent()||ctx.cancel_requested)return null;
    const params={session_id:ctx.session_id,reference:{sha256:ref.sha256,bytes:ref.bytes},offset,limit:49152};if(ctx.export_id)params.export_id=ctx.export_id;
    const part=await rpc.call('session.asset',params);
    if(!isCurrent()||ctx.cancel_requested)return null;
    if(typeof part.data_base64!=='string')throw new Error('导出分块缺少数据');
    const raw=decode(part.data_base64);const chunk=Uint8Array.from(raw,c=>c.charCodeAt(0));
    if(strictPages&&(part.bytes!==ref.bytes||part.next_offset!==offset+chunk.length||typeof part.eof!=='boolean'||chunk.length>49152))throw new Error('资产分块元数据不一致');
    if(offset+chunk.length>bytes.length)throw new Error('导出字节数超出引用');
    bytes.set(chunk,offset);offset+=chunk.length;onProgress(offset,bytes.length);
    if(part.eof===true){if(offset!==bytes.length)throw new Error('导出字节数不匹配');break;}
    if(!chunk.length||part.next_offset!==offset)throw new Error('导出分块游标不连续');
    if(page===4095)throw new Error('导出分块超过上限');
  }
  const hash=await sha256(bytes,{subtle:digest,isCurrent:()=>isCurrent()&&!ctx.cancel_requested});
  if(hash===null)return null;
  if(hash!==ref.sha256.toLowerCase())throw new Error('SHA-256 校验失败，下载已阻止');
  return isCurrent()&&!ctx.cancel_requested?bytes:null;
}
export function createExports({state,rpc,render,onError}){
  let options=null;
  function valid(ctx){return current(state,ctx)&&state.exportContext===ctx;}
  async function load(){
    if(!state.session||!state.capabilities.has('session.export'))return;
    if(!state.capabilities.has('session.export.options'))return start(true);
    const ctx=context(state);status('export-status','正在读取导出选项…');
    try{const result=await rpc.call('session.export.options',{});if(!current(state,ctx))return;options=result;
      $('export-mode').replaceChildren(...(result.redaction_modes??[]).filter(x=>['full','metadata_only'].includes(x)).map(x=>option(x,x==='full'?'Full · 含敏感原文':'MetadataOnly · 脱敏元数据')));
      $('export-options').hidden=false;status('export-status','完整导出含会话原文。读取过受限原图的会话可导出脱敏元数据，完整保留请使用停机备份。');
    }catch(e){if(current(state,ctx))onError(e,'export-status');}
  }
  async function start(legacy=false){
    if(!state.session||state.busy.has('export')||!state.capabilities.has('session.export'))return;
    const mode=$('export-mode').value;
    if(!legacy&&(!options?.redaction_modes?.includes(mode)||!['full','metadata_only'].includes(mode)))return status('export-status','请先读取并选择服务端导出模式','is-error');
    const ctx={...context(state),operation_id:operationId(),export_id:null,cancel_requested:false,serverStatus:null};state.exportContext=ctx;state.busy.add('export');render();status('export-status','正在构建临时导出… 不会自动重试');
    try{
      const params=legacy?{session_id:ctx.session_id}:{session_id:ctx.session_id,operation_id:ctx.operation_id,redaction:mode};
      const meta=await rpc.call('session.export',params,Math.min(610000,Math.max(75000,((options?.settings?.max_build_seconds??60)+15)*1000)));
      if(!valid(ctx))return;ctx.export_id=meta.export_id;ctx.serverStatus=null;
      const bytes=await collectArchive({rpc,meta,ctx,isCurrent:()=>valid(ctx),onProgress:(n,total)=>status('export-status','下载并校验：'+n+' / '+total+' 字节')});
      if(!valid(ctx))return;if(!bytes){status('export-status','已停止本地下载；服务端取消完成情况以服务端状态为准');return;}
      const filename=String(meta.filename??'session-export.zip').replace(/[^A-Za-z0-9._-]/g,'_').slice(0,120)||'session-export.zip';
      const url=URL.createObjectURL(new Blob([bytes],{type:'application/zip'}));
      try{if(!valid(ctx)||ctx.cancel_requested)return;const a=document.createElement('a');a.href=url;a.download=filename;document.body.append(a);a.click();a.remove();}finally{setTimeout(()=>URL.revokeObjectURL(url),1000);}
      status('export-status','已创建下载：'+filename+' · sha256 校验通过 · '+bytes.length+' 字节。临时导出不是完整备份。'+(mode==='metadata_only'?'MetadataOnly 不可精确回放。':''),'is-ok');
    }catch(e){
      if(!valid(ctx))return;
      if(e.data?.metadata_only_available===true&&options?.redaction_modes?.includes('metadata_only')){
        $('export-mode').value='metadata_only';
        status('export-status','此会话读取过受限原图。已选中脱敏元数据，可再次点击导出。要保留完整历史，请使用停机备份。','is-error');
      }else onError(e,'export-status');
    }finally{if(valid(ctx)){ctx.serverStatus=null;state.busy.delete('export');render();}}
  }
  async function cancel(){
    const ctx=state.exportContext;if(!ctx||!valid(ctx)||!state.capabilities.has('session.export.cancel')||state.busy.has('cancel-export'))return;
    state.busy.add('cancel-export');ctx.cancel_requested=true;ctx.serverStatus=null;render();
    try{const result=await rpc.call('session.export.cancel',{session_id:ctx.session_id,operation_id:ctx.operation_id});if(!valid(ctx))return;
      status('export-status',result.effective===true?'已请求取消；服务端可能仍在收尾，不能据此声称暂存产物已删除。':'本地下载已停止；服务端未确认取消生效：'+String(result.state??result.export_state??'unknown'));
    }catch(e){if(valid(ctx))onError(e,'export-status');}finally{if(valid(ctx)){state.busy.delete('cancel-export');render();}}
  }
  async function inspect(){
    const ctx=state.exportContext;if(!ctx||!valid(ctx)||!state.capabilities.has('session.export.status')||state.busy.has('export-status'))return;
    state.busy.add('export-status');render();
    try{const result=await rpc.call('session.export.status',{session_id:ctx.session_id,operation_id:ctx.operation_id});if(!valid(ctx))return;ctx.serverStatus=null;status('export-status','服务端导出状态：'+JSON.stringify(result).slice(0,2000));}
    catch(e){if(valid(ctx))onError(e,'export-status');}finally{if(valid(ctx)){state.busy.delete('export-status');render();}}
  }
  return {load,start:()=>start(false),cancel,inspect};
}
