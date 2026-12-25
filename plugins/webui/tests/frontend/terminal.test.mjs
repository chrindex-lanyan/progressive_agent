import test from 'node:test';
import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
import vm from 'node:vm';
import {
  TERMINAL_FONT_FAMILY,
  createTerminalView,
  isTerminalAvailable,
  readTerminalTheme,
} from '../../static/views/terminal.mjs';

function makeEl(id, extra = {}) {
  const listeners = new Map();
  const classes = new Set();
  const attrs = new Map();
  return {
    id,
    hidden: false,
    disabled: false,
    textContent: '',
    clientWidth: 480,
    clientHeight: 320,
    ...extra,
    classList: {
      toggle(name, flag) {
        if (flag) classes.add(name);
        else classes.delete(name);
      },
      contains: name => classes.has(name),
    },
    setAttribute(name, value) { attrs.set(name, String(value)); },
    getAttribute(name) { return attrs.get(name) ?? null; },
    addEventListener(type, fn) { listeners.set(type, fn); },
    dispatch(type, evt) { listeners.get(type)?.(evt); },
  };
}

function makeDoc(theme = 'light') {
  const ids = [
    'inspector-space-terminal',
    'term-unavailable',
    'term-shell',
    'term-dot',
    'term-status',
    'term-clear-btn',
    'term-restart-btn',
    'term-close-btn',
    'term-empty',
    'term-empty-note',
    'term-open-btn',
    'term-stage',
    'term-viewport',
  ];
  const map = new Map(ids.map(id => [id, makeEl(id)]));
  const rootAttrs = new Map([['data-theme', theme]]);
  return {
    documentElement: {
      getAttribute: name => rootAttrs.get(name) ?? null,
      setAttribute: (name, value) => rootAttrs.set(name, String(value)),
    },
    getElementById: id => map.get(id) ?? null,
    map,
  };
}

function makeFakeXtermEnv() {
  const instances = [];
  class FakeTerminal {
    constructor(options) {
      this.options = {...options};
      this.cols = 80;
      this.rows = 24;
      this.written = [];
      this.focusCount = 0;
      this.clearCount = 0;
      this.resetCount = 0;
      this.selection = '';
      this.dataHandlers = [];
      this.keyHandler = null;
      this.addons = [];
      instances.push(this);
    }
    loadAddon(addon) { this.addons.push(addon); }
    open(el) { this.openedEl = el; }
    write(chunk) { this.written.push(chunk); }
    focus() { this.focusCount += 1; }
    clear() { this.clearCount += 1; }
    reset() { this.resetCount += 1; this.written = []; }
    dispose() { this.disposed = true; }
    hasSelection() { return Boolean(this.selection); }
    getSelection() { return this.selection; }
    clearSelection() { this.selection = ''; }
    onData(fn) {
      this.dataHandlers.push(fn);
      return {dispose: () => { this.dataHandlers = this.dataHandlers.filter(h => h !== fn); }};
    }
    emitData(data) {
      for (const fn of this.dataHandlers) fn(data);
    }
    attachCustomKeyEventHandler(fn) { this.keyHandler = fn; }
  }

  class FakeFitAddon {
    constructor() {
      this.nextDims = {cols: 92, rows: 26};
      this.fitCount = 0;
    }
    proposeDimensions() { return {...this.nextDims}; }
    fit() {
      this.fitCount += 1;
      const inst = instances[instances.length - 1];
      if (inst) {
        inst.cols = this.nextDims.cols;
        inst.rows = this.nextDims.rows;
      }
    }
  }

  return {FakeTerminal, FakeFitAddon, instances};
}

test('terminal is available for both local and remote workspaces when authenticated', () => {
  const localCaps = new Set(['workspace.terminal.open']);
  assert.equal(isTerminalAvailable({authenticated: false, capabilities: localCaps}), false);
  assert.equal(isTerminalAvailable({authenticated: true, workbench: true, workspaceId: null, capabilities: localCaps}), false);
  assert.equal(isTerminalAvailable({authenticated: true, workbench: true, workspaceId: 'ws-1', capabilities: localCaps}), true);
  assert.equal(isTerminalAvailable({authenticated: true, workbench: false, capabilities: localCaps}), true);
  // Legacy remote Core without capability advertisement still exposes remote terminal unless shell is explicitly false.
  assert.equal(isTerminalAvailable({authenticated: true, workspaceLifecycle: {location: 'remote'}}), true);
  assert.equal(isTerminalAvailable({authenticated: true, workspaceLifecycle: {location: 'remote', capabilities: {shell: false}}}), false);
  assert.equal(isTerminalAvailable({authenticated: true, workspaceLifecycle: {location: 'local'}}), false);
});

