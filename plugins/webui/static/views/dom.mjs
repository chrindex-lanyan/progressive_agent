import {el} from '../renderers/safe.mjs';
export const $=id=>document.getElementById(id);
// Avoid replacing text nodes on every event, especially in live regions.
export function setText(node,value) {
  if(node&&node.textContent!==value)node.textContent=value;
}
export function setValue(node,value) {
  if(node.value!==value)node.value=value;
}
// Busy identifies the operation in progress. Other controls may be disabled
// at the same time without indicating that they are doing work.
export function markBusy(button,busy) {
  const value=String(busy);
  if(button.ariaBusy!==value)button.ariaBusy=value;
}
export const STATUS_AUTO_CLEAR_MS=4000;
const statusTimers=new WeakMap();
export function cancelStatusAutoClear(node){
  const entry=node&&statusTimers.get(node);
  if(!entry)return;
  entry.clearTimeout?.(entry.timer);
  statusTimers.delete(node);
}
export function scheduleStatusAutoClear(node,text,expectedClassName,delayMs=STATUS_AUTO_CLEAR_MS,clock=globalThis){
  cancelStatusAutoClear(node);
  if(!node||!text||!(delayMs>0)||typeof clock?.setTimeout!=='function')return;
  const writtenNode=node.childNodes?.[0]??null;
  const entry={timer:null,clearTimeout:clock.clearTimeout?.bind(clock)};
  const timer=clock.setTimeout(()=>{
    if(statusTimers.get(node)!==entry)return;
    statusTimers.delete(node);
    if(expectedClassName!==undefined){if(node.className!==expectedClassName)return;}
    else if(node.classList?.contains?.('is-error')||String(node.className??'').includes('is-error'))return;
    const same=writtenNode?node.childNodes?.[0]===writtenNode:node.textContent===text;
    if(!same)return;
    node.title='';
    node.textContent='';
    if(expectedClassName!==undefined)node.className='status ';
    if(node.dataset?.transient)delete node.dataset.transient;
  },delayMs);
  timer?.unref?.();
  entry.timer=timer;
  statusTimers.set(node,entry);
}
export function status(id,message,kind='',options=null) {
  const n=$(id);
  if(!n)return;
  const text=message??'';
  const className='status '+kind;
  n.textContent=text;
  n.className=className;
  if(n.dataset?.transient)delete n.dataset.transient;
  const delayMs=options&&typeof options.autoClearMs==='number'
    ?options.autoClearMs
    :(kind==='is-ok'&&text?STATUS_AUTO_CLEAR_MS:0);
  if(delayMs>0&&text)scheduleStatusAutoClear(n,text,className,delayMs,options?.clock??globalThis);
  else cancelStatusAutoClear(n);
}
export function option(value,label,disabled=false){const o=el(document,'option','',label);o.value=value;o.disabled=disabled;return o;}
export function toggleInspector(open,{focus=true}={}) {
  $('inspector').hidden=!open;
  const resizer=$('inspector-resizer');
  if(resizer)resizer.hidden=!open;
  const button=$('inspector-toggle');
  button.setAttribute('aria-expanded',String(open));
  button.title=open?'收起会话工具':'展开会话工具';
  if(!open&&focus)button.focus();
}
export function capabilityControls(state) {
  const support = new Map();
  for (const n of document.querySelectorAll('[data-cap]')) {
    const cap = n.dataset.cap;
    if (!support.has(cap)) support.set(cap, state.capabilities.has(cap));
    const disabled = !support.get(cap);
    const title = disabled ? '服务端未声明 '+cap+' 能力' : '';
    if (n.disabled !== disabled) n.disabled = disabled;
    // An explicit empty title suppresses inherited ancestor tooltips.
    if (n.title !== title || (title === '' && n.hasAttribute?.('title') === false)) n.title = title;
  }
}
