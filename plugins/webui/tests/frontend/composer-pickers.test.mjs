import test from 'node:test';
import assert from 'node:assert/strict';
import {createComposerPickers, thinkingToneForOption} from '../../static/composer-pickers.mjs';

class FakeNode {
  constructor(tag, id = '') {
    this.tagName = tag.toUpperCase();
    this.id = id;
    this.nodeType = tag === '#text' ? 3 : 1;
    this.childNodes = [];
    this.dataset = {};
    this.attributes = {};
    this.style = {};
    this.className = '';
    this.value = '';
    this._text = '';
    this.hidden = false;
    this.disabled = false;
    this.listeners = new Map();
    this.focused = false;
    this.parentNode = null;
  }
  set textContent(value) {
    this._text = String(value);
    this.childNodes = [];
  }
  get textContent() {
    return this._text + this.childNodes.map(child => child.textContent ?? '').join('');
  }
  get children() {
    return this.childNodes;
  }
  append(...nodes) {
    for (const child of nodes) {
      child.parentNode = this;
      this.childNodes.push(child);
    }
  }
  replaceChildren(...nodes) {
    this.childNodes = [...nodes];
    for (const child of nodes) child.parentNode = this;
  }
  contains(node) {
    return node === this || this.childNodes.some(child => child.contains?.(node));
  }
  addEventListener(type, handler) {
    if (!this.listeners.has(type)) this.listeners.set(type, []);
    this.listeners.get(type).push(handler);
  }
  dispatch(type, event = {}) {
    const eventObj = {
      preventDefault() {},
      stopPropagation() { eventObj._stopped = true; },
      ...event,
      target: event.target ?? this,
    };
    let last;
    let current = this;
    while (current && !eventObj._stopped) {
      eventObj.currentTarget = current;
      for (const handler of [...(current.listeners.get(type) ?? [])]) last = handler(eventObj);
      if (event.bubbles === false) break;
      current = current.parentNode;
    }
    return last;
  }
  setAttribute(name, value) {
    this.attributes[name] = String(value);
  }
  getAttribute(name) {
    return this.attributes[name] ?? null;
  }
  focus() {
    this.focused = true;
  }
}

const descendants = node => [node, ...node.childNodes.flatMap(descendants)];

function node(tag, id = '') {
  return new FakeNode(tag, id);
}

function option(label, value, disabled = false) {
  const item = node('option');
  item.value = value;
  item.textContent = label;
  item.disabled = disabled;
  return item;
}

function group(label, options) {
  const item = node('optgroup');
  item.label = label;
  item.append(...options);
  return item;
}

function fixture() {
  const nodes = new Map();
  const byId = id => {
    if (!nodes.has(id)) nodes.set(id, node('div', id));
    return nodes.get(id);
  };
  const make = (tag, id) => {
    const item = node(tag, id);
    nodes.set(id, item);
    return item;
  };
  const permission = make('select', 'composer-permission-mode');
  permission.append(
    option('工作区只读', 'read-only'),
    option('工作区内修改', 'workspace-write'),
    option('完全权限（本地）', 'danger-full-access'),
  );
  permission.value = 'workspace-write';
  byId('composer-permission-trigger');
  byId('composer-permission-trigger-value');
  byId('composer-permission-menu').hidden = true;
  byId('composer-permission-picker');
  byId('composer-permission').hidden = false;

  const model = make('select', 'composer-model-select');
  model.append(
    group('Provider A', [
      option('Model One', 'pa\0one'),
      option('Model Two', 'pa\0two'),
    ]),
    group('Provider B', [option('Model Three', 'pb\0three')]),
  );
  model.value = 'pa\0one';
  byId('composer-model-trigger');
  byId('failure-model');
  byId('composer-model-trigger-value');
  byId('composer-model-menu').hidden = true;
  byId('composer-model-picker');
  byId('composer-model-bar').hidden = false;

  const thinking = make('select', 'composer-thinking-select');
  thinking.append(
    option('默认', ''),
    option('低', 'low'),
    option('高', 'high'),
  );
  thinking.value = 'low';
  byId('composer-thinking-control').hidden = true;
  byId('composer-thinking-trigger');
  byId('composer-thinking-value');
  byId('composer-thinking-popover').hidden = true;
  byId('composer-thinking-popover-value');
  byId('composer-thinking-min');
  byId('composer-thinking-max');
  const slider = make('input', 'composer-thinking-slider');
  slider.value = '0';
  byId('composer-thinking-fill');
  byId('composer-thinking-stops');
  byId('composer-thinking-thumb');

  const listeners = new Map();
  const doc = {
    getElementById: id => nodes.get(id) ?? null,
    createElement: tag => node(tag),
    addEventListener(type, handler) {
      if (!listeners.has(type)) listeners.set(type, []);
      listeners.get(type).push(handler);
    },
    click(target) {
      for (const handler of listeners.get('click') ?? []) handler({target});
    },
    keydown(event) {
      for (const handler of listeners.get('keydown') ?? []) handler(event);
    },
  };
  const changes = [];
  permission.onchange = () => changes.push(['permission', permission.value]);
  model.onchange = () => changes.push(['model', model.value]);
  thinking.onchange = () => changes.push(['thinking', thinking.value]);
  const pickers = createComposerPickers(doc);
  pickers.sync();
  return {doc, nodes, pickers, changes, permission, model, thinking, slider};
}

