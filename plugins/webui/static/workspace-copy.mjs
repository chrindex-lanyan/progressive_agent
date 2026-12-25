// One wording per workspace failure (WDA-009).
//
// Deep links, the workbench client and the Core error mapping previously each
// spelled "missing workspace id / unknown workspace / could not open" their own
// way, so operators and automation could not rely on a stable prefix. Keep the
// three sentences here and import them everywhere.
export const MISSING_WORKSPACE_ID = '工作台链接缺少工作区 ID；请从左栏打开工作区。';
export const UNKNOWN_WORKSPACE = '当前工作区不存在或已被移除；请从左栏重新打开工作区。';
export const WORKSPACE_OPEN_FAILED = '无法打开工作区：';

const reconnect = 'SSH 工作区已断开。请在左栏点击「重新连接」，再检查远端服务是否仍在运行。';
export const remoteConnectionErrors = new Map([
  ['remote_disconnected', reconnect],
  ['remote_effect_unknown', 'SSH 连接中断。请重新连接并核对远端操作结果，避免重复执行。'],
  ['remote_session_not_open', reconnect],
  ['browser_ssh_disconnected', reconnect],
  ['remote_connecting', 'SSH 工作区正在连接，请等待连接完成。'],
  ['remote_helper_missing', '远端缺少 pa-helper，请在左栏点击「安装 helper」。'],
  ['remote_helper_version_mismatch', '远端 pa-helper 版本不匹配，请在左栏点击「升级 helper」。'],
  ['remote_helper_unavailable', '远端助手不可用，请在左栏检查 SSH 工作区连接。'],
]);
