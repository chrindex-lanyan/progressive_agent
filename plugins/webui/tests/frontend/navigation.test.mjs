import test from 'node:test';
import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
import {runInNewContext} from 'node:vm';
import {context,current,createState,sessionHash,sessionIdFromHash,sessionFromHash} from '../../static/state.mjs';
import {createSessionNavigation} from '../../static/views/navigation.mjs';
import {activityStatus,explainRunFailure} from '../../static/views/workspace.mjs';
import {Node} from './fake-dom.mjs';

const IDS = ['create-session-toggle', 'session-search-toggle', 'create-session-form',
  'session-search-panel', 'session-title', 'session-search', 'session-lifecycle-filter'];
function fixture(t) {
  const nodes = new Map();
  const original = Object.getOwnPropertyDescriptor(globalThis, 'document');
  const getElementById = (id) => {
    if (!nodes.has(id)) {
      const node = new Node('div');
      node.value = id === 'session-lifecycle-filter' ? 'active' : '';
      node.hidden = false;
      node.classList = {toggle(name, force) {
        const parts = new Set(node.className.split(/\s+/).filter(Boolean));
        if (force) parts.add(name); else parts.delete(name);
        node.className = [...parts].join(' ');
      }};
      nodes.set(id, node);
    }
    return nodes.get(id);
  };
  // Node can replace the document; browsers cannot, so shadow only the method
  // the view calls (same approach as fake-document.mjs).
  let restore;
  if (original && original.configurable === false && globalThis.document) {
    const saved = globalThis.document.getElementById;
    globalThis.document.getElementById = getElementById;
    restore = () => { globalThis.document.getElementById = saved; };
  } else {
    Object.defineProperty(globalThis, 'document', {configurable: true, value: {getElementById}});
    restore = () => {
      if (original) Object.defineProperty(globalThis, 'document', original);
      else delete globalThis.document;
    };
  }
  t.after(restore);
  const navigation = createSessionNavigation();
  navigation.bind();
  return {navigation, node: id => document.getElementById(id)};
}

test('compact navigation opens mutually exclusive panels without clearing drafts', t => {
  const f = fixture(t);
  assert.equal(f.node('create-session-form').hidden, true);
  assert.equal(f.node('session-search-panel').hidden, true);
  assert.equal(f.node('create-session-toggle').getAttribute('aria-expanded'), 'false');
  f.node('session-title').value = '保留的草稿';
  f.node('create-session-toggle').onclick();
  assert.equal(f.node('create-session-form').hidden, false);
  assert.equal(f.node('session-search-panel').hidden, true);
  assert.equal(f.node('create-session-toggle').getAttribute('aria-expanded'), 'true');
  assert.equal(f.node('session-title').focused, true);
  f.node('session-search-toggle').onclick();
  assert.equal(f.node('create-session-form').hidden, true);
  assert.equal(f.node('session-search-panel').hidden, false);
  assert.equal(f.node('session-title').value, '保留的草稿');
  assert.equal(f.node('session-search').focused, true);
  assert.equal(f.navigation.escape(), true);
  assert.equal(f.node('session-search-panel').hidden, true);
  assert.equal(f.node('session-search-toggle').focused, true);
  assert.equal(f.navigation.escape(), false);
});

test('collapsed search icon retains an active-filter indicator', t => {
  const f = fixture(t);
  f.node('session-search').value = 'needle';
  f.navigation.sync();
  assert.match(f.node('session-search-toggle').className, /has-filter/);
  assert.match(f.node('session-search-toggle').title, /有筛选/);
  f.node('session-search').value = '   ';
  f.navigation.sync();
  assert.match(f.node('session-search-toggle').className, /has-filter/);
  f.node('session-search').value = 'needle';
  f.node('session-search-toggle').onclick();
  f.navigation.close();
  assert.match(f.node('session-search-toggle').className, /has-filter/);
  f.node('session-search').value = '';
  f.node('session-lifecycle-filter').value = 'archived';
  f.navigation.sync();
  assert.match(f.node('session-search-toggle').className, /has-filter/);
  f.node('session-lifecycle-filter').value = 'active';
  f.navigation.sync();
  assert.doesNotMatch(f.node('session-search-toggle').className, /has-filter/);
});

