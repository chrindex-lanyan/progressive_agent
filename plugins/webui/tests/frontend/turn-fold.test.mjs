import test from 'node:test';
import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
import {acceptPreview,createState,selectSession,TRANSCRIPT_WINDOW} from '../../static/state.mjs';
import {createWorkspaceView,selectLiveTailRange,TURN_FOLD_BATCH,TURN_FOLD_WINDOW,TURN_LIVE_TAIL,TURN_RULER_LIMIT} from '../../static/views/workspace.mjs';
import {createChangesView} from '../../static/views/changes.mjs';
import {Node,doc,descendants} from './fake-dom.mjs';

function fixture(t,options={}){
  const nodes=new Map();
  const node=id=>{
    if(!nodes.has(id))nodes.set(id,Object.assign(new Node('div'),{id,scrollTop:0,scrollHeight:0,clientHeight:0}));
    return nodes.get(id);
  };
  node('conversation-scroll').insertBefore=()=>{};
  const previous=Object.getOwnPropertyDescriptor(globalThis,'document');
  Object.defineProperty(globalThis,'document',{configurable:true,value:{...doc,getElementById:node,querySelectorAll:()=>[]}});
  t.after(()=>{if(previous)Object.defineProperty(globalThis,'document',previous);else delete globalThis.document;});
  const state=createState();
  state.authenticated=true;
  selectSession(state,{id:'turn-session'});
  state.data={session:{id:'turn-session'},active_run_id:null,controls:{},runs:[]};
  const set=(id,type,seq,extra={})=>state.messages.set(id,{event_id:id,seq:String(seq),type,created_at:`2026-11-24T10:00:${String(seq).padStart(2,'0')}.000000Z`,...extra});
  const view=createWorkspaceView(state,()=>{},null,null,options);
  const render=()=>{view.render();return node('transcript-list');};
  const work=transcript=>{
    const groups=descendants(transcript).filter(child=>child.className==='turn-work');
    return {
      groups,
      details:groups.map(group=>descendants(group).find(child=>child.className==='turn-work-details')),
      body:groups.map(group=>descendants(group).find(child=>child.className==='turn-work-body')),
      tail:groups.map(group=>descendants(group).find(child=>child.className==='turn-work-tail')),
    };
  };
  return {state,node,view,render,work,set};
}

test('file changes stay accessible outside folded work and select the right turn',t=>{
  let turns,opened;
  const f=fixture(t,{onTurnChanges:items=>{turns=items;},openTurnChange:(turn,file)=>{opened=[turn,file];}});
  function addTurn(number,seq){
    f.set('u'+number,'user.message',seq,{turn_index:number,message:{role:'user',content:'改动'}});
    const calls=['a.txt','src/b.rs'].map((path,i)=>({id:'c'+i,
      function:{name:'file_edit',arguments:JSON.stringify({path,edits:[{old:'foo',new:'bar'+number}]})}}));
    f.set('m'+number,'model.response',seq+1,{message:{role:'assistant',content:'',tool_calls:calls}});
    calls.forEach(({id},i)=>f.set('r'+number+id,'tool.result',seq+2+i,{tool_effect:'confirmed',message:{
      role:'tool',tool_call_id:id,content:JSON.stringify({status:'completed',effect:'confirmed',result:{}})}}));
    f.set('a'+number,'model.response',seq+4,{message:{role:'assistant',content:'已完成'}});
  }
  addTurn(7,1);
  const first=f.render().children.at(-1);
  assert.equal(first.className,'turn-changes');
  assert.equal(first.children[0].textContent,'本轮改动 · 2 个文件');
  first.open=true;
  addTurn(8,6);
  const transcript=f.render();
  assert.equal(f.work(transcript).groups.length,2);
  assert.ok(transcript.children.includes(first)&&first.open);
  assert.deepEqual(turns.map(turn=>turn.label),['第 8 轮','第 7 轮']);
  first.children[2].click();
  assert.equal(opened[0],turns[1]);
  assert.equal(opened[1].path,'src/b.rs');
  assert.equal(opened[1].parts[0].next,'bar7');
  f.view.clearTranscript();
  assert.deepEqual(turns,[]);
});

test('the badge and collapsed transcript count confirmed files as tool results arrive',t=>{
  const f=fixture(t,{onTurnChanges:items=>side.updateTurns(items)});
  const side=createChangesView(f.state,{rpc:{call:()=>assert.fail('unexpected file read')}});
  f.state.data.active_run_id='run';
  f.set('u','user.message',1,{turn_index:1,message:{role:'user',content:'更新文件'}});
  const calls=['a.rs','b.rs','a.rs','c.rs'].map((path,i)=>({id:'edit'+i,
    function:{name:'file_edit',arguments:JSON.stringify({path,edits:[{old:'x',new:'y'}]})}}));
  f.set('m','model.response',2,{message:{role:'assistant',tool_calls:calls}});
  const confirm=i=>f.set('r'+i,'tool.result',3+i,{tool_effect:'confirmed',message:{
    role:'tool',tool_call_id:calls[i].id,content:JSON.stringify({status:'completed',result:{}})}});
  confirm(0);
  const card=f.render().children.at(-1);
  assert.equal(f.node('changes-count').textContent,'1');
  side.select('turn');
  confirm(1);confirm(2);confirm(3);
  f.render();
  assert.ok(!card.open);
  assert.equal(card.children[0].textContent,'本轮改动 · 3 个文件');
  assert.equal(f.node('changes-count').textContent,'3');
  assert.equal(f.node('changes-list').children.length,3);
});

function noticeFixture(t){
  const f=fixture(t),{state}=f;
  f.set('u','user.message',1,{message:{role:'user',content:'检查一下'}});
  state.timeline.messageReady=true;
  state.data.active_run_id='r';
  const emit=(seq,type,payload)=>state.events.set('e'+seq,{
    event_id:'e'+seq,session_id:state.session.id,seq:String(seq),type,payload:{run_id:'r',...payload},
  });
  const notices=()=>descendants(f.render()).filter(n=>n.className?.startsWith('run-notice')).map(n=>n.textContent);
  return {...f,emit,notices};
}

test('current failure is shown once with retry count and becomes history on resume',t=>{
  const f=noticeFixture(t);
  f.state.data.metadata={lifecycle:'active'};
  f.state.data.active_run_id=null;
  f.state.data.runs=[{id:'r',status:'failed',reason:'provider_error'}];
  f.emit(2,'model.failed',{attempt_id:'a',purpose:'main',kind:'transport',code:'http_transport',attempt:2});
  f.emit(3,'run.finished',{status:'failed',model_failure_attempt_id:'a'});
  assert.deepEqual(f.notices(),[]);
  assert.equal(f.node('run-activity').hidden,true);
  assert.match(f.node('run-failure-notice').textContent,/检查网络/);
  assert.doesNotMatch(f.node('run-failure-notice').textContent,/http_transport/);
  assert.match(f.node('failure-code').textContent,/已重试 2 次.*http_transport/);
  assert.equal(f.node('failure-details').hidden,false);
  f.state.data.active_run_id='next';
  assert.deepEqual(f.notices(),['本轮运行失败 · 已重试 2 次 · transport · http_transport']);
  assert.equal(f.node('run-activity').hidden,false);
  assert.equal(f.node('run-failure-notice').hidden,true);
  assert.deepEqual([...f.state.messages.keys()],['u']);
});

test('one visible retry row follows a frozen request without changing transcript records',t=>{
  const f=noticeFixture(t);
  const failed={purpose:'main',snapshot_event_id:'s',retryable:true,max_attempts:4,http_status:503,code:'<private>',body:'private'};
  f.emit(2,'model.failed',{...failed,attempt:0});
  assert.deepEqual(f.notices(),[]);
  assert.equal(f.node('run-activity-label').textContent,'正在重试（1/3）… · HTTP 503');
  f.emit(3,'model.failed',{...failed,attempt:1});
  assert.deepEqual(f.notices(),[]);
  assert.equal(f.node('run-activity-label').textContent,'正在重试（2/3）… · HTTP 503');
  assert.deepEqual([...f.state.messages.keys()],['u']);
  assert.equal(f.node('transcript-status').textContent,'','live updates do not expose the event cursor');
  f.emit(4,'model.response',{purpose:'main',snapshot_event_id:'s'});
  f.set('e4','model.response',4,{run_id:'r',message:{role:'assistant',content:'检查完成'}});
  assert.deepEqual(f.notices(),['重试成功（第 2 次）']);
  assert.equal(f.node('run-activity-label').textContent,'正在处理请求…');
  assert.ok(f.render().textContent.indexOf('重试成功')<f.render().textContent.indexOf('检查完成'));
  assert.equal(f.state.messages.size,2);
});

test('live retry resumes on the first new thought or answer, but success waits for commit',t=>{
  const f=noticeFixture(t);
  const failed={purpose:'main',snapshot_event_id:'s',step_id:'step',retryable:true,max_attempts:4};
  const preview=(attempt_id,message)=>{
    assert.equal(acceptPreview(f.state,{session_id:f.state.session.id,run_id:'r',step_id:'step',attempt_id,preview:{message}}),true);
    f.view.renderPreviewFrame();
  };
  const label=()=>f.node('run-activity-label').textContent;
  preview('a',{reasoning_content:'先前的思考'});
  f.emit(2,'model.failed',{...failed,attempt:0,attempt_id:'a'});
  f.render();
  assert.match(label(),/正在重试（1\/3）/);
  preview('b',{reasoning_content:' '});
  assert.match(label(),/正在重试（1\/3）/);
  preview('b',{reasoning_content:'新的思考'});
  assert.equal(label(),'正在处理请求…');
  assert.deepEqual(f.notices(),[]);
  assert.equal(label(),'正在处理请求…');
  f.emit(3,'model.failed',{...failed,attempt:1,attempt_id:'b'});
  f.render();
  assert.match(label(),/正在重试（2\/3）/);
  preview('c',{content:'开始回答'});
  assert.equal(label(),'正在处理请求…');
  f.emit(4,'model.response',{purpose:'main',snapshot_event_id:'s',step_id:'step'});
  assert.deepEqual(f.notices(),['重试成功（第 2 次）']);
});

test('a preview from the first failure cannot hide a second retry without output',t=>{
  const f=noticeFixture(t);
  const failed={purpose:'main',snapshot_event_id:'s',step_id:'step',retryable:true,max_attempts:4};
  assert.ok(acceptPreview(f.state,{session_id:f.state.session.id,run_id:'r',step_id:'step',
    attempt_id:'a',preview:{message:{reasoning_content:'旧预览'}}}));
  // One event page may contain both failures before transcript handoff.
  f.emit(2,'model.failed',{...failed,attempt:0,attempt_id:'a'});
  f.emit(3,'model.failed',{...failed,attempt:1,attempt_id:'b'});
  f.render();
  assert.match(f.node('run-activity-label').textContent,/正在重试（2\/3）/);
});

