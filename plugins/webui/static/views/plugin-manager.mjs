import {browserDependency} from '../browser-dependency.mjs';
import {el} from '../renderers/safe.mjs';
import {callGlobalOrScopedRpc, humanizeError} from '../rpc.mjs';
import {cancelStatusAutoClear, scheduleStatusAutoClear, STATUS_AUTO_CLEAR_MS} from './dom.mjs';

const ERROR_MESSAGES = Object.freeze({
  plugin_protected: '内置受保护插件不允许禁用、卸载或覆盖。',
  plugin_already_installed: '该插件已安装，如需升级请使用「更新」。',
  plugin_not_found: '未找到对应已安装插件，请先刷新列表。',
  plugin_limit_reached: '已安装插件数量达到上限。',
  plugin_revision_mismatch: '插件列表已被其他操作更新，请刷新后重试。',
  plugin_config_revision_mismatch: '插件配置已被其他操作更新，请重新打开详情后重试。',
  plugin_id_mismatch: '目标清单的插件 ID 与当前插件不一致。',
  plugin_managed_by_ingress_settings: '内置 WebUI 请在下方「高级：内置 WebUI 启动设置」中修改。',
  plugin_registry_corrupt: '插件注册表文件损坏，已阻止写入；请先检查或备份 registry.json。',
  path_must_be_absolute: '请输入绝对路径（例如 /path/to/plugin）。',
  manifest_not_found: '指定路径不存在或缺少 plugin.json。',
  invalid_manifest_path: '路径必须指向插件目录或 plugin.json 文件。',
  manifest_oversized: 'plugin.json 超出 256 KiB 限制。',
  invalid_manifest_json: 'plugin.json 解析失败，请检查 JSON 语法与必填字段。',
  invalid_plugin_id: '插件 ID 格式无效（仅允许小写字母、数字及 . _ -）。',
  invalid_plugin_kind: '插件类型无效（仅支持 ingress / provider / tool / workspace；预览界面由 WebUI 负责）。',
  display_in_non_ui_plugin: '非接入类插件不允许声明预览/显示能力（display_aware）。',
  invalid_config_schema: '插件 config_schema 定义无效。',
  unknown_config_property: '包含未在 Schema 中声明的配置项。',
  missing_required_config: '缺少必填配置项。',
  invalid_config_value: '配置值不符合 Schema 校验要求。',
  plugin_disabled: '插件当前已禁用，请先启用后再启动。',
  plugin_oneshot_not_daemon: '该插件为按次调用（oneshot）模式，无需常驻启动。',
  plugin_spawn_failed: '插件进程启动失败，请检查启动命令、入口脚本与日志。',
  plugin_managed_by_ingress_host: '内置 WebUI 由接入宿主托管，请在下方高级面板中执行重启。',
});

function formatError(error) {
  const code = error?.data?.code;
  if (typeof code === 'string' && Object.hasOwn(ERROR_MESSAGES, code)) {
    const field = error?.data?.field;
    return field && code.includes('config') ? `${ERROR_MESSAGES[code]}（${field}）` : ERROR_MESSAGES[code];
  }
  return humanizeError(error);
}
import {pluginRegistryDomain, pluginRegistryOperationSupported, pluginRegistrySupported} from '../state.mjs';

const KIND_LABELS = Object.freeze({
  ingress: '接入',
  provider: '模型',
  tool: '工具',
  workspace: '工作区',
  preview: '预览（已弃用）',
});

const RUNTIME_LABELS = Object.freeze({
  running: '运行中',
  starting: '启动中',
  stopping: '停止中',
  restarting: '重启中',
  backoff: '重试中',
  ready: '就绪',
  stopped: '未运行',
  failed: '异常',
  error: '异常',
});

const WARNING_LABELS = Object.freeze({
  plugin_registry_corrupt: '插件注册表文件损坏，已只读降级；请先修复或备份 data_dir/plugins/registry.json。',
  plugin_registry_oversized: '插件注册表超出大小上限。',
  plugin_registry_insecure: '插件目录或注册表权限异常（非私有目录或为符号链接）。',
  plugin_registry_unreadable: '无法读取插件注册表文件。',
  plugin_registry_unsupported_version: '插件注册表版本不受当前 Core 支持。',
});

const text = (value, fallback = '—') =>
  typeof value === 'string' && value.trim() ? value : Number.isFinite(value) ? String(value) : fallback;

function plain(value) {
  return !!value && typeof value === 'object' && !Array.isArray(value);
}

function warningText(code) {
  if (typeof code !== 'string') return String(code ?? '');
  if (Object.hasOwn(WARNING_LABELS, code)) return WARNING_LABELS[code];
  if (code.startsWith('platform_mismatch:')) return '平台不匹配：' + code.slice('platform_mismatch:'.length).trim();
  if (code.startsWith('missing_entry_script:')) return '未找到入口脚本：' + code.slice('missing_entry_script:'.length).trim();
  if (code.startsWith('missing_command:')) return '未找到启动命令：' + code.slice('missing_command:'.length).trim();
  if (code.startsWith('config_incompatible:')) return '已有配置项与新 Schema 不兼容：' + code.slice('config_incompatible:'.length);
  if (code.startsWith('config_unknown_key:')) return '已有配置项在新 Schema 中未声明：' + code.slice('config_unknown_key:'.length);
  return code;
}

function kindLabel(kind) {
  return Object.hasOwn(KIND_LABELS, kind) ? KIND_LABELS[kind] : text(kind);
}

function runtimeLabel(plugin) {
  if (plugin?.source_missing) return '目录缺失';
  const key = plugin?.runtime_state;
  return Object.hasOwn(RUNTIME_LABELS, key) ? RUNTIME_LABELS[key] : '未知';
}

function runtimeTone(plugin) {
  if (plugin?.source_missing) return 'is-error';
  if (plugin?.runtime_state === 'running' || plugin?.runtime_state === 'ready') return 'is-ok';
  if (plugin?.runtime_state === 'starting' || plugin?.runtime_state === 'stopping' || plugin?.runtime_state === 'backoff' || plugin?.runtime_state === 'restarting') return 'pm-badge-restart';
  if (plugin?.runtime_state === 'failed' || plugin?.runtime_state === 'error') return 'is-error';
  return '';
}

function originLabel(plugin) {
  if (plugin?.protected) return '内置受保护';
  if (plugin?.origin === 'preset') return '内置预置';
  if (plugin?.origin === 'builtin') return '内置';
  return '本地目录';
}

function isDaemonActive(plugin) {
  return plugin?.runtime_state === 'running' || plugin?.runtime_state === 'starting' || plugin?.runtime_state === 'backoff';
}

function applySuffix(result) {
  if (result?.hot_reload_error) return `（热重载异常：${result.hot_reload_error}）`;
  if (result?.hot_reloaded === true && result?.restart_required !== true) return '，已热重载生效。';
  return '，重启应用后生效。';
}

function shortDigest(digest) {
  return typeof digest === 'string' && digest.length > 12 ? digest.slice(0, 12) + '…' : text(digest);
}