const click = node => node.dispatch('click', {preventDefault() {}});
const keydown = (node, key) => node.dispatch('keydown', {key, target: node, preventDefault() {}, stopPropagation() {}});

test('permission picker projects committed state, hints, danger mode and change events', () => {
  const f = fixture();
  const trigger = f.nodes.get('composer-permission-trigger');
  const menu = f.nodes.get('composer-permission-menu');
  assert.equal(f.nodes.get('composer-permission-trigger-value').textContent, '工作区内修改');
  assert.equal(trigger.disabled, false);
  assert.equal(trigger.dataset.mode, 'workspace-write');
  click(trigger);
  assert.equal(menu.hidden, false);
  assert.equal(trigger.getAttribute('aria-expanded'), 'true');
  const options = descendants(menu).filter(item => item.dataset?.value !== undefined);
  assert.equal(options.length, 3);
  assert.match(options[0].textContent, /只读取工作区内容/);
  assert.equal(options.find(item => item.dataset.value === 'danger-full-access').dataset.danger, 'true');
  assert.equal(options.find(item => item.dataset.value === 'workspace-write').getAttribute('aria-selected'), 'true');
  click(options.find(item => item.dataset.value === 'danger-full-access'));
  assert.equal(f.permission.value, 'danger-full-access');
  assert.deepEqual(f.changes, [['permission', 'danger-full-access']]);
  assert.equal(trigger.dataset.mode, 'danger-full-access');
  assert.equal(menu.hidden, true);
  assert.equal(f.nodes.get('composer-permission-trigger-value').textContent, '完全权限（本地）');
});

test('failure shortcut opens the model picker through the bubbling click and shares its disabled state', () => {
  const f = fixture();
  const shortcut = f.nodes.get('failure-model');
  const menu = f.nodes.get('composer-model-menu');
  click(shortcut);
  f.doc.click(shortcut);
  assert.equal(menu.hidden, false);
  assert.equal(shortcut.getAttribute('aria-expanded'), 'true');
  f.doc.click(f.nodes.get('composer-permission-trigger'));
  assert.equal(menu.hidden, true);
  assert.equal(shortcut.getAttribute('aria-expanded'), 'false');
  f.model.disabled = true;
  f.pickers.sync();
  click(shortcut);
  assert.equal(menu.hidden, true);
});

test('model picker builds provider groups, supports keyboard/outside close and disabled state', () => {
  const f = fixture();
  const trigger = f.nodes.get('composer-model-trigger');
  const menu = f.nodes.get('composer-model-menu');
  assert.equal(f.nodes.get('composer-model-trigger-value').textContent, 'Model One');
  keydown(trigger, 'ArrowDown');
  assert.equal(menu.hidden, false);
  assert.deepEqual(
    descendants(menu).filter(item => item.className === 'composer-picker-group-label').map(item => item.textContent),
    ['Provider A', 'Provider B'],
  );
  const options = descendants(menu).filter(item => item.dataset?.value !== undefined);
  assert.equal(options.length, 3);
  keydown(options[0], 'ArrowDown');
  assert.equal(options[1].focused, true);
  click(options[2]);
  assert.equal(f.model.value, 'pb\0three');
  assert.deepEqual(f.changes, [['model', 'pb\0three']]);
  assert.equal(trigger.dataset.value, 'pb\0three');
  assert.equal(f.nodes.get('composer-model-trigger-value').textContent, 'Model Three');
  click(trigger);
  assert.equal(menu.hidden, false);
  f.doc.click(f.nodes.get('composer-permission-trigger'));
  assert.equal(menu.hidden, true, 'outside click closes the open menu');
  keydown(trigger, 'ArrowUp');
  assert.equal(menu.hidden, false);
  keydown(menu, 'Escape');
  assert.equal(menu.hidden, true);
  f.model.disabled = true;
  f.pickers.sync();
  assert.equal(trigger.disabled, true);
  click(trigger);
  assert.equal(menu.hidden, true);
});