test('empty retries show the tighter remaining budget, including mixed errors',t=>{
  const f=noticeFixture(t);
  const failed={purpose:'main',snapshot_event_id:'s',retryable:true,max_attempts:6,empty_reply_limit:3};
  f.emit(2,'model.failed',{...failed,attempt:0,empty_replies:1});
  f.render();
  assert.match(f.node('run-activity-label').textContent,/正在重试（1\/2）/);
  const label=f.node('run-activity-label'),icon=f.node('run-activity-icon');
  const glyph=label.children[0],sweep=icon.children[0];
  assert.ok(glyph&&sweep);
  f.emit(3,'model.failed',{...failed,attempt:1,empty_replies:2});
  f.render();
  assert.match(f.node('run-activity-label').textContent,/正在重试（2\/2）/);
  assert.equal(label.children[0],glyph,'updating the attempt count does not restart the wave');
  assert.equal(icon.children[0],sweep,'the logo stays in sync with the wave');
  f.emit(4,'model.failed',{...failed,attempt:2,empty_replies:2,max_attempts:4});
  f.render();
  assert.match(f.node('run-activity-label').textContent,/正在重试（3\/3）/);
});

test('run failure stays at its original turn with only the linked error tags',t=>{
  const f=noticeFixture(t);
  f.emit(2,'model.failed',{purpose:'main',snapshot_event_id:'s',attempt_id:'a',retryable:true});
  assert.deepEqual(f.notices(),[]);
  assert.equal(f.node('run-activity-label').textContent,'正在重试…');
  f.emit(3,'model.failed',{purpose:'main',snapshot_event_id:'s',attempt_id:'b',attempt:1,retryable:false,kind:'protocol',code:'missing_terminal',body:'private'});
  f.emit(4,'model.failed',{purpose:'context_summary',attempt_id:'c',kind:'transport',http_status:403});
  f.emit(5,'run.finished',{status:'failed',model_failure_attempt_id:'b',reason:'runtime_step_failed'});
  f.state.data.active_run_id='next';
  f.set('u2','user.message',6,{message:{role:'user',content:'下一轮'}});
  assert.deepEqual(f.notices(),['本轮运行失败 · 已重试 1 次 · protocol · missing_terminal']);
  assert.ok(f.render().textContent.indexOf('本轮运行失败')<f.render().textContent.indexOf('下一轮'));
  selectSession(f.state,{id:'elsewhere'});
  assert.deepEqual(f.notices(),[]);
});

for(const {reason,requests,pattern} of [
  {reason:'tool_call_batch_limit',requests:1,pattern:/工具调用过多.*未执行.*分批/},
  {reason:'skill_selection_changed',requests:0,pattern:/技能.*变更.*重试/},
  {reason:'future_core_failure',requests:1,pattern:/future_core_failure/},
]){
  test('current failure explains '+reason+' before it moves to history',t=>{
    const f=noticeFixture(t);
    f.state.data.metadata={lifecycle:'active'};
    f.state.data.active_run_id=null;
    f.state.data.runs=[{id:'r',status:'failed',reason,requests}];
    f.emit(2,'run.finished',{status:'failed',reason,model_failure_attempt_id:null});
    assert.deepEqual(f.notices(),[]);
    const message=f.node('run-failure-notice').textContent;
    assert.match(message+' '+f.node('failure-code').textContent,pattern);
    assert.doesNotMatch(message,/没有记录/);
    f.state.data.runs=[{id:'r',status:'failed',requests}];
    f.render();
    assert.equal(f.node('run-failure-notice').textContent,message,'terminal event alone retains the reason');
    f.state.data.active_run_id='next';
    assert.deepEqual(f.notices(),['本轮运行失败 · '+reason]);
  });
}

test('current failures retain terminal provider tags when no model.failed event exists',t=>{
  const f=noticeFixture(t);
  f.state.data.metadata={lifecycle:'active'};
  f.state.data.active_run_id=null;
  f.state.data.runs=[{id:'r',status:'failed',requests:0}];
  f.emit(2,'run.finished',{status:'failed',reason:'runtime_step_failed',provider_kind:'protocol',provider_code:'invalid_request',body:'private'});
  assert.deepEqual(f.notices(),[]);
  const message=f.node('run-failure-notice').textContent;
  assert.match(message,/发出模型请求前/);
  assert.equal(f.node('failure-code').textContent,'protocol · invalid_request');
  assert.doesNotMatch(message,/private|runtime_step_failed/);
  f.emit(3,'run.finished',{status:'failed',reason:'private error details'});
  f.render();
  assert.doesNotMatch(f.node('run-failure-notice').textContent+f.node('failure-code').textContent,/private|invalid_request/);
});

test('a current summary block keeps its diagnostic and recovery action together across pages',t=>{
  const f=noticeFixture(t),reason='l2_summary_request_failed';
  f.state.data.metadata={lifecycle:'active'};
  f.state.data.active_run_id=null;
  f.state.data.runs=[{id:'r',status:'failed',reason:'context_window_exceeded',context_block_reason:reason}];
  f.state.data.usage={compaction:{history:[{seq:'2',run_id:'r',outcome:'blocked',reason,
    summary_failure:{wire_model:'flash',error:{http_status:503,kind:'server',code:'unavailable'}}}]}};
  const verify=()=>{
    assert.deepEqual(f.notices(),[]);
    const message=f.node('run-failure-notice').textContent;
    assert.match(message,/摘要模型请求失败 · flash · HTTP 503 · server · unavailable.*恢复/);
    assert.equal(message.split('摘要模型请求失败').length,2);
  };
  verify();
  f.emit(3,'run.finished',{status:'failed',reason:'context_window_exceeded',context_block_reason:reason});
  verify();
  f.state.data.active_run_id='next';
  assert.deepEqual(f.notices(),['主请求未发送 · 摘要模型请求失败 · flash · HTTP 503 · server · unavailable']);
});

test('a blocked context explains the local cause once in the transcript',t=>{
  const f=noticeFixture(t);
  f.state.data.usage={compaction:{history:[{seq:'2',mode:'automatic',outcome:'blocked',trigger:'hard_gate',reason:'l2_recent_window'}]}};
  f.emit(3,'run.finished',{status:'failed',reason:'context_window_exceeded',context_block_reason:'l2_recent_window'});
  assert.equal(f.notices().length,1);
  assert.match(f.notices()[0],/主请求未发送.*近期保护窗口/);
});

test('a summary block keeps one diagnostic across history and terminal event pages',t=>{
  const f=noticeFixture(t);
  const reason='l2_summary_request_failed';
  const row={seq:'3',run_id:'r',mode:'automatic',outcome:'blocked',reason,
    summary_failure:{wire_model:'flash',error:{http_status:503,kind:'server',code:'unavailable'}}};
  const expected=['主请求未发送 · 摘要模型请求失败 · flash · HTTP 503 · server · unavailable'];
  f.state.data.usage={compaction:{history:[row]}};
  assert.deepEqual(f.notices(),expected);
  f.emit(4,'run.finished',{status:'failed',context_block_reason:reason});
  assert.deepEqual(f.notices(),expected);
  f.state.timeline.liveBefore='4';
  assert.deepEqual(f.notices(),expected);
  f.state.data.usage.compaction.history=[];
  assert.deepEqual(f.notices(),['主请求未发送 · 摘要模型请求失败']);
});

test('a manual block preserves a separate failed attempt and another run with the same reason',t=>{
  const f=noticeFixture(t),reason='l2_summary_request_failed';
  const row={run_id:'r',mode:'manual',outcome:'blocked',reason};
  f.state.data.usage={compaction:{history:[
    {...row,seq:'6',summary_failure:{wire_model:'flash'}},
    {...row,seq:'5',outcome:'failed',summary_failure:{wire_model:'first'}},
    {...row,seq:'2',run_id:'other',summary_failure:{wire_model:'prior'}},
  ]}};
  f.emit(3,'run.finished',{run_id:'other',status:'failed',context_block_reason:reason});
  f.emit(7,'run.finished',{status:'failed',context_block_reason:'request_wire_limit'});
  assert.deepEqual(f.notices(),[
    '主请求未发送 · 摘要模型请求失败 · prior',
    '压缩失败 · 摘要模型请求失败 · first',
    '主请求未发送 · 主请求大小超过本地字节上限 · 摘要模型请求失败 · flash',
  ]);
});

test('manual compaction on a stopped session and automatic summaries settle in the chat',t=>{
  const f=noticeFixture(t),c={manual_running:true,history:[]};
  f.state.data.controls.user_stopped=true;
  f.state.data.usage={compaction:c};
  f.state.eventCursor='2';
  assert.deepEqual(f.notices(),[]);
  assert.equal(f.node('run-activity-label').textContent,'正在压缩上下文…');
  c.manual_running=false;
  c.history.push({mode:'manual',outcome:'skipped',reason:'l2_no_new_history',seq:'3'});
  assert.match(f.notices()[0],/已跳过压缩.*没有新增/);
  f.state.data.controls.user_stopped=false;
  f.emit(4,'request.snapshot',{purpose:'context_summary'});
  assert.equal(f.notices().length,1,'no duplicate pending compression in history');
  assert.equal(f.node('run-activity-label').textContent,'正在压缩上下文…');
  f.emit(5,'request.snapshot',{purpose:'main'});
  c.history.unshift({seq:'5',mode:'automatic',projection_version:4,outcome:'applied',unit:'tokens',before_bytes:800,after_bytes:200});
  assert.equal(f.notices().length,2);
  assert.match(f.notices().at(-1),/上下文已压缩.*800.*200/);
  assert.equal(f.node('run-activity-label').textContent,'正在处理请求…');
  assert.equal(f.state.messages.size,1);
});

test('a failed extension keeps the successful first summary visible',t=>{
  const f=noticeFixture(t);
  f.state.data.usage={compaction:{history:[
    {seq:'5',mode:'automatic',projection_version:4,outcome:'applied'},
    {seq:'4',mode:'automatic',outcome:'failed',reason:'l2_summary_invalid_output',summary_failure:{extension:true}},
  ]}};
  assert.deepEqual(f.notices(),['追加摘要失败 · 摘要模型返回内容无效','上下文已压缩']);
});

