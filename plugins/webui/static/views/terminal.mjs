// Interactive workspace terminal view powered by @xterm/xterm + @xterm/addon-fit.
//
// Works uniformly for both local workspaces (Unix PTY / Windows ConPTY) and
// remote SSH workspaces over the five-primitive workspace.terminal.* RPCs:
// - Lazy-opens when the terminal tab becomes visible and stays alive while
//   switching between right-pane tabs.
// - Serializes input writes strictly FIFO and adapts output polling cadence
//   between active bursts and idle waits without auto-reconnecting on exit.
// - Syncs light/dark theme tokens and debounced ResizeObserver PTY resizing.

import {humanizeError} from '../rpc.mjs';

const FAST_POLL_MS = 40;
const IDLE_POLL_MS = 140;
const HIDDEN_POLL_MS = 500;
const ACTIVE_WINDOW_MS = 1500;
const RESIZE_DEBOUNCE_MS = 60;
const MAX_BURST_READS = 8;
const MAX_INPUT_CHUNK_CHARS = 16 * 1024;
const DEFAULT_COLS = 96;
const DEFAULT_ROWS = 28;
// Compact Latin monospace fonts precede CJK sans fallbacks so Latin cells stay
// narrow while CJK glyphs render cleanly in xterm's 2-column cells without
// inheriting wide CJK-mono metrics or OS ui-monospace short-circuiting.
export const TERMINAL_FONT_FAMILY = "'JetBrains Mono', 'Cascadia Mono', 'Fira Code', 'SF Mono', Consolas, 'PA Noto Sans Mono', 'Ubuntu Mono', 'Liberation Mono', Menlo, 'DejaVu Sans Mono', 'PA HarmonyOS Sans SC', 'PingFang SC', 'Microsoft YaHei UI', 'Noto Sans CJK SC', 'Source Han Sans SC', 'WenQuanYi Micro Hei', monospace";

const LIGHT_FALLBACK_THEME = {
  background: '#faf9f7',
  foreground: '#262421',
  cursor: '#0a6ca8',
  cursorAccent: '#faf9f7',
  selectionBackground: 'rgba(11, 115, 179, 0.22)',
  black: '#262421',
  red: '#b91c1c',
  green: '#15803d',
  yellow: '#a16207',
  blue: '#0a6ca8',
  magenta: '#7e22ce',
  cyan: '#0e7490',
  white: '#6b6760',
  brightBlack: '#78736b',
  brightRed: '#dc2626',
  brightGreen: '#16a34a',
  brightYellow: '#ca8a04',
  brightBlue: '#0284c7',
  brightMagenta: '#9333ea',
  brightCyan: '#0891b2',
  brightWhite: '#1f1e1c',
};

const DARK_FALLBACK_THEME = {
  background: '#141517',
  foreground: '#e4e4e7',
  cursor: '#66beff',
  cursorAccent: '#141517',
  selectionBackground: 'rgba(102, 190, 255, 0.28)',
  black: '#27272a',
  red: '#f87171',
  green: '#4ade80',
  yellow: '#facc15',
  blue: '#60a5fa',
  magenta: '#c084fc',
  cyan: '#22d3ee',
  white: '#d4d4d8',
  brightBlack: '#71717a',
  brightRed: '#fca5a5',
  brightGreen: '#86efac',
  brightYellow: '#fde047',
  brightBlue: '#93c5fd',
  brightMagenta: '#d8b4fe',
  brightCyan: '#67e8f9',
  brightWhite: '#fafafa',
};

const THEME_TOKEN_MAP = [
  ['background', '--terminal-bg'],
  ['foreground', '--terminal-fg'],
  ['cursor', '--terminal-cursor'],
  ['cursorAccent', '--terminal-cursor-accent'],
  ['selectionBackground', '--terminal-selection'],
  ['black', '--terminal-black'],
  ['red', '--terminal-red'],
  ['green', '--terminal-green'],
  ['yellow', '--terminal-yellow'],
  ['blue', '--terminal-blue'],
  ['magenta', '--terminal-magenta'],
  ['cyan', '--terminal-cyan'],
  ['white', '--terminal-white'],
  ['brightBlack', '--terminal-bright-black'],
  ['brightRed', '--terminal-bright-red'],
  ['brightGreen', '--terminal-bright-green'],
  ['brightYellow', '--terminal-bright-yellow'],
  ['brightBlue', '--terminal-bright-blue'],
  ['brightMagenta', '--terminal-bright-magenta'],
  ['brightCyan', '--terminal-bright-cyan'],
  ['brightWhite', '--terminal-bright-white'],
];

