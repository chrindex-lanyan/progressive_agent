// Read-only context/usage projection. It never calls RPC, mutates controls,
// compacts, stops or resumes anything; unavailable numbers stay "不可得".
import {$,status,STATUS_AUTO_CLEAR_MS} from './dom.mjs';
import {formatLocalTime, formatDuration} from '../time.mjs';

export function tokenText(value) {
  return Number.isSafeInteger(value) && value >= 0 ? String(value) : '不可得';
}
export function estimatedInputText(value) {
  return Number.isFinite(value) && value >= 0 ? String(value) : '不可得';
}
export function budgetSourceText(source) {
  if (source === 'model_window') return '跟随模型';
  if (source === 'operator_cap') return '人工上限';
  return '不可用';
}
function configuredContextBudgetText(value) {
  if (value === null) return '未设置';
  if (Number.isSafeInteger(value) && value >= 0) return String(value);
  return '不可用';
}
export function contextWindowSourceText(source) {
  if (source === 'declared') return '模型声明';
  if (source === 'legacy_harness_budget') return '人工上限';
  if (source === 'default_fallback') return '通用回退（非模型声明）';
  return '不可用';
}
function outputSourceText(source) {
  if (source === 'declared') return '模型声明';
  if (source === 'legacy_harness_budget') return '人工上限';
  if (source === 'default_fallback') return '通用回退';
  return '不可用';
}
function objectValue(value) {
  return value && typeof value === 'object' && !Array.isArray(value) ? value : null;
}
function firstInteger(...values) {
  for (const value of values) {
    if (Number.isSafeInteger(value) && value >= 0) return value;
  }
  return null;
}
function safeText(value, limit = 80) {
  if (typeof value !== 'string') return null;
  const text = value.replace(/[\u0000-\u001f\u007f]/g, '').trim();
  return text ? text.slice(0, limit) : null;
}
function countOf(value) {
  if (Number.isSafeInteger(value) && value >= 0) return value;
  if (Array.isArray(value)) return value.length;
  const object = objectValue(value);
  if (!object) return null;
  if (Array.isArray(object.applied)) return object.applied.length;
  return firstInteger(object.count, object.counts, object.transforms, object.plans,
    object.items, object.messages, object.covered_count, object.l1_count, object.l2_count,
    object.applied);
}
function l1Count(compaction, latest, plan) {
  return countOf(compaction.l1 ?? latest.l1 ?? plan.l1 ?? compaction.l1_count);
}
function l2Count(compaction, latest, plan) {
  if (Object.keys(plan).length && Object.hasOwn(plan, 'l2')) {
    const value = plan.l2;
    if (value === null) return 0;
    if (Number.isSafeInteger(value) && value >= 0) return value;
    if (Array.isArray(value)) return value.length;
    const object = objectValue(value);
    // plan.l2.count/covered_count describe how many messages the summary
    // covers, not how many L2 plans ran. The plan itself is one L2 plan;
    // explicit plan counters win when an older projection provides them.
    if (object) return firstInteger(object.plans, object.l2_count, object.applied) ?? 1;
    return 0;
  }
  return countOf(compaction.l2 ?? latest.l2 ?? compaction.l2_count);
}
function keepOf(value) {
  if (Number.isSafeInteger(value) && value >= 0) return value;
  if (Array.isArray(value)) return value.length;
  const object = objectValue(value);
  if (!object) return null;
  return firstInteger(object.recent_messages, object.messages, object.count,
    object.keep, object.keep_recent_messages);
}
function amountText(value) {
  if (Number.isSafeInteger(value) && value >= 0) return String(value);
  const object = objectValue(value);
  if (!object) return '不可得';
  const tokens = firstInteger(object.tokens, object.token_count, object.estimated_tokens);
  if (tokens !== null) return tokens + ' 词元';
  const bytes = firstInteger(object.bytes, object.byte_count);
  if (bytes !== null) return bytes + ' 字节';
  const messages = firstInteger(object.messages, object.message_count, object.count);
  return messages !== null ? messages + ' 条' : '不可得';
}
function modeText(...values) {
  for (const value of values) {
    const mode = safeText(value, 32)?.toLowerCase();
    if (!mode) continue;
    if (mode === 'automatic' || mode === 'auto') return '自动';
    if (mode === 'manual') return '手动';
  }
  return '不可得';
}
function summaryRef(compaction, summary, latest, plan) {
  const asset = objectValue(summary.asset) ?? objectValue(compaction.asset) ?? {};
  const summaryAsset = objectValue(summary.summary_asset) ?? {};
  const planAsset = objectValue(plan.l2?.summary_asset) ?? {};
  const candidates = [
    compaction.summary_asset_ref, compaction.summary_asset_id, compaction.summary_ref,
    planAsset.asset_ref, planAsset.asset_id, planAsset.sha256,
    compaction.summary_sha256, summary.asset_ref, summary.asset_id, summary.sha256,
    summaryAsset.asset_ref, summaryAsset.asset_id, summaryAsset.sha256,
    asset.asset_ref, asset.asset_id, asset.sha256, latest.summary_asset_ref,
  ];
  for (const value of candidates) {
    const ref = safeText(value, 96);
    if (ref) return ref;
  }
  return '不可得';
}
function summaryRequests(compaction, summary, latest) {
  return firstInteger(compaction.summary_requests, compaction.summary_request_count,
    compaction.compaction_requests, summary.requests, summary.request_count,
    latest.summary_requests);
}
export function compactionView(usage) {
  const compaction = objectValue(usage?.compaction);
  if (!compaction) return {visible: false, mode: '不可得', covered: '不可得',
    before: '不可得', after: '不可得', l1: '不可得', l2: '不可得', keep: '不可得',
    summaryRef: '不可得', requests: '不可得'};
  const summary = objectValue(compaction.last_summary) ?? objectValue(compaction.summary) ?? {};
  const latest = objectValue(compaction.latest) ?? objectValue(compaction.last) ?? {};
  const plan = objectValue(compaction.plan) ?? objectValue(latest.plan) ?? {};
  const mode = modeText(compaction.mode, latest.mode, summary.mode, plan.mode,
    compaction.latest_mode, compaction.last_mode);
  // The current checkpoint can arrive before its summary audit.
  const covered = firstInteger(compaction.covered_count, plan.l2?.covered_count,
    latest.covered_count, plan.covered_count, summary.covered_count,
    compaction.covered_messages, compaction.covered);
  const remaining = integer(plan.l2?.remaining_count);
  const before = amountText(compaction.before ?? summary.before ?? latest.before ?? plan.before
    ?? compaction.before_tokens ?? summary.before_tokens
    ?? plan.before_estimate_tokens ?? summary.before_estimate_tokens);
  const after = amountText(compaction.after ?? summary.after ?? latest.after ?? plan.after
    ?? compaction.after_tokens ?? summary.after_tokens
    ?? plan.after_estimate_tokens ?? summary.after_estimate_tokens);
  const l1 = l1Count(compaction, latest, plan);
  const l2 = l2Count(compaction, latest, plan);
  const keep = keepOf(compaction.keep ?? latest.keep ?? plan.keep ?? plan.l2?.keep_recent_messages
    ?? plan.l2?.l1_keep_recent_messages ?? summary.keep ?? compaction.keep_recent_messages);
  const ref = summaryRef(compaction, summary, latest, plan);
  const requests = summaryRequests(compaction, summary, latest);
  const fields = {mode,
    covered: covered === null ? '不可得' : covered + ' 条',
    remaining: remaining === null ? null : remaining + ' 条',
    before,
    after,
    l1: l1 === null ? '不可得' : String(l1),
    l2: l2 === null ? '不可得' : String(l2),
    keep: keep === null ? '不可得' : keep + ' 条',
    summaryRef: ref,
    requests: requests === null ? '不可得' : requests + ' 次' +
      (summary.reused === true ? '（已复用摘要）' : '')};
  const meaningful = ['mode', 'covered', 'before', 'after', 'l1', 'l2', 'keep', 'summaryRef']
    .some(key => fields[key] !== '不可得');
  const rawTrigger = objectValue(compaction.predicted_trigger);
  let predictedTrigger = '';
  if (rawTrigger) {
    const tokenMode = rawTrigger.unit === 'tokens'
      || firstInteger(rawTrigger.soft_pressure_tokens, rawTrigger.strict_limit_tokens) !== null;
    const soft = tokenMode
      ? firstInteger(rawTrigger.soft_pressure_tokens, rawTrigger.soft_pressure_bytes)
      : firstInteger(rawTrigger.soft_pressure_bytes);
    const strict = tokenMode
      ? firstInteger(rawTrigger.strict_limit_tokens, rawTrigger.strict_limit_bytes)
      : firstInteger(rawTrigger.strict_limit_bytes);
    const current = tokenMode
      ? firstInteger(rawTrigger.current_input_tokens)
      : firstInteger(rawTrigger.current_request_bytes);
    const unit = tokenMode ? 'tok' : 'B';
    const sourceLabel = tokenMode ? SOURCE_LABELS[safeText(rawTrigger.current_source, 32)] ?? '' : '';
    const pct = typeof rawTrigger.soft_pressure_percent === 'number' && Number.isFinite(rawTrigger.soft_pressure_percent)
      ? rawTrigger.soft_pressure_percent : null;
    if (rawTrigger.enabled === false) {
      predictedTrigger = '预计压缩触发：自动压缩已关闭';
    } else if (soft !== null || strict !== null) {
      const parts = [];
      if (soft !== null) parts.push(`软阈值 ${compactTokens(soft)} ${unit}`);
      if (strict !== null) {
        parts.push(`强制压缩阈值 ${compactTokens(strict)} ${unit}`);
      }
      if (current !== null) {
        const meta = [];
        if (sourceLabel) meta.push(sourceLabel);
        if (pct !== null) meta.push(`软阈值的 ${pct.toFixed(1)}%`);
        const suffix = meta.length ? (tokenMode ? `（${meta.join('，')}）` : ` (${meta.join(', ')})`) : '';
        parts.push(`当前 ${compactTokens(current)} ${unit}${suffix}`);
      }
      predictedTrigger = '预计压缩触发：' + parts.join(' · ');
    }
  }
  const history = Array.isArray(compaction.history) ? compaction.history.filter(objectValue) : [];
  const historyTotal = firstInteger(compaction.history_total) ?? history.length;
  if (compaction.manual_running) predictedTrigger = '正在压缩上下文…';
  else if (compaction.manual_pending) predictedTrigger = '手动压缩已排队，当前步骤结束后处理。';
  return {
    visible: meaningful || (requests !== null && requests > 0) || history.length > 0,
    ...fields,
    predictedTrigger,
    history,
    historyTotal,
  };
}
export function usageWarning(usage) {
  const budget = usage?.budget;
  if (integer(budget?.input_limit_tokens) !== null) {
    const remaining = integer(budget.remaining_input_tokens);
    if (remaining === null) return null;
    if (remaining === 0) return {level: 'exhausted', message: '按当前输入计算，本地发送余量已耗尽。请查看压缩记录。'};
    if (remaining < budget.input_limit_tokens / 10) {
      return {level: 'near', message: '本地发送余量不足 10%。下一步还需计入新消息和工具结果。'};
    }
    return null;
  }
  // Older Core versions only report the total context budget.
  if (!budget || !Number.isSafeInteger(budget.remaining_context_tokens)) return null;
  const remaining = budget.remaining_context_tokens;
  const capacities = [];
  if (Number.isSafeInteger(budget.context_budget_tokens) && budget.context_budget_tokens > 0) capacities.push(budget.context_budget_tokens);
  if (Number.isSafeInteger(budget.context_window) && budget.context_window > 0) capacities.push(budget.context_window);
  if (!capacities.length) return null;
  const capacity = Math.min(...capacities);
  if (remaining <= 0) return {level: 'exhausted', message: '有效窗口余量已耗尽。请查看压缩记录。'};
  if (remaining / capacity < 0.1) return {level: 'near', message: '有效窗口剩余不足 10%（' + remaining + ' / ' + capacity + ' tok）。'};
  return null;
}