test('automatic summary failure stays visible when the main request continues',t=>{
  const f=noticeFixture(t);
  f.emit(2,'request.snapshot',{purpose:'context_summary'});
  f.state.data.usage={compaction:{history:[{seq:'3',mode:'automatic',outcome:'failed',
    reason:'l2_summary_request_failed',summary_failure:{selection:{model_id:'default'},wire_model:'flash',
      error:{kind:'server',http_status:503,code:'unavailable',message:'private'}}}]}};
  const expected=['压缩失败 · 摘要模型请求失败 · flash · HTTP 503 · server · unavailable'];
  assert.deepEqual(f.notices(),expected);
  f.emit(4,'request.snapshot',{purpose:'main'});
  assert.deepEqual(f.notices(),expected);
  assert.equal(f.state.messages.size,1);
});

test('automatic local planning and request failures have specific notices without provider errors',t=>{
  const f=noticeFixture(t);
  const row={mode:'automatic',outcome:'failed'};
  f.state.data.usage={compaction:{history:[
    {...row,seq:'3',reason:'l2_summary_request_invalid'},
    {...row,seq:'2',reason:'l2_planning_failed'},
  ]}};
  assert.deepEqual(f.notices(),['压缩失败 · 无法确定可摘要的历史范围','压缩失败 · 无法构造有效的摘要请求']);
});

test('stopping a retry clears it even before the session state catches up',t=>{
  const f=noticeFixture(t);
  f.emit(2,'model.failed',{purpose:'main',snapshot_event_id:'a',retryable:true});
  f.emit(3,'run.finished',{status:'stopped'});
  assert.deepEqual(f.notices(),[]);
});

test('failure stays visible below a folded tool batch and passive compression is quiet',t=>{
  const f=noticeFixture(t);
  const calls=Array.from({length:5},(_,i)=>({id:'c'+i,function:{name:'file_read',arguments:'{}'}}));
  f.set('m','model.response',2,{run_id:'r',message:{role:'assistant',content:'',tool_calls:calls}});
  calls.forEach(({id},i)=>f.set(id,'tool.result',3+i,{message:{role:'tool',tool_call_id:id,content:'ok'}}));
  f.state.data.active_run_id=null;
  f.state.data.runs=[{id:'r',status:'failed'}];
  f.state.data.usage={compaction:{history:[
    {seq:'8',mode:'automatic',outcome:'applied',projection_version:3},
    {seq:'9',mode:'automatic',outcome:'reused',projection_version:4},
  ]}};
  f.emit(10,'run.finished',{status:'failed',provider_kind:'protocol',provider_code:'invalid_request'});
  assert.deepEqual(f.notices(),['本轮运行失败 · protocol · invalid_request']);
  assert.equal(f.render().children.at(-1).className,'run-notice is-error');
});

function addWorkTurn(f,{final='最终答案',runStatus='completed'}={}){
  f.set('u1','user.message',1,{turn_index:1,message:{role:'user',content:'请检查文件'}});
  f.set('m1','model.response',2,{run_id:'run-1',request_duration_ms:2000,message:{role:'assistant',reasoning_content:'先读取文件',content:'准备调用工具',
    tool_calls:[{id:'call-1',function:{name:'file_read',arguments:'{"path":"note.txt"}'}}]}});
  f.set('r1','tool.result',3,{duration_ms:1000,message:{role:'tool',tool_call_id:'call-1',content:'文件内容'}});
  f.set('m2','model.response',7,{run_id:'run-1',request_duration_ms:1000,message:{role:'assistant',reasoning_content:'最终思考',content:final}});
  f.state.data={session:{id:'turn-session'},active_run_id:null,controls:{},runs:[{id:'run-1',status:runStatus}]};
}

test('switching back restores the reading offset and expanded turn without retaining its DOM',t=>{
  const f=fixture(t);addWorkTurn(f);
  f.state.capabilities.add(TRANSCRIPT_WINDOW);
  f.state.timeline.messageReady=true;
  const scroll=f.node('conversation-scroll');
  scroll.scrollHeight=1800;scroll.clientHeight=500;
  const original=f.work(f.render()).details[0];
  original.open=true;original.dispatch('toggle');
  scroll.scrollTop=305;
  selectSession(f.state,{id:'other'});f.render();
  assert.equal(scroll.scrollTop,1300);
  selectSession(f.state,{id:'turn-session'});
  const restored=f.work(f.render()).details[0];
  assert.notEqual(restored,original);
  assert.equal(restored.open,true);
  assert.equal(scroll.scrollTop,305);
});

test('completed turns collapse non-answer work above the final answer and preserve expansion',t=>{
  const f=fixture(t);addWorkTurn(f);
  const transcript=f.render();
  assert.deepEqual(transcript.children.map(child=>child.className),[
    'turn-divider','msg-row msg-user','turn-work','msg-row msg-assistant',
  ]);
  const {groups,details,body}=f.work(transcript);
  assert.equal(groups.length,1);
  assert.equal(details[0].open,false,'completed turn starts folded');
  assert.equal(details[0].dataset.collapsible,'true');
  assert.equal(details[0].dataset.status,'completed');
  assert.match(details[0].children[0].textContent,/^已工作 7 秒$/);
  assert.equal(details[0].children[0].getAttribute('aria-expanded'),'false');
  assert.equal(body[0].children.length,0,'collapsed work is not materialized');
  const final=transcript.children[3];
  assert.match(final.className,/msg-assistant/);
  assert.match(final.textContent,/最终答案/);
  assert.doesNotMatch(final.textContent,/最终思考/,'final reasoning belongs to the work fold');
  const groupsNode=groups[0],detailsNode=details[0],finalNode=final;
  // Expanding materializes the process on demand.
  details[0].open=true;details[0].dispatch('toggle');
  const bodyChildren=body[0].children;
  assert.deepEqual(bodyChildren.map(child=>child.tagName==='DETAILS'?'reasoning':child.className),[
    'msg-row msg-assistant has-reasoning','msg-row msg-tool tool-card','reasoning',
  ]);
  assert.match(body[0].textContent,/先读取文件/);
  assert.match(body[0].textContent,/最终思考/);
  assert.match(body[0].textContent,/准备调用工具/);
  const bodyNode=bodyChildren[0];
  // User expansion survives reconciliation and keeps the same DOM nodes.
  f.state.data.runs[0].finished_at='2026-11-24T10:00:10.000000Z';
  const next=f.render();
  const after=f.work(next);
  assert.equal(after.details[0],detailsNode);
  assert.equal(after.details[0].open,true);
  assert.equal(after.details[0].children[0].getAttribute('aria-expanded'),'true');
  assert.equal(after.groups[0],groupsNode);
  assert.equal(after.body[0].children[0],bodyNode);
  assert.equal(next.children[3],finalNode);
  // Collapsing releases the materialized process DOM again.
  details[0].open=false;details[0].dispatch('toggle');
  assert.equal(body[0].children.length,0,'collapsing releases process DOM');
  assert.equal(details[0].children[0].getAttribute('aria-expanded'),'false');
  const collapsed=f.render();
  const afterCollapse=f.work(collapsed);
  assert.equal(afterCollapse.details[0].open,false);
  assert.equal(afterCollapse.body[0].children.length,0);
});

test('running and failed turns stay expanded without collapsing control',t=>{
  const f=fixture(t);addWorkTurn(f,{runStatus:'failed'});
  let {details}=f.work(f.render());
  assert.equal(details[0].open,true);
  assert.equal(details[0].dataset.collapsible,'false');
  assert.equal(details[0].dataset.status,'failed');
  assert.equal(details[0].children[0].textContent,'本轮失败');
  assert.equal(details[0].children[0].getAttribute('aria-disabled'),'true');

  f.state.data={session:{id:'turn-session'},active_run_id:'run-1',controls:{},runs:[{id:'run-1',status:'active'}]};
  ({details}=f.work(f.render()));
  assert.equal(details[0].open,true);
  assert.equal(details[0].dataset.collapsible,'false');
  assert.equal(details[0].dataset.status,'running');
  assert.equal(details[0].children[0].textContent,'正在工作');
  // The non-collapsible summary refuses a native toggle request.
  const prevented=details[0].children[0].onclick({preventDefault(){return true;}});
  assert.equal(prevented,undefined);
});

test('single-answer turns and trailing notices remain outside any work fold',t=>{
  const f=fixture(t);
  f.set('u1','user.message',1,{turn_index:1,message:{role:'user',content:'直接回答'}});
  f.set('a1','model.response',2,{run_id:'run-1',message:{role:'assistant',content:'这是一个简单回答'}});
  f.set('n1','team.mode.changed',3,{injection:{origin:'team_message'},message:{role:'user',content:'通知'}});
  f.state.data={session:{id:'turn-session'},active_run_id:null,controls:{},runs:[{id:'run-1',status:'completed'}]};
  const transcript=f.render();
  assert.equal(f.work(transcript).groups.length,0);
  assert.deepEqual(transcript.children.map(child=>child.className),[
    'turn-divider','msg-row msg-user','msg-row msg-assistant','msg-row msg-system msg-notice',
  ]);
  assert.match(transcript.children[2].textContent,/这是一个简单回答/);
  assert.match(transcript.children[3].textContent,/通知/);

  // A turn with work and a trailing notice keeps the notice after the answer.
  f.state.messages.clear();
  addWorkTurn(f);
  f.set('n2','team.mode.changed',8,{injection:{origin:'team_message'},message:{role:'user',content:'尾随通知'}});
  const withTail=f.render();
  const children=withTail.children;
  assert.equal(children.at(-2).className,'msg-row msg-assistant');
  assert.match(children.at(-2).textContent,/最终答案/);
  assert.equal(children.at(-1).className,'msg-row msg-system msg-notice');
  assert.match(children.at(-1).textContent,/尾随通知/);
});

test('a tail window without the user row still folds completed work',t=>{
  const f=fixture(t);addWorkTurn(f);
  f.state.messages.delete('u1');
  const transcript=f.render();
  assert.deepEqual(transcript.children.map(child=>child.className),[
    'turn-work','msg-row msg-assistant',
  ]);
  const {groups,details,body}=f.work(transcript);
  assert.equal(groups.length,1);
  assert.equal(details[0].open,false);
  assert.equal(details[0].dataset.collapsible,'true');
  assert.equal(body[0].children.length,0,'tail-window fold is lazy');
  details[0].open=true;details[0].dispatch('toggle');
  assert.match(body[0].textContent,/准备调用工具/);
  assert.match(transcript.children[1].textContent,/最终答案/);
});