test('terminal auto-opens when tab becomes visible, streams ANSI directly to xterm, and stops cleanly on exit', async () => {
  const doc = makeDoc('light');
  const {FakeTerminal, FakeFitAddon, instances} = makeFakeXtermEnv();
  const state = {authenticated: true, workbench: true, workspaceId: 'ws-1', capabilities: new Set(['workspace.terminal.open'])};
  const calls = [];
  const timers = new Map();
  let nextTimerId = 1;
  let pollCount = 0;

  const rpc = {
    async call(method, params) {
      calls.push({method, params});
      if (method === 'workspace.terminal.open') {
        return {shell_id: 'sh-1', cols: params.cols, rows: params.rows};
      }
      if (method === 'workspace.terminal.output') {
        pollCount += 1;
        if (pollCount === 1) {
          return {output: '\x1b[32mhello\x1b[0m\r\n', next_offset: 16, has_more: true, lossy: false, closed: false};
        }
        if (pollCount === 2) {
          return {output: 'world\r\n', next_offset: 23, has_more: false, lossy: false, closed: false};
        }
        return {output: '', next_offset: 23, has_more: false, lossy: false, closed: true, exit_code: 0};
      }
      if (method === 'workspace.terminal.close') return {shell_id: params.shell_id, closed: true};
      return {};
    },
  };

  const view = createTerminalView(state, {
    rpc,
    document: doc,
    window: {requestAnimationFrame: fn => fn()},
    TerminalCtor: FakeTerminal,
    FitAddonCtor: FakeFitAddon,
    setTimeoutFn: fn => {
      const id = nextTimerId++;
      timers.set(id, fn);
      return id;
    },
    clearTimeoutFn: id => timers.delete(id),
  });
  view.bind();

  assert.equal(doc.getElementById('inspector-space-terminal').hidden, false);
  assert.equal(calls.length, 0, 'lazy-open must not spawn a PTY before tab is shown');

  view.setVisible(true);
  await new Promise(r => setTimeout(r, 10));

  assert.equal(calls[0].method, 'workspace.terminal.open');
  assert.equal(calls[0].params.cols, 92);
  assert.equal(calls[0].params.rows, 26);
  assert.equal(calls[0].params.confirm_account_shell, true);
  const term = instances[0];
  assert.equal(term.focusCount >= 1, true);
  // Burst drain reads both has_more chunks in a single poll cycle.
  assert.equal(term.written.join(''), '\x1b[32mhello\x1b[0m\r\nworld\r\n');
  assert.equal(doc.getElementById('term-dot').getAttribute('data-state'), 'connected');
  assert.equal(doc.getElementById('term-status').textContent, '已连接');

  // Next poll reports exit; polling stops with NO auto-reconnect.
  await view.pollOnce();
  assert.equal(view.isOpen(), false);
  assert.equal(timers.size, 0);
  assert.equal(doc.getElementById('term-dot').getAttribute('data-state'), 'closed');
  assert.match(doc.getElementById('term-status').textContent, /进程已退出 \(0\)/);
  assert.ok(term.written.some(w => w.includes('进程已退出 (0)')));
});

