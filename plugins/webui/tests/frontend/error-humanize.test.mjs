import test from 'node:test';
import assert from 'node:assert/strict';
import {createRpc,humanizeError,errorDiagnostic,loginFailureText,isNetworkUnreachableText,isTransientError,isTransientBannerText} from '../../static/rpc.mjs';

test('model switch errors explain incompatible history without exposing provider text', async () => {
  const reject = async code => {
    const rpc = createRpc(async () => new Response(JSON.stringify({
      jsonrpc:'2.0', id:1, error:{code:-32020,
        message:'existing history is unsupported by this model or thinking configuration; create a new session',
        data:{code,detail:'PRIVATE'}}
    })));
    return rpc.call('session.model.select', {}).then(() => assert.fail('expected rejection'), humanizeError);
  };
  assert.match(await reject('image_input_not_enabled'), /图片.*视觉/);
  assert.match(await reject('image_input_total_limit'), /图片.*上限/);
  assert.match(await reject('duplicate_tool_call_id'), /工具调用.*重复/);
  assert.match(await reject('continuation_output_mismatch'), /续接/);
  const other = await reject('unknown_history_shape');
  assert.match(other, /历史/);
  assert.doesNotMatch(other, /PRIVATE|existing history|刷新/);
  assert.match(humanizeError({message:'wait for the current step to finish',data:{code:'live_model_history'}}), /当前步骤/);
});

test('a rejected login token is not reported as an expired session', () => {
  assert.equal(humanizeError({status: 401}, {login: true}), '登录令牌不正确，请检查后重新输入。');
  assert.equal(humanizeError({status: 401}), '登录已失效，请重新登录。');
});

test('an unauthenticated bootstrap 401 stays silent instead of claiming an expired login', () => {
  const bootstrap = {status: 401};
  assert.equal(loginFailureText(bootstrap), '');
  assert.equal(loginFailureText(bootstrap, {authenticated: false}), '');
  assert.equal(loginFailureText(bootstrap, {authenticated: true}), '登录已失效，请重新登录。');
  assert.equal(loginFailureText(bootstrap, {login: true}), '登录令牌不正确，请检查后重新输入。');
  assert.doesNotMatch(loginFailureText(bootstrap) || '', /失效/);
  assert.equal(loginFailureText({status: 500}), null);
});

test('browser network failures become actionable Chinese without the browser string', () => {
  const network = humanizeError(new TypeError('NetworkError when attempting to fetch resource.'));
  assert.match(network, /无法连接本地 Core/);
  assert.match(network, /重新连接/);
  assert.doesNotMatch(network, /NetworkError|fetch resource/);
  assert.equal(humanizeError({name: 'TypeError', message: 'Failed to fetch'}), network);
});

test('a non-2xx body keeps its status and code and does not surface raw English', async () => {
  const rpc = createRpc(async () => new Response(JSON.stringify({error: 'invalid cookie'}), {
    status: 400, headers: {'Content-Type': 'application/json'}}));
  const error = await rpc.login('one-time-token').then(() => assert.fail('expected rejection'), caught => caught);
  assert.equal(error.status, 400);
  assert.equal(error.message, 'invalid cookie');
  assert.equal(humanizeError(error), '浏览器登录 cookie 已失效或格式异常；请清除本站数据后重新登录。');
  assert.match(errorDiagnostic(error), /HTTP 400/);
  assert.match(errorDiagnostic(error), /invalid cookie/);
});

test('structured Core codes are translated before any raw message is shown', async () => {
  const rpc = createRpc(async () => new Response(JSON.stringify({error: {
    code: 'outside_allowed_root', message: 'directory is unavailable, outside allowed roots, or overlaps a protected workspace'}}), {status: 400}));
  const error = await rpc.call('workspace.get', {}).then(() => assert.fail('expected rejection'), caught => caught);
  assert.equal(error.status, 400);
  assert.equal(error.data.code, 'outside_allowed_root');
  const text = humanizeError(error);
  assert.match(text, /不在允许范围/);
  assert.doesNotMatch(text, /directory is unavailable|outside allowed roots/);
});

test('team and workspace JSON-RPC messages are localized, unknown English is not displayed', () => {
  assert.match(humanizeError({code: -32030, message: 'team is not created for this session'}), /尚未创建团队/);
  assert.match(humanizeError({code: -32004, message: 'workspace not found'}), /工作区不存在/);
  assert.match(humanizeError({data: {code: 'desktop_session_unavailable'}, message: 'no graphical desktop session is available'}), /没有可用的图形桌面会话/);
  assert.match(humanizeError({data: {code: 'system_open_failed'}, message: 'could not open the file'}), /系统默认程序未能打开/);
  const unknown = humanizeError({code: -32000, message: 'provider exploded with secret detail'});
  assert.doesNotMatch(unknown, /provider exploded|secret detail/);
  assert.match(unknown, /操作未完成/);
  assert.equal(humanizeError(new Error('本地校验失败：请输入消息内容')), '本地校验失败：请输入消息内容');
});

