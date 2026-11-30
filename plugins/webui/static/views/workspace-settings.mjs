// Single-folder workspace settings (restart-only overlay).
// The browser never lists the host filesystem: the UI asks for one absolute
// Core-host directory and delegates existence/canonical validation to Core.
import {$,status} from './dom.mjs';

export const WORKSPACE_CAPABILITIES = Object.freeze([
  'workspace.settings.get', 'workspace.settings.save', 'workspace.settings.reset',
]);

function text(value, fallback = '') {
  return typeof value === 'string' ? value : value === undefined || value === null ? fallback : String(value);
}
function plain(value) { return !!value && typeof value === 'object' && !Array.isArray(value); }
function sourceLabel(source) {
  if (source === 'settings') return '本地 workspace 设置文件';
  if (source === 'config') return '服务端启动配置';
  return '不可得';
}
function warningText(warnings) {
  if (!Array.isArray(warnings) || !warnings.length) return '';
  return 'Core 警告：' + warnings.map(item => String(item)).join('、');
}
function absolutePath(value) {
  return value.startsWith('/') || /^[A-Za-z]:[\\/]/.test(value) || value.startsWith('\\\\');
}

export function workspaceSupported(state) {
  return !!state?.authenticated && WORKSPACE_CAPABILITIES.every(cap => state.capabilities?.has(cap));
}

export function validateWorkspaceDir(value, limits = null) {
  const dir = String(value ?? '');
  const errors = [];
  if (!dir) errors.push('工作区目录不能为空');
  else if (/[\u0000-\u001f\u007f]/.test(dir)) errors.push('工作区目录不能包含控制字符');
  else if (!absolutePath(dir)) errors.push('工作区目录必须是 Core 主机上的绝对路径');
  const maximum = limits && Number.isSafeInteger(limits.max_path_bytes) ? limits.max_path_bytes : null;
  if (maximum !== null && new TextEncoder().encode(dir).length > maximum) errors.push('工作区目录超过 Core 上限 ' + maximum + ' 字节');
  return errors;
}

