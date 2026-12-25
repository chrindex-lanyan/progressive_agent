import {activeSession, context, current} from '../state.mjs';

const browserErrors = new Map([
  ['browser_unavailable', '未找到浏览器。请检查浏览器插件及 Chrome、Edge 或 Chromium 安装。'],
  ['browser_desktop_unavailable', '当前浏览器没有可显示的桌面窗口。可在此面板接管。'],
  ['browser_launch_failed', '浏览器启动失败，请检查系统安装和运行环境。'],
  ['browser_not_active', '当前会话没有打开的浏览器。'],
  ['browser_takeover_required', '请先接管交互。'],
  ['browser_origin_denied', '无法访问此站点。请核对地址和授权范围。'],
  ['browser_timeout', '浏览器响应超时，请刷新核对当前页面。'],
  ['browser_disconnected', '浏览器连接中断，请刷新。'],
  ['browser_invalid_input', '浏览器无法接收此输入。'],
  ['browser_navigation_failed', '无法打开页面，请检查地址和本地服务。'],
]);

export function previewUrl(value) {
  try {
    const url = new URL(value);
    if (!['http:', 'https:'].includes(url.protocol) || url.username || url.password) return null;
    if (!['localhost', '127.0.0.1', '[::1]'].includes(url.hostname)) return null;
    return url.href;
  } catch { return null; }
}

async function decodeFrame(jpeg) {
  const image = new Image();
  image.src = 'data:image/jpeg;base64,' + jpeg;
  await image.decode();
  return image;
}