test('the diagnostic helper exposes status and code while the user copy stays clean', () => {
  const error = Object.assign(new Error('origin rejected'), {status: 403});
  assert.equal(humanizeError(error), '请求被拒绝：来源或权限不被允许。请通过本机 WebUI 地址访问后重试。');
  assert.match(errorDiagnostic(error), /HTTP 403/);
  assert.match(errorDiagnostic(error), /origin rejected/);
});

test('an in-page TypeError is not reported as a network failure and stale copy is identifiable', () => {
  const internal = humanizeError(new TypeError('buttons.filter is not a function'));
  assert.doesNotMatch(internal, /无法连接本地 Core/);
  assert.match(internal, /操作未完成/);
  assert.equal(isNetworkUnreachableText('无法连接本地 Core（服务可能未运行或连接已断开）。请点右上角菜单「重新连接」，或重启 Core 后刷新页面重试。；没有自动重试。'), true);
  assert.equal(isNetworkUnreachableText('已停止当前运行。'), false);
  // A genuine browser fetch rejection still maps to the actionable network copy.
  assert.match(humanizeError(new TypeError('NetworkError when attempting to fetch resource.')), /无法连接本地 Core/);
});

test('createRpc still converts a genuine fetch rejection into network_unreachable', async () => {
  const rpc = createRpc(async () => { throw new TypeError('Failed to fetch'); });
  const error = await rpc.call('session.state', {}).then(() => assert.fail('expected rejection'), caught => caught);
  assert.equal(error.code, 'network_unreachable');
  assert.match(humanizeError(error), /无法连接本地 Core/);
});

test('transient error and banner helpers distinguish observation failures from uncertain writes', () => {
  assert.equal(isTransientError({status: 503}), true);
  assert.equal(isTransientError({status: 502}), true);
  assert.equal(isTransientError({code: 'timeout'}), true);
  assert.equal(isTransientError({code: 'network_unreachable'}), true);
  assert.equal(isTransientError({status: 400}), false);
  assert.equal(isTransientError({status: 401}), false);
  assert.equal(isTransientBannerText('工作台暂繁忙（HTTP 503），将在下次同步自动恢复。'), true);
  assert.equal(isTransientBannerText('HTTP 503：工作台后端暂不可用，读取重试未成功，请稍后刷新。'), true);
  assert.equal(isTransientBannerText('HTTP 503：工作台后端暂不可用，请先刷新核对操作是否已生效。'), false);
  assert.equal(isTransientBannerText('该会话在回收站（已删除），仅可查看历史'), false);
  assert.equal(isTransientBannerText('已停止当前运行。'), false);
});

test('createRpc distinguishes caller AbortSignal cancellation from timeout and retries safe background reads on 503', async () => {
  const controller = new AbortController();
  const rpcAbort = createRpc(async (_url, options) => new Promise((_resolve, reject) => {
    options.signal.addEventListener('abort', () => reject(Object.assign(new Error('aborted'), {name: 'AbortError'})));
  }));
  const pending = rpcAbort.call('question.list', {session_id: 's1'}, 30000, controller.signal);
  controller.abort();
  const caught = await pending.then(() => assert.fail('expected abort'), err => err);
  assert.equal(caught.code, 'aborted');

  for (const method of ['question.list', 'approval.window', 'job.list', 'session.plan.get', 'plugin.list']) {
    let calls = 0;
    const rpc = createRpc(async (_url, options) => {
      calls++;
      const req = JSON.parse(options.body);
      return calls === 1 ? {ok: false, status: 503} : {ok: true, json: async () => ({jsonrpc: '2.0', id: req.id, result: {ok: true}})};
    });
    const res = await rpc.call(method, {session_id: 's1'});
    assert.deepEqual(res, {ok: true});
    assert.equal(calls, 2, method + ' must retry transient 503 once');
  }
});

test('a Git mutation is never resent after a transient HTTP error',async()=>{
  let attempts=0;
  const rpc=createRpc(async()=>{attempts++;return {ok:false,status:503};});
  await assert.rejects(rpc.call('workspace.git.write',{action:'commit',message:'reviewed',index_token:'t'}));
  assert.equal(attempts,1);
});