export function createWorkspaceView(state, {rpc, onDirty = () => {}, onBusyChange = () => {}, onStatus = (text, kind) => status('settings-workspace-status', text, kind)} = {}) {
  let response = null, dir = '', baselineDir = '', loaded = false, dirty = false, busy = null, sequence = 0;
  const setStatus = (value, kind) => onStatus(value, kind);
  function current(request) { return request === sequence && state.authenticated; }
  function setText(id, value) { const node = $(id); if (node) node.textContent = value; }
  function setValue(id, value) { const node = $(id); if (node) node.value = value; }
  function render() {
    const effective = text(response?.effective?.workspace_dir);
    const live = text(response?.current?.workspace_dir);
    setText('settings-workspace-effective', effective || '不可得');
    setText('settings-workspace-current', live || '不可得');
    setText('settings-workspace-revision', Number.isSafeInteger(response?.revision) ? String(response.revision) : '不可得');
    setText('settings-workspace-source', loaded
      ? '来源：' + sourceLabel(response?.source) + ' · 保存是完整替换；生效需要重启 Core。'
      : '尚未读取工作区设置。');
    const pending = !loaded ? '不可得'
      : dirty ? '草稿未保存'
      : (response?.restart_required && effective !== live) ? '是（已保存，需重启 Core）' : '否';
    setText('settings-workspace-pending', pending);
    const warning = $('settings-workspace-warning');
    const warningValue = warningText(response?.warnings);
    if (warning) { warning.hidden = !warningValue; warning.textContent = warningValue; }
    const input = $('settings-workspace-dir');
    if (input && input.value !== dir && docActive() !== input) input.value = dir;
    const maximum = response?.limits?.max_path_bytes;
    if (input && Number.isSafeInteger(maximum)) input.maxLength = maximum;
    renderButtons();
    onDirty();
  }
  function docActive() { return globalThis.document?.activeElement ?? null; }
  function renderButtons() {
    const save = $('settings-workspace-save'), reset = $('settings-workspace-reset'), reload = $('settings-workspace-reload');
    if (save) save.disabled = !loaded || !!busy;
    if (reset) reset.disabled = !loaded || !!busy;
    if (reload) reload.disabled = !!busy;
    const known = $('settings-workspace-known');
    if (known) known.disabled = !loaded || !!busy;
    const effective = text(response?.effective?.workspace_dir), live = text(response?.current?.workspace_dir);
    const useEffective = $('settings-workspace-use-effective'), useCurrent = $('settings-workspace-use-current');
    if (useEffective) useEffective.disabled = !effective;
    if (useCurrent) useCurrent.disabled = !live;
    onBusyChange();
  }
  function apply(result) {
    if (!plain(result) || !plain(result.effective)) throw new Error('workspace.settings 响应缺少 effective');
    response = result;
    dir = text(result.effective.workspace_dir);
    baselineDir = dir;
    loaded = true; dirty = false;
    render();
  }
  async function load() {
    if (!workspaceSupported(state) || busy) return false;
    busy = 'load'; renderButtons(); setStatus('正在读取工作区设置… 不会自动重试');
    const request = ++sequence;
    try {
      const result = await rpc.call('workspace.settings.get', {});
      if (!current(request)) return false;
      apply(result);
      setStatus('已读取工作区设置；保存后需要重启 Core 才生效。', 'is-ok');
      return true;
    } catch (error) {
      if (current(request)) setStatus(String(error?.message ?? error).slice(0, 700) + '；没有自动重试。', 'is-error');
      return false;
    } finally {
      if (current(request)) { busy = null; renderButtons(); }
    }
  }
  async function save() {
    if (!workspaceSupported(state) || busy) return false;
    if (!loaded) { setStatus('请先读取工作区设置再保存。', 'is-error'); return false; }
    const errors = validateWorkspaceDir(dir, response?.limits);
    if (errors.length) { setStatus('本地校验未通过：' + errors.join('；') + '（未发送）', 'is-error'); return false; }
    const params = {workspace_dir: dir};
    if (Number.isSafeInteger(response?.revision)) params.expected_revision = response.revision;
    busy = 'save'; renderButtons(); setStatus('正在保存工作区设置… 不会自动重试；当前进程不会切换目录。');
    const request = ++sequence;
    try {
      const result = await rpc.call('workspace.settings.save', params);
      if (!current(request)) return false;
      apply(result);
      setStatus('已保存工作区设置；重启 Core 后生效。当前进程仍使用 ' + text(result?.current?.workspace_dir, '原工作区') + '。', 'is-ok');
      return true;
    } catch (error) {
      if (current(request)) {
        if (error?.data?.code === 'workspace_settings_revision_mismatch') {
          setStatus('工作区设置已在其他窗口更新；本地草稿保留，请重新读取后再保存，不会自动覆盖。', 'is-error');
        } else setStatus(String(error?.message ?? error).slice(0, 700) + '；没有自动重试。', 'is-error');
      }
      return false;
    } finally {
      if (current(request)) { busy = null; renderButtons(); }
    }
  }
  async function reset() {
    if (!workspaceSupported(state) || busy) return false;
    if (!loaded) { setStatus('请先读取工作区设置再恢复。', 'is-error'); return false; }
    if (typeof globalThis.confirm === 'function'
        && !globalThis.confirm('恢复服务端启动工作区配置？只会删除本地 workspace 覆盖，不改变当前进程；需要重启 Core 才生效。')) return false;
    const params = {};
    if (Number.isSafeInteger(response?.revision)) params.expected_revision = response.revision;
    busy = 'reset'; renderButtons(); setStatus('正在恢复启动工作区配置… 不会自动重试。');
    const request = ++sequence;
    try {
      const result = await rpc.call('workspace.settings.reset', params);
      if (!current(request)) return false;
      apply(result);
      setStatus('已恢复启动工作区配置；重启 Core 后生效，当前进程未切换。', 'is-ok');
      return true;
    } catch (error) {
      if (current(request)) setStatus(String(error?.message ?? error).slice(0, 700) + '；没有自动重试。', 'is-error');
      return false;
    } finally {
      if (current(request)) { busy = null; renderButtons(); }
    }
  }
  function clear() {
    sequence++; response = null; dir = ''; baselineDir = ''; loaded = false; dirty = false; busy = null;
    setValue('settings-workspace-dir', '');
    render();
  }
  function useEffective() { dir = text(response?.effective?.workspace_dir); dirty = dir !== baselineDir; render(); }
  function useCurrent() { dir = text(response?.current?.workspace_dir); dirty = dir !== baselineDir; render(); }
  const input = $('settings-workspace-dir'), known = $('settings-workspace-known');
  if (known) known.onchange = () => {
    if (!known.value || !loaded || busy) return;
    dir = known.value; dirty = dir !== baselineDir;
    known.value = ''; render();
  };
  if (input) input.oninput = () => {
    dir = text(input.value);
    dirty = dir !== baselineDir;
    setText('settings-workspace-pending', dirty ? '草稿未保存' : (response?.restart_required && text(response?.effective?.workspace_dir) !== text(response?.current?.workspace_dir) ? '是（已保存，需重启 Core）' : '否'));
    onDirty();
  };
  $('settings-workspace-reload') && ($('settings-workspace-reload').onclick = () => void load());
  $('settings-workspace-save') && ($('settings-workspace-save').onclick = () => void save());
  $('settings-workspace-reset') && ($('settings-workspace-reset').onclick = () => void reset());
  $('settings-workspace-use-effective') && ($('settings-workspace-use-effective').onclick = useEffective);
  $('settings-workspace-use-current') && ($('settings-workspace-use-current').onclick = useCurrent);
  return {render, load, save, reset, clear, hasDirty: () => dirty, isLoaded: () => loaded, isBusy: () => busy !== null,
    draftDir: () => dir, response: () => response};
}
