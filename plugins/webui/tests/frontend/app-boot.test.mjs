import assert from 'node:assert/strict';
import test from 'node:test';
import {readFileSync} from 'node:fs';

const html = readFileSync(new URL('../../static/index.html', import.meta.url), 'utf8');
const appSource = readFileSync(new URL('../../static/app.mjs', import.meta.url), 'utf8');

function extractHtmlIds(source) {
  return new Set([...source.matchAll(/\bid="([^"]+)"/g)].map(m => m[1]));
}

function makeClassList(initial = '') {
  const set = new Set(initial.split(/\s+/).filter(Boolean));
  return {
    add: (...names) => names.forEach(n => set.add(n)),
    remove: (...names) => names.forEach(n => set.delete(n)),
    toggle: (name, force) => {
      if (force === undefined) {
        if (set.has(name)) { set.delete(name); return false; }
        set.add(name); return true;
      }
      if (force) set.add(name); else set.delete(name);
      return !!force;
    },
    contains: name => set.has(name),
    toString: () => [...set].join(' '),
  };
}

function createFakeElement(tag, attrs = {}, doc = null) {
  const listeners = Object.create(null);
  const el = {
    tagName: tag.toUpperCase(),
    nodeType: 1,
    id: attrs.id ?? '',
    className: attrs.class ?? '',
    classList: makeClassList(attrs.class ?? ''),
    hidden: Object.hasOwn(attrs, 'hidden'),
    disabled: Object.hasOwn(attrs, 'disabled'),
    open: Object.hasOwn(attrs, 'open'),
    checked: Object.hasOwn(attrs, 'checked'),
    value: attrs.value ?? '',
    textContent: '',
    title: '',
    dataset: {},
    style: {setProperty() {}, removeProperty() {}},
    attributes: {...attrs},
    childNodes: [],
    children: [],
    options: [],
    parentElement: null,
    parentNode: null,
    ownerDocument: doc,
    scrollTop: 0,
    scrollHeight: 0,
    clientHeight: 0,
    get firstChild() { return this.childNodes[0] ?? null; },
    get firstElementChild() { return this.children[0] ?? null; },
    get lastElementChild() { return this.children[this.children.length - 1] ?? null; },
    get nextElementSibling() { return null; },
    get previousElementSibling() { return null; },
    insertBefore(node, ref) {
      if (node && typeof node === 'object') {
        node.parentElement = this; node.parentNode = this;
        const idx = ref ? this.childNodes.indexOf(ref) : -1;
        if (idx >= 0) this.childNodes.splice(idx, 0, node);
        else this.childNodes.push(node);
        if (node.nodeType === 1) {
          const eidx = ref ? this.children.indexOf(ref) : -1;
          if (eidx >= 0) this.children.splice(eidx, 0, node);
          else this.children.push(node);
        }
      }
      return node;
    },
    before(...nodes) { this.parentNode?.insertBefore?.(nodes[0], this); },
    after(...nodes) { this.parentNode?.append?.(...nodes); },
    append(...nodes) {
      for (const n of nodes) {
        if (n && typeof n === 'object') {
          n.parentElement = this;
          n.parentNode = this;
          this.childNodes.push(n);
          if (n.nodeType === 1) this.children.push(n);
        }
      }
    },
    prepend(...nodes) { this.append(...nodes); },
    replaceChildren(...nodes) { this.childNodes = []; this.children = []; this.append(...nodes); },
    remove() {},
    contains(node) { return node === this || this.children.some(c => c.contains?.(node)); },
    closest() { return null; },
    querySelector(sel) { return this.querySelectorAll(sel)[0] ?? null; },
    querySelectorAll(sel) {
      const mId = /^#([\w-]+)$/.exec(sel);
      if (mId && doc) { const f = doc.getElementById(mId[1]); return f ? [f] : []; }
      return [];
    },
    getAttribute(k) { return Object.hasOwn(this.attributes, k) ? String(this.attributes[k]) : null; },
    setAttribute(k, v) { this.attributes[k] = String(v); if (k === 'hidden') this.hidden = true; },
    removeAttribute(k) { delete this.attributes[k]; if (k === 'hidden') this.hidden = false; },
    hasAttribute(k) { return Object.hasOwn(this.attributes, k); },
    addEventListener(type, fn) { (listeners[type] ??= []).push(fn); },
    removeEventListener(type, fn) {
      const list = listeners[type];
      if (!list) return;
      const idx = list.indexOf(fn);
      if (idx >= 0) list.splice(idx, 1);
    },
    dispatchEvent(event) {
      for (const fn of [...(listeners[event?.type] ?? [])]) fn(event);
      return true;
    },
    focus() { if (doc) doc.activeElement = this; },
    blur() {},
    select() {},
    click() { this.onclick?.({preventDefault() {}, stopPropagation() {}, currentTarget: this, target: this}); },
    show() { this.open = true; },
    showModal() { this.open = true; },
    close() { this.open = false; },
    getBoundingClientRect() { return {top: 0, left: 0, right: 100, bottom: 100, width: 100, height: 100}; },
  };
  return el;
}

test('app.mjs references only existing index.html element IDs', () => {
  const htmlIds = extractHtmlIds(html);
  const missing = [];
  for (const m of appSource.matchAll(/\$\(\s*['"]([^'"]+)['"]\s*\)/g)) {
    if (!htmlIds.has(m[1])) missing.push(m[1]);
  }
  assert.deepEqual(missing, [], 'app.mjs references removed DOM IDs: ' + missing.join(', '));
});

test('app.mjs loads cleanly and auto-reenters on refresh when cookie session is valid', async () => {
  const byId = new Map();
  const byClass = new Map();
  const doc = {
    activeElement: null,
    documentElement: null,
    body: null,
    head: null,
    title: '',
    createElement(tag) { return createFakeElement(tag, {}, doc); },
    createElementNS(_ns, tag) { return createFakeElement(tag, {}, doc); },
    createTextNode(text) { return {nodeType: 3, textContent: String(text)}; },
    getElementById(id) { return byId.get(id) ?? null; },
    querySelector(sel) { return this.querySelectorAll(sel)[0] ?? null; },
    querySelectorAll(sel) {
      if (sel.startsWith('.')) return [...(byClass.get(sel.slice(1)) ?? [])];
      if (sel.startsWith('#')) { const n = byId.get(sel.slice(1)); return n ? [n] : []; }
      return [];
    },
    addEventListener() {},
    removeEventListener() {},
  };
  doc.documentElement = createFakeElement('html', {}, doc);
  doc.body = createFakeElement('body', {}, doc);
  doc.head = createFakeElement('head', {}, doc);

  // Populate every element with an id from the real index.html
  for (const m of html.matchAll(/<([a-zA-Z0-9-]+)\b([^>]*)>/g)) {
    const [, tag, rawAttrs] = m;
    const attrs = {};
    for (const am of rawAttrs.matchAll(/([a-zA-Z0-9_-]+)(?:="([^"]*)")?/g)) {
      attrs[am[1]] = am[2] ?? '';
    }
    if (!attrs.id && !attrs.class) continue;
    const el = createFakeElement(tag, attrs, doc);
    if (attrs.id) byId.set(attrs.id, el);
    if (attrs.class) {
      for (const cls of attrs.class.split(/\s+/).filter(Boolean)) {
        if (!byClass.has(cls)) byClass.set(cls, []);
        byClass.get(cls).push(el);
      }
    }
  }
  // Wire settings-tabs querySelectorAll('.settings-tab')
  const settingsTabs = byId.get('settings-tabs');
  if (settingsTabs) settingsTabs.querySelectorAll = sel => doc.querySelectorAll(sel);

  const calls = [];
  const rpcJson = (body, id) => ({
    ok: true,
    status: 200,
    async json() { return {jsonrpc: '2.0', id, result: body}; },
    async text() { return JSON.stringify({jsonrpc: '2.0', id, result: body}); },
  });
  const fakeFetch = async (url, options = {}) => {
    if (url === '/version') {
      calls.push('GET /version');
      return {
        ok: true,
        status: 200,
        async json() { return {version: '0.1.0', protocol: {major: 1, minor: 0}, workbench: true}; },
      };
    }
    if (url === '/rpc') {
      const payload = JSON.parse(options.body);
      calls.push(`RPC ${payload.method}`);
      if (payload.method === 'workbench.list') {
        return rpcJson({
          workspaces: [{
            id: 'f715701d-302a-4356-9f30-f64fe33c1bef',
            name: 'andren',
            path: '/home/lanyan/gitcode/andren',
            location: 'local',
            status: 'active',
            archived: false,
            open: false,
          }],
        }, payload.id);
      }
      if (payload.method === 'workbench.info') {
        return rpcJson({capabilities: ['workbench.list', 'workbench.info', 'workbench.open']}, payload.id);
      }
      return rpcJson({}, payload.id);
    }
    if (url === '/api/logout') {
      calls.push('POST /api/logout');
      return {ok: true, status: 204, async text() { return ''; }};
    }
    throw new Error('Unexpected fetch: ' + url);
  };

  const storage = () => {
    const map = new Map();
    return {
      getItem: k => map.get(k) ?? null,
      setItem: (k, v) => map.set(k, String(v)),
      removeItem: k => map.delete(k),
      clear: () => map.clear(),
    };
  };
  let authBootMarked = false, authBootCleared = false, authBootDone = false;
  const win = {
    document: doc,
    location: {hash: '', pathname: '/', search: '', protocol: 'http:', host: '127.0.0.1:8787', reload() {}},
    history: {state: null, pushState() {}, replaceState() {}},
    localStorage: storage(),
    sessionStorage: storage(),
    matchMedia: () => ({matches: false, addEventListener() {}, removeEventListener() {}}),
    addEventListener() {},
    removeEventListener() {},
    confirm: () => true,
    innerWidth: 1280,
    innerHeight: 800,
    scrollX: 0,
    scrollY: 0,
    __paAuthBoot: {
      mark() { authBootMarked = true; },
      clear() { authBootCleared = true; },
      done() { authBootDone = true; },
    },
  };

  doc.defaultView = win;
  const prev = {};
  const globals = {
    window: win,
    document: doc,
    location: win.location,
    history: win.history,
    localStorage: win.localStorage,
    sessionStorage: win.sessionStorage,
    matchMedia: win.matchMedia,
    fetch: fakeFetch,
    requestAnimationFrame: fn => setTimeout(fn, 0),
    cancelAnimationFrame: id => clearTimeout(id),
    Event: globalThis.Event ?? class Event { constructor(type) { this.type = type; } },
  };
  for (const [k, v] of Object.entries(globals)) {
    prev[k] = Object.getOwnPropertyDescriptor(globalThis, k);
    Object.defineProperty(globalThis, k, {value: v, configurable: true, writable: true});
  }
  try {
    await import('../../static/app.mjs?boot=' + Date.now());
    // Wait for bootstrap() async chain to settle.
    for (let i = 0; i < 20; i++) {
      await new Promise(r => setTimeout(r, 5));
      if (byId.get('login-view').hidden && !byId.get('app-view').hidden) break;
    }

    assert.ok(calls.includes('GET /version'), 'bootstrap must fetch /version');
    assert.ok(calls.includes('RPC workbench.list'), 'bootstrap must probe workbench.list with session cookie');
    assert.ok(calls.includes('RPC workbench.info'), 'bootstrap must probe workbench.info');
    assert.equal(byId.get('login-view').hidden, true, 'valid cookie refresh must hide login view');
    assert.equal(byId.get('app-view').hidden, false, 'valid cookie refresh must show app view');
    assert.equal(authBootMarked, true, 'authBoot.mark must be called');
    assert.equal(authBootDone, true, 'authBoot.done must be called');
    assert.equal(authBootCleared, false, 'authBoot.clear must not be called on valid refresh');
    assert.equal(typeof byId.get('composer-form').onsubmit, 'function', 'post-line-609 composer handler must be bound');
    assert.equal(typeof byId.get('export-btn').onclick, 'function', 'post-line-609 export handler must be bound');
    assert.equal(typeof byId.get('settings-save').onclick, 'function', 'post-line-609 settings handler must be bound');

    // Exercise logout flow (including logoutLocal) to verify no null DOM dereferences.
    assert.equal(byId.get('logout-btn').hidden, false);
    byId.get('logout-btn').click();
    for (let i = 0; i < 10; i++) {
      await new Promise(r => setTimeout(r, 5));
      if (calls.includes('POST /api/logout')) break;
    }
    assert.equal(byId.get('login-view').hidden, false, 'logout must reveal login view');
    assert.equal(byId.get('app-view').hidden, true, 'logout must hide app view');
    assert.ok(calls.includes('POST /api/logout'), 'logout must post /api/logout');
    assert.equal(byId.get('login-message').textContent, '已退出');
  } finally {
    for (const [k, desc] of Object.entries(prev)) {
      if (desc) Object.defineProperty(globalThis, k, desc);
      else delete globalThis[k];
    }
  }
});

test('rpc.version retries once on transient HTTP 503 during page refresh', async () => {
  const {createRpc} = await import('../../static/rpc.mjs');
  let attempts = 0;
  const rpc = createRpc(async url => {
    assert.equal(url, '/version');
    attempts += 1;
    if (attempts === 1) return {ok: false, status: 503, async text() { return 'busy'; }};
    return {ok: true, status: 200, async json() { return {workbench: true, version: '0.1.0'}; }};
  });
  const info = await rpc.version();
  assert.equal(attempts, 2);
  assert.equal(info.workbench, true);
});

for (const desktop of [true, false]) test('workbench boot loads files and guards editor drafts on ' + (desktop ? 'desktop' : 'web'), async t => {
  // Desktop has no logout action to stop the workbench polling timers.
  t.mock.timers.enable({apis: ['setInterval']});
  const byId = new Map();
  const byClass = new Map();
  const doc = {
    activeElement: null,
    documentElement: null,
    body: null,
    head: null,
    title: '',
    createElement(tag) { return createFakeElement(tag, {}, doc); },
    createElementNS(_ns, tag) { return createFakeElement(tag, {}, doc); },
    createTextNode(text) { return {nodeType: 3, textContent: String(text)}; },
    getElementById(id) { return byId.get(id) ?? null; },
    querySelector(sel) { return this.querySelectorAll(sel)[0] ?? null; },
    querySelectorAll(sel) {
      if (sel.startsWith('.')) return [...(byClass.get(sel.slice(1)) ?? [])];
      if (sel.startsWith('#')) { const n = byId.get(sel.slice(1)); return n ? [n] : []; }
      return [];
    },
    addEventListener() {},
    removeEventListener() {},
  };
  doc.documentElement = createFakeElement('html', {}, doc);
  doc.body = createFakeElement('body', {}, doc);
  doc.head = createFakeElement('head', {}, doc);

  for (const m of html.matchAll(/<([a-zA-Z0-9-]+)\b([^>]*)>/g)) {
    const [, tag, rawAttrs] = m;
    const attrs = {};
    for (const am of rawAttrs.matchAll(/([a-zA-Z0-9_-]+)(?:="([^"]*)")?/g)) {
      attrs[am[1]] = am[2] ?? '';
    }
    if (!attrs.id && !attrs.class) continue;
    const el = createFakeElement(tag, attrs, doc);
    if (attrs.id) byId.set(attrs.id, el);
    if (attrs.class) {
      for (const cls of attrs.class.split(/\s+/).filter(Boolean)) {
        if (!byClass.has(cls)) byClass.set(cls, []);
        byClass.get(cls).push(el);
      }
    }
  }
  const settingsTabs = byId.get('settings-tabs');
  if (settingsTabs) settingsTabs.querySelectorAll = sel => doc.querySelectorAll(sel);

  const wid = 'f715701d-302a-4356-9f30-f64fe33c1bef';
  const row = {
    id: wid,
    name: 'andren',
    path: '/home/lanyan/gitcode/andren',
    location: 'local',
    status: 'ready',
    archived: false,
    open: true,
    default: true,
  };
  const calls = [];
  let releaseOpen, onCreate;
  const openGate = new Promise(resolve => { releaseOpen = resolve; });
  const rpcJson = (body, id) => ({
    ok: true,
    status: 200,
    async json() { return {jsonrpc: '2.0', id, result: body}; },
    async text() { return JSON.stringify({jsonrpc: '2.0', id, result: body}); },
  });
  const fakeFetch = async (url, options = {}) => {
    if (url === '/version') {
      calls.push('GET /version');
      return {ok: true, status: 200, async json() { return {version: '0.1.0', protocol: {major: 1, minor: 0}, workbench: true}; }};
    }
    if (url === '/rpc') {
      const payload = JSON.parse(options.body);
      calls.push(`RPC ${payload.method}`);
      if (payload.method === 'workbench.list') return rpcJson({workspaces: [row]}, payload.id);
      if (payload.method === 'workbench.info') return rpcJson({capabilities: ['workbench.list', 'workbench.info', 'workbench.open']}, payload.id);
      if (payload.method === 'workbench.settings.get') return rpcJson({revision:1,team_enabled_by_default:false}, payload.id);
      if (payload.method === 'workbench.open') {
        await openGate;
        return rpcJson({workspace: {...row, id: payload.params.workspace_id}}, payload.id);
      }
      if (payload.method === 'system.info') {
        return rpcJson({
          version: '0.1.0',
          capabilities: ['workspace.files.list', 'workspace.files.read', 'workspace.files.write', 'workspace.get', 'session.get',
            'session.blackboard.list', 'session.blackboard.set', 'session.create'],
        }, payload.id);
      }
      if (payload.method === 'session.get') {
        return rpcJson({id: payload.params.session_id, title: 'Session'}, payload.id);
      }
      if (payload.method === 'session.blackboard.list') {
        return rpcJson({session_id: payload.params.session_id, enabled: true, content: 'saved'}, payload.id);
      }
      if (payload.method === 'session.create') {
        return rpcJson(await onCreate(), payload.id);
      }
      if (payload.method === 'workspace.files.list') {
        return rpcJson({
          path: '',
          entries: [
            {name: 'src', path: 'src', kind: 'dir', bytes: 0, extension: '', media_kind: 'directory', mime: ''},
            {name: 'README.md', path: 'README.md', kind: 'file', bytes: 16, extension: 'md', media_kind: 'text', mime: 'text/markdown'},
          ],
          truncated: false,
          total_seen: 2,
        }, payload.id);
      }
      if (payload.method === 'workspace.files.read') {
        return rpcJson({path: 'README.md', encoding: 'utf8', content: 'hello', writable: true, sha256: 'a'.repeat(64)}, payload.id);
      }
      if (payload.method === 'workspace.files.write') {
        return rpcJson({bytes: 5, sha256: 'b'.repeat(64)}, payload.id);
      }
      if (payload.method === 'workspace.get') {
        return rpcJson({workspace: {workspace_id: wid, lifecycle: 'active'}, running_session_ids: [], pending_approval_session_ids: []}, payload.id);
      }
      return rpcJson({}, payload.id);
    }
    if (url === '/api/logout') {
      calls.push('POST /api/logout');
      return {ok: true, status: 204, async text() { return ''; }};
    }
    throw new Error('Unexpected fetch: ' + url);
  };

  class FakeWebSocket {
    constructor() { this.readyState = 1; }
    close() { this.readyState = 3; }
  }
  const storage = () => {
    const map = new Map();
    return {
      getItem: k => map.get(k) ?? null,
      setItem: (k, v) => map.set(k, String(v)),
      removeItem: k => map.delete(k),
      clear: () => map.clear(),
    };
  };
  let beforeUnload, hashChange, pageHide;
  const win = {
    document: doc,
    webkit: desktop ? {messageHandlers: {paDesktopWindow: {postMessage() {}}}} : undefined,
    location: {hash: '#workspace=' + wid, pathname: '/', search: '', protocol: 'http:', host: '127.0.0.1:8787', reload() {}},
    history: {state: null, pushState() {}, replaceState(_state, _title, url) {
      if (url) win.location.hash = new URL(url, 'http://localhost/').hash;
    }},
    localStorage: storage(),
    sessionStorage: storage(),
    matchMedia: () => ({matches: false, addEventListener() {}, removeEventListener() {}}),
    addEventListener(type, handler) {
      if (type === 'beforeunload') beforeUnload = handler;
      if (type === 'pagehide') pageHide = handler;
      if (type === 'hashchange') hashChange = handler;
    },
    removeEventListener() {},
    confirm: () => true,
    innerWidth: 1280,
    innerHeight: 800,
    scrollX: 0,
    scrollY: 0,
    __paAuthBoot: {mark() {}, clear() {}, done() {}},
  };
  doc.defaultView = win;

  const prev = {};
  const globals = {
    window: win,
    document: doc,
    location: win.location,
    history: win.history,
    localStorage: win.localStorage,
    sessionStorage: win.sessionStorage,
    matchMedia: win.matchMedia,
    confirm: message=>win.confirm(message),
    fetch: fakeFetch,
    WebSocket: FakeWebSocket,
    requestAnimationFrame: fn => setTimeout(fn, 0),
    cancelAnimationFrame: id => clearTimeout(id),
    Event: globalThis.Event ?? class Event { constructor(type) { this.type = type; } },
  };
  for (const [k, v] of Object.entries(globals)) {
    prev[k] = Object.getOwnPropertyDescriptor(globalThis, k);
    Object.defineProperty(globalThis, k, {value: v, configurable: true, writable: true});
  }
  try {
    await import('../../static/app.mjs?wf-boot=' + Date.now());
    for (let i = 0; i < 20; i++) {
      await new Promise(r => setTimeout(r, 5));
      if (calls.includes('RPC workbench.open') && !byId.get('app-view').hidden) break;
    }
    assert.ok(calls.includes('RPC workbench.open'), 'workbench.open should be in flight');

    // User opens the right-hand inspector while workbench.open/system.info is still pending.
    byId.get('inspector-toggle').click();
    assert.equal(byId.get('inspector').hidden, false);
    assert.equal(byId.get('wf-shell').hidden, true);
    assert.equal(calls.includes('RPC workspace.files.list'), false);

    // Cold boot finishes: workspace files must auto-load without clicking refresh.
    releaseOpen();
    for (let i = 0; i < 40; i++) {
      await new Promise(r => setTimeout(r, 5));
      if (calls.includes('RPC workspace.files.list') && byId.get('wf-tree').children.length > 0) break;
    }
    assert.ok(calls.includes('RPC workspace.files.list'), 'workspace.files.list must auto-load once workspace becomes ready');
    assert.equal(byId.get('wf-shell').hidden, false);
    const collectText = node => {
      if (!node) return '';
      if (node.nodeType === 3) return node.textContent || '';
      return (node.textContent || '') + (node.childNodes || []).map(collectText).join(' ');
    };
    const treeText = collectText(byId.get('wf-tree'));
    assert.ok(treeText.includes('src') && treeText.includes('README.md'), 'file tree should render entries without manual refresh, got: ' + treeText);

    const switchSession = async id => {
      win.location.hash = '#workspace=' + wid + '&session=' + id;
      hashChange();
      await new Promise(resolve => setTimeout(resolve, 0));
    };
    const first = '59bd3cb2-fa29-405a-b50c-7e784b8960d9';
    const second = '7809361e-2735-4115-bde6-9631e3392d22';
    await switchSession(first);
    const composer=byId.get('composer-input'), prompt=byId.get('prompt-override');
    composer.value='first draft';composer.oninput();
    byId.get('prompt-mode').value='append';
    prompt.value='first prompt';prompt.oninput();
    await switchSession(second);
    assert.equal(composer.value,'');
    assert.equal(prompt.value,'');
    composer.value='second draft';composer.oninput();
    byId.get('inspector-toggle').click();
    assert.equal(byId.get('inspector').hidden, true);
    await switchSession(first);
    assert.equal(composer.value,'first draft');
    assert.equal(prompt.value,'first prompt');
    assert.equal(byId.get('prompt-mode').value,'append');
    assert.equal(byId.get('inspector').hidden, false, 'restore expanded inspector');
    await switchSession(second);
    assert.equal(composer.value,'second draft');
    assert.equal(byId.get('inspector').hidden, true, 'restore collapsed inspector');
    await switchSession(first);
    assert.equal(byId.get('wf-shell').hidden, false);

    const descendants = node => [node, ...node.children.flatMap(descendants)];
    const unloadBlocked = () => {
      let blocked = false;
      beforeUnload({preventDefault() { blocked = true; }});
      return blocked;
    };
    const board = byId.get('blackboard-editor');
    byId.get('settings-btn').click();
    await new Promise(resolve=>setTimeout(resolve,0));
    assert.ok(calls.includes('RPC workbench.settings.get'));
    byId.get('settings-close').click();
    assert.equal(unloadBlocked(),false,'opening settings alone never blocks switching');
    byId.get('settings-btn').click();
    await new Promise(resolve=>setTimeout(resolve,0));
    const teamDefault=byId.get('global-settings-team-default');
    teamDefault.checked=true;teamDefault.onchange();
    win.confirm=()=>false;
    byId.get('settings-cancel').click();
    assert.equal(byId.get('settings-dialog').open,true);
    win.confirm=()=>true;
    byId.get('settings-close').click();
    assert.equal(byId.get('settings-dialog').open,false);
    assert.equal(unloadBlocked(),false);
    const prompts = [];
    win.confirm = message => { prompts.push(message); return false; };
    byId.get('blackboard-edit-btn').click();
    assert.equal(board.value, 'saved');
    assert.equal(unloadBlocked(), false);
    await switchSession(second);
    assert.equal(prompts.length, 0, 'opening an editor alone is not an edit');
    byId.get('blackboard-edit-btn').click();
    board.value = '';
    assert.equal(unloadBlocked(), true);
    await switchSession(first);
    assert.equal(prompts.length, 1);
    assert.match(prompts[0], /大黑板/);
    assert.ok(win.location.hash.endsWith(second), 'cancelled session change restores the link');
    assert.equal(board.hidden, false);
    assert.equal(board.value, '');
    const create = () => descendants(byId.get('workbench-list')).find(n => 'workspaceNewSession' in n.dataset).click();
    create();
    await new Promise(resolve => setTimeout(resolve, 0));
    assert.equal(prompts.length, 2);
    assert.ok(!calls.includes('RPC session.create'), 'cancel before creating a session');
    win.confirm = message => { prompts.push(message); return !message.includes('切换会话'); };
    onCreate = () => { board.value = 'new edit'; return {id: first}; };
    create();
    await new Promise(resolve => setTimeout(resolve, 0));
    assert.equal(prompts.length, 4, 'editing during creation needs another confirmation');
    assert.equal(board.value, 'new edit');
    assert.ok(win.location.hash.endsWith(second));
    onCreate = () => ({id: first});
    create();
    await new Promise(resolve => setTimeout(resolve, 0));
    assert.equal(prompts.length, 5, 'unchanged draft is confirmed only once');
    assert.ok(win.location.hash.endsWith(first));
    assert.equal(unloadBlocked(), false);

    const actions = () => descendants(byId.get('wf-viewer-actions'));
    descendants(byId.get('wf-tree')).find(n => n.dataset.path === 'README.md').click();
    for (let i = 0; i < 20 && !actions().some(n => n.id === 'wf-edit-btn'); i++) {
      await new Promise(r => setTimeout(r, 5));
    }
    actions().find(n => n.id === 'wf-edit-btn').click();
    assert.equal(unloadBlocked(), false);
    const editor = byId.get('wf-editor');
    editor.value = 'draft'; editor.oninput();
    assert.equal(unloadBlocked(), true);
    assert.equal(unloadBlocked(), true, 'cancelled leave keeps the prompt active');
    actions().find(n => n.id === 'wf-save-btn').click();
    for (let i = 0; i < 20 && unloadBlocked(); i++) await new Promise(r => setTimeout(r, 5));
    assert.equal(unloadBlocked(), false, 'saving clears the unload prompt');

    editor.value = 'new text'; editor.oninput();
    win.confirm = message => { prompts.push(message); return false; };
    await switchSession(second);
    assert.ok(win.location.hash.endsWith(second), 'file edits do not prevent switching sessions in this workspace');
    assert.equal(editor.value, 'new text');
    byId.get('blackboard-edit-btn').click();
    board.value = 'board draft';
    const otherWorkspace = '#workspace=ec6d3066-28ad-4650-b22a-cb87569a906b';
    win.location.hash = otherWorkspace;
    hashChange();
    await new Promise(resolve => setTimeout(resolve, 0));
    assert.ok(win.location.hash.endsWith(second), 'cancelled workspace change restores the link');
    assert.match(prompts.at(-1), /大黑板、工作区文件/);
    assert.equal(board.value, 'board draft');
    assert.equal(editor.value, 'new text');
    if (!desktop) {
      win.confirm=message=>{prompts.push(message);return message.includes('未保存的系统提示');};
      byId.get('app-menu-btn').click();
      byId.get('logout-btn').click();
      assert.match(prompts.at(-1), /大黑板、工作区文件.*退出/);
      assert.equal(calls.includes('POST /api/logout'), false);
      assert.equal(board.value, 'board draft');
      assert.equal(unloadBlocked(), true);
      win.confirm = () => true;
      byId.get('app-menu-btn').click();
      byId.get('logout-btn').click();
      assert.equal(calls.includes('POST /api/logout'), true);
      assert.equal(unloadBlocked(), false);
      return;
    }
    let confirmations = 0, blockedOnSwitch;
    win.confirm = () => { confirmations++; return true; };
    win.location.reload = () => { blockedOnSwitch = unloadBlocked(); };
    win.location.hash = otherWorkspace;
    hashChange();
    for (let i = 0; i < 20 && blockedOnSwitch === undefined; i++) await new Promise(r => setTimeout(r, 5));
    assert.equal(confirmations, 1);
    assert.equal(blockedOnSwitch, false, 'confirmed workspace change does not ask twice');
    const stored=JSON.parse(win.sessionStorage.getItem('pa.workbench.tab.v1')).workspaces[wid];
    assert.equal(new Map(stored.messages).get(first),'first draft');
    assert.equal(new Map(stored.messages).get(second),'second draft');
    assert.deepEqual(new Map(stored.prompts).get(first),{text:'first prompt',mode:'append'});
    assert.equal(unloadBlocked(), true, 'exception is limited to that one reload');

    byId.get('app-menu-btn').click();
    assert.equal(byId.get('logout-btn').hidden, true);
    assert.equal(byId.get('reconnect-btn').hidden, false);
    byId.get('logout-btn').click();
    assert.equal(calls.includes('POST /api/logout'), false);
    assert.equal(byId.get('app-view').hidden, false);

  } finally {
    // Cleanly stop timers/sockets created by events.start() even if an assertion fails.
    pageHide?.();
    await new Promise(r => setTimeout(r, 10));
    for (const [k, desc] of Object.entries(prev)) {
      if (desc) Object.defineProperty(globalThis, k, desc);
      else delete globalThis[k];
    }
  }
});
