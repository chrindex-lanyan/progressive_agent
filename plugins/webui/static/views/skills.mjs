// Public skills settings diagnostics. No filesystem or session RPC is available here.
export function describeSkillConfiguration(extra, disabled, {workspaceId, workspaceDir} = {}) {
  const context = typeof workspaceId === 'string' && workspaceId
    ? '当前工作区：' + workspaceId + '。'
    : '当前未提供明确的工作区标识。';
  const directory = typeof workspaceDir === 'string' && workspaceDir ? '设置公开的工作区目录：' + workspaceDir + '。' : '';
  const scope = context + directory + '只检查当前表单（包括未保存修改）；不会扫描目录、验证文件权限、查询会话或读取冻结快照。';
  const lines = [
    '用户来源 user：Core 用户目录下的 ~/.agents/skills。',
    '项目来源 project：实际执行工作区的 .agents/skills；此处未解析目录。',
    '附加来源：' + extra.length + ' 项；停用条目：' + disabled.length + ' 项。',
  ];
  const aliases = new Set(extra.map(row => row.alias));
  const paths = new Map();
  for (const {alias, path} of extra) {
    if (!path) continue;
    if (paths.has(path)) lines.push('附加来源「' + alias + '」与「' + paths.get(path) + '」填写了相同目录。');
    else paths.set(path, alias);
  }
  const unmatched = new Set();
  for (const id of disabled) {
    const match = /^extra\.([A-Za-z0-9_.-]{1,64}):[A-Za-z0-9_.-]{1,64}$/.exec(id);
    if (match && !aliases.has(match[1])) unmatched.add(match[1]);
  }
  for (const alias of unmatched) lines.push('停用列表引用了当前表单未配置的附加来源 extra.' + alias + '。');
  return {scope, lines};
}
