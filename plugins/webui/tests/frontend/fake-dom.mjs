// Deliberately tiny DOM: dangerous parser APIs throw instead of silently accepting HTML.
export class Node {
  constructor(tag='#text',value=''){this.tagName=tag.toUpperCase();this.nodeType=tag==='#text'?3:1;this.value=value;this.childNodes=[];this.attributes={};this.dataset={};this.className='';}
  set innerHTML(_){throw new Error('Forbidden HTML parser');}
  set outerHTML(_){throw new Error('Forbidden HTML parser');}
  set textContent(value){this.value=String(value);this.childNodes=[];}
  get textContent(){return this.value+this.childNodes.map(n=>n.textContent).join('');}
  append(...nodes){for(const node of nodes)this.childNodes.push(typeof node==='string'?new Node('#text',node):node);}
  contains(node){return node===this||this.childNodes.some(child=>child?.contains?.(node));}
  replaceChildren(...nodes){this.childNodes=[];this.append(...nodes);}
  get children(){return this.childNodes;}
  get lastChild(){return this.childNodes.at(-1)??null;}
  addEventListener(type,handler){const list=((this.listeners??={})[type]??=[]);if(!list.includes(handler))list.push(handler);}
  removeEventListener(type,handler){const list=this.listeners?.[type];if(!list)return;const index=list.indexOf(handler);if(index>=0)list.splice(index,1);}
  dispatch(type,event={}){let last;for(const handler of [...(this.listeners?.[type]??[])]){const value=handler(event);if(value!==undefined)last=value;}return last;}
  click(){this.clicked=true;this.onclick?.({preventDefault:()=>{this.clicked=false;}});}
  focus(){this.focused=true;}
  select(){this.selected=true;}
  remove(){this.removed=true;}
  setAttribute(key,value){this.attributes[key]=String(value);}
  getAttribute(key){return this.attributes[key]??null;}
}
export const doc={createElement:tag=>new Node(tag),createElementNS:(_namespace,tag)=>new Node(tag),createTextNode:value=>new Node('#text',String(value))};
export function descendants(node){return [node,...node.childNodes.flatMap(descendants)];}
