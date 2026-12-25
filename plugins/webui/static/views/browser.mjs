import {activeSession, context, current} from '../state.mjs';
import {scheduleStatusAutoClear, STATUS_AUTO_CLEAR_MS} from './dom.mjs';
import {browserErrors} from '../browser-errors.mjs';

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
  const surface = node('surface'), pointer = node('pointer'), zoom = node('zoom');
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
    const error = node('error');
    error.textContent = value;
    error.className = value ? 'status is-error' : 'status';
    scheduleStatusAutoClear(error, value, error.className, STATUS_AUTO_CLEAR_MS, clock);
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
    node('show').hidden = !pane?.desktop;
    zoom.hidden = canvas.hidden;
    node('inputs').hidden = !interactive;
    node('control').textContent = pane?.takeover ? '交还模型' : '接管交互';
    node('control').title = pane?.takeover ? '交还前请确认页面没有敏感内容' : '接管后关闭面板仍由你控制';
    canvas.tabIndex = interactive ? 0 : -1;
  }
  function setNative(enabled) {
    surface.dataset.native = String(enabled);
    zoom.setAttribute('aria-pressed', String(enabled));
    zoom.title = enabled ? '适应宽度' : '原始尺寸';
    zoom.setAttribute('aria-label', zoom.title);
    zoom.textContent = enabled ? '适应' : '1:1';
  }
  zoom.onclick = () => setNative(surface.dataset.native !== 'true');

  function drawPointer(frame) {
    const p = frame.pointer;
    pointer.hidden = frame.takeover || !p || !Number.isFinite(p.x) || !Number.isFinite(p.y)
      || p.x < 0 || p.y < 0 || p.x >= frame.width || p.y >= frame.height;
    if (pointer.hidden) return;
    pointer.style.left = (100 * p.x / frame.width) + '%';
    pointer.style.top = (100 * p.y / frame.height) + '%';
    pointer.dataset.action = p.action;
  }
  function clearPreview(hint) {
    if (pane) pane.lastImage = null;
    surface.hidden = pointer.hidden = true;
    text.value = '';
    canvas.hidden = true;
    canvas.width = 0;
    node('origin').textContent = '';
    node('wait').textContent = hint;
  }
  function reset() {
    if (pane) {
      clock.clearTimeout(pane.timer);
      pane.controller.abort();
      pane = null;
    }
    setNative(false);
    clearPreview('请先打开会话');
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
      const hasImage = frame.active && !frame.blocked && frame.image_base64 && frame.width > 0 && frame.height > 0;
      const image = hasImage && owner.lastImage !== frame.image_base64 ? await decode(frame.image_base64) : null;
      if (!live(owner) || owner.version !== version) return;
      owner.active = frame.active === true;
      owner.desktop = frame.desktop === true;
      owner.takeover = owner.active && frame.takeover === true;
      if (!owner.takeover || frame.origin !== owner.origin) text.value = '';
      owner.origin = frame.origin;
      node('state').textContent = owner.takeover ? '已接管' : owner.active ? '实时预览' : '未打开';
      if (hasImage) {
        if (image) {
          if (canvas.width !== image.naturalWidth) canvas.width = image.naturalWidth;
          if (canvas.height !== image.naturalHeight) canvas.height = image.naturalHeight;
          canvas.getContext('2d').drawImage(image, 0, 0);
          owner.lastImage = frame.image_base64;
        }
        owner.width = frame.width;
        owner.height = frame.height;
        canvas.hidden = surface.hidden = false;
        drawPointer(frame);
        node('origin').textContent = frame.origin ?? '';
      } else if (owner.active && frame.blocked) {
        node('state').textContent = owner.takeover ? '已接管' : '访问受限';
        clearPreview('超出授权站点');
        node('origin').textContent = frame.origin ?? '';
      } else {
        clearPreview(owner.active ? '正在获取画面…' : '未打开');
      }
      controls();
    } catch (error) {
      if (!live(owner) || owner.version !== version) return;
      refresh = false;
      // A failed preview does not release the browser on the server. Keep
      // release and close available without accepting more blind input.
      clearPreview('已断开');
      node('state').textContent = owner.takeover ? '已接管 · 画面中断' : '已断开';
      controls();
      showError(error);
    } finally {
      owner.polling = false;
      if (live(owner) && refresh && !owner.busy) {
        owner.timer = clock.setTimeout(() => void poll(owner), owner.version !== version ? 0 : owner.active ? 180 : 1800);
      }
    }
  }

  async function send(action, params) {
    const owner = pane;
    if (!live(owner)) return;
    const input = ['click','scroll','type','key'].includes(action);
    if (input && (!owner.takeover || canvas.hidden || !owner.origin)) return;
    if (owner.busy) {
      if (!input || !owner.pending) return;
      const last = owner.pending.at(-1);
      if (action === 'scroll' && last?.action === 'scroll') {
        params.delta_x += last.params.delta_x;
        params.delta_y += last.params.delta_y;
        last.params = params;
      } else if (action === 'type' && last?.action === 'type' && last.params.text.length + params.text.length <= 4096) {
        last.params.text += params.text;
      } else owner.pending.push({action,params});
      return;
    }
    owner.busy = true;
    if (input) owner.pending = [];
    owner.version++;
    clock.clearTimeout(owner.timer);
    message('');
    controls();
    try {
      if (input) {
        // Serialize quick keystrokes and wheel events behind the active input.
        let next = {action,params};
        while (live(owner) && next) {
          await request(owner, next.action, {origin:owner.origin, ...next.params});
          next = owner.pending.shift();
        }
      } else if (action !== 'frame') await request(owner, action, params);
      if (live(owner) && ['navigate','takeover','release','show','close'].includes(action)) {
        owner.active = action !== 'close';
        owner.takeover = owner.active && action !== 'release';
        if (owner.takeover) pointer.hidden = true;
      }
      if (live(owner) && ['release', 'navigate', 'close'].includes(action)) {
        clearPreview('正在获取画面…');
      }
    } catch (error) {
      if (live(owner)) showError(error);
    } finally {
      if (live(owner)) {
        owner.pending = null;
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
    if (!url) { message('仅支持工作区回环地址，如 http://localhost:3000'); return; }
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
    if (!pane?.takeover || event.ctrlKey || event.altKey || event.metaKey || event.isComposing) return;
    if (event.key?.length === 1) {
      event.preventDefault();
      return send('type', {text:event.key});
    }
    if (event.shiftKey) return;
    if (!['Enter','Tab','Backspace','Escape','Delete','ArrowUp','ArrowDown','ArrowLeft','ArrowRight','Home','End','PageUp','PageDown'].includes(event.key)) return;
    event.preventDefault();
    return send('key', {key:event.key});
  };
  reset();
  return {sync, reset, refreshCapability};
}