test('terminal serializes rapid keystrokes strictly in FIFO order and handles Ctrl+C copy vs SIGINT', async () => {
  const doc = makeDoc('dark');
  const {FakeTerminal, FakeFitAddon, instances} = makeFakeXtermEnv();
  const state = {authenticated: true, capabilities: new Set(['workspace.terminal.open'])};
  const receivedInputs = [];
  const copied = [];
  const resolvers = [];

  const rpc = {
    call(method, params) {
      if (method === 'workspace.terminal.open') return Promise.resolve({shell_id: 'sh-fifo', cols: 80, rows: 24});
      if (method === 'workspace.terminal.output') return Promise.resolve({output: '', next_offset: 0, has_more: false, closed: false});
      if (method === 'workspace.terminal.input') {
        receivedInputs.push(params.data);
        return new Promise(resolve => resolvers.push(() => resolve({bytes_written: params.data.length})));
      }
      return Promise.resolve({});
    },
  };

  const fakeWin = {
    navigator: {
      platform: 'Win32',
      clipboard: {
        writeText: async text => { copied.push(text); },
      },
    },
    requestAnimationFrame: fn => fn(),
  };

  const view = createTerminalView(state, {
    rpc,
    document: doc,
    window: fakeWin,
    TerminalCtor: FakeTerminal,
    FitAddonCtor: FakeFitAddon,
    setTimeoutFn: () => 1,
    clearTimeoutFn: () => {},
  });
  view.bind();
  assert.equal(await view.open(), true);

  const term = instances[0];
  // Fire 3 rapid keystrokes before the first RPC resolves.
  const p1 = view.sendData('a');
  const p2 = view.sendData('b');
  const p3 = view.sendData('c');
  assert.deepEqual(receivedInputs, ['a'], 'second write must wait until first finishes');
  resolvers.shift()();
  await Promise.resolve();
  await Promise.resolve();
  assert.deepEqual(receivedInputs, ['a', 'bc'], 'queued keystrokes flush in strict FIFO order');
  resolvers.shift()();
  await Promise.all([p1, p2, p3]);

  // Ctrl+C with active selection copies to clipboard and blocks SIGINT.
  term.selection = 'copied-line';
  let prevented = false;
  const allowWithSel = term.keyHandler({
    type: 'keydown',
    key: 'c',
    ctrlKey: true,
    metaKey: false,
    shiftKey: false,
    altKey: false,
    preventDefault() { prevented = true; },
  });
  assert.equal(allowWithSel, false);
  assert.equal(prevented, true);
  assert.deepEqual(copied, ['copied-line']);
  assert.equal(term.hasSelection(), false);

  // Ctrl+C without selection passes through to xterm (sends \x03).
  const allowNoSel = term.keyHandler({
    type: 'keydown',
    key: 'c',
    ctrlKey: true,
    metaKey: false,
    shiftKey: false,
    altKey: false,
  });
  assert.equal(allowNoSel, true);
});

test('terminal deduplicates resize, keeps session alive across tab switch, and closes stale in-flight open on reset', async () => {
  const doc = makeDoc('light');
  const {FakeTerminal, FakeFitAddon, instances} = makeFakeXtermEnv();
  const state = {authenticated: true, capabilities: new Set(['workspace.terminal.open'])};
  const resizeCalls = [];
  let resizeReply;
  const closedIds = [];
  let resolveSecondOpen = null;
  let openCalls = 0;

  const rpc = {
    call(method, params) {
      if (method === 'workspace.terminal.open') {
        openCalls += 1;
        if (openCalls === 1) return Promise.resolve({shell_id: 'sh-live', cols: 92, rows: 26});
        return new Promise(resolve => { resolveSecondOpen = resolve; });
      }
      if (method === 'workspace.terminal.resize') {
        resizeCalls.push({cols: params.cols, rows: params.rows});
        if (resizeReply) return resizeReply;
        return Promise.resolve({shell_id: params.shell_id, cols: params.cols, rows: params.rows});
      }
      if (method === 'workspace.terminal.output') {
        return Promise.resolve({output: '', next_offset: 0, has_more: false, closed: false});
      }
      if (method === 'workspace.terminal.close') {
        closedIds.push(params.shell_id);
        return Promise.resolve({shell_id: params.shell_id, closed: true});
      }
      return Promise.resolve({});
    },
  };

  const view = createTerminalView(state, {
    rpc,
    document: doc,
    window: {requestAnimationFrame: fn => fn()},
    TerminalCtor: FakeTerminal,
    FitAddonCtor: FakeFitAddon,
    setTimeoutFn: () => 1,
    clearTimeoutFn: () => {},
  });
  view.bind();
  view.setVisible(true);
  await new Promise(r => setTimeout(r, 10));

  // Initial dims match opened dims -> no redundant resize RPC.
  view.fitAndResize();
  assert.deepEqual(resizeCalls, []);

  // Changing dimensions sends exactly one resize RPC; repeating is deduplicated.
  const fitAddon = instances[0].addons[0];
  fitAddon.nextDims = {cols: 120, rows: 34};
  view.fitAndResize();
  await new Promise(r => setTimeout(r, 10));
  view.fitAndResize();
  assert.deepEqual(resizeCalls, [{cols: 120, rows: 34}]);

  // Return to the original width before the PTY responds to a resize.
  // Even a timed-out write may have changed the actual PTY size.
  for (const timeout of [false, true]) {
    const previous = fitAddon.nextDims;
    const narrow = {cols: 92, rows: 26};
    const first = Promise.withResolvers();
    const before = resizeCalls.length;
    resizeReply = first.promise;
    fitAddon.nextDims = narrow;
    view.fitAndResize();
    resizeReply = null;
    fitAddon.nextDims = previous;
    view.fitAndResize();
    assert.deepEqual(resizeCalls.slice(before), [narrow]);
    if (timeout) first.reject(Error('resize timed out'));
    else first.resolve(narrow);
    await new Promise(resolve => setImmediate(resolve));
    assert.deepEqual(resizeCalls.slice(before), [narrow, previous]);
  }

  // Switching to another tab keeps the PTY open.
  view.setVisible(false);
  assert.equal(view.isOpen(), true);
  assert.deepEqual(closedIds, []);

  // Explicit close shows empty state with reopen button.
  await view.close({markUserClosed: true});
  assert.equal(view.isOpen(), false);
  assert.deepEqual(closedIds, ['sh-live']);
  assert.equal(doc.getElementById('term-empty').hidden, false);

  // Reset while a second open is in flight discards and closes the stale shell remotely.
  const pending = view.open();
  view.reset();
  resolveSecondOpen({shell_id: 'sh-stale', cols: 80, rows: 24});
  assert.equal(await pending, false);
  assert.deepEqual(closedIds, ['sh-live', 'sh-stale']);
});

