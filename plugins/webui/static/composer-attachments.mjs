import {imageSources} from './images.mjs';

export function bindComposerAttachments($,{openDocuments}){
  const form=$('composer-form'), toggle=$('composer-attachment-toggle'), area=$('composer-attachment-area');
  const pathInput=$('composer-images'), clearPaths=$('composer-clear-image-paths');
  const choices=[['image','composer-image-options'],['document','composer-document-options'],
    ['session-documents','session-documents']].map(([key,id])=>({key,content:$(id),
      button:$('composer-attachment-'+key),panel:$('composer-attachment-'+key+'-panel')}));
  let selected=null, sessionKey;
  const expanded=(button,value)=>button.setAttribute('aria-expanded',String(value));
  function setPanel(choice){
    selected=choice;
    for(const item of choices){
      item.panel.hidden=item!==choice;
      expanded(item.button,item===choice);
    }
  }
  function close(restoreFocus=false){
    setPanel(null);area.hidden=true;expanded(toggle,false);
    if(restoreFocus)(toggle.hidden?$('composer-input'):toggle).focus();
  }
  toggle.onclick=()=>{
    if(!area.hidden){close(true);return;}
    area.hidden=false;expanded(toggle,true);
  };
  for(const choice of choices)choice.button.onclick=()=>{
    if(selected===choice){setPanel(null);return;}
    setPanel(choice);choice.panel.focus();
    if(choice.key==='session-documents')openDocuments();
  };
  form.addEventListener('keydown',event=>{
    if(event.key!=='Escape'||event.defaultPrevented||area.hidden)return;
    event.preventDefault();event.stopPropagation();close(true);
  });
  clearPaths.onclick=()=>{
    pathInput.value='';pathInput.dispatchEvent(new Event('input',{bubbles:true}));
    (toggle.hidden?$('composer-input'):toggle).focus();
  };
  function summarize(paths){
    const summary=$('composer-image-path-summary');
    let text='', invalid=false;
    try{
      const count=imageSources(paths).length;
      if(count)text=`已选 ${count} 张工作区路径图片`;
    }catch(error){text=error.message;invalid=true;}
    if(summary.textContent!==text)summary.textContent=text;
    summary.classList.toggle('is-error',invalid);
    $('composer-image-path-state').hidden=!text;
  }
  function sync(key,paths){
    const focus=toggle.ownerDocument.activeElement;
    const changed=sessionKey!==key;
    sessionKey=key;
    for(const choice of choices)choice.button.hidden=key==null||choice.content.hidden;
    toggle.hidden=choices.every(choice=>choice.button.hidden);
    if(changed){
      $('image-upload-status').textContent='';
      $('document-upload-status').textContent='';
    }
    if(changed||toggle.hidden||selected?.button.hidden){
      close(area.contains(focus)||(focus===toggle&&toggle.hidden));
    }else if(choices.some(choice=>focus===choice.button&&choice.button.hidden)){
      toggle.focus();
    }
    summarize(paths);
  }
  return {sync,summarize,close};
}