test('thinking control opens a floating discrete slider that previews and commits on change', () => {
  const f = fixture();
  const control = f.nodes.get('composer-thinking-control');
  const trigger = f.nodes.get('composer-thinking-trigger');
  const popover = f.nodes.get('composer-thinking-popover');
  const label = f.nodes.get('composer-thinking-value');
  const popoverValue = f.nodes.get('composer-thinking-popover-value');
  const slider = f.slider;
  const fill = f.nodes.get('composer-thinking-fill');
  const stops = f.nodes.get('composer-thinking-stops');
  const thumb = f.nodes.get('composer-thinking-thumb');
  assert.equal(control.hidden, false);
  assert.equal(popover.hidden, true, 'slider stays collapsed by default');
  assert.equal(trigger.getAttribute('aria-expanded'), 'false');
  assert.equal(trigger.disabled, false);
  assert.equal(slider.disabled, false);
  assert.equal(slider.max, '2');
  assert.equal(slider.value, '1');
  assert.equal(label.textContent, '低');
  assert.equal(popoverValue.textContent, '低');
  assert.equal(f.nodes.get('composer-thinking-min').textContent, '默认');
  assert.equal(f.nodes.get('composer-thinking-max').textContent, '高');
  assert.equal(fill.dataset.progress, '0.5');
  assert.equal(thumb.dataset.progress, '0.5');
  assert.match(thumb.style.left, /0\.5/);
  assert.equal(stops.childNodes.length, 3);
  assert.deepEqual(stops.childNodes.map(item => item.dataset.filled), ['true', 'true', 'false']);
  click(trigger);
  assert.equal(popover.hidden, false);
  assert.equal(trigger.getAttribute('aria-expanded'), 'true');
  assert.equal(slider.focused, true);
  slider.value = '2';
  slider.dispatch('input');
  assert.equal(label.textContent, '高');
  assert.equal(popoverValue.textContent, '高');
  assert.equal(fill.dataset.progress, '1');
  assert.equal(thumb.dataset.progress, '1');
  assert.deepEqual(f.changes, [], 'dragging previews without saving every input event');
  slider.dispatch('change');
  assert.equal(f.thinking.value, 'high');
  assert.deepEqual(f.changes, [['thinking', 'high']]);
  assert.equal(slider.getAttribute('aria-valuetext'), '高');
  assert.equal(popover.hidden, false, 'slider popover stays open after committing');
  f.doc.click(f.nodes.get('composer-permission-trigger'));
  assert.equal(popover.hidden, true, 'outside click closes the slider popover');
  assert.equal(trigger.getAttribute('aria-expanded'), 'false');
  keydown(trigger, 'ArrowDown');
  assert.equal(popover.hidden, false);
  keydown(popover, 'Escape');
  assert.equal(popover.hidden, true);
  assert.equal(trigger.focused, true);
  click(trigger);
  click(trigger);
  assert.equal(popover.hidden, true, 'trigger toggles the popover closed');
  f.thinking.value = '';
  f.pickers.sync();
  assert.equal(slider.value, '0');
  assert.equal(label.textContent, '默认');
  assert.equal(fill.dataset.progress, '0');
  f.thinking.disabled = true;
  f.pickers.sync();
  assert.equal(control.hidden, false);
  assert.equal(control.dataset.disabled, 'true');
  assert.equal(trigger.disabled, true);
  assert.equal(slider.disabled, true);
  assert.equal(popover.hidden, true);
  f.thinking.hidden = true;
  f.pickers.sync();
  assert.equal(control.hidden, true);
});

test('permission choice closes and restores focus before dispatching change', () => {
  const f = fixture();
  const trigger = f.nodes.get('composer-permission-trigger');
  const menu = f.nodes.get('composer-permission-menu');
  let hiddenAtChange = null;
  let focusedAtChange = null;
  f.permission.onchange = () => {
    hiddenAtChange = menu.hidden;
    focusedAtChange = trigger.focused;
  };
  click(trigger);
  const option = descendants(menu).find(item => item.dataset?.value === 'read-only');
  click(option);
  assert.equal(hiddenAtChange, true, 'the menu is already closed when change handlers re-render');
  assert.equal(focusedAtChange, true, 'focus returns to the trigger before the source can be disabled');
  assert.equal(trigger.focused, true);
});