test('readTerminalTheme adapts between light and dark themes', () => {
  const lightDoc = makeDoc('light');
  const darkDoc = makeDoc('dark');
  const lightTheme = readTerminalTheme(lightDoc, {});
  const darkTheme = readTerminalTheme(darkDoc, {});
  assert.notEqual(lightTheme.background, darkTheme.background);
  assert.notEqual(lightTheme.foreground, darkTheme.foreground);
  assert.ok(lightTheme.green && darkTheme.green);
});

test('terminal drains has_more chunks on exit, guards stale input flushes, and routes Ctrl+V/Ctrl+Shift+V cleanly', async () => {
  const doc = makeDoc('dark');
  const state = {
    authenticated: true,
    workbench: true,
    workspaceId: 'ws-drain',
    capabilities: new Set(['workspace.terminal.open']),
    workspaceLifecycle: {location: 'remote', capabilities: {shell: false}},
  };
  // Live capability downgrade disables terminal even when initial capabilities included open.
  assert.equal(isTerminalAvailable(state), false);
  state.workspaceLifecycle.capabilities.shell = true;
  assert.equal(isTerminalAvailable(state), true);

  const {FakeTerminal, FakeFitAddon, instances} = makeFakeXtermEnv();
  const pasted = [];
  class PasteFakeTerminal extends FakeTerminal {
    paste(text) {
      pasted.push(text);
      this.emitData(text);
    }
  }

  let outputStep = 0;
  let openCount = 0;
  let resolveFirstInput;
  const sentInputs = [];
  const rpc = {
    async call(method, params) {
      if (method === 'workspace.terminal.open') {
        openCount += 1;
        return {shell_id: `sh-${openCount}`, cols: params.cols, rows: params.rows};
      }
      if (method === 'workspace.terminal.output') {
        outputStep += 1;
        if (outputStep === 1) {
          return {
            shell_id: params.shell_id,
            offset: 0,
            next_offset: 6,
            lossy: false,
            output: 'CHUNK1',
            has_more: true,
            closed: true,
            exit_code: 0,
          };
        }
        return {
          shell_id: params.shell_id,
          offset: 6,
          next_offset: 12,
          lossy: false,
          output: 'CHUNK2',
          has_more: false,
          closed: true,
          exit_code: 0,
        };
      }
      if (method === 'workspace.terminal.input') {
        sentInputs.push(params);
        if (params.shell_id === 'sh-1') {
          await new Promise(resolve => { resolveFirstInput = resolve; });
        }
        return {shell_id: params.shell_id, bytes_written: params.data.length};
      }
      if (method === 'workspace.terminal.close') {
        return {shell_id: params.shell_id, closed: true};
      }
      return {};
    },
  };

  let prevented = false;
  const clipboard = {readText: async () => 'line1\nline2'};
  const view = createTerminalView(state, {
    rpc,
    document: doc,
    window: {
      requestAnimationFrame: fn => fn(),
      navigator: {platform: 'Win32', clipboard},
    },
    TerminalCtor: PasteFakeTerminal,
    FitAddonCtor: FakeFitAddon,
    setTimeoutFn: () => 1,
    clearTimeoutFn: () => {},
  });
  view.bind();
  assert.equal(await view.open(), true);
  await new Promise(r => setTimeout(r, 15));

  // Both CHUNK1 and CHUNK2 must be written before the exit banner even though chunk 1 had closed=true.
  const joined = instances[0].written.join('');
  assert.ok(joined.includes('CHUNK1CHUNK2'), `expected drained output, got ${joined}`);
  assert.ok(joined.includes('[进程已退出 (0)]'));
  assert.equal(doc.getElementById('term-close-btn').disabled, true);

  // Restart opens sh-2; test Ctrl+V returns false without preventDefault and Ctrl+Shift+V uses term.paste().
  outputStep = 99;
  const openRpc = rpc.call;
  rpc.call = async (method, params) => {
    if (method === 'workspace.terminal.output') {
      return {shell_id: params.shell_id, offset: params.offset, next_offset: params.offset, lossy: false, output: '', has_more: false, closed: false};
    }
    return openRpc(method, params);
  };
  assert.equal(await view.restart(), true);
  const keyHandler = instances[0].keyHandler;
  assert.equal(
    keyHandler({
      type: 'keydown',
      ctrlKey: true,
      metaKey: false,
      shiftKey: false,
      altKey: false,
      key: 'v',
      preventDefault() { prevented = true; },
    }),
    false,
  );
  assert.equal(prevented, false, 'plain Ctrl+V must not call preventDefault');

  const paste = () => keyHandler({
    type: 'keydown',
    ctrlKey: true,
    metaKey: false,
    shiftKey: true,
    altKey: false,
    key: 'V',
    preventDefault() { prevented = true; },
  });
  paste();
  await Promise.resolve();
  assert.deepEqual(pasted, ['line1\nline2']);
  assert.ok(sentInputs.some(x => x.shell_id === 'sh-2' && x.data === 'line1\nline2'));

  // The same xterm instance serves the next shell after a restart.
  const pendingRead = Promise.withResolvers();
  clipboard.readText = () => pendingRead.promise;
  paste();
  assert.equal(await view.restart(), true);
  pendingRead.resolve('for sh-2');
  await Promise.resolve();
  assert.deepEqual(pasted, ['line1\nline2']);
  await view.sendData('for sh-3');
  assert.deepEqual(sentInputs.filter(x => x.shell_id === 'sh-3'), [{shell_id: 'sh-3', data: 'for sh-3'}]);

  // Resolve any leftover promise if created.
  if (resolveFirstInput) resolveFirstInput();
  view.dispose();
});

