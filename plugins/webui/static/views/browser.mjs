import {activeSession, context, current} from '../state.mjs';
import {scheduleStatusAutoClear, STATUS_AUTO_CLEAR_MS} from './dom.mjs';
import {browserErrors} from '../browser-errors.mjs';

export function previewUrl(value) {
  try {
    const raw = value.trim();
    if (!/^https?:\/\/[^/?#@\\\s]+(?:[/?#]|$)/i.test(raw)) return null;
    const url = new URL(raw);
    if (url.username || url.password) return null;
    return url.href;
  } catch { return null; }
}

async function decodeFrame(data, format) {
  const image = new Image();
  image.src = (format === 'png' ? 'data:image/png;base64,' : 'data:image/jpeg;base64,') + data;
  await image.decode();
  return image;
}

// The child WebView sits above the DOM. Never leave it covering a dialog,
// another session or the surrounding toolbar when the slot is clipped.
function desktopViewport(win, doc, slot) {
  if (!win?.__PA_DESKTOP_BROWSER__ || !win.chrome?.webview) return null;
  let view = null, last = null;
  function post(rect) {
    const message = 'paBrowser:' + JSON.stringify({view,rect});
    if (message === last) return;
    win.chrome.webview.postMessage(message);
    last = message;
  }
  function layout() {
    if (!view) return;
    if (doc.hidden || doc.querySelector('dialog:modal')) return post(null);
    const {left,top,width,height} = slot.getBoundingClientRect();
    const right = left + width, bottom = top + height;
    if (width < 8 || height < 8 || left < 0 || top < 0 || right > win.innerWidth || bottom > win.innerHeight) return post(null);
    const visible = [[left+3,top+3],[right-3,top+3],[left+width/2,top+height/2],[left+3,bottom-3],[right-3,bottom-3]]
      .every(([x,y]) => doc.elementFromPoint(x,y) === slot);
    post(visible ? [left,top,width,height].map(n => Math.round(n * win.devicePixelRatio)) : null);
  }
  const resize = new win.ResizeObserver(layout);
  const dialogs = new win.MutationObserver(layout);
  function show(id) {
    if (id !== view) {
      if (view) post(null);
      view = id;
      slot.hidden = !view;
      if (view) {
        resize.observe(slot);
        dialogs.observe(doc.documentElement,{subtree:true,attributes:true,attributeFilter:['open']});
        win.addEventListener('scroll',layout,true);
        win.addEventListener('resize',layout);
      } else {
        resize.disconnect();
        dialogs.disconnect();
        win.removeEventListener('scroll',layout,true);
        win.removeEventListener('resize',layout);
      }
    }
    layout();
  }
  return {show,get view() {return view;}};
}

// Frames stay in the active pane. Switching away stops polling and discards
// pending input without implicitly handing control back to the model.
export function createBrowserView(state, {rpc, document: doc = document, clock = globalThis,
  window: win = doc.defaultView, decode = decodeFrame, onUnauthorized = () => {}}) {
  const tab = doc.getElementById('inspector-space-browser');
  const node = id => doc.getElementById('browser-' + id);
  const canvas = node('frame'), text = node('text'), address = node('url'), ime = node('ime');
  const surface = node('surface'), pointer = node('pointer'), zoom = node('zoom');
  const desktop = desktopViewport(win,doc,node('native'));
  const commands = ['control', 'show', 'close', 'open', 'type', 'enter', 'refresh'].map(node);
  let pane = null;
  let controlContext = null;
  const resume = node('resume');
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
  function syncOrigin() {
    const origin = pane?.origin;
    // Frames expose just the origin. Keep a manually entered path or draft.
    const matches = origin && previewUrl(address.value)?.startsWith(origin + '/');
    if (origin && !pane.addressEdited && !matches) address.value = origin + '/';
    const label = node('origin');
    label.title = origin || '';
    label.hidden = !origin || !pane.addressEdited || !!matches;
  }
  address.oninput = () => {
    if (pane) pane.addressEdited = true;
    syncOrigin();
  };
  function controls() {
    const busy = !pane || pane.busy;
    for (const button of commands) button.disabled = busy;
    const interactive = pane?.takeover && !canvas.hidden;
    ime.disabled = !interactive;
    text.disabled = node('type').disabled = node('enter').disabled = busy || !interactive;
    address.disabled = busy;
    node('actions').hidden = !pane?.active;
    node('show').hidden = !pane?.desktop;
    zoom.hidden = canvas.hidden;
    node('inputs').hidden = !interactive;
    node('control').textContent = pane?.takeover ? '交还模型' : '接管交互';
    node('control').title = pane?.takeover ? '交还前请确认页面没有敏感内容' : '接管后关闭面板仍由你控制';
    if (pane?.active !== undefined) controlContext = pane.takeover ? pane.ctx : null;
    if (resume) resume.hidden = !!pane || !controlContext || !current(state,controlContext) || tab.hidden;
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
    desktop?.show(null);
    if (pane) {
      pane.lastImage = pane.frameId = pane.sharpened = pane.compositionOrigin = null;
      pane.still = 0;
    }
    surface.hidden = pointer.hidden = true;
    text.value = ime.value = '';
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
    syncOrigin();
    node('state').textContent = '未连接';
    message('');
    controls();
  }
  function request(owner, action, params = {}) {
    return rpc.call('browser.control', {session_id: owner.ctx.session_id, action, ...params},
      undefined, owner.controller.signal);
  }

  async function poll(owner) {
    if (!live(owner) || (owner.busy && !owner.pending) || owner.polling) return;
    owner.polling = true;
    const version = owner.version;
    let refresh = true;
    try {
      const params = owner.frameId ? {if_frame_id:owner.frameId} : {};
      if (desktop) params.native = true;
      if (owner.frameId && owner.still === 4 && owner.sharpened !== owner.frameId) params.lossless = true;
      const frame = await request(owner, 'frame', params);
      if (!live(owner) || owner.version !== version) return;
      const native = desktop && frame.active && !frame.blocked ? frame.native_view || null : null;
      if (desktop && desktop.view !== native) clearPreview('');
      const unchanged = owner.frameId && owner.frameId === frame.frame_id && owner.origin === frame.origin;
      const hasImage = !native && frame.active && !frame.blocked && (unchanged || frame.image_base64) && frame.width > 0 && frame.height > 0;
      const image = hasImage && frame.image_base64 && owner.lastImage !== frame.image_base64
        ? await decode(frame.image_base64, frame.image_format) : null;
      if (!live(owner) || owner.version !== version) return;
      owner.active = frame.active === true;
      owner.desktop = frame.desktop === true;
      owner.takeover = owner.active && frame.takeover === true;
      if (!owner.takeover || frame.origin !== owner.origin) {
        owner.compositionOrigin = null;
        text.value = ime.value = '';
      }
      if (owner.origin !== frame.origin) {
        owner.origin = frame.origin;
        syncOrigin();
      }
      node('state').textContent = owner.takeover ? '你在控制' : owner.active ? '模型在控制' : '未打开';
      node('state').dataset.state = frame.blocked ? 'warning' : owner.takeover ? 'takeover' : 'preview';
      if (native) {
        node('origin').textContent = frame.origin ?? '';
      } else if (hasImage) {
        if (image) {
          if (canvas.width !== image.naturalWidth) canvas.width = image.naturalWidth;
          if (canvas.height !== image.naturalHeight) canvas.height = image.naturalHeight;
          canvas.getContext('2d').drawImage(image, 0, 0);
          // Older plugins always return JPEG and have no frame ID.
          owner.lastImage = frame.frame_id ? null : frame.image_base64;
        }
        if (params.lossless && unchanged) owner.sharpened = frame.frame_id;
        owner.still = unchanged ? owner.still + 1 : 0;
        owner.frameId = frame.frame_id;
        owner.width = frame.width;
        owner.height = frame.height;
        canvas.hidden = surface.hidden = false;
        drawPointer(frame);
        node('origin').textContent = frame.origin ?? '';
      } else if (owner.active && frame.blocked) {
        node('state').textContent = owner.takeover ? '你在控制' : '访问受限';
        clearPreview('跨站跳转受限，请在地址栏打开目标网址');
        node('origin').textContent = frame.origin ?? '';
      } else {
        clearPreview(owner.active ? '正在获取画面…' : '未打开');
      }
      controls();
      desktop?.show(native);
    } catch (error) {
      if (!live(owner) || owner.version !== version) return;
      refresh = false;
      // A failed preview does not release the browser on the server. Keep
      // release and close available without accepting more blind input.
      clearPreview('已断开');
      node('state').textContent = owner.takeover ? '已接管 · 画面中断' : '已断开';
      node('state').dataset.state = 'warning';
      controls();
      showError(error);
    } finally {
      owner.polling = false;
      if (live(owner) && refresh && (!owner.busy || owner.pending)) {
        // Follow motion closely. Back off when stationary, and retain the
        // previous cadence for plugins without conditional frame delivery.
        const delay = owner.version !== version ? 0 : !owner.active ? 1200 : desktop?.view ? 350 : !owner.frameId ? 180
          : owner.pending || owner.still < 3 ? 40 : owner.still < 5 ? 100 : 240;
        owner.timer = clock.setTimeout(() => void poll(owner), delay);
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
    clock.clearTimeout(owner.timer);
    if (input) {
      owner.pending = [];
      owner.still = 0;
      // A continuous wheel gesture may keep the input queue nonempty.
      // Do not wait for that queue to drain before showing the result.
      if (!owner.polling) owner.timer = clock.setTimeout(() => void poll(owner), 40);
    } else owner.version++;
    message('');
    if (action === 'navigate' || action === 'takeover') {
      const preview = node('preview');
      // A newly opened page gains the input bar and possibly a second toolbar row.
      const bar = node('developer').offsetHeight + 6;
      const width = preview.clientWidth;
      const height = preview.clientHeight - (node('inputs').hidden ? bar : 0)
        - (node('actions').hidden && width < 480 ? bar : 0);
      if (width > 0 && height > 0) params = {...params, viewport:{width, height}};
    }
    controls();
    try {
      if (input) {
        // Serialize quick keystrokes and wheel events behind the active input.
        let next = {action,params};
        const origin = owner.origin;
        while (live(owner) && next && owner.takeover && !canvas.hidden && owner.origin === origin) {
          await request(owner, next.action, {origin, ...next.params});
          next = owner.pending.shift();
        }
      } else if (action !== 'frame') {
        const result = await request(owner, action, params);
        if (live(owner) && action === 'navigate') {
          owner.addressEdited = false;
          if (result?.origin) {
            owner.origin = result.origin;
            syncOrigin();
          }
        }
      }
      if (live(owner) && ['navigate','takeover','release','show','close'].includes(action)) {
        owner.active = action !== 'close';
        owner.takeover = owner.active && action !== 'release';
        if (owner.takeover) pointer.hidden = true;
        const resetStream = !desktop?.view && (action === 'release' || (action === 'takeover' && params?.viewport));
        if (action === 'navigate' || action === 'close' || resetStream) clearPreview('正在获取画面…');
      }
    } catch (error) {
      if (live(owner)) showError(error);
    } finally {
      if (live(owner)) {
        owner.pending = null;
        owner.busy = false;
        clock.clearTimeout(owner.timer);
        controls();
        await poll(owner);
      }
    }
  }

  function sync(visible) {
    tab.hidden = !state.authenticated || !state.capabilities.has('browser.control');
    if (controlContext && (tab.hidden || !current(state,controlContext))) {
      controlContext = null;
      if (resume) resume.hidden = true;
    }
    if (tab.hidden || !visible || doc.hidden || !activeSession(state)) {
      if (pane) reset();
      return;
    }
    if (live(pane)) return;
    reset();
    pane = {ctx:context(state), workspace:state.workspaceId, controller:new AbortController(), version:0, busy:false, still:0};
    controls();
    void poll(pane);
  }

  node('refresh').onclick = () => send('frame');
  node('control').onclick = () => send(pane?.takeover ? 'release' : 'takeover');
  node('show').onclick = () => send('show');
  node('close').onclick = () => send('close');
  node('open').onclick = () => {
    const url = previewUrl(address.value);
    if (!url) { message('请输入完整的 HTTP 或 HTTPS 地址，不能包含用户名或密码。'); return; }
    address.value = url;
    if (pane) pane.addressEdited = true;
    syncOrigin();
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
    if (!pane?.takeover || canvas.hidden) return;
    const point = mapPoint(event);
    ime.style.left = (100 * point.x / pane.width) + '%';
    ime.style.top = (100 * point.y / pane.height) + '%';
    ime.focus({preventScroll:true});
    return send('click', point);
  };
  canvas.addEventListener('wheel', event => {
    if (!pane?.takeover || event.ctrlKey) return;
    event.preventDefault();
    const unit = event.deltaMode === 1 ? 16 : event.deltaMode === 2 ? pane.height : 1;
    void send('scroll', {...mapPoint(event), delta_x:Math.round(event.deltaX * unit), delta_y:Math.round(event.deltaY * unit)});
  }, {passive:false});
  // Keep the composition local until the OS input method commits the text.
  ime.oncompositionstart = () => {
    if (pane && !ime.disabled) pane.compositionOrigin = pane.origin;
  };
  ime.oncompositionend = event => {
    ime.value = '';
    if (!pane?.compositionOrigin || pane.compositionOrigin !== pane.origin) return;
    pane.compositionOrigin = null;
    if (event.data && !ime.disabled) return send('type', {text:event.data});
  };
  ime.oninput = event => {
    if (event.isComposing) return;
    const value = ime.value;
    ime.value = '';
    if (value && !ime.disabled && !['insertCompositionText','insertFromComposition'].includes(event.inputType)) {
      return send('type', {text:value});
    }
  };
  canvas.onkeydown = ime.onkeydown = event => {
    if (!pane?.takeover || event.ctrlKey || event.altKey || event.metaKey || event.isComposing || event.keyCode === 229) return;
    if (event.key?.length === 1) {
      if (event.target === ime) return;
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
