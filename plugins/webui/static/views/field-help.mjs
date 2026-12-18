// Secondary help is separate from validation messages and warnings. Hover and
// keyboard focus are temporary; a click keeps it open for mouse or touch.
// Delegated events also cover help triggers rendered after app startup.
export function installFieldHelp(root=document, view=window){
  let current=null, pinned=false, leaveTimer;
  const cancelLeave=()=>{clearTimeout(leaveTimer);leaveTimer=undefined;};
  function close(){
    cancelLeave();
    if(!current)return;
    current.panel.hidden=true;
    current.button.setAttribute('aria-expanded','false');
    current=null;pinned=false;
  }
  function itemFor(target){
    const button=target?.closest?.('[data-field-help]');
    if(!button||!root.contains?.(button))return null;
    const panel=root.getElementById(button.getAttribute('aria-controls'));
    return panel?{button,panel}:null;
  }
  function position(){
    if(!current)return;
    const {button,panel}=current;
    const r=button.getBoundingClientRect();
    const {clientWidth:w,clientHeight:h}=root.documentElement;
    if(!button.getClientRects().length||r.bottom<0||r.top>h){close();return;}
    panel.style.left='0px';panel.style.top='0px';
    const gap=6, box=panel.getBoundingClientRect();
    const left=Math.max(gap,Math.min(r.left,w-box.width-gap));
    const top=Math.max(gap,Math.min(r.bottom+gap+box.height<=h ? r.bottom+gap : r.top-box.height-gap,h-box.height-gap));
    panel.style.left=left+'px';
    panel.style.top=top+'px';
    const placed=panel.getBoundingClientRect();
    if(Number.isFinite(placed.left)&&Number.isFinite(placed.top)){
      const dx=placed.left-left, dy=placed.top-top;
      if(Math.abs(dx)>1||Math.abs(dy)>1){
        panel.style.left=(left-dx)+'px';
        panel.style.top=(top-dy)+'px';
      }
    }
  }
  function open(item){
    cancelLeave();
    if(current?.button!==item.button||current?.panel!==item.panel){close();current=item;item.panel.hidden=false;item.button.setAttribute('aria-expanded','true');}
    position();
  }
  function schedule(item){
    if(current!==item||pinned)return;
    cancelLeave();
    leaveTimer=setTimeout(()=>{if(current===item&&!pinned&&!item.button.matches?.(':focus-visible'))close();},150);
  }
  root.addEventListener('pointerover',event=>{
    if(current?.panel.contains?.(event.target)){cancelLeave();return;}
    const item=itemFor(event.target);
    if(!item||event.pointerType==='touch')return;
    if(pinned){cancelLeave();return;}
    open(item);
  });
  root.addEventListener('pointerout',event=>{
    if(!current)return;
    const next=event.relatedTarget;
    if(next&&(current.button.contains?.(next)||current.panel.contains?.(next)))return;
    if(current.button.contains?.(event.target)||current.panel.contains?.(event.target))schedule(current);
  });
  root.addEventListener('focusin',event=>{
    const item=itemFor(event.target);
    if(item&&item.button.matches?.(':focus-visible'))open(item);
  });
  root.addEventListener('focusout',event=>{
    if(current&&current.button===event.target&&!pinned)close();
  });
  root.addEventListener('click',event=>{
    const item=itemFor(event.target);
    if(item){
      event.preventDefault?.();
      if(current?.button===item.button&&current.panel===item.panel&&pinned){close();return;}
      open(item);
      if(current?.button===item.button)pinned=true;
      return;
    }
    if(current?.panel.contains?.(event.target)){
      if(!event.target?.closest?.('a'))event.preventDefault?.();
      return;
    }
    if(current&&!current.button.contains(event.target))close();
  });
  root.addEventListener('keydown',event=>{
    if(current&&event.key==='Escape'){event.preventDefault();event.stopPropagation();close();}
  },true);
  root.addEventListener('scroll',position,true);
  view?.addEventListener?.('resize',position);
}
