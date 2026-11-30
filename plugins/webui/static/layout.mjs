// Local, non-sensitive view preferences for the docked side panes.
const LAYOUT_KEY = 'progressive-agent.layout.v1';
export const PANE_LIMITS = {
  sidebar: {min: 208, max: 480, defaultWidth: 280},
  inspector: {min: 280, max: 640, defaultWidth: 360},
};

export function normalizePaneWidth(value, limits) {
  const numeric = typeof value === 'number' && Number.isFinite(value) ? Math.round(value) : NaN;
  if (!Number.isFinite(numeric)) return limits.defaultWidth;
  return Math.min(limits.max, Math.max(limits.min, numeric));
}

export function normalizeLayout(value) {
  const source = value && typeof value === 'object' ? value : {};
  return {
    version: 1,
    sidebar: normalizePaneWidth(source.sidebar, PANE_LIMITS.sidebar),
    inspector: normalizePaneWidth(source.inspector, PANE_LIMITS.inspector),
  };
}

function paneBridge() {
  try { return globalThis.__paPaneLayout; } catch { return null; }
}

export function readLayout(bridge = paneBridge()) {
  try { return normalizeLayout(bridge?.read() ?? null); } catch { return normalizeLayout(null); }
}

export function installPaneResizers({
  root = document,
  window: view = globalThis,
  bridge = paneBridge(),
  available = () => root.querySelector?.('.workspace')?.clientWidth || 0,
} = {}) {
  let layout = readLayout(bridge);
  const documentElement = root.documentElement;
  const apply = () => {
    documentElement.style.setProperty('--sidebar-width', layout.sidebar + 'px');
    documentElement.style.setProperty('--inspector-width', layout.inspector + 'px');
  };
  apply();

  const paneLimit = limits => {
    const width = available();
    // Keep at least half of the work area for the conversation.
    return width > 0 ? Math.min(limits.max, Math.max(limits.min, Math.floor(width * 0.45))) : limits.max;
  };

  function bind(handleId, name, side) {
    const handle = root.getElementById?.(handleId);
    if (!handle) return null;
    const limits = PANE_LIMITS[name];
    const direction = side === 'left' ? 1 : -1;
    let dragging = false, startX = 0, startWidth = 0, pointerId = null;

    const currentLimit = () => paneLimit(limits);
    const commit = () => { try { bridge?.write(layout); } catch { /* Storage may be blocked. */ } };
    const setWidth = (value, {persist = false} = {}) => {
      layout = {...layout, [name]: normalizePaneWidth(value, {...limits, max: currentLimit()})};
      apply();
      handle.setAttribute('aria-valuenow', String(layout[name]));
      handle.setAttribute('aria-valuemax', String(currentLimit()));
      handle.setAttribute('aria-valuetext', layout[name] + ' 像素');
      if (persist) commit();
    };
    const end = (event, persist = true) => {
      if (!dragging) return;
      dragging = false;
      root.body?.removeAttribute('data-resizing');
      handle.removeAttribute('data-dragging');
      try { handle.releasePointerCapture?.(pointerId ?? event?.pointerId); } catch { /* Capture may be gone. */ }
      if (persist) commit();
    };

    handle.setAttribute('aria-valuemin', String(limits.min));
    handle.setAttribute('aria-valuemax', String(currentLimit()));
    setWidth(layout[name]);
    handle.addEventListener('pointerdown', event => {
      if (event.button !== 0 || event.isPrimary === false) return;
      dragging = true;
      startX = event.clientX;
      startWidth = layout[name];
      pointerId = event.pointerId;
      root.body?.setAttribute('data-resizing', 'true');
      handle.setAttribute('data-dragging', 'true');
      try { handle.setPointerCapture?.(event.pointerId); } catch { /* Use the handle listener below. */ }
      event.preventDefault?.();
    });
    handle.addEventListener('pointermove', event => {
      if (!dragging) return;
      setWidth(startWidth + direction * (event.clientX - startX));
    });
    handle.addEventListener('pointerup', event => end(event));
    handle.addEventListener('pointercancel', event => end(event, false));
    handle.addEventListener('lostpointercapture', () => end(undefined, false));
    handle.addEventListener('dblclick', () => setWidth(limits.defaultWidth, {persist: true}));
    handle.addEventListener('keydown', event => {
      const step = event.shiftKey ? 64 : 16;
      if (event.key === 'ArrowLeft' || event.key === 'ArrowRight') {
        const delta = (event.key === 'ArrowLeft' ? -1 : 1) * direction * step;
        setWidth(layout[name] + delta, {persist: true});
      } else if (event.key === 'Home') {
        setWidth(limits.min, {persist: true});
      } else if (event.key === 'End') {
        setWidth(currentLimit(), {persist: true});
      } else {
        return;
      }
      event.preventDefault?.();
    });
    return handle;
  }

  const sidebarHandle = bind('sidebar-resizer', 'sidebar', 'left');
  const inspectorHandle = bind('inspector-resizer', 'inspector', 'right');
  // The inspector is an overlay below 1150px; its handle follows visibility.
  const syncInspector = () => {
    if (inspectorHandle) inspectorHandle.hidden = !!root.getElementById?.('inspector')?.hidden;
  };
  syncInspector();

  const onStorage = event => {
    if (event.key !== LAYOUT_KEY) return;
    layout = readLayout(bridge);
    apply();
    for (const [handle, name] of [[sidebarHandle, 'sidebar'], [inspectorHandle, 'inspector']]) {
      handle?.setAttribute('aria-valuenow', String(layout[name]));
      handle?.setAttribute('aria-valuetext', layout[name] + ' 像素');
    }
  };
  view.addEventListener?.('storage', onStorage);
  view.addEventListener?.('resize', () => {
    sidebarHandle?.setAttribute('aria-valuemax', String(paneLimit(PANE_LIMITS.sidebar)));
    inspectorHandle?.setAttribute('aria-valuemax', String(paneLimit(PANE_LIMITS.inspector)));
  });

  return {layout: () => ({...layout}), syncInspector};
}
