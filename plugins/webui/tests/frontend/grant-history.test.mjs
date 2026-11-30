import test from 'node:test';
import assert from 'node:assert/strict';
import {Node,descendants} from './fake-dom.mjs';
import {parseGrantHistory,renderGrantHistory} from '../../static/views/grant-history.mjs';

const grant = {grant_id:'00000000-0000-4000-8000-000000000001', subject:'client', scope:'read',
  target:'global', created_at:'2026-11-08T00:00:00.123456Z', created_by:'<img src=x>'};
const event = {event_id:'00000000-0000-4000-8000-000000000002', action:'granted',
  occurred_at:grant.created_at, actor:'<script>client</script>', grant};
const history = (events = [event]) => ({version:1, retention:'current_client_memory', limit:128, truncated:false, events});
function dom() {
  const nodes = new Map();
  const document = {createElement:tag => new Node(tag), getElementById:id => {
    if (!nodes.has(id)) nodes.set(id, new Node('div')); return nodes.get(id);
  }};
  return {document, root:document.getElementById('settings-kb-grant-history'),
    rows:document.getElementById('settings-kb-grant-history-list'), note:document.getElementById('settings-kb-grant-history-note')};
}

test('old Core history absence hides and clears an earlier history', () => {
  const d=dom();renderGrantHistory(d.document,parseGrantHistory(history()));
  assert.equal(d.rows.children.length,1);
  renderGrantHistory(d.document,parseGrantHistory(undefined));
  assert.equal(d.root.hidden,true);assert.equal(d.rows.textContent,'');assert.equal(d.note.textContent,'');
});

test('bounded history rejects malformed records, duplicate IDs and unsupported retention', () => {
  const invalid = [null, [], {...history(),version:2}, {...history(),retention:'persistent'},
    {...history(),limit:129}, {...history(),truncated:0}, history(Array(129).fill(event)), history([event,event])];
  for(const update of [{event_id:'bad'}, {action:'approved'}, {occurred_at:'not a date'}, {actor:'x'.repeat(257)},
    {grant:{...grant,scope:'exec'}}, {grant:{...grant,target:'workspace'}}, {grant:{...grant,created_by:''}},
    {grant:{...grant,created_at:''}}, {grant:{...grant,subject:[]}}]) invalid.push(history([{...event,...update}]));
  for(const value of invalid)assert.throws(()=>parseGrantHistory(value),/Invalid Grant/);
});

test('history remains literal metadata and distinguishes truncation from live authority', () => {
  const d=dom();const parsed=parseGrantHistory({...history(),truncated:true});
  renderGrantHistory(d.document,parsed,{stale:true});
  assert.equal(d.root.hidden,false);assert.match(d.rows.textContent,/<img src=x>/);assert.match(d.rows.textContent,/<script>client<\/script>/);
  assert.equal(descendants(d.rows).filter(n=>['IMG','SCRIPT','BUTTON'].includes(n.tagName)).length,0);
  assert.match(d.note.textContent,/128/);assert.match(d.note.textContent,/不代表当前权限/);
  assert.match(d.note.textContent,/较早记录/);assert.match(d.note.textContent,/请刷新/);
  // The view owns a projection rather than the mutable transport response.
  const input=history();const copy=parseGrantHistory(input);input.events[0]={...event,actor:'changed'};
  assert.equal(copy.events[0].actor,event.actor);
});

test('an invalid history replaces previous content with an explicit error', () => {
  const d=dom();renderGrantHistory(d.document,parseGrantHistory(history()));
  renderGrantHistory(d.document,null,{error:'记录格式无效'});
  assert.equal(d.root.hidden,false);assert.equal(d.rows.textContent,'');assert.equal(d.note.textContent,'记录格式无效');
});

test('empty current-client history is visible and does not imply a previous grant', () => {
  const d=dom();renderGrantHistory(d.document,parseGrantHistory(history([])));
  assert.equal(d.root.hidden,false);assert.match(d.rows.textContent,/暂无授权变更/);
  assert.doesNotMatch(d.rows.textContent,/授予|撤销/);
});
