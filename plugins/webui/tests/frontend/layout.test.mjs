import assert from 'node:assert/strict';
import test from 'node:test';
import {installPaneResizers, normalizeLayout, normalizePaneWidth, PANE_LIMITS, readLayout} from '../../static/layout.mjs';

function node(id = '') {
  const classes = new Set();
  return {
    id, hidden: false, attributes: new Map(), listeners: new Map(),
    classList: {
      add(name) { classes.add(name); },
      remove(name) { classes.delete(name); },
      toggle(name, force) { if (force === undefined ? !classes.has(name) : force) classes.add(name); else classes.delete(name); },
      contains(name) { return classes.has(name); },
    },
    setAttribute(name, value) { this.attributes.set(name, String(value)); },
    removeAttribute(name) { this.attributes.delete(name); },
    addEventListener(name, handler) { this.listeners.set(name, handler); },
    dispatch(name, event = {}) { this.listeners.get(name)?.(event); },
    setPointerCapture() {}, releasePointerCapture() {},
  };
}

function fixture(stored = null, {workspaceWidth = 1000, includeSidebar = false} = {}) {
  const elements = new Map();
  const ids = ['sidebar-resizer', 'inspector-resizer', 'inspector', 'inspector-toggle', 'inspector-close'];
  if (includeSidebar) ids.push('session-sidebar');
  for (const id of ids) {
    elements.set(id, node(id));
  }
  elements.get('inspector').hidden = true;
  const styles = new Map();
  const storage = {
    value: stored, writes: [],
    read() { return this.value ? JSON.parse(this.value) : null; },
    write(value) { this.value = JSON.stringify(value); this.writes.push(this.value); },
  };
  let currentWidth = workspaceWidth;
  const windowListeners = new Map();
  const document = {
    documentElement: {style: {setProperty(name, value) { styles.set(name, value); }}},
    body: {attributes: new Map(), setAttribute(name, value) { this.attributes.set(name, String(value)); }, removeAttribute(name) { this.attributes.delete(name); }},
    querySelector: () => ({clientWidth: currentWidth}),
    getElementById: id => elements.get(id) ?? null,
  };
  const view = {addEventListener(name, handler) { windowListeners.set(name, handler); }};
  const resizers = installPaneResizers({root: document, window: view, bridge: storage});
  return {
    elements, styles, storage, resizers, windowListeners,
    setWorkspaceWidth(width) { currentWidth = width; },
  };
}

test('pane widths clamp to their bounds and invalid layouts fall back', () => {
  assert.equal(normalizePaneWidth(300, PANE_LIMITS.sidebar), 300);
  assert.equal(normalizePaneWidth(1, PANE_LIMITS.sidebar), 208);
  assert.equal(normalizePaneWidth(9999, PANE_LIMITS.sidebar), 480);
  assert.equal(normalizePaneWidth('300', PANE_LIMITS.sidebar), PANE_LIMITS.sidebar.defaultWidth);
  assert.equal(normalizePaneWidth(1100, PANE_LIMITS.inspector), 1100);
  assert.equal(normalizePaneWidth(9999, PANE_LIMITS.inspector), 1280);
  assert.deepEqual(normalizeLayout(null), {version: 1, sidebar: 280, inspector: 360});
  assert.deepEqual(normalizeLayout({sidebar: 999, inspector: 'x'}), {version: 1, sidebar: 480, inspector: 360});
  const blocked = {read() { throw new Error('blocked'); }};
  assert.deepEqual(readLayout(blocked), {version: 1, sidebar: 280, inspector: 360});
});