export function isTerminalAvailable(state) {
  if (!state?.authenticated) return false;
  if (state.workbench && !state.workspaceId) return false;
  if (state?.workspaceLifecycle?.capabilities?.shell === false) return false;
  if (state.capabilities?.has?.('workspace.terminal.open') === true) return true;
  if (state?.workspaceLifecycle?.location === 'remote') {
    return state?.workspaceLifecycle?.capabilities?.shell !== false;
  }
  return false;
}

export function readTerminalTheme(doc = globalThis.document, win = globalThis) {
  const root = doc?.documentElement;
  const isDark = root?.getAttribute?.('data-theme') === 'dark';
  const fallback = isDark ? DARK_FALLBACK_THEME : LIGHT_FALLBACK_THEME;
  if (!root || typeof win?.getComputedStyle !== 'function') {
    return {...fallback};
  }
  const style = win.getComputedStyle(root);
  const theme = {};
  for (const [key, cssVar] of THEME_TOKEN_MAP) {
    const val = style?.getPropertyValue?.(cssVar)?.trim();
    theme[key] = val || fallback[key];
  }
  return theme;
}

function clampDims(cols, rows) {
  const c = Number.isFinite(cols) ? Math.max(2, Math.min(1000, Math.floor(cols))) : DEFAULT_COLS;
  const r = Number.isFinite(rows) ? Math.max(1, Math.min(1000, Math.floor(rows))) : DEFAULT_ROWS;
  return {cols: c, rows: r};
}

function isMacPlatform(nav = globalThis.navigator) {
  const p = String(nav?.platform ?? nav?.userAgent ?? '').toLowerCase();
  return p.includes('mac');
}

