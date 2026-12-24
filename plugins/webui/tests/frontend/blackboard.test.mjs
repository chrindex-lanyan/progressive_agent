import test from 'node:test';
import assert from 'node:assert/strict';
import {createBlackboardView} from '../../static/views/task-plan.mjs';
import {Node,doc,descendants} from './fake-dom.mjs';

const method='session.blackboard.list';

function fixture(caps=[method,'session.blackboard.set'],confirm=()=>true){
  const panel=new Node('details'), toggle=new Node('input'), preview=new Node('div'), editor=new Node('textarea');
  const editBtn=new Node('button'), saveBtn=new Node('button'), cancelBtn=new Node('button'), status=new Node('p');
  const inspector=new Node('aside');
  panel.open=true;
  preview.style={};
  preview.getBoundingClientRect=()=>({top:300,width:600,height:400});
  inspector.getBoundingClientRect=()=>({top:100,bottom:1000,width:360,height:900});
  const state={authenticated:true,workspaceId:'w',session:{id:'a'},epoch:1,connectionEpoch:1,capabilities:new Set(caps),busy:new Set()};
  const reads=[], errors=[];
  const map={
    'inspector':inspector,
    'blackboard-panel':panel,
    'blackboard-enabled':toggle,
    'blackboard-preview':preview,
    'blackboard-editor':editor,
    'blackboard-edit-btn':editBtn,
    'blackboard-save-btn':saveBtn,
    'blackboard-cancel-btn':cancelBtn,
    'blackboard-status':status,
  };
  const view=createBlackboardView(state,{
    document:{...doc,defaultView:{confirm},getElementById:id=>map[id]},
    rpc:{call:(...args)=>new Promise((resolve,reject)=>reads.push({args,resolve,reject}))},
    onUnauthorized:e=>errors.push(e),
  });
  return {view,panel,toggle,preview,editor,editBtn,saveBtn,cancelBtn,status,state,reads,errors};
}

const board=(session_id,content,enabled=true)=>({
  session_id,
  enabled,
  path:'@blackboard.md',
  content,
  sha256:'0'.repeat(64),
  bytes:content.length,
  lines:content?content.split(/\r?\n/).length:0,
});

test('renders safe Markdown single-file blackboard, coalesces hints, and reconnect refreshes',async()=>{
  const {view,preview,status,state,reads}=fixture();
  const ready=view.sync(); view.sync();
  assert.deepEqual(reads[0].args.slice(0,3),[method,{session_id:'a'},undefined]);
  assert.ok(reads[0].args[3] instanceof AbortSignal);
  view.invalidate(); view.invalidate(); assert.equal(reads.length,1);
  const raw='# Goal\n<img src=x onerror=alert(1)>';
  reads[0].resolve(board('a',raw)); await ready;
  assert.equal(preview.hidden,false);
  assert.match(preview.textContent,/Goal/);
  assert.ok(descendants(preview).every(n=>n.tagName!=='IMG' && n.tagName!=='SCRIPT'));
  assert.match(status.textContent,/@blackboard\.md · 2 行/);
  assert.equal(reads.length,2);
  reads[1].resolve(board('a','updated content')); await Promise.resolve();
  assert.match(preview.textContent,/updated content/);
  state.connectionEpoch++;
  const reconnect=view.sync(); assert.equal(preview.textContent,'');
  reads[2].resolve(board('a','restored')); await reconnect;
  assert.match(preview.textContent,/restored/);
});

test('late completions cannot cross sessions, same-id workspaces or lost capability',async()=>{
  const {view,panel,preview,state,reads}=fixture();
  const a=view.sync(); state.session={id:'b'}; const b=view.sync(); state.workspaceId='other'; const other=view.sync();
  assert.ok(reads.slice(0,2).every(r=>r.args[3].aborted));
  reads[0].resolve(board('a','old')); reads[1].resolve(board('b','old')); await Promise.all([a,b]);
  assert.equal(preview.textContent,'');
  state.capabilities.clear(); view.sync(); reads[2].resolve(board('b','late')); await other;
  assert.equal(preview.textContent,''); assert.equal(panel.hidden,true);
});

test('deletion clears the board before refresh and invalidates a pending read',async()=>{
  const {view,panel,preview,state,reads}=fixture();
  const first=view.sync(); reads[0].resolve(board('a','private')); await first;
  const changed=view.invalidate();
  state.sessionLifecycleRevocation={session_id:'a',epoch:state.epoch,lifecycle:'deleted'};
  view.sync(); view.invalidate();
  assert.equal(panel.hidden,true); assert.equal(preview.textContent,''); assert.ok(reads[1].args[3].aborted);
  reads[1].resolve(board('a','late')); await changed; assert.equal(preview.textContent,''); assert.equal(reads.length,2);
});