// Frames stay in the active pane. Switching away stops polling and discards
// pending input without implicitly handing control back to the model.
export function createBrowserView(state, {rpc, document: doc = document, clock = globalThis,
  decode = decodeFrame, onUnauthorized = () => {}}) {
  const tab = doc.getElementById('inspector-space-browser');
  const node = id => doc.getElementById('browser-' + id);
  const canvas = node('frame'), text = node('text'), address = node('url');
  const commands = ['control', 'show', 'close', 'open', 'type', 'enter', 'refresh'].map(node);
  let pane = null;
  let capabilityRequest = 0;

  // Plugin availability and operator permissions both come from the active Core.
  async function refreshCapability() {
    if (!state.authenticated || (state.workbench && !state.workspaceId)) return;
    const request = ++capabilityRequest, info = state.info, workspace = state.workspaceId;
    const valid = () => request === capabilityRequest && state.authenticated
      && info === state.info && workspace === state.workspaceId;
    try {
      const result = await rpc.call('system.info');
      if (!valid()) return;
      if (result.capabilities?.includes('browser.control')) state.capabilities.add('browser.control');
      else state.capabilities.delete('browser.control');
    } catch (error) {
      if (valid() && error?.status === 401) onUnauthorized(error);
    }
  }

  function live(owner) {
    return owner && owner === pane && current(state, owner.ctx) && owner.workspace === state.workspaceId;
  }
  function message(value) {
    node('error').textContent = value;
    node('error').hidden = !value;
  }
  function showError(error) {
    if (error?.status === 401) { onUnauthorized(error); return; }
    message(browserErrors.get(error?.data?.code) ?? browserErrors.get(error?.message)
      ?? '浏览器操作未完成，请检查插件状态并刷新页面。');
  }
  function controls() {
    const busy = !pane || pane.busy;
    for (const button of commands) button.disabled = busy;
    const interactive = pane?.takeover && !canvas.hidden;
    text.disabled = node('type').disabled = node('enter').disabled = busy || !interactive;
    address.disabled = busy;
    node('actions').hidden = !pane?.active;
    node('inputs').hidden = !interactive;
    node('control').textContent = pane?.takeover ? '交还模型' : '接管交互';
    canvas.tabIndex = interactive ? 0 : -1;
  }
  function clearPreview(hint) {
    text.value = '';
    canvas.hidden = true;
    canvas.width = 0;
    node('origin').textContent = '';
    node('wait').textContent = hint;
    node('wait').hidden = false;
  }
  function reset() {
    if (pane) {
      clock.clearTimeout(pane.timer);
      pane.controller.abort();
      pane = null;
    }
    clearPreview('请先打开可操作的会话。');
    address.value = '';
    node('state').textContent = '未连接';
    message('');
    controls();
  }
  function request(owner, action, params = {}) {
    return rpc.call('browser.control', {session_id: owner.ctx.session_id, action, ...params},
      undefined, owner.controller.signal);
  }

  async function poll(owner) {
    if (!live(owner) || owner.busy || owner.polling) return;
    owner.polling = true;
    const version = owner.version;
    let refresh = true;
    try {
      const frame = await request(owner, 'frame');
      if (!live(owner) || owner.version !== version) return;
      const image = frame.active && !frame.blocked && frame.image_base64 ? await decode(frame.image_base64) : null;
      if (!live(owner) || owner.version !== version) return;
      owner.active = frame.active === true;
      owner.takeover = owner.active && frame.takeover === true;
      if (!owner.takeover || frame.origin !== owner.origin) text.value = '';
      owner.origin = frame.origin;
      node('state').textContent = owner.takeover ? '已接管' : owner.active ? '实时预览' : '未打开';
      if (image && frame.width > 0 && frame.height > 0) {
        if (canvas.width !== image.naturalWidth) canvas.width = image.naturalWidth;
        if (canvas.height !== image.naturalHeight) canvas.height = image.naturalHeight;
        canvas.getContext('2d').drawImage(image, 0, 0);
        owner.width = frame.width;
        owner.height = frame.height;
        canvas.hidden = false;
        node('wait').hidden = true;
        node('origin').textContent = frame.origin ?? '';
      } else if (owner.active && frame.blocked) {
        node('state').textContent = owner.takeover ? '已接管' : '访问受限';
        clearPreview('页面已超出授权站点，预览与输入已停用。' +
          (owner.takeover ? '请交还模型重新导航，或关闭浏览器。' : '请让模型重新导航，或关闭浏览器。'));
        node('origin').textContent = frame.origin ?? '';
      } else {
        clearPreview(owner.active ? '正在获取画面…' : '等待模型打开浏览器，也可预览本地开发服务。');
      }
      controls();
    } catch (error) {
      if (!live(owner) || owner.version !== version) return;
      refresh = false;
      owner.takeover = false;
      owner.active = false;
      clearPreview('画面不可用。');
      node('state').textContent = '已断开';
      controls();
      showError(error);
    } finally {
      owner.polling = false;
      if (live(owner) && refresh && !owner.busy) {
        owner.timer = clock.setTimeout(() => void poll(owner), owner.version !== version ? 0 : owner.active ? 250 : 1800);
      }
    }
  }

  async function send(action, params) {
    const owner = pane;
    if (!live(owner) || owner.busy) return;
    const input = ['click','scroll','type','key'].includes(action);
    if (input && (!owner.takeover || canvas.hidden || !owner.origin)) return;
    owner.busy = true;
    owner.version++;
    clock.clearTimeout(owner.timer);
    message('');
    controls();
    try {
      if (action !== 'frame') await request(owner, action, input ? {origin:owner.origin, ...params} : params);
      if (live(owner) && ['release', 'navigate', 'close'].includes(action)) {
        owner.takeover = false;
        clearPreview('正在获取画面…');
      }
    } catch (error) {
      if (live(owner)) showError(error);
    } finally {
      if (live(owner)) {
        owner.busy = false;
        controls();
        await poll(owner);
      }
    }
  }

  function sync(visible) {
    tab.hidden = !state.authenticated || !state.capabilities.has('browser.control');
    if (tab.hidden || !visible || doc.hidden || !activeSession(state)) {
      if (pane) reset();
      return;
    }
    if (live(pane)) return;
    reset();
    pane = {ctx:context(state), workspace:state.workspaceId, controller:new AbortController(), version:0, busy:false};
    controls();
    void poll(pane);
  }

  node('refresh').onclick = () => send('frame');
  node('control').onclick = () => send(pane?.takeover ? 'release' : 'takeover');
  node('show').onclick = () => send('show');
  node('close').onclick = () => send('close');
  node('open').onclick = () => {
    const url = previewUrl(address.value);
    if (!url) { message('请输入 localhost、127.0.0.1 或 [::1] 的 HTTP 或 HTTPS 地址，不含账户信息。'); return; }
    return send('navigate', {url});
  };
  node('type').onclick = () => {
    if (!text.value || text.disabled) return;
    const value = text.value;
    text.value = '';
    return send('type', {text:value});
  };
  node('enter').onclick = () => send('key', {key:'Enter'});
  for (const [input, button] of [[text,'type'], [address,'open']]) {
    input.onkeydown = event => {
      if (event.key === 'Enter' && !event.isComposing && !event.repeat) {
        event.preventDefault();
        node(button).click();
      }
    };
  }
  function mapPoint(event) {
    const rect = canvas.getBoundingClientRect();
    const scale = (n, length, size) => Math.max(0, Math.min(size - 1, Math.floor(n * size / length)));
    return {x:scale(event.clientX - rect.left, rect.width, pane.width), y:scale(event.clientY - rect.top, rect.height, pane.height)};
  }
  canvas.onclick = event => {
    if (!pane?.takeover) return;
    canvas.focus();
    return send('click', mapPoint(event));
  };
  canvas.addEventListener('wheel', event => {
    if (!pane?.takeover || event.ctrlKey) return;
    event.preventDefault();
    const unit = event.deltaMode === 1 ? 16 : event.deltaMode === 2 ? pane.height : 1;
    void send('scroll', {...mapPoint(event), delta_x:Math.round(event.deltaX * unit), delta_y:Math.round(event.deltaY * unit)});
  }, {passive:false});
  canvas.onkeydown = event => {
    if (!pane?.takeover || event.ctrlKey || event.altKey || event.metaKey || event.shiftKey) return;
    if (!['Enter','Tab','Backspace','Escape','Delete','ArrowUp','ArrowDown','ArrowLeft','ArrowRight','Home','End','PageUp','PageDown'].includes(event.key)) return;
    event.preventDefault();
    return send('key', {key:event.key});
  };
  reset();
  return {sync, reset, refreshCapability};
}
