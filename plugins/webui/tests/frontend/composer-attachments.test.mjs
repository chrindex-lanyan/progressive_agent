import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import {bindComposerAttachments,bindComposerFiles} from '../../static/composer-attachments.mjs';
import {createState,selectSession} from '../../static/state.mjs';
import {Node,doc,descendants} from './fake-dom.mjs';

const html=fs.readFileSync(new URL('../../static/index.html',import.meta.url),'utf8');
const formHtml=html.match(/<form id="composer-form"[\s\S]*?<\/form>/)?.[0]??'';
const ids=[...formHtml.matchAll(/id="([^"]+)"/g)].map(match=>match[1]);

function fixture(){
  const document={...doc,activeElement:null,defaultView:null};
  const listeners=new Map();
  const keys=['image'];
  const innerIds=['composer-attachment-area','composer-image-options','composer-images','composer-clear-image-paths',
    'composer-attachment-text','composer-image-files','composer-text-files','composer-clipboard-files',
    ...keys.flatMap(key=>['composer-attachment-'+key,'composer-attachment-'+key+'-panel'])];
  const allIds=['composer-form','composer-input','composer-attachment-toggle','composer-image-path-state',
    'composer-image-path-summary','image-upload-status',...innerIds];
  const map=new Map(allIds.map(id=>[id,{
    id,ownerDocument:document,hidden:false,textContent:'',value:'',attributes:new Map(),
    selectionStart:0,selectionEnd:0,files:[],oninput:null,onclick:null,onchange:null,
    setRangeText(text,start,end){this.value=this.value.slice(0,start)+text+this.value.slice(end);},
    classList:new Set(),
    setAttribute(name,value){this.attributes.set(name,value);},
    addEventListener(name,handler){listeners.set(id+':'+name,handler);},
    click(){this.onclick?.();},
    dispatchEvent(event){this['on'+event.type]?.(event);},
    contains(element){return innerIds.includes(element?.id);},
    focus(){document.activeElement=this;},
  }]));
  const $=id=>map.get(id);
  $('composer-image-path-summary').classList.toggle=function(name,set){set?this.add(name):this.delete(name);};
  const attachments=bindComposerAttachments($);
  $('composer-images').oninput=()=>attachments.summarize($('composer-images').value);
  return {$,document,listeners,attachments};
}

function filesFixture(clipboard){
  const {$,listeners}=fixture(),state=createState(),batches=[],notices=[];
  state.authenticated=true;selectSession(state,{id:'s'});
  const input=$('composer-input');
  input.oninput=()=>state.drafts.set(state.session.id,input.value);
  const list=Object.assign(new Node('div'),{hidden:true});
  const {sync}=bindComposerFiles(id=>id==='composer-pastes'?list:$(id),{state,clipboard,notify:message=>notices.push(message),render(){},
    imageUploads:{select:(files,count)=>batches.push({files,count})}});
  const send=(type,data,isTrusted=true)=>listeners.get('composer-input:'+type)({
    clipboardData:data,dataTransfer:data,isTrusted,preventDefault(){data.prevented=true;}});
  return {$,input,state,batches,notices,send,sync,list};
}

const plain=text=>({types:['text/plain'],getData:()=>text});
test('long plain pastes stay attached per session, with stable previews and editable original text',()=>{
  const f=filesFixture(),{list}=f;
  const first=plain('a'.repeat(2000)),content=Array(20).fill('<b>示例</b>').join('\r\n'),second=plain(content);
  f.send('paste',first);f.send('paste',second);
  assert.ok(first.prevented&&second.prevented);
  assert.equal(f.input.value,'');assert.equal(list.children.length,2);
  const disclosure=list.children[1].children[0];
  disclosure.open=true;f.sync();assert.equal(list.children[1].children[0],disclosure);
  assert.equal(disclosure.children[1].textContent,content);
  list.children[0].children[1].click();
  assert.equal(list.children.length,1);assert.match(list.textContent,/粘贴文本 2\.txt/);
  selectSession(f.state,{id:'other'});f.sync();
  assert.equal(list.hidden,true);assert.equal(list.children.length,0);
  selectSession(f.state,{id:'s'});f.sync();
  descendants(list).find(n=>n.textContent==='转为正文').click();
  assert.equal(f.state.drafts.get('s'),content);
  assert.ok(list.hidden);assert.equal(f.state.pasteDrafts.size,0);
});

test('short pastes and inline replacements stay native, oversized UTF-8 pastes keep earlier attachments',()=>{
  const f=filesFixture(),short=plain('a'.repeat(1999)),few=plain(Array(19).fill('abc').join('\r\n'));
  f.send('paste',short);f.send('paste',few);
  assert.ok(!short.prevented&&!few.prevented);
  f.input.value='请分析这个';
  const long=plain('x'.repeat(2000));
  f.input.selectionStart=1;f.input.selectionEnd=3;f.send('paste',long);
  assert.equal(long.prevented,undefined);
  f.input.selectionStart=f.input.selectionEnd=f.input.value.length;f.send('paste',long);
  const oversize=plain('字'.repeat(43500));f.send('paste',oversize);
  assert.ok(oversize.prevented);assert.match(f.notices.at(-1),/128 KiB/);
  assert.equal(f.input.value,'请分析这个');assert.equal(f.state.pasteDrafts.get('s').length,1);
});