test('rapid same-target links ignore old failures and replies across reconnect', async () => {
  // Evaluate the actual browser handler with a controlled location and transport.
  const app=readFileSync(new URL('../../static/app.mjs',import.meta.url),'utf8');
  const handler=app.slice(app.indexOf('let linkedRequest='),app.indexOf('async function restoreRememberedSession'));
  const A='00000000-0000-4000-8000-000000000001',B=A.slice(0,-1)+'2',C=A.slice(0,-1)+'3';
  const state=createState(), location={hash:sessionHash(A)}, requests=[], errors=[];
  state.authenticated=true;state.session={id:A};state.capabilities.add('session.get');
  const rpc={call(method,params){
    assert.equal(method,'session.get');
    return new Promise((resolve,reject)=>requests.push({id:params.session_id,resolve,reject}));
  }};
  let loading=0;
  const open=runInNewContext(handler+'\nopenLinkedSession',{
    workspace:{beginSessionOpen(){loading++;return ()=>{loading--;};}},
    state,location,rpc,context,current,linkedSessionId:()=>sessionIdFromHash(location.hash),sessionHash,sessionFromHash,
    choose(session){state.session=session;state.epoch++;location.hash=sessionHash(session.id);return true;},
    rememberSession(session){location.hash=sessionHash(session.id);},onError(error){errors.push(error);},
  });
  const navigate=id=>{location.hash=sessionHash(id);return open();};
  const first=navigate(B), second=navigate(C), latest=navigate(B);
  requests[0].reject(Error('old B'));await first;
  assert.equal(location.hash,sessionHash(B));assert.equal(errors.length,0);
  requests[1].resolve({id:C});await second;assert.equal(state.session.id,A);
  assert.equal(loading,1);
  requests[2].resolve({id:B});await latest;assert.equal(state.session.id,B);
  const oldConnection=navigate(C);state.connectionEpoch++;
  requests[3].resolve({id:C});await oldConnection;assert.equal(state.session.id,B);
  assert.equal(loading,0);
  const abandoned=navigate(C);
  assert.equal(loading,1);
  await navigate(B);
  assert.equal(loading,0,'going back to the visible session dismisses the abandoned load immediately');
  requests[4].resolve({id:C});await abandoned;
  assert.equal(loading,0);assert.equal(state.session.id,B);
});

test('closing an unchanged search or create panel restores the long sidebar position', t=>{
  const f=fixture(t), sidebar=f.node('session-sidebar');
  for(const id of ['session-search-toggle','create-session-toggle']) {
    sidebar.scrollTop=1500;f.node(id).onclick();assert.equal(sidebar.scrollTop,0);
    assert.equal(f.navigation.escape(),true);assert.equal(sidebar.scrollTop,1500);
  }
});

test('activity summary maps stable icon states without changing text or priority', () => {
  const runs = [{status: 'failed'}];
  const waiting = {active_run_id: 'run', pending_approval_id: 'approval'};
  for (const [data, life, state, label, warning] of [
    [null, undefined, 'unavailable', '—', false],
    [{}, 'unexpected', 'unavailable', '状态未知', false],
    [{controls: {}, runs: []}, undefined, 'idle', '空闲', false],
    [{runs, active_run_id: 'next'}, undefined, 'running', '运行中', false],
    [waiting, undefined, 'waiting-approval', '等待审批', true],
    [{...waiting, session: {pending_question_id: 'question'}}, undefined, 'waiting-answer', '等待回答', true],
    [{controls: {needs_review: true, user_stopped: true}}, undefined, 'needs-review', '工具结果未确认', true],
    [{controls: {budget_exhausted: true, user_stopped: true}}, undefined, 'paused', '运行已暂停', true],
    [{controls: {user_stopped: true}}, undefined, 'stopped', '已停止', true],
    [{}, 'archived', 'archived', '已归档', false],
    [{}, 'deleted', 'deleted', '已删除', true],
    [{runs}, undefined, 'failed', '最近运行失败', true],
    [{inputs: [{consumed_by: null}]}, undefined, 'queued', '等待处理', false],
    [{inputs: [{consumed_by: 'run'}]}, undefined, 'idle', '空闲', false],
    [{runs: [...runs, {status: 'completed'}]}, undefined, 'idle', '空闲', false],
  ]) {
    const {title, ...visible} = activityStatus(data, life);
    assert.deepEqual(visible, {state, label, warning});
    if (data) {
      assert.doesNotMatch(title, /：否/);
      if (data.controls?.user_stopped) assert.match(title, /用户停止/);
      else assert.doesNotMatch(title, /用户停止/);
      if (data.controls?.budget_exhausted) assert.match(title, /预算耗尽/);
      if (data.controls?.needs_review) assert.match(title, /待确认结果/);
    }
  }
  assert.match(activityStatus({pending_question_id: 'q'}).title, /会话滚动区有结构化问题/);
});