function integer(value) {
  return Number.isSafeInteger(value) && value >= 0 ? value : null;
}
function grouped(value) {
  return integer(value) === null ? '—' : value.toLocaleString('en-US');
}
export function compactTokens(value) {
  const n = integer(value);
  if (n === null) return '—';
  if (n < 1_000) return String(n);
  const units = [[1e3, 'K'], [1e6, 'M'], [1e9, 'B'], [1e12, 'T']];
  for (let i = 0; i < units.length; i++) {
    const [scale, suffix] = units[i];
    const scaled = n / scale;
    const rounded = scaled >= 100 ? Math.round(scaled) : Math.round(scaled * 10) / 10;
    if (rounded < 1000 || i === units.length - 1) {
      const text = scaled >= 100 ? String(rounded) : rounded.toFixed(1).replace(/\.0$/, '');
      return text + suffix;
    }
  }
  return String(n);
}
function decimal(value) {
  return Number.isFinite(value) && value >= 0 ? value.toFixed(1) : null;
}
function runCounters(data) {
  if (data?.window) return {rounds: integer(data.window.rounds), steps: integer(data.window.steps)};
  if (!Array.isArray(data?.runs)) return {rounds: null, steps: null};
  let steps = 0;
  for (const run of data.runs) {
    const count = integer(run?.steps);
    if (count === null || !Number.isSafeInteger(steps + count)) return {rounds: data.runs.length, steps: null};
    steps += count;
  }
  return {rounds: data.runs.length, steps};
}
function latestMainStep(usage) {
  const steps = Array.isArray(usage?.steps) ? usage.steps : [];
  for (let i = steps.length - 1; i >= 0; i--) {
    if (steps[i]?.purpose === 'main') return steps[i];
  }
  return null;
}
function latestMainTps(usage) {
  const step = latestMainStep(usage);
  const duration = integer(step?.request_duration_ms);
  const completion = integer(step?.usage?.completion_tokens);
  if (!step || duration === null || duration <= 0 || completion === null) return {text: '—'};
  const text = decimal(completion * 1000 / duration);
  return {text: text === null ? '—' : text};
}
function cacheRate(usage) {
  const totals = objectValue(usage?.totals) ?? {};
  // Older Core versions only exposed independent totals. The new field is
  // explicitly null when no response reports a valid pair.
  const paired = Object.hasOwn(totals, 'cache_rate_tokens');
  const sample = paired ? objectValue(totals.cache_rate_tokens) ?? {} : totals;
  const cached = integer(sample.cached_tokens), prompt = integer(sample.prompt_tokens);
  if (cached === null || prompt === null || prompt <= 0 || cached > prompt) return {text: '—'};
  const rate = decimal(cached * 100 / prompt);
  return {
    text: rate === null ? '—' : rate + '%',
    detail: (paired ? '主请求命中' : '累计命中') + ' ' + grouped(cached) + ' / ' + grouped(prompt) + ' tok',
  };
}
function currentInput(budget) {
  const compacted = integer(budget.compacted_input_tokens);
  // An explicit null means the new snapshot has no usable estimate. Older
  // cores omit the field and only expose the last prompt and checkpoint.
  if (Object.hasOwn(budget, 'current_input_tokens')) {
    return {tokens: integer(budget.current_input_tokens), estimated: budget.current_input_estimated === true};
  }
  return {tokens: compacted ?? integer(budget.last_prompt_tokens), estimated: compacted !== null};
}
function contextUse(usage) {
  const budget = objectValue(usage?.budget) ?? {};
  const configured = integer(budget.context_budget_tokens), window = integer(budget.context_window);
  const current = currentInput(budget);
  // New cores scope the last measurement to the active model and compression
  // plan. Older ones only know whether the current projection is an estimate.
  const reported = Object.hasOwn(budget, 'reported_input_tokens')
    ? integer(budget.reported_input_tokens) : current.estimated ? null : current.tokens;
  const estimated = reported === null && current.estimated;
  const prompt = reported ?? (estimated ? current.tokens : null);
  const capacity = Math.min(configured ?? 0, window ?? 0);
  if (capacity <= 0 || prompt === null) return {percent: '—', source: '暂无用量', amount: '—'};
  const percent = prompt * 100 / capacity;
  const source = estimated ? (integer(budget.compacted_input_tokens) === null ? '当前估算' : '压缩后估算') : '最近主请求回传';
  return {percent: percent.toFixed(1) + '%', ratio: Math.min(100, percent), source, estimated,
    amount: compactTokens(prompt) + ' / ' + compactTokens(capacity) + ' tok'};
}
export function sessionPulseView(data) {
  const usage = objectValue(data?.usage) ?? {}, counters = runCounters(data);
  const tps = latestMainTps(usage), cache = cacheRate(usage), context = contextUse(usage);
  const totalCount = integer(usage.totals?.total_tokens);
  return {
    rounds: grouped(counters.rounds), steps: grouped(counters.steps),
    tps: tps.text,
    totalTokens: compactTokens(totalCount),
    cacheRate: cache.text,
    cacheDetail: cache.detail ?? '',
    context: (context.estimated ? '估算 ' : '') + context.percent, contextRatio: context.ratio ?? null,
    contextPercent: context.percent,
    contextSource: context.source, contextAmount: context.amount,
  };
}
const compactAmount = new Intl.NumberFormat('zh-CN', {notation: 'compact', maximumFractionDigits: 2});
const COMPACTION_HISTORY_INITIAL = 5;
const COMPACTION_HISTORY_STEP = 10;
const TRIGGER_LABELS = {manual: '手动', hard_gate: '强制压缩阈值', soft_pressure: '软压力', overflow_recovery: '溢出恢复', automatic: '自动'};
const SOURCE_LABELS = {protocol: '协议回传', protocol_calibrated: '协议校准', script_heuristic: '分语种估算', byte_heuristic: '字节估算', checkpoint_estimate: '压缩后估算'};
const OUTCOME_LABELS = {applied: '已应用', reused: '复用摘要', skipped: '已跳过', failed: '失败', rejected: '已拒绝', blocked: '发送受阻'};
const OUTCOME_TONES = {applied: 'is-ok', reused: 'is-ok', skipped: 'is-warn', failed: 'is-error', rejected: 'is-error', blocked: 'is-error'};
function compactionOutcomeLabel(row, outKey) {
  if (outKey === 'failed' && row.summary_failure?.extension) return '追加摘要失败';
  if (outKey === 'applied' && row.projection_version === 3 && row.l1_added === 0
      && (firstInteger(row.l1_reused) ?? 0) > 0) return '已沿用';
  if (outKey === 'reused') {
    const isL2 = row.projection_version === 4 || (firstInteger(row.l2_covered_count) ?? 0) > 0;
    return isL2 ? '复用摘要' : '沿用 L1';
  }
  return OUTCOME_LABELS[outKey] ?? outKey;
}
function compactionPreviews(row) {
  const added = firstInteger(row.l1_added), reused = firstInteger(row.l1_reused);
  if (added === null || reused === null) {
    const total = firstInteger(row.l1_transforms);
    return total ? `L1 ${total}` : '';
  }
  const parts = [];
  if (added) parts.push(`新增 ${added}`);
  if (reused) parts.push(`沿用 ${reused}`);
  return parts.length ? 'L1 ' + parts.join(' · ') : '';
}
function compactionClock(raw) {
  const label = formatLocalTime(raw);
  if (!label) return '';
  const match = label.match(/\b(\d{2}:\d{2}(?::\d{2})?)\b/);
  return match ? match[1] : label;
}
const COMPACTION_REASONS = {
  cancelled: '已取消压缩，保留原上下文',
  budget_exhausted: '模型调用预算已耗尽',
  manual_compact_error: '手动压缩未完成，请核对模型配置及会话状态',
  l2_disabled: 'L2 摘要压缩已关闭',
  compaction_disabled: '上下文压缩已关闭',
  root_image_context_protected: '当前图片上下文需要保留',
  provider_continuation_protected: '当前历史包含必须保留的模型续接信息',
  request_wire_limit: '主请求大小超过本地字节上限',
  no_legal_transform: '可用的压缩方式无法让主请求满足发送限制',
  l2_no_legal_coverage: '保留近期消息和完整工具调用后，暂无可压缩的历史',
  l2_protected_tool: '历史中有执行效果未知的工具，主模型尚未回应这条结果，已保留完整的工具调用和结果',
  l2_input_limit: '保留完整的工具调用和结果后，最小可压缩片段仍超出摘要输入预算',
  l2_summary_wire_limit: '摘要请求编码后仍超出发送预算，未发送摘要请求',
  l2_recent_window: '需保留近期保护窗口内的消息及配对的工具调用',
  l2_no_new_history: '上次压缩后没有新增可摘要的历史',
  l2_planning_failed: '无法确定可摘要的历史范围',
  l2_plan_invalid: '摘要未满足压缩要求，已保留原文',
  l2_summary_request_failed: '摘要模型请求失败',
  l2_summary_invalid_output: '摘要模型返回内容无效',
  l2_summary_insufficient: '压缩后仍超过上下文限制',
  l2_summary_request_invalid: '无法构造有效的摘要请求',
  l2_summary_input_failed: '无法整理待摘要的历史',
};
const tag=value=>typeof value==='string'&&/^[a-z][a-z0-9_]{0,79}$/.test(value)?value:'';
export function modelFailureTags(failure) {
  if (!failure) return '';
  const {http_status,kind,code}=failure;
  return [Number.isInteger(http_status)&&http_status>=400&&http_status<=599?'HTTP '+http_status:'',tag(kind),tag(code)].filter(Boolean).join(' · ');
}
export function compactionReason(row) {
  const reason = safeText(row.reason, 64);
  if (!reason || !Object.hasOwn(COMPACTION_REASONS, reason)) return '';
  const failure = row.summary_failure;
  const model = safeText(failure?.wire_model) || safeText(failure?.selection?.model_id);
  const detail = modelFailureTags(failure?.error) || tag(failure?.reason);
  const message = reason === 'l2_summary_invalid_output' && detail === 'invalid_summary_fields'
    ? '摘要字段不符合要求' : reason === 'l2_summary_invalid_output' && detail === 'summary_too_large'
      ? '摘要内容过长' : COMPACTION_REASONS[reason];
  return [message, model, detail].filter(Boolean).join(' · ');
}
export function compactionSize(row) {
  const before = firstInteger(row.before_bytes), after = firstInteger(row.after_bytes);
  if (before === null || after === null) return '';
  const reduction = before > after ? Math.round(((before - after) / before) * 100) : 0;
  const pct = reduction > 0 ? ` (-${reduction}%)` : '';
  const tokens = row.unit === 'tokens';
  return `${tokens ? '估算 ' : ''}${compactTokens(before)} → ${compactTokens(after)} ${tokens ? 'tok' : 'B'}${pct}`;
}
export function createUsageView(state) {
  let historyEpoch = -1, historyLimit = COMPACTION_HISTORY_INITIAL, historySig = '';
  let lastManualSeq;
  function set(id, value) { const node = $(id); if (node) node.textContent = value; }
  // Only validated numeric projections use this renderer, never asset references or currency.
  function setMetric(id, value) {
    const node = $(id);
    if (!node) return;
    const parts = [];
    let offset = 0;
    for (const match of value.matchAll(/(?<![\w.])\d+(?:\.\d+)?(?:e[+-]?\d+)?(?![\w.])/gi)) {
      const number = Number(match[0]);
      if (number < 10000 || number > Number.MAX_SAFE_INTEGER) continue;
      const [whole, fraction] = match[0].split('.');
      const exact = whole.replace(/\B(?=(\d{3})+(?!\d))/g, ',') + (fraction === undefined ? '' : '.' + fraction);
      const detail = document.createElement('small');
      detail.className = 'usage-exact';
      detail.textContent = '（' + exact + '）';
      parts.push(value.slice(offset, match.index), compactAmount.format(number), detail);
      offset = match.index + match[0].length;
    }
    if (!parts.length) { node.textContent = value; return; }
    parts.push(value.slice(offset));
    node.textContent = '';
    node.append(...parts);
  }
  function setHidden(id, hidden) { const node = $(id); if (node) node.hidden = hidden; }
  function hideCompaction() { setHidden('usage-compaction', true); setHidden('usage-predicted-trigger', true); setHidden('usage-compaction-history', true); }
  let lastRenderSig = null;
  function render() {
    if (historyEpoch !== state.epoch) {
      historyEpoch = state.epoch;
      historyLimit = COMPACTION_HISTORY_INITIAL;
      historySig = '';
      lastManualSeq = undefined;
      status('manual-compact-feedback', '');
      const box = $('usage-compaction-history');
      if (box) box.open = false;
    }
    const session = state.session;
    const usage = state.data?.usage ?? null;
    const sig = JSON.stringify([
      session?.id ?? null,
      state.epoch ?? null,
      historyLimit,
      usage,
      state.data?.window ?? null,
      state.data?.window ? null : (state.data?.runs ?? null),
    ]);
    if (sig === lastRenderSig) return;
    lastRenderSig = sig;
    const pulse = sessionPulseView(state.data);
    const warning = usageWarning(usage);
    const inputLimit = integer(usage?.budget?.input_limit_tokens);
    set('pulse-context-label', '上下文');
    set('usage-context-percent', pulse.contextPercent);
    set('usage-context-amount', pulse.contextAmount);
    set('usage-context-source', pulse.contextSource);
    set('usage-cache-rate', pulse.cacheRate);
    const cache = $('usage-cache-rate');
    if (cache) cache.title = pulse.cacheDetail;
    setHidden('session-pulse', !session);
    for (const [id, value] of Object.entries({
      'pulse-rounds': pulse.rounds, 'pulse-steps': pulse.steps, 'pulse-tps': pulse.tps,
      'pulse-total-tokens': pulse.totalTokens, 'pulse-cache-rate': pulse.cacheRate,
      'pulse-context': pulse.context,
    })) set(id, value);
    for (const ring of [$('pulse-context-ring'), $('usage-context-track')]) {
      if (!ring?.style) continue;
      const pct = pulse.contextRatio;
      ring.hidden = pct === null;
      if (pct !== null) {
        ring.style.setProperty('--ctx-pct', pct.toFixed(1) + '%');
        ring.dataset.level = warning?.level === 'exhausted' || pct >= 95 ? 'danger'
          : warning?.level === 'near' || pct >= 80 ? 'warn' : 'ok';
      }
    }
    if (!$('usage-panel')) return;
    setHidden('usage-inspection', true);
    set('usage-inspection', '');
    if (!session) {
      set('usage-empty', '请选择会话');
      setHidden('usage-empty', false); setHidden('usage-body', true);
      setHidden('usage-warning', true);
      hideCompaction();
      return;
    }
    if (!usage || typeof usage !== 'object' || Array.isArray(usage)) {
      set('usage-empty', '暂无用量记录');
      setHidden('usage-empty', false); setHidden('usage-body', true);
      setHidden('usage-warning', true);
      hideCompaction();
      return;
    }
    setHidden('usage-empty', true); setHidden('usage-body', false);
    const totals = usage.totals && typeof usage.totals === 'object' && !Array.isArray(usage.totals) ? usage.totals : {};
    const budget = usage.budget && typeof usage.budget === 'object' && !Array.isArray(usage.budget) ? usage.budget : {};
    const lastUsage = usage.last && typeof usage.last === 'object' && usage.last.usage && typeof usage.last.usage === 'object' ? usage.last.usage : {};
    // estimated_input_tokens is an approximate script-aware heuristic and may be null; never fake a value.
    const compacted = integer(budget.compacted_input_tokens);
    const lastPrompt = integer(budget.last_prompt_tokens) ??
      (usage.last?.purpose && usage.last.purpose !== 'main' ? null : integer(lastUsage.prompt_tokens));
    setMetric('usage-last-input', tokenText(lastPrompt));
    const {tokens, estimated} = currentInput(budget);
    const lastMain = usage.last?.purpose && usage.last.purpose !== 'main' ? latestMainStep(usage) : usage.last;
    const estimate = estimated || (tokens === null && Object.hasOwn(budget, 'current_input_tokens'))
      ? tokens : lastMain?.estimated_input_tokens;
    set('usage-estimated-input-label', compacted !== null ? '压缩后估算输入' : estimated ? '当前输入估算' : '最近主请求估算');
    setMetric('usage-estimated-input', estimatedInputText(estimate));
    setHidden('usage-input-limit-card', inputLimit === null);
    setMetric('usage-input-limit', tokenText(inputLimit));
    setHidden('usage-input-remaining-card', inputLimit === null);
    setHidden('usage-input-remaining-detail-card', inputLimit === null);
    const remainingLabel = estimated ? '本地发送余量（估算）' : '本地发送余量';
    set('usage-input-remaining-label', remainingLabel);
    set('usage-input-remaining-detail-label', remainingLabel);
    set('usage-input-remaining', compactTokens(budget.remaining_input_tokens));
    setMetric('usage-input-remaining-detail', tokenText(budget.remaining_input_tokens));
    set('usage-remaining-label', estimated ? '有效窗口余量（估算）' : '有效窗口余量');
    setMetric('usage-remaining', tokenText(budget.remaining_context_tokens));
    setHidden('usage-budget-card', integer(budget.context_budget_tokens) !== null && budget.context_budget_tokens === budget.context_window);
    setMetric('usage-budget', tokenText(budget.context_budget_tokens));
    setMetric('usage-window', tokenText(budget.context_window));
    set('usage-prompt-total', compactTokens(totals.prompt_tokens));
    set('usage-completion-total', compactTokens(totals.completion_tokens));
    setMetric('usage-prompt-total-detail', tokenText(totals.prompt_tokens));
    setMetric('usage-completion-total-detail', tokenText(totals.completion_tokens));
    setMetric('usage-total', tokenText(totals.total_tokens));
    setMetric('usage-cached', tokenText(totals.cached_tokens));
    setMetric('usage-cache-hit', tokenText(totals.cache_hit_tokens));
    const dupCache = integer(totals.cache_hit_tokens) !== null && integer(totals.cached_tokens) === integer(totals.cache_hit_tokens);
    setHidden('usage-cache-hit-card', dupCache);
    setMetric('usage-reasoning', tokenText(totals.reasoning_tokens));
    const cumulative = cumulativeView(usage.cumulative);
    setHidden('usage-cumulative', !cumulative.visible);
    setMetric('usage-cumulative-requests', cumulative.requests);
    setMetric('usage-cumulative-tokens-value', cumulative.tokensValue);
    setHidden('usage-cumulative-duration-card', cumulative.duration === null);
    set('usage-cumulative-duration', cumulative.duration ?? '—');
    set('usage-cumulative-cost-value', cumulative.costValue);
    const costValueNode = $('usage-cumulative-cost-value');
    if (costValueNode) {
      if (cumulative.costTitle) costValueNode.setAttribute('title', cumulative.costTitle);
      else costValueNode.removeAttribute?.('title');
    }
    setHidden('usage-cumulative-counts', !cumulative.counts);
    setMetric('usage-cumulative-counts', cumulative.counts);
    setHidden('usage-cumulative-tokens', !cumulative.tokens);
    setMetric('usage-cumulative-tokens', cumulative.tokens);
    setHidden('usage-cumulative-cost', !cumulative.cost);
    set('usage-cumulative-cost', cumulative.cost);

    const sameReqCount = cumulative.visible && integer(usage.requests) !== null && usage.requests === usage.cumulative?.requests;
    setHidden('usage-requests', sameReqCount || usage.requests == null);
    setMetric('usage-requests', '模型响应 ' + tokenText(usage.requests));
    const missingCount = integer(usage.missing_usage);
    setHidden('usage-missing', missingCount === null || missingCount === 0);
    setMetric('usage-missing', '缺用量响应 ' + tokenText(usage.missing_usage));

    const sourceParts = [];
    const capVal = budget.configured_context_budget_tokens;
    if (budget.context_budget_source === 'operator_cap' || (capVal !== null && capVal !== undefined)) {
      sourceParts.push((budget.context_budget_source === 'operator_cap' ? '人工上限 ' : '预算上限 ') + configuredContextBudgetText(capVal));
    } else if (budget.context_budget_source && budget.context_budget_source !== 'model_window') {
      sourceParts.push('来源 ' + budgetSourceText(budget.context_budget_source));
    }
    sourceParts.push('窗口 ' + contextWindowSourceText(budget.source));
    if (Number.isSafeInteger(budget.max_output_tokens) && budget.max_output_tokens >= 0
      && typeof budget.max_output_source === 'string') {
      const sameSource = budget.max_output_source === budget.source;
      sourceParts.push('最大输出 ' + tokenText(budget.max_output_tokens) + (sameSource ? '' : '（' + outputSourceText(budget.max_output_source) + '）'));
    }
    setMetric('usage-source', sourceParts.join(' · '));
    const candidate = [...(Array.isArray(usage.steps) ? usage.steps : [])].reverse().find(step =>
      step?.purpose === 'main' && step.inspection_candidate?.version === 1 && step.inspection_candidate.advisory_only === true
      && step.inspection_candidate.reason === 'canonical_reasoning_bytes_threshold'
      && Number.isSafeInteger(step.inspection_candidate.reasoning_bytes) && step.inspection_candidate.reasoning_bytes >= 1024
      && Number.isSafeInteger(step.inspection_candidate.threshold_bytes) && step.inspection_candidate.threshold_bytes >= 1024
      && step.inspection_candidate.reasoning_bytes >= step.inspection_candidate.threshold_bytes)?.inspection_candidate;
    if (candidate) {
      setHidden('usage-inspection', false);
      setMetric('usage-inspection', '推理文本达到检查阈值：' + candidate.reasoning_bytes + ' / ' + candidate.threshold_bytes + ' B');
    }
    const compaction = compactionView(usage);
    const active = usage.compaction?.manual_pending || usage.compaction?.manual_running;
    setHidden('usage-compact-state', !active);
    set('usage-compact-state', active ? compaction.predictedTrigger : '');
    setHidden('usage-compaction', !compaction.visible);
    set('usage-compaction-mode', compaction.mode);
    setMetric('usage-compaction-covered', compaction.covered);
    setHidden('usage-compaction-remaining-card', compaction.remaining == null);
    setMetric('usage-compaction-remaining', compaction.remaining ?? '不可得');
    setMetric('usage-compaction-before', compaction.before);
    setMetric('usage-compaction-after', compaction.after);
    setMetric('usage-compaction-l1', compaction.l1);
    setMetric('usage-compaction-l2', compaction.l2);
    setMetric('usage-compaction-keep', compaction.keep);
    set('usage-compaction-summary', '摘要引用：' + compaction.summaryRef);
    setMetric('usage-compaction-requests', '摘要请求：' + compaction.requests);
    const triggerText = active ? '' : compaction.predictedTrigger || '';
    setHidden('usage-compaction-trigger', !compaction.visible || !triggerText);
    if (compaction.visible && triggerText) set('usage-compaction-trigger', triggerText);
    setHidden('usage-predicted-trigger', compaction.visible || !triggerText);
    if (!compaction.visible && triggerText) set('usage-predicted-trigger', triggerText);
    const histBox = $('usage-compaction-history');
    const histList = $('usage-compaction-history-list');
    const histMore = $('usage-compaction-history-more');
    const histRows = compaction.history ?? [];
    // The first projection after switching sessions is a baseline, not a new result.
    const latest = histRows.find(row => row.mode === 'manual');
    if (lastManualSeq !== undefined && latest && latest.seq !== lastManualSeq) {
      const label = latest.outcome === 'applied' ? '上下文压缩完成' : '手动压缩' + compactionOutcomeLabel(latest, latest.outcome);
      const message = [label, compactionReason(latest) || compactionSize(latest)].filter(Boolean).join(' · ');
      status('manual-compact-feedback', message, OUTCOME_TONES[latest.outcome], {autoClearMs: STATUS_AUTO_CLEAR_MS});
    }
    lastManualSeq = latest?.seq ?? null;
    if (histBox && histList) {
      histBox.hidden = !histRows.length;
      if (histRows.length) {
        const shown = Math.min(historyLimit, histRows.length);
        const total = Math.max(compaction.historyTotal ?? histRows.length, histRows.length);
        set('usage-compaction-history-summary', `压缩记录（${total} 条${total > histRows.length ? `，保留最近 ${histRows.length} 条` : ''}）`);
        const sig = JSON.stringify([historyEpoch, shown, total, histRows.slice(0, shown)]);
        if (sig !== historySig) {
          historySig = sig;
          const items = histRows.slice(0, shown).map(row => {
            const li = document.createElement('li');
            li.className = 'compaction-history-item';
            const top = document.createElement('div');
            top.className = 'compaction-history-head';
            const modeChip = document.createElement('span');
            modeChip.className = 'badge';
            modeChip.textContent = row.mode === 'manual' ? '手动' : '自动';
            const outKey = safeText(row.outcome, 24) ?? 'applied';
            const outChip = document.createElement('span');
            outChip.className = 'badge ' + (OUTCOME_TONES[outKey] ?? '');
            outChip.textContent = compactionOutcomeLabel(row, outKey);
            top.append(modeChip, outChip);
            const trigKey = safeText(row.trigger, 32);
            if (trigKey && TRIGGER_LABELS[trigKey] && trigKey !== row.mode) {
              const trig = document.createElement('span');
              trig.className = 'compaction-history-tag';
              trig.textContent = TRIGGER_LABELS[trigKey];
              top.append(trig);
            }
            const stampParts = [];
            if (row.seq != null && String(row.seq)) stampParts.push('#' + String(row.seq));
            const clock = compactionClock(row.created_at);
            if (clock) stampParts.push(clock);
            if (stampParts.length) {
              const stamp = document.createElement('span');
              stamp.className = 'compaction-history-time';
              stamp.textContent = stampParts.join(' · ');
              top.append(stamp);
            }
            li.append(top);
            const detailParts = [];
            const size = compactionSize(row);
            if (size) detailParts.push(size);
            const previews = compactionPreviews(row);
            if (previews) detailParts.push(previews);
            const l2 = firstInteger(row.l2_covered_count);
            if (l2 !== null && l2 > 0) detailParts.push(`L2 ${l2} 条`);
            if (row.l2_excerpted === true) detailParts.push('超限摘录 · 部分细节已省略');
            const reusedSteps = firstInteger(row.reused_steps);
            if (reusedSteps !== null && reusedSteps > 0) detailParts.push(`后续沿用 ${reusedSteps} 步`);
            const skips = firstInteger(row.skip_count);
            if (skips !== null && skips > 1) detailParts.push(`连续 ${skips} 次`);
            const reason = compactionReason(row);
            if (reason) detailParts.push(reason);
            const skip = compactionReason({reason: row.l2_skip});
            if (skip) detailParts.push('L2 已跳过 · ' + skip);
            if (detailParts.length) {
              const meta = document.createElement('p');
              meta.className = 'compaction-history-meta';
              meta.textContent = detailParts.join(' · ');
              li.append(meta);
            }
            return li;
          });
          histList.replaceChildren(...items);
        }
        if (histMore) {
          const remaining = histRows.length - shown;
          histMore.hidden = remaining <= 0;
          if (remaining > 0) {
            histMore.textContent = `显示更多（剩余 ${remaining} 条）`;
            histMore.onclick = () => { historyLimit += COMPACTION_HISTORY_STEP; render(); };
          }
        }
      }
    }
    setHidden('usage-warning', !warning);
    set('usage-warning', warning?.message ?? '');
  }
  return {render};
}

