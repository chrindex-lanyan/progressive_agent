// Minimal MCP server settings editor.
// Default card shows only essential fields (ID, transport, command/args or url/token,
// enabled switch, live status & test/refresh). Secondary options stay collapsed under
// <details class="settings-advanced">. Bearer tokens are write-only and never echoed.
import {uiIcon} from '../ui-icons.mjs';
import {el, clipped} from '../renderers/safe.mjs';
import {$, option} from './dom.mjs';
import {MCP_CAPABILITIES, MCP_REFRESH_CAPABILITY, mcpRefreshSupported} from '../state.mjs';
import {callGlobalOrScopedRpc, humanizeError, isRevisionConflict} from '../rpc.mjs';

const SERVER_ID_PATTERN = /^[A-Za-z0-9_-]{1,48}$/;
const ENV_NAME_PATTERN = /^[A-Za-z_][A-Za-z0-9_]{0,127}$/;
const DEFAULT_TIMEOUT_MS = 30000;
const MIN_TIMEOUT_MS = 1000;
const MAX_TIMEOUT_MS = 300000;
const REFRESH_RPC_TIMEOUT_MS = 75000;

const STATUS_META = Object.freeze({
  ready: {label: '已连接', cls: 'is-ready'},
  connecting: {label: '连接中…', cls: 'is-connecting'},
  error: {label: '连接失败', cls: 'is-error'},
  disabled: {label: '已停用', cls: 'is-disabled'},
  disconnected: {label: '未连接', cls: 'is-disconnected'},
  unsaved: {label: '未保存', cls: 'is-unsaved'},
});

