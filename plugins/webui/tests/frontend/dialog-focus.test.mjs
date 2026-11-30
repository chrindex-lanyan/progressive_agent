import test from 'node:test';
import assert from 'node:assert/strict';
import {Node} from './fake-dom.mjs';
import {bindDialogFocusTrap,isImeComposition,tabbableControls} from '../../static/dialog-focus.mjs';

function fixture() {
  const doc = {activeElement: null, body: new Node('body'), defaultView: null};
  doc.activeElement = doc.body;
  const dialog = new Node('dialog');
  dialog.open = false;
  const controls = [];
  const make = (tag, attributes = {}) => {
    const node = new Node(tag);
    for (const [key, value] of Object.entries(attributes)) {
      if (['disabled', 'hidden', 'type', 'value'].includes(key)) node[key] = value;
      else node.setAttribute(key, value);
    }
    node.focus = () => { doc.activeElement = node; node.focused = true; };
    controls.push(node);
    return node;
  };
  dialog.querySelectorAll = () => controls.slice();
  dialog.removeEventListener = (type, handler) => {
    if (dialog.listeners?.[type] === handler) delete dialog.listeners[type];
  };
  dialog.showModal = () => { dialog.open = true; };
  dialog.close = () => { dialog.open = false; dialog.dispatch('close', {}); };
  return {doc, dialog, controls, make};
}

function tab({shift = false, composing = false, keyCode = 9, defaultPrevented = false} = {}) {
  return {key: 'Tab', shiftKey: shift, isComposing: composing, keyCode, defaultPrevented, prevented: 0,
    preventDefault() { this.prevented += 1; this.defaultPrevented = true; }};
}

test('tabbable controls follow document order and skip disabled, hidden and non-tabbable nodes', () => {
  const f = fixture();
  const first = f.make('button');
  const input = f.make('input', {type: 'text'});
  const link = f.make('a', {href: '/next'});
  const custom = f.make('div', {tabindex: '0'});
  f.make('button', {disabled: true});
  f.make('button', {hidden: true});
  f.make('button', {tabindex: '-1'});
  f.make('button', {'aria-hidden': 'true'});
  f.make('input', {type: 'hidden'});
  assert.deepEqual(tabbableControls(f.dialog, f.doc), [first, input, link, custom]);
});

test('positive tabindex is visited first and ties keep document order', () => {
  const f = fixture();
  const plain = f.make('button');
  const second = f.make('button', {tabindex: '2'});
  const first = f.make('button', {tabindex: '1'});
  assert.deepEqual(tabbableControls(f.dialog, f.doc), [first, second, plain]);
});

test('Tab on the last control wraps to the first and Shift+Tab on the first wraps to the last', () => {
  const f = fixture();
  const first = f.make('button'), middle = f.make('input'), last = f.make('button');
  const trap = bindDialogFocusTrap(f.dialog, {document: f.doc});
  assert.ok(trap);
  f.dialog.open = true;

  f.doc.activeElement = last;
  const forward = tab();
  f.dialog.dispatch('keydown', forward);
  assert.equal(forward.prevented, 1);
  assert.equal(f.doc.activeElement, first);

  const backward = tab({shift: true});
  f.dialog.dispatch('keydown', backward);
  assert.equal(backward.prevented, 1);
  assert.equal(f.doc.activeElement, last);

  f.doc.activeElement = middle;
  const inside = tab();
  f.dialog.dispatch('keydown', inside);
  assert.equal(inside.prevented, 0, 'the browser moves focus normally between the boundary controls');
  assert.equal(f.doc.activeElement, middle);
});

test('focus outside the dialog or on the dialog itself enters at the correct end', () => {
  const f = fixture();
  const first = f.make('button'), last = f.make('button');
  bindDialogFocusTrap(f.dialog, {document: f.doc});
  f.dialog.open = true;
  f.doc.activeElement = f.doc.body;
  f.dialog.dispatch('keydown', tab());
  assert.equal(f.doc.activeElement, first);
  f.doc.activeElement = f.doc.body;
  f.dialog.dispatch('keydown', tab({shift: true}));
  assert.equal(f.doc.activeElement, last);
});

