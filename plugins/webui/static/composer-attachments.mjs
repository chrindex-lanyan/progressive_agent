import {imageSources} from './images.mjs';
import {imageInputProblem} from './image-uploads.mjs';
import {context,current,composerText,INPUT_LIMIT,pasteName} from './state.mjs';
import {el,formatBytes} from './renderers/safe.mjs';
import {downloadFile} from './exports.mjs';

const PICK_FILE='剪贴板仅提供了文件路径，请点「+」选择本机文件。';
const PASTE_CHARS=2000,PASTE_LINES=20;
const isImage=file=>file.type.startsWith('image/')||/\.(?:png|jpe?g)$/i.test(file.name);

function transferredFiles(data){
  if(data.files?.length)return Array.from(data.files);
  return Array.from(data.items??[]).filter(item=>item.kind==='file').map(item=>item.getAsFile()).filter(Boolean);
}

function accompanyingText(data){
  if(!data.types?.includes('text/plain'))return '';
  const text=data.getData('text/plain');
  // File managers may expose the absolute path as the text alternative.
  const lines=text.split(/\r?\n/);
  const body=lines.filter(line=>!/^(?:file:|[a-z]:[\\/]|\\\\|\/(?![*/]))/i.test(line.trim()));
  return body.length===lines.length?text:body.join('\n').trim();
}

// WebKitGTK can emit a trusted paste with no DataTransfer formats for a
// screenshot. Only ask for image bytes while handling that specific gesture.
async function clipboardImages(clipboard){
  const files=[];
  for(const item of await clipboard.read()){
    const type=item.types.find(type=>type==='image/png'||type==='image/jpeg');
    if(!type)continue;
    const blob=await item.getType(type);
    files.push(new File([blob],type==='image/png'?'粘贴图片.png':'粘贴图片.jpg',{type}));
  }
  return files;
}

async function textBlock(files,plain){
  const parts=[];
  let size=0;
  for(const file of files){
    size+=file.size;
    if(size>INPUT_LIMIT)throw Error('文本文件合计不能超过 128 KiB。');
    let text;
    try{text=new TextDecoder('utf-8',{fatal:true}).decode(await file.arrayBuffer());}
    catch{throw Error('无法读取文件，请选择 UTF-8 文本或 PNG、JPEG 图片。');}
    if(!text||text.includes('\0'))throw Error('不支持空文件或二进制文件，请选择 UTF-8 文本或 PNG、JPEG 图片。');
    if(text.trim()===plain.trim())plain='';
    parts.push('【'+file.name+'】\n'+text);
  }
  if(plain)parts.unshift(plain);
  return parts.join('\n\n');
}

