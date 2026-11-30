// Explicit local paging of the exact text already returned for a proposal.
// No additional read, write, download, or markup parsing occurs here.
import {el,boundedPre,clipped} from '../renderers/safe.mjs';

const PAGE_SIZE=4000;
function boundaries(source) {
  const starts=[0];
  for(let end=PAGE_SIZE;end<source.length;end=starts.at(-1)+PAGE_SIZE) {
    // Do not split a Unicode surrogate pair between two pages.
    if(source.charCodeAt(end-1)>=0xd800&&source.charCodeAt(end-1)<=0xdbff
      &&source.charCodeAt(end)>=0xdc00&&source.charCodeAt(end)<=0xdfff)end--;
    starts.push(end);
  }
  starts.push(source.length);return starts;
}

export function createReviewTextPages() {
  let binding=null,generation=0;
  const fields=new Map();
  function clear(){binding=null;generation++;fields.clear();}
  function begin(next){if(next!==binding){clear();binding=next;}}
  function append(document,host,key,prefix,value,{previewLimit=4000,className='hint',label=key}={}) {
    const source=String(value??'');
    if(source.length<=previewLimit) {
      if(source.length>2000){host.append(el(document,'p',className,prefix),boundedPre(document,source,'settings-prompt-view'));}
      else host.append(el(document,'p',className,prefix+source));
      return;
    }
    let entry=fields.get(key);
    if(!entry||entry.source!==source){entry={source,page:0,expanded:false,starts:null};fields.set(key,entry);}
    const ownGeneration=generation;
    const box=el(document,'div','settings-kb-review-text');box.dataset.reviewText=key;host.append(box);
    const controls=new Map();let pageElement=null;
    function button(name,text,action){
      const b=el(document,'button','',text);b.type='button';b.dataset.reviewTextAction=name;
      b.setAttribute('aria-label',label+'：'+text);
      controls.set(name,b);
      b.onclick=()=>{
        if(generation!==ownGeneration||fields.get(key)!==entry)return false;
        action();draw();
        const preferred=controls.get(name)??controls.get('open')??pageElement;
        (preferred?.disabled?pageElement:preferred)?.focus();return true;
      };
      return b;
    }
    function draw(){
      box.replaceChildren();
      controls.clear();pageElement=null;
      if(!entry.expanded){
        box.append(el(document,'p',className,prefix),boundedPre(document,clipped(source,previewLimit),'settings-prompt-view'),
          button('open','展开完整文本',()=>{entry.starts??=boundaries(source);entry.expanded=true;}));
        return;
      }
      const pages=entry.starts.length-1;
      const body=boundedPre(document,source.slice(entry.starts[entry.page],entry.starts[entry.page+1]),'settings-prompt-view');
      body.setAttribute('tabindex','-1');pageElement=body;
      body.dataset.reviewTextPage=key;
      const facts=el(document,'p','hint',prefix+'全文 · 第 '+(entry.page+1)+' / '+pages+' 页');
      const actions=el(document,'div','actions');
      const previous=button('previous','上一页',()=>{entry.page=Math.max(0,entry.page-1);});previous.disabled=entry.page===0;
      const next=button('next','下一页',()=>{entry.page=Math.min(pages-1,entry.page+1);});next.disabled=entry.page===pages-1;
      actions.append(previous,next,button('close','收起全文',()=>{entry.expanded=false;}));
      box.append(facts,body,actions);
    }
    draw();
  }
  return {begin,append,clear};
}
