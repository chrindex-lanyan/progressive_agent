import {context,current,decimal} from './state.mjs';
import {$,status,setText,markBusy} from './views/dom.mjs';
import {el} from './renderers/safe.mjs';
import {formatLocalTime,formatRelativeTime} from './time.mjs';

const PAGE_LIMIT=50,SNIPPET_BYTES=1024,EXCERPT_LIMIT=SNIPPET_BYTES,READ_MAX_BYTES=4096;
const integer=value=>Number.isSafeInteger(value)&&value>=0;
function matchPreview(row) {
  // Search offsets are UTF-8 bytes. Trim by code point only after locating the match.
  const bytes=new TextEncoder().encode(row.text),decoder=new TextDecoder('utf-8',{ignoreBOM:true});
  const start=row.match_start-row.excerpt_start,end=row.match_end-row.excerpt_start;
  const before=Array.from(decoder.decode(bytes.subarray(0,start))),after=Array.from(decoder.decode(bytes.subarray(end)));
  const preview=el(document,'p',row.role==='tool'?'history-preview is-tool':'history-preview');
  const radius=64;
  preview.append((before.length>radius||row.excerpt_start?'…':'')+before.slice(-radius).join(''),
    el(document,'mark','',decoder.decode(bytes.subarray(start,end))),
    after.slice(0,radius).join('')+(after.length>radius||row.excerpt_end<row.text_bytes?'…':''));
  return preview;
}
function validReference(row,session) {
  if(!row||row.session_id!==session||typeof row.event_id!=='string'||!row.event_id
    ||row.text_version!=='visible_text_v1'||!/^[a-f0-9]{64}$/.test(row.text_sha256??'')
    ||!integer(row.text_bytes)||!['user','assistant','tool'].includes(row.role)
    ||typeof row.text!=='string'||row.instruction_authority!=='none')return false;
  try{return decimal(row.seq)>0n;}catch{return false;}
}
function validSource(row) {
  return typeof row.session_id==='string'&&row.session_id.length>0&&row.session_id.length<=36
    &&typeof row.session_title==='string'&&new TextEncoder().encode(row.session_title).length<=256
    &&typeof row.session_title_truncated==='boolean'&&['active','archived'].includes(row.session_lifecycle)
    &&integer(row.session_revision);
}
export function createSessionHistory(state,{rpc,onError}) {
  let epoch=-1,connection=-1,support=false,viewKey='',attempt=0,readAttempt=0,searching=false,reading=false,checkJob=null;
  let rows=[],cursor=null,selected=null,nextOffset=null;
  const scope=()=>$('history-scope').value==='workspace'?'workspace':'session';
  const lifecycle=()=>$('history-lifecycle').value||'all';
  const workspace=()=>state.workspaceLifecycle?.workspace_id??state.session?.workspace_id??null;
  const workspaceSupported=()=>state.capabilities.has('session.search.page')&&state.capabilities.has('session.metadata')&&!!workspace();
  const supported=()=>state.authenticated&&state.capabilities.has('session.event.get')&&(scope()==='workspace'
    ?workspaceSupported():!!state.session&&state.data?.metadata?.lifecycle!=='deleted'&&state.capabilities.has('session.search'));
  function clearReader() {
    readAttempt++;selected=null;nextOffset=null;reading=false;
    $('history-read-text').textContent='';$('history-read-reference').textContent='';status('history-read-status','');
  }
  function clearResults() {
    attempt++;rows=[];cursor=null;searching=false;checkJob=null;clearReader();
    const list=$('history-results');list.replaceChildren();list.scrollTop=0;
  }
  function render() {
    const key=[scope(),workspace(),lifecycle(),scope()==='session'?state.data?.metadata?.lifecycle??'':''].join('|');
    if(epoch!==state.epoch||connection!==state.connectionEpoch||support!==supported()||viewKey!==key) {
      const changed=epoch!==state.epoch;epoch=state.epoch;connection=state.connectionEpoch;support=supported();viewKey=key;clearResults();
      if(changed){$('history-query').value='';$('history-case').setAttribute('aria-pressed','false');}
      status('history-status','');
    }
    $('history-workspace-option').disabled=!workspaceSupported();
    $('history-lifecycle').hidden=scope()!=='workspace';$('history-lifecycle-label').hidden=scope()!=='workspace';
    setText($('history-scope-hint'),scope()==='workspace'?'不含已删除会话':'');
    $('history-controls').hidden=!supported();$('history-unavailable').hidden=!!supported();
    setText($('history-unavailable'),scope()==='workspace'?'工作区搜索暂不可用':'请先选择会话');
    $('history-search').disabled=!supported()||searching;
    markBusy($('history-search'),searching&&!cursor);
    markBusy($('history-more'),searching&&!!cursor);
    $('history-matches').hidden=!!selected;$('history-reader').hidden=!selected;
    $('history-more').hidden=cursor===null;$('history-more').disabled=searching;
    $('history-read-more').hidden=nextOffset===null;$('history-read-more').disabled=reading;
    $('history-read-start').disabled=reading;
  }
  function changed() {clearResults();status('history-status','');render();}
  function invalidate(message='来源会话状态已变化，请重新搜索。') {clearResults();render();status('history-status',message);}
  function draw(matches) {
    const labels={user:'用户',assistant:'助手',tool:'工具'};
    $('history-results').append(...matches.map(row=>{
      const item=el(document,'li','card');
      if(scope()==='workspace')item.append(el(document,'p','history-reference',(row.session_title||row.session_id)+(row.session_title_truncated?'…':'')));
      const details=el(document,'details'),head=el(document,'summary');
      head.title='引用与位置';
      const time=el(document,'span','history-time',formatRelativeTime(row.created_at)??'');
      time.title=formatLocalTime(row.created_at)??'';
      head.append(el(document,'strong','',labels[row.role]),time);
      details.append(head,el(document,'p','history-reference','#'+row.seq+' · '+row.session_id+' / '+row.event_id+' · UTF-8 '+row.match_start+'–'+row.match_end));
      const button=el(document,'button','','查看原文');button.type='button';button.dataset.historyEvent=row.event_id;
      button.onclick=()=>void read(row,row.excerpt_start);
      item.append(details,button,matchPreview(row));return item;
    }));
  }
  function sourceMatches(metadata,row) {
    return metadata?.session_id===row.session_id&&metadata.lifecycle===row.session_lifecycle
      &&integer(metadata.revision)&&metadata.revision===row.session_revision;
  }
  async function checkSources(list,valid) {
    const sources=[...new Map(list.map(row=>[row.session_id,row])).values()];
    // A workspace page has a bounded source count; limit concurrent metadata RPCs.
    for(let at=0;at<sources.length;at+=4) {
      if(!valid())return false;
      const chunk=sources.slice(at,at+4);
      const responses=await Promise.all(chunk.map(row=>rpc.call('session.metadata',{session_id:row.session_id})));
      if(!valid())return false;
      if(responses.some((metadata,i)=>!sourceMatches(metadata,chunk[i]))) {
        invalidate();return false;
      }
    }
    return valid();
  }
  async function search(more=false) {
    render();if(!supported()||searching||(more&&!cursor))return;
    const query=$('history-query').value,case_mode=$('history-case').getAttribute('aria-pressed')==='true'?'sensitive':'ascii_insensitive';
    if(!query.trim()||new TextEncoder().encode(query).length>256){status('history-status','请输入非空关键词，最多 256 UTF-8 字节。','is-error');return;}
    const mode=scope(),after=more?cursor:null;
    if(!more||mode==='workspace')clearResults();
    if(mode==='workspace')cursor=after;
    const ctx=context(state),generation=state.connectionEpoch,request=++attempt,space=workspace(),filter=lifecycle();
    const valid=()=>current(state,ctx)&&generation===state.connectionEpoch&&request===attempt&&supported()&&scope()===mode&&workspace()===space;
    searching=true;render();status('history-status','正在搜索…');
    try {
      const result=await rpc.call(mode==='workspace'?'session.search.page':'session.search',{
        ...(mode==='workspace'?{lifecycle:filter}:{session_id:ctx.session_id}),query,case_mode,limit:PAGE_LIMIT,snippet_bytes:SNIPPET_BYTES,...(after?{cursor:after}:{})});
      if(!valid())return;
      if((mode==='workspace'?result?.workspace_id!==space:result?.session_id!==ctx.session_id)||result.text_version!=='visible_text_v1'||!Array.isArray(result.matches)||result.matches.length>PAGE_LIMIT
        ||typeof result.has_more!=='boolean'||(result.has_more&&(typeof result.next_cursor!=='string'||!result.next_cursor||result.next_cursor===after||result.next_cursor.length>(mode==='workspace'?8192:4096)))
        ||(!result.has_more&&result.next_cursor!==null)||result.matches.some(row=>!validReference(row,mode==='workspace'?row.session_id:ctx.session_id)
          ||(mode==='workspace'&&(!validSource(row)||(filter!=='all'&&row.session_lifecycle!==filter)))
          ||![row.match_start,row.match_end,row.excerpt_start,row.excerpt_end].every(integer)
          ||row.match_start>=row.match_end||row.excerpt_start>row.match_start||row.excerpt_end<row.match_end||row.excerpt_end>row.text_bytes||row.excerpt_end-row.excerpt_start>EXCERPT_LIMIT
          ||new TextEncoder().encode(row.text).length!==row.excerpt_end-row.excerpt_start))throw Error('历史搜索响应无效');
      if(mode==='workspace'&&!await checkSources(result.matches,valid))return;
      rows.push(...result.matches);cursor=result.has_more?result.next_cursor:null;draw(result.matches);
      status('history-status',rows.length?'找到 '+rows.length+' 处':cursor?'本页无匹配 · 还有更多':'未找到匹配内容');
    }catch(error){if(valid()){if(mode==='workspace')clearResults();onError(error,'history-status');}}
    finally{if(valid()){searching=false;render();}else render();}
  }
  async function read(row,offset=0) {
    render();if(!supported()||!row||!integer(offset))return;
    const mode=scope();
    if(mode==='workspace'&&(!rows.includes(row)||!validSource(row)))return;
    const ctx=context(state),generation=state.connectionEpoch,request=++readAttempt,space=workspace(),source=mode==='workspace'?row.session_id:ctx.session_id;
    const valid=()=>current(state,ctx)&&generation===state.connectionEpoch&&request===readAttempt&&supported()&&scope()===mode&&workspace()===space;
    let moveFocus=false;
    reading=true;render();status('history-read-status','正在读取原文…');
    try {
      if(mode==='workspace'&&!await checkSources([row],valid))return;
      const result=await rpc.call('session.event.get',{session_id:source,event_id:row.event_id,offset,max_bytes:READ_MAX_BYTES,expected_text_sha256:row.text_sha256});
      if(!valid())return;
      if(!validReference(result,source)||result.event_id!==row.event_id||result.text_sha256!==row.text_sha256
        ||result.start_offset!==offset||!integer(result.next_offset)||result.next_offset<offset||result.next_offset>result.text_bytes
        ||new TextEncoder().encode(result.text).length!==result.next_offset-offset||result.next_offset-offset>READ_MAX_BYTES
        ||typeof result.end_of_event!=='boolean'||result.end_of_event!==(result.next_offset===result.text_bytes)
        ||(!result.end_of_event&&result.next_offset===offset))throw Error('历史原文响应无效');
      moveFocus=!selected&&$('history-results').contains(document.activeElement);
      if(selected!==row&&$('history-citation'))$('history-citation').open=false;
      selected=row;nextOffset=result.end_of_event?null:result.next_offset;
      const sourceLabel=$('history-source');
      if(sourceLabel)sourceLabel.textContent=(row.session_title||'事件原文')+' · '+({user:'用户',assistant:'助手',tool:'工具'}[row.role]??'消息');
      $('history-read-start').hidden=offset===0;
      $('history-read-text').textContent=result.text;
      $('history-read-text').scrollTop=0;
      $('history-read-reference').textContent=(mode==='workspace'?source+' · ':'')+'序号 '+result.seq+' · '+(formatLocalTime(result.created_at)??'')+' · '+result.event_id+' · UTF-8 '+offset+'–'+result.next_offset+' / '+result.text_bytes;
      status('history-read-status',result.end_of_event?'':'当前显示一段原文，可继续读取。');
    }catch(error){if(valid()){if(mode==='workspace')clearResults();else clearReader();onError(error,'history-read-status');}}
    finally{if(valid())reading=false;render();if(moveFocus)$('history-back').focus();}
  }
  function noteState(payload) {
    const id=payload?.session_id??payload?.session?.id,metadata=payload?.metadata;
    if(!state.authenticated||typeof id!=='string'||!['active','archived','deleted'].includes(metadata?.lifecycle))return;
    if(scope()==='session') {
      if(id===state.session?.id&&metadata.lifecycle==='deleted')invalidate();
      return;
    }
    const row=rows.find(row=>row.session_id===id);
    if((row&&!sourceMatches({...metadata,session_id:id},row))||(searching&&metadata.lifecycle==='deleted'))invalidate();
  }
  async function reconcile() {
    render();if(scope()!=='workspace'||!supported()||rows.length===0||checkJob)return;
    const job={},ctx=context(state),generation=state.connectionEpoch,request=attempt,space=workspace();
    const valid=()=>checkJob===job&&current(state,ctx)&&generation===state.connectionEpoch&&attempt===request&&scope()==='workspace'&&workspace()===space&&supported();
    checkJob=job;
    try {await checkSources(rows,valid);}
    catch(error){if(valid()){clearResults();render();onError(error,'history-status');}}
    finally{if(checkJob===job)checkJob=null;}
  }
  $('history-form').onsubmit=event=>{event.preventDefault();void search();};
  $('history-query').oninput=changed;
  $('history-case').onclick=()=>{
    const button=$('history-case');
    button.setAttribute('aria-pressed',String(button.getAttribute('aria-pressed')!=='true'));changed();
  };
  $('history-scope').onchange=changed;$('history-lifecycle').onchange=changed;
  $('history-more').onclick=()=>void search(true);
  $('history-back').onclick=()=>{
    const item=$('history-results').children[rows.indexOf(selected)];
    clearReader();render();
    item?.querySelector?.('button')?.focus({preventScroll:true});
  };
  $('history-read-more').onclick=()=>void read(selected,nextOffset);
  $('history-read-start').onclick=()=>void read(selected,0);
  return {render,search,read,changed,noteState,reconcile};
}