test('model failure text includes only correlated error tags, not provider response text', () => {
  const events = new Map([
    ['other',{seq:'12',type:'model.failed',payload:{run_id:'other',http_status:429}}],
    ['main',{event_id:'main',seq:'7',type:'request.snapshot',payload:{run_id:'latest',purpose:'main'}}],
    ['retry',{seq:'9',type:'model.failed',payload:{run_id:'latest',snapshot_event_id:'main',http_status:503}}],
    ['final',{seq:'10',type:'model.failed',payload:{run_id:'latest',snapshot_event_id:'main',attempt_id:'last',http_status:401,kind:'http',code:'http_status',body:'should not display'}}],
    ['aux',{event_id:'aux',seq:'11',type:'request.snapshot',payload:{run_id:'latest',purpose:'auto_approval'}}],
    ['aux-failed',{seq:'12',type:'model.failed',payload:{run_id:'latest',snapshot_event_id:'aux',http_status:403}}],
    ['invalid',{seq:'11',type:'model.failed',payload:{run_id:'invalid',http_status:200,code:'https://private.example/path'}}],
  ]);
  assert.doesNotMatch(explainRunFailure({id:'invalid',requests:1},events),/private\.example/);
  assert.match(explainRunFailure({id:'latest',requests:1},events),/拒绝了认证.*HTTP 401/);
  assert.match(explainRunFailure({id:'latest',reason:'budget_exhausted'},events),/会话限制/);
  for (const [reason, limit] of [
    ['turn_tool_call_limit', '最大工具调用数'],
    ['turn_step_limit', '最大步数'],
    ['turn_request_limit', '最大模型请求数'],
  ]) {
    assert.match(explainRunFailure({id:'latest',reason},events),new RegExp(limit+'.*重置预算'));
  }
  assert.match(explainRunFailure({id:'missing',requests:0},events),/发出模型请求前/);
  events.set('response',{seq:'13',type:'model.response',payload:{run_id:'latest',snapshot_event_id:'main'}});
  assert.doesNotMatch(explainRunFailure({id:'latest',requests:2},events),/HTTP 401/);
  events.set('finished',{seq:'14',type:'run.finished',payload:{run_id:'latest',model_failure_attempt_id:'last'}});
  assert.match(explainRunFailure({id:'latest',requests:2},events),/HTTP 401/);
  events.get('finished').payload.model_failure_attempt_id=null;
  assert.doesNotMatch(explainRunFailure({id:'latest',requests:2},events),/HTTP 401/);
});

test('context failure separates local estimates, L2 insufficiency and provider rejection', () => {
  const run = {id:'r',requests:2};
  const failure = {run_id:'r',attempt_id:'main-failed',http_status:413,kind:'http',code:'http_status'};
  const events = new Map([
    ['failed', {seq:'1',type:'model.failed',payload:failure}],
    ['finished', {seq:'2',type:'run.finished',payload:{run_id:'r',model_failure_attempt_id:'main-failed'}}],
  ]);
  assert.match(explainRunFailure({...run,reason:'context_window_exceeded'}, events), /Core.*估算.*服务商未收到主请求/);
  assert.doesNotMatch(explainRunFailure({...run,reason:'context_window_exceeded'}, events), /开启压缩/);
  assert.match(explainRunFailure({...run,reason:'context_input_budget_exceeded'}, events), /Core 配置的输入上限.*未发送/);
  assert.match(explainRunFailure({...run,reason:'l2_summary_insufficient'}, events), /L2 摘要已生成.*仍超出.*未发送/);
  assert.match(explainRunFailure({...run,reason:'runtime_step_failed'}, events), /服务商拒绝了主请求的大小.*HTTP 413/);
  failure.http_status = 400;
  assert.match(explainRunFailure(run, events), /模型服务商不接受.*HTTP 400/);
  assert.doesNotMatch(explainRunFailure(run, events), /超出上下文窗口/);
  delete failure.http_status;
  failure.kind = 'incomplete';
  failure.code = 'context_window_exceeded';
  assert.match(explainRunFailure(run, events), /模型服务商判定.*超出上下文窗口/);
});

