// Secondary help is separate from validation messages and warnings. Hover and
// keyboard focus are temporary; a click keeps it open for mouse or touch.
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
  function position(){
    if(!current)return;
    const {button,panel}=current;
    const r=button.getBoundingClientRect();
    const {clientWidth:w,clientHeight:h}=root.documentElement;
    if(!button.getClientRects().length||r.bottom<0||r.top>h){close();return;}
    const gap=6, box=panel.getBoundingClientRect();
    const left=Math.max(gap,Math.min(r.left,w-box.width-gap));
    const top=r.bottom+gap+box.height<=h ? r.bottom+gap : r.top-box.height-gap;
    panel.style.left=left+'px';
    panel.style.top=Math.max(gap,Math.min(top,h-box.height-gap))+'px';
  }
  function open(item){
    cancelLeave();
    if(current!==item){close();current=item;item.panel.hidden=false;item.button.setAttribute('aria-expanded','true');}
    position();
  }
  for(const button of root.querySelectorAll('[data-field-help]')){
    const panel=root.getElementById(button.getAttribute('aria-controls'));
    if(!panel)continue;
    const item={button,panel};
    const schedule=()=>{
      if(current!==item||pinned)return;
      cancelLeave();
      leaveTimer=setTimeout(()=>{if(current===item&&!pinned&&!button.matches(':focus-visible'))close();},150);
    };
    button.addEventListener('pointerenter',e=>{if(e.pointerType!=='touch'&&!pinned)open(item);});
    button.addEventListener('pointerleave',schedule);
    panel.addEventListener('pointerenter',cancelLeave);
    panel.addEventListener('pointerleave',schedule);
    button.addEventListener('focus',()=>{if(button.matches(':focus-visible'))open(item);});
    button.addEventListener('blur',()=>{if(current===item&&!pinned)close();});
    button.addEventListener('click',()=>{
      if(current===item&&pinned){close();return;}
      open(item);if(current===item)pinned=true;
    });
  }
  root.addEventListener('click',e=>{
    if(current&&!current.button.contains(e.target)&&!current.panel.contains(e.target))close();
  });
  root.addEventListener('keydown',e=>{
    if(current&&e.key==='Escape'){e.preventDefault();e.stopPropagation();close();}
  },true);
  root.addEventListener('scroll',position,true);
  view.addEventListener('resize',position);
}
