import {el,patchChildren} from '../renderers/safe.mjs';
import {context,current} from '../state.mjs';
import {readToolArguments} from './transcript-preview.mjs';

// A historical change is the evidence of a completed PA file operation.
// The current checkout (including git diff) can also contain the user's work.
function object(value){
  if(typeof value==='string'){
    try{value=JSON.parse(value);}catch{return null;}
  }
  return value&&typeof value==='object'&&!Array.isArray(value)?value:null;
}

function toolName(call){
  const name=call?.function?.name;
  return typeof name==='string'?name.replace('_','.'):null;
}

// Use the workspace host's path semantics, independent of the UI platform.
// Keep absolute and parent-relative history display-only.
function reviewPath(raw,windows){
  if(typeof raw!=='string'||!raw||/^(?:[\\/]|[A-Za-z]:)/.test(raw))return raw;
  // A literal ./@workspace.md is a project file. Only the bare name is virtual.
  if(['@blackboard.md','@workspace.md'].includes(raw.trim()))return null;
  const parts=(windows?raw.replaceAll('\\','/'):raw).split('/');
  if(parts.includes('..'))return raw;
  return parts.filter(part=>part&&part!=='.').join('/');
}

// Transcript arguments are immutable. Keep parsed text only while the original
// call survives in the loaded message window or session cache.
const parsedCalls=new WeakMap();
function argumentsOf(call){
  if(call.arguments_truncated)return null;
  if(!parsedCalls.has(call))parsedCalls.set(call,object(call.function.arguments));
  return parsedCalls.get(call);
}

// A preceding full read can provide the old side of an overwrite. Never use
// partial previews, or even complete reads from a different file version.
function readText(row,expected){
  if(!row||!expected)return null;
  const read=object(row.result.message?.content)?.result;
  if(!read||read.sha256!==expected||read.offset!==0)return null;
  if(Number.isSafeInteger(read.size)&&read.end===read.size&&read.preview_truncated===false&&typeof read.preview==='string')return read.preview;
  if(Number.isSafeInteger(read.bytes)&&read.next_offset===read.bytes&&read.truncated===false&&typeof read.content==='string')return read.content;
  return null;
}

function changeParts(operations){
  const parts=[];
  let previous;
  for(const op of operations){
    const {args,seq}=op;
    const continuous=!!previous?.sha&&previous.sha===args?.expected_sha256;
    const append=(old,next,note)=>{
      const last=parts.at(-1);
      if(continuous&&last&&old!==null&&last.next===old&&op.name===previous.name&&
        (op.name==='file.write'||(args.edits.length===1&&previous.args?.edits?.length===1))){
        last.next=next;
        last.seq=seq;
      }else parts.push({old,next,seq,note});
    };
    if(!args){
      append(null,null,op.note??'参数已截断，可在工具详情中查看。');
    }else if(op.name==='file.write'&&typeof args.content==='string'){
      const old=op.created?'':continuous&&previous.name==='file.write'&&typeof previous.args?.content==='string'
        ?previous.args.content:readText(op.read,args.expected_sha256);
      append(old,args.content);
    }else if(op.name==='file.edit'&&Array.isArray(args.edits)&&args.edits.length&&
      args.edits.every(e=>typeof e?.old==='string'&&typeof e.new==='string')){
      for(const edit of args.edits)append(edit.old,edit.new);
    }else append(null,null,'历史记录缺少可比较的内容。');
    previous=op;
  }
  return parts;
}

function fileSummary(path,operations,read){
  const file={
    key:path,path,status:operations[0].created?'A':'M',
    canOpen:path.trim()===path&&!/^(?:\/|[A-Za-z]:)|\\|(?:^|\/)\.\.(?:\/|$)/.test(path),
    resultId:operations.at(-1).id,
    includesResult:id=>operations.some(op=>op.id===id),
    revision:operations.length+':'+operations.at(-1).id+':'+(operations[0].read?.result?.event_id??''),
    get parts(){return changeParts(operations);},
  };
  if(read&&operations.some(op=>op.preview)){
    file.load=async signal=>{
      const loaded=[];
      let budget=512*1024;
      for(const op of operations){
        if(!op.preview){loaded.push(op);continue;}
        const page=budget>0?await read(op.preview,signal,budget):null;
        budget=page?budget-page.size:0;
        const args=object(page?.text);
        loaded.push({...op,args:args?.path===op.rawPath?args:null,preview:null,
          note:page?'历史参数不可用。':'参数较大，请展开工具详情查看。'});
      }
      return fileSummary(path,loaded);
    };
  }
  return file;
}