test('vendored xterm.js, addon-fit.js, and katex.min.js parse and expose browser globals intact', () => {
  const xtermSrc = readFileSync(new URL('../../static/vendor/xterm.js', import.meta.url), 'utf8');
  const fitSrc = readFileSync(new URL('../../static/vendor/addon-fit.js', import.meta.url), 'utf8');
  const katexSrc = readFileSync(new URL('../../static/vendor/katex.min.js', import.meta.url), 'utf8');

  // Guard against text-encoding/line-ending corruption of embedded C0/C1 literals.
  assert.ok(xtermSrc.includes('e.FS="\x1c",e.GS="\x1d",e.RS="\x1e"'));
  assert.ok(xtermSrc.includes('e.NEL="\u0085"'));
  assert.ok(xtermSrc.includes('e.CSI="\u009b"'));

  const ctx = {
    navigator: {userAgent: 'Mozilla/5.0', platform: 'Win32'},
    document: {
      createElement: () => ({style: {}}),
      head: {appendChild: () => {}},
    },
  };
  ctx.window = ctx;
  ctx.self = ctx;
  ctx.globalThis = ctx;

  vm.runInNewContext(xtermSrc, ctx, {filename: 'xterm.js'});
  vm.runInNewContext(fitSrc, ctx, {filename: 'addon-fit.js'});
  new vm.Script(katexSrc, {filename: 'katex.min.js'});

  assert.equal(typeof ctx.Terminal, 'function');
  assert.equal(typeof ctx.FitAddon?.FitAddon, 'function');
});

