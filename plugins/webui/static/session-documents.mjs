import {context,current} from './state.mjs';
import {el} from './renderers/safe.mjs';
import {validInputDocuments} from './document-uploads.mjs';
import {uploadId} from './upload-drafts.mjs';
import {inputDocumentPreviewFormats} from './artifacts.mjs';

const METHOD='session.input.documents.page', PAGE_SIZE=32;
const closed=(value,fields)=>value&&typeof value==='object'&&!Array.isArray(value)
  &&Object.keys(value).length===fields.length&&fields.every(field=>Object.hasOwn(value,field));
const cursor=value=>typeof value==='string'&&value.length>0&&value.length<=1024
  &&new TextEncoder().encode(value).length<=1024;
const key=(input,document)=>input+':'+document;

function checkedPage(result,requested){
  if(!closed(result,['items','next_cursor'])||!Array.isArray(result.items)||result.items.length>PAGE_SIZE
    ||(result.next_cursor!==null&&(!cursor(result.next_cursor)||result.next_cursor===requested||!result.items.length))
    ||!result.items.every(item=>closed(item,['input_id','operation_id','consumed_by','document'])
      &&uploadId(item.input_id)&&uploadId(item.operation_id)&&(item.consumed_by===null||uploadId(item.consumed_by))
      &&validInputDocuments([item.document]))
    ||new Set(result.items.map(item=>item.document.document_id)).size!==result.items.length){
    throw Error('会话文档列表无效');
  }
  return result;
}

export function createSessionDocuments(state,{rpc,documentNodes,onChange=()=>{},onClose=()=>{}}){
  let view=null, rendered='';
  const available=()=>state.authenticated&&!!state.session?.id&&state.capabilities.has(METHOD);
  const live=entry=>view===entry&&available()&&current(state,entry.ctx)&&entry.connection===state.connectionEpoch;
  function clear(){view=null;rendered='';}
  function sync(){if(view&&!live(view))clear();}
  function change(entry){entry.revision++;onChange();}
  function close(){clear();onChange();onClose();}
  function open(){sync();if(!view)return load();}
  async function load(next=false){
    sync();
    if(!available()||view?.busy)return;
    const pageCursor=next?view?.next:null;
    if(next&&!pageCursor)return;
    if(!view)view={ctx:context(state),connection:state.connectionEpoch,items:[],next:null,busy:false,error:false,revision:0};
    const entry=view;
    entry.busy=true;entry.error=false;change(entry);
    try{
      const result=checkedPage(await rpc.call(METHOD,{session_id:entry.ctx.session_id,limit:PAGE_SIZE,
        ...(pageCursor?{cursor:pageCursor}:{})}),pageCursor);
      if(!live(entry))return;
      entry.items=result.items;entry.next=result.next_cursor;
    }catch{
      if(live(entry))entry.error=true;
    }finally{
      if(live(entry)){entry.busy=false;entry.revision++;onChange();}
    }
  }
  function render(doc,host,transcript){
    sync();
    const shown=available(), entry=view;
    host.hidden=!shown;
    if(!shown){host.replaceChildren();rendered='';return;}
    const displayed=new Set([...transcript.querySelectorAll('.input-document[data-document-id]')].map(node=>
      key(node.closest('[data-event-id]')?.dataset.eventId,node.dataset.documentId)));
    const signature=JSON.stringify([state.epoch,state.connectionEpoch,state.capabilities.has('session.asset'),
      inputDocumentPreviewFormats(state),entry?.revision??null,[...displayed]]);
    if(signature===rendered)return;
    rendered=signature;
    const button=(text,action,disabled=false)=>{
      const element=el(doc,'button','',text);
      element.type='button';element.disabled=disabled;element.onclick=action;return element;
    };
    if(!entry){host.replaceChildren(button('会话文档',()=>load()));return;}
    const actions=el(doc,'div','artifact-actions');
    actions.append(button('查看最新文档',()=>load(),entry.busy),
      button('下一页',()=>load(true),entry.busy||!entry.next),
      button('收起列表',close));
    const items=entry.items.filter(item=>!displayed.has(key(item.input_id,item.document.document_id)));
    const note=entry.busy?'正在读取会话文档…'
      :entry.error?'无法读取会话文档，请手动重试。'
      :!entry.items.length?'此页没有会话文档。'
      :!items.length?'此页文档已在对话记录中显示。':'会话文档 · 已接受的原件';
    const status=el(doc,'p','hint',note);
    status.setAttribute('role','status');
    const rows=items.flatMap(item=>{
      const nodes=documentNodes(doc,[item.document]);
      for(const node of nodes)node.append(el(doc,'p','hint',item.consumed_by===null?'待处理输入':'已纳入运行'));
      return nodes;
    });
    host.replaceChildren(actions,status,...rows);
  }
  return {open,load,close,clear,sync,render};
}
