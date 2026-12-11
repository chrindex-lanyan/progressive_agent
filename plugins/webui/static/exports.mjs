import {context,current,operationId} from './state.mjs';
import {sha256} from './sha256.mjs';
import {$,status} from './views/dom.mjs';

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
  function valid(ctx){return current(state,ctx)&&state.exportContext===ctx;}
  async function start(){
    if(!state.session||state.busy.has('export')||!state.capabilities.has('session.export'))return;
    const rawFormat=$('export-format')?.value;
    const format=rawFormat==='markdown'?'markdown':'json';
    const ctx={...context(state),operation_id:operationId(),export_id:null,cancel_requested:false};
    state.exportContext=ctx;state.busy.add('export');render();status('export-status','正在导出…');
    try{
      const meta=await rpc.call('session.export',{session_id:ctx.session_id,operation_id:ctx.operation_id,format},75000);
      if(!valid(ctx))return;
      ctx.export_id=meta.export_id;
      const bytes=await collectArchive({rpc,meta,ctx,isCurrent:()=>valid(ctx),onProgress:(n,total)=>status('export-status','下载并校验：'+n+' / '+total+' 字节')});
      if(!valid(ctx))return;
      if(!bytes){status('export-status','已停止下载');return;}
      const fallback=format==='markdown'?'session-export.md':'session-export.json';
      const filename=String(meta.filename??fallback).replace(/[^A-Za-z0-9._-]/g,'_').slice(0,120)||fallback;
      const mediaType=typeof meta.media_type==='string'&&meta.media_type?meta.media_type:(format==='markdown'?'text/markdown; charset=utf-8':'application/json');
      const url=URL.createObjectURL(new Blob([bytes],{type:mediaType}));
      try{if(!valid(ctx)||ctx.cancel_requested)return;const a=document.createElement('a');a.href=url;a.download=filename;document.body.append(a);a.click();a.remove();}finally{setTimeout(()=>URL.revokeObjectURL(url),1000);}
      status('export-status','已导出 '+filename+'（'+bytes.length+' B）','is-ok');
    }catch(e){
      if(valid(ctx))onError(e,'export-status');
    }finally{if(valid(ctx)){state.busy.delete('export');render();}}
  }
  return {load:start,start};
}