test('intermediate answers stay visible between separate work folds',t=>{
  const f=fixture(t);
  f.set('u1','user.message',1,{turn_index:1,message:{role:'user',content:'继续检查'}});
  f.set('m1','model.response',2,{run_id:'run-1',request_duration_ms:1000,message:{role:'assistant',reasoning_content:'第一段思考',content:'',
    tool_calls:[{id:'call-1',function:{name:'file_read',arguments:'{"path":"a.txt"}'}}]}});
  f.set('r1','tool.result',3,{duration_ms:1000,message:{role:'tool',tool_call_id:'call-1',content:'A'}});
  f.set('a1','model.response',5,{run_id:'run-1',request_duration_ms:1000,message:{role:'assistant',content:'中间回答'}});
  f.set('m2','model.response',6,{run_id:'run-1',request_duration_ms:1000,message:{role:'assistant',reasoning_content:'第二段思考',content:'',
    tool_calls:[{id:'call-2',function:{name:'file_read',arguments:'{"path":"b.txt"}'}}]}});
  f.set('r2','tool.result',7,{duration_ms:1000,message:{role:'tool',tool_call_id:'call-2',content:'B'}});
  f.set('a2','model.response',9,{run_id:'run-1',request_duration_ms:1000,message:{role:'assistant',content:'最终回答'}});
  f.state.data={session:{id:'turn-session'},active_run_id:null,controls:{},runs:[{id:'run-1',status:'completed'}]};
  const transcript=f.render();
  assert.deepEqual(transcript.children.map(child=>child.className),[
    'turn-divider','msg-row msg-user','turn-work','msg-row msg-assistant','turn-work','msg-row msg-assistant',
  ]);
  const {groups,details,body}=f.work(transcript);
  assert.equal(groups.length,2);
  assert.equal(body[0].children.length,0);
  assert.equal(body[1].children.length,0);
  for(const item of details){item.open=true;item.dispatch('toggle');}
  assert.match(body[0].textContent,/第一段思考/);
  assert.match(body[0].textContent,/A/);
  assert.doesNotMatch(body[0].textContent,/中间回答/);
  assert.match(transcript.children[3].textContent,/中间回答/);
  assert.match(body[1].textContent,/第二段思考/);
  assert.match(body[1].textContent,/B/);
  assert.match(transcript.children[5].textContent,/最终回答/);
});

test('older history merges with live rows while preserving live fold expansion and lazy older work',t=>{
  const f=fixture(t);addWorkTurn(f);
  for(const row of f.state.messages.values())row.seq=String(Number(row.seq)+100);
  const live=f.render();
  const liveWork=f.work(live);
  liveWork.details[0].open=true;liveWork.details[0].dispatch('toggle');
  const liveGroup=liveWork.groups[0],liveBody=liveWork.body[0];
  assert.match(liveBody.textContent,/准备调用工具/);
  const page=new Map([
    ['u0',{event_id:'u0',seq:'1',type:'user.message',turn_index:1,created_at:'2026-11-24T09:00:00.000000Z',message:{role:'user',content:'更早的问题'}}],
    ['m0',{event_id:'m0',seq:'2',type:'model.response',run_id:'run-0',created_at:'2026-11-24T09:00:01.000000Z',message:{role:'assistant',reasoning_content:'更早思考',content:'更早过程',tool_calls:[{id:'call-0',function:{name:'file_read',arguments:'{"path":"old.txt"}'}}]}}],
    ['r0',{event_id:'r0',seq:'3',type:'tool.result',duration_ms:500,message:{role:'tool',tool_call_id:'call-0',content:'旧结果'}}],
    ['a0',{event_id:'a0',seq:'4',type:'model.response',run_id:'run-0',created_at:'2026-11-24T09:00:02.000000Z',message:{role:'assistant',content:'更早回答'}}],
  ]);
  f.state.timeline.archive={messages:page,before:null,after:null};
  const next=f.render();
  const work=f.work(next);
  assert.equal(work.groups.length,2);
  assert.ok(work.groups.includes(liveGroup),'live fold node stays connected');
  assert.match(liveBody.textContent,/准备调用工具/);
  const older=work.groups.find(group=>group!==liveGroup),olderIndex=work.groups.indexOf(older);
  assert.equal(work.details[olderIndex].open,false,'older completed work starts folded');
  assert.equal(work.body[olderIndex].children.length,0,'older fold stays lazy');
  assert.match(next.textContent,/更早回答/);
  assert.match(next.textContent,/请检查文件/);
  // Returning to the live tail drops the archive rows and unfolds nothing stale.
  f.state.timeline.archive=null;
  const back=f.render();
  assert.equal(f.work(back).groups.length,1);
  assert.ok(f.work(back).groups.includes(liveGroup));
  assert.match(liveBody.textContent,/准备调用工具/);
  assert.doesNotMatch(back.textContent,/更早回答/);
});

test('prepending steps to an expanded turn preserves its disclosure and already visible work',t=>{
  const f=fixture(t);addWorkTurn(f);
  const page=new Map();
  for(const id of ['u1','m1','r1']){
    page.set(id,f.state.messages.get(id));f.state.messages.delete(id);
  }
  f.set('m0','model.response',4,{run_id:'run-1',message:{role:'assistant',reasoning_content:'继续核对',content:'',
    tool_calls:[{id:'call-2',function:{name:'file_read',arguments:'{"path":"second.txt"}'}}]}});
  f.set('r0','tool.result',5,{message:{role:'tool',tool_call_id:'call-2',content:'更多内容'}});
  const initial=f.work(f.render());
  const disclosure=initial.details[0];
  disclosure.open=true;disclosure.dispatch('toggle');
  const step=initial.body[0].children[0];
  f.state.timeline.archive={messages:page,before:null,after:null};
  const expanded=f.work(f.render());
  assert.equal(expanded.details[0],disclosure);
  assert.ok(disclosure.open);
  assert.ok(expanded.body[0].contains(step));
  assert.match(expanded.body[0].textContent,/先读取文件.*继续核对/s);
  disclosure.open=false;disclosure.dispatch('toggle');
  assert.equal(f.work(f.render()).details[0].open,false);
});

test('a long expanded turn materializes process in sliding batches and releases on collapse',t=>{
  const f=fixture(t);
  const scroller=f.node('conversation-scroll');
  const stage=new Node('div');
  scroller.parentNode={insertBefore:n=>stage.append(n)};
  Object.assign(scroller,{scrollHeight:2000,clientHeight:400});
  f.state.messages.clear();
  f.set('u1','user.message',1,{turn_index:1,message:{role:'user',content:'批量检查'}});
  const pairs=(TURN_FOLD_WINDOW+TURN_FOLD_BATCH)/2,total=pairs*2,last=pairs-1;
  let seq=2;
  for(let i=0;i<pairs;i++){
    f.set('m'+i,'model.response',seq++,{run_id:'run-1',request_duration_ms:100,message:{role:'assistant',reasoning_content:'思考 '+i,content:'',
      tool_calls:[{id:'call-'+i,function:{name:'file_read',arguments:JSON.stringify({path:'f'+i+'.txt'})}}]}});
    f.set('r'+i,'tool.result',seq++,{duration_ms:100,message:{role:'tool',tool_call_id:'call-'+i,content:'结果 '+i}});
  }
  f.set('a1','model.response',seq,{run_id:'run-1',request_duration_ms:100,message:{role:'assistant',content:'全部完成'}});
  f.state.data={session:{id:'turn-session'},active_run_id:null,controls:{},runs:[{id:'run-1',status:'completed'}]};
  const transcript=f.render();
  const work=f.work(transcript);
  assert.equal(work.groups.length,1);
  assert.equal(work.body[0].children.length,0,'completed fold starts unmaterialized');
  work.details[0].open=true;work.details[0].dispatch('toggle');
  const body=work.body[0];
  const edge=kind=>descendants(body).find(node=>node.tagName==='BUTTON'&&node.className.includes('turn-work-'+kind));
  assert.ok(body.children.length<=TURN_FOLD_BATCH+2,'only the first batch is materialized');
  assert.match(body.textContent,/思考 0\b/);
  assert.doesNotMatch(body.textContent,new RegExp(`思考 ${last}\\b`),'far batch is not materialized');
  const later=edge('later');
  assert.ok(later);assert.match(later.textContent,new RegExp(`还有 ${total-TURN_FOLD_BATCH} 步`));
  later.onclick();
  assert.match(body.textContent,new RegExp(`思考 ${TURN_FOLD_BATCH/2}\\b`),'next batch appended after expanding');
  for(let step=0;step<10;step++){const next=edge('later');if(!next)break;next.onclick();}
  assert.match(body.textContent,new RegExp(`思考 ${last}\\b`),'tail batch becomes reachable');
  const earlier=edge('earlier');
  assert.ok(earlier,'trimmed head offers reloading earlier work');
  assert.ok(body.children.length<=TURN_FOLD_WINDOW+2,'fold DOM stays inside the sliding window');
  assert.doesNotMatch(body.textContent,/思考 0\b/,'oldest batch was trimmed from DOM');
  const nav=stage.children[0];
  scroller.scrollTop=700;scroller.dispatch('scroll',{target:scroller});
  nav.children[0].onclick();
  assert.match(body.textContent,/思考 0\b/);
  nav.children[1].onclick();
  assert.match(body.textContent,new RegExp(`思考 ${last}\\b`));
  assert.equal(work.details[0].open,true);
  assert.ok(body.children.length<=TURN_FOLD_WINDOW+2);
  for(let step=0;step<5&&!/思考 0\b/.test(body.textContent);step++){
    const next=edge('earlier');if(!next)break;next.onclick();
  }
  assert.match(body.textContent,/思考 0\b/,'scrolling back reloads earlier work');
  // A later turn with no tool calls must not move this fold to another batch.
  f.set('u2','user.message',++seq,{turn_index:2,message:{role:'user',content:'再看一眼'}});
  f.set('a2','model.response',++seq,{run_id:'run-2',message:{role:'assistant',content:'直接回答'}});
  f.render();
  const firstStep=body.children[0];
  nav.children[1].onclick();
  assert.ok(body.children[0]===firstStep,'jumping to a newer plain answer preserves the previous turn');
  assert.match(body.textContent,/思考 0\b/);
  scroller.scrollHeight=scroller.clientHeight;scroller.scrollTop=0;
  work.details[0].open=false;work.details[0].dispatch('toggle');
  assert.equal(body.children.length,0,'collapsing releases the fold window');
  assert.ok(nav.hidden,'when a finished turn fits after collapse there is no jump to offer');
  nav.children[0].onclick();nav.children[1].onclick();
  assert.equal(body.children.length,0,'jumping leaves a closed group closed');
});