export function collectSchemaFormValues(schema, controls, clearSecretBoxes) {
  if (!plain(schema) || !plain(schema.properties)) {
    const raw = controls.get('__raw_json')?.value ?? '{}';
    let parsed;
    try {
      parsed = JSON.parse(raw.trim() || '{}');
    } catch {
      return {error: '配置 JSON 格式无效。'};
    }
    if (!plain(parsed)) return {error: '配置必须是 JSON 对象。'};
    return {values: parsed, clearSecrets: []};
  }
  const values = {};
  const clearSecrets = [];
  const required = new Set(Array.isArray(schema.required) ? schema.required : []);
  for (const [key, prop] of Object.entries(schema.properties)) {
    if (!plain(prop)) continue;
    const node = controls.get(key);
    if (!node) continue;
    const label = text(prop.title, key);
    if (prop.secret === true) {
      const clear = !!clearSecretBoxes.get(key)?.checked;
      if (clear) {
        clearSecrets.push(key);
      } else if (typeof node.value === 'string' && node.value.length > 0) {
        values[key] = node.value;
      }
      continue;
    }
    if (prop.type === 'boolean') {
      values[key] = !!node.checked;
      continue;
    }
    if (prop.type === 'array') {
      const lines = String(node.value ?? '')
        .split(/\r?\n/)
        .map(line => line.trim())
        .filter(Boolean);
      if (lines.length) values[key] = lines;
      else if (required.has(key) && prop.default === undefined) return {error: `${label} 不能为空。`};
      continue;
    }
    const raw = String(node.value ?? '');
    if (prop.type === 'integer' || prop.type === 'number') {
      const trimmed = raw.trim();
      if (!trimmed) {
        if (required.has(key) && prop.default === undefined) return {error: `${label} 为必填项。`};
        continue;
      }
      const parsed = Number(trimmed);
      if (!Number.isFinite(parsed)) return {error: `${label} 必须是有效数字。`};
      if (prop.type === 'integer' && !Number.isInteger(parsed)) return {error: `${label} 必须是整数。`};
      if (typeof prop.minimum === 'number' && parsed < prop.minimum) return {error: `${label} 不能小于 ${prop.minimum}。`};
      if (typeof prop.maximum === 'number' && parsed > prop.maximum) return {error: `${label} 不能大于 ${prop.maximum}。`};
      values[key] = parsed;
      continue;
    }
    if (raw === '' && prop.minLength > 0 && prop.default === undefined && !required.has(key)) {
      continue;
    }
    if (raw === '') {
      if (required.has(key) && prop.default === undefined) return {error: `${label} 为必填项。`};
      continue;
    }
    if (typeof prop.minLength === 'number' && [...raw].length < prop.minLength) {
      return {error: `${label} 长度不能少于 ${prop.minLength}。`};
    }
    if (typeof prop.maxLength === 'number' && [...raw].length > prop.maxLength) {
      return {error: `${label} 长度不能超过 ${prop.maxLength}。`};
    }
    values[key] = raw;
  }
  return {values, clearSecrets};
}

