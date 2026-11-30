import {context,current} from './state.mjs';
import {$,status} from './views/dom.mjs';
import {el} from './renderers/safe.mjs';
import {formatLocalTime} from './time.mjs';

const READ='session.progress.get';
const documentFields=['goals','constraints','established_facts','hypotheses','unknowns','completed_operations','pending','blockers','next_actions'];

// Older versions already store a structured checkpoint. Show a reading view
// and at most a fixed attribution label, never generator metadata or evidence.
function report(result,session){
  if(result?.session_id!==session||result.scope!=='session_main'||!Number.isSafeInteger(result.revision)||result.revision<0)throw Error('进展记录范围不匹配');
  const row=result.summary;
  if(row==null&&result.revision===0)return null;
  if(!row||row.session_id!==session||row.scope!=='session_main'||row.revision!==result.revision)throw Error('进展记录身份不匹配');
  const d=row.document,localTime=formatLocalTime(row.created_at);
  if(!localTime||documentFields.some(key=>!Array.isArray(d?.[key])||d[key].length>32)||
    documentFields.reduce((n,key)=>n+d[key].length,0)>64||new TextEncoder().encode(JSON.stringify(d)).length>8192||
    [...d.goals,...d.constraints,...d.established_facts].some(item=>typeof item?.text!=='string')||
    [...d.hypotheses,...d.unknowns,...d.pending,...d.next_actions].some(text=>typeof text!=='string')||
    d.blockers.some(item=>typeof item?.reason!=='string'))throw Error('进展记录正文或时间不匹配');
  const lead=[d.established_facts[0]?.text,d.next_actions[0],d.blockers[0]?.reason,d.pending[0],d.goals[0]?.text].find(text=>text?.trim());
  const chars=Array.from((lead??'定期进展').replace(/\s+/g,' ').trim());
  const title=chars.length>68?chars.slice(0,68).join('')+'…':chars.join('');
  const lines=[
    ...d.established_facts.map(item=>item.text),
    ...d.blockers.map(item=>'阻塞：'+item.reason),
    ...d.next_actions.map(text=>'下一步：'+text),
    ...d.pending.map(text=>'未完成：'+text),
    ...d.goals.map(item=>'目标：'+item.text),
    ...d.constraints.map(item=>'约束：'+item.text),
    ...d.unknowns.map(text=>'待验证：'+text),
    ...d.hypotheses.map(text=>'推测：'+text),
  ];
  const kind=row.generated_by?.kind;
  const attribution=kind==='model'?'模型汇报':kind==='user'?'人工汇报':null;
  return {title,content:lines.join('\n')||'这次没有记录新的进展。',time:row.created_at,localTime,attribution};
}

export function createProgressView(state,{rpc,onError}) {
  const panel=$('progress-panel'), inspector=$('inspector'), root=$('progress-overview'), refreshButton=$('progress-refresh');
  let scope=null, request=null, lastRead=undefined;
  const available=()=>!!(state.authenticated&&state.session&&state.capabilities.has(READ));
  const visible=()=>panel.dataset.tabActive==='true'&&!inspector.hidden;
  function sync(){
    const key=state.authenticated&&state.session?JSON.stringify([state.epoch,state.session.id,state.workspaceId,state.connectionEpoch,available()]):null;
    if(scope!==key){scope=key;request=null;lastRead=undefined;root.replaceChildren();status('progress-status','');}
  }
  function latestUpdate(){
    let id=null, seq=0n;
    // Durable evidence can make a report stale even without a new revision.
    for(const event of state.events.values())if(['progress.updated','progress.failed','user.message','tool.result'].includes(event.type)&&typeof event.event_id==='string'&&/^[1-9]\d*$/.test(event.seq)){
      const next=BigInt(event.seq);if(next>seq){seq=next;id=event.event_id;}
    }
    return id;
  }
  function paint(value,revision){
    if(!value){root.replaceChildren(el(document,'p','hint','还没有进展汇报。提醒只提示模型，不会自动生成看板记录。'));return;}
    // sync() clears the scope; rereading its saved revision leaves disclosure and focus untouched.
    const key=String(revision);
    if(root.children[0]?.dataset.revision===key)return;
    const card=el(document,'details','progress-card'), header=el(document,'summary');
    card.dataset.revision=key;
    const time=el(document,'time','hint',value.localTime);time.setAttribute('datetime',value.time);
    header.append(el(document,'strong','',value.title),' ',time);
    if(value.attribution)header.append(' ',el(document,'span','hint',value.attribution));
    card.append(header,el(document,'p','progress-content',value.content));
    root.replaceChildren(card);
  }
  async function refresh(){
    sync();if(!available()||request)return;
    const ctx=context(state), key=scope, id={}, marker=latestUpdate();
    const isCurrent=()=>scope===key&&request===id&&current(state,ctx)&&available();
    request=id;lastRead=marker;refreshButton.disabled=true;status('progress-status','正在读取进展…');
    try{
      const result=await rpc.call(READ,{session_id:ctx.session_id});
      sync();if(!isCurrent())return;
      const value=report(result,ctx.session_id);
      paint(value,result.revision);
      const failed=result.status==='update_failed';
      status('progress-status',failed?(value?'最近一次汇报更新失败；下方是上次保存的汇报。':'最近一次汇报更新失败。'):value&&result.stale===true?'汇报已过时；下方是上次保存的汇报。':'',failed||result.stale===true?'is-error':'');
    }catch(error){sync();if(isCurrent())onError(error,'progress-status');}
    finally{if(isCurrent()){request=null;render();}}
  }
  function render(){
    sync();const readable=available(), unavailable=$('progress-unavailable');
    unavailable.hidden=readable;
    if(!readable)unavailable.textContent=state.session?'当前连接不支持读取进展。':'选择会话后可查看进展。';
    $('progress-controls').hidden=!readable;
    refreshButton.hidden=!readable;refreshButton.disabled=!!request||!readable;
    if(readable&&visible()&&!request){
      const marker=latestUpdate();
      if(lastRead===undefined||(marker!==null&&marker!==lastRead))void refresh();
    }
  }
  refreshButton.onclick=refresh;
  const observer=typeof globalThis.MutationObserver==='function'?new globalThis.MutationObserver(render):null;
  observer?.observe(panel,{attributes:true,attributeFilter:['data-tab-active']});
  observer?.observe(inspector,{attributes:true,attributeFilter:['hidden']});
  return {render,refresh};
}