test('a trailing plain-answer turn does not make the completed work turn look active',t=>{
  const f=fixture(t);addWorkTurn(f);
  f.set('u2','user.message',10,{turn_index:2,message:{role:'user',content:'再补充一个问题'}});
  f.set('a2','model.response',11,{run_id:'run-2',message:{role:'assistant',content:'第二轮直接回答'}});
  f.state.data={session:{id:'turn-session'},active_run_id:'run-2',controls:{},runs:[
    {id:'run-1',status:'completed'},{id:'run-2',status:'active'}]};
  const transcript=f.render();
  const {groups,details,body}=f.work(transcript);
  assert.equal(groups.length,1);
  assert.equal(details[0].open,false,'earlier completed work stays folded while a later turn runs');
  assert.equal(details[0].dataset.status,'completed');
  assert.equal(details[0].children[0].textContent,'已工作 7 秒');
  assert.equal(details[0].dataset.collapsible,'true');
  assert.equal(body[0].children.length,0);
  assert.match(transcript.children.at(-1).textContent,/第二轮直接回答/);
});

test('reopening a collapsed fold after a late tool-effect update uses the current render',t=>{
  const f=fixture(t);addWorkTurn(f);
  const result=f.state.messages.get('r1');
  result.truncated=true;delete result.tool_effect;
  const collapsed=f.render();
  const details=f.work(collapsed).details[0],body=f.work(collapsed).body[0];
  assert.equal(details.open,false);
  assert.equal(body.children.length,0,'completed fold is lazy while collapsed');
  // The effect arrives while the fold stays collapsed; the persistent toggle
  // listener must not retain the first render's options/effects closure.
  f.state.events.set('r1',{event_id:'r1',seq:'3',type:'tool.result',session_id:'turn-session',payload:{effect:'unknown'}});
  f.render();
  details.open=true;details.dispatch('toggle');
  assert.match(body.textContent,/结果未确认/,'expanded work reflects the late tool effect');
});

test('earlier completed work segments stay collapsed when a later run starts without a new user row', t => {
  const f = fixture(t);
  addWorkTurn(f, {final: 'done first run', runStatus: 'completed'});
  f.state.data = {
    session: {id: 'turn-session'},
    active_run_id: 'run-2',
    controls: {},
    runs: [
      {id: 'run-1', status: 'completed'},
      {id: 'run-2', status: 'active'},
    ],
  };
  const {details} = f.work(f.render());
  assert.equal(details.length, 1);
  assert.equal(details[0].open, false);
  assert.doesNotMatch(details[0].children[0].textContent, /正在工作/);
});

test('running turns above three steps default collapsed to the latest three and toggle cleanly', t => {
  const f = fixture(t);
  f.set('u1', 'user.message', 1, {turn_index: 1, message: {role: 'user', content: '执行多步任务'}});
  let seq = 2;
  const addPair = i => {
    f.set('m' + i, 'model.response', seq++, {run_id: 'run-1', request_duration_ms: 500, message: {
      role: 'assistant', reasoning_content: '思考 ' + i, content: '',
      tool_calls: [{id: 'call-' + i, function: {name: 'file_read', arguments: JSON.stringify({path: 'f' + i + '.txt'})}}],
    }});
    f.set('r' + i, 'tool.result', seq++, {duration_ms: 500, message: {role: 'tool', tool_call_id: 'call-' + i, content: '结果 ' + i}});
  };
  for (let i = 0; i < 3; i++) addPair(i); // 6 work steps total
  f.state.data = {session: {id: 'turn-session'}, active_run_id: 'run-1', controls: {}, runs: [{id: 'run-1', status: 'active'}]};

  const initial = f.work(f.render());
  assert.equal(initial.groups.length, 1);
  assert.equal(initial.details[0].open, false);
  assert.equal(initial.details[0].dataset.collapsible, 'true');
  assert.equal(initial.body[0].children.length, 0, 'earlier steps stay unmaterialized while collapsed');
  assert.equal(initial.tail[0].hidden, false);
  assert.equal(initial.tail[0].children.length, TURN_LIVE_TAIL);
  assert.equal(initial.details[0].children[0].textContent, '正在工作 · 已收起 3 步（共 6 步）');
  assert.doesNotMatch(initial.tail[0].textContent, /思考 0\b/);
  assert.match(initial.tail[0].textContent, /结果 1\b/);
  assert.match(initial.tail[0].textContent, /思考 2\b/);
  assert.match(initial.tail[0].textContent, /结果 2\b/);

  // New step arrives while collapsed: latest-three tail slides and reuses surviving DOM nodes.
  const keptNode = initial.tail[0].children[2]; // r2
  addPair(3); // 8 work steps total (m3, r3 added -> tail is r2, m3, r3)
  const slid = f.work(f.render());
  assert.equal(slid.tail[0].children.length, TURN_LIVE_TAIL);
  assert.equal(slid.tail[0].children[0], keptNode, 'surviving tail step reuses DOM node');
  assert.equal(slid.details[0].children[0].textContent, '正在工作 · 已收起 5 步（共 8 步）');
  assert.doesNotMatch(slid.tail[0].textContent, /思考 2\b/);
  assert.match(slid.tail[0].textContent, /结果 3\b/);

  // Manual expand moves into the full sliding body and hides the tail preview.
  const tailNodeBeforeExpand = slid.tail[0].children[2]; // r3
  slid.details[0].open = true;
  slid.details[0].dispatch('toggle');
  assert.equal(slid.tail[0].hidden, true);
  assert.equal(slid.tail[0].children.length, 0);
  assert.equal(slid.body[0].children.length, 8);
  assert.equal(slid.body[0].children.at(-1), tailNodeBeforeExpand, 'expanding reuses tail DOM nodes');
  assert.equal(slid.details[0].children[0].textContent, '正在工作 · 共 8 步');
  assert.match(slid.body[0].textContent, /思考 0\b/);

  // Manual collapse releases earlier DOM and restores the latest-three tail preview.
  slid.details[0].open = false;
  slid.details[0].dispatch('toggle');
  assert.equal(slid.body[0].children.length, 0);
  assert.equal(slid.tail[0].hidden, false);
  assert.equal(slid.tail[0].children.length, TURN_LIVE_TAIL);
  assert.equal(slid.tail[0].children.at(-1), tailNodeBeforeExpand);
  assert.equal(slid.details[0].children[0].textContent, '正在工作 · 已收起 5 步（共 8 步）');
});

test('running-to-completed auto-folds untouched turns to zero steps but respects manual expansion', t => {
  const buildLongRun = () => {
    const f = fixture(t);
    f.set('u1', 'user.message', 1, {turn_index: 1, message: {role: 'user', content: '多步检查'}});
    let seq = 2;
    for (let i = 0; i < 3; i++) {
      f.set('m' + i, 'model.response', seq++, {run_id: 'run-1', request_duration_ms: 300, message: {
        role: 'assistant', reasoning_content: '思考 ' + i, content: '',
        tool_calls: [{id: 'c-' + i, function: {name: 'file_read', arguments: '{}'}}],
      }});
      f.set('r' + i, 'tool.result', seq++, {duration_ms: 300, message: {role: 'tool', tool_call_id: 'c-' + i, content: '结果 ' + i}});
    }
    f.state.data = {session: {id: 'turn-session'}, active_run_id: 'run-1', controls: {}, runs: [{id: 'run-1', status: 'active'}]};
    return {f, nextSeq: seq};
  };

  // Case A: untouched during run -> folds cleanly to 0 materialized steps when completed.
  {
    const {f, nextSeq} = buildLongRun();
    const live = f.work(f.render());
    assert.equal(live.tail[0].children.length, TURN_LIVE_TAIL);
    f.set('a1', 'model.response', nextSeq, {run_id: 'run-1', request_duration_ms: 200, message: {role: 'assistant', content: '全部完成'}});
    f.state.data = {session: {id: 'turn-session'}, active_run_id: null, controls: {}, runs: [{id: 'run-1', status: 'completed'}]};
    const done = f.work(f.render());
    assert.equal(done.details[0].open, false);
    assert.equal(done.body[0].children.length, 0);
    assert.equal(done.tail[0].hidden, true);
    assert.equal(done.tail[0].children.length, 0);
    assert.match(done.details[0].children[0].textContent, /^已工作/);
  }

  // Case B: manually expanded during run -> stays expanded when completed.
  {
    const {f, nextSeq} = buildLongRun();
    const live = f.work(f.render());
    live.details[0].open = true;
    live.details[0].dispatch('toggle');
    assert.equal(live.body[0].children.length, 6);
    f.set('a1', 'model.response', nextSeq, {run_id: 'run-1', request_duration_ms: 200, message: {role: 'assistant', content: '全部完成'}});
    f.state.data = {session: {id: 'turn-session'}, active_run_id: null, controls: {}, runs: [{id: 'run-1', status: 'completed'}]};
    const done = f.work(f.render());
    assert.equal(done.details[0].open, true);
    assert.equal(done.body[0].children.length, 6);
    assert.equal(done.tail[0].hidden, true);
  }
});

