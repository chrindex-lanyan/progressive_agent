import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
import test from 'node:test';
import {bindComposerAttachments} from '../../static/composer-attachments.mjs';

const html=readFileSync(new URL('../../static/index.html',import.meta.url),'utf8');
const formHtml=html.match(/<form id="composer-form"[\s\S]*?<\/form>/)?.[0];
assert.ok(formHtml,'composer markup is present');
const ids=[...formHtml.matchAll(/\bid="([^"]+)"/g)].map(match=>match[1]);

function fixture(){
  const document={activeElement:null};
  const listeners=new Map();
  const keys=['image','document','session-documents'];
  const innerIds=keys.flatMap(key=>['composer-attachment-'+key,'composer-attachment-'+key+'-panel']);
  const map=new Map(ids.map(id=>[id,{
    id,ownerDocument:document,hidden:false,textContent:'',value:'',attributes:new Map(),
    classList:new Set(),
    setAttribute(name,value){this.attributes.set(name,value);},
    addEventListener(name,handler){listeners.set(id+':'+name,handler);},
    dispatchEvent(event){this['on'+event.type]?.(event);},
    contains(element){return innerIds.includes(element?.id);},
    focus(){document.activeElement=this;},
  }]));
  const $=id=>map.get(id);
  $('composer-image-path-summary').classList.toggle=function(name,set){set?this.add(name):this.delete(name);};
  let openCount=0;
  const attachments=bindComposerAttachments($,{openDocuments:()=>openCount++});
  $('composer-images').oninput=()=>attachments.summarize($('composer-images').value);
  return {$,document,listeners,attachments,opened:()=>openCount};
}

test('attachment choice is exclusive, Escape restores focus and does not discard drafts',()=>{
  const {$,document,listeners,attachments,opened}=fixture();
  const trigger=$('composer-attachment-toggle'), area=$('composer-attachment-area');
  attachments.sync('session-a','images/synthetic.png');
  $('composer-images').value='images/synthetic.png';
  assert.equal(trigger.hidden,false);
  trigger.focus();trigger.onclick();
  assert.equal(trigger.attributes.get('aria-expanded'),'true');
  assert.equal(document.activeElement,trigger);
  $('composer-attachment-image').onclick();
  assert.equal(document.activeElement,$('composer-attachment-image-panel'));
  $('composer-attachment-session-documents').onclick();
  assert.equal(opened(),1);
  assert.equal($('composer-attachment-image-panel').hidden,true);
  assert.equal($('composer-attachment-session-documents-panel').hidden,false);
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
  $('composer-document-options').hidden=true;
  attachments.sync('a','../bad');
  assert.equal($('composer-attachment-document').hidden,true);
  assert.equal($('composer-image-path-summary').classList.has('is-error'),true);
  $('composer-attachment-toggle').onclick();
  $('composer-attachment-image').onclick();
  $('document-upload-status').textContent='来自上一会话';
  attachments.sync('b','other.png');
  assert.equal($('composer-attachment-area').hidden,true);
  assert.equal(document.activeElement,$('composer-attachment-toggle'));
  assert.equal($('document-upload-status').textContent,'');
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
  assert.match(formHtml,/<button id="composer-attachment-toggle"[^>]*>.*?＋.*?附件(?:<\/span>)?<\/button>/);
  const feedback=formHtml.split('<div class="composer-attachment-feedback">')[1];
  for(const id of ['image-upload-status','composer-image-upload-list','document-upload-status',
    'composer-document-upload-list','composer-upload-pending','composer-upload-retry'])assert.ok(feedback.includes(`id="${id}"`),id);
});
