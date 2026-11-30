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
const compactions = {text: '按文本历史规则检查', blocked: '保留协议状态，预算不足时阻断'};
const efforts = new Set(['none', 'minimal', 'low', 'medium', 'high', 'xhigh', 'max']);
const plain = value => value !== null && typeof value === 'object' && !Array.isArray(value);
const known = (map, key) => typeof key === 'string' && Object.hasOwn(map, key);

export function adapterCapabilityRows(matrix, profile) {
  if (!profiles.has(profile) || !plain(matrix) || matrix.version !== 1
      || matrix.scope !== 'adapter_implementation' || matrix.unsupported_behavior !== 'reject'
      || !Array.isArray(matrix.profiles) || matrix.profiles.length > 16) return null;
  const matches = matrix.profiles.filter(row => plain(row) && row.profile === profile);
  if (matches.length !== 1) return null;
  const row = matches[0], thinking = row.thinking, continuation = row.continuation;
  const flags = ['text_input', 'function_tools', 'multiple_function_calls', 'image_input', 'structured_output'];
  if (flags.some(key => typeof row[key] !== 'boolean')
      || !plain(thinking) || !known(modes, thinking.mode) || !Array.isArray(thinking.efforts)
      || thinking.efforts.length > 7 || new Set(thinking.efforts).size !== thinking.efforts.length
      || thinking.efforts.some(value => !efforts.has(value))
      || !plain(continuation) || !known(states, continuation.state)
      || ['instructions', 'tools', 'effort'].some(key => !known(updates, continuation[key]))
      || !known(compactions, continuation.compaction)) return null;
  const supported = value => value ? '已接通；须确认模型支持' : '尚未接通，请求会被拒绝';
  return [
    ['文本输入', supported(row.text_input)],
    ['函数工具', supported(row.function_tools)],
    ['同轮多个函数调用', supported(row.multiple_function_calls)],
    ['图片输入', supported(row.image_input)],
    ['强制 JSON Schema 回复', row.structured_output ? supported(true) : '未启用；普通对话和函数工具不需要此能力'],
    ['思考模式', modes[thinking.mode]],
    ['思考挡位参数', thinking.efforts.length ? thinking.efforts.join('、') : '尚未接通'],
    ['历史保留', states[continuation.state]],
    ['思考续接中的指令变更', updates[continuation.instructions]],
    ['思考续接中的工具变更', updates[continuation.tools]],
    ['思考续接中的挡位变更', updates[continuation.effort]],
    ['历史压缩', compactions[continuation.compaction]],
  ];
}

export function renderAdapterCapabilities(doc, matrix, profile) {
  const rows = adapterCapabilityRows(matrix, profile);
  if (!rows) return null;
  const element = (tag, text) => {
    const node = doc.createElement(tag);
    if (text !== undefined) node.textContent = text;
    return node;
  };
  const details = element('details');
  details.className = 'settings-advanced settings-adapter-capabilities';
  details.append(element('summary', '接入能力与限制'));
  const note = element('p', '以下为程序已实现的接入范围；实际使用还取决于模型声明和所选端点的支持。未启用思考续接时使用文本模式。函数工具与强制 JSON Schema 回复是两种能力；纯文本模型可在模型设置中关闭工具调用。不支持的协议或操作不会自动切换。');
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
