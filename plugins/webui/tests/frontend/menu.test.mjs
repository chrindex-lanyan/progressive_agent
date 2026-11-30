import test from 'node:test';
import assert from 'node:assert/strict';
import {createAppMenu} from '../../static/views/settings.mjs';
import {Node} from './fake-dom.mjs';

function fixture(t) {
  const nodes = new Map();
  const node = id => {
    if (!nodes.has(id)) {
      const created = new Node('div');
      Object.assign(created, {hidden: false, value: '', disabled: false});
      nodes.set(id, created);
    }
    return nodes.get(id);
  };
  const root = new Node('div');
  const button = node('app-menu-btn');
  const menu = node('app-menu');
  const settings = node('settings-btn');
  const reconnect = node('reconnect-btn');
  const logout = node('logout-btn');
  menu.append(settings, reconnect, logout);
  root.append(button, menu);
  const listeners = {click: [], keydown: []};
  const original = Object.getOwnPropertyDescriptor(globalThis, 'document');
  Object.defineProperty(globalThis, 'document', {configurable: true, value: {
    getElementById: id => id === 'app-menu-root' ? root : node(id),
    addEventListener(type, handler) { (listeners[type] ??= []).push(handler); },
  }});
  t.after(() => {
    if (original) Object.defineProperty(globalThis, 'document', original);
    else delete globalThis.document;
  });
  const calls = [];
  const controller = createAppMenu({
    onSettings: () => calls.push('settings'),
    onReconnect: () => calls.push('reconnect'),
    onLogout: () => calls.push('logout'),
  }).bind();
  return {nodes, root, button, menu, settings, reconnect, logout, listeners, controller, calls};
}

test('workbench menu opens, closes on item, outside click and Escape', t => {
  const f = fixture(t);
  assert.equal(f.menu.hidden, true);
  assert.equal(f.button.getAttribute('aria-expanded'), 'false');
  f.button.onclick({stopPropagation() {}});
  assert.equal(f.menu.hidden, false);
  assert.equal(f.button.getAttribute('aria-expanded'), 'true');
  f.settings.onclick();
  assert.deepEqual(f.calls, ['settings']);
  assert.equal(f.menu.hidden, true);
  assert.equal(f.button.getAttribute('aria-expanded'), 'false');

  f.button.onclick({stopPropagation() {}});
  f.listeners.click.at(-1)({target: new Node('div')});
  assert.equal(f.menu.hidden, true);

  f.button.onclick({stopPropagation() {}});
  const event = {key: 'Escape', preventDefault() { this.prevented = true; }, stopImmediatePropagation() { this.stopped = true; }};
  f.listeners.keydown.at(-1)(event);
  assert.equal(f.menu.hidden, true);
  assert.equal(event.prevented, true);
  assert.equal(event.stopped, true);

  f.reconnect.onclick();
  f.logout.onclick();
  assert.deepEqual(f.calls, ['settings', 'reconnect', 'logout']);
});
