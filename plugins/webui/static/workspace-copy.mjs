// One wording per workspace failure (WDA-009).
//
// Deep links, the workbench client and the Core error mapping previously each
// spelled "missing workspace id / unknown workspace / could not open" their own
// way, so operators and automation could not rely on a stable prefix. Keep the
// three sentences here and import them everywhere.
export const MISSING_WORKSPACE_ID = '工作台链接缺少工作区 ID；请从左栏打开工作区。';
export const UNKNOWN_WORKSPACE = '当前工作区不存在或已被移除；请从左栏重新打开工作区。';
export const WORKSPACE_OPEN_FAILED = '无法打开工作区：';