// Entries are already paired by transcriptRows. A page gap is an absolute
// boundary, even if both fragments belong to the same long user turn.
export function collectTurnChanges(entries,read){
  const turns=[];
  const reads=new Map();
  let start,anchor,files;
  function finish(gap){
    if(!files?.size)return;
    const item=start.row.item??start.row.source??start.row.result;
    const index=start.turnMeta.turnIndex;
    turns.push({
      key:item.event_id,label:index?'第 '+index+' 轮':'序号 '+item.seq,
      partial:gap||!start.turnMeta.userTurn,anchor:anchor.key,
      files:Array.from(files,([path,ops])=>fileSummary(path,ops,read)),
    });
  }
  for(const entry of entries){
    const gap=start&&start.segmentIndex!==entry.segmentIndex;
    if(!start||gap||entry.turnMeta.userTurn){
      finish(!!gap);
      if(gap)reads.clear();
      files=new Map();start=entry;
    }
    anchor=entry;
    const {call,result,source,index}=entry.row;
    if(!call||!result||source?.message?.role!=='assistant')continue;
    const name=toolName(call);
    if(name!=='file.edit'&&name!=='file.write'&&name!=='file.read')continue;
    const args=argumentsOf(call);
    const rawPath=args?.path??call.display_path;
    const windows=source.windows_paths===true;
    if(name==='file.read'){
      const path=reviewPath(args?.path,windows);
      if(path)reads.set(path,entry.row);
      continue;
    }
    const receipt=result.file_receipt??object(result.message?.content);
    if(receipt?.status!=='completed'||(result.tool_effect??receipt.effect)!=='confirmed')continue;
    if(args?.expected_sha256&&args.expected_sha256===receipt.result?.sha256)continue;
    const path=reviewPath(rawPath??receipt.result?.path,windows);
    if(typeof path!=='string'||!path)continue;
    if(!files.has(path))files.set(path,[]);
    files.get(path).push({
      name,args,rawPath,id:result.event_id,seq:result.seq,sha:receipt.result?.sha256,
      created:name==='file.write'&&(receipt.result?.created??args?.create_new)===true,
      read:name==='file.write'?reads.get(path):null,
      preview:call.arguments_truncated?{event_id:source.event_id,tool_call_index:index}:null,
    });
  }
  finish(false);
  return turns.reverse();
}

export function createTurnChanges(state,{rpc,onTurnChanges,openTurnChange}){
  let visible=new Map();
  function sync(entries,canExpand){
    const ctx=context(state),workspace=state.workspaceId,connection=state.connectionEpoch;
    const valid=()=>current(state,ctx)&&state.workspaceId===workspace&&state.connectionEpoch===connection;
    const read=async (params,signal,budget)=>{
      if(!valid())throw Error('会话已切换。');
      const page=await readToolArguments(rpc,{...params,session_id:ctx.session_id},signal,budget);
      if(!valid())throw Error('会话已切换。');
      return page;
    };
    const turns=collectTurnChanges(entries,canExpand?read:null);
    for(const turn of turns)for(const file of turn.files)if(file.load)file.revision+=':'+connection;
    const byAnchor=new Map(turns.map(turn=>[turn.anchor,turn]));
    onTurnChanges?.(turns);
    const previous=visible;
    visible=new Map();
    return (doc,anchor,painted)=>{
      const turn=byAnchor.get(anchor?.key);
      if(!turn)return;
      const details=previous.get(turn.key)??el(doc,'details','turn-changes');
      const summary=details.children[0]??el(doc,'summary','turn-changes-summary');
      const label=(turn.partial?'已加载的改动':'本轮改动')+' · '+turn.files.length+' 个文件';
      if(summary.textContent!==label)summary.textContent=label;
      const rows=turn.files.map((file,i)=>{
        const button=details.children[i+1]??el(doc,'button','turn-change-file');
        button.type='button';
        button.dataset.status=file.status;
        button.title='查看改动 · '+file.path;
        if(button.textContent!==file.path)button.textContent=file.path;
        button.onclick=()=>openTurnChange?.(turn,file);
        return button;
      });
      patchChildren(details,[summary,...rows]);
      visible.set(turn.key,details);
      painted.push(details);
    };
  }
  function clear(){
    visible.clear();onTurnChanges?.([]);
  }
  return {sync,clear};
}