function cumulativeCost(c) {
  const complete = c.cost_status === 'estimated';
  const amounts = [];
  for (const row of Array.isArray(c.cost_estimates) ? c.cost_estimates : []) {
    const amount = complete ? row?.total : row?.known_subtotal;
    if (typeof row?.currency !== 'string' || !/^[A-Z]{3}$/.test(row.currency) || !Number.isFinite(amount) || amount < 0) continue;
    amounts.push(row.currency + ' ' + (amount > 0 && amount < 0.000001 ? String(amount) : amount.toFixed(6)));
  }
  const requests = integer(c.requests), unsent = integer(c.not_sent_requests), unpriced = integer(c.unpriced_requests);
  const eligible = requests !== null && unsent !== null ? requests - unsent : null;
  const pricedRatio = eligible !== null && eligible > 0 && unpriced !== null && unpriced <= eligible
    ? (eligible - unpriced) + '/' + eligible
    : null;
  if (complete && amounts.length) {
    return {value: amounts.join(' · '), title: '按请求时单价估算，非账单', detail: ''};
  }
  if (!complete && amounts.length) {
    return {
      value: amounts.join(' · ') + '（部分）',
      title: '部分请求缺少用量或单价，仅为已知小计，非完整账单',
      detail: pricedRatio ? '部分已计价 ' + pricedRatio + '（完整费用未知）' : '部分请求缺单价，完整费用未知',
    };
  }
  return {
    value: '未计价',
    title: pricedRatio ? '缺少完整用量或模型单价（已计价 ' + pricedRatio + '）' : '缺少完整用量或模型单价',
    detail: '',
  };
}

