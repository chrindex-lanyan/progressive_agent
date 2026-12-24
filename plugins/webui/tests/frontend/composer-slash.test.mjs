import test from 'node:test';
import assert from 'node:assert/strict';
import {createComposerSlash, parseSlashInput, SLASH_COMMANDS} from '../../static/composer-slash.mjs';

class FakeNode {
  constructor(tag, id = '') {
    this.tagName = tag.toUpperCase();
    this.id = id;
    this.childNodes = [];
    this.attributes = {};
    this.className = '';
    this.value = '';
    this._text = '';
    this.hidden = false;
    this.disabled = false;
    this.selectionStart = null;
    this.selectionEnd = null;
    this.listeners = new Map();
    this.focused = false;
    this.parentNode = null;
  }
  set textContent(value) {
    this._text = String(value);
    this.childNodes = [];
  }
  get textContent() {
    return this._text + this.childNodes.map(c => c.textContent ?? '').join('');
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
    return node === this || this.childNodes.some(c => c.contains?.(node));
  }
  addEventListener(type, fn) {
    if (!this.listeners.has(type)) this.listeners.set(type, []);
    this.listeners.get(type).push(fn);
  }
  dispatch(type, event = {}) {
    const ev = {
      defaultPrevented: false,
      preventDefault() { this.defaultPrevented = true; },
      ...event,
      target: event.target ?? this,
    };
    for (const fn of [...(this.listeners.get(type) ?? [])]) fn(ev);
    return ev;
  }
  setAttribute(name, value) { this.attributes[name] = String(value); }
  getAttribute(name) { return this.attributes[name] ?? null; }
  removeAttribute(name) { delete this.attributes[name]; }
  setSelectionRange(start, end) { this.selectionStart = start; this.selectionEnd = end; }
  focus() { this.focused = true; }
}

function makeFixture({capabilities = ['session.skills'], rpcImpl = null} = {}) {
  const doc = new FakeNode('document');
  doc.createElement = tag => new FakeNode(tag);
  const input = new FakeNode('textarea', 'composer-input');
  const menu = new FakeNode('div', 'composer-slash-menu');
  menu.hidden = true;
  const state = {
    authenticated: true,
    session: {id: 'sess-1'},
    capabilities: new Set(capabilities),
  };
  const rpcCalls = [];
  const rpc = {
    call: async (method, params) => {
      rpcCalls.push({method, params});
      if (rpcImpl) return rpcImpl(method, params);
      return {
        selected_id: 'project:rust',
        catalog: {
          entries: [
            {id: 'user:python', name: 'python', description: 'Typed Python helper', source: 'user'},
            {id: 'project:rust', name: 'rust', description: 'Idiomatic Rust rules', source: 'project'},
          ],
        },
      };
    },
  };
  const changes = [];
  const slash = createComposerSlash({
    doc,
    input,
    menu,
    state,
    rpc,
    hasCapability: (s, cap) => !!s.capabilities?.has(cap),
    onChange: v => changes.push(v),
  });
  const options = () => menu.children.filter(c => c.getAttribute('role') === 'option');
  return {doc, input, menu, state, rpcCalls, changes, slash, options};
}

test('parseSlashInput recognizes root commands and /skill args while ignoring paths and multiline text', () => {
  assert.deepEqual(parseSlashInput('/'), {mode: 'command', prefix: '', query: ''});
  assert.deepEqual(parseSlashInput('/st'), {mode: 'command', prefix: '', query: 'st'});
  assert.deepEqual(parseSlashInput('  /COM'), {mode: 'command', prefix: '  ', query: 'com'});
  assert.deepEqual(parseSlashInput('/skill '), {mode: 'skill', prefix: '', query: ''});
  assert.deepEqual(parseSlashInput('/skill user:py'), {mode: 'skill', prefix: '', query: 'user:py'});
  assert.equal(parseSlashInput('/usr/bin/cargo'), null);
  assert.equal(parseSlashInput('/home/lanyan/file.rs'), null);
  assert.equal(parseSlashInput('/stop\nnext line'), null);
  assert.equal(parseSlashInput('hello /stop'), null);
  assert.equal(parseSlashInput('/skill user:py extra'), null);
  assert.equal(parseSlashInput('/st', 1), null);
});

test('typing / lists all Core commands and supports keyboard navigation and Tab/Enter completion', () => {
  const {input, menu, slash, options, changes} = makeFixture();
  input.value = '/';
  input.selectionStart = 1;
  slash.sync();
  assert.equal(slash.isOpen(), true);
  assert.equal(menu.hidden, false);
  assert.equal(options().length, SLASH_COMMANDS.length);
  assert.equal(input.getAttribute('aria-expanded'), 'true');
  assert.equal(options()[0].getAttribute('aria-selected'), 'true');

  // ArrowDown moves to /compact
  const down = {key: 'ArrowDown', preventDefault() { this.p = true; }};
  assert.equal(slash.handleKeydown(down), true);
  assert.equal(down.p, true);
  assert.equal(options()[1].getAttribute('aria-selected'), 'true');

  // Tab accepts /compact and closes menu without immediately reopening
  const tab = {key: 'Tab', preventDefault() { this.p = true; }};
  assert.equal(slash.handleKeydown(tab), true);
  assert.equal(tab.p, true);
  assert.equal(input.value, '/compact');
  assert.deepEqual(changes, ['/compact']);
  assert.equal(slash.isOpen(), false);
  assert.equal(menu.hidden, true);
  slash.sync();
  assert.equal(slash.isOpen(), false, 'stays closed after acceptance until edited');
});