test('long running, failed, stopped, and mid-turn tail windows stay bounded to three steps until expanded', t => {
  const f = fixture(t);
  let seq = 1;
  const pairs = 60; // 120 steps, intentionally without a user row (mid-turn tail window)
  for (let i = 0; i < pairs; i++) {
    f.set('m' + i, 'model.response', seq++, {run_id: 'run-1', request_duration_ms: 100, message: {
      role: 'assistant', reasoning_content: '步骤思考 ' + i, content: '',
      tool_calls: [{id: 'call-' + i, function: {name: 'file_read', arguments: '{}'}}],
    }});
    f.set('r' + i, 'tool.result', seq++, {duration_ms: 100, message: {role: 'tool', tool_call_id: 'call-' + i, content: '步骤结果 ' + i}});
  }
  f.state.data = {session: {id: 'turn-session'}, active_run_id: 'run-1', controls: {}, runs: [{id: 'run-1', status: 'active'}]};

  const running = f.work(f.render());
  assert.equal(running.groups.length, 1);
  assert.equal(running.details[0].open, false);
  assert.equal(running.body[0].children.length, 0);
  assert.equal(running.tail[0].children.length, TURN_LIVE_TAIL);
  assert.equal(running.details[0].children[0].textContent, '正在工作 · 已收起 117 步（共 120 步）');

  // Expanding a long running turn opens only the latest batch.
  running.details[0].open = true;
  running.details[0].dispatch('toggle');
  assert.ok(running.body[0].children.length <= TURN_FOLD_BATCH + 2);
  assert.ok(running.body[0].textContent.includes(`加载更早过程（还有 ${120-TURN_FOLD_BATCH} 步）`));
  assert.match(running.body[0].textContent, /步骤结果 59\b/);
  assert.doesNotMatch(running.body[0].textContent, /步骤思考 0\b/);

  // Collapsing back releases the batch and shows latest 3; failed/stopped status keeps latest 3 too.
  running.details[0].open = false;
  running.details[0].dispatch('toggle');
  assert.equal(running.body[0].children.length, 0);
  assert.equal(running.tail[0].children.length, TURN_LIVE_TAIL);

  f.state.data = {session: {id: 'turn-session'}, active_run_id: null, controls: {}, runs: [{id: 'run-1', status: 'failed'}]};
  const failed = f.work(f.render());
  assert.equal(failed.details[0].open, false);
  assert.equal(failed.details[0].dataset.collapsible, 'true');
  assert.equal(failed.details[0].children[0].textContent, '本轮失败 · 已收起 117 步（共 120 步）');
  assert.equal(failed.tail[0].children.length, TURN_LIVE_TAIL);

  f.state.data = {session: {id: 'turn-session'}, active_run_id: null, controls: {user_stopped: true}, runs: [{id: 'run-1', status: 'stopped'}]};
  const stopped = f.work(f.render());
  assert.equal(stopped.details[0].open, false);
  assert.equal(stopped.details[0].children[0].textContent, '已停止 · 已收起 117 步（共 120 步）');
  assert.equal(stopped.tail[0].children.length, TURN_LIVE_TAIL);
});

test('multi-tool batch tracks the active executing frontier instead of unstarted trailing calls', t => {
  const f = fixture(t);
  f.set('u1', 'user.message', 1, {turn_index: 1, message: {role: 'user', content: '批量读文件'}});
  f.set('m0', 'model.response', 2, {run_id: 'run-1', request_duration_ms: 200, message: {
    role: 'assistant', reasoning_content: '第一步规划', content: '',
    tool_calls: [{id: 'c0', function: {name: 'file_list', arguments: '{}'}}],
  }});
  f.set('r0', 'tool.result', 3, {duration_ms: 100, message: {role: 'tool', tool_call_id: 'c0', content: 'dir'}});
  f.set('m1', 'model.response', 4, {run_id: 'run-1', request_duration_ms: 200, message: {
    role: 'assistant', reasoning_content: '批量读取六个文件', content: '',
    tool_calls: [1, 2, 3, 4, 5, 6].map(n => ({id: 'b' + n, function: {name: 'file_read', arguments: JSON.stringify({path: `file-${n}.txt`})}})),
  }});
  f.state.data = {session: {id: 'turn-session'}, active_run_id: 'run-1', controls: {}, runs: [{id: 'run-1', status: 'active'}]};

  // Before any result in the 6-tool batch arrives, show [r0, m1, b1(pending)], not unstarted b4..b6.
  let view = f.work(f.render());
  assert.equal(view.tail[0].children.length, TURN_LIVE_TAIL);
  assert.equal(view.tail[0].dataset.hasEarlier, 'true');
  assert.equal(view.tail[0].dataset.hasQueued, 'true');
  assert.match(view.tail[0].textContent, /批量读取六个文件/);
  assert.match(view.tail[0].textContent, /file-1\.txt/);
  assert.doesNotMatch(view.tail[0].textContent, /file-6\.txt/);
  assert.equal(view.details[0].children[0].textContent, '正在工作 · 已收起 1 步 · 待执行 5 步（共 9 步）');

  // After b1 finishes, frontier slides to [m1, b1(done), b2(pending)].
  f.set('rb1', 'tool.result', 5, {duration_ms: 120, message: {role: 'tool', tool_call_id: 'b1', content: 'body-1'}});
  view = f.work(f.render());
  assert.match(view.tail[0].textContent, /file-1\.txt/);
  assert.match(view.tail[0].textContent, /file-2\.txt/);
  assert.doesNotMatch(view.tail[0].textContent, /file-6\.txt/);
  assert.equal(view.details[0].children[0].textContent, '正在工作 · 已收起 2 步 · 待执行 4 步（共 9 步）');

  // After b2..b5 finish, frontier reaches [b4(done), b5(done), b6(pending)] with 0 queued after.
  for (let n = 2; n <= 5; n++) {
    f.set('rb' + n, 'tool.result', 4 + n, {duration_ms: 100, message: {role: 'tool', tool_call_id: 'b' + n, content: 'body-' + n}});
  }
  view = f.work(f.render());
  assert.equal(view.tail[0].dataset.hasEarlier, 'true');
  assert.equal(view.tail[0].dataset.hasQueued, 'false');
  assert.match(view.tail[0].textContent, /file-4\.txt/);
  assert.match(view.tail[0].textContent, /file-5\.txt/);
  assert.match(view.tail[0].textContent, /file-6\.txt/);
  assert.equal(view.details[0].children[0].textContent, '正在工作 · 已收起 6 步（共 9 步）');

  // Pure helper edge case: all-pending first batch keeps start=0 (no top mist) and shows first 3 calls.
  const allPending = [1, 2, 3, 4, 5].map(n => ({row: {call: {id: 'p' + n}}}));
  assert.deepEqual(selectLiveTailRange(allPending, 3), {start: 0, end: 3});
});

