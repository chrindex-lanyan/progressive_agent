// Adapter implementation metadata is not a model declaration or a probe result.
const profiles = new Set(['open_ai', 'deep_seek', 'open_ai_responses', 'anthropic_messages']);
const modes = {
  unsupported: '尚未接通',
  chat_effort: '推理强度；不保留推理载体',
  deepseek: '显式开关与思考挡位',
  responses_effort: '显式思考挡位与加密续接',
  anthropic_thinking: '显式自适应或手动预算',
};
const states = {text: '文本历史', reasoning_content: '保留思考正文；工具历史须完整',
  encrypted_items: '完整加密原项', signed_blocks: '完整思考、签名与脱敏块'};
const updates = {reproject: '按当前文本历史规则检查', append: '追加新指令，保留原前缀',
  explicit_dynamic_tools: '须另行启用动态工具；同名定义变化阻断',
  explicit_user_boundary: '须另行启用；仅在新的用户输入前变更',
  per_request: '按请求生效；历史仍有效，只影响缓存',
  blocked: '已有思考状态后阻断', unsupported: '尚未接通'};
const compactions = {checkpoint: '可按完整轮次生成摘要，保留近期续接状态', text: '按文本历史规则检查', blocked: '保留协议状态，预算不足时阻断'};
const efforts = new Set(['none', 'minimal', 'low', 'medium', 'high', 'xhigh', 'max']);
const plain = value => value !== null && typeof value === 'object' && !Array.isArray(value);
const known = (map, key) => typeof key === 'string' && Object.hasOwn(map, key);

// null denotes an older Core. An empty list means no active plugin for this protocol.
export function adapterPlugins(matrix, profile) {
  if (matrix?.version !== 1 || matrix.scope !== 'adapter_implementation' || !Array.isArray(matrix.plugins)) return null;
  return matrix.plugins.filter(row => row?.profile === profile && typeof row.id === 'string' && row.id);
}

// DeepSeek search predates the inference selector and works with direct chat.
export function searchRoutes(routes, profile, plugin) {
  return routes.filter(row => row.id === plugin || (profile === 'deep_seek' && row.id === 'deepseek'));
}

export function adapterRoute(matrix, profile, plugin = '') {
  if (matrix?.version !== 1 || matrix.scope !== 'adapter_implementation' || !Array.isArray(matrix.profiles)) return null;
  const plugins = plugin && adapterPlugins(matrix, profile);
  const rows = plugins ? plugins.filter(row => row.id === plugin) : matrix.profiles.filter(row => row?.profile === profile);
  return rows.length === 1 ? rows[0] : null;
}

export function adapterCapabilityRows(matrix, profile, plugin = '') {
  if (!profiles.has(profile) || !plain(matrix) || matrix.version !== 1
      || matrix.scope !== 'adapter_implementation' || matrix.unsupported_behavior !== 'reject'
      || !Array.isArray(matrix.profiles) || matrix.profiles.length > 16) return null;
  const row = adapterRoute(matrix, profile, plugin);
  if (!row) return null;
  const {thinking, continuation, declared} = row;
  const flags = ['text_input', 'function_tools', 'multiple_function_calls', 'image_input', 'structured_output'];
  if (flags.some(key => typeof row[key] !== 'boolean')
      || !plain(thinking) || !known(modes, thinking.mode) || !Array.isArray(thinking.efforts)
      || thinking.efforts.length > 7 || new Set(thinking.efforts).size !== thinking.efforts.length
      || thinking.efforts.some(value => !efforts.has(value))
      || !plain(continuation) || !known(states, continuation.state)
      || ['instructions', 'tools', 'effort'].some(key => !known(updates, continuation[key]))
      || !known(compactions, continuation.compaction)) return null;
  const supported = (value, advertised) => value ? '支持' : advertised ? '插件已声明，当前未接入' : '未支持';
  const plugins = searchRoutes(adapterPlugins(matrix, profile) ?? [], profile, plugin);
  const webSupport = key => supported(plugins.some(item => item[key] === true), plugins.some(item => item.declared?.[key] === true));
  const omitted = Array.isArray(declared?.thinking_levels)
    ? declared.thinking_levels.filter(level => typeof level === 'string' && !thinking.efforts.includes(level)) : [];
  return [
    ['文本输入', supported(row.text_input)],
    ['函数工具', supported(row.function_tools)],
    ['同轮多个函数调用', supported(row.multiple_function_calls)],
    ['图片输入', supported(row.image_input, declared?.image_input)],
    ...(plugins?.length ? [['插件网页搜索', webSupport('web_search')], ['插件网页提取', webSupport('web_extract')]] : []),
    ['强制 JSON Schema 回复', row.structured_output ? supported(true) : '未启用；普通对话和函数工具不需要此能力'],
    ['思考模式', modes[thinking.mode]],
    ['思考挡位参数', thinking.efforts.length ? thinking.efforts.join('、') : '尚未接通'],
    ...(omitted.length ? [['插件声明但未接入的挡位', omitted.join('、')]] : []),
    ['历史保留', states[continuation.state]],
    ['思考续接中的指令变更', updates[continuation.instructions]],
    ['思考续接中的工具变更', updates[continuation.tools]],
    ['思考续接中的挡位变更', updates[continuation.effort]],
    ['历史压缩', compactions[continuation.compaction]],
  ];
}

export function renderAdapterCapabilities(doc, matrix, profile, plugin = '') {
  const rows = adapterCapabilityRows(matrix, profile, plugin);
  if (!rows) return null;
  const element = (tag, text) => {
    const node = doc.createElement(tag);
    if (text !== undefined) node.textContent = text;
    return node;
  };
  const details = element('details');
  details.className = 'settings-advanced settings-adapter-capabilities';
  details.append(element('summary', '接入能力与限制'));
  const note = element('p', '实际能力以模型与端点为准。');
  note.className = 'settings-note'; details.append(note);
  const table = element('table');
  table.setAttribute('aria-label', '当前协议接入能力');
  const body = element('tbody');
  for (const [label, value] of rows) {
    const row = element('tr'), heading = element('th', label);
    heading.setAttribute('scope', 'row');
    row.append(heading, element('td', value)); body.append(row);
  }
  table.append(body); details.append(table);
  return details;
}