test('selecting /skill chains into dynamic skill autocomplete with clear and selected badge', async () => {
  const {input, slash, options, rpcCalls} = makeFixture();
  input.value = '/sk';
  input.selectionStart = 3;
  slash.sync();
  assert.equal(options().length, 1);

  // Enter completes '/skill ' and keeps menu open in skill mode
  const enter = {key: 'Enter', preventDefault() { this.p = true; }};
  assert.equal(slash.handleKeydown(enter), true);
  assert.equal(input.value, '/skill ');
  assert.equal(slash.isOpen(), true);

  // Wait for async session.skills RPC
  await new Promise(r => setTimeout(r, 10));
  assert.equal(rpcCalls.length, 1);
  assert.deepEqual(rpcCalls[0], {method: 'session.skills', params: {session_id: 'sess-1'}});
  const labels = options().map(o => o.textContent);
  assert.equal(labels.length, 3);
  assert.match(labels[0], /\/skill clear/);
  assert.match(labels[1], /\/skill user:python/);
  assert.match(labels[2], /\/skill project:rust/);
  assert.match(labels[2], /当前已选/);

  // Filter by 'rust' and click
  input.value = '/skill rust';
  input.selectionStart = input.value.length;
  slash.sync();
  assert.equal(options().length, 1);
  options()[0].dispatch('click');
  assert.equal(input.value, '/skill project:rust');
  assert.equal(slash.isOpen(), false);
});

test('Escape dismisses until edited, Ctrl+Enter closes and passes through, and session switch resets cache', async () => {
  const {doc, input, state, slash, rpcCalls} = makeFixture();
  input.value = '/';
  input.selectionStart = 1;
  slash.sync();
  assert.equal(slash.isOpen(), true);

  const esc = {key: 'Escape', preventDefault() { this.p = true; }};
  assert.equal(slash.handleKeydown(esc), true);
  assert.equal(esc.p, true);
  assert.equal(slash.isOpen(), false);

  // Editing reopens
  input.value = '/s';
  input.selectionStart = 2;
  slash.sync();
  assert.equal(slash.isOpen(), true);

  // Ctrl+Enter closes menu and returns false so composer submits
  const submit = {key: 'Enter', ctrlKey: true, preventDefault() { this.p = true; }};
  assert.equal(slash.handleKeydown(submit), false);
  assert.equal(slash.isOpen(), false);

  // Outside pointerdown dismisses
  input.value = '/skill ';
  input.selectionStart = 7;
  slash.sync();
  await new Promise(r => setTimeout(r, 10));
  assert.equal(rpcCalls.length, 1);
  doc.dispatch('pointerdown', {target: new FakeNode('div')});
  assert.equal(slash.isOpen(), false);

  // Switching session resets skill cache
  state.session = {id: 'sess-2'};
  slash.reset();
  input.value = '/skill ';
  input.selectionStart = 7;
  slash.sync();
  await new Promise(r => setTimeout(r, 10));
  assert.equal(rpcCalls.length, 2);
  assert.equal(rpcCalls[1].params.session_id, 'sess-2');
});

test('IME composition keydown events are ignored so CJK input is never hijacked', () => {
  const {input, slash} = makeFixture();
  input.value = '/';
  input.selectionStart = 1;
  slash.sync();
  assert.equal(slash.isOpen(), true);
  assert.equal(slash.handleKeydown({key: 'Enter', isComposing: true}), false);
  assert.equal(slash.handleKeydown({key: 'Enter', keyCode: 229}), false);
  assert.equal(input.value, '/');
  assert.equal(slash.isOpen(), true);
});

test('trailing Enter immediately after compositionend is ignored for WebKitGTK IMEs', () => {
  let clock = 1000;
  const doc = new FakeNode('document');
  doc.createElement = tag => new FakeNode(tag);
  const input = new FakeNode('textarea', 'composer-input');
  const menu = new FakeNode('div', 'composer-slash-menu');
  menu.hidden = true;
  const slash = createComposerSlash({
    doc,
    input,
    menu,
    state: {authenticated: true, session: {id: 'sess-1'}, capabilities: new Set()},
    rpc: {call: async () => ({})},
    hasCapability: () => false,
    onChange: () => {},
    now: () => clock,
  });
  input.value = '/st';
  input.selectionStart = 3;
  slash.sync();
  assert.equal(slash.isOpen(), true);

  // WebKitGTK IBus/Fcitx5 fires compositionend right before the confirming Enter keydown.
  input.dispatch('compositionend');
  clock += 10;
  assert.equal(slash.handleKeydown({key: 'Enter', isComposing: false}), false);
  assert.equal(input.value, '/st');
  assert.equal(slash.isOpen(), true);

  // A deliberate Enter after the 50ms window still accepts the highlighted command.
  clock += 60;
  const enter = {key: 'Enter', isComposing: false, preventDefault() { this.p = true; }};
  assert.equal(slash.handleKeydown(enter), true);
  assert.equal(enter.p, true);
  assert.equal(input.value, '/stop');
  assert.equal(slash.isOpen(), false);
});
