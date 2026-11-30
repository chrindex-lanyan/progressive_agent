// Read-only plugin status projection. The only lifecycle action exposed here is
// an explicitly confirmed restart of the current managed ingress; there is no
// install, upgrade, marketplace, stop or remove control.
import {el} from '../renderers/safe.mjs';
import {$,status} from './dom.mjs';

export const PLUGIN_STATUS_CAPABILITY = 'plugin.status';
export const PLUGIN_RESTART_CAPABILITY = 'plugin.restart';

const RESTART_CONFIRM = '重启当前托管的唯一接入插件？确认后会先返回接受结果，然后断开旧连接并回收旧客户端；'
  + 'Core 已接纳的工作不会取消。本页不会自动重连或自动刷新成新实例。继续？';
const RESTART_ACCEPTED = '已接受重启请求：连接将断开，旧客户端会被回收；本页不会把旧实例标为运行中、'
  + '不会自动刷新成新实例，也不会自动重启或自动重连。请重新连接后手动刷新插件状态。';

function text(value, fallback = '') { return typeof value === 'string' ? value : value === undefined || value === null ? fallback : String(value); }
const STATES = {starting:'启动中', running:'运行中', restarting:'重启中', stopped:'已停止', failed:'失败'};
const TYPES = {ingress:'接入插件', stdio:'标准输入输出'};
function label(labels, value) { return Object.hasOwn(labels, value) ? labels[value] : '未知'; }
function capacityText(value) {
  return text(value?.used, '未知') + '/' + text(value?.limit, '未知') + '（可用 ' + text(value?.available, '未知') + '）';
}
function protocolDetails(fields) {
  const details = el(document, 'details');
  details.append(el(document, 'summary', '', '协议明细'), el(document, 'code', '', fields.join(' · ')));
  return details;
}
function plain(value) { return !!value && typeof value === 'object' && !Array.isArray(value); }
function errorText(error) { return String(error?.message ?? error).slice(0, 700); }

export function pluginStatusSupported(state) {
  return !!state?.authenticated && !!state?.capabilities?.has?.(PLUGIN_STATUS_CAPABILITY);
}

export function pluginRestartSupported(state) {
  return pluginStatusSupported(state) && !!state?.capabilities?.has?.(PLUGIN_RESTART_CAPABILITY);
}

export function pluginRestartAvailable(state, response) {
  return pluginRestartSupported(state) && response?.restart_supported === true;
}