test('collapsed live tail CSS applies bottom-to-top mist fade when earlier steps are folded', () => {
  const styles = readFileSync(new URL('../../static/styles.css', import.meta.url), 'utf8');
  assert.match(styles, /\.turn-work-tail\[data-has-earlier="true"\]\{[^}]*-webkit-mask-image:linear-gradient\(to bottom,/);
  assert.match(styles, /\.turn-work-tail\[data-has-earlier="true"\]\{[^}]*mask-image:linear-gradient\(to bottom,/);
  assert.match(styles, /\.turn-work-tail\[data-has-earlier="true"\]>:nth-last-child\(3\)\{opacity:\.62\}/);
  assert.match(styles, /\.turn-work-tail\[data-has-earlier="true"\]>:nth-last-child\(2\)\{opacity:\.82\}/);
  assert.match(styles, /\.turn-work-tail\[data-has-earlier="true"\]>:nth-last-child\(1\)\{opacity:1\}/);
  // Mouse clicks inside the preview or ruler must not lock fade off via :focus-within; only :has(:focus-visible) clears fade for keyboard focus.
  assert.match(styles, /\.turn-work-tail\[data-has-earlier="true"\]:hover,\.turn-work-tail\[data-has-earlier="true"\]:has\(:focus-visible\)/);
  assert.doesNotMatch(styles, /\.turn-work-tail\[data-has-earlier="true"\]:focus-within/);
  assert.doesNotMatch(styles, /\.turn-ruler\[data-fade-top="true"\]:focus-within/);
});

test('fork actions follow delayed workspace readiness without needing a new message',t=>{
  const f=fixture(t,{forkSession:()=>{}});
  f.state.capabilities.add('workspace.get');
  f.state.capabilities.add('session.fork');
  f.set('question','user.message',1,{turn_index:1,message:{role:'user',content:'问题'}});
  f.set('answer','model.response',2,{message:{role:'assistant',content:'回复'}});
  const available=()=>descendants(f.render()).some(n=>n.className==='msg-fork-btn');
  assert.equal(available(),false);
  f.state.workspaceLifecycle={execution_available:true};
  assert.equal(available(),true);
  f.state.workspaceLifecycle.execution_available=false;
  assert.equal(available(),false);
});

test('turn ruler keeps ten real positions with only the newest turn loaded and reads older content on demand',async t=>{
  const reads=[];
  const f=fixture(t,{readTurn:async(marker,{preview})=>{
    reads.push([marker.turn_index,preview===true]);
    const item={...marker,type:'user.message',message:{role:'user',content:'按需显示第'+marker.turn_index+'轮'}};
    if(!preview)f.state.timeline.archive={messages:new Map([[item.event_id,item]]),before:item.seq,after:item.seq};
    return item;
  }});
  f.state.capabilities.add('session.transcript.window');
  f.state.timeline.liveBefore='40';
  f.state.timeline.recentTurns=Array.from({length:10},(_,i)=>({event_id:'u'+(31+i),seq:String(31+i),turn_index:31+i}));
  f.set('u40','user.message',40,{turn_index:40,message:{role:'user',content:'最新用户输入'}});
  const transcript=f.render(),ruler=f.node('turn-ruler');
  assert.deepEqual(ruler.children.map(b=>b.dataset.turnNumber),Array.from({length:10},(_,i)=>String(31+i)));
  assert.equal(ruler.dataset.fadeTop,'true');
  assert.equal(ruler.children.at(-1).getAttribute('aria-current'),'location');
  assert.deepEqual(reads,[]);
  const first=ruler.children[0];
  first.onpointerenter({pointerType:'mouse'});
  first.onpointerleave();
  ruler.children[1].onfocus();
  await new Promise(resolve=>setTimeout(resolve,200));
  assert.deepEqual(reads,[[32,true]]);
  assert.match(ruler.children[1].textContent,/按需显示第32轮/);
  assert.doesNotMatch(transcript.textContent,/按需显示/);
  await first.onclick();
  assert.match(transcript.textContent,/按需显示第31轮/);
  assert.equal(ruler.children[0].getAttribute('aria-current'),'location');
  ruler.children[0].onclick();
  assert.deepEqual(reads,[[32,true],[31,false]]);
});

test('turn ruler rolls through unloaded turns, stays centered and stops at either end',async t=>{
  const markers=Array.from({length:40},(_,i)=>({event_id:'u'+(i+1),seq:String(i+1),turn_index:i+1}));
  const reads=[];
  const f=fixture(t,{readTurn:async marker=>{
    const number=marker.turn_index;
    reads.push(number);
    const item={...marker,type:'user.message',message:{role:'user',content:'轮次'+number}};
    f.state.timeline.archive={messages:new Map([[item.event_id,item]]),before:item.seq,after:item.seq};
    for(const m of markers.slice(Math.max(0,number-10),number+9))f.state.timeline.turnNeighbors.set(m.turn_index,m);
    return item;
  }});
  f.state.capabilities.add(TRANSCRIPT_WINDOW);
  f.state.timeline.liveBefore='40';
  f.state.timeline.recentTurns=markers.slice(-10);
  f.set('u40','user.message',40,{turn_index:40,message:{role:'user',content:'最新'}});
  f.render();
  const ruler=f.node('turn-ruler');
  const check=(start,selected)=>{
    assert.deepEqual(ruler.children.map(btn=>Number(btn.dataset.turnNumber)),Array.from({length:10},(_,i)=>start+i));
    assert.equal(ruler.children[selected-start].getAttribute('aria-current'),'location');
  };
  check(31,40);
  await ruler.children[0].onclick();
  check(26,31);
  assert.equal(ruler.dataset.fadeBottom,'true');
  assert.equal(ruler.dataset.fadeTop,'true');
  await ruler.children[0].onclick();
  check(21,26);
  assert.deepEqual(reads,[31,26]);
  for(let n=21;n>=1;n-=5)await ruler.children[0].onclick();
  check(1,1);
  assert.equal(ruler.dataset.fadeTop,'false');
  await ruler.children[9].onclick();
  check(5,10);
  for(let n=14;n<=38;n+=4)await ruler.children[9].onclick();
  check(31,38);
  await ruler.children[9].onclick();
  check(31,40);
  assert.equal(ruler.dataset.fadeBottom,'false');
  assert.equal(reads.at(-1),38);
});

test('turn ruler shows at most the latest ten turns with tooltips, top fade, and click-to-jump', t => {
  const f = fixture(t);
  const scroller = f.node('conversation-scroll');
  const ruler = f.node('turn-ruler');
  scroller.getBoundingClientRect = () => ({top: 100, bottom: 500, height: 400});

  // Single turn keeps the ruler hidden.
  f.set('u1', 'user.message', 1, {turn_index: 1, message: {role: 'user', content: '第一轮问题'}});
  f.set('a1', 'model.response', 2, {run_id: 'r1', message: {role: 'assistant', content: '回答 1'}});
  f.render();
  assert.equal(ruler.hidden, true);
  assert.equal(ruler.children.length, 0);

  // 14 turns -> ruler caps to the latest 10 (turns 5..14) with top fade enabled.
  let seq = 3;
  for (let turn = 2; turn <= 14; turn++) {
    f.set('u' + turn, 'user.message', seq++, {turn_index: turn, message: {role: 'user', content: `第${turn}轮需求说明`}});
    f.set('a' + turn, 'model.response', seq++, {run_id: 'r' + turn, message: {role: 'assistant', content: '回答 ' + turn}});
  }
  const transcript = f.render();
  assert.equal(ruler.hidden, false);
  assert.equal(ruler.children.length, TURN_RULER_LIMIT);
  assert.equal(ruler.dataset.fadeTop, 'true');
  assert.equal(ruler.dataset.hasEarlier, 'true');
  assert.deepEqual(
    ruler.children.map(btn => btn.dataset.turnNumber),
    ['5', '6', '7', '8', '9', '10', '11', '12', '13', '14'],
  );
  // Hover tooltip carries turn number and prompt preview without duplicating native title; latest turn starts active.
  assert.equal(ruler.children[0].getAttribute('title'), null);
  assert.match(ruler.children[0].getAttribute('aria-label'), /第 5 轮 · 第5轮需求说明$/);
  assert.match(ruler.children[0].textContent, /第 5 轮/);
  assert.match(ruler.children.at(-1).className, /\bis-active\b/);
  assert.equal(ruler.children.at(-1).getAttribute('aria-current'), 'location');

  // Clicking turn 7 scrolls directly to turn 7's divider and updates active indicator.
  const turn7Divider = transcript.children.find(child => child.className === 'turn-divider' && /第 7 轮/.test(child.textContent));
  assert.ok(turn7Divider);
  scroller.scrollTop = 900;
  turn7Divider.getBoundingClientRect = () => ({top: 260, bottom: 280});
  const turn7Btn = ruler.children.find(btn => btn.dataset.turnNumber === '7');
  turn7Btn.onclick();
  // 900 + (260 - 100) - 12 = 1048
  assert.equal(scroller.scrollTop, 1048);
  assert.equal(ruler.children[5],turn7Btn);
  assert.equal(ruler.children[0].dataset.turnNumber,'2');
  assert.match(turn7Btn.className, /\bis-active\b/);
  assert.equal(turn7Btn.getAttribute('aria-current'), 'location');
  assert.doesNotMatch(ruler.children.at(-1).className, /\bis-active\b/);

  // Clearing session hides and empties the ruler.
  selectSession(f.state, null);
  f.render();
  assert.equal(ruler.hidden, true);
  assert.equal(ruler.children.length, 0);

  // CSS rules define top-3 progressive tick fade, WebKitGTK stacking isolation, and fixed-inspector clearance.
  const styles = readFileSync(new URL('../../static/styles.css', import.meta.url), 'utf8');
  assert.match(styles, /\.conversation-stage\{[^}]*isolation:isolate/);
  assert.match(styles, /\.turn-ruler\{[^}]*transform:translate3d\(0,-50%,0\);z-index:4/);
  assert.match(styles, /@media \(min-width:961px\) and \(max-width:1150px\)\{\s*\.workspace:has\(>#inspector:not\(\[hidden\]\)\) \.turn-ruler\{right:376px\}\s*\}/);
  assert.match(styles, /\.turn-ruler\[data-fade-top="true"\] \.turn-ruler-item:nth-child\(1\):not\(\.is-active\) \.turn-ruler-tick\{opacity:\.26\}/);
  assert.match(styles, /\.turn-ruler\[data-fade-top="true"\] \.turn-ruler-item:nth-child\(2\):not\(\.is-active\) \.turn-ruler-tick\{opacity:\.48\}/);
  assert.match(styles, /\.turn-ruler\[data-fade-top="true"\] \.turn-ruler-item:nth-child\(3\):not\(\.is-active\) \.turn-ruler-tick\{opacity:\.72\}/);
});

test('turn ruler preserves bottom-clamped jumps, clears off-screen active state, avoids fake numbers, and live fold never teleports to top', t => {
  const f = fixture(t);
  const scroller = f.node('conversation-scroll');
  const ruler = f.node('turn-ruler');
  scroller.getBoundingClientRect = () => ({top: 100, bottom: 500, height: 400});
  scroller.clientHeight = 400;
  scroller.scrollHeight = 1400;

  // Tail window with older history and only 3 unnumbered user turns:
  // must NOT fabricate "第 1 轮" and must NOT fade the latest turn.
  f.state.capabilities.add('session.transcript.window');
  f.state.timeline.liveBefore = '99';
  let seq = 100;
  for (let i = 1; i <= 3; i++) {
    f.set('old-u' + i, 'user.message', seq++, {message: {role: 'user', content: `尾巴轮 ${i}`}});
    f.set('old-a' + i, 'model.response', seq++, {run_id: 'or' + i, message: {role: 'assistant', content: `回复 ${i}`}});
  }
  const tailTranscript = f.render();
  assert.equal(ruler.hidden, false);
  assert.equal(ruler.dataset.fadeTop, 'false');
  assert.equal(ruler.children[0].dataset.turnNumber, '');
  assert.match(ruler.children[0].textContent, /对话轮次/);
  assert.doesNotMatch(ruler.children[0].textContent, /第 1 轮/);

  // Bottom-clamped jump to the 2nd turn (below cutoff at bottom) stays pinned across scroll sync,
  // and scrolling well above all ruler turns clears active highlight instead of selecting an off-screen turn.
  const divs = tailTranscript.children.filter(c => c.className === 'turn-divider');
  assert.equal(divs.length, 3);
  scroller.scrollTop = 1000;
  divs[0].getBoundingClientRect = () => ({top: 110, bottom: 130});
  divs[1].getBoundingClientRect = () => ({top: 320, bottom: 340});
  divs[2].getBoundingClientRect = () => ({top: 420, bottom: 440});
  // Clicking turn 2 sets scrollTop (clamped in test to 1000 via getter/setter simulation) and keeps turn 2 active on scroll event.
  let pinnedTop = 1000;
  Object.defineProperty(scroller, 'scrollTop', {
    configurable: true,
    get: () => pinnedTop,
    set: v => { pinnedTop = Math.min(1000, Math.max(0, v)); },
  });
  ruler.children[1].onclick();
  assert.match(ruler.children[1].className, /\bis-active\b/);
  scroller.dispatch('scroll', {target: scroller});
  assert.match(ruler.children[1].className, /\bis-active\b/, 'scroll sync must not snap bottom-clamped ruler jump back');

  // Scroll up above all ruler turns -> all ruler rects are below pane.bottom (500) -> no active tick.
  pinnedTop = 0;
  divs[0].getBoundingClientRect = () => ({top: 620, bottom: 640});
  divs[1].getBoundingClientRect = () => ({top: 820, bottom: 840});
  divs[2].getBoundingClientRect = () => ({top: 980, bottom: 1000});
  scroller.dispatch('scroll', {target: scroller});
  assert.ok(ruler.children.every(btn => !btn.className.includes('is-active')));

  // Live fold auto-collapse from 3 tail steps to 0 on completion uses .turn-work group anchor,
  // never teleporting scrollTop to 0; and stopped unfinished batch shows "未执行".
  const f2 = fixture(t);
  const sc2 = f2.node('conversation-scroll');
  sc2.getBoundingClientRect = () => ({top: 100, bottom: 500, height: 400});
  sc2.clientHeight = 400;
  sc2.scrollHeight = 1600;
  sc2.scrollTop = 650;
  f2.state.data = {
    session: {id: 's1'},
    active_run_id: 'r-live',
    controls: {},
    runs: [{id: 'r-live', status: 'running'}],
  };
  f2.set('u1', 'user.message', 1, {turn_index: 1, message: {role: 'user', content: 'run'}});
  f2.set('m1', 'model.response', 2, {
    run_id: 'r-live',
    message: {
      role: 'assistant',
      tool_calls: Array.from({length: 6}, (_, i) => ({id: 'c' + i, function: {name: 'file.read', arguments: '{}'}})),
    },
  });
  f2.set('t0', 'tool.result', 3, {run_id: 'r-live', duration_ms: 80, message: {role: 'tool', tool_call_id: 'c0', content: 'a'}});
  const liveTranscript = f2.render();
  const groupNode = liveTranscript.children.find(c => c.className === 'turn-work');
  assert.ok(groupNode);
  // Stop run with unfinished batch -> label says "未执行" rather than "待执行".
  f2.state.data = {
    session: {id: 's1'},
    active_run_id: null,
    controls: {user_stopped: true},
    runs: [{id: 'r-live', status: 'stopped'}],
  };
  f2.render();
  assert.match(groupNode.textContent, /未执行 \d+ 步/);
  assert.doesNotMatch(groupNode.textContent, /待执行/);

  // Simulate user holding scroll while only the group's tail is visible, then turn completes and auto-folds tail to 0.
  sc2.scrollTop = 650;
  sc2.dispatch('wheel', {deltaY: -40, target: sc2});
  const tailNode = groupNode.children.find(c => c.className === 'turn-work-tail');
  assert.ok(tailNode && tailNode.children.length > 0);
  tailNode.children[0].getBoundingClientRect = () => ({top: 220, bottom: 380});
  groupNode.getBoundingClientRect = () => ({top: 180, bottom: 420});
  f2.state.data = {
    session: {id: 's1'},
    active_run_id: null,
    controls: {},
    runs: [{id: 'r-live', status: 'completed'}],
  };
  f2.set('final', 'model.response', 4, {run_id: 'r-live', message: {role: 'assistant', content: 'done'}});
  f2.render();
  assert.equal(sc2.scrollTop, 650, 'auto-folding live tail on completion must not teleport scrollTop to 0');
});

test('reasoning-only live preview docks inside active turn-work tail to keep 3 constant rows and returns home on reply or completion', t => {
  // Simulate real-browser HTMLCollection for .children (iterable + indexed + length, NO Array .at/.includes/.filter)
  // AND simulate browser reset of scrollTop/scrollLeft & blur on reparenting.
  const asCollection = arr => new Proxy(arr, {
    get(target, prop) {
      if (prop === 'at' || prop === 'includes' || prop === 'filter' || prop === 'map') return undefined;
      if (prop === Symbol.iterator) return target[Symbol.iterator].bind(target);
      return target[prop];
    },
  });
  let docActive = null;
  class DomNode extends Node {
    append(...kids) { for (const k of kids) this.insertBefore(typeof k === 'string' ? new DomNode('#text', k) : k, null); }
    insertBefore(child, before) {
      child.remove();
      const idx = before == null ? this.childNodes.length : this.childNodes.indexOf(before);
      this.childNodes.splice(idx < 0 ? this.childNodes.length : idx, 0, child);
      child.parentElement = this;
    }
    remove() {
      const siblings = this.parentElement?.childNodes;
      if (siblings) {
        const idx = siblings.indexOf(this);
        if (idx >= 0) siblings.splice(idx, 1);
      }
      if (docActive && this.contains(docActive)) docActive = null;
      // Simulate real-browser scroll position reset when detaching a subtree.
      for (const d of descendants(this)) { d.scrollTop = 0; d.scrollLeft = 0; }
      this.parentElement = null;
    }
    focus() { this.focused = true; docActive = this; }
    get children() { return asCollection(this.childNodes); }
    get parentNode() { return this.parentElement ?? null; }
    get firstElementChild() { return this.childNodes[0] ?? null; }
    get lastElementChild() { return this.childNodes[this.childNodes.length - 1] ?? null; }
    get nextElementSibling() {
      const s = this.parentElement?.childNodes;
      return s ? (s[s.indexOf(this) + 1] ?? null) : null;
    }
  }
  const nodes = new Map();
  const node = id => {
    if (!nodes.has(id)) {
      const tag = id === 'live-reasoning' ? 'details' : id === 'preview-reasoning' || id === 'preview-text' ? 'pre' : 'div';
      nodes.set(id, Object.assign(new DomNode(tag), {id, scrollTop: 0, scrollLeft: 0, scrollHeight: 0, clientHeight: 0, scrollWidth: 0, clientWidth: 0}));
    }
    return nodes.get(id);
  };
  const scroller = node('conversation-scroll'), transcript = node('transcript-list');
  const previewBox = node('preview-box'), interrupted = node('interrupted-preview');
  const liveReasoning = node('live-reasoning'), previewSummary = node('preview-reasoning-summary');
  const previewReasoning = node('preview-reasoning'), previewText = node('preview-text'), previewMeta = node('preview-meta');
  Object.assign(previewSummary, {scrollWidth: 320, clientWidth: 120});
  Object.assign(previewReasoning, {scrollHeight: 400, clientHeight: 100});
  liveReasoning.append(previewSummary, previewReasoning);
  previewBox.append(previewMeta, liveReasoning, previewText);
  previewBox.hidden = true;
  scroller.append(transcript, previewBox, interrupted);
  const previous = Object.getOwnPropertyDescriptor(globalThis, 'document');
  const fakeDoc = {
    ...doc,
    createElement: tag => new DomNode(tag),
    getElementById: node,
    querySelectorAll: () => [],
    get activeElement() { return docActive; },
    set activeElement(el) { docActive = el; },
  };
  Object.defineProperty(globalThis, 'document', {configurable: true, value: fakeDoc});
  t.after(() => { if (previous) Object.defineProperty(globalThis, 'document', previous); else delete globalThis.document; });

  const state = createState();
  state.authenticated = true;
  selectSession(state, {id: 'dock-session'});
  const set = (id, type, seq, extra = {}) => state.messages.set(id, {
    event_id: id, seq: String(seq), type,
    created_at: `2026-11-24T10:00:${String(seq).padStart(2, '0')}.000000Z`, ...extra,
  });
  set('u1', 'user.message', 1, {turn_index: 1, message: {role: 'user', content: '对照测试'}});
  let seq = 2;
  for (let i = 0; i < 3; i++) {
    set('m' + i, 'model.response', seq++, {run_id: 'run-1', request_duration_ms: 300, message: {
      role: 'assistant', reasoning_content: '思考 ' + i, content: '',
      tool_calls: [{id: 'c-' + i, function: {name: 'file_read', arguments: JSON.stringify({path: `f${i}.cpp`})}}],
    }});
    set('r' + i, 'tool.result', seq++, {duration_ms: 200, message: {role: 'tool', tool_call_id: 'c-' + i, content: 'ok ' + i}});
  }
  state.data = {session: {id: 'dock-session'}, active_run_id: 'run-1', controls: {}, runs: [{id: 'run-1', status: 'active'}]};

  const view = createWorkspaceView(state, () => {});
  view.render();
  const group = descendants(transcript).find(n => n.className === 'turn-work');
  const details = descendants(group).find(n => n.className === 'turn-work-details');
  const body = descendants(group).find(n => n.className === 'turn-work-body');
  const tail = descendants(group).find(n => n.className === 'turn-work-tail');
  assert.equal(tail.children.length, TURN_LIVE_TAIL);
  assert.equal(previewBox.parentNode, scroller);

  // 1. Reasoning-only preview docks into slot 3 of .turn-work-tail (HTMLCollection children!) and restores summary scrollLeft.
  state.preview = {session_id: 'dock-session', run_id: 'run-1', step_id: 's4', attempt_id: 'a1', preview: {message: {reasoning_content: '正在验证构建结果'}}};
  view.renderPreviewFrame();
  assert.equal(previewBox.parentNode, tail, 'reasoning-only preview docks inside active .turn-work-tail');
  assert.equal(tail.children.length, TURN_LIVE_TAIL, 'tail stays locked at 3 rows instead of jumping to 4');
  assert.equal(tail.lastElementChild, previewBox);
  assert.equal(previewSummary.scrollLeft, 320, 'reparenting restores trailing summary scrollLeft');
  assert.equal(tail.dataset.hasEarlier, 'true');
  assert.equal(details.children[0].textContent, '正在工作 · 已收起 3 步（共 6 步）', 'summary step count does not jitter');

  // 2. Subsequent streaming thinking frames update text in-place without reparenting.
  const tailSnapshot = [...tail.children];
  state.preview = {session_id: 'dock-session', run_id: 'run-1', step_id: 's4', attempt_id: 'a1', preview: {message: {reasoning_content: '正在验证构建结果\n准备运行对照测试'}}};
  view.renderPreviewFrame();
  assert.deepEqual([...tail.children], tailSnapshot);
  assert.equal(previewSummary.textContent, '准备运行对照测试');

  // 3. Expanding/collapsing the running turn preserves opened thinking scrollTop and focus across reparenting.
  liveReasoning.open = true; liveReasoning.dispatch('toggle');
  previewReasoning.scrollTop = 180;
  previewReasoning.focus();
  details.open = true; details.dispatch('toggle');
  assert.equal(previewBox.parentNode, body, 'expanded running turn keeps live thinking inside .turn-work-body');
  assert.equal(body.lastElementChild, previewBox);
  assert.equal(previewReasoning.scrollTop, 180, 'reparenting preserves expanded thinking scrollTop');
  assert.equal(fakeDoc.activeElement, previewReasoning, 'reparenting preserves focus inside live thinking');
  details.open = false; details.dispatch('toggle');
  assert.equal(previewBox.parentNode, tail);
  assert.equal(tail.children.length, TURN_LIVE_TAIL);
  assert.equal(tail.lastElementChild, previewBox);
  assert.equal(previewReasoning.scrollTop, 180);
  assert.equal(fakeDoc.activeElement, previewReasoning);
  liveReasoning.open = false; liveReasoning.dispatch('toggle');

  // 4. Transitioning to reply text undocks #preview-box back to #conversation-scroll and restores all 3 settled tail steps.
  state.preview = {session_id: 'dock-session', run_id: 'run-1', step_id: 's4', attempt_id: 'a1', preview: {message: {reasoning_content: '准备回答', content: '测试已完成'}}};
  view.renderPreviewFrame();
  assert.equal(previewBox.parentNode, scroller, 'reply streaming returns #preview-box to main conversation flow');
  assert.equal([...scroller.children][ [...scroller.children].indexOf(previewBox) + 1 ], interrupted);
  assert.equal(tail.children.length, TURN_LIVE_TAIL);
  assert.ok(![...tail.children].includes(previewBox));

  // 5. Re-dock on a reasoning-only step, then commit durable step + complete turn: #preview-box stays connected at home.
  state.preview = {session_id: 'dock-session', run_id: 'run-1', step_id: 's5', attempt_id: 'a1', preview: {message: {reasoning_content: '最终核对'}}};
  view.renderPreviewFrame();
  assert.equal(previewBox.parentNode, tail);
  state.preview = null;
  set('a1', 'model.response', seq++, {run_id: 'run-1', request_duration_ms: 200, message: {role: 'assistant', reasoning_content: '最终核对', content: '全部通过'}});
  state.data = {session: {id: 'dock-session'}, active_run_id: null, controls: {}, runs: [{id: 'run-1', status: 'completed'}]};
  view.render();
  assert.equal(previewBox.hidden, true);
  assert.equal(previewBox.parentNode, scroller, 'completed turn leaves #preview-box cleanly docked back at home');
});