for(const code of [401,403,404]) test('access error '+code+' clears previous text',async()=>{
  const {view,preview,reads,errors}=fixture();
  const first=view.sync(); reads[0].resolve(board('a','private')); await first;
  const changed=view.invalidate(); reads[1].reject({status:code}); await changed;
  assert.equal(preview.textContent,''); assert.equal(errors.length,code===401?1:0);
});

test('blackboard toggles enabled and supports inline editing via session.blackboard.set',async()=>{
  const {view,toggle,editBtn,saveBtn,cancelBtn,editor,preview,status,reads}=fixture();
  const ready=view.sync();
  reads[0].resolve(board('a','',false)); await ready;
  assert.equal(toggle.checked,false); assert.equal(editBtn.hidden,true); assert.equal(status.textContent,'');

  toggle.checked=true; toggle.onchange();
  assert.equal(toggle.checked,true,'checkbox stays at target state while saving (no flicker)');
  assert.equal(toggle.disabled,true);
  assert.deepEqual(reads[1].args,['session.blackboard.set',{session_id:'a',enabled:true}]);
  reads[1].resolve(board('a','',true)); await Promise.resolve(); await Promise.resolve();
  assert.equal(toggle.checked,true); assert.equal(editBtn.hidden,false); assert.match(status.textContent,/\[空\]/);

  editBtn.onclick();
  assert.equal(editor.hidden,false); assert.equal(saveBtn.hidden,false); assert.equal(cancelBtn.hidden,false);
  editor.value='## Constraints\n- No legacy baggage';
  // Background invalidate while editing defers refresh until edit closes.
  view.invalidate(); assert.equal(reads.length,2);
  saveBtn.onclick();
  assert.deepEqual(reads[2].args,['session.blackboard.set',{session_id:'a',content:'## Constraints\n- No legacy baggage'}]);
  reads[2].resolve(board('a','## Constraints\n- No legacy baggage',true));
  await Promise.resolve(); await Promise.resolve();
  assert.equal(editor.hidden,true); assert.equal(preview.hidden,false);
  assert.match(preview.textContent,/No legacy baggage/);
});

test('draft detection handles empty edits, reverting, failed saves and declining to disable the board',async()=>{
  const {view,toggle,editBtn,saveBtn,editor,reads}=fixture(undefined,()=>false);
  const ready=view.sync(); reads[0].resolve(board('a','original')); await ready;
  editBtn.onclick();
  assert.equal(view.dirtyDraft(),null);
  editor.value='';
  assert.equal(view.dirtyDraft(),'');
  toggle.checked=false; toggle.onchange();
  assert.equal(toggle.checked,true);
  assert.equal(reads.length,1);
  assert.equal(editor.hidden,false);
  editor.value='original';
  assert.equal(view.dirtyDraft(),null);
  editor.value='edit';
  saveBtn.onclick();
  reads[1].reject(Error('offline')); await Promise.resolve();
  assert.equal(view.dirtyDraft(),'edit');
  saveBtn.onclick();
  reads[2].resolve(board('a','edit')); await Promise.resolve();
  assert.equal(view.dirtyDraft(),null);
});

test('archive in flight locks the board without resetting edits if the request fails',async()=>{
  const {view,toggle,editor,editBtn,saveBtn,cancelBtn,state,reads}=fixture();
  const ready=view.sync(); reads[0].resolve(board('a','original')); await ready;
  editBtn.onclick();
  for (const text of ['original','draft']) {
    editor.value=text;
    state.busy.add('lifecycle'); view.sync();
    for (const control of [toggle,editBtn,editor,saveBtn,cancelBtn]) assert.equal(control.disabled,true);
    assert.equal(editor.hidden,false);
    saveBtn.onclick(); cancelBtn.onclick();
    state.busy.delete('lifecycle'); view.sync();
    assert.equal(editor.disabled,false);
    assert.equal(editor.hidden,false);
    assert.equal(editor.value,text);
    assert.equal(saveBtn.disabled,false);
    assert.equal(reads.length,1);
  }
  state.busy.add('lifecycle'); view.sync();
  state.data={metadata:{lifecycle:'archived'}};
  state.busy.delete('lifecycle');
  const archived=view.sync();
  assert.equal(editor.hidden,true);
  assert.equal(view.dirtyDraft(),null);
  reads[1].resolve(board('a','original')); await archived;
  assert.equal(editBtn.hidden,true);
});

