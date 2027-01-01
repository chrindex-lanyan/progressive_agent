import {remoteConnectionErrors} from './workspace-copy.mjs';

export const browserErrors = new Map([
  ...remoteConnectionErrors,
  ['browser_unavailable', '未找到浏览器。请检查浏览器插件及 Chrome、Edge 或 Chromium 安装。'],
  ['browser_desktop_unavailable', '当前浏览器没有可显示的桌面窗口。可在此面板接管。'],
  ['browser_launch_failed', '浏览器启动失败，请检查系统安装和运行环境。'],
  ['browser_not_active', '当前会话没有打开的浏览器。'],
  ['browser_human_control', '浏览器正由你接管，交还后模型才能继续操作。'],
  ['browser_human_control_required', '此操作需人工完成，请先接管浏览器。'],
  ['browser_busy', '浏览器正在处理操作，请稍后再试。'],
  ['browser_takeover_required', '请先接管交互。'],
  ['browser_origin_denied', '无法访问此站点。请核对地址和授权范围。'],
  ['browser_timeout', '浏览器响应超时，请刷新核对当前页面。'],
  ['browser_disconnected', '浏览器连接中断，请刷新。'],
  ['browser_invalid_input', '浏览器无法接收此输入。'],
  ['browser_navigation_failed', '无法打开页面，请检查网址、网络连接或跨站跳转。'],
  ['browser_proxy_failed', '代理连接失败，请检查代理服务和全局网络代理设置。'],
  ['browser_proxy_unsupported', '浏览器无法使用当前代理，请检查设置中的全局网络代理。'],
  ['browser_connection_refused', '连接被拒绝，请检查服务地址和端口。'],
  ['browser_remote_unreachable', '远端服务不可达。请检查端口和服务状态。沙箱启动的预览服务需要联网授权。'],
  ['browser_forward_denied', 'SSH 服务端拒绝端口转发，请检查转发权限。'],
  ['browser_forward_unavailable', 'SSH 转发失败，原因未确定。请检查工作区连接和远端服务。'],
]);
