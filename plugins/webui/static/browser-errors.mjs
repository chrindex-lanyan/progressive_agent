export const browserErrors = new Map([
  ['browser_unavailable', '未找到浏览器。请检查浏览器插件及 Chrome、Edge 或 Chromium 安装。'],
  ['browser_desktop_unavailable', '当前浏览器没有可显示的桌面窗口。可在此面板接管。'],
  ['browser_launch_failed', '浏览器启动失败，请检查系统安装和运行环境。'],
  ['browser_not_active', '当前会话没有打开的浏览器。'],
  ['browser_takeover_required', '请先接管交互。'],
  ['browser_origin_denied', '无法访问此站点。请核对地址和授权范围。'],
  ['browser_timeout', '浏览器响应超时，请刷新核对当前页面。'],
  ['browser_disconnected', '浏览器连接中断，请刷新。'],
  ['browser_invalid_input', '浏览器无法接收此输入。'],
  ['browser_navigation_failed', '无法打开页面，请检查地址和开发服务。'],
  ['browser_connection_refused', '连接被拒绝，请检查开发服务和端口。'],
  ['browser_forward_unavailable', 'SSH 转发失败，请检查远端服务和端口转发权限。'],
]);
