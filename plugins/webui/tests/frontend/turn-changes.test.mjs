import test from 'node:test';
import assert from 'node:assert/strict';
import {collectTurnChanges,createTurnChanges} from '../../static/views/turn-changes.mjs';
import {createState,selectSession} from '../../static/state.mjs';

const start={key:'user',segmentIndex:0,row:{item:{event_id:'u',seq:'1'}},turnMeta:{userTurn:true,turnIndex:1}};
const path='src/示例.rs';
function tool(id,name,args,result={},effect='confirmed',status='completed'){
  return {key:id,segmentIndex:0,turnMeta:{},row:{
    source:{event_id:'call-'+id,message:{role:'assistant'}},index:0,
    call:{function:{name,arguments:JSON.stringify({path,...args})}},
    result:{event_id:'result-'+id,seq:String(id),message:{content:JSON.stringify({status,effect,result})}},
  }};
}
const edit=(id,old,next,expected_sha256,sha256)=>tool(id,'file.edit',{edits:[{old,new:next}],expected_sha256},{sha256});

test('only successful file edits are attributed to the model, including old receipts',()=>{
  const rejected=edit(3,'X','Y');
  rejected.row.result.tool_effect='unknown';
  const pending=edit(4,'X','Y');
  delete pending.row.result;
  const entries=[start,tool(1,'command_execute',{command:'touch b'}),tool(2,'file.write',{content:'c'},{},'unknown'),
    rejected,pending,tool(5,'file_write',{content:'e'},{},'none','failed'),tool(6,'root_file_edit',{edits:[]}),
    edit(11,'same','same','a','a')];
  assert.deepEqual(collectTurnChanges(entries),[]);
  const [turn]=collectTurnChanges([...entries,edit(7,'a','b'),edit(8,'b','c')]);
  assert.equal(turn.files.length,1);
  assert.deepEqual(turn.files[0].parts.map(p=>[p.old,p.next]),[['a','b'],['b','c']]);
});

test('private notes never resolve to project files and historical absolute paths stay display-only',()=>{
  const [turn]=collectTurnChanges([start,
    tool(1,'file.write',{path:' @blackboard.md ',content:'private'}),
    tool(2,'file.edit',{path:'@blackboard.md',edits:[{old:'a',new:'b'}]}),
    tool(3,'file.write',{path:'C:\\old\\test.rs',content:'previous'}),
    tool(4,'file.write',{path:'/tmp/test.rs',content:'old'}),
    tool(5,'file_write',{path:' @workspace.md ',content:'private'}),
    tool(6,'file_edit',{path:'@workspace.md',edits:[{old:'a',new:'b'}]}),
  ]);
  assert.deepEqual(turn.files.map(f=>f.path),['C:\\old\\test.rs','/tmp/test.rs']);
  assert.ok(turn.files.every(f=>!f.canOpen));
});

test('literal project files with note names keep their own change history',()=>{
  for(const name of ['@workspace.md','@blackboard.md']){
    const [turn]=collectTurnChanges([start,
      tool(1,'file.read',{path:name},{preview:'note',bytes:4,offset:0,sha256:'a'}),
      tool(2,'file.write',{path:'./'+name,content:'file',expected_sha256:'a'},{sha256:'b'}),
    ]);
    assert.equal(turn.files[0].path,name);
    assert.equal(turn.files[0].parts[0].old,null);
  }
});

test('collapse consecutive matched versions only, without swallowing external edits',()=>{
  const [turn]=collectTurnChanges([start,edit(1,'before','x','a','b'),edit(2,'x','y','b','c'),edit(3,'y','z','other','d')]);
  assert.deepEqual(turn.files[0].parts.map(p=>[p.old,p.next]),[['before','y'],['y','z']]);
  const writes=collectTurnChanges([start,tool(4,'file.write',{content:'a',create_new:true},{created:true,sha256:'a'}),
    tool(5,'file_write',{content:'b',expected_sha256:'a'},{created:false,sha256:'b'})]);
  assert.equal(writes[0].files[0].status,'A');
  assert.deepEqual(writes[0].files[0].parts.map(p=>[p.old,p.next]),[['','b']]);
});

