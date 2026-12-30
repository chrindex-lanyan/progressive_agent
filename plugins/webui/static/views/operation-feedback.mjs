import {approvalChecks} from '../state.mjs';
import {clipped,el} from '../renderers/safe.mjs';
import {userMessageBody} from '../renderers/messages.mjs';

const FEEDBACK_CHARS=6000;

// Transport feedback lives outside the durable transcript. Only a receipt
// or a verified durable row can move a local item out of the pending state.
export function createOperationFeedback(state,document,root){
  const scopes=new Map();let shown='';
  const scope=()=>state.authenticated&&state.session?.id?JSON.stringify([state.workspaceId,state.session.id]):null;
  const selected=()=>scopes.get(scope());
  function start(kind,id,{text='',verb='',attachments=0}={}){
    const key=scope();if(!key)return null;
    const entries=selected()??new Map();scopes.delete(key);scopes.set(key,entries);
    if(scopes.size>12)scopes.delete(scopes.keys().next().value);
    const entry=kind+':'+id;
    // An upload retry checks the same operation; its original receipt may still arrive.
    const handle=(kind==='input'&&attachments&&entries.get(entry))||{kind,id,text:clipped(text,FEEDBACK_CHARS),attachments,verb};
    handle.stage='sending';
    // Only the most recent locally submitted decision stays in the chat.
    if(kind==='approval')for(const [old,item] of entries)if(item.kind===kind&&item.stage!=='unknown')entries.delete(old);
    entries.delete(entry);entries.set(entry,handle);
    if(entries.size>16)entries.delete(entries.keys().next().value);
    return handle;
  }
  function update(handle,stage,meta){if(handle){handle.stage=stage;Object.assign(handle,meta);}}
  function render(){
    if(!state.authenticated)scopes.clear();
    const list=selected();
    const operations=new Set(),inputs=new Set();
    if(list?.size)for(const row of state.messages.values()){
      if(row.type!=='user.message')continue;
      if(row.input_operation_id)operations.add(row.input_operation_id);
      if(row.input_id)inputs.add(row.input_id);
    }
    const checks=approvalChecks(state);
    const nodes=[];
    for(const [key,item] of list??[]){
      // A definite refusal leaves the draft editable and shows the actual error
      // by the composer. It will never produce a transcript row to clear this card.
      if(item.kind==='input'&&(item.stage==='failed'||operations.has(item.id)||(item.inputId&&inputs.has(item.inputId)))){list.delete(key);continue;}
      if(item.kind==='approval'&&item.stage==='effective'){list.delete(key);continue;}
      if(item.kind==='approval'&&item.stage==='unknown'){
        const status=checks?.get(item.id)?.result;
        if(['approved','denied'].includes(status))update(item,'recorded',{verb:status==='approved'?'批准':'拒绝'});
        else if(status==='pending')update(item,'failed');
        else if(status)update(item,'closed');
      }
      const {kind,stage,verb,text,attachments}=item;
      const label=kind==='input'?({sending:'发送中',queued:'已收到 · 排队中',accepted:'已收到 · 等待聊天记录',unknown:'发送结果待核对'}[stage]):({sending:verb+'提交中',effective:verb+'已生效',recorded:verb+'已记录 · 是否生效未确认',closed:'审批已结束 · 请查看审批历史',unknown:'审批结果待核对',failed:'审批仍待处理'}[stage]);
      nodes.push({key,kind,stage,label,text,attachments});
    }
    const signature=JSON.stringify([scope(),nodes]);if(signature===shown)return;
    shown=signature;root.hidden=nodes.length===0;
    root.replaceChildren(...nodes.map(({kind,stage,label,text,attachments})=>{
      const row=el(document,'article',kind==='input'?'msg-row msg-user operation-feedback':'operation-feedback approval-feedback');row.dataset.stage=stage;
      const header=el(document,'p','operation-feedback-label');header.setAttribute('role','status');
      if(stage==='sending'){const spinner=el(document,'span','operation-spinner');spinner.setAttribute('aria-hidden','true');header.append(spinner);}
      header.append(el(document,'span','',label));row.append(header);
      if(kind==='input'){
        if(text)row.append(userMessageBody(document,text,{truncated:text.length>FEEDBACK_CHARS}));
        if(attachments)row.append(el(document,'small','hint',`附件 ${attachments} 项`));
      }
      return row;
    }));
  }
  return {start,update,render};
}
