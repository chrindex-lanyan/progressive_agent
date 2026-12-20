// Desktop shell window chrome bridge. The Tauri desktop shell disables native
// decorations on Linux (WebKitGTK) and Windows (WebView2) and exposes only a
// tiny fixed-action message handler for frameless window controls. Plain
// browsers never see the bridge and keep the platform titlebar.
const HANDLER_NAME = 'paDesktopWindow';
const DRAG_REGION = '[data-desktop-drag-region]';
const INTERACTIVE = 'button,a,input,select,textarea,label,summary,.login-card,.window-controls,[contenteditable],[role="button"],[role="menu"],[tabindex]';

export function desktopWindowHandler(win = globalThis.window) {
  const webkitHandler = win?.webkit?.messageHandlers?.[HANDLER_NAME];
  if (webkitHandler && typeof webkitHandler.postMessage === 'function') {
    return webkitHandler;
  }
  const webview2 = win?.chrome?.webview;
  if (
    webview2 &&
    typeof webview2.postMessage === 'function' &&
    win?.__PA_DESKTOP_WINDOW__ === true
  ) {
    return {
      postMessage(action) {
        webview2.postMessage(`${HANDLER_NAME}:${action}`);
      },
    };
  }
  return null;
}

export function installDesktopWindowChrome(doc = document, win = globalThis.window) {
  const handler = desktopWindowHandler(win);
  if (!handler) return null;
  const root = doc?.documentElement;
  if (!root) return null;
  root.dataset.desktopShell = 'true';
  const controls = doc.getElementById('window-controls');
  if (controls) controls.hidden = false;
  const send = action => {
    try { handler.postMessage(action); } catch { /* Window may be shutting down. */ }
  };
  const stop = event => event?.stopPropagation?.();
  const bindButton = (id, action) => {
    const button = doc.getElementById(id);
    if (!button) return;
    button.addEventListener('mousedown', stop);
    button.addEventListener('click', event => {
      event?.preventDefault?.();
      event?.stopPropagation?.();
      send(action);
    });
  };
  bindButton('window-minimize-btn', 'minimize');
  bindButton('window-maximize-btn', 'toggle-maximize');
  bindButton('window-close-btn', 'close');

  // Delegate window drag from any declarative [data-desktop-drag-region]
  // surface so every top header (sidebar, main chat, subagent observer,
  // inspector, and login backdrop) stays draggable regardless of DOM order.
  doc.addEventListener?.('mousedown', event => {
    if (event?.button !== 0) return;
    const rawTarget = event?.target;
    const element = typeof rawTarget?.closest === 'function' ? rawTarget : rawTarget?.parentElement;
    if (!element || typeof element.closest !== 'function') return;
    if (!element.closest(DRAG_REGION)) return;
    if (element.closest(INTERACTIVE)) return;
    event.preventDefault?.();
    if (event.detail === 2) send('toggle-maximize');
    else if (event.detail === 1 || event.detail === undefined) send('drag');
  });
  return {send};
}
