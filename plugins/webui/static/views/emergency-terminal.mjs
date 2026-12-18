// Lightweight remote emergency terminal view (ADR-094 #5, dsh-remote model).
//
// Explicit account-level permission boundary ("账号权限边界，不是工作区沙箱"):
// - Shown only for remote workspaces.
// - Requires explicit operator confirmation before opening a remote PTY.
// - Polls monotonic output deltas (1 MiB bounded local ring), stops immediately on
//   close/disconnect/error with NO auto-reconnect, and cleans up timers on reset.

import {humanizeError} from '../rpc.mjs';

export const ACCOUNT_SHELL_WARNING = '账号权限边界，不是工作区沙箱';
const POLL_INTERVAL_MS = 150;
const MAX_BUFFER_CHARS = 1024 * 1024;
const DEFAULT_COLS = 100;
const DEFAULT_ROWS = 28;

export function isRemoteTerminalAvailable(state) {
  return Boolean(state?.authenticated) && state?.workspaceLifecycle?.location === 'remote';
}

export function createEmergencyTerminalView(state, {
  rpc,
  document: doc = globalThis.document,
  setIntervalFn = (...args) => globalThis.setInterval(...args),
  clearIntervalFn = id => globalThis.clearInterval(id),
  onUnauthorized = () => {},
} = {}) {
  const byId = id => doc?.getElementById?.(id) ?? null;

  let shellId = null;
  let offset = 0;
  let outputText = '';
  let pollTimer = null;
  let polling = false;
  let closedNote = '';
  let lossy = false;
  let busy = false;
  let generation = 0;

  function stopPolling() {
    if (pollTimer !== null) {
      clearIntervalFn(pollTimer);
      pollTimer = null;
    }
    polling = false;
  }

  function appendOutput(chunk) {
    if (!chunk) return;
    outputText += chunk;
    if (outputText.length > MAX_BUFFER_CHARS) {
      outputText = outputText.slice(outputText.length - MAX_BUFFER_CHARS);
      lossy = true;
    }
  }

  function setStatus(text, isError = false) {
    const el = byId('et-status');
    if (!el) return;
    el.textContent = text;
    el.classList?.toggle?.('is-error', Boolean(isError));
  }

  function render() {
    const available = isRemoteTerminalAvailable(state);
    const tabBtn = byId('inspector-space-terminal');
    if (tabBtn) tabBtn.hidden = !available;

    const unavailableEl = byId('et-unavailable');
    const gateEl = byId('et-gate');
    const liveEl = byId('et-live');
    const warnEl = byId('et-warning');
    const outEl = byId('et-output');
    const lossyEl = byId('et-lossy');
    const openBtn = byId('et-open-btn');
    const confirmBox = byId('et-confirm-check');
    const inputEl = byId('et-input');
    const sendBtn = byId('et-send-btn');
    const ctrlCBtn = byId('et-ctrlc-btn');
    const closeBtn = byId('et-close-btn');

    if (warnEl) warnEl.textContent = ACCOUNT_SHELL_WARNING;
    if (unavailableEl) unavailableEl.hidden = available;
    if (!available) {
      if (gateEl) gateEl.hidden = true;
      if (liveEl) liveEl.hidden = true;
      return false;
    }

    const active = shellId !== null;
    if (gateEl) gateEl.hidden = active;
    if (liveEl) liveEl.hidden = !active;
    if (openBtn) openBtn.disabled = busy || (confirmBox ? !confirmBox.checked : false);
    if (outEl && outEl.textContent !== outputText) {
      const hasClientHeight = typeof outEl.clientHeight === 'number' && outEl.clientHeight > 0;
      const pinnedToBottom = !hasClientHeight
        || (typeof outEl.scrollTop !== 'number' || typeof outEl.scrollHeight !== 'number')
        || (outEl.scrollHeight - outEl.scrollTop - outEl.clientHeight <= 24);
      outEl.textContent = outputText;
      if (pinnedToBottom && typeof outEl.scrollTop === 'number' && typeof outEl.scrollHeight === 'number') {
        outEl.scrollTop = outEl.scrollHeight;
      }
    }
    if (lossyEl) lossyEl.hidden = !lossy;
    const ended = Boolean(closedNote);
    if (inputEl) inputEl.disabled = !active || ended;
    if (sendBtn) sendBtn.disabled = !active || ended;
    if (ctrlCBtn) ctrlCBtn.disabled = !active || ended;
    if (closeBtn) closeBtn.disabled = !active || busy;
    return true;
  }

  async function pollOnce() {
    if (!shellId || polling) return;
    polling = true;
    const currentId = shellId;
    try {
      const res = await rpc.call('workspace.terminal.output', {
        shell_id: currentId,
        offset,
      });
      if (shellId !== currentId) return;
      let dirty = false;
      if (res?.lossy && !lossy) { lossy = true; dirty = true; }
      if (typeof res?.output === 'string' && res.output.length > 0) {
        appendOutput(res.output);
        dirty = true;
      }
      if (typeof res?.next_offset === 'number') {
        offset = res.next_offset;
      }
      if (res?.closed) {
        closedNote = res.note || '会话已结束';
        stopPolling();
        setStatus(`已结束（${closedNote}，不会自动重连）`, false);
        dirty = true;
      }
      if (dirty) render();
    } catch (err) {
      if (shellId !== currentId) return;
      // Fail closed with NO auto-reconnect per ADR-094 #5.
      closedNote = humanizeError(err);
      stopPolling();
      setStatus(`连接已断开：${closedNote}（不会自动重连）`, true);
      if (err?.status === 401) onUnauthorized(err);
      render();
    } finally {
      if (shellId === currentId) polling = false;
    }
  }

  async function open() {
    if (!isRemoteTerminalAvailable(state) || busy || shellId !== null) return false;
    const confirmBox = byId('et-confirm-check');
    if (confirmBox && !confirmBox.checked) {
      setStatus(`请先确认：${ACCOUNT_SHELL_WARNING}`, true);
      return false;
    }
    const myGen = generation;
    busy = true;
    setStatus('正在打开应急终端…', false);
    render();
    try {
      const res = await rpc.call('workspace.terminal.open', {
        cols: DEFAULT_COLS,
        rows: DEFAULT_ROWS,
        confirm_account_shell: true,
      });
      if (myGen !== generation || !isRemoteTerminalAvailable(state)) {
        if (res?.shell_id) {
          void rpc.call('workspace.terminal.close', {shell_id: res.shell_id}).catch(() => {});
        }
        return false;
      }
      shellId = res.shell_id;
      offset = 0;
      outputText = '';
      closedNote = '';
      lossy = false;
      setStatus(`${res.warning || ACCOUNT_SHELL_WARNING} · 已连接`, false);
      pollTimer = setIntervalFn(() => { void pollOnce(); }, POLL_INTERVAL_MS);
      render();
      void pollOnce();
      return true;
    } catch (err) {
      if (myGen !== generation) return false;
      setStatus(humanizeError(err), true);
      if (err?.status === 401) onUnauthorized(err);
      return false;
    } finally {
      if (myGen === generation) {
        busy = false;
        render();
      }
    }
  }

  async function sendData(data) {
    if (!shellId || closedNote || !data) return false;
    const currentId = shellId;
    const myGen = generation;
    try {
      await rpc.call('workspace.terminal.input', {
        shell_id: currentId,
        data,
      });
      if (myGen !== generation || shellId !== currentId) return false;
      void pollOnce();
      return true;
    } catch (err) {
      if (myGen !== generation || shellId !== currentId) return false;
      closedNote = humanizeError(err);
      stopPolling();
      setStatus(`写入中断：${closedNote}（不会自动重连）`, true);
      if (err?.status === 401) onUnauthorized(err);
      render();
      return false;
    }
  }

  async function sendInputLine() {
    const inputEl = byId('et-input');
    if (!inputEl) return false;
    const raw = inputEl.value ?? '';
    inputEl.value = '';
    return sendData(`${raw}\n`);
  }

  async function close() {
    generation += 1;
    const myGen = generation;
    const id = shellId;
    stopPolling();
    shellId = null;
    closedNote = '';
    if (!id) {
      render();
      return;
    }
    busy = true;
    render();
    try {
      await rpc.call('workspace.terminal.close', {shell_id: id});
      if (myGen !== generation) return;
      setStatus('应急终端已关闭', false);
    } catch (err) {
      if (myGen !== generation) return;
      setStatus(humanizeError(err), true);
      if (err?.status === 401) onUnauthorized(err);
    } finally {
      if (myGen === generation) {
        busy = false;
        render();
      }
    }
  }

  function reset() {
    generation += 1;
    const hadSession = shellId !== null;
    const oldId = shellId;
    stopPolling();
    shellId = null;
    offset = 0;
    outputText = '';
    closedNote = '';
    lossy = false;
    busy = false;
    const confirmBox = byId('et-confirm-check');
    if (confirmBox) confirmBox.checked = false;
    setStatus('', false);
    render();
    if (hadSession && oldId) {
      void rpc.call('workspace.terminal.close', {shell_id: oldId}).catch(() => {});
    }
  }

  function bind() {
    const confirmBox = byId('et-confirm-check');
    if (confirmBox) confirmBox.onchange = () => render();
    const openBtn = byId('et-open-btn');
    if (openBtn) openBtn.onclick = () => { void open(); };
    const sendBtn = byId('et-send-btn');
    if (sendBtn) sendBtn.onclick = () => { void sendInputLine(); };
    const inputEl = byId('et-input');
    if (inputEl) {
      inputEl.addEventListener?.('keydown', event => {
        if (event.key === 'Enter' && !event.isComposing && event.keyCode !== 229) {
          event.preventDefault();
          void sendInputLine();
        }
      });
    }
    const ctrlCBtn = byId('et-ctrlc-btn');
    if (ctrlCBtn) ctrlCBtn.onclick = () => { void sendData('\x03'); };
    const clearBtn = byId('et-clear-btn');
    if (clearBtn) {
      clearBtn.onclick = () => {
        outputText = '';
        lossy = false;
        render();
      };
    }
    const closeBtn = byId('et-close-btn');
    if (closeBtn) closeBtn.onclick = () => { void close(); };
    render();
  }

  return {
    bind,
    sync: render,
    open,
    sendData,
    sendInputLine,
    pollOnce,
    close,
    reset,
    isOpen: () => shellId !== null && !closedNote,
  };
}