export function bindComposerFiles($,{state,imageUploads,render,notify,clipboard=globalThis.navigator?.clipboard}){
  const input=$('composer-input'),picker=$('composer-image-files'),textPicker=$('composer-text-files');
  const list=$('composer-pastes'),doc=input.ownerDocument;
  let shown,disabled;
  function update(files){
    const id=state.session.id;
    if(files.length)state.pasteDrafts.set(id,files);
    else state.pasteDrafts.delete(id);
    notify('');sync();input.focus();
  }
  function sync(){
    const files=state.pasteDrafts.get(state.session?.id);
    if(files===shown&&disabled===input.disabled)return;
    shown=files;disabled=input.disabled;
    list.hidden=!files?.length;
    list.replaceChildren(...(files??[]).map(entry=>{
      const file=new File([entry.text],pasteName(entry),{type:'text/plain;charset=utf-8'});
      const row=el(doc,'div','paste-file'),fold=el(doc,'details'),head=el(doc,'summary');
      head.append(el(doc,'span','',file.name),el(doc,'small','',formatBytes(file.size)));
      const remove=el(doc,'button','paste-remove','×'),insert=el(doc,'button','','转为正文'),save=el(doc,'button','','下载');
      remove.type=insert.type=save.type='button';
      insert.disabled=remove.disabled=disabled;
      remove.setAttribute('aria-label','移除'+file.name);
      const detach=()=>update(files.filter(item=>item!==entry));
      remove.onclick=detach;
      insert.onclick=()=>{
        input.setRangeText(entry.text,input.selectionStart,input.selectionEnd,'end');
        input.dispatchEvent(new Event('input',{bubbles:true}));
        detach();
      };
      save.onclick=()=>downloadFile(file,file.name,()=>true);
      const actions=el(doc,'div','paste-actions');
      actions.append(insert,save);
      fold.append(head,el(doc,'pre','',entry.text),actions);
      row.append(fold,remove);
      return row;
    }));
  }
  async function add(files,plain='',readClipboard=false){
    if(input.disabled||!state.session||state.busy.has('composer-import'))return;
    const ctx=context(state),busy=state.busy;
    busy.add('composer-import');
    notify('');
    try{
      render();
      if(readClipboard){
        files=await clipboardImages(clipboard);
        if(!files.length)throw Error('未读取到剪贴板图片，请点「+」选择本机文件。');
      }
      const images=files.filter(isImage),texts=files.filter(file=>!isImage(file));
      const block=texts.length?await textBlock(texts,plain):plain;
      if(!current(state,ctx)||input.disabled)return;
      if(block){
        const start=input.selectionStart,end=input.selectionEnd;
        const insert=(start?'\n':'')+block+'\n';
        composerText(input.value.slice(0,start)+insert+input.value.slice(end),state.pasteDrafts.get(ctx.session_id));
        input.setRangeText(insert,start,end,'end');
        input.dispatchEvent(new Event('input',{bubbles:true}));
        input.focus();
      }
      if(images.length){
        if(picker.disabled)throw Error(imageInputProblem(state)||'当前会话暂时无法上传图片。');
        void imageUploads.select(images,imageSources($('composer-images').value).length);
      }
    }catch(error){
      if(current(state,ctx))notify(readClipboard&&error instanceof DOMException?'无法读取剪贴板图片，请点「+」选择本机文件。':error.message);
    }finally{
      busy.delete('composer-import');
      if(current(state,ctx))render();
    }
  }
  $('composer-attachment-text').onclick=()=>textPicker.click();
  picker.onchange=textPicker.onchange=event=>{
    const target=event.currentTarget,files=Array.from(target.files??[]);
    target.value='';
    if(files.length)return add(files);
  };
  // WebKitGTK strips local URIs from paste events. The Linux desktop can
  // confirm the native clipboard selection without taking paths from JS.
  function pasteFiles(event){
    const win=input.ownerDocument.defaultView;
    if(!event.isTrusted||!win?.__PA_CLIPBOARD_FILES__)return notify(PICK_FILE);
    if(win.navigator.userActivation?.isActive===false)
      return notify('请按 Ctrl+V 粘贴文件，或点「+」选择本机文件。');
    if(state.busy.has('composer-import'))return;
    const ctx=context(state),chooser=$('composer-clipboard-files');
    chooser.value='';
    chooser.onchange=()=>{
      const files=Array.from(chooser.files??[]);
      chooser.value='';
      if(files.length&&current(state,ctx))return add(files);
    };
    chooser.click();
  }
  input.addEventListener('paste',event=>{
    const data=event.clipboardData;
    if(!data||input.disabled)return;
    const files=transferredFiles(data);
    if(files.length){event.preventDefault();return add(files,accompanyingText(data));}
    const types=Array.from(data.types);
    if(types.includes('text/uri-list')&&!accompanyingText(data)&&!/^https?:/i.test(data.getData('text/uri-list'))){
      event.preventDefault();return pasteFiles(event);
    }
    if(event.isTrusted&&!types.length&&clipboard?.read){
      event.preventDefault();return add([],'',true);
    }
    // A replacement or insertion in the middle is an edit. Keep native
    // caret placement and undo in that case, even for a very long paste.
    if(!state.session||!types.includes('text/plain')||input.selectionStart!==input.value.length)return;
    const text=data.getData?.('text/plain');
    if(!text?.trim()||(text.length<PASTE_CHARS&&text.split(/\r\n?|\n/,PASTE_LINES).length<PASTE_LINES))return;
    event.preventDefault();
    const previous=state.pasteDrafts.get(state.session.id)??[];
    const next=[...previous,{number:(previous.at(-1)?.number??0)+1,text}];
    try{composerText(input.value,next);}
    catch(error){return notify(error.message);}
    update(next);
  });
  input.addEventListener('dragover',event=>{
    if(event.dataTransfer?.types.includes('Files'))event.preventDefault();
  });
  input.addEventListener('drop',event=>{
    if(!event.dataTransfer)return;
    const files=transferredFiles(event.dataTransfer);
    if(files.length){event.preventDefault();return add(files);}
  });
  return {sync};
}

export function bindComposerAttachments($){
  const form=$('composer-form'), toggle=$('composer-attachment-toggle'), area=$('composer-attachment-area');
  const pathInput=$('composer-images'), clearPaths=$('composer-clear-image-paths');
  const choices=[['image','composer-image-options']].map(([key,id])=>({key,content:$(id),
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
  function sync(key,paths,importing=false){
    const focus=toggle.ownerDocument.activeElement;
    const changed=sessionKey!==key;
    sessionKey=key;
    for(const choice of choices)choice.button.hidden=key==null||choice.content.hidden;
    $('composer-attachment-text').hidden=key==null;
    $('composer-attachment-text').disabled=$('composer-input').disabled||importing;
    toggle.hidden=key==null;
    if(changed){
      $('image-upload-status').textContent='';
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