export function parseArgsText(text) {
  const raw = typeof text === 'string' ? text.trim() : '';
  if (!raw) return {ok: true, args: []};
  const args = [];
  let current = '';
  let inToken = false;
  let quote = null;
  for (let i = 0; i < raw.length; i += 1) {
    const ch = raw[i];
    if (quote === "'") {
      if (ch === "'") { quote = null; }
      else { current += ch; }
      continue;
    }
    if (quote === '"') {
      if (ch === '"') { quote = null; }
      else if (ch === '\\' && i + 1 < raw.length && (raw[i + 1] === '"' || raw[i + 1] === '\\')) {
        current += raw[i + 1];
        i += 1;
      } else {
        current += ch;
      }
      continue;
    }
    if (ch === "'" || ch === '"') {
      quote = ch;
      inToken = true;
    } else if (/\s/.test(ch)) {
      if (inToken) {
        args.push(current);
        current = '';
        inToken = false;
      }
    } else if (ch === '\\' && i + 1 < raw.length && /[\s"'\\]/.test(raw[i + 1])) {
      current += raw[i + 1];
      inToken = true;
      i += 1;
    } else {
      current += ch;
      inToken = true;
    }
  }
  if (quote) return {ok: false, error: '命令参数包含未闭合的引号。'};
  if (inToken) args.push(current);
  return {ok: true, args};
}

export function formatArgsText(args) {
  if (!Array.isArray(args) || !args.length) return '';
  return args.map(item => {
    const value = String(item ?? '');
    if (!value || /[\s"'\\]/.test(value)) {
      return '"' + value.replace(/\\/g, '\\\\').replace(/"/g, '\\"') + '"';
    }
    return value;
  }).join(' ');
}

export function parseKeyValueLines(text, separator, label) {
  const raw = typeof text === 'string' ? text : '';
  const map = {};
  for (const rawLine of raw.split(/\r?\n/)) {
    const line = rawLine.trim();
    if (!line) continue;
    const idx = line.indexOf(separator);
    if (idx <= 0) {
      return {ok: false, error: `${label}每行需使用「键${separator}值」格式：${clipped(line, 48)}`};
    }
    const key = line.slice(0, idx).trim();
    const val = line.slice(idx + 1).trim();
    if (!key) return {ok: false, error: `${label}存在空键名。`};
    if (separator === '=' && !ENV_NAME_PATTERN.test(key)) {
      return {ok: false, error: `环境变量名格式无效：${clipped(key, 48)}`};
    }
    map[key] = val;
  }
  return {ok: true, map};
}

export function formatKeyValueLines(obj, separator) {
  if (!obj || typeof obj !== 'object' || Array.isArray(obj)) return '';
  const joiner = separator === ':' ? ': ' : '=';
  return Object.keys(obj).sort().map(key => `${key}${joiner}${String(obj[key] ?? '')}`).join('\n');
}

function docOf() {
  return typeof globalThis.document === 'object' ? globalThis.document : null;
}

function timeoutMsToSecText(ms, defaultMs) {
  if (!Number.isFinite(ms) || ms <= 0 || ms === defaultMs) return '';
  return String(ms / 1000);
}

function parseTimeoutSec(text, limits) {
  const raw = typeof text === 'string' ? text.trim() : '';
  if (!raw) return {ok: true, ms: null};
  const num = Number(raw);
  if (!Number.isFinite(num) || num <= 0) return {ok: false, error: '超时必须为正数（秒）。'};
  const ms = Math.round(num * 1000);
  const minMs = limits?.min_timeout_ms ?? MIN_TIMEOUT_MS;
  const maxMs = limits?.max_timeout_ms ?? MAX_TIMEOUT_MS;
  if (ms < minMs || ms > maxMs) {
    return {ok: false, error: `超时需在 ${Math.round(minMs / 1000)}–${Math.round(maxMs / 1000)} 秒之间。`};
  }
  return {ok: true, ms};
}

function canonicalRows(rows, {connectionOnly = false} = {}) {
  return JSON.stringify(rows.map(r => ({
    id: r.id.trim(),
    displayName: connectionOnly ? undefined : r.displayName.trim(),
    transport: r.transport,
    enabled: !!r.enabled,
    command: r.transport === 'stdio' ? r.command.trim() : '',
    argsText: r.transport === 'stdio' ? r.argsText.trim() : '',
    cwd: r.transport === 'stdio' ? r.cwd.trim() : '',
    envText: r.transport === 'stdio' ? r.envText.trim() : '',
    url: r.transport === 'http' ? r.url.trim() : '',
    headersText: r.transport === 'http' ? r.headersText.trim() : '',
    bearerTokenEnv: r.transport === 'http' ? r.bearerTokenEnv.trim() : '',
    clearBearerToken: r.transport === 'http' ? !!r.clearBearerToken : false,
    timeoutSec: r.timeoutSec.trim(),
  })));
}

function parseEnvironment(row) {
  if (!row.envJson) return parseKeyValueLines(row.envText, '=', '环境变量');
  try {
    const map = JSON.parse(row.envText.trim() || '{}');
    if (map && typeof map === 'object' && !Array.isArray(map)
        && Object.entries(map).every(([name, value]) => ENV_NAME_PATTERN.test(name) && typeof value === 'string')) {
      return {ok: true, map};
    }
  } catch {
    // Report a field error without echoing environment values.
  }
  return {ok: false, error: '环境变量需为 JSON 对象，变量名须有效，值须为字符串。'};
}

function validateAndBuildInput(row, pendingToken, limits, {allowEmptyId = false} = {}) {
  const id = row.id.trim();
  if (!id) {
    if (!allowEmptyId) return {ok: false, error: '请填写 MCP 服务 ID。'};
  } else if (!SERVER_ID_PATTERN.test(id) || id.includes('__')) {
    return {ok: false, error: `服务 ID「${clipped(id, 32)}」仅允许字母、数字、-、_，且不能包含 "__"。`};
  }
  const timeout = parseTimeoutSec(row.timeoutSec, limits);
  if (!timeout.ok) return {ok: false, error: `${id || 'MCP 服务'}：${timeout.error}`};

  const payload = {
    id: id || 'draft',
    transport: row.transport,
    enabled: !!row.enabled,
  };
  if (timeout.ms !== null) payload.timeout_ms = timeout.ms;

  if (row.transport === 'stdio') {
    const command = row.command.trim();
    if (!command) return {ok: false, error: `${id || 'MCP 服务'}：请填写启动命令。`};
    const parsedArgs = parseArgsText(row.argsText);
    if (!parsedArgs.ok) return {ok: false, error: `${id || 'MCP 服务'}：${parsedArgs.error}`};
    const parsedEnv = parseEnvironment(row);
    if (!parsedEnv.ok) return {ok: false, error: `${id || 'MCP 服务'}：${parsedEnv.error}`};
    payload.command = command;
    if (parsedArgs.args.length) payload.args = parsedArgs.args;
    const cwd = row.cwd.trim();
    if (cwd) payload.cwd = cwd;
    if (Object.keys(parsedEnv.map).length) payload.env = parsedEnv.map;
  } else {
    const url = row.url.trim();
    if (!url || (!url.startsWith('http://') && !url.startsWith('https://'))) {
      return {ok: false, error: `${id || 'MCP 服务'}：请填写以 http:// 或 https:// 开头的服务地址。`};
    }
    const parsedHeaders = parseKeyValueLines(row.headersText, ':', '自定义请求头');
    if (!parsedHeaders.ok) return {ok: false, error: `${id || 'MCP 服务'}：${parsedHeaders.error}`};
    payload.url = url;
    if (Object.keys(parsedHeaders.map).length) payload.headers = parsedHeaders.map;
    const token = typeof pendingToken === 'string' ? pendingToken.trim() : '';
    const envName = row.bearerTokenEnv.trim();
    if (token) {
      payload.bearer_token = token;
    } else if (envName) {
      if (!ENV_NAME_PATTERN.test(envName)) {
        return {ok: false, error: `${id || 'MCP 服务'}：环境变量令牌名格式无效。`};
      }
      payload.bearer_token_env = envName;
    } else if (row.clearBearerToken) {
      payload.clear_bearer_token = true;
    }
  }
  return {ok: true, payload};
}

export function createMcpSettingsView(state, {
  rpc,
  onError = () => {},
  onDirty = () => {},
  onBusyChange = () => {},
  onStatus = () => {},
} = {}) {
  let loaded = false;
  let busy = null;
  let revision = null;
  let source = null;
  let warning = null;
  let limits = {
    max_servers: 32,
    default_timeout_ms: DEFAULT_TIMEOUT_MS,
    min_timeout_ms: MIN_TIMEOUT_MS,
    max_timeout_ms: MAX_TIMEOUT_MS,
  };
  let rows = [];
  let baseline = '[]';
  let requestSeq = 0;
  let rowSeq = 0;
  let revisionRejected = false;
  const pendingTokens = new Map();
  const probes = new Map();
  const baselineBySavedId = new Map();

  function walkControls(node, fn) {
    if (!node) return;
    const tag = String(node.tagName ?? '').toUpperCase();
    if (tag === 'INPUT' || tag === 'SELECT' || tag === 'TEXTAREA' || tag === 'BUTTON') {
      fn(node);
    }
    for (const child of node.children ?? []) walkControls(child, fn);
  }

  function syncControlDisabled() {
    const listHost = $('mcp-servers');
    if (!listHost) return;
    for (const card of listHost.children ?? []) {
      const rowKey = card?.dataset?.rowKey;
      const isProbing = rowKey ? probes.has(rowKey) : false;
      walkControls(card, ctrl => {
        const cls = String(ctrl.className ?? '');
        if (cls.includes('mcp-probe-btn')) {
          ctrl.disabled = busy !== null || isProbing;
        } else {
          ctrl.disabled = busy !== null;
        }
      });
    }
  }

  function setBusy(next) {
    busy = next;
    onBusyChange();
    syncAddButton();
    syncControlDisabled();
  }

  function notifyChange() {
    onBusyChange();
    onDirty(isDirty());
  }

  function hasPendingToken() {
    for (const row of rows) {
      if (row.transport !== 'http') continue;
      const val = pendingTokens.get(row.key);
      if (typeof val === 'string' && val.trim()) return true;
    }
    return false;
  }

  function isDirty() {
    if (!loaded) return false;
    return canonicalRows(rows) !== baseline || hasPendingToken();
  }

  function connectionChanged(row) {
    if (!row.savedId) return true;
    if (row.id.trim() !== row.savedId) return true;
    if (row.transport === 'http' && (pendingTokens.get(row.key) ?? '').trim()) return true;
    if (row.transport === 'http' && row.clearBearerToken) return true;
    return canonicalRows([row], {connectionOnly: true}) !== baselineBySavedId.get(row.savedId);
  }

  function toRow(item) {
    rowSeq += 1;
    const defaultMs = limits?.default_timeout_ms ?? DEFAULT_TIMEOUT_MS;
    const transport = item?.transport === 'stdio' ? 'stdio' : 'http';
    // One KEY=VALUE per line cannot represent embedded newlines or outer spaces.
    const envJson = Object.values(item?.env ?? {}).some(value =>
      typeof value === 'string' && (/[\r\n]/.test(value) || value !== value.trim()));
    return {
      key: 'mcp-row-' + rowSeq,
      savedId: typeof item?.id === 'string' ? item.id : null,
      id: typeof item?.id === 'string' ? item.id : '',
      displayName: typeof item?.display_name === 'string' ? item.display_name : '',
      transport,
      enabled: item?.enabled !== false,
      command: typeof item?.command === 'string' ? item.command : '',
      argsText: formatArgsText(item?.args),
      cwd: typeof item?.cwd === 'string' ? item.cwd : '',
      envJson,
      envText: envJson ? JSON.stringify(item.env, null, 2) : formatKeyValueLines(item?.env, '='),
      url: typeof item?.url === 'string' ? item.url : '',
      headersText: formatKeyValueLines(item?.headers, ':'),
      bearerTokenEnv: typeof item?.bearer_token_env === 'string' ? item.bearer_token_env : '',
      bearerTokenSource: typeof item?.bearer_token_source === 'string' ? item.bearer_token_source : 'none',
      hasBearerToken: !!item?.has_bearer_token,
      clearBearerToken: false,
      timeoutSec: timeoutMsToSecText(item?.timeout_ms, defaultMs),
      status: typeof item?.status === 'string' ? item.status : (item?.enabled === false ? 'disabled' : 'disconnected'),
      lastError: typeof item?.last_error === 'string' && item.last_error ? item.last_error : null,
      tools: Array.isArray(item?.tools) ? item.tools : [],
      serverName: typeof item?.server_name === 'string' ? item.server_name : null,
      serverVersion: typeof item?.server_version === 'string' ? item.server_version : null,
      probe: null,
      advancedOpen: false,
      toolsOpen: false,
    };
  }

  function applyResponse(res) {
    // Older Cores reject unknown save fields, even when empty.
    limits.max_display_name_chars = undefined;
    if (res?.limits && typeof res.limits === 'object') {
      limits = {...limits, ...res.limits};
    }
    revision = typeof res?.revision === 'number' ? res.revision : 0;
    source = typeof res?.source === 'string' ? res.source : 'toml';
    warning = typeof res?.warning === 'string' && res.warning ? res.warning : null;
    const list = Array.isArray(res?.servers) ? res.servers : [];
    rows = list.map(toRow);
    pendingTokens.clear();
    baselineBySavedId.clear();
    for (const row of rows) {
      if (row.savedId) baselineBySavedId.set(row.savedId, canonicalRows([row], {connectionOnly: true}));
    }
    baseline = canonicalRows(rows);
    loaded = true;
    revisionRejected = false;
  }

  function syncAddButton() {
    const btn = $('mcp-add-btn');
    if (!btn) return;
    const atLimit = rows.length >= (limits?.max_servers ?? 32);
    btn.disabled = !loaded || busy !== null || atLimit;
    btn.title = atLimit ? `最多配置 ${limits?.max_servers ?? 32} 个 MCP 服务` : '';
  }

  function updateCardHeader(row, refs) {
    const idLabel = row.id.trim() || '新 MCP 服务';
    if (refs.nameInput) refs.nameInput.placeholder = row.id.trim() || '输入服务名称';
    else refs.title.textContent = row.displayName.trim() || idLabel;
    const meta = STATUS_META[row.status] ?? STATUS_META.disconnected;
    if (refs.dot) {
      refs.dot.className = 'mcp-status-dot ' + meta.cls;
      refs.dot.title = meta.label;
    }
    if (refs.badge) {
      const count = row.tools.length;
      const summary = row.status === 'ready' && count > 0
        ? `已连接 · ${count} 个工具`
        : meta.label;
      refs.badge.textContent = row.savedId && connectionChanged(row) ? '已保存配置：' + summary : summary;
      refs.badge.className = 'badge mcp-status-badge ' + meta.cls;
    }
  }

  function buildCard(document, row) {
    const card = el(document, 'article', 'card mcp-server-card');
    card.dataset.rowKey = row.key;
    const refs = {};

    // An edit retires only this card's test. Keep the input node and caret.
    function edited() {
      if (probes.delete(row.key)) {
        probeBtn.disabled = busy !== null;
        probeBtn.textContent = '测试 / 刷新';
      }
      row.probe = null;
      if (refs.result) {
        refs.result.replaceChildren();
        refs.result.hidden = true;
      }
      updateCardHeader(row, refs);
      notifyChange();
    }

    // Header row: status dot + title + transport pill + status/tool count + toggle + test + delete
    const head = el(document, 'div', 'mcp-card-head');
    const titleGroup = el(document, 'div', 'mcp-card-title');
    refs.dot = el(document, 'span', 'mcp-status-dot');
    refs.dot.setAttribute('aria-hidden', 'true');
    if (limits.max_display_name_chars) {
      refs.title = el(document, 'label', 'mcp-name');
      const input = el(document, 'input');
      refs.nameInput = input;
      input.id = row.key + '-display-name';
      input.type = 'text';
      input.autocomplete = 'off';
      input.disabled = busy !== null;
      input.value = row.displayName;
      input.setAttribute('aria-label', 'MCP 服务显示名称');
      refs.title.title = '编辑显示名称，留空使用服务 ID';
      refs.title.htmlFor = input.id;
      let original = row.displayName;
      input.onfocus = () => { original = row.displayName; };
      input.onblur = () => { input.value = row.displayName = row.displayName.trim(); };
      input.oninput = () => {
        row.displayName = input.value;
        notifyChange();
      };
      input.onkeydown = event => {
        if (event.isComposing || !['Enter', 'Escape'].includes(event.key)) return;
        event.preventDefault();
        if (event.key === 'Escape') {
          input.value = row.displayName = original;
          notifyChange();
        }
        input.blur();
      };
      refs.title.append(input, uiIcon(document, 'edit'));
    } else {
      refs.title = el(document, 'h4', '');
    }
    const kindBadge = el(document, 'span', 'badge mcp-transport-badge', row.transport === 'stdio' ? 'stdio' : 'HTTP');
    refs.badge = el(document, 'span', 'badge mcp-status-badge');
    titleGroup.append(refs.dot, refs.title, kindBadge, refs.badge);
    updateCardHeader(row, refs);

    const headActions = el(document, 'div', 'mcp-card-actions');
    const enableLabel = el(document, 'label', 'check mcp-enable-check');
    const enableInput = el(document, 'input', 'settings-toggle-input');
    enableInput.type = 'checkbox';
    enableInput.setAttribute('role', 'switch');
    enableInput.checked = row.enabled;
    enableInput.disabled = busy !== null;
    enableInput.setAttribute('aria-label', '启用 MCP 服务');
    enableInput.onchange = () => {
      row.enabled = !!enableInput.checked;
      edited();
    };
    enableLabel.append(enableInput, ' 启用');

    const probeBtn = el(document, 'button', 'secondary mcp-probe-btn', probes.has(row.key) ? '测试中…' : '测试 / 刷新');
    probeBtn.type = 'button';
    probeBtn.hidden = !mcpRefreshSupported(state);
    probeBtn.disabled = busy !== null || probes.has(row.key);
    probeBtn.onclick = () => { void probeServer(row); };

    const deleteBtn = el(document, 'button', 'danger mcp-delete-btn', '删除');
    deleteBtn.type = 'button';
    deleteBtn.disabled = busy !== null;
    deleteBtn.onclick = () => {
      rows = rows.filter(item => item.key !== row.key);
      pendingTokens.delete(row.key);
      probes.delete(row.key);
      render();
      notifyChange();
    };

    headActions.append(enableLabel, probeBtn, deleteBtn);
    head.append(titleGroup, headActions);
    card.append(head);

    if (row.lastError) {
      const errNode = el(document, 'p', 'mcp-card-error', '已保存服务：' + row.lastError);
      errNode.setAttribute('role', 'status');
      card.append(errNode);
    }
    if (row.probe) {
      refs.result = el(document, 'div', '');
      const noteNode = el(document, 'p', row.probe.error ? 'mcp-card-error' : 'hint mcp-card-note', row.probe.note);
      noteNode.setAttribute('role', 'status');
      refs.result.append(noteNode);
      if (row.probe.tools?.length) appendTools(document, refs.result, row.probe, '草稿测试工具');
      card.append(refs.result);
    }

    // Primary fields (strictly essential 2 rows)
    const grid = el(document, 'div', 'settings-grid mcp-primary-grid');

    const idField = el(document, 'div', 'settings-field');
    const idLabel = el(document, 'label', '', '服务 ID');
    const idInputId = `${row.key}-id`;
    idLabel.htmlFor = idInputId;
    const idInput = el(document, 'input', '');
    idInput.id = idInputId;
    idInput.type = 'text';
    idInput.autocomplete = 'off';
    idInput.spellcheck = false;
    idInput.placeholder = '例如 devbox';
    idInput.value = row.id;
    idInput.disabled = busy !== null;
    idInput.oninput = () => {
      row.id = idInput.value;
      edited();
    };
    idField.append(idLabel, idInput);

    const transportField = el(document, 'div', 'settings-field');
    const transportLabel = el(document, 'label', '', '连接方式');
    const transportId = `${row.key}-transport`;
    transportLabel.htmlFor = transportId;
    const transportSelect = el(document, 'select', '');
    transportSelect.id = transportId;
    transportSelect.disabled = busy !== null;
    transportSelect.append(
      option('http', 'HTTP / SSE'),
      option('stdio', '本地进程（stdio）'),
    );
    transportSelect.value = row.transport;
    transportSelect.onchange = () => {
      row.transport = transportSelect.value === 'stdio' ? 'stdio' : 'http';
      if (row.transport === 'stdio') {
        pendingTokens.delete(row.key);
        row.clearBearerToken = false;
      }
      edited();
      render();
    };
    transportField.append(transportLabel, transportSelect);
    grid.append(idField, transportField);

    if (row.transport === 'stdio') {
      const cmdField = el(document, 'div', 'settings-field');
      const cmdLabel = el(document, 'label', '', '启动命令');
      const cmdId = `${row.key}-command`;
      cmdLabel.htmlFor = cmdId;
      const cmdInput = el(document, 'input', '');
      cmdInput.id = cmdId;
      cmdInput.type = 'text';
      cmdInput.autocomplete = 'off';
      cmdInput.spellcheck = false;
      cmdInput.placeholder = 'npx 或 /usr/bin/mcp-server';
      cmdInput.value = row.command;
      cmdInput.disabled = busy !== null;
      cmdInput.oninput = () => {
        row.command = cmdInput.value;
        edited();
      };
      cmdField.append(cmdLabel, cmdInput);

      const argsField = el(document, 'div', 'settings-field');
      const argsLabel = el(document, 'label', '', '命令参数');
      const argsId = `${row.key}-args`;
      argsLabel.htmlFor = argsId;
      const argsInput = el(document, 'input', '');
      argsInput.id = argsId;
      argsInput.type = 'text';
      argsInput.autocomplete = 'off';
      argsInput.spellcheck = false;
      argsInput.placeholder = '-y @modelcontextprotocol/server-filesystem /tmp';
      argsInput.value = row.argsText;
      argsInput.disabled = busy !== null;
      argsInput.oninput = () => {
        row.argsText = argsInput.value;
        edited();
      };
      argsField.append(argsLabel, argsInput);
      grid.append(cmdField, argsField);
    } else {
      const urlField = el(document, 'div', 'settings-field');
      const urlLabel = el(document, 'label', '', '服务地址');
      const urlId = `${row.key}-url`;
      urlLabel.htmlFor = urlId;
      const urlInput = el(document, 'input', '');
      urlInput.id = urlId;
      urlInput.type = 'url';
      urlInput.autocomplete = 'off';
      urlInput.spellcheck = false;
      urlInput.placeholder = 'http://127.0.0.1:8080/mcp';
      urlInput.value = row.url;
      urlInput.disabled = busy !== null;
      urlInput.oninput = () => {
        row.url = urlInput.value;
        edited();
      };
      urlField.append(urlLabel, urlInput);

      const tokenField = el(document, 'div', 'settings-field');
      const tokenLabel = el(document, 'label', '', '认证令牌（可选）');
      const tokenId = `${row.key}-token`;
      tokenLabel.htmlFor = tokenId;
      const tokenInput = el(document, 'input', '');
      tokenInput.id = tokenId;
      tokenInput.type = 'password';
      tokenInput.autocomplete = 'new-password';
      tokenInput.spellcheck = false;
      tokenInput.placeholder = row.hasBearerToken && row.bearerTokenSource === 'file' && !row.clearBearerToken
        ? '已保存密钥，留空保持不变'
        : 'Bearer Token（只写不回显）';
      tokenInput.value = pendingTokens.get(row.key) ?? '';
      tokenInput.disabled = busy !== null;
      let clearInput = null;
      tokenInput.oninput = () => {
        const val = tokenInput.value;
        if (val) {
          pendingTokens.set(row.key, val);
          row.clearBearerToken = false;
          if (clearInput) clearInput.checked = false;
        } else {
          pendingTokens.delete(row.key);
        }
        edited();
      };
      tokenField.append(tokenLabel, tokenInput);

      if (row.hasBearerToken && row.bearerTokenSource === 'file') {
        const clearLabel = el(document, 'label', 'check mcp-clear-token');
        clearInput = el(document, 'input', '');
        clearInput.type = 'checkbox';
        clearInput.checked = row.clearBearerToken;
        clearInput.disabled = busy !== null;
        clearInput.onchange = () => {
          row.clearBearerToken = !!clearInput.checked;
          if (row.clearBearerToken) {
            pendingTokens.delete(row.key);
            tokenInput.value = '';
          }
          edited();
        };
        clearLabel.append(clearInput, ' 清除已保存密钥');
        tokenField.append(clearLabel);
      } else if (row.bearerTokenSource === 'env' && row.bearerTokenEnv) {
        tokenField.append(el(document, 'p', 'hint', `当前来自环境变量 ${row.bearerTokenEnv}`));
      }
      grid.append(urlField, tokenField);
    }

    card.append(grid);

    // Collapsed advanced options (always closed by default)
    const adv = el(document, 'details', 'settings-advanced');
    adv.open = !!row.advancedOpen;
    adv.ontoggle = () => { row.advancedOpen = !!adv.open; };
    adv.append(el(document, 'summary', '', '高级选项'));

    const advGrid = el(document, 'div', 'settings-grid');
    if (row.transport === 'stdio') {
      const cwdField = el(document, 'div', 'settings-field');
      const cwdLabel = el(document, 'label', '', '工作目录（可选）');
      const cwdId = `${row.key}-cwd`;
      cwdLabel.htmlFor = cwdId;
      const cwdInput = el(document, 'input', '');
      cwdInput.id = cwdId;
      cwdInput.type = 'text';
      cwdInput.autocomplete = 'off';
      cwdInput.spellcheck = false;
      cwdInput.placeholder = '默认使用当前目录';
      cwdInput.value = row.cwd;
      cwdInput.disabled = busy !== null;
      cwdInput.oninput = () => {
        row.cwd = cwdInput.value;
        edited();
      };
      cwdField.append(cwdLabel, cwdInput);
      advGrid.append(cwdField);
    } else {
      const envTokenField = el(document, 'div', 'settings-field');
      const envTokenLabel = el(document, 'label', '', '令牌环境变量名（可选）');
      const envTokenId = `${row.key}-bearer-env`;
      envTokenLabel.htmlFor = envTokenId;
      const envTokenInput = el(document, 'input', '');
      envTokenInput.id = envTokenId;
      envTokenInput.type = 'text';
      envTokenInput.autocomplete = 'off';
      envTokenInput.spellcheck = false;
      envTokenInput.placeholder = '例如 MCP_API_TOKEN';
      envTokenInput.value = row.bearerTokenEnv;
      envTokenInput.disabled = busy !== null;
      envTokenInput.oninput = () => {
        row.bearerTokenEnv = envTokenInput.value;
        edited();
      };
      envTokenField.append(envTokenLabel, envTokenInput);
      advGrid.append(envTokenField);
    }

    const timeoutField = el(document, 'div', 'settings-field');
    const timeoutLabel = el(document, 'label', '', '单次超时（秒）');
    const timeoutId = `${row.key}-timeout`;
    timeoutLabel.htmlFor = timeoutId;
    const timeoutInput = el(document, 'input', '');
    timeoutInput.id = timeoutId;
    timeoutInput.type = 'number';
    timeoutInput.step = '0.001';
    timeoutInput.min = String(Math.round((limits?.min_timeout_ms ?? MIN_TIMEOUT_MS) / 1000));
    timeoutInput.max = String(Math.round((limits?.max_timeout_ms ?? MAX_TIMEOUT_MS) / 1000));
    timeoutInput.placeholder = String(Math.round((limits?.default_timeout_ms ?? DEFAULT_TIMEOUT_MS) / 1000));
    timeoutInput.value = row.timeoutSec;
    timeoutInput.disabled = busy !== null;
    timeoutInput.oninput = () => {
      row.timeoutSec = timeoutInput.value;
      edited();
    };
    timeoutField.append(timeoutLabel, timeoutInput);
    advGrid.append(timeoutField);
    adv.append(advGrid);

    if (row.transport === 'stdio') {
      const envField = el(document, 'div', 'settings-field');
      const envLabel = el(document, 'label', '', row.envJson ? '环境变量（JSON 对象，保留换行和空格）' : '环境变量（每行 KEY=VALUE）');
      const envId = `${row.key}-env`;
      envLabel.htmlFor = envId;
      const envArea = el(document, 'textarea', '');
      envArea.id = envId;
      envArea.rows = 3;
      envArea.autocomplete = 'off';
      envArea.spellcheck = false;
      envArea.placeholder = row.envJson ? '{}' : 'KEY=VALUE';
      envArea.value = row.envText;
      envArea.disabled = busy !== null;
      envArea.oninput = () => {
        row.envText = envArea.value;
        edited();
      };
      envField.append(envLabel, envArea);
      adv.append(envField);
    } else {
      const hdrField = el(document, 'div', 'settings-field');
      const hdrLabel = el(document, 'label', '', '自定义请求头（每行 Name: Value）');
      const hdrId = `${row.key}-headers`;
      hdrLabel.htmlFor = hdrId;
      const hdrArea = el(document, 'textarea', '');
      hdrArea.id = hdrId;
      hdrArea.rows = 3;
      hdrArea.autocomplete = 'off';
      hdrArea.spellcheck = false;
      hdrArea.placeholder = 'X-Tenant-Id: dev';
      hdrArea.value = row.headersText;
      hdrArea.disabled = busy !== null;
      hdrArea.oninput = () => {
        row.headersText = hdrArea.value;
        edited();
      };
      hdrField.append(hdrLabel, hdrArea);
      adv.append(hdrField);
    }

    card.append(adv);
    appendTools(document, card, row, '已保存服务工具');
    return card;
  }

  function appendTools(document, card, row, label) {
    // Discovered tools list (collapsed by default, only shown when tools exist)
    if (row.tools.length > 0) {
      const toolsDetails = el(document, 'details', 'settings-advanced mcp-tools-details');
      toolsDetails.open = !!row.toolsOpen;
      toolsDetails.ontoggle = () => { row.toolsOpen = !!toolsDetails.open; };
      toolsDetails.append(el(document, 'summary', '', `${label}（${row.tools.length}）`));
      const list = el(document, 'ul', 'mcp-tools-list');
      for (const tool of row.tools) {
        const li = el(document, 'li', 'mcp-tool-item');
        const headLine = el(document, 'div', 'mcp-tool-head');
        headLine.append(el(document, 'code', 'mcp-tool-name', String(tool?.name ?? '')));
        headLine.append(el(
          document,
          'span',
          tool?.read_only ? 'badge mcp-tool-policy is-ro' : 'badge mcp-tool-policy is-rw',
          tool?.read_only ? '只读 · 自动' : '需审批',
        ));
        li.append(headLine);
        if (typeof tool?.description === 'string' && tool.description.trim()) {
          li.append(el(document, 'p', 'hint mcp-tool-desc', clipped(tool.description.trim(), 160)));
        }
        list.append(li);
      }
      toolsDetails.append(list);
      card.append(toolsDetails);
    }
  }

  function render() {
    const document = docOf();
    const listHost = $('mcp-servers');
    const empty = $('mcp-empty');
    const warnNode = $('mcp-warning');
    if (warnNode) {
      warnNode.textContent = warning ?? '';
      warnNode.hidden = !warning;
    }
    if (empty) empty.hidden = !loaded || rows.length > 0;
    syncAddButton();
    if (!document || !listHost) return;
    listHost.replaceChildren();
    for (const row of rows) {
      listHost.append(buildCard(document, row));
    }
  }

  function isCurrentRequest(seq, epoch) {
    return seq === requestSeq && state?.authenticated === true && state?.connectionEpoch === epoch;
  }

  function handleUnauthorized(error) {
    if (error?.status === 401) onError(error, 'settings-status');
  }

  async function load() {
    const seq = ++requestSeq;
    const epoch = state?.connectionEpoch;
    setBusy('load');
    onStatus('正在读取 MCP 服务配置…', '');
    try {
      const res = await callGlobalOrScopedRpc(state, rpc, 'mcp.settings.get', {}, undefined, MCP_CAPABILITIES);
      if (!isCurrentRequest(seq, epoch)) return false;
      applyResponse(res);
      render();
      notifyChange();
      onStatus('', '');
      return true;
    } catch (error) {
      if (!isCurrentRequest(seq, epoch)) return false;
      const text = humanizeError(error);
      onStatus('读取 MCP 配置失败：' + text, 'is-error');
      handleUnauthorized(error);
      return false;
    } finally {
      if (seq === requestSeq) setBusy(null);
    }
  }

  async function save() {
    if (!loaded || busy !== null) return false;
    const seenIds = new Set();
    const payload = [];
    for (const row of rows) {
      const checked = validateAndBuildInput(row, pendingTokens.get(row.key), limits);
      if (!checked.ok) {
        onStatus(checked.error, 'is-error');
        return false;
      }
      if (seenIds.has(checked.payload.id)) {
        onStatus(`存在重复的服务 ID「${checked.payload.id}」。`, 'is-error');
        return false;
      }
      if (limits.max_display_name_chars) {
        const name = row.displayName.trim();
        if (Array.from(name).length > limits.max_display_name_chars || /[\x00-\x1f\x7f]/.test(name)) {
          onStatus('显示名称不能包含控制字符，最多 ' + limits.max_display_name_chars + ' 个字符。', 'is-error');
          $(row.key + '-display-name')?.focus?.();
          return false;
        }
        checked.payload.display_name = name;
      }
      seenIds.add(checked.payload.id);
      payload.push(checked.payload);
    }
    const seq = ++requestSeq;
    const epoch = state?.connectionEpoch;
    setBusy('save');
    onStatus('正在保存并连接 MCP 服务…', '');
    try {
      const res = await callGlobalOrScopedRpc(
        state,
        rpc,
        'mcp.settings.save',
        {expected_revision: revision ?? 0, servers: payload},
        undefined,
        MCP_CAPABILITIES,
      );
      if (!isCurrentRequest(seq, epoch)) return false;
      applyResponse(res);
      render();
      notifyChange();
      const readyCount = rows.filter(r => r.status === 'ready').length;
      const errCount = rows.filter(r => r.status === 'error').length;
      const connCount = rows.filter(r => r.status === 'connecting').length;
      const parts = ['已保存 MCP 配置'];
      if (readyCount > 0) parts.push(`${readyCount} 个已连接`);
      if (connCount > 0) parts.push(`${connCount} 个正在后台连接`);
      if (errCount > 0) parts.push(`${errCount} 个连接失败`);
      onStatus(parts.join(' · ') + '。', errCount > 0 ? 'is-error' : 'is-ok');
      return true;
    } catch (error) {
      if (!isCurrentRequest(seq, epoch)) return false;
      if (isRevisionConflict(error)) {
        revisionRejected = true;
        onStatus('MCP 配置已被其他窗口修改，请点击「重新读取」后再保存。', 'is-error');
        onBusyChange();
      } else {
        onStatus('保存 MCP 配置失败：' + humanizeError(error), 'is-error');
        handleUnauthorized(error);
      }
      return false;
    } finally {
      if (seq === requestSeq) setBusy(null);
    }
  }

  async function reset() {
    if (!loaded || busy !== null) return false;
    if (typeof globalThis.confirm === 'function'
      && !globalThis.confirm('恢复为服务端启动配置（TOML），并清除 WebUI 保存的 MCP 覆盖配置与密钥？')) {
      return false;
    }
    const seq = ++requestSeq;
    const epoch = state?.connectionEpoch;
    setBusy('reset');
    onStatus('正在恢复 MCP 启动配置…', '');
    try {
      const res = await callGlobalOrScopedRpc(
        state,
        rpc,
        'mcp.settings.reset',
        {expected_revision: revision ?? 0},
        undefined,
        MCP_CAPABILITIES,
      );
      if (!isCurrentRequest(seq, epoch)) return false;
      applyResponse(res);
      render();
      notifyChange();
      onStatus('已恢复 MCP 启动配置。', 'is-ok');
      return true;
    } catch (error) {
      if (!isCurrentRequest(seq, epoch)) return false;
      if (isRevisionConflict(error)) {
        revisionRejected = true;
        onStatus('MCP 配置版本已变更，请先「重新读取」。', 'is-error');
        onBusyChange();
      } else {
        onStatus('恢复 MCP 配置失败：' + humanizeError(error), 'is-error');
        handleUnauthorized(error);
      }
      return false;
    } finally {
      if (seq === requestSeq) setBusy(null);
    }
  }

  async function probeServer(row) {
    if (!row || busy !== null || probes.has(row.key)) return false;
    const useSaved = !!row.savedId && !connectionChanged(row);
    let params;
    if (useSaved) {
      params = {server_id: row.savedId};
    } else {
      const checked = validateAndBuildInput(row, pendingTokens.get(row.key), limits, {allowEmptyId: true});
      if (!checked.ok) {
        row.probe = {note: checked.error, error: true};
        render();
        onStatus(checked.error, 'is-error');
        return false;
      }
      params = {draft: checked.payload};
    }
    const seq = requestSeq;
    const epoch = state?.connectionEpoch;
    const ticket = {};
    probes.set(row.key, ticket);
    const current = () => probes.get(row.key) === ticket && isCurrentRequest(seq, epoch);
    row.probe = null;
    render();
    try {
      const res = await callGlobalOrScopedRpc(
        state,
        rpc,
        'mcp.server.refresh',
        params,
        REFRESH_RPC_TIMEOUT_MS,
        [MCP_REFRESH_CAPABILITY],
      );
      if (!current()) return false;
      const server = res?.server ?? res;
      const tools = Array.isArray(server?.tools) ? server.tools : [];
      const error = typeof server?.last_error === 'string' ? server.last_error : null;
      if (useSaved) {
        row.status = typeof server?.status === 'string' ? server.status : (res?.ok ? 'ready' : 'error');
        row.lastError = error;
        row.tools = tools;
        if (res?.ok) row.probe = {note: `刷新成功，共发现 ${tools.length} 个工具。`};
      } else {
        row.probe = res?.ok
          ? {note: `测试通过，共发现 ${tools.length} 个工具（点击「保存 MCP 服务」生效）。`, tools}
          : {note: error || '测试失败。', error: true};
      }
      return !!res?.ok;
    } catch (error) {
      if (!current()) return false;
      row.probe = {note: humanizeError(error), error: true};
      handleUnauthorized(error);
      return false;
    } finally {
      if (probes.get(row.key) === ticket) {
        probes.delete(row.key);
        if (isCurrentRequest(seq, epoch)) render();
      }
    }
  }

  function addServer() {
    if (!loaded || busy !== null) return null;
    if (rows.length >= (limits?.max_servers ?? 32)) return null;
    rowSeq += 1;
    const row = {
      key: 'mcp-row-' + rowSeq,
      savedId: null,
      id: '',
      displayName: '',
      transport: 'http',
      enabled: true,
      command: '',
      argsText: '',
      cwd: '',
      envText: '',
      url: '',
      headersText: '',
      bearerTokenEnv: '',
      bearerTokenSource: 'none',
      hasBearerToken: false,
      clearBearerToken: false,
      timeoutSec: '',
      status: 'unsaved',
      lastError: null,
      tools: [],
      serverName: null,
      serverVersion: null,
      probe: null,
      advancedOpen: false,
      toolsOpen: false,
    };
    rows.push(row);
    render();
    notifyChange();
    ($(row.key + '-display-name') ?? $(row.key + '-id'))?.focus?.();
    return row;
  }

  function clearSecrets() {
    let changed = pendingTokens.size > 0;
    for (const row of rows) {
      if (pendingTokens.delete(row.key)) {
        row.probe = null;
        probes.delete(row.key);
      }
      const input = $(`${row.key}-token`);
      if (input && input.value) {
        input.value = '';
        changed = true;
      }
    }
    if (changed) { render(); notifyChange(); }
  }

  function clear() {
    requestSeq += 1;
    loaded = false;
    busy = null;
    revision = null;
    source = null;
    warning = null;
    rows = [];
    baseline = '[]';
    revisionRejected = false;
    pendingTokens.clear();
    probes.clear();
    baselineBySavedId.clear();
    $('mcp-servers')?.replaceChildren();
    const warnNode = $('mcp-warning');
    if (warnNode) { warnNode.textContent = ''; warnNode.hidden = true; }
    const empty = $('mcp-empty');
    if (empty) empty.hidden = true;
  }

  const addBtn = $('mcp-add-btn');
  if (addBtn) addBtn.onclick = () => addServer();

  function collapseDetails() {
    for (const row of rows) {
      row.advancedOpen = false;
      row.toolsOpen = false;
    }
  }

  function invalidate() {
    requestSeq += 1;
    probes.clear();
    if (busy !== null) setBusy(null);
    else syncControlDisabled();
  }

  return {
    load,
    save,
    reset,
    render,
    clear,
    clearSecrets,
    collapseDetails,
    invalidate,
    addServer,
    probeServer,
    isLoaded: () => loaded,
    isBusy: () => busy !== null,
    pendingOperation: () => busy,
    isDirty,
    hasRevisionConflict: () => revisionRejected,
    draft: () => rows,
    source: () => source,
  };
}