test('Windows reads and writes share a relative path without rewriting Linux filenames',()=>{
  const read=tool(1,'file.read',{path:'./src/a.rs'},{offset:0,end:3,size:3,preview:'old',preview_truncated:false,sha256:'a'},'none');
  const write=tool(2,'file.write',{path:'src\\a.rs',content:'new',expected_sha256:'a'},{sha256:'b'});
  const edit=tool(3,'file.edit',{path:'src//./a.rs',edits:[{old:'new',new:'done'}]});
  const linux=collectTurnChanges([start,read,write,edit])[0].files;
  assert.deepEqual(linux.map(f=>f.path),['src\\a.rs','src/a.rs']);
  assert.equal(linux[0].canOpen,false);
  write.row.source.windows_paths=true;
  const files=collectTurnChanges([start,read,write,edit])[0].files;
  assert.deepEqual(files.map(f=>f.path),['src/a.rs']);
  assert.equal(files[0].canOpen,true);
  assert.equal(files[0].parts[0].old,'old');
});

test('a clipped receipt keeps a confirmed edit and uses the original path to fetch arguments',async()=>{
  const op=tool(1,'file.edit',{path:'.\\src\\a.rs',edits:[{old:'a',new:'b'}],expected_sha256:'before'});
  const {source,call,result}=op.row;
  const text=call.function.arguments;
  source.windows_paths=true;
  call.arguments_truncated=true;
  call.display_path='.\\src\\a.rs';
  call.function.arguments='{"edits":[';
  result.message.content='{"result":{"preview":"';
  result.tool_effect='confirmed';
  result.file_receipt={status:'completed',effect:'confirmed',result:{sha256:'after'}};
  const [turn]=collectTurnChanges([start,op],async()=>({text,size:text.length}));
  assert.equal(turn.files[0].path,'src/a.rs');
  assert.equal((await turn.files[0].load()).parts[0].next,'b');
  result.tool_effect='unknown';
  assert.deepEqual(collectTurnChanges([start,op]),[]);
  delete result.file_receipt;
  result.tool_effect='confirmed';
  assert.deepEqual(collectTurnChanges([start,op]),[]);
});

test('a matching full local or SSH read proves overwrite content, partial or stale reads do not',()=>{
  const write=tool(2,'file.write',{expected_sha256:'a',content:'next'},{sha256:'b'});
  const from=read=>collectTurnChanges([start,tool(1,'file.read',{},read,'none'),write])[0].files[0].parts[0].old;
  const local={offset:0,end:3,size:3,preview:'old',preview_truncated:false,sha256:'a'};
  assert.equal(from(local),'old');
  assert.equal(from({offset:0,next_offset:3,bytes:3,content:'old',truncated:false,sha256:'a'}),'old');
  assert.equal(from({...local,sha256:'x'}),null);
  assert.equal(from({...local,offset:1}),null);
  assert.equal(from({...local,preview_truncated:true}),null);
});

test('history gaps separate incomplete fragments instead of linking changes across missing messages',()=>{
  const turns=collectTurnChanges([start,edit(1,'one','two','a','b'),{...edit(2,'two','three','b','c'),segmentIndex:1}]);
  assert.equal(turns.length,2);
  assert.ok(turns.every(turn=>turn.partial));
  assert.deepEqual(turns.map(t=>t.files[0].parts[0].next),['three','two']);
});

test('clipped tool arguments load only on demand and remain bound to the session',async()=>{
  const state=createState();
  state.authenticated=true;
  selectSession(state,{id:'first'});
  const op=tool(2,'file_write',{content:'写入'},{created:true});
  const text=op.row.call.function.arguments;
  op.row.call.function.arguments='{"content":"';
  op.row.call.arguments_truncated=true;
  op.row.call.display_path=path;
  let turns;
  const calls=[];
  const rpc={async call(name,args){
    assert.equal(name,'session.transcript.preview');
    assert.equal(args.section,'tool_arguments');
    assert.equal(args.event_id,'call-2');
    assert.equal(args.session_id,'first');
    calls.push(args.from_byte);
    const bytes=Buffer.from(text);
    const start=args.from_byte??0,end=start?bytes.length:3;
    return {start_byte:start,end_byte:end,total_bytes:bytes.length,content:bytes.toString('utf8',start,end)};
  }};
  const view=createTurnChanges(state,{rpc,onTurnChanges:rows=>{turns=rows;}});
  view.sync([start,op],true);
  const file=turns[0].files[0];
  assert.equal(file.path,path);
  assert.equal(file.parts[0].next,null);
  assert.equal(calls.length,0);
  const detail=await file.load();
  assert.deepEqual(calls,[undefined,3]);
  assert.equal(detail.parts[0].next,'写入');
  assert.equal(file.parts[0].next,null);
  selectSession(state,{id:'second'});
  await assert.rejects(file.load(),/会话已切换/);
  assert.equal(calls.length,2);
});
