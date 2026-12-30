import {context,current,operationId} from './state.mjs';
import {sha256} from './sha256.mjs';
import {copyTextButton} from './renderers/messages.mjs';
import {$,cancelStatusAutoClear,scheduleStatusAutoClear,status} from './views/dom.mjs';

export function downloadFile(blob, filename, isCurrent) {
  const anchor=document.createElement('a');
  const url=URL.createObjectURL(blob);
  try {
    if(!isCurrent())return null;
    anchor.href=url;
    anchor.download=filename;
    document.body.append(anchor);
    anchor.click();
    return url;
  } finally {
    anchor.remove();
    setTimeout(()=>URL.revokeObjectURL(url),1000);
  }
}

// Tie completion to the visible status text. Clearing the panel or starting
// another export invalidates the receipt without keeping per-session jobs.
const downloads=new WeakMap();
export function showDownload(node, url, filename, summary='') {
  cancelStatusAutoClear(node);
  node.title='';
  node.className='status';
  const started='已发起下载 · '+filename+summary;
  if(globalThis.document?.documentElement?.dataset?.desktopShell==='true') {
    // The shell can fall back to the system download handler without a callback.
    node.textContent=started+'，请检查保存位置或下载目录';
    downloads.set(node.firstChild,{url,summary});
  } else {
    node.textContent=started+'，请在浏览器下载记录中查看';
  }
}

export function finishDownload(event) {
  const {detail}=event;
  for(const id of ['export-status','audit-export-status']){
    const node=$(id);
    const pending=downloads.get(node?.firstChild);
    if(!pending||pending.url!==detail?.url)continue;
    const result=detail.result;
    if((result?.status==='saved'||result?.status==='unconfirmed')&&typeof result.path==='string'&&result.path){
      const saved=result.status==='saved';
      node.className=saved?'status is-ok':'status is-warn';
      node.textContent=(saved?'已保存到 ':'未确认保存结果，请检查 ')+result.path+pending.summary;
      node.append(copyTextButton(document,result.path,'复制文件路径'));
    }else if(result?.status==='cancelled'){
      node.textContent='已取消保存';
      scheduleStatusAutoClear(node,node.textContent);
    }else{
      node.className='status is-error';
      node.textContent='文件未能保存，请重新导出';
    }
  }
}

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
    const raw=decode(part.data_base64);
    if(strictPages&&(part.bytes!==ref.bytes||part.next_offset!==offset+raw.length||typeof part.eof!=='boolean'||raw.length>49152))throw new Error('资产分块元数据不一致');
    if(offset+raw.length>bytes.length)throw new Error('导出字节数超出引用');
    for(let i=0;i<raw.length;i++)bytes[offset++]=raw.charCodeAt(i);
    onProgress(offset,bytes.length);
    if(part.eof===true){if(offset!==bytes.length)throw new Error('导出字节数不匹配');break;}
    if(!raw.length||part.next_offset!==offset)throw new Error('导出分块游标不连续');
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
    state.exportContext=ctx;state.busy.add('export');render();
    $('export-status').title='';
    status('export-status','正在导出…');
    try{
      const meta=await rpc.call('session.export',{session_id:ctx.session_id,operation_id:ctx.operation_id,format},75000);
      if(!valid(ctx))return;
      ctx.export_id=meta.export_id;
      let progress=-1;
      const bytes=await collectArchive({rpc,meta,ctx,isCurrent:()=>valid(ctx),onProgress:(n,total)=>{
        const percent=total?Math.floor(n*100/total):100;
        if(progress===percent)return;
        progress=percent;
        status('export-status',percent===100?'正在校验…':'正在导出 · '+percent+'%');
      }});
      if(!valid(ctx))return;
      if(!bytes){status('export-status','已停止下载');return;}
      const fallback=format==='markdown'?'session-export.md':'session-export.json';
      const filename=String(meta.filename??fallback).replace(/[^A-Za-z0-9._-]/g,'_').slice(0,120)||fallback;
      const mediaType=typeof meta.media_type==='string'&&meta.media_type?meta.media_type:(format==='markdown'?'text/markdown; charset=utf-8':'application/json');
      const url=downloadFile(new Blob([bytes],{type:mediaType}),filename,()=>valid(ctx)&&!ctx.cancel_requested);
      if(url&&valid(ctx))showDownload($('export-status'),url,filename);
    }catch(e){
      if(valid(ctx))onError(e,'export-status');
    }finally{if(valid(ctx)){state.busy.delete('export');render();}}
  }
  return {load:start,start};
}