export function createPluginManagerView(state, {
  rpc,
  document = globalThis.document,
  confirm = message => typeof globalThis.confirm === 'function' ? globalThis.confirm(message) : true,
  onDraftChange = () => {},
  onOpenLegacyIngress = null,
  onOpenProviderSettings = null,
  onPluginsChanged = null,
} = {}) {
  const $ = id => document.getElementById(id);
  let loaded = false;
  let busy = null;
  let sequence = 0;
  let detailSequence = 0;
  let logsSequence = 0;
  let revision = 0;
  let plugins = [];
  let checkingBrowser = null;
  let bundled = [];
  let warnings = [];
  let restartRequired = false;
  let installOpen = false;
  let inspected = null;
  let selectedId = null;
  let detailConfig = null;
  let detailLogs = null;
  let configControls = new Map();
  let clearSecretBoxes = new Map();
  let configActionButtons = [];
  let renderedConfig = null;
  const fieldValue = node => node.type === 'checkbox' ? !!node.checked : node.value;
  function isDirty() {
    return !!renderedConfig?.fields?.some(([node, initial]) => fieldValue(node) !== initial);
  }
  function allowDiscard() {
    return !isDirty() || confirm('放弃当前插件未保存的配置修改？');
  }

  const current = token => token === sequence && state?.authenticated === true;
  const currentDetail = token => token === detailSequence && state?.authenticated === true;
  const currentLogs = token => token === logsSequence && state?.authenticated === true;
  const callPlugin = (op, params = {}) =>
    callGlobalOrScopedRpc(state, rpc, 'plugin.' + op, params, undefined, ['plugin.' + op]);

  // The host owns installation and configuration. An on-demand tool runs in
  // each worker, so the host's PID, state and process controls are unrelated.
  const workspaceTool = plugin => pluginRegistryDomain(state) === 'host'
    && plugin.kind === 'tool' && plugin.lifecycle === 'daemon' && plugin.autostart === false;

  function isProviderManaged(plugin, config = detailConfig) {
    return plugin?.config_managed_by === 'provider.settings' || config?.managed_by === 'provider.settings';
  }

  function enabledProviderIds() {
    return plugins.filter(plugin => plugin.enabled && isProviderManaged(plugin, null)).map(plugin => plugin.id);
  }

  function notifyPluginsChanged() {
    onPluginsChanged?.(enabledProviderIds());
  }

  function setStatus(id, message, kind = '', options = null) {
    const node = $(id);
    if (!node) return;
    const text = message || '';
    const className = kind ? 'status ' + kind : 'status';
    node.textContent = text;
    node.className = className;
    const delayMs = options && typeof options.autoClearMs === 'number'
      ? options.autoClearMs
      : (kind === 'is-ok' && text ? STATUS_AUTO_CLEAR_MS : 0);
    if (delayMs > 0 && text) scheduleStatusAutoClear(node, text, className, delayMs);
    else cancelStatusAutoClear(node);
  }

  function clear() {
    sequence++;
    detailSequence++;
    logsSequence++;
    loaded = false;
    busy = null;
    revision = 0;
    plugins = [];
    bundled = [];
    warnings = [];
    restartRequired = false;
    installOpen = false;
    inspected = null;
    selectedId = null;
    detailConfig = null;
    detailLogs = null;
    configControls = new Map();
    clearSecretBoxes = new Map();
    configActionButtons = [];
    renderedConfig = null;
    setStatus('pm-status', '');
    setStatus('pm-config-status', '');
    render();
  }

  function syncLegacyDetails(supported) {
    const legacy = $('settings-ingress-legacy-details');
    if (!legacy) return;
    if (!supported) legacy.open = true;
  }

  function renderWarnings() {
    const box = $('pm-warnings');
    if (!box) return;
    box.replaceChildren();
    box.hidden = !warnings.length;
    for (const code of warnings) {
      box.append(el(document, 'p', 'notice is-error', warningText(code)));
    }
  }

  function renderInspectPreview() {
    const preview = $('pm-inspect-preview');
    if (!preview) return;
    preview.replaceChildren();
    if (!inspected?.manifest) {
      preview.hidden = true;
      return;
    }
    preview.hidden = false;
    const m = inspected.manifest;
    const head = el(document, 'div', 'pm-card-head');
    head.append(el(document, 'strong', '', text(m.title, m.name)));
    head.append(el(document, 'span', 'badge', 'v' + text(m.version)));
    head.append(el(document, 'span', 'badge', kindLabel(m.kind)));
    if (inspected.protected_conflict) head.append(el(document, 'span', 'badge is-error', '保留 ID 冲突'));
    else if (inspected.already_installed) head.append(el(document, 'span', 'badge', '已安装 v' + text(inspected.installed_version)));
    preview.append(head);
    if (m.description) preview.append(el(document, 'p', 'hint', m.description));
    const meta = el(document, 'p', 'hint pm-meta-line',
      `ID: ${m.id} · 命令: ${m.command}${Array.isArray(m.args) && m.args.length ? ' ' + m.args.join(' ') : ''}`
      + ` · 摘要: ${shortDigest(inspected.manifest_digest)}`);
    meta.title = `${inspected.source_dir || ''}\nSHA-256: ${inspected.manifest_digest || ''}`;
    preview.append(meta);
    if (Array.isArray(m.capabilities) && m.capabilities.length) {
      preview.append(el(document, 'p', 'hint pm-meta-line', '能力：' + m.capabilities.join(', ')));
    }
    const pTools = Array.isArray(m.provides?.tools) ? m.provides.tools : [];
    if (pTools.length) {
      preview.append(el(document, 'p', 'hint pm-meta-line', '声明工具（' + pTools.length + '）：' + pTools.map(t => t.name).join(', ')));
    }
    const pMedia = Array.isArray(m.provides?.media_types) ? m.provides.media_types : [];
    if (pMedia.length) {
      preview.append(el(document, 'p', 'hint pm-meta-line', '处理格式：' + pMedia.join(' ')));
    }
    const pProvs = Array.isArray(m.provides?.providers) ? m.provides.providers : [];
    if (pProvs.length) {
      preview.append(el(document, 'p', 'hint pm-meta-line', '服务商协议：' + pProvs.map(p => p.id + ' (' + p.protocol + ')').join(', ')));
    }
    if (Array.isArray(inspected.warnings) && inspected.warnings.length) {
      for (const w of inspected.warnings) {
        preview.append(el(document, 'p', 'notice', warningText(w)));
      }
    }
    const actions = el(document, 'div', 'actions');
    if (inspected.can_install && pluginRegistryOperationSupported(state, 'install')) {
      const btn = el(document, 'button', 'primary', '确认安装');
      btn.id = 'pm-install-confirm-btn';
      btn.type = 'button';
      btn.disabled = busy !== null;
      btn.onclick = () => installInspected();
      actions.append(btn);
    }
    if (inspected.can_update && pluginRegistryOperationSupported(state, 'update')) {
      const btn = el(document, 'button', 'primary', '更新已安装版本');
      btn.id = 'pm-install-update-btn';
      btn.type = 'button';
      btn.disabled = busy !== null;
      btn.onclick = () => updatePlugin(m.id, inspected.source_dir);
      actions.append(btn);
    }
    const cancel = el(document, 'button', '', '清除预检');
    cancel.type = 'button';
    cancel.disabled = busy !== null;
    cancel.onclick = () => { inspected = null; renderInspectPreview(); };
    actions.append(cancel);
    preview.append(actions);
  }

  function renderBundled() {
    const section = $('pm-bundled-section');
    const list = $('pm-bundled-list');
    if (!section || !list) return;
    list.replaceChildren();
    if (!bundled.length) {
      section.hidden = true;
      return;
    }
    section.hidden = false;
    for (const item of bundled) {
      const li = el(document, 'li', 'pm-bundled-item');
      const info = el(document, 'div', 'pm-bundled-info');
      const head = el(document, 'div', 'pm-card-head');
      head.append(el(document, 'strong', '', text(item.title, item.name)));
      head.append(el(document, 'span', 'badge', 'v' + text(item.version)));
      head.append(el(document, 'span', 'badge', kindLabel(item.kind)));
      info.append(head);
      if (item.description) info.append(el(document, 'p', 'hint', item.description));
      const pick = el(document, 'button', '', '预检安装');
      pick.type = 'button';
      pick.dataset.bundledInspect = item.id;
      pick.disabled = busy !== null || !pluginRegistryOperationSupported(state, 'inspect');
      pick.onclick = () => {
        installOpen = true;
        const input = $('pm-install-path');
        if (input) input.value = item.source_dir || '';
        renderInstallPanel();
        void inspectPath(item.source_dir || '');
      };
      li.append(info, pick);
      list.append(li);
    }
  }

  function renderInstallPanel() {
    const panel = $('pm-install-panel');
    const toggle = $('pm-install-toggle-btn');
    if (panel) panel.hidden = !installOpen;
    if (toggle) {
      toggle.hidden = !pluginRegistryOperationSupported(state, 'inspect');
      toggle.setAttribute('aria-expanded', String(installOpen));
      toggle.textContent = installOpen ? '收起安装' : '安装插件';
    }
    const inspectBtn = $('pm-inspect-btn');
    if (inspectBtn) inspectBtn.disabled = busy !== null || !pluginRegistryOperationSupported(state, 'inspect');
    renderInspectPreview();
    renderBundled();
  }

  function renderConfigForm(plugin) {
    const container = $('pm-config-form');
    if (!container) return;
    const canSave = pluginRegistryOperationSupported(state, 'config.set');
    const managedBy = (plugin.id === 'webui' || plugin.config_managed_by === 'ingress.settings')
      ? 'ingress'
      : (isProviderManaged(plugin) ? 'provider' : 'schema');
    const hasContent = (container.childNodes?.length ?? container.children?.length ?? 0) > 0;
    if (renderedConfig && hasContent && renderedConfig.pluginId === plugin.id
      && renderedConfig.managedBy === managedBy && (managedBy === 'schema' || renderedConfig.enabled === plugin.enabled)
      && renderedConfig.config === detailConfig) {
      if (managedBy === 'schema' && detailConfig) {
        const disabled = !canSave || busy !== null;
        for (const node of configControls.values()) node.disabled = disabled;
        for (const box of clearSecretBoxes.values()) box.disabled = disabled;
        for (const btn of configActionButtons) btn.disabled = disabled;
      }
      return;
    }
    container.replaceChildren();
    configControls = new Map();
    clearSecretBoxes = new Map();
    configActionButtons = [];
    renderedConfig = {enabled: plugin.enabled, pluginId: plugin.id, managedBy, config: detailConfig};

    if (managedBy === 'ingress') {
      container.append(el(document, 'p', 'hint', '内置 WebUI 启动配置位于下方高级面板。'));
      const openBtn = el(document, 'button', '', '编辑启动设置');
      openBtn.type = 'button';
      openBtn.onclick = () => {
        const legacy = $('settings-ingress-legacy-details');
        if (legacy) { legacy.open = true; legacy.scrollIntoView?.({behavior: 'smooth', block: 'nearest'}); }
        const edit = $('settings-ingress-edit-details');
        if (edit) edit.open = true;
        onOpenLegacyIngress?.();
      };
      container.append(openBtn);
      return;
    }

    if (managedBy === 'provider' && !plugin.enabled) {
      container.append(el(document, 'p', 'hint', '启用插件后可在模型服务商中选择。'));
      return;
    }
    if (managedBy === 'provider') {
      container.append(el(document, 'p', 'hint', '该模型插件使用标准协议，接口地址、API 密钥与超时均在「模型服务商」界面统一配置，无需在此重复设置。'));
      if (onOpenProviderSettings) {
        const openBtn = el(document, 'button', '', '前往模型服务商');
        openBtn.type = 'button';
        openBtn.onclick = () => onOpenProviderSettings();
        container.append(openBtn);
      }
      return;
    }

    if (plugin.kind === 'provider' && !plugin.has_config_schema && !detailConfig?.schema) {
      container.append(el(document, 'p', 'hint', '当前插件未接入模型调用。'));
      return;
    }
    if (!detailConfig) {
      container.append(el(document, 'p', 'hint', '正在加载配置…'));
      return;
    }

    const schema = detailConfig.schema;
    const saved = plain(detailConfig.values) ? detailConfig.values : {};
    const defaults = plain(detailConfig.defaults) ? detailConfig.defaults : {};
    const configuredSecrets = new Set(Array.isArray(detailConfig.configured_secrets) ? detailConfig.configured_secrets : []);

    if (plain(schema) && plain(schema.properties) && Object.keys(schema.properties).length) {
      const grid = el(document, 'div', 'settings-grid pm-config-grid');
      const required = new Set(Array.isArray(schema.required) ? schema.required : []);
      for (const [key, prop] of Object.entries(schema.properties)) {
        if (!plain(prop)) continue;
        const field = el(document, 'div', 'settings-field');
        const inputId = 'pm-cfg-' + key;
        const labelText = text(prop.title, key) + (required.has(key) ? ' *' : '');
        const label = el(document, 'label', '', labelText);
        label.setAttribute('for', inputId);
        let trigger = null;
        let helpNote = null;
        const helpId = inputId + '-help';
        if (prop.description) {
          trigger = el(document, 'button', 'field-help-trigger', '说明');
          trigger.type = 'button';
          trigger.setAttribute('data-field-help', '');
          trigger.setAttribute('aria-label', '说明：' + text(prop.title, key));
          trigger.setAttribute('aria-controls', helpId);
          trigger.setAttribute('aria-expanded', 'false');
          helpNote = el(document, 'span', 'field-help-panel', prop.description);
          helpNote.id = helpId;
          helpNote.setAttribute('role', 'note');
          helpNote.hidden = true;
        }
        const heading = () => {
          const element = el(document, 'div', 'settings-field-heading');
          element.append(label);
          if (trigger) element.append(trigger);
          return element;
        };
        const currentValue = Object.hasOwn(saved, key) && saved[key] !== null ? saved[key] : undefined;
        const defValue = Object.hasOwn(defaults, key) ? defaults[key] : prop.default;

        if (prop.type === 'boolean') {
          const row = el(document, 'div', 'settings-toggle-row');
          const copy = el(document, 'span', 'settings-toggle-copy');
          const line = el(document, 'span', 'settings-toggle-label-line');
          label.className = 'settings-toggle-label';
          line.append(label);
          if (trigger) line.append(trigger);
          copy.append(line);
          const input = document.createElement('input');
          input.id = inputId;
          input.type = 'checkbox';
          input.className = 'settings-toggle-input';
          input.setAttribute('role', 'switch');
          input.checked = currentValue !== undefined ? !!currentValue : !!defValue;
          input.disabled = !canSave || busy !== null;
          if (helpNote) input.setAttribute('aria-describedby', helpId);
          configControls.set(key, input);
          row.append(copy, input);
          field.append(row);
        } else if (Array.isArray(prop.enum) && prop.enum.length) {
          const select = document.createElement('select');
          select.id = inputId;
          select.disabled = !canSave || busy !== null;
          if (!required.has(key) && defValue === undefined) {
            const emptyOpt = el(document, 'option', '', '（未设置）');
            emptyOpt.value = '';
            select.append(emptyOpt);
          }
          for (const variant of prop.enum) {
            const opt = el(document, 'option', '', String(variant));
            opt.value = String(variant);
            select.append(opt);
          }
          const active = currentValue !== undefined ? currentValue : defValue;
          select.value = active !== undefined ? String(active) : '';
          configControls.set(key, select);
          field.append(heading(), select);
        } else if (prop.type === 'array') {
          const area = document.createElement('textarea');
          area.id = inputId;
          area.rows = 3;
          area.placeholder = '每行一项';
          area.value = Array.isArray(currentValue) ? currentValue.join('\n')
            : Array.isArray(defValue) ? defValue.join('\n') : '';
          area.disabled = !canSave || busy !== null;
          configControls.set(key, area);
          field.append(heading(), area);
        } else {
          const input = document.createElement('input');
          input.id = inputId;
          input.autocomplete = 'off';
          if (prop.secret === true) {
            input.type = 'password';
            input.value = '';
            input.placeholder = configuredSecrets.has(key) ? '已配置（留空保持不变）' : '输入密钥';
          } else if (prop.type === 'integer' || prop.type === 'number') {
            input.type = 'number';
            input.step = prop.type === 'integer' ? '1' : 'any';
            if (typeof prop.minimum === 'number') input.min = String(prop.minimum);
            if (typeof prop.maximum === 'number') input.max = String(prop.maximum);
            input.value = currentValue !== undefined ? String(currentValue) : '';
            if (defValue !== undefined) input.placeholder = `默认 ${defValue}`;
          } else {
            input.type = 'text';
            input.value = currentValue !== undefined ? String(currentValue) : '';
            if (defValue !== undefined) input.placeholder = String(defValue);
          }
          input.disabled = !canSave || busy !== null;
          configControls.set(key, input);
          field.append(heading(), input);
          if (prop.secret === true && configuredSecrets.has(key)) {
            const clearRow = el(document, 'label', 'check pm-secret-clear');
            const box = document.createElement('input');
            box.type = 'checkbox';
            box.disabled = !canSave || busy !== null;
            clearSecretBoxes.set(key, box);
            clearRow.append(box, el(document, 'span', '', '清除已保存密钥'));
            field.append(clearRow);
          }
        }
        if (helpNote) field.append(helpNote);
        grid.append(field);
      }
      container.append(grid);
    } else {
      const field = el(document, 'div', 'settings-field');
      const label = el(document, 'label', '', '自定义配置（JSON 对象）');
      label.setAttribute('for', 'pm-cfg-raw');
      const area = document.createElement('textarea');
      area.id = 'pm-cfg-raw';
      area.rows = 5;
      area.spellcheck = false;
      area.value = JSON.stringify(saved, null, 2);
      area.disabled = !canSave || busy !== null;
      configControls.set('__raw_json', area);
      field.append(label, area);
      container.append(field);
    }

    const actions = el(document, 'div', 'actions');
    const saveBtn = el(document, 'button', 'primary', '保存配置');
    saveBtn.id = 'pm-config-save-btn';
    saveBtn.type = 'button';
    saveBtn.disabled = !canSave || busy !== null;
    saveBtn.onclick = () => saveConfig(plugin.id);
    configActionButtons.push(saveBtn);
    actions.append(saveBtn);

    if (plain(schema) && plain(schema.properties)) {
      const resetBtn = el(document, 'button', '', '恢复默认');
      resetBtn.type = 'button';
      resetBtn.disabled = !canSave || busy !== null;
      resetBtn.onclick = () => {
        for (const [key, prop] of Object.entries(schema.properties)) {
          const node = configControls.get(key);
          if (!node || !plain(prop) || prop.secret === true) continue;
          const def = Object.hasOwn(defaults, key) ? defaults[key] : prop.default;
          if (prop.type === 'boolean') node.checked = !!def;
          else if (prop.type === 'array') node.value = Array.isArray(def) ? def.join('\n') : '';
          else node.value = def !== undefined ? String(def) : '';
        }
        onDraftChange();
        setStatus('pm-config-status', '已填入默认值，点击「保存配置」生效。');
      };
      configActionButtons.push(resetBtn);
      actions.append(resetBtn);
    }
    container.append(actions);
    renderedConfig.fields = [...configControls.values(), ...clearSecretBoxes.values()].map(node => [node, fieldValue(node)]);
  }

  function renderDetail() {
    const panel = $('pm-detail');
    if (!panel) return;
    const plugin = plugins.find(item => item.id === selectedId);
    if (!plugin) {
      panel.hidden = true;
      $('pm-config-form')?.replaceChildren();
      configControls.clear();
      clearSecretBoxes.clear();
      configActionButtons = [];
      renderedConfig = null;
      return;
    }
    panel.hidden = false;
    const meta = $('pm-detail-meta');
    if (meta) {
      meta.replaceChildren();
      const perWorkspace = workspaceTool(plugin);
      const enabled = plugin.enabled ? '已启用' : '已禁用';
      const rows = [
        ['标识', plugin.id],
        ['类型', kindLabel(plugin.kind)],
        ['运行模式', perWorkspace ? '按工作区调用，首次使用时启动' : plugin.lifecycle === 'oneshot' ? '按次调用（oneshot）' : '常驻托管（daemon）'],
        ['来源', originLabel(plugin)],
        ['状态', perWorkspace ? (plugin.source_missing ? '目录缺失 · ' : '') + enabled
          : `${runtimeLabel(plugin)} · ${enabled}${plugin.restart_required ? ' · 待重启' : ''}`],
        ['命令', text(plugin.command) + (Array.isArray(plugin.args) && plugin.args.length ? ' ' + plugin.args.join(' ') : '')],
        ['环境变量', Array.isArray(plugin.env_allowlist) && plugin.env_allowlist.length ? plugin.env_allowlist.join(', ') : '无'],
        ['能力', Array.isArray(plugin.capabilities) && plugin.capabilities.length ? plugin.capabilities.join(', ') : '无'],
      ...(Array.isArray(plugin.provides?.tools) && plugin.provides.tools.length
        ? [['声明工具', plugin.provides.tools.map(t => t.name + (t.read_only ? ' (只读)' : '') + (t.builtin_backed ? ' [内置]' : '')).join('、')]] : []),
      ...(Array.isArray(plugin.provides?.media_types) && plugin.provides.media_types.length
        ? [['处理格式', plugin.provides.media_types.join(' ')]] : []),
      ...(Array.isArray(plugin.provides?.providers) && plugin.provides.providers.length
        ? [['服务商协议', plugin.provides.providers.map(p => p.id + ' (' + p.protocol + ')').join('、')]] : []),
      ];
      if (!perWorkspace) {
        if (plugin.pid) rows.push(['PID', String(plugin.pid)]);
        if (plugin.generation > 0) rows.push(['代际 / 重试', `#${plugin.generation} · ${plugin.restart_attempt ?? 0} 次`]);
        if (plugin.started_at) rows.push(['启动时间', plugin.started_at]);
        if (plugin.last_exit_code !== null && plugin.last_exit_code !== undefined) rows.push(['最近退出码', String(plugin.last_exit_code)]);
        if (plugin.last_error) rows.push(['最近错误', plugin.last_error]);
      }
      if (plugin.source_path) rows.push(['路径', plugin.source_path]);
      if (plugin.manifest_digest) rows.push(['清单摘要', shortDigest(plugin.manifest_digest)]);
      for (const [label, value] of rows) {
        const cell = el(document, 'div');
        cell.append(el(document, 'dt', '', label));
        const dd = el(document, 'dd', label === '最近错误' ? 'pm-error-text' : '', value);
        if (label === '清单摘要' && plugin.manifest_digest) dd.title = plugin.manifest_digest;
        if (label === '路径' || label === '命令' || label === '最近错误') dd.title = value;
        cell.append(dd);
        meta.append(cell);
      }
    }
    renderConfigForm(plugin);
    renderLogs(plugin);
  }

  function renderLogs(plugin) {
    const details = $('pm-logs-details');
    if (!details) return;
    const show = !plugin.protected && plugin.lifecycle !== 'oneshot' && !workspaceTool(plugin) && pluginRegistryOperationSupported(state, 'logs');
    details.hidden = !show;
    if (!show) return;
    const meta = $('pm-logs-meta');
    const output = $('pm-logs-output');
    const refreshBtn = $('pm-logs-refresh-btn');
    if (refreshBtn) refreshBtn.disabled = busy !== null;
    if (!detailLogs || detailLogs.id !== plugin.id) {
      if (meta) meta.textContent = '展开或点击「刷新日志」读取最近输出。';
      if (output) output.textContent = '';
      return;
    }
    const entries = Array.isArray(detailLogs.entries) ? detailLogs.entries : [];
    const dropped = Number(detailLogs.dropped) || 0;
    if (meta) {
      meta.textContent = entries.length
        ? `最近 ${entries.length} 行${dropped > 0 ? `（已丢弃更早 ${dropped} 行）` : ''}`
        : '暂无日志';
    }
    if (output) {
      output.textContent = entries.length
        ? entries.map(e => `[${e.stream === 'stderr' ? 'ERR' : 'OUT'}] ${e.at || ''} ${e.text || ''}${e.truncated ? ' …' : ''}`).join('\n')
        : '';
    }
  }

  function renderBrowserDependency(plugin, body, head) {
    const info = browserDependency(plugin);
    if (!info) return;
    if (info.native && !info.hint) {
      head.append(el(document, 'span', 'pm-platform', info.label));
      return;
    }
    const row = el(document, 'div', 'pm-browser-check');
    const status = el(document, 'span', info.hint ? 'badge pm-badge-restart' : 'badge', info.label);
    status.setAttribute('role', 'status');
    row.append(status);
    if (!info.native && pluginRegistryOperationSupported(state, 'check')) {
      const check = el(document, 'button', '', checkingBrowser ? '正在检测…' : '检测连接');
      check.type = 'button';
      check.title = '用独立的空白页验证 PA 主机上的浏览器与 CDP 连接';
      check.disabled = !!checkingBrowser || busy !== null;
      check.onclick = async () => {
        checkingBrowser = plugin;
        check.disabled = true;
        check.textContent = '正在检测…';
        try {
          const status = await callPlugin('check', {id:plugin.id});
          plugin.browser_dependency = {...status, headless:plugin.browser_dependency.headless};
        } catch (error) {
          if (plugins.includes(plugin)) setStatus('pm-status', formatError(error), 'is-error');
        } finally {
          checkingBrowser = null;
          renderList();
        }
      };
      row.append(check);
    }
    body.append(row);
    if (info.hint) body.append(el(document, 'p', 'hint pm-card-desc', info.hint));
  }

  function renderList() {
    const list = $('pm-list');
    if (!list) return;
    // The single configuration form (including unsaved fields) follows the expanded row.
    const panel = $('pm-detail');
    if (panel && list.contains(panel)) list.after?.(panel);
    list.replaceChildren();
    if (!loaded) {
      list.append(el(document, 'li', 'empty', busy === 'load' ? '加载中…' : '尚未加载插件'));
      return;
    }
    if (!plugins.length) {
      list.append(el(document, 'li', 'empty', '暂无插件'));
      return;
    }
    const canToggle = pluginRegistryOperationSupported(state, 'enable') && pluginRegistryOperationSupported(state, 'disable');
    const canStart = pluginRegistryOperationSupported(state, 'start');
    const canStop = pluginRegistryOperationSupported(state, 'stop');
    const canReload = pluginRegistryOperationSupported(state, 'reload');
    const canUpdate = pluginRegistryOperationSupported(state, 'update');
    const canUninstall = pluginRegistryOperationSupported(state, 'uninstall');
    for (const plugin of plugins) {
      const perWorkspace = workspaceTool(plugin);
      const selected = plugin.id === selectedId;
      const name = text(plugin.title, plugin.name);
      const li = el(document, 'li', selected ? 'pm-card is-selected' : 'pm-card');
      li.dataset.pluginId = plugin.id;
      const body = el(document, 'div', 'pm-card-body');
      const head = el(document, 'div', 'pm-card-head');
      head.append(el(document, 'strong', '', name));
      if (plugin.version) head.append(el(document, 'span', 'pm-version', 'v' + text(plugin.version)));
      if (plugin.protected) head.append(el(document, 'span', 'badge pm-badge-protected', '内置保护'));
      if (!perWorkspace && plugin.restart_required) head.append(el(document, 'span', 'badge pm-badge-restart', '待重启'));
      body.append(head);
      renderBrowserDependency(plugin, body, head);

      const scoped = perWorkspace && !plugin.source_missing;
      const tone = scoped ? (plugin.enabled ? 'is-ok' : '') : runtimeTone(plugin);
      const label = scoped ? (plugin.enabled ? '已启用' : '已禁用') : runtimeLabel(plugin);
      const stateLabel = el(document, 'span', 'pm-state ' + tone, label);
      const controls = el(document, 'div', 'pm-card-actions');
      const toggle = document.createElement('input');
      toggle.type = 'checkbox';
      toggle.className = 'settings-toggle-input';
      toggle.setAttribute('role', 'switch');
      toggle.setAttribute('aria-label', `${plugin.enabled ? '禁用' : '启用'} ${text(plugin.title, plugin.name)}`);
      toggle.dataset.pluginToggle = plugin.id;
      toggle.checked = !!plugin.enabled;
      toggle.disabled = !!plugin.protected || !canToggle || busy !== null;
      toggle.title = plugin.protected ? '内置插件受保护，不可禁用' : (plugin.enabled ? '点击禁用' : '点击启用');
      toggle.onchange = () => togglePlugin(plugin.id, !!toggle.checked);
      controls.append(toggle);

      const detailBtn = el(document, 'button', 'pm-expand', selected ? '收起' : '详情');
      detailBtn.type = 'button';
      detailBtn.dataset.pluginDetail = plugin.id;
      detailBtn.disabled = busy !== null;
      detailBtn.setAttribute('aria-expanded', String(selected));
      detailBtn.setAttribute('aria-controls', 'pm-detail');
      detailBtn.setAttribute('aria-label', (selected ? '收起' : '查看') + name + '详情');
      detailBtn.onclick = () => {
        if (selected) closeDetail();
        else void openDetail(plugin.id);
      };
      controls.append(detailBtn);
      li.append(body, stateLabel, controls);
      list.append(li);
      if (!selected) continue;

      if (plugin.description) li.append(el(document, 'p', 'hint pm-card-desc', plugin.description));
      if (!plugin.protected) {
        const actions = el(document, 'div', 'pm-maintenance');
        if (!perWorkspace && plugin.lifecycle !== 'oneshot') {
          if (isDaemonActive(plugin)) {
            if (canStop) {
              const stopBtn = el(document, 'button', '', '停止');
              stopBtn.type = 'button';
              stopBtn.dataset.pluginStop = plugin.id;
              stopBtn.disabled = busy !== null;
              stopBtn.onclick = () => stopPlugin(plugin.id);
              actions.append(stopBtn);
            }
            if (canReload) {
              const restartBtn = el(document, 'button', '', '重启');
              restartBtn.type = 'button';
              restartBtn.dataset.pluginRestart = plugin.id;
              restartBtn.disabled = busy !== null;
              restartBtn.onclick = () => reloadPlugin(plugin.id, true);
              actions.append(restartBtn);
            }
          } else if (canStart) {
            const startBtn = el(document, 'button', '', '启动');
            startBtn.type = 'button';
            startBtn.dataset.pluginStart = plugin.id;
            startBtn.disabled = !plugin.enabled || !!plugin.source_missing || busy !== null;
            startBtn.title = !plugin.enabled ? '请先启用插件' : (plugin.source_missing ? '插件目录缺失' : '启动托管进程');
            startBtn.onclick = () => startPlugin(plugin.id);
            actions.append(startBtn);
          }
        }
        const updBtn = el(document, 'button', '', '更新');
        updBtn.type = 'button';
        updBtn.dataset.pluginUpdate = plugin.id;
        updBtn.disabled = !canUpdate || busy !== null;
        updBtn.onclick = () => updatePlugin(plugin.id);
        actions.append(updBtn);

        const rmBtn = el(document, 'button', 'danger', '卸载');
        rmBtn.type = 'button';
        rmBtn.dataset.pluginUninstall = plugin.id;
        rmBtn.disabled = !canUninstall || busy !== null;
        rmBtn.onclick = () => uninstallPlugin(plugin);
        actions.append(rmBtn);
        li.append(actions);
      }
      if (panel) li.append(panel);
    }
  }

  function render() {
    const root = $('settings-plugin-manager');
    const supported = pluginRegistrySupported(state);
    if (root) root.hidden = !supported;
    syncLegacyDetails(supported);
    if (!supported) return;
    const reloadAllBtn = $('pm-reload-all-btn');
    if (reloadAllBtn) {
      reloadAllBtn.textContent = pluginRegistryDomain(state) === 'host' ? '重载宿主插件' : '热重载';
      reloadAllBtn.hidden = !pluginRegistryOperationSupported(state, 'reload');
      reloadAllBtn.disabled = busy !== null;
    }
    const refreshBtn = $('pm-refresh-btn');
    if (refreshBtn) refreshBtn.disabled = busy !== null;
    const restartBanner = $('pm-restart-banner');
    if (restartBanner) restartBanner.hidden = !restartRequired;
    renderWarnings();
    renderInstallPanel();
    renderList();
    renderDetail();
    onDraftChange();
  }

  async function load({quiet = false} = {}) {
    if (!pluginRegistrySupported(state) || busy) return false;
    busy = 'load';
    render();
    if (!quiet) setStatus('pm-status', '正在读取插件列表…');
    const token = ++sequence;
    try {
      const result = await callPlugin('list', {});
      if (!current(token)) return false;
      revision = Number.isSafeInteger(result?.revision) ? result.revision : 0;
      plugins = Array.isArray(result?.plugins) ? result.plugins : [];
      bundled = Array.isArray(result?.bundled) ? result.bundled : [];
      warnings = Array.isArray(result?.warnings) ? result.warnings : [];
      restartRequired = result?.restart_required === true;
      loaded = true;
      if (selectedId && !plugins.some(item => item.id === selectedId)) {
        detailSequence++;
        logsSequence++;
        selectedId = null;
        detailConfig = null;
        detailLogs = null;
        renderedConfig = null;
      }
      notifyPluginsChanged();
      if (!quiet) setStatus('pm-status', '');
      return true;
    } catch (error) {
      if (!current(token)) return false;
      setStatus('pm-status', formatError(error), 'is-error');
      return false;
    } finally {
      if (token === sequence) {
        busy = null;
        render();
      }
    }
  }

  async function inspectPath(rawPath) {
    const target = String(rawPath ?? $('pm-install-path')?.value ?? '').trim();
    if (!target) {
      setStatus('pm-status', '请输入插件目录或 plugin.json 的绝对路径。', 'is-error');
      return false;
    }
    if (busy) return false;
    busy = 'inspect';
    inspected = null;
    render();
    setStatus('pm-status', '正在预检清单…');
    const token = ++sequence;
    try {
      const result = await callPlugin('inspect', {path: target});
      if (!current(token)) return false;
      inspected = result;
      setStatus('pm-status', '预检通过，请确认后安装。', 'is-ok', {autoClearMs: 0});
      return true;
    } catch (error) {
      if (!current(token)) return false;
      inspected = null;
      setStatus('pm-status', formatError(error), 'is-error');
      return false;
    } finally {
      if (token === sequence) {
        busy = null;
        render();
      }
    }
  }

  async function installInspected() {
    if (!inspected?.source_dir || busy) return false;
    busy = 'install';
    render();
    setStatus('pm-status', '正在安装插件…');
    const token = ++sequence;
    try {
      const result = await callPlugin('install', {
        path: inspected.source_dir,
        enabled: true,
        expected_revision: revision,
      });
      if (!current(token)) return false;
      const installedId = result?.plugin?.id ?? null;
      inspected = null;
      installOpen = false;
      const input = $('pm-install-path');
      if (input) input.value = '';
      busy = null;
      const reloaded = await load({quiet: true});
      if (!reloaded) return true;
      setStatus('pm-status', `已安装 ${installedId ?? '插件'}${applySuffix(result)}`, result?.hot_reload_error ? 'is-error' : 'is-ok');
      if (installedId) void openDetail(installedId);
      return true;
    } catch (error) {
      if (!current(token)) return false;
      setStatus('pm-status', formatError(error), 'is-error');
      return false;
    } finally {
      if (token === sequence) {
        busy = null;
        render();
      }
    }
  }

  async function togglePlugin(id, enabled) {
    if (busy) return false;
    busy = 'toggle';
    render();
    const token = ++sequence;
    try {
      const result = await callPlugin(enabled ? 'enable' : 'disable', {id, expected_revision: revision});
      if (!current(token)) return false;
      if (Number.isSafeInteger(result?.revision)) revision = result.revision;
      if (result?.plugin) {
        plugins = plugins.map(item => item.id === id ? result.plugin : item);
      }
      if (result?.restart_required) restartRequired = true;
      notifyPluginsChanged();
      setStatus('pm-status', `已${enabled ? '启用' : '禁用'} ${id}${applySuffix(result)}`, result?.hot_reload_error ? 'is-error' : 'is-ok');
      return true;
    } catch (error) {
      if (!current(token)) return false;
      setStatus('pm-status', formatError(error), 'is-error');
      return false;
    } finally {
      if (token === sequence) {
        busy = null;
        render();
      }
    }
  }

  async function updatePlugin(id, overridePath = null) {
    if (busy || (selectedId === id && !allowDiscard())) return false;
    busy = 'update';
    render();
    setStatus('pm-status', `正在更新 ${id}…`);
    const token = ++sequence;
    try {
      const params = {id, expected_revision: revision};
      if (overridePath) params.path = overridePath;
      const result = await callPlugin('update', params);
      if (!current(token)) return false;
      if (Number.isSafeInteger(result?.revision)) revision = result.revision;
      if (result?.plugin) {
        plugins = plugins.map(item => item.id === id ? result.plugin : item);
      }
      if (result?.restart_required) restartRequired = true;
      inspected = null;
      notifyPluginsChanged();
      const cfgWarn = Array.isArray(result?.config_warnings) && result.config_warnings.length
        ? '（提示：' + result.config_warnings.map(warningText).join('；') + '）' : '';
      setStatus('pm-status', result?.changed
        ? `已更新 ${id} 至 v${result.plugin?.version ?? ''}${applySuffix(result)}${cfgWarn}`
        : `${id} 已是最新清单。${cfgWarn}`, result?.hot_reload_error ? 'is-error' : 'is-ok', cfgWarn ? {autoClearMs: 0} : null);
      if (selectedId === id) {
        busy = null;
        await openDetail(id, {confirmed:true});
      }
      return true;
    } catch (error) {
      if (!current(token)) return false;
      setStatus('pm-status', formatError(error), 'is-error');
      return false;
    } finally {
      if (token === sequence) {
        busy = null;
        render();
      }
    }
  }

  async function uninstallPlugin(plugin) {
    if (plugin?.protected || busy) return false;
    const label = text(plugin.title, plugin.id);
    if (!confirm(`确认卸载插件「${label}」并删除其独立配置？重启应用后生效。`)) return false;
    busy = 'uninstall';
    render();
    const token = ++sequence;
    try {
      const result = await callPlugin('uninstall', {id: plugin.id, confirm: true, expected_revision: revision});
      if (!current(token)) return false;
      if (selectedId === plugin.id) { detailSequence++; logsSequence++; selectedId = null; detailConfig = null; detailLogs = null; renderedConfig = null; }
      busy = null;
      const reloaded = await load({quiet: true});
      if (!reloaded) return true;
      setStatus('pm-status', `已卸载 ${plugin.id}${applySuffix(result)}`, 'is-ok');
      return true;
    } catch (error) {
      if (!current(token)) return false;
      setStatus('pm-status', formatError(error), 'is-error');
      return false;
    } finally {
      if (token === sequence) {
        busy = null;
        render();
      }
    }
  }

  async function startPlugin(id) {
    if (busy) return false;
    busy = 'start';
    render();
    setStatus('pm-status', `正在启动 ${id}…`);
    const token = ++sequence;
    try {
      const result = await callPlugin('start', {id});
      if (!current(token)) return false;
      if (result?.plugin) plugins = plugins.map(item => item.id === id ? result.plugin : item);
      setStatus('pm-status', result?.already_running ? `${id} 已在运行中。` : `已启动 ${id}。`, 'is-ok');
      return true;
    } catch (error) {
      if (!current(token)) return false;
      setStatus('pm-status', formatError(error), 'is-error');
      busy = null;
      await load({quiet: true});
      return false;
    } finally {
      if (token === sequence) {
        busy = null;
        render();
      }
    }
  }

  async function stopPlugin(id) {
    if (busy) return false;
    busy = 'stop';
    render();
    setStatus('pm-status', `正在停止 ${id}…`);
    const token = ++sequence;
    try {
      const result = await callPlugin('stop', {id});
      if (!current(token)) return false;
      if (result?.plugin) plugins = plugins.map(item => item.id === id ? result.plugin : item);
      setStatus('pm-status', `已停止 ${id}。`, 'is-ok');
      return true;
    } catch (error) {
      if (!current(token)) return false;
      setStatus('pm-status', formatError(error), 'is-error');
      return false;
    } finally {
      if (token === sequence) {
        busy = null;
        render();
      }
    }
  }

  async function reloadPlugin(id = null, force = false) {
    if (busy) return false;
    busy = 'reload';
    render();
    const scope = pluginRegistryDomain(state) === 'host' ? '宿主插件' : '全部插件';
    setStatus('pm-status', id ? `正在重启 ${id}…` : `正在热重载${scope}…`);
    const token = ++sequence;
    try {
      const params = id ? {id, force} : {force};
      const result = await callPlugin('reload', params);
      if (!current(token)) return false;
      if (id) {
        if (result?.plugin) plugins = plugins.map(item => item.id === id ? result.plugin : item);
        restartRequired = plugins.some(item => item.restart_required === true);
        setStatus('pm-status', result?.error
          ? `${id} 重载失败：${result.error}`
          : `已重载 ${id}（${result?.action || 'ok'}）。`, result?.error ? 'is-error' : 'is-ok');
      } else {
        if (Array.isArray(result?.plugins)) plugins = result.plugins;
        if (Number.isSafeInteger(result?.revision)) revision = result.revision;
        restartRequired = result?.restart_required === true;
        const failed = (result?.results ?? []).filter(r => r?.error).length;
        setStatus('pm-status', failed
          ? `${scope}热重载完成，但有 ${failed} 个插件异常。`
          : `${scope}已完成热重载。`, failed ? 'is-error' : 'is-ok');
      }
      notifyPluginsChanged();
      return true;
    } catch (error) {
      if (!current(token)) return false;
      setStatus('pm-status', formatError(error), 'is-error');
      return false;
    } finally {
      if (token === sequence) {
        busy = null;
        render();
      }
    }
  }

  async function loadLogs(id = selectedId) {
    if (!id || !pluginRegistryOperationSupported(state, 'logs')) return false;
    const token = ++logsSequence;
    try {
      const result = await callPlugin('logs', {id, tail: 100});
      if (!currentLogs(token) || selectedId !== id) return false;
      detailLogs = {id, entries: result?.entries ?? [], dropped: result?.dropped ?? 0};
      const plugin = plugins.find(item => item.id === id);
      if (plugin) renderLogs(plugin);
      return true;
    } catch (error) {
      if (!currentLogs(token)) return false;
      const meta = $('pm-logs-meta');
      if (meta) meta.textContent = formatError(error);
      return false;
    }
  }

  function focusDetailButton(id) {
    const rows = $('pm-list')?.children ?? [];
    const row = Array.from(rows).find(item => item.dataset.pluginId === id);
    const button = row?.querySelector?.('.pm-expand');
    button?.focus({preventScroll:true});
    button?.scrollIntoView({block:'nearest'});
  }

  async function openDetail(id, {confirmed=false}={}) {
    if (busy || (!confirmed && !allowDiscard())) return false;
    detailSequence++;
    logsSequence++;
    selectedId = id;
    detailConfig = null;
    detailLogs = null;
    renderedConfig = null;
    const logsEl = $('pm-logs-details');
    if (logsEl) logsEl.open = false;
    setStatus('pm-config-status', '');
    render();
    focusDetailButton(id);
    const selectedPlugin = plugins.find(item => item.id === id);
    if (id === 'webui' || isProviderManaged(selectedPlugin, null) || !pluginRegistryOperationSupported(state, 'config.get')) return true;
    const token = ++detailSequence;
    try {
      const result = await callPlugin('config.get', {id});
      if (!currentDetail(token) || selectedId !== id) return false;
      detailConfig = result;
      renderDetail();
      return true;
    } catch (error) {
      if (!currentDetail(token)) return false;
      setStatus('pm-config-status', formatError(error), 'is-error');
      return false;
    }
  }

  async function saveConfig(id) {
    if (!detailConfig || busy) return false;
    const collected = collectSchemaFormValues(detailConfig.schema, configControls, clearSecretBoxes);
    if (collected.error) {
      setStatus('pm-config-status', collected.error, 'is-error');
      return false;
    }
    busy = 'config';
    render();
    setStatus('pm-config-status', '正在保存配置…');
    const token = ++sequence;
    try {
      const result = await callPlugin('config.set', {
        id,
        values: collected.values,
        clear_secrets: collected.clearSecrets,
        expected_revision: detailConfig.revision,
      });
      if (!current(token)) return false;
      detailConfig = result;
      const needsRestart = result?.restart_required === true;
      if (needsRestart) restartRequired = true;
      plugins = plugins.map(item => item.id === id
        ? (result?.plugin ? result.plugin : {...item, restart_required: needsRestart, config_revision: result.revision})
        : item);
      restartRequired = plugins.some(item => item.restart_required === true);
      setStatus('pm-config-status', `配置已保存${applySuffix(result)}`, result?.hot_reload_error ? 'is-error' : 'is-ok');
      return true;
    } catch (error) {
      if (!current(token)) return false;
      setStatus('pm-config-status', formatError(error), 'is-error');
      return false;
    } finally {
      if (token === sequence) {
        busy = null;
        render();
      }
    }
  }

  $('pm-reload-all-btn') && ($('pm-reload-all-btn').onclick = () => reloadPlugin(null, false));
  $('pm-refresh-btn') && ($('pm-refresh-btn').onclick = () => void load());
  $('pm-logs-refresh-btn') && ($('pm-logs-refresh-btn').onclick = () => loadLogs());
  $('pm-logs-details')?.addEventListener?.('toggle', () => {
    if ($('pm-logs-details')?.open && selectedId) void loadLogs(selectedId);
  });
  $('pm-install-toggle-btn') && ($('pm-install-toggle-btn').onclick = () => {
    installOpen = !installOpen;
    renderInstallPanel();
    if (installOpen) $('pm-install-path')?.focus?.();
  });
  $('pm-inspect-btn') && ($('pm-inspect-btn').onclick = () => void inspectPath());
  $('pm-config-form')?.addEventListener?.('input', onDraftChange);
  function closeDetail() {
    if (busy || !allowDiscard()) return;
    const id = selectedId;
    detailSequence++;
    logsSequence++;
    selectedId = null;
    detailConfig = null;
    detailLogs = null;
    renderedConfig = null;
    setStatus('pm-config-status', '');
    render();
    focusDetailButton(id);
  }
  if ($('pm-detail-close-btn')) $('pm-detail-close-btn').onclick = closeDetail;

  return {
    render,
    load,
    clear,
    inspectPath,
    openDetail,
    saveConfig,
    startPlugin,
    stopPlugin,
    reloadPlugin,
    loadLogs,
    isDirty,
    isLoaded: () => loaded,
    isBusy: () => busy !== null,
  };
}