test('file paste, drop and picker share image intake, ordinary text stays native',async()=>{
  const f=filesFixture({read(){assert.fail('must not read ambient clipboard');}});
  const text={types:['text/plain']};
  await f.send('paste',text);
  assert.equal(text.prevented,undefined);
  const image=new File(['bytes'],'a.png',{type:'image/png'}),item={kind:'file',getAsFile:()=>image};
  const mixed={files:[image],types:['text/plain','Files'],getData:()=> 'describe this image',items:[item]};
  f.$('composer-images').value='screenshots/first.png';
  await f.send('paste',mixed);assert.equal(mixed.prevented,true);
  assert.equal(f.input.value,'describe this image\n');
  await f.send('drop',{items:[item],types:['Files']});
  const picker=f.$('composer-image-files');picker.files=[image];picker.value='a.png';
  await picker.onchange({currentTarget:picker});
  assert.equal(picker.value,'');
  assert.deepEqual(f.batches,Array(3).fill({files:[image],count:1}));
});

test('clipboard text alternatives never duplicate the same file contents or expose a local path',async()=>{
  const image=new File(['bytes'],'test.png',{type:'image/png'});
  for(const path of ['file:///home/user/test.png','/home/user/test.png','C:\\Users\\user\\test.png']){
    const f=filesFixture();
    await f.send('paste',{files:[image],types:['Files','text/plain'],getData:()=>path});
    assert.equal(f.input.value,'');
    assert.equal(f.batches.length,1);
  }
  const f=filesFixture();
  await f.send('paste',{files:[new File(['text body'],'a.txt')],types:['Files','text/plain'],getData:()=> 'text body'});
  assert.equal(f.input.value,'【a.txt】\ntext body\n');
  const mixed=filesFixture();
  const caption='please review\n// note\nconst x = 1;';
  await mixed.send('paste',{files:[image],types:['Files','text/plain'],getData:()=>caption+'\n/home/user/test.png'});
  assert.equal(mixed.input.value,caption+'\n');
  assert.equal(mixed.batches.length,1);
});

test('WebKit screenshot fallback only reads a trusted empty paste and never resolves local URI strings',async()=>{
  let reads=0;
  const f=filesFixture({async read(){reads++;return [{types:['image/png','text/html'],
    getType(type){assert.equal(type,'image/png');return new Blob(['screenshot']);}}];}});
  await f.send('paste',{types:[]},false);
  await f.send('paste',{types:['text/uri-list'],getData:()=>''});
  assert.match(f.notices.at(-1),/选择本机文件/);
  const fileManager={types:['text/uri-list','text/plain'],getData:type=>type==='text/plain'?'/home/user/a.txt':'file:///home/user/a.txt'};
  await f.send('paste',fileManager);
  assert.equal(fileManager.prevented,true);
  assert.equal(f.input.value,'');
  assert.equal(reads,0);
  await f.send('paste',{types:[]});
  assert.equal(reads,1);
  const image=f.batches[0].files[0];
  assert.equal(image.type,'image/png');
  assert.equal(await image.text(),'screenshot');
});

test('Linux paste asks the native chooser for files only on a real gesture in the same session',async()=>{
  assert.match(formHtml,/id="composer-clipboard-files" accept="application\/x-pa-clipboard-files" multiple hidden/);
  const f=filesFixture(),chooser=f.$('composer-clipboard-files'),activation={isActive:false};
  f.input.ownerDocument.defaultView={__PA_CLIPBOARD_FILES__:true,navigator:{userActivation:activation}};
  let clicks=0;
  chooser.onclick=()=>{clicks++;};
  const uri={types:['text/uri-list'],getData:()=>''};
  await f.send('paste',uri);
  assert.match(f.notices.at(-1),/Ctrl\+V/);
  activation.isActive=true;
  await f.send('paste',uri,false);
  assert.equal(clicks,0);
  await f.send('paste',uri);
  assert.equal(clicks,1);
  chooser.files=[new File(['body'],'notes.txt'),new File(['image'],'preview.png',{type:'image/png'})];
  await chooser.onchange();
  assert.equal(f.input.value,'【notes.txt】\nbody\n');
  assert.equal(f.batches.length,1);
  await f.send('paste',uri);
  selectSession(f.state,{id:'other'});
  f.input.value='keep';
  await chooser.onchange();
  assert.equal(f.input.value,'keep');
  assert.equal(f.batches.length,1);
});