test('separators drag, resize from the keyboard and persist only stable widths', () => {
  const f = fixture(JSON.stringify({version: 1, sidebar: 320, inspector: 420}));
  assert.equal(f.styles.get('--sidebar-width'), '320px');
  assert.equal(f.styles.get('--inspector-width'), '420px');
  assert.equal(f.elements.get('inspector-resizer').hidden, true);

  const left = f.elements.get('sidebar-resizer');
  left.dispatch('pointerdown', {button: 0, isPrimary: true, clientX: 100, pointerId: 1, preventDefault() {}});
  left.dispatch('pointermove', {clientX: 140});
  assert.equal(f.styles.get('--sidebar-width'), '360px');
  assert.equal(f.storage.writes.length, 0, 'dragging must not write every frame');
  left.dispatch('pointerup', {pointerId: 1});
  assert.equal(JSON.parse(f.storage.writes.at(-1)).sidebar, 360);

  const right = f.elements.get('inspector-resizer');
  right.dispatch('keydown', {key: 'ArrowLeft', shiftKey: false, preventDefault() {}});
  assert.equal(f.styles.get('--inspector-width'), '436px');
  right.dispatch('keydown', {key: 'End', preventDefault() {}});
  assert.equal(f.styles.get('--inspector-width'), '600px', 'keyboard maximum leaves room for the conversation');
  right.dispatch('keydown', {key: 'Home', preventDefault() {}});
  assert.equal(f.styles.get('--inspector-width'), '280px');
  right.dispatch('dblclick', {});
  assert.equal(f.styles.get('--inspector-width'), '360px');

  f.elements.get('inspector').hidden = false;
  f.resizers.syncInspector();
  assert.equal(right.hidden, false);
});

test('wide viewports allow expanding the right file editor while protecting chat width', () => {
  const f = fixture(JSON.stringify({version: 1, sidebar: 280, inspector: 400}), {
    workspaceWidth: 1920,
    includeSidebar: true,
  });
  const right = f.elements.get('inspector-resizer');

  // With 280px sidebar open on 1920px viewport, inspector reaches 1920 - 280 - 400 = 1240px.
  right.dispatch('keydown', {key: 'End', preventDefault() {}});
  assert.equal(f.styles.get('--inspector-width'), '1240px');
  assert.equal(right.attributes.get('aria-valuemax'), '1240');

  // Collapsing the left sidebar unlocks the full 1280px inspector cap.
  f.elements.get('session-sidebar').classList.add('collapsed');
  f.resizers.syncLayout();
  assert.equal(right.attributes.get('aria-valuemax'), '1280');
  right.dispatch('keydown', {key: 'End', preventDefault() {}});
  assert.equal(f.styles.get('--inspector-width'), '1280px');
  assert.equal(JSON.parse(f.storage.writes.at(-1)).inspector, 1280);

  // Re-opening sidebar or narrowing the window clamps rendered width without losing preference.
  f.elements.get('session-sidebar').classList.remove('collapsed');
  f.resizers.syncLayout();
  assert.equal(f.styles.get('--inspector-width'), '1240px');
  assert.equal(f.resizers.layout().inspector, 1280);

  f.setWorkspaceWidth(1300);
  f.windowListeners.get('resize')();
  assert.equal(f.styles.get('--inspector-width'), '620px');
  assert.equal(right.attributes.get('aria-valuenow'), '620');
  assert.equal(f.resizers.layout().inspector, 1280);

  // Dragging from a viewport-clamped state starts from the rendered width with no jump.
  right.dispatch('pointerdown', {button: 0, isPrimary: true, clientX: 680, pointerId: 2, preventDefault() {}});
  right.dispatch('pointermove', {clientX: 730});
  assert.equal(f.styles.get('--inspector-width'), '570px');
  right.dispatch('pointerup', {pointerId: 2});
  assert.equal(JSON.parse(f.storage.writes.at(-1)).inspector, 570);

  // Widening back applies the newly saved width and raises aria-valuemax.
  f.setWorkspaceWidth(1920);
  f.windowListeners.get('resize')();
  assert.equal(f.styles.get('--inspector-width'), '570px');
  assert.equal(right.attributes.get('aria-valuemax'), '1240');
});

test('cross-tab layout changes apply only for the layout key', () => {
  const f = fixture(JSON.stringify({version: 1, sidebar: 250, inspector: 330}));
  f.storage.value = JSON.stringify({version: 1, sidebar: 400, inspector: 500});
  f.windowListeners.get('storage')({key: 'progressive-agent.theme'});
  assert.equal(f.styles.get('--sidebar-width'), '250px');
  f.windowListeners.get('storage')({key: 'progressive-agent.layout.v1'});
  assert.equal(f.styles.get('--sidebar-width'), '400px');
  assert.equal(f.styles.get('--inspector-width'), '500px');
});
