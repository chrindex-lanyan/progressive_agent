import {el} from '../renderers/safe.mjs';
export const $=id=>document.getElementById(id);
export function status(id,message,kind='') {const n=$(id);n.textContent=message??'';n.className='status '+kind;}
export function option(value,label,disabled=false){const o=el(document,'option','',label);o.value=value;o.disabled=disabled;return o;}
export function toggleInspector(open) {$('inspector').hidden=!open;const resizer=$('inspector-resizer');if(resizer)resizer.hidden=!open;$('inspector-toggle').setAttribute('aria-expanded',String(open));if(open)$('inspector-close').focus();else $('inspector-toggle').focus();}
export function capabilityControls(state) {for(const n of document.querySelectorAll('[data-cap]')) {const supported=state.capabilities.has(n.dataset.cap);n.disabled=!supported;n.title=supported?'':'服务端未声明 '+n.dataset.cap+' 能力';}}