export function createPluginStatusView(state, {rpc, onStatus = (value, kind) => status('settings-plugin-status-note', value, kind)} = {}) {
  let response = null, loaded = false, busy = null, sequence = 0, accepted = false;
  const setStatus = (value, kind) => onStatus(value, kind);
  function current(request) { return request === sequence && state.authenticated; }
  function renderRestartNote() {
    const note = $('settings-plugin-status-restart-note');
    if (!note) return;
    if (!accepted) { note.hidden = true; note.textContent = ''; note.className = 'notice settings-restart-note'; return; }
    note.hidden = false; note.textContent = RESTART_ACCEPTED; note.className = 'notice settings-restart-note';
  }
  function restartHint() {
    if (!pluginRestartSupported(state)) {
      return '当前 Core 未提供状态读取和重启能力，重启按钮不显示。';
    }
    if (accepted) return '重启请求已被 Host 接受；等待连接重建后重新读取状态，本页不会自动重连或自动刷新。';
    if (busy === 'restart') return '正在请求重启当前托管的接入插件… 不会自动重试。';
    if (busy) return '正在读取最新插件状态；读取完成前不会启用重启。';
    if (!loaded) return '尚未读取最新插件状态；只有最新状态确认支持重启时才会启用按钮。';
    if (response?.restart_supported !== true) {
      return '最新插件状态未确认支持重启，重启按钮不可用。';
    }
    return '只重启当前托管的唯一接入插件：确认后会先返回接受，然后断开旧连接并回收旧客户端；Core 已接纳的工作不会取消。';
  }
  function renderRestart() {
    const supported = pluginRestartSupported(state);
    const latestSupports = loaded && response?.restart_supported === true;
    const enabled = supported && latestSupports && !accepted && busy === null;
    const button = $('settings-plugin-status-restart');
    if (button) {
      button.hidden = !supported;
      button.disabled = !enabled;
      button.setAttribute('aria-describedby', 'settings-plugin-status-restart-hint');
      button.title = enabled ? '显式确认后重启当前托管的唯一接入插件' : '当前不可重启';
    }
    const hint = $('settings-plugin-status-restart-hint');
    if (hint) hint.textContent = restartHint();
    renderRestartNote();
  }
  function render() {
    const summary = $('settings-plugin-status-summary');
    const supported = pluginStatusSupported(state);
    if (summary) {
      let summaryText = !supported
        ? 'Core 不支持读取插件状态。'
        : !loaded
          ? '尚未读取插件状态。'
          : '状态：' + label(STATES, response?.state)
            + (Number.isSafeInteger(response?.restart_attempt) ? ' · 重启次数：' + response.restart_attempt : '')
            + ' · 客户端容量：' + capacityText(response?.capacity) + ' · 只读快照：'
            + (response?.read_only === true ? '是' : '否');
      if (accepted) summaryText += ' · 重启已接受（以下为旧快照；连接将断开，请重新连接后刷新）';
      summary.textContent = summaryText;
    }
    const list = $('settings-plugin-list');
    if (list) {
      list.replaceChildren();
      if (!supported) list.append(el(document, 'li', 'empty', 'Core 未提供插件状态。'));
      else if (!loaded) list.append(el(document, 'li', 'empty', '尚未读取插件状态。'));
      else {
        const plugins = Array.isArray(response?.plugins) ? response.plugins : [];
        if (!plugins.length) {
          const empty = el(document, 'li', 'empty', response?.state === 'failed'
          ? '插件重启次数已耗尽，当前无可用插件，不会自动重试。'
          : '插件尚未就绪时列表可能为空；这里只显示当前托管插件。');
          empty.append(protocolDetails(['state=' + text(response?.state)]));
          list.append(empty);
        }
        for (const plugin of plugins) {
          const li = el(document, 'li', 'card settings-plugin-item');
          const head = el(document, 'div', 'settings-team-member-head');
          head.append(el(document, 'strong', '', text(plugin.name, plugin.instance_id)));
          head.append(el(document, 'span', 'badge', label(STATES, plugin.state)));
          head.append(el(document, 'span', 'badge', label(TYPES, plugin.type)));
          li.append(head);
          li.append(el(document, 'p', 'hint', '实例标识：' + text(plugin.instance_id)
            + ' · 重启次数：' + text(plugin.restart_attempt, '?')));
          li.append(el(document, 'p', 'hint', '接入地址与认证方式已由 Core 脱敏。'));
          li.append(el(document, 'p', 'hint', '接入地址：' + text(plugin.endpoint, '不可得（已脱敏）')
            + ' · 认证方式：' + text(plugin.authentication, '不可得（已脱敏）')));
          li.append(el(document, 'p', 'hint', '客户端容量：' + capacityText(plugin.capacity)));
          li.append(el(document, 'p', 'hint', '只读展示；本页不安装、升级、停止或移除插件。唯一的生命周期操作是重启当前托管的接入插件。'));
          li.append(protocolDetails(['state=' + text(plugin.state), 'type=' + text(plugin.type)]));
          list.append(li);
        }
      }
    }
    const refresh = $('settings-plugin-status-refresh');
    if (refresh) refresh.disabled = !supported || busy !== null || accepted;
    const placeholder = $('settings-plugin-status-placeholder');
    if (placeholder) placeholder.hidden = false;
    renderRestart();
  }
  async function load() {
    if (accepted) {
      setStatus('重启请求已接受；旧连接尚未断开，未重新读取旧实例 快照。请重新连接后刷新。', '');
      render();
      return false;
    }
    if (!pluginStatusSupported(state)) { setStatus('Core 不支持读取插件状态；未发送请求。', 'is-error'); render(); return false; }
    if (busy) return false;
    busy = 'load'; render(); setStatus('正在读取插件只读状态… 不会自动重试');
    const request = ++sequence;
    try {
      const result = await rpc.call(PLUGIN_STATUS_CAPABILITY, {});
      if (!current(request)) return false;
      if (!plain(result) || !Array.isArray(result.plugins)) throw new Error('插件状态响应缺少插件列表');
      response = result; loaded = true;
      // Only clear() leaves the accepted generation. A fresh snapshot must not
      // re-enable refresh/restart while the old instance is still visible.
      render();
      setStatus('已读取插件状态。', 'is-ok');
      return true;
    } catch (error) {
      if (current(request)) setStatus(errorText(error) + '；没有自动重试。', 'is-error');
      return false;
    } finally {
      if (current(request)) { busy = null; render(); }
    }
  }
  async function restart() {
    if (busy) return false;
    if (!pluginStatusSupported(state)) {
      setStatus('Core 不支持读取插件状态；未发送重启请求。', 'is-error');
      return false;
    }
    if (!pluginRestartSupported(state)) {
      setStatus('Core 未提供插件重启能力，未发送请求。', 'is-error');
      render();
      return false;
    }
    if (!loaded || response?.restart_supported !== true) {
      setStatus('最新插件状态未确认支持重启，未发送请求。', 'is-error');
      render();
      return false;
    }
    if (accepted) {
      setStatus('重启请求已接受；请重新连接后刷新插件状态，未重复发送。', '');
      return false;
    }
    if (typeof globalThis.confirm !== 'function') {
      setStatus('当前环境无法显示显式确认对话框；未发送重启请求。', 'is-error');
      return false;
    }
    let confirmed = false;
    try { confirmed = globalThis.confirm(RESTART_CONFIRM); } catch { confirmed = false; }
    if (!confirmed) {
      setStatus('已取消重启；未发送任何请求。', '');
      return false;
    }
    busy = 'restart'; render();
    setStatus('正在请求重启当前托管的接入插件… 不会自动重试。', '');
    const request = sequence;
    try {
      const result = await rpc.call(PLUGIN_RESTART_CAPABILITY, {confirm: true});
      if (!current(request)) return false;
      if (!plain(result) || result.accepted !== true) throw new Error('Core 未确认接受插件重启请求');
      accepted = true;
      render();
      setStatus('已接受重启请求；连接将断开，请重新连接后刷新插件状态。', 'is-ok');
      return true;
    } catch (error) {
      if (current(request)) {
        setStatus('重启请求未确认成功：' + errorText(error)
          + '；未自动重试，也未改变显示的运行状态，请重新连接后刷新确认。', 'is-error');
      }
      return false;
    } finally {
      if (current(request)) { busy = null; render(); }
    }
  }
  function clear() { sequence++; response = null; loaded = false; busy = null; accepted = false; render(); }
  $('settings-plugin-status-refresh') && ($('settings-plugin-status-refresh').onclick = () => void load());
  $('settings-plugin-status-restart') && ($('settings-plugin-status-restart').onclick = () => void restart());
  renderRestart();
  return {render, load, restart, clear, isLoaded: () => loaded, isBusy: () => busy !== null,
    isAccepted: () => accepted, response: () => response};
}