test('context diagnostics use the blocked request and keep unrelated run data out', () => {
  const run = {id:'r',reason:'context_window_exceeded'};
  const payload = {run_id:'r',context_input_tokens:801_100,context_input_limit_tokens:800_000,context_block_reason:'provider_continuation_protected'};
  const events = new Map([
    ['r',{type:'run.finished',seq:'9',payload}],
    ['other',{type:'run.finished',seq:'10',payload:{run_id:'other',context_block_reason:'compaction_disabled'}}],
  ]);
  const message = explainRunFailure(run, events);
  assert.match(message,/未发送本次主请求.*模型续接信息.*801,100 tok.*800,000 tok/);
  assert.doesNotMatch(message,/开启.*压缩/);
  assert.equal(explainRunFailure({...run,...payload},new Map()),message);
  payload.context_block_reason = 'l2_protected_tool';
  const historical = explainRunFailure(run, events);
  assert.match(historical, /历史中有执行效果未知的工具.*同一工作区新建会话/);
  assert.doesNotMatch(historical, /正在执行|请核对|待确认/);
  payload.context_block_reason = 'compaction_disabled';
  assert.match(explainRunFailure(run,events),/上下文压缩已关闭.*开启.*恢复运行/);
  payload.context_block_reason = 'request_wire_limit';
  assert.match(explainRunFailure(run,events),/字节上限/);
  assert.doesNotMatch(explainRunFailure(run,events),/tok/);
  payload.context_block_reason = '<private>';
  assert.doesNotMatch(explainRunFailure(run,events),/private/);
});

test('provider protocol diagnostics distinguish incomplete streams and continuation limits', () => {
  for(const [code,kind,hint] of [
    ['content_block_type','unsupported',/Anthropic Messages.*强制 JSON 回复无关/],
    ['provider_error','protocol',/模型服务商在响应流中返回了错误/],
    ['provider_error_event','protocol',/模型服务商在响应流中返回了错误/],
    ['duplicate_input_item_id','protocol',/Responses.*历史.*重复.*未发送.*保留原会话/],
    ['duplicate_output_item','protocol',/Responses.*输出项.*重复.*历史.*响应/],
    ['invalid_tool_arguments','protocol',/工具参数.*JSON.*未执行.*重试/],
    ['tool_arguments_must_be_object','protocol',/工具参数.*JSON 对象.*未执行/],
    ['conflicting_tool_arguments','protocol',/工具参数.*冲突.*未执行/],
    ['invalid_function_name','protocol',/协议校验.*未提交.*工具调用.*重试/],
    ['incomplete_or_duplicate_tool_identity','protocol',/协议校验.*重试/],
    ['missing_terminal','incomplete',/结束事件.*SSE/],
    ['responses_empty_output','incomplete',/未收到正文或工具调用.*恢复运行/],
    ['output_length','incomplete',/单次输出上限/],
    ['plugin_session_expired','unsupported',/远程会话已过期.*本地历史已保留.*服务商与模型.*重新登录.*新建会话或切换模型/],
    ['continuation_missing_visible_output','protocol',/模型续接.*完整.*网关/],
    ['continuation_missing_visible_output','incomplete',/模型请求已结束.*未收到正文或工具调用.*恢复运行/],
    ['continuation_output_missing','incomplete',/模型续接.*完整.*网关/],
    ['response_continuation_not_supported','unsupported',/思考挡位.*新会话/],
    ['continuation_encrypted_content_missing','protocol',/未返回.*加密推理状态.*reasoning\.encrypted_content.*允许 Responses 回放未加密推理.*新开会话.*不等同于加密续接.*不要重复执行已完成的工具/],
    ['continuation_thinking_signature','protocol',/Anthropic Messages.*签名不完整或格式不符.*不要重复执行已完成的工具/],
    ['continuation_thinking_signature_start','protocol',/Anthropic Messages.*签名事件/],
    ['continuation_thinking_signature_delta','protocol',/Anthropic Messages.*签名事件/],
    ['continuation_duplicate_signature','protocol',/Anthropic Messages.*签名事件/],
    ['continuation_thinking_signature_missing','protocol',/思考块结束时没有签名.*签名事件.*已验证网关.*允许 Anthropic 回放空签名思考.*空签名不是有效签名.*文本和函数工具.*未勾选.*思考挡位.*新会话.*不要在原会话切换模式.*不要重复执行已完成的工具/],
  ]) {
    const run={id:'r',requests:1};
    const failure={run_id:'r',attempt_id:'failed-attempt',kind,code};
    const events=new Map([
      ['err',{seq:'1',type:'model.failed',payload:failure}],
      ['finished',{seq:'2',type:'run.finished',payload:{run_id:'r',model_failure_attempt_id:'failed-attempt'}}],
    ]);
    const note=explainRunFailure(run,events);
    assert.match(note,hint,code);
    assert.ok(note.includes(code));
    Object.assign(failure,{
      body:'PRIVATE_UPSTREAM_PAYLOAD', message:'PRIVATE_PROVIDER_MESSAGE', content:'PRIVATE_OUTPUT',
      encrypted_content:'PRIVATE_ENCRYPTED_STATE', signature:'PRIVATE_SIGNATURE', api_key:'PRIVATE_CREDENTIAL',
    });
    assert.equal(explainRunFailure(run,events),note,code);
  }
});