test('terminal font stack separates compact Latin monospace from CJK sans fallback with tight metrics', async () => {
  const families = TERMINAL_FONT_FAMILY.split(',').map(part => part.trim().replace(/^['"]|['"]$/g, ''));
  assert.notEqual(families[0], 'ui-monospace', 'ui-monospace must not short-circuit named compact Latin fonts');
  assert.equal(families.includes('Noto Sans Mono CJK SC'), false, 'avoid wide CJK-mono metrics in terminal chain');

  const firstLatinIdx = families.indexOf('JetBrains Mono');
  const bundledMonoIdx = families.indexOf('PA Noto Sans Mono');
  const bundledCjkIdx = families.indexOf('PA HarmonyOS Sans SC');
  const firstCjkIdx = families.indexOf('PingFang SC');
  const genericMonoIdx = families.indexOf('monospace');
  assert.ok(firstLatinIdx === 0);
  assert.ok(bundledMonoIdx > firstLatinIdx && bundledMonoIdx < bundledCjkIdx);
  assert.ok(bundledCjkIdx < firstCjkIdx);
  assert.ok(firstCjkIdx > firstLatinIdx, 'Latin monospace fonts must precede CJK fallbacks');
  assert.ok(genericMonoIdx > firstCjkIdx, 'generic monospace must come last');

  const doc = makeDoc('light');
  let resolveFonts;
  const fontListeners = new Map();
  doc.fonts = {
    ready: new Promise(r => { resolveFonts = r; }),
    addEventListener(type, fn) { fontListeners.set(type, fn); },
    removeEventListener(type, fn) { if (fontListeners.get(type) === fn) fontListeners.delete(type); },
  };
  const {FakeTerminal, FakeFitAddon, instances} = makeFakeXtermEnv();
  const fontAssignments = [];
  let clearAtlasCalls = 0;
  let fitCalls = 0;
  class TrackingTerminal extends FakeTerminal {
    constructor(options) {
      super(options);
      let family = options.fontFamily;
      Object.defineProperty(this.options, 'fontFamily', {
        get: () => family,
        set: v => { family = v; fontAssignments.push(v); },
        enumerable: true,
        configurable: true,
      });
    }
    clearTextureAtlas() { clearAtlasCalls += 1; }
  }
  class TrackingFitAddon extends FakeFitAddon {
    fit() { fitCalls += 1; }
  }
  const state = {authenticated: true, workbench: true, workspaceId: 'ws-1', capabilities: new Set(['workspace.terminal.open'])};
  const rpc = {
    async call(method) {
      if (method === 'workspace.terminal.open') return {shell_id: 'sh-font', cols: 80, rows: 24};
      return {output: '', next_offset: 0, has_more: false, lossy: false, closed: true, exit_code: 0};
    },
  };
  const view = createTerminalView(state, {
    rpc,
    document: doc,
    window: {
      requestAnimationFrame: fn => fn(),
      navigator: {platform: 'Linux'},
      getComputedStyle: () => ({getPropertyValue: () => ''}),
    },
    TerminalCtor: TrackingTerminal,
    FitAddonCtor: TrackingFitAddon,
    setTimeoutFn: fn => { fn(); return 1; },
    clearTimeoutFn: () => {},
  });
  view.bind();
  view.setVisible(true);
  await new Promise(r => setTimeout(r, 10));
  assert.equal(instances.length, 1);
  assert.equal(instances[0].options.fontFamily, TERMINAL_FONT_FAMILY);
  assert.equal(instances[0].options.fontSize, 13);
  assert.equal(instances[0].options.lineHeight, 1.35);
  assert.equal(instances[0].options.letterSpacing, 0);

  // When bundled @font-face webfonts finish loading, xterm toggles fontFamily
  // to re-measure CharSizeService, clears the glyph atlas, and re-fits.
  const fitsBefore = fitCalls;
  resolveFonts();
  await new Promise(r => setTimeout(r, 10));
  assert.deepEqual(fontAssignments, ['monospace', TERMINAL_FONT_FAMILY]);
  assert.equal(clearAtlasCalls, 1);
  assert.ok(fitCalls > fitsBefore);
  assert.equal(fontListeners.has('loadingdone'), true);

  view.dispose();
  assert.equal(fontListeners.has('loadingdone'), false, 'dispose removes font loadingdone listener');
});
