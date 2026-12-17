import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import {bindComposerAttachments} from '../../static/composer-attachments.mjs';

const html=fs.readFileSync(new URL('../../static/index.html',import.meta.url),'utf8');
const formHtml=html.match(/<form id="composer-form"[\s\S]*?<\/form>/)?.[0]??'';
const ids=[...formHtml.matchAll(/id="([^"]+)"/g)].map(match=>match[1]);

function fixture(){
  const document={activeElement:null};
  const listeners=new Map();
  const keys=['image'];
  const innerIds=['composer-attachment-area','composer-image-options','composer-images','composer-clear-image-paths',
    ...keys.flatMap(key=>['composer-attachment-'+key,'composer-attachment-'+key+'-panel'])];
  const allIds=['composer-form','composer-input','composer-attachment-toggle','composer-image-path-state',
    'composer-image-path-summary','image-upload-status',...innerIds];
  const map=new Map(allIds.map(id=>[id,{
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
  const attachments=bindComposerAttachments($);
  $('composer-images').oninput=()=>attachments.summarize($('composer-images').value);
  return {$,document,listeners,attachments};
}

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
