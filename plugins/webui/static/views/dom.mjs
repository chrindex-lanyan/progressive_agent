import {el} from '../renderers/safe.mjs';
export const $=id=>document.getElementById(id);
export function status(id,message,kind='') {const n=$(id);n.textContent=message??'';n.className='status '+kind;if(n?.dataset?.transient)delete n.dataset.transient;}
export function option(value,label,disabled=false){const o=el(document,'option','',label);o.value=value;o.disabled=disabled;return o;}
export function toggleInspector(open) {$('inspector').hidden=!open;const resizer=$('inspector-resizer');if(resizer)resizer.hidden=!open;$('inspector-toggle').setAttribute('aria-expanded',String(open));if(open)$('inspector-close').focus();else $('inspector-toggle').focus();}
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
