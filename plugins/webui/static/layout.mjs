// Local, non-sensitive view preferences for the docked side panes.
const LAYOUT_KEY = 'progressive-agent.layout.v1';
export const PANE_LIMITS = {
  sidebar: {min: 208, max: 480, defaultWidth: 280},
  inspector: {min: 280, max: 1280, defaultWidth: 360},
};
const MIN_CHAT_WIDTH = 400;
const SIDEBAR_MAX_RATIO = 0.45;
const INSPECTOR_MAX_RATIO = 0.72;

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
  let sidebarHandle = null;
  let inspectorHandle = null;

  const isSidebarVisible = () => {
    const el = root.getElementById?.('session-sidebar');
    return !!el && !el.hidden && !el.classList?.contains?.('collapsed');
  };

  const sidebarLimit = () => {
    const limits = PANE_LIMITS.sidebar;
    const width = available();
    return width > 0 ? Math.min(limits.max, Math.max(limits.min, Math.floor(width * SIDEBAR_MAX_RATIO))) : limits.max;
  };

  const effectiveSidebar = () =>
    normalizePaneWidth(layout.sidebar, {...PANE_LIMITS.sidebar, max: sidebarLimit()});

  const inspectorLimit = () => {
    const limits = PANE_LIMITS.inspector;
    const width = available();
    if (width <= 0) return limits.max;
    const sidebarWidth = isSidebarVisible() ? effectiveSidebar() : 0;
    const maxByRoom = Math.floor(width - sidebarWidth - MIN_CHAT_WIDTH);
    const maxByRatio = Math.floor(width * INSPECTOR_MAX_RATIO);
    return Math.min(limits.max, Math.max(limits.min, Math.min(maxByRoom, maxByRatio)));
  };

  const paneLimit = name => (name === 'inspector' ? inspectorLimit() : sidebarLimit());
  const effectiveWidth = name =>
    normalizePaneWidth(layout[name], {...PANE_LIMITS[name], max: paneLimit(name)});

  const syncHandle = (handle, name) => {
    if (!handle) return;
    const width = effectiveWidth(name);
    handle.setAttribute('aria-valuenow', String(width));
    handle.setAttribute('aria-valuemax', String(paneLimit(name)));
    handle.setAttribute('aria-valuetext', width + ' 像素');
  };

  const apply = () => {
    documentElement.style.setProperty('--sidebar-width', effectiveWidth('sidebar') + 'px');
    documentElement.style.setProperty('--inspector-width', effectiveWidth('inspector') + 'px');
    syncHandle(sidebarHandle, 'sidebar');
    syncHandle(inspectorHandle, 'inspector');
  };
  apply();

  function bind(handleId, name, side) {
    const handle = root.getElementById?.(handleId);
    if (!handle) return null;
    const limits = PANE_LIMITS[name];
    const direction = side === 'left' ? 1 : -1;
    let dragging = false, startX = 0, startWidth = 0, pointerId = null, moveRaf = 0, pendingWidth = null;
    const cancelMoveRaf = () => {
      if (moveRaf && typeof globalThis.cancelAnimationFrame === 'function') {
        globalThis.cancelAnimationFrame(moveRaf);
        moveRaf = 0;
      }
      pendingWidth = null;
    };

    const currentLimit = () => paneLimit(name);
    const commit = () => { try { bridge?.write(layout); } catch { /* Storage may be blocked. */ } };
    const setWidth = (value, {persist = false} = {}) => {
      layout = {...layout, [name]: normalizePaneWidth(value, {...limits, max: currentLimit()})};
      apply();
      if (persist) commit();
    };
    const end = (event, persist = true) => {
      if (!dragging) return;
      dragging = false;
      const finalWidth = pendingWidth;
      cancelMoveRaf();
      if (finalWidth !== null) {
        layout = {...layout, [name]: normalizePaneWidth(finalWidth, {...limits, max: currentLimit()})};
        apply();
      }
      root.body?.removeAttribute('data-resizing');
      handle.removeAttribute('data-dragging');
      try { handle.releasePointerCapture?.(pointerId ?? event?.pointerId); } catch { /* Capture may be gone. */ }
      if (persist) commit();
    };

    handle.setAttribute('aria-valuemin', String(limits.min));
    syncHandle(handle, name);
    handle.addEventListener('pointerdown', event => {
      if (event.button !== 0 || event.isPrimary === false) return;
      dragging = true;
      startX = event.clientX;
      startWidth = effectiveWidth(name);
      pointerId = event.pointerId;
      root.body?.setAttribute('data-resizing', 'true');
      handle.setAttribute('data-dragging', 'true');
      try { handle.setPointerCapture?.(event.pointerId); } catch { /* Use the handle listener below. */ }
      event.preventDefault?.();
    });
    handle.addEventListener('pointermove', event => {
      if (!dragging) return;
      const next = startWidth + direction * (event.clientX - startX);
      if (typeof globalThis.requestAnimationFrame !== 'function') {
        setWidth(next);
        return;
      }
      pendingWidth = next;
      if (!moveRaf) {
        moveRaf = globalThis.requestAnimationFrame(() => {
          moveRaf = 0;
          const target = pendingWidth;
          pendingWidth = null;
          if (target !== null) setWidth(target);
        });
      }
    });
    handle.addEventListener('pointerup', event => end(event));
    handle.addEventListener('pointercancel', event => end(event, false));
    handle.addEventListener('lostpointercapture', () => end(undefined, false));
    handle.addEventListener('dblclick', () => setWidth(limits.defaultWidth, {persist: true}));
    handle.addEventListener('keydown', event => {
      const step = event.shiftKey ? 64 : 16;
      if (event.key === 'ArrowLeft' || event.key === 'ArrowRight') {
        const delta = (event.key === 'ArrowLeft' ? -1 : 1) * direction * step;
        setWidth(effectiveWidth(name) + delta, {persist: true});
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

  sidebarHandle = bind('sidebar-resizer', 'sidebar', 'left');
  inspectorHandle = bind('inspector-resizer', 'inspector', 'right');
  apply();
  // The inspector is an overlay below 1150px; its handle follows visibility.
  const syncInspector = () => {
    if (inspectorHandle) inspectorHandle.hidden = !!root.getElementById?.('inspector')?.hidden;
    apply();
  };
  syncInspector();

  const onStorage = event => {
    if (event.key !== LAYOUT_KEY) return;
    layout = readLayout(bridge);
    apply();
  };
  view.addEventListener?.('storage', onStorage);
  view.addEventListener?.('resize', apply);

  return {layout: () => ({...layout}), syncInspector, syncLayout: apply};
}