test('an IME composition or already-handled keydown is never intercepted', () => {
  const f = fixture();
  const first = f.make('button'), last = f.make('button');
  bindDialogFocusTrap(f.dialog, {document: f.doc});
  f.dialog.open = true;
  f.doc.activeElement = last;

  const composing = tab({composing: true});
  f.dialog.dispatch('keydown', composing);
  assert.equal(composing.prevented, 0);
  assert.equal(f.doc.activeElement, last);

  const legacyComposition = tab({keyCode: 229});
  f.dialog.dispatch('keydown', legacyComposition);
  assert.equal(legacyComposition.prevented, 0);
  assert.equal(f.doc.activeElement, last);

  const consumed = tab({defaultPrevented: true});
  f.dialog.dispatch('keydown', consumed);
  assert.equal(consumed.prevented, 0);
  assert.equal(f.doc.activeElement, last);

  assert.equal(isImeComposition({isComposing: true}), true);
  assert.equal(isImeComposition({keyCode: 229}), true);
  assert.equal(isImeComposition({key: 'Tab'}), false);
});

test('a closed dialog keeps the browser default and an empty dialog keeps focus inside', () => {
  const f = fixture();
  const only = f.make('button');
  bindDialogFocusTrap(f.dialog, {document: f.doc});
  f.dialog.open = false;
  const closed = tab();
  f.dialog.dispatch('keydown', closed);
  assert.equal(closed.prevented, 0);

  f.dialog.open = true;
  f.doc.activeElement = f.doc.body;
  f.dialog.querySelectorAll = () => [];
  const empty = tab();
  f.dialog.dispatch('keydown', empty);
  assert.equal(empty.prevented, 1, 'focus must not leave a modal with no tabbable control');
  assert.equal(f.doc.activeElement, f.doc.body);
  assert.equal(only.focused, undefined);
});

test('closing the dialog returns focus to the control that opened it', () => {
  const f = fixture();
  const trigger = f.make('button'), inside = f.make('input');
  bindDialogFocusTrap(f.dialog, {document: f.doc, restoreFocus: true});
  f.doc.activeElement = trigger;
  f.dialog.showModal();
  assert.equal(f.dialog.open, true);
  f.doc.activeElement = inside;
  f.dialog.close();
  assert.equal(f.doc.activeElement, trigger);
});

test('an explicitly captured trigger survives a early blur of the opening control', () => {
  const f = fixture();
  const manage = f.make('button'), inside = f.make('input');
  const trap = bindDialogFocusTrap(f.dialog, {document: f.doc, restoreFocus: true});
  trap.captureTrigger(manage);
  f.doc.activeElement = f.doc.body;
  f.dialog.showModal();
  f.doc.activeElement = inside;
  f.dialog.close();
  assert.equal(f.doc.activeElement, manage);
});

test('a detached trigger falls back to the configured control', () => {
  const f = fixture();
  const trigger = f.make('button'), inside = f.make('input'), fallback = f.make('button');
  f.doc.getElementById = id => id === 'menu' ? fallback : null;
  bindDialogFocusTrap(f.dialog, {document: f.doc, restoreFocus: true, fallbackFocus: 'menu'});
  f.doc.activeElement = trigger;
  f.dialog.showModal();
  trigger.isConnected = false;
  f.doc.activeElement = inside;
  f.dialog.close();
  assert.equal(f.doc.activeElement, fallback);
});

test('restoreFocus is opt-in and dispose stops intercepting', () => {
  const f = fixture();
  const trigger = f.make('button'), inside = f.make('input'), last = f.make('button');
  const trap = bindDialogFocusTrap(f.dialog, {document: f.doc, restoreFocus: false});
  f.doc.activeElement = trigger;
  f.dialog.showModal();
  f.doc.activeElement = inside;
  f.dialog.close();
  assert.equal(f.doc.activeElement, inside, 'the owning dialog keeps its own focus policy');

  f.dialog.open = true;
  f.doc.activeElement = last;
  trap.dispose();
  const event = tab();
  f.dialog.dispatch('keydown', event);
  assert.equal(event.prevented, 0);
  assert.equal(f.doc.activeElement, last);
});

test('binding the same dialog twice does not stack handlers', () => {
  const f = fixture();
  const first = f.make('button'), last = f.make('button');
  const one = bindDialogFocusTrap(f.dialog, {document: f.doc});
  const two = bindDialogFocusTrap(f.dialog, {document: f.doc});
  assert.equal(one, two);
  f.dialog.open = true;
  f.doc.activeElement = last;
  const event = tab();
  f.dialog.dispatch('keydown', event);
  assert.equal(event.prevented, 1);
  assert.equal(f.doc.activeElement, first);
});