test('UTF-8 files enter the visible editable draft only, respecting byte limits and the session boundary',async()=>{
  const f=filesFixture();
  f.input.value='a...b';f.input.selectionStart=1;f.input.selectionEnd=4;
  await f.send('paste',{files:[new File(['/stop\n<img>'],'demo.txt')]});
  assert.equal(f.input.value,'a\n【demo.txt】\n/stop\n<img>\nb');
  assert.equal(f.state.drafts.get('s'),f.input.value);
  assert.deepEqual(f.batches,[]);
  const previous=f.input.value;
  await f.send('paste',{files:[new File(['a\0b'],'binary.bin')]});
  assert.match(f.notices.at(-1),/二进制/);
  await f.send('paste',{files:[new File([new Uint8Array([255])],'bad.txt')]});
  assert.match(f.notices.at(-1),/UTF-8/);
  await f.send('paste',{files:[new File(['大'.repeat(44000)],'large.txt')]});
  assert.match(f.notices.at(-1),/128 KiB/);
  assert.equal(f.input.value,previous);
  const pending=f.send('paste',{files:[new File(['secret'],'private.txt')]});
  assert.ok(f.state.busy.has('composer-import'));
  selectSession(f.state,{id:'other'});f.input.value='other';await pending;
  assert.equal(f.input.value,'other');
});

test('attachment choice toggles image panel, Escape restores focus and does not discard drafts',()=>{
  const {$,document,listeners,attachments}=fixture();
  const trigger=$('composer-attachment-toggle'), area=$('composer-attachment-area');
  attachments.sync('session-a','images/synthetic.png');
  $('composer-images').value='images/synthetic.png';
  assert.equal(trigger.hidden,false);
  trigger.focus();trigger.onclick();
  assert.equal(trigger.attributes.get('aria-expanded'),'true');
  assert.equal(document.activeElement,trigger);
  $('composer-attachment-image').onclick();
  assert.equal(document.activeElement,$('composer-attachment-image-panel'));
  assert.equal($('composer-attachment-image-panel').hidden,false);
  $('image-upload-status').textContent='合成上传失败';
  const event={key:'Escape',preventDefault(){this.defaultPrevented=true;},stopPropagation(){this.stopped=true;}};
  listeners.get('composer-form:keydown')(event);
  assert.ok(event.defaultPrevented&&event.stopped);
  assert.equal(area.hidden,true);
  assert.equal(document.activeElement,trigger);
  assert.equal($('image-upload-status').textContent,'合成上传失败');
  assert.match($('composer-image-path-summary').textContent,/已选 1 张/);
  assert.equal($('composer-images').value,'images/synthetic.png');
  $('composer-clear-image-paths').onclick();
  assert.equal($('composer-images').value,'');
  assert.equal($('composer-image-path-state').hidden,true);
});

test('availability and session changes remove stale focus/status, and invalid paths are summarized',()=>{
  const {$,document,attachments}=fixture();
  attachments.sync('a','../bad');
  assert.equal($('composer-image-path-summary').classList.has('is-error'),true);
  $('composer-attachment-toggle').onclick();
  $('composer-attachment-image').onclick();
  $('image-upload-status').textContent='来自上一会话';
  attachments.sync('b','other.png');
  assert.equal($('composer-attachment-area').hidden,true);
  assert.equal(document.activeElement,$('composer-attachment-toggle'));
  assert.equal($('image-upload-status').textContent,'');
  assert.equal($('composer-image-path-summary').classList.has('is-error'),false);
  attachments.sync(undefined,'');
  assert.equal($('composer-attachment-toggle').hidden,true);
  assert.equal(document.activeElement,$('composer-input'));
});

test('form keeps the textarea full-width and puts submit and the blocked note in the permission toolbar',()=>{
  assert.equal(new Set(ids).size,ids.length);
  assert.match(formHtml,/<div class="composer-entry-row"><textarea id="composer-input"[^>]*><\/textarea><\/div>/);
  const toolbar=formHtml.split('<div class="composer-controls">')[1].split('<div id="composer-attachment-area"')[0];
  for(const id of ['composer-permission','composer-blocked-note','send-btn','composer-resume-btn'])assert.ok(toolbar.includes('id="'+id+'"'),id);
  const attachmentToggle=formHtml.match(/<button id="composer-attachment-toggle"[\s\S]*?<\/button>/)?.[0]??'';
  assert.match(attachmentToggle,/<svg class="ui-icon" viewBox="0 0 16 16" aria-hidden="true"><path d="M8 3v10M3 8h10"\/><\/svg>/);
  assert.match(attachmentToggle,/class="sr-only">附件<\/span>/);
  assert.doesNotMatch(attachmentToggle,/＋/);
  const feedback=formHtml.split('<div class="composer-attachment-feedback">')[1];
  for(const id of ['image-upload-status','composer-image-upload-list','composer-upload-pending','composer-upload-retry'])assert.ok(feedback.includes(`id="${id}"`),id);
});