export function cumulativeView(value) {
  const c = objectValue(value);
  if (!c) {
    return {visible:false, requests:'—', tokensValue:'—', duration:null, costValue:'—', costTitle:'', counts:'', tokens:'', cost:''};
  }
  const hasLimit = v => Number.isSafeInteger(v) && v >= 0;
  const requests = hasLimit(c.max_requests)
    ? tokenText(c.requests) + ' / ' + tokenText(c.max_requests)
    : tokenText(c.requests);
  const tokensValue = hasLimit(c.max_tokens)
    ? tokenText(c.charged_tokens) + ' / ' + tokenText(c.max_tokens)
    : tokenText(c.charged_tokens);
  const duration = formatDuration(c.observed_wall_ms);

  const purposes = {main:'主模型', context_summary:'摘要', title:'自动标题', auto_approval:'自动审批', member:'团队成员', subagent:'子代理'};
  const countDetails = [];
  const registered = objectValue(c.by_purpose);
  if (registered) {
    const active = Object.entries(purposes)
      .filter(([key]) => Number.isSafeInteger(registered[key]) && registered[key] > 0);
    const onlyMainSame = active.length === 1 && active[0][0] === 'main' && registered.main === c.requests;
    if (active.length && !onlyMainSame) {
      countDetails.push(active.map(([key, label]) => label + ' ' + tokenText(registered[key])).join(' · '));
    }
  }
  if (integer(c.pending_requests) > 0) countDetails.push('未结算 ' + tokenText(c.pending_requests));
  if (integer(c.failed_requests) > 0) countDetails.push('失败 ' + tokenText(c.failed_requests));
  if (integer(c.not_sent_requests) > 0) countDetails.push('未发出 ' + tokenText(c.not_sent_requests));
  if (integer(c.recorded_retry_requests) > 0) countDetails.push('重试 ' + tokenText(c.recorded_retry_requests));
  if (integer(c.legacy_requests) > 0) countDetails.push('预算前结转 ' + tokenText(c.legacy_requests));

  const tokenDetails = [];
  const est = integer(c.estimated_tokens);
  const unk = integer(c.unknown_usage_requests);
  const legTok = integer(c.legacy_reported_tokens);
  const legUnk = integer(c.legacy_unknown_usage_requests);
  if (est > 0) {
    tokenDetails.push('已报告 ' + tokenText(c.reported_tokens));
    tokenDetails.push('预留估算 ' + tokenText(est));
  }
  if (unk > 0) tokenDetails.push('缺用量 ' + tokenText(unk) + ' 次');
  if (legTok > 0 || legUnk > 0) {
    const parts = [];
    if (legTok > 0) parts.push('已报告 ' + tokenText(legTok));
    if (legUnk > 0) parts.push('缺用量 ' + tokenText(legUnk) + ' 次');
    tokenDetails.push('预算前：' + parts.join('，'));
  }

  const costInfo = cumulativeCost(c);
  return {
    visible:true,
    requests,
    tokensValue,
    duration,
    costValue:costInfo.value,
    costTitle:costInfo.title,
    counts:countDetails.join(' · '),
    tokens:tokenDetails.join(' · '),
    cost:costInfo.detail,
  };
}
