import {el} from './renderers/safe.mjs';
import {callGlobalOrScopedRpc} from './rpc.mjs';
import {pluginRegistryOperationSupported} from './state.mjs';

const nativeBrowser = () => globalThis.__PA_DESKTOP_BROWSER__ === true;

function installationHint({platform, distribution}) {
  if (platform === 'windows') return '请在 PA 主机安装 Edge、Chromium 或 Chrome。';
  if (platform !== 'linux') return '请在 PA 主机安装 Chromium、Chrome 或 Edge。';
  const hint = {
    debian: '可用 apt-cache policy chromium 查询软件包。',
    ubuntu: '可用 apt-cache show chromium-browser 查询过渡包。Snap 可能限制临时配置目录。',
    rpm: '可用 dnf info chromium 或 yum info chromium 查询软件包。',
  }[distribution] ?? '确保浏览器可执行文件在 PA 的 PATH 中。';
  return '请在 PA 主机安装 Chromium、Chrome 或 Edge。' + hint;
}

export function browserDependency(plugin, native = nativeBrowser()) {
  if (plugin?.id !== 'browser' || plugin.origin !== 'preset' || !plugin.enabled || plugin.source_missing) return null;
  const status = plugin.browser_dependency;
  if (native && status?.headless !== false) return {native:true, label:'WebView2 · 原生嵌入'};
  if (status?.browser === null) return {label:'未找到浏览器', missing:true, hint:installationHint(status)};
  if (!status?.browser) return null;
  if (status.verified === false) {
    const hint = status.platform === 'linux'
      ? '请检查浏览器能否在 PA 主机启动。Snap 等隔离环境可能限制临时配置目录。'
      : '请检查浏览器能否在 PA 主机启动并允许本地调试。';
    return {label:status.browser + ' · CDP 连接失败', hint};
  }
  return {label:status.browser + (status.verified ? ' · CDP 验证通过' : ' · 已找到')};
}

// Called once after sign-in, never on workspace selection or reconnect.
// Missing registry data is not evidence that the browser needs installing.
export async function notifyBrowserDependency(state, rpc, settings, doc = document, clock = globalThis) {
  if (!pluginRegistryOperationSupported(state, 'check')
      || !pluginRegistryOperationSupported(state, 'get')) return;
  let result;
  try {
    result = await callGlobalOrScopedRpc(state, rpc, 'plugin.get', {id:'browser'});
  } catch {
    return;
  }
  if (!state.authenticated || !browserDependency(result?.plugin)?.missing) return;
  const toast = el(doc, 'div', 'browser-dependency-toast');
  toast.setAttribute('role', 'status');
  const button = el(doc, 'button', '', '未找到浏览器 · 查看安装指引');
  button.type = 'button';
  button.onclick = async () => {
    toast.remove();
    await settings.open('ingress');
    doc.querySelector('[data-plugin-id="browser"]')?.scrollIntoView({block:'center'});
  };
  toast.append(button);
  doc.getElementById('app-view').append(toast);
  clock.setTimeout(() => toast.remove(), 5000);
}
