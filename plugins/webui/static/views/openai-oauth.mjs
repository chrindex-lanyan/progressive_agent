import {el} from '../renderers/safe.mjs';
import {callGlobalOrScopedRpc} from '../rpc.mjs';

export const OPENAI_OAUTH = 'openai-oauth';
export const isOpenAiOAuth = provider => provider?.plugin === OPENAI_OAUTH;
export const validAccount = ref => typeof ref === 'string' && /^oa-[0-9a-f]{32}$/.test(ref);
const deviceUrl = 'https://auth.openai.com/codex/device';
const errors = new Map([
  ['oauth_login_expired', '设备码已过期，请重新登录。'],
  ['oauth_forbidden', '无法访问模型目录，请检查账号的 Codex 权限。'],
  ['oauth_rate_limit', '请求过于频繁，请稍后重试。'],
  ['oauth_models_empty', '该账号未返回支持的 Codex 模型。'],
  ['oauth_device_unavailable', '设备码申请失败，请检查当前网络能否直连 OpenAI。'],
  ['oauth_unsupported_region', '设备登录失败（HTTP 403）。OpenAI 判定当前网络所在地区不受支持。'],
  ['oauth_exchange_failed', '授权失败，请重新登录。'],
  ['oauth_network', '无法连接 OpenAI，请检查网络。'],
  ['oauth_invalid_response', 'OpenAI 返回了无效响应。'],
  ['oauth_invalid_request', '登录请求无效，请重新登录。'],
  ['oauth_storage', '无法读写本机账号凭据。'],
  ['oauth_session_expired', '登录已过期，请重新登录。'],
  ['oauth_plugin_unavailable', '请先在插件管理中启用 OpenAI OAuth。'],
]);
export function oauthError(error) {
  const code = error?.data?.code ?? error?.message;
  const status = error?.data?.http_status;
  if (code === 'oauth_device_unavailable' && Number.isInteger(status) && status >= 300 && status <= 599) {
    const reason = status === 429 ? '请求过于频繁，请稍后重试。'
      : status >= 500 ? '登录服务暂时不可用，请稍后重试。'
      : status === 403 ? '访问被拒绝，请检查直连网络或访问策略。'
      : status === 404 ? '当前登录地址不提供设备码服务。'
      : status < 400 ? '登录地址被重定向，请检查网络。'
      : '登录服务未接受请求。';
    return `设备码申请失败（HTTP ${status}）。${reason}`;
  }
  return errors.get(code) ?? 'OpenAI 账号请求失败，请稍后重试。';
}

