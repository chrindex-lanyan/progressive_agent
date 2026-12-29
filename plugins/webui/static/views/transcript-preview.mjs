import {context,current} from '../state.mjs';
import {el,patchChildren} from '../renderers/safe.mjs';

export const TRANSCRIPT_PREVIEW='session.transcript.preview';
const WINDOW_BYTES=64*1024, RETAINED_WINDOWS=8, EDGE=192;
export const TRANSCRIPT_PREVIEW_RETAINED_WINDOWS=RETAINED_WINDOWS;
const byteCount=new Intl.NumberFormat();

function readWindow(value,direction,cursor,total,thinking){
  const {content,start_byte:start,end_byte:end,total_bytes:size}=value??{};
  if(typeof content!=='string'||content.length>WINDOW_BYTES||
    ![start,end,size].every(n=>Number.isSafeInteger(n)&&n>=0)||start>end||end>size||
    end-start>WINDOW_BYTES||new TextEncoder().encode(content).length!==end-start||
    (size>0&&start===end)||(total!==null&&size!==total)||
    (direction==='before'?end!==cursor:direction==='after'?start!==cursor:thinking?end!==size:start!==0)){
    throw Error('invalid transcript preview window');
  }
  return {content,start,end,size};
}

// The change viewer needs valid JSON, unlike the scrolling raw preview.
// Only assemble complete arguments, up to the same retained byte budget.
export async function readToolArguments(rpc,params,signal,budget){
  let total=null,cursor=0;
  const pages=[];
  do{
    signal?.throwIfAborted();
    const query={...params,section:'tool_arguments'};
    if(cursor)query.from_byte=cursor;
    const value=await rpc.call(TRANSCRIPT_PREVIEW,query,undefined,signal);
    const page=readWindow(value,cursor?'after':'initial',cursor,total,false);
    total=page.size;
    if(total>budget||total>WINDOW_BYTES*RETAINED_WINDOWS)return null;
    pages.push(page.content);
    cursor=page.end;
  }while(cursor<total);
  return {text:pages.join(''),size:total};
}