export function createTerminalView(state, {
  rpc,
  document: doc = globalThis.document,
  window: win = globalThis,
  TerminalCtor = undefined,
  FitAddonCtor = undefined,
  setTimeoutFn = (...args) => globalThis.setTimeout(...args),
  clearTimeoutFn = id => globalThis.clearTimeout(id),
  nowFn = () => Date.now(),
  onUnauthorized = () => {},
} = {}) {
  const byId = id => doc?.getElementById?.(id) ?? null;

  let shellId = null;
  let offset = 0;
  let pollTimer = null;
  let polling = false;
  let lastActivityAt = 0;
  let ended = false;
  let endedReason = '';
  let userClosed = false;
  let busy = false;
  let lossyNoted = false;
  let panelVisible = false;
  let generation = 0;

  // Serialized input queue (strict FIFO ordering over async RPC).
  let pendingInput = '';
  let flushingInput = false;

  // Debounced & deduplicated resize state.
  let resizeTimer = null;
  let resizeInFlight = false;
  let pendingResize = null;
  let lastSentSize = null;

  // Terminal emulator instance and observers.
  let term = null;
  let fitAddon = null;
  let dataDisposable = null;
  let resizeObserver = null;
  let themeObserver = null;
  let stageClickHandler = null;
  let fontReadyBound = false;
  let fontLoadHandler = null;
  let needsFontRefit = false;
  let mounted = false;

  function resolveTerminalCtor() {
    return TerminalCtor ?? win?.Terminal ?? globalThis.Terminal ?? null;
  }

  function resolveFitAddonCtor() {
    if (FitAddonCtor) return FitAddonCtor;
    const mod = win?.FitAddon ?? globalThis.FitAddon;
    return mod?.FitAddon ?? (typeof mod === 'function' ? mod : null);
  }

  function clearPollTimer() {
    if (pollTimer !== null) {
      clearTimeoutFn(pollTimer);
      pollTimer = null;
    }
  }

  function clearResizeTimer() {
    if (resizeTimer !== null) {
      clearTimeoutFn(resizeTimer);
      resizeTimer = null;
    }
  }

  function setStatus(text, dotState = 'idle') {
    const statusEl = byId('term-status');
    const dotEl = byId('term-dot');
    if (statusEl) {
      statusEl.textContent = text;
      statusEl.title = text;
      statusEl.classList?.toggle?.('is-error', dotState === 'error');
    }
    if (dotEl?.setAttribute) {
      dotEl.setAttribute('data-state', dotState);
    }
  }

  function writeNoticeLine(text) {
    if (!term || !text) return;
    term.write(`\r\n\x1b[2m${text}\x1b[0m\r\n`);
  }

  function ensureTerminal() {
    if (term) return term;
    const viewport = byId('term-viewport');
    const Term = resolveTerminalCtor();
    if (!viewport || typeof Term !== 'function') return null;

    term = new Term({
      cursorBlink: true,
      cursorStyle: 'bar',
      fontFamily: TERMINAL_FONT_FAMILY,
      fontSize: 13,
      lineHeight: 1.35,
      letterSpacing: 0,
      scrollback: 5000,
      convertEol: false,
      theme: readTerminalTheme(doc, win),
    });

    const Fit = resolveFitAddonCtor();
    if (typeof Fit === 'function') {
      fitAddon = new Fit();
      if (typeof term.loadAddon === 'function') {
        term.loadAddon(fitAddon);
      }
    }

    if (typeof term.open === 'function') {
      term.open(viewport);
      mounted = true;
    }

    if (typeof term.attachCustomKeyEventHandler === 'function') {
      const mac = isMacPlatform(win?.navigator);
      term.attachCustomKeyEventHandler(event => {
        if (!event || event.type !== 'keydown') return true;
        const primaryMod = mac ? event.metaKey && !event.ctrlKey : event.ctrlKey && !event.metaKey;
        const key = String(event.key ?? '').toLowerCase();

        // Copy when selection exists on Ctrl+C / Cmd+C, or always on Ctrl+Shift+C.
        if (primaryMod && !event.altKey && key === 'c' && (event.shiftKey || term.hasSelection?.())) {
          const selected = term.getSelection?.() ?? '';
          if (win?.navigator?.clipboard?.writeText) {
            if (selected) {
              void win.navigator.clipboard.writeText(selected).catch(() => {});
            }
            if (!event.shiftKey) term.clearSelection?.();
            event.preventDefault?.();
            return false;
          }
          // Non-secure contexts (e.g. LAN HTTP) lack navigator.clipboard:
          // let the browser's native copy event fire into xterm's copy handler.
          if (!event.shiftKey) return false;
          event.preventDefault?.();
          return false;
        }

        // Plain Ctrl+V on Windows/Linux: return false without preventDefault so
        // the browser fires its native paste event into xterm's paste handler.
        if (!mac && primaryMod && !event.shiftKey && !event.altKey && key === 'v') {
          return false;
        }

        // Ctrl+Shift+V / Cmd+Shift+V explicit paste through term.paste() so
        // newline normalization (\r?\n -> \r) and bracketed paste stay intact.
        if (primaryMod && event.shiftKey && !event.altKey && key === 'v') {
          if (win?.navigator?.clipboard?.readText) {
            // xterm is reused when a shell restarts during the clipboard read.
            const currentId = shellId;
            const myGen = generation;
            void win.navigator.clipboard.readText().then(text => {
              if (!text || myGen !== generation || shellId !== currentId || !shellId || ended) return;
              if (typeof term?.paste === 'function') {
                term.paste(text);
              } else {
                void enqueueInput(text);
              }
            }).catch(() => {});
            event.preventDefault?.();
          }
          return false;
        }
        return true;
      });
    }

    if (typeof term.onData === 'function') {
      dataDisposable = term.onData(data => {
        if (typeof data === 'string' && data.length > 0) {
          void enqueueInput(data);
        }
      });
    }

    const stage = byId('term-stage');
    if (stage && typeof win?.ResizeObserver === 'function' && !resizeObserver) {
      resizeObserver = new win.ResizeObserver(() => scheduleFit());
      resizeObserver.observe(stage);
    }

    const rootEl = doc?.documentElement;
    if (rootEl && typeof win?.MutationObserver === 'function' && !themeObserver) {
      themeObserver = new win.MutationObserver(() => {
        if (term?.options) {
          term.options.theme = readTerminalTheme(doc, win);
        }
      });
      themeObserver.observe(rootEl, {attributes: true, attributeFilter: ['data-theme']});
    }

    if (doc?.fonts && !fontReadyBound) {
      fontReadyBound = true;
      const onFontsReady = () => refreshFontMetrics();
      if (typeof doc.fonts.ready?.then === 'function') {
        void doc.fonts.ready.then(onFontsReady).catch(() => {});
      }
      if (typeof doc.fonts.addEventListener === 'function') {
        fontLoadHandler = onFontsReady;
        doc.fonts.addEventListener('loadingdone', fontLoadHandler);
      }
    }

    return term;
  }

  function refreshFontMetrics() {
    if (!term || !mounted) return;
    if (!panelVisible) {
      needsFontRefit = true;
      return;
    }
    needsFontRefit = false;
    // xterm's OptionsService ignores assigning an identical fontFamily string
    // and clearTextureAtlas() does not re-measure CharSizeService; toggling
    // forces a fresh glyph measurement once bundled @font-face webfonts load.
    if (term.options) {
      term.options.fontFamily = 'monospace';
      term.options.fontFamily = TERMINAL_FONT_FAMILY;
    }
    term.clearTextureAtlas?.();
    scheduleFit();
  }

  function proposeInitialSize() {
    ensureTerminal();
    const stage = byId('term-stage');
    const hasBox = stage && Number(stage.clientWidth) > 24 && Number(stage.clientHeight) > 24;
    if (hasBox && fitAddon && typeof fitAddon.proposeDimensions === 'function') {
      try {
        const dims = fitAddon.proposeDimensions();
        if (dims && Number.isFinite(dims.cols) && Number.isFinite(dims.rows) && dims.cols >= 2 && dims.rows >= 1) {
          return clampDims(dims.cols, dims.rows);
        }
      } catch {
        // Fallback to default dimensions before layout settles.
      }
    }
    return {cols: DEFAULT_COLS, rows: DEFAULT_ROWS};
  }

  async function flushResize() {
    if (resizeInFlight || !pendingResize || !shellId || ended) return;
    const next = pendingResize;
    pendingResize = null;
    if (lastSentSize && lastSentSize.cols === next.cols && lastSentSize.rows === next.rows) {
      return;
    }
    const currentId = shellId;
    const myGen = generation;
    resizeInFlight = true;
    // The PTY may change size before the reply arrives, even if it times out.
    lastSentSize = null;
    try {
      await rpc.call('workspace.terminal.resize', {
        shell_id: currentId,
        cols: next.cols,
        rows: next.rows,
      });
      if (myGen === generation && shellId === currentId) {
        lastSentSize = next;
      }
    } catch {
      // Ignore transient resize errors; output polling surfaces session closure.
    } finally {
      if (myGen === generation && shellId === currentId) {
        resizeInFlight = false;
        if (pendingResize && !ended) {
          void flushResize();
        }
      }
    }
  }

  function fitAndResize() {
    if (!panelVisible || !term || !mounted) return;
    const stage = byId('term-stage');
    if (stage && (Number(stage.clientWidth) <= 24 || Number(stage.clientHeight) <= 24)) return;
    if (fitAddon && typeof fitAddon.fit === 'function') {
      try {
        fitAddon.fit();
      } catch {
        return;
      }
    }
    const cols = Number(term.cols);
    const rows = Number(term.rows);
    if (!Number.isFinite(cols) || !Number.isFinite(rows) || cols < 2 || rows < 1) return;
    const dims = clampDims(cols, rows);
    if (!shellId || ended) return;
    if (lastSentSize && lastSentSize.cols === dims.cols && lastSentSize.rows === dims.rows) return;
    pendingResize = dims;
    void flushResize();
  }

  function scheduleFit() {
    clearResizeTimer();
    if (!panelVisible) return;
    resizeTimer = setTimeoutFn(() => {
      resizeTimer = null;
      fitAndResize();
    }, RESIZE_DEBOUNCE_MS);
  }

  function render() {
    const available = isTerminalAvailable(state);
    const tabBtn = byId('inspector-space-terminal');
    if (tabBtn) tabBtn.hidden = !available;

    const unavailableEl = byId('term-unavailable');
    const shellEl = byId('term-shell');
    const emptyEl = byId('term-empty');
    const emptyNoteEl = byId('term-empty-note');
    const stageEl = byId('term-stage');
    const clearBtn = byId('term-clear-btn');
    const restartBtn = byId('term-restart-btn');
    const closeBtn = byId('term-close-btn');
    const openBtn = byId('term-open-btn');

    if (unavailableEl) unavailableEl.hidden = available;
    if (shellEl) shellEl.hidden = !available;
    if (!available) return false;

    const hasSession = shellId !== null;
    const showEmpty = !hasSession && !busy && userClosed;
    if (emptyEl) emptyEl.hidden = !showEmpty;
    if (emptyNoteEl) emptyNoteEl.textContent = endedReason || '终端已关闭';
    if (stageEl) stageEl.hidden = showEmpty;
    if (clearBtn) clearBtn.disabled = !term || showEmpty;
    if (restartBtn) restartBtn.disabled = busy;
    if (closeBtn) closeBtn.disabled = !hasSession || busy;
    if (openBtn) openBtn.disabled = busy;
    return true;
  }

  function schedulePoll(delayMs = null) {
    clearPollTimer();
    if (!shellId || ended) return;
    const delay = delayMs !== null
      ? delayMs
      : !panelVisible
        ? HIDDEN_POLL_MS
        : (nowFn() - lastActivityAt < ACTIVE_WINDOW_MS ? FAST_POLL_MS : IDLE_POLL_MS);
    const myGen = generation;
    pollTimer = setTimeoutFn(() => {
      pollTimer = null;
      if (myGen !== generation) return;
      void pollOnce();
    }, delay);
  }

  async function pollOnce() {
    if (!shellId || ended || polling) return;
    polling = true;
    const currentId = shellId;
    const myGen = generation;
    try {
      let reads = 0;
      let gotOutput = false;
      while (reads < MAX_BURST_READS) {
        reads += 1;
        const res = await rpc.call('workspace.terminal.output', {
          shell_id: currentId,
          offset,
        });
        if (myGen !== generation || shellId !== currentId) return;
        if (res?.lossy && !lossyNoted) {
          lossyNoted = true;
          writeNoticeLine('[部分早期输出已超出缓冲]');
        }
        if (typeof res?.output === 'string' && res.output.length > 0) {
          gotOutput = true;
          lastActivityAt = nowFn();
          ensureTerminal()?.write?.(res.output);
        }
        if (typeof res?.next_offset === 'number') {
          offset = res.next_offset;
        }
        if (res?.closed && !res?.has_more) {
          ended = true;
          shellId = null;
          polling = false;
          clearPollTimer();
          const codePart = typeof res.exit_code === 'number' ? ` (${res.exit_code})` : '';
          endedReason = `进程已退出${codePart}`;
          setStatus(endedReason, 'closed');
          writeNoticeLine(`[${endedReason}]`);
          render();
          return;
        }
        if (!res?.has_more) break;
      }
      if (myGen === generation && shellId === currentId && !ended) {
        schedulePoll(gotOutput ? FAST_POLL_MS : null);
      }
    } catch (err) {
      if (myGen !== generation || shellId !== currentId) return;
      ended = true;
      clearPollTimer();
      endedReason = humanizeError(err) || '连接已断开';
      setStatus(`已断开：${endedReason}`, 'error');
      writeNoticeLine(`[连接已断开：${endedReason}]`);
      if (err?.status === 401) onUnauthorized(err);
      render();
    } finally {
      if (myGen === generation && shellId === currentId) {
        polling = false;
      }
    }
  }

  async function flushInput() {
    if (flushingInput || !shellId || ended) return;
    flushingInput = true;
    const currentId = shellId;
    const myGen = generation;
    try {
      while (pendingInput.length > 0) {
        if (myGen !== generation || shellId !== currentId) return;
        if (ended) {
          pendingInput = '';
          return;
        }
        let end = Math.min(pendingInput.length, MAX_INPUT_CHUNK_CHARS);
        if (end < pendingInput.length && end > 1) {
          const lastUnit = pendingInput.charCodeAt(end - 1);
          if (lastUnit >= 0xd800 && lastUnit <= 0xdbff) {
            end -= 1;
          }
        }
        const chunk = pendingInput.slice(0, end);
        pendingInput = pendingInput.slice(chunk.length);
        await rpc.call('workspace.terminal.input', {
          shell_id: currentId,
          data: chunk,
        });
        lastActivityAt = nowFn();
      }
      if (myGen === generation && shellId === currentId && !ended) {
        if (!polling) {
          void pollOnce();
        } else {
          schedulePoll(FAST_POLL_MS);
        }
      }
    } catch (err) {
      if (myGen !== generation || shellId !== currentId) return;
      pendingInput = '';
      ended = true;
      clearPollTimer();
      endedReason = humanizeError(err) || '写入失败';
      setStatus(`已断开：${endedReason}`, 'error');
      writeNoticeLine(`[写入中断：${endedReason}]`);
      if (err?.status === 401) onUnauthorized(err);
      render();
    } finally {
      if (myGen === generation && shellId === currentId) {
        flushingInput = false;
        if (pendingInput.length > 0 && !ended) {
          void flushInput();
        }
      }
    }
  }

  async function enqueueInput(data) {
    if (!shellId || ended || !data) return false;
    pendingInput += data;
    await flushInput();
    return !ended;
  }

  async function open() {
    if (!isTerminalAvailable(state) || busy || (shellId !== null && !ended)) return false;
    const myGen = generation;
    busy = true;
    userClosed = false;
    ended = false;
    endedReason = '';
    lossyNoted = false;
    pendingInput = '';
    setStatus('正在连接…', 'connecting');
    render();

    const t = ensureTerminal();
    if (!t) {
      busy = false;
      ended = true;
      endedReason = '终端组件加载失败，请刷新页面后重试';
      setStatus(endedReason, 'error');
      render();
      return false;
    }
    t.reset?.();
    const initialDims = proposeInitialSize();

    try {
      const res = await rpc.call('workspace.terminal.open', {
        cols: initialDims.cols,
        rows: initialDims.rows,
        confirm_account_shell: true,
      });
      if (myGen !== generation || !isTerminalAvailable(state)) {
        if (res?.shell_id) {
          void rpc.call('workspace.terminal.close', {shell_id: res.shell_id}).catch(() => {});
        }
        return false;
      }
      shellId = res.shell_id;
      offset = 0;
      lastActivityAt = nowFn();
      lastSentSize = {
        cols: Number(res.cols) || initialDims.cols,
        rows: Number(res.rows) || initialDims.rows,
      };
      setStatus('已连接', 'connected');
      render();
      if (panelVisible) {
        fitAndResize();
        term?.focus?.();
      }
      void pollOnce();
      return true;
    } catch (err) {
      if (myGen !== generation) return false;
      ended = true;
      endedReason = humanizeError(err) || '启动失败';
      setStatus(endedReason, 'error');
      writeNoticeLine(`[无法启动终端：${endedReason}]`);
      if (err?.status === 401) onUnauthorized(err);
      return false;
    } finally {
      if (myGen === generation) {
        busy = false;
        render();
      }
    }
  }

  async function close({markUserClosed = true, keepalive = false} = {}) {
    generation += 1;
    const myGen = generation;
    const id = shellId;
    clearPollTimer();
    clearResizeTimer();
    polling = false;
    flushingInput = false;
    pendingInput = '';
    pendingResize = null;
    resizeInFlight = false;
    lastSentSize = null;
    shellId = null;
    ended = false;
    userClosed = markUserClosed;
    endedReason = markUserClosed ? '终端已关闭' : '';
    if (!id) {
      setStatus('已关闭', 'closed');
      render();
      return;
    }
    busy = true;
    setStatus('正在关闭…', 'idle');
    render();
    try {
      if (keepalive) {
        await rpc.call('workspace.terminal.close', {shell_id: id}, undefined, undefined, {keepalive: true});
      } else {
        await rpc.call('workspace.terminal.close', {shell_id: id});
      }
      if (myGen !== generation) return;
      setStatus('已关闭', 'closed');
    } catch (err) {
      if (myGen !== generation) return;
      setStatus(humanizeError(err) || '关闭失败', 'error');
      if (err?.status === 401) onUnauthorized(err);
    } finally {
      if (myGen === generation) {
        busy = false;
        render();
      }
    }
  }

  async function restart() {
    if (busy) return false;
    const expectedGen = generation + 1;
    await close({markUserClosed: false});
    if (generation !== expectedGen) return false;
    return open();
  }

  function clearScreen() {
    term?.clear?.();
    if (panelVisible) term?.focus?.();
  }

  function setVisible(visible) {
    const next = Boolean(visible);
    panelVisible = next;
    if (!next) {
      clearResizeTimer();
      return;
    }
    if (!render()) return;
    ensureTerminal();
    if (shellId === null && !busy && !userClosed && !ended) {
      void open();
      return;
    }
    if (term && !userClosed) {
      const raf = typeof win?.requestAnimationFrame === 'function'
        ? win.requestAnimationFrame.bind(win)
        : fn => fn();
      raf(() => {
        if (needsFontRefit) {
          refreshFontMetrics();
        } else {
          fitAndResize();
        }
        if (shellId !== null && !ended) term?.focus?.();
      });
      if (shellId !== null && !ended && !polling) {
        schedulePoll(FAST_POLL_MS);
      }
    }
  }

  function sync({visible} = {}) {
    if (typeof visible === 'boolean') {
      const wasVisible = panelVisible;
      panelVisible = visible;
      if (visible && !wasVisible) {
        setVisible(true);
        return;
      }
      if (!visible && wasVisible) {
        clearResizeTimer();
      }
    }
    const available = render();
    if (available && panelVisible && shellId === null && !busy && !userClosed && !ended) {
      void open();
    }
  }

  function reset() {
    generation += 1;
    const oldId = shellId;
    clearPollTimer();
    clearResizeTimer();
    polling = false;
    flushingInput = false;
    pendingInput = '';
    pendingResize = null;
    resizeInFlight = false;
    lastSentSize = null;
    shellId = null;
    offset = 0;
    ended = false;
    endedReason = '';
    userClosed = false;
    lossyNoted = false;
    busy = false;
    panelVisible = false;
    term?.reset?.();
    setStatus('未启动', 'idle');
    render();
    if (oldId) {
      void rpc.call('workspace.terminal.close', {shell_id: oldId}, undefined, undefined, {keepalive: true}).catch(() => {});
    }
  }

  function dispose() {
    reset();
    for (const id of ['term-clear-btn', 'term-restart-btn', 'term-close-btn', 'term-open-btn']) {
      const btn = byId(id);
      if (btn) btn.onclick = null;
    }
    const stage = byId('term-stage');
    if (stage && stageClickHandler) {
      stage.removeEventListener?.('click', stageClickHandler);
      stageClickHandler = null;
    }
    if (doc?.fonts && fontLoadHandler) {
      doc.fonts.removeEventListener?.('loadingdone', fontLoadHandler);
      fontLoadHandler = null;
    }
    fontReadyBound = false;
    needsFontRefit = false;
    dataDisposable?.dispose?.();
    dataDisposable = null;
    resizeObserver?.disconnect?.();
    resizeObserver = null;
    themeObserver?.disconnect?.();
    themeObserver = null;
    term?.dispose?.();
    term = null;
    fitAddon = null;
    mounted = false;
  }

  function bind() {
    const clearBtn = byId('term-clear-btn');
    if (clearBtn) clearBtn.onclick = () => clearScreen();
    const restartBtn = byId('term-restart-btn');
    if (restartBtn) restartBtn.onclick = () => { void restart(); };
    const closeBtn = byId('term-close-btn');
    if (closeBtn) closeBtn.onclick = () => { void close({markUserClosed: true}); };
    const openBtn = byId('term-open-btn');
    if (openBtn) openBtn.onclick = () => { userClosed = false; void open(); };
    const stage = byId('term-stage');
    if (stage) {
      if (stageClickHandler) {
        stage.removeEventListener?.('click', stageClickHandler);
      }
      stageClickHandler = () => {
        if (!term?.hasSelection?.()) {
          term?.focus?.();
        }
      };
      stage.addEventListener?.('click', stageClickHandler);
    }
    render();
  }

  return {
    bind,
    sync,
    setVisible,
    open,
    restart,
    clearScreen,
    sendData: enqueueInput,
    pollOnce,
    fitAndResize,
    close,
    reset,
    dispose,
    isOpen: () => shellId !== null && !ended,
  };
}