// The plugin owns the login transaction and credentials. Only the account
// reference enters the draft, even while a device code is on screen.
export function createOpenAiOAuth({doc, state, rpc, changed, discover, busy, onOAuthChanged}) {
  const panels = new Map();
  const request = (action, args = {}) => callGlobalOrScopedRpc(state, rpc, 'provider.auth',
    {plugin: OPENAI_OAUTH, action, ...args}, 60000);
  const connected = provider => !!provider?.account_ref && panels.get(provider)?.account === provider.account_ref;
  const updating = () => [...panels.values()].some(panel => panel.action && panel.action !== 'status');
  function cancel(panel, loginId) {
    // Never deliver an old transaction id to a newly connected Core.
    if (!loginId || !state.authenticated || state.connectionEpoch !== panel.epoch) return;
    void request('cancel', {login_id:loginId}).catch(() => {});
  }
  function release(panel) {
    panels.delete(panel.provider);
    clearTimeout(panel.timer);
    panel.node.replaceChildren();
    // Closing settings must not wait for network I/O. Unclaimed logins expire on the server.
    cancel(panel, panel.loginId);
  }
  function retain(providers = []) {
    for (const panel of panels.values()) if (!providers.includes(panel.provider)) release(panel);
  }
  function draw(panel) {
    const {provider, node, action, account} = panel;
    node.replaceChildren();
    const button = (label, id, click) => {
      const control = el(doc, 'button', '', label);
      control.type = 'button';
      control.id = 'settings-provider-' + provider.key + '-' + id;
      control.onclick = () => { if (!busy() && panels.get(provider) === panel) click(); };
      node.append(control);
    };
    if (action === 'status' || action === 'logout') {
      node.append(el(doc, 'span', 'hint', action === 'status' ? '正在检查账号…' : '正在退出…'));
      return;
    }
    if (action) {
      if (panel.loginId) {
        const link = el(doc, 'a', '', deviceUrl);
        link.href = deviceUrl;
        link.target = '_blank';
        link.rel = 'noopener noreferrer';
        node.append(link, el(doc, 'span', '', '设备码'), el(doc, 'code', '', panel.code));
        if (panel.pollFailures) node.append(el(doc, 'span', 'hint', '连接中断，正在重试…'));
      } else node.append(el(doc, 'span', 'hint', '正在申请设备码…'));
      button('取消登录', 'cancel-login', () => {
        release(panel);
        mount(provider, node);
        changed(provider);
      });
      return;
    }
    if (panel.error) node.append(el(doc, 'span', 'status is-error', panel.error));
    if (connected(provider)) {
      node.append(el(doc, 'span', 'badge is-ok', '已登录 · ' + account.slice(-6)));
      button('发现模型', 'discover', () => discover(provider.key));
      button('退出登录', 'logout', () => {
        if (globalThis.confirm('退出此账号？所有使用该账号的服务商都需要重新登录。')) void run(panel, 'logout');
      });
    } else if (account) {
      button('使用已登录账号 · ' + account.slice(-6), 'bind', () => {
        provider.account_ref = account;
        draw(panel);
        changed(provider);
      });
    } else if (!panel.error) node.append(el(doc, 'span', 'badge', '未登录'));
    button(provider.account_ref ? '重新登录' : account ? '登录其他账号' : '登录 ChatGPT',
      'login', () => void run(panel, 'begin'));
  }
  function syncAccount(accountRef, signedIn) {
    for (const panel of panels.values()) {
      if (panel.provider.account_ref !== accountRef && (signedIn || panel.account !== accountRef)) continue;
      panel.account = signedIn ? accountRef : null;
      // A sibling may sign out while this panel is waiting for a new device code.
      if (panel.action && panel.action !== 'status') continue;
      if (panel.action === 'status') panel.action = null;
      panel.error = '';
      draw(panel);
      changed(panel.provider);
    }
  }
  const disconnect = accountRef => syncAccount(accountRef, false);
  async function run(panel, action) {
    const {provider} = panel;
    if (action === 'begin' && updating()) {
      panel.error = '请先完成或取消另一项账号操作。';
      draw(panel);
      return;
    }
    panel.action = action;
    panel.error = '';
    if (action !== 'poll') { draw(panel); changed(provider); }
    try {
      const args = action === 'poll' ? {login_id: panel.loginId}
        : action !== 'begin' && provider.account_ref ? {account_ref: provider.account_ref} : {};
      const result = await request(action, args);
      // A completed credential change also affects the composer after settings close.
      if (state.connectionEpoch === panel.epoch && ((action === 'logout' && result?.state === 'disconnected')
          || (action === 'poll' && result?.state === 'connected'))) onOAuthChanged?.();
      if (panels.get(provider) !== panel || panel.action !== action) {
        if (action === 'begin') cancel(panel, result?.login_id);
        return;
      }
      if ((action === 'begin' || action === 'poll') && result?.state === 'pending') {
        if (action === 'begin') {
          if (result.verification_url !== deviceUrl || typeof result.login_id !== 'string' || !result.login_id
              || typeof result.user_code !== 'string' || !result.user_code) throw new Error('oauth_invalid_response');
          panel.loginId = result.login_id;
          panel.code = result.user_code;
        }
        const delay = result.interval_seconds;
        if (!Number.isSafeInteger(delay) || delay < 1) throw new Error('oauth_invalid_response');
        if (action === 'begin' || panel.pollFailures) {
          panel.pollFailures = 0;
          draw(panel);
        }
        panel.interval = delay;
        panel.timer = setTimeout(() => void run(panel, 'poll'), delay * 1000);
        return;
      }
      if (result?.state === 'connected' && validAccount(result.account_ref)
          && (action !== 'status' || !provider.account_ref || result.account_ref === provider.account_ref)) {
        panel.account = result.account_ref;
        if (action !== 'status') {
          provider.account_ref = panel.account;
          syncAccount(panel.account, true);
        }
      } else if (result?.state === 'disconnected') {
        panel.account = null;
        if (action === 'logout') disconnect(provider.account_ref);
      } else throw new Error('oauth_invalid_response');
    } catch (error) {
      if (panels.get(provider) !== panel || panel.action !== action) return;
      if (action === 'poll' && (error?.data?.code ?? error?.message) === 'oauth_network'
          && panel.pollFailures < 3) {
        panel.pollFailures++;
        draw(panel);
        panel.timer = setTimeout(() => void run(panel, 'poll'), panel.interval * 1000 * 2 ** panel.pollFailures);
        return;
      }
      panel.error = oauthError(error);
    }
    panel.action = panel.loginId = panel.code = null;
    draw(panel);
    changed(provider);
  }
  function mount(provider, node) {
    const panel = panels.get(provider);
    if (panel) {
      panel.node = node;
      draw(panel);
    } else {
      const current = {provider, node, epoch:state.connectionEpoch};
      panels.set(provider, current);
      void run(current, 'status');
    }
  }
  return {mount, retain, connected, updating, disconnect, models: provider => request('models', {account_ref: provider.account_ref})};
}