test('empty replies use output evidence and identify the exhausted budget', () => {
  const failure={run_id:'r',attempt_id:'a',code:'responses_empty_output',kind:'incomplete',
    empty_replies:3,empty_reply_limit:3,attempt:2,max_attempts:6};
  const events=new Map([
    ['err',{seq:'1',type:'model.failed',payload:failure}],
    ['end',{seq:'2',type:'run.finished',payload:{run_id:'r',model_failure_attempt_id:'a'}}],
  ]);
  const note=()=>explainRunFailure({id:'r'},events);
  for(const counts of [{terminal:{reasoning:1}},{done:{reasoning:1}},{completed_reasoning:true}]){
    failure.responses_output=counts;
    assert.match(note(),/仅返回了推理.*空回复上限（3 次，含首次）/);
  }
  Object.assign(failure,{responses_output:{terminal:{reasoning:0}},empty_replies:1,max_attempts:3});
  assert.match(note(),/模型重试上限/);
  assert.doesNotMatch(note(),/推理|思考挡位|空回复上限/);
});

test('run.finished provider_code adds a safe diagnostic tag to request-build failures', () => {
  const buildFailure = {id: 'r', requests: 1, reason: 'invalid_model_request'};
  const events = new Map([
    ['snapshot', {seq: '1', type: 'request.snapshot', payload: {run_id: 'r', purpose: 'main'}}],
    ['finished', {seq: '2', type: 'run.finished', payload: {run_id: 'r', reason: 'invalid_model_request',
      phase: 'build_request', provider_kind: 'unsupported', provider_code: 'incompatible_history_missing_reasoning'}}],
  ]);
  const text = explainRunFailure(buildFailure, events);
  assert.match(text, /当前模型无法构建这次请求/);
  assert.match(text, /unsupported · incompatible_history_missing_reasoning/);
  assert.doesNotMatch(text, /provider body|provider_code/);
  // Only the newest run.finished for this run is used.
  events.set('newer', {seq: '5', type: 'run.finished', payload: {run_id: 'r', provider_kind: 'protocol', provider_code: 'newer_code'}});
  assert.match(explainRunFailure(buildFailure, events), /protocol · newer_code/);
  assert.doesNotMatch(explainRunFailure(buildFailure, events), /incompatible_history_missing_reasoning/);

  const generic = '当前模型无法构建这次请求。请核对模型是否支持本次输入或工具。';
  assert.equal(explainRunFailure(buildFailure, new Map([['f', {seq: '1', type: 'run.finished',
    payload: {run_id: 'r', reason: 'invalid_model_request'}}]])), generic);
  assert.equal(explainRunFailure(buildFailure, new Map([['f', {seq: '1', type: 'run.finished',
    payload: {run_id: 'r', provider_code: '<img src=x onerror=alert(1)>'}}]])), generic);

  const continuation = explainRunFailure({id: 'r4', requests: 1, reason: 'provider_continuation_incompatible'},
    new Map([['f', {seq: '1', type: 'run.finished', payload: {run_id: 'r4',
      provider_kind: 'incompatible', provider_code: 'continuation_signature'}}]]));
  assert.match(continuation, /当前模型不支持续接这段历史/);
  assert.match(continuation, /incompatible · continuation_signature/);
});