// Keep a bounded run of adjacent windows for the one open viewport. The
// transcript cache never keeps the large text.
export function createTranscriptPreview(state,root,{rpc,onUnauthorized}){
  let active=null;
  const bindings=new WeakMap();
  const available=()=>!!rpc&&state.authenticated&&!!state.session?.id&&state.capabilities.has(TRANSCRIPT_PREVIEW);
  function release(close=true){
    if(!active)return;
    const {fold,body,note,buttons,request,pages}=active;active=null;
    request?.abort();pages.length=0;body.replaceChildren();body.hidden=true;
    note.textContent='';buttons.hidden=true;fold.setAttribute('aria-busy','false');
    if(close)fold.open=false;
  }
  function valid(handle){
    return !!handle&&active===handle&&available()&&current(state,handle.ctx)&&state.workspaceId===handle.workspace
      &&state.connectionEpoch===handle.connection&&root.contains(handle.fold)&&handle.fold.open;
  }
  function sync(){if(active&&!valid(active))release();}
  function atEdge(body,direction){
    return direction==='before'?body.scrollTop<=EDGE:body.scrollHeight-body.clientHeight-body.scrollTop<=EDGE;
  }
  function updateButtons(handle){
    const {pages,before,after,total,buttons,request}=handle;
    buttons.hidden=!pages.length||(pages.length===1&&pages[0].end-pages[0].start===total);
    before.setAttribute('aria-disabled',String(!!request||pages[0]?.start===0));
    after.setAttribute('aria-disabled',String(!!request||pages.at(-1)?.end===total));
  }
  function moveViewport(handle,page,direction,jump){
    const {body,pages}=handle;
    // Use a retained span as the anchor, not the total scroll height: the
    // opposite edge may simultaneously be removed and long lines can wrap.
    const anchor=direction==='before'?pages[0]?.node:pages.at(-1)?.node;
    const top=anchor?.getBoundingClientRect?.().top;
    if(direction==='before')pages.unshift(page);else pages.push(page);
    if(pages.length>RETAINED_WINDOWS){if(direction==='before')pages.pop();else pages.shift();}
    patchChildren(body,pages.map(part=>part.node));body.hidden=false;
    if(direction==='initial')body.scrollTop=handle.thinking?body.scrollHeight:0;
    else if(jump){
      const start=page.node.getBoundingClientRect?.().top, viewTop=body.getBoundingClientRect?.().top;
      if(start!==undefined&&viewTop!==undefined)body.scrollTop+=start-viewTop;
    }else if(top!==undefined){
      body.scrollTop+=anchor.getBoundingClientRect().top-top;
    }
    handle.lastTop=body.scrollTop;
  }
  async function load(handle,direction,jump=false){
    if(!valid(handle)||handle.request||(!jump&&handle.failed===direction))return;
    const {fold,body,note,pages,params,ctx}=handle;
    const cursor=direction==='before'?pages[0]?.start:direction==='after'?pages.at(-1)?.end:null;
    if((direction==='before'&&!(cursor>0))||(direction==='after'&&!(cursor<handle.total&&cursor>=0)))return;
    const query={session_id:ctx.session_id,...params};
    if(direction==='before')query.before_byte=cursor;
    if(direction==='after')query.from_byte=cursor;
    const request=new AbortController();handle.request=request;
    fold.setAttribute('aria-busy','true');updateButtons(handle);note.textContent='正在读取…';
    try{
      const result=await rpc.call(TRANSCRIPT_PREVIEW,query,undefined,request.signal);
      if(!valid(handle)||handle.request!==request)return;
      const {content,start,end,size}=readWindow(result,direction,cursor,handle.total,handle.thinking);
      handle.total=size;handle.failed=null;
      // A wheel request can finish after the user reverses direction. Do not
      // evict text they have scrolled back to while the read was in flight.
      if(jump||direction==='initial'||pages.length<RETAINED_WINDOWS||atEdge(body,direction)){
        const node=el(handle.doc,'span','transcript-window-part',content);
        moveViewport(handle,{node,start,end},direction,jump);
      }
      const first=pages[0].start,last=pages.at(-1).end;
      note.textContent=size===0?'没有正文。':`显示字节 ${byteCount.format(first+1)}–${byteCount.format(last)} / ${byteCount.format(size)}`;
    }catch(error){
      if(!valid(handle)||handle.request!==request)return;
      if(error?.status===401){release();onUnauthorized?.(error);return;}
      handle.failed=direction;
      note.textContent=direction==='initial'?'无法读取此内容，收起后可重试。':'无法读取相邻内容，可用上方按钮重试。';
    }finally{
      if(valid(handle)&&handle.request===request){handle.request=null;fold.setAttribute('aria-busy','false');updateButtons(handle);}
    }
  }
  const previewUi=node=>typeof node?.className==='string'
    &&/(?:^|\s)(?:transcript-window-buttons|transcript-preview-status)(?:\s|$)/.test(node.className);
  function bind(doc,fold,body,params){
    // A late result can change which section owns the one active preview. Keep
    // the existing details/content nodes, detach prior listeners, and replace
    // only the preview controls.
    bindings.get(fold)?.();
    bindings.delete(fold);
    if(active?.fold===fold)release(false);
    for(const child of [...fold.children])if(previewUi(child))child.remove();
    fold.setAttribute('aria-busy','false');
    if(!params){fold.dataset.lazyPreview='false';return;}
    const note=el(doc,'p','hint transcript-preview-status');note.setAttribute('role','status');
    const buttons=el(doc,'div','transcript-window-buttons');buttons.setAttribute('role','group');buttons.setAttribute('aria-label','长内容预览分段');
    const before=el(doc,'button','','更早一段'),after=el(doc,'button','','后一段');before.type=after.type='button';
    buttons.append(before,after);buttons.hidden=true;fold.append(buttons,note);
    fold.dataset.lazyPreview='true';body.hidden=true;body.setAttribute('data-preview-viewport','');
    const ctx=context(state),workspace=state.workspaceId;
    const get=()=>active?.fold===fold?active:null;
    const step=(direction,jump=false)=>{const handle=get();if(handle?.pages.length&&(jump||atEdge(body,direction)))return load(handle,direction,jump);};
    before.onclick=()=>step('before',true);after.onclick=()=>step('after',true);
    const onScroll=()=>{
      const handle=get();if(!handle)return;
      const top=body.scrollTop,previous=handle.lastTop;handle.lastTop=top;
      if(top!==previous)void step(top<previous?'before':'after');
    };
    // At the native scroll boundary wheel/key input may not emit `scroll`.
    const onWheel=event=>{if(!event.ctrlKey&&event.deltaY)return step(event.deltaY<0?'before':'after');};
    const onKeydown=event=>{
      if(event.ctrlKey||event.metaKey||event.altKey)return;
      if(['ArrowUp','PageUp','Home'].includes(event.key))return step('before');
      if(['ArrowDown','PageDown','End'].includes(event.key))return step('after');
    };
    const begin=()=>{
      if(!available()||!current(state,ctx)||state.workspaceId!==workspace||!root.contains(fold)||get())return;
      release();
      const handle={fold,body,note,buttons,before,after,doc,params,ctx,workspace,connection:state.connectionEpoch,
        request:null,pages:[],failed:null,total:null,lastTop:0,thinking:params.section==='thinking'};
      active=handle;
      return load(handle,'initial');
    };
    const onToggle=()=>{
      if(!fold.open){if(get())release(false);return;}
      return begin();
    };
    body.addEventListener('scroll',onScroll,{passive:true});
    body.addEventListener('wheel',onWheel,{passive:true});
    body.addEventListener('keydown',onKeydown);
    fold.addEventListener('toggle',onToggle);
    bindings.set(fold,()=>{
      fold.removeEventListener?.('toggle',onToggle);
      body.removeEventListener?.('scroll',onScroll);
      body.removeEventListener?.('wheel',onWheel);
      body.removeEventListener?.('keydown',onKeydown);
    });
    // Re-binding a lazy viewport under an already-open disclosure must start
    // its first read now; a new disclosure is opened later and fires `toggle`.
    if(fold.open&&!fold.hidden)return begin();
  }
  return {available,bind,sync,release};
}