test('open picker menus refit on resize and on sync without rebuilding options', () => {
  const f = fixture();
  const trigger = f.nodes.get('composer-model-trigger');
  const menu = f.nodes.get('composer-model-menu');
  f.doc.defaultView = {innerWidth: 320};
  let rect = {left: 280, right: 480, width: 200};
  menu.getBoundingClientRect = () => rect;
  click(trigger);
  assert.equal(menu.style.transform, 'translateX(-168px)');
  rect = {left: 40, right: 240, width: 200};
  f.pickers.refit();
  assert.equal(menu.style.transform, '');
  rect = {left: 280, right: 480, width: 200};
  f.pickers.sync();
  assert.equal(menu.style.transform, 'translateX(-168px)');
});

test('thinking slider drag back to starting stop resets preview on release/close and Escape closes at document level', () => {
  const f = fixture();
  const trigger = f.nodes.get('composer-thinking-trigger');
  const popover = f.nodes.get('composer-thinking-popover');
  const slider = f.nodes.get('composer-thinking-slider');
  click(trigger);
  assert.equal(popover.hidden, false);
  assert.equal(slider.value, '1');

  // Drag away to stop 2 then back to starting stop 1 without firing change.
  slider.value = '2';
  slider.dispatch('input');
  slider.value = '1';
  slider.dispatch('input');
  slider.dispatch('pointerup');

  // Subsequent external change from Inspector/server must sync instead of staying frozen on preview=1.
  f.thinking.value = 'high';
  f.pickers.sync();
  assert.equal(slider.value, '2');

  // Document-level Escape closes open picker even if focus moved outside trigger/popover.
  let prevented = false, stopped = false;
  f.doc.keydown({
    key: 'Escape',
    preventDefault() { prevented = true; },
    stopImmediatePropagation() { stopped = true; },
  });
  assert.equal(prevented, true);
  assert.equal(stopped, true);
  assert.equal(popover.hidden, true);
});

test('thinking slider maps every stellar-spectrum level onto control, fill, thumb and stops', () => {
  const cases = [
    ['', '默认', 'default'],
    ['none', '关闭', 'none'],
    ['low', '低', 'low'],
    ['middle', '中', 'medium'],
    ['medium', '中', 'medium'],
    ['high', '高', 'high'],
    ['xhigh', '很高', 'xhigh'],
    ['max', '最高', 'max'],
    ['ultra', '极高', 'ultra'],
  ];
  for (const [value, label, expected] of cases) {
    assert.equal(thinkingToneForOption({value, label}), expected, `${value} -> ${expected}`);
  }

  const f = fixture();
  const levelOptions = [
    ['', '默认'],
    ['none', '关闭'],
    ['low', '低'],
    ['medium', '中'],
    ['high', '高'],
    ['xhigh', '很高'],
    ['max', '最高'],
    ['ultra', '极高'],
  ].map(([value, label]) => {
    const o = node('option');
    o.value = value;
    o.textContent = label;
    return o;
  });
  f.thinking.replaceChildren(...levelOptions);
  f.thinking.value = '';
  f.pickers.sync();

  const control = f.nodes.get('composer-thinking-control');
  const popover = f.nodes.get('composer-thinking-popover');
  const fill = f.nodes.get('composer-thinking-fill');
  const thumb = f.nodes.get('composer-thinking-thumb');
  const stops = f.nodes.get('composer-thinking-stops');
  assert.deepEqual(
    stops.childNodes.map(dot => dot.dataset.tone),
    ['default', 'none', 'low', 'medium', 'high', 'xhigh', 'max', 'ultra'],
  );
  assert.equal(control.dataset.tone, 'default');
  assert.equal(fill.dataset.tone, 'default');
  assert.match(fill.style.width, /\* 0\)$/, 'default leaves the track uncolored without forcing full-bar fill');

  const expectedTones = ['default', 'none', 'low', 'medium', 'high', 'xhigh', 'max', 'ultra'];
  for (let i = 1; i < expectedTones.length; i++) {
    f.slider.value = String(i);
    f.slider.dispatch('input');
    assert.equal(control.dataset.tone, expectedTones[i]);
    assert.equal(popover.dataset.tone, expectedTones[i]);
    assert.equal(fill.dataset.tone, expectedTones[i]);
    assert.equal(thumb.dataset.tone, expectedTones[i]);
    assert.equal(stops.childNodes[i].dataset.active, 'true');
  }
});