test('blackboard reconnect retains the editor, ignores old reads and warns about remote changes',async()=>{
  const {view,editor,editBtn,saveBtn,cancelBtn,state,reads,status,preview}=fixture();
  const ready=view.sync(); reads[0].resolve(board('a','original')); await ready;
  const old=view.invalidate();
  editBtn.onclick(); editor.value='unsaved';
  state.connectionEpoch++;
  const reconnected=view.sync();
  assert.ok(reads[1].args[3].aborted);
  assert.equal(editor.hidden,false);
  assert.equal(editor.value,'unsaved');
  assert.equal(saveBtn.disabled,true);
  reads[2].resolve(board('a','other edit')); await reconnected;
  reads[1].resolve(board('a','stale')); await old;
  assert.match(status.textContent,/其他位置更新/);
  assert.equal(editor.value,'unsaved');
  assert.equal(view.dirtyDraft(),'unsaved');
  assert.equal(saveBtn.disabled,false);
  cancelBtn.onclick();
  assert.equal(view.dirtyDraft(),null);
  reads[3].resolve(board('a','other edit')); await Promise.resolve();
  assert.equal(preview.textContent,'other edit');
});

test('blackboard reconnect keeps an unchanged board editable and reports revoked access',async()=>{
  const {view,editor,editBtn,saveBtn,state,status,reads}=fixture();
  const ready=view.sync(); reads[0].resolve(board('a','original')); await ready;
  editBtn.onclick(); editor.value='draft';
  state.connectionEpoch++;
  const retry=view.sync(); reads[1].resolve(board('a','original')); await retry;
  assert.equal(editor.value,'draft');
  assert.equal(saveBtn.disabled,false);
  assert.doesNotMatch(status.textContent,/其他位置更新/);
  state.connectionEpoch++;
  const denied=view.sync(); reads[2].reject({status:403}); await denied;
  assert.equal(editor.value,'');
  assert.equal(editor.hidden,true);
  assert.equal(editBtn.hidden,true);
});

test('blackboard reconnect keeps drafts through read failure and can still save',async()=>{
  const {view,editor,editBtn,saveBtn,state,reads}=fixture();
  const ready=view.sync(); reads[0].resolve(board('a','original')); await ready;
  editBtn.onclick(); editor.value='draft';
  state.connectionEpoch++;
  const retry=view.sync(); reads[1].reject(new Error('offline')); await retry;
  assert.equal(editor.hidden,false);
  assert.equal(editor.value,'draft');
  assert.equal(saveBtn.disabled,false);
  saveBtn.onclick();
  assert.deepEqual(reads[2].args,['session.blackboard.set',{session_id:'a',content:'draft'}]);
  reads[2].resolve(board('a','draft')); await Promise.resolve();
  assert.equal(editor.hidden,true);
});

for (const change of ['workspace','session','write capability']) test('blackboard edits cannot cross '+change+' changes',async()=>{
  const {view,editor,editBtn,state,reads}=fixture();
  const ready=view.sync(); reads[0].resolve(board('a','original')); await ready;
  editBtn.onclick(); editor.value='private';
  if (change==='workspace') state.workspaceId='elsewhere';
  if (change==='session') state.session={id:'b'};
  if (change==='write capability') state.capabilities.delete('session.blackboard.set');
  state.connectionEpoch++;
  const next=view.sync();
  assert.equal(editor.value,'');
  assert.equal(editor.hidden,true);
  reads[1].resolve(board(state.session.id,'new')); await next;
});

test('blackboard preview grows into the remaining inspector height',async()=>{
  const {view,preview,reads}=fixture();
  const ready=view.sync(); reads[0].resolve(board('a','line')); await ready;
  assert.equal(preview.style.maxHeight,'none');
  assert.equal(preview.style.height,'676px');
});

test('hidden previews never receive a measured height',async()=>{
  const {view,preview,reads}=fixture();
  preview.getBoundingClientRect=()=>({top:0,width:0,height:0});
  const ready=view.sync(); reads[0].resolve(board('a','line')); await ready;
  assert.equal(preview.style.height,'');
  assert.equal(preview.style.maxHeight,'');
});

test('preview height stays inside the visible inspector when scrolled',async()=>{
  const {view,preview,reads}=fixture();
  preview.getBoundingClientRect=()=>({top:50,width:600,height:400});
  const ready=view.sync(); reads[0].resolve(board('a','line')); await ready;
  assert.equal(preview.style.height,'876px');
});

test('a zero-size refit clears the previous inline height',async()=>{
  const {view,preview,reads}=fixture();
  const ready=view.sync(); reads[0].resolve(board('a','line')); await ready;
  assert.equal(preview.style.height,'676px');
  preview.getBoundingClientRect=()=>({top:0,width:0,height:0});
  const changed=view.invalidate(); reads[1].resolve(board('a','line')); await changed;
  assert.equal(preview.style.height,'');
  assert.equal(preview.style.maxHeight,'');
});
