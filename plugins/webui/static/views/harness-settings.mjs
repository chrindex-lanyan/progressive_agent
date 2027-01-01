// Harness settings (runtime/prompts/tools). Read/write is capability gated;
// no provider credentials or secret values are edited here.
import {el} from '../renderers/safe.mjs';
import {$,status,STATUS_AUTO_CLEAR_MS} from './dom.mjs';
import {describeSkillConfiguration} from './skills.mjs';
import {compactTokens} from './usage.mjs';
import {context,current as currentSession,currentModelSelection,HARNESS_CAPABILITIES,displayedHarnessCapabilities,harnessSupported,ingressDomain,ingressOperationSupported,hasGlobalOrScopedCapability,hasScopedCapability} from '../state.mjs';
import {callGlobalOrScopedRpc,isRevisionConflict} from '../rpc.mjs';

export const PROMPT_MAX_BYTES = 128 * 1024;
export const SOFT_TRIGGER_PCT_MIN = 25;
export const SOFT_TRIGGER_PCT_MAX = 72;
const COMPACTION_HARD_RATIO_NUM = 4;
const COMPACTION_HARD_RATIO_DEN = 5;
const COMPACTION_SOFT_AUTO_RATIO_NUM = 17;
const COMPACTION_SOFT_AUTO_RATIO_DEN = 20;
const COMPACTION_SOFT_AUTO_CAP_TOKENS = 500_000;
export const COMPACTION_FIXED_WIRE_MARGIN = 256;
const COMPACTION_DEFAULT_OUTPUT_TOKENS = 128 * 1024;
const ID_PATTERN = /^[A-Za-z0-9_. -]+$/;
const ENV_PATTERN = /^[A-Za-z_][A-Za-z0-9_]{0,127}$/;
const SKILL_ALIAS_PATTERN = /^[A-Za-z0-9_.-]{1,64}$/;
const SKILL_ID_PATTERN = /^(?:builtin|user|project|extra\.[A-Za-z0-9_.-]{1,64}):[A-Za-z0-9_.-]{1,64}$/;
const SKILLS_MAX_EXTRA = 8;
const SKILLS_MAX_DISABLED = 256;
const SKILLS_MAX_PATH_BYTES = 4096;
const REMINDER_FIELDS = {
  clock_notice_enabled: {id:'settings-clock-notice-enabled', label:'自动时间提醒', toggle:true},
  clock_notice_interval_minutes: {id:'settings-clock-notice-minutes', label:'时间提醒间隔'},
  progress_reminder_enabled: {id:'settings-progress-reminder-enabled', label:'进度看板提醒', toggle:true},
  progress_reminder_rounds: {id:'settings-progress-reminder-rounds', label:'进度提醒轮次阈值'},
  progress_reminder_steps: {id:'settings-progress-reminder-steps', label:'进度提醒步数阈值'},
  progress_reminder_minutes: {id:'settings-progress-reminder-minutes', label:'进度提醒时间阈值'},
};
function clone(value) { return JSON.parse(JSON.stringify(value)); }
function controlText(value) { return /[\u0000-\u001f\u007f]/.test(value); }
function skillDisabledLines(value) {
  return String(value ?? '').split(/\r?\n/).map(line => line.trim()).filter(Boolean);
}
function skillExtraRows(skills) {
  if (!plain(skills?.extra_dirs)) return [];
  return Object.entries(skills.extra_dirs).map(([alias, path]) => ({
    key: nextKey(), alias, path: textOf(path),
  }));
}

function plain(value) { return !!value && typeof value === 'object' && !Array.isArray(value); }
function textOf(value, fallback = '') { return typeof value === 'string' ? value : value === undefined || value === null ? fallback : String(value); }
function intText(value, fallback) {
  return Number.isSafeInteger(value) ? String(value) : String(fallback);
}
function nullableIntText(value, fallback) {
  const selected = value === undefined ? fallback : value;
  return selected === null || selected === undefined ? '' : intText(selected, '');
}
function boolOf(value, fallback) { return typeof value === 'boolean' ? value : fallback; }
function bytes(value) {
  if (typeof TextEncoder === 'function') return new TextEncoder().encode(value).length;
  return value.length;
}
function absolutePath(value) {
  return value.startsWith('/') || /^[A-Za-z]:[\\/]/.test(value) || value.startsWith('\\\\');
}
function promptDraft(value) {
  if (value === null || value === undefined) return {mode: 'inherit', text: ''};
  if (value === '') return {mode: 'empty', text: ''};
  return {mode: 'custom', text: String(value)};
}
function envText(list) {
  return Array.isArray(list) ? list.filter(item => typeof item === 'string').join(', ') : '';
}
function envList(text) {
  if (typeof text !== 'string' || !text.trim()) return [];
  return text.split(/[,\s]+/).map(item => item.trim()).filter(Boolean);
}
let generatedKey = 0;
function nextKey() { generatedKey += 1; return 'e' + generatedKey; }
function positiveInt(value) { return Number.isSafeInteger(value) && value > 0 ? value : null; }
function parseBudgetInput(raw) {
  if (raw === '' || raw === null || raw === undefined) return null;
  if (typeof raw === 'number') return positiveInt(raw);
  const text = String(raw).trim();
  if (!/^[1-9][0-9]*$/.test(text)) return null;
  return positiveInt(Number(text));
}
function lookupCatalogModel(catalog, selection) {
  if (!plain(catalog?.providers) || !plain(selection)) return null;
  const provider = catalog.providers[selection.provider_id];
  const model = plain(provider?.models) ? provider.models[selection.model_id] : null;
  return plain(model) ? model : null;
}
function modelCapabilities(model) {
  if (!plain(model)) return null;
  return plain(model.capabilities) ? model.capabilities : model;
}
function effectiveOutputReserve(modelWindow, caps, explicitOutputTokens) {
  if (positiveInt(explicitOutputTokens)) return explicitOutputTokens;
  const maxOut = positiveInt(caps?.max_output_tokens);
  if (!maxOut) return 0;
  const fallback = Math.min(maxOut, COMPACTION_DEFAULT_OUTPUT_TOKENS);
  if (caps?.max_output_source === 'default_fallback') {
    return Math.min(fallback, Math.max(1, Math.floor(modelWindow / 4)));
  }
  return fallback;
}
function resolveCompactionModel(state) {
  const activeModel = lookupCatalogModel(state?.catalog, currentModelSelection(state));
  const activeCaps = modelCapabilities(activeModel);
  if (positiveInt(activeCaps?.context_window)) {
    return {
      source: 'session',
      modelWindow: activeCaps.context_window,
      maxOutputTokens: effectiveOutputReserve(activeCaps.context_window, activeCaps, activeModel.output_tokens),
    };
  }
  const sessionCaps = state?.data?.configuration?.capabilities;
  if (positiveInt(sessionCaps?.context_window)) {
    return {
      source: 'session',
      modelWindow: sessionCaps.context_window,
      maxOutputTokens: effectiveOutputReserve(sessionCaps.context_window, sessionCaps, activeModel?.output_tokens),
    };
  }
  const defaultModel = lookupCatalogModel(state?.catalog, state?.catalog?.default);
  const defaultCaps = modelCapabilities(defaultModel);
  if (positiveInt(defaultCaps?.context_window)) {
    return {
      source: 'default',
      modelWindow: defaultCaps.context_window,
      maxOutputTokens: effectiveOutputReserve(defaultCaps.context_window, defaultCaps, defaultModel.output_tokens),
    };
  }
  const runtimeCaps = state?.info?.model_runtime?.capabilities;
  if (positiveInt(runtimeCaps?.context_window)) {
    return {
      source: 'default',
      modelWindow: runtimeCaps.context_window,
      maxOutputTokens: effectiveOutputReserve(runtimeCaps.context_window, runtimeCaps, null),
    };
  }
  return {source: null, modelWindow: null, maxOutputTokens: 0};
}

export function compactionThresholdPreview({
  softPct = null,
  contextBudget = null,
  modelWindow = null,
  maxOutputTokens = 0,
  enabled = true,
  source = null,
} = {}) {
  const pct = softPct === '' || softPct === null ? null : Number(softPct);
  const isAuto = !Number.isSafeInteger(pct);
  const model = positiveInt(modelWindow);
  const cap = parseBudgetInput(contextBudget);
  const outputReserve = positiveInt(maxOutputTokens) ?? 0;
  const effectiveWindow = model === null ? null : Math.min(model, cap ?? model);
  const sendLimit = model === null ? null : Math.max(0, effectiveWindow - outputReserve - COMPACTION_FIXED_WIRE_MARGIN);
  const hardLimitTokens = model === null ? null : Math.min(sendLimit,
    Math.floor(model * COMPACTION_HARD_RATIO_NUM / COMPACTION_HARD_RATIO_DEN));
  const clampPct = value => Math.min(SOFT_TRIGGER_PCT_MAX, Math.max(SOFT_TRIGGER_PCT_MIN, value));
  let softTokens = hardLimitTokens;
  let clampedByOutput = false;
  if (hardLimitTokens > 0) {
    if (isAuto) {
      softTokens = Math.floor(hardLimitTokens * COMPACTION_SOFT_AUTO_RATIO_NUM / COMPACTION_SOFT_AUTO_RATIO_DEN);
      if (cap === null) softTokens = Math.min(softTokens, COMPACTION_SOFT_AUTO_CAP_TOKENS);
    } else {
      const target = Math.floor(effectiveWindow * clampPct(pct) / 100);
      softTokens = Math.max(1, Math.min(target, Math.floor(hardLimitTokens * 19 / 20)));
      clampedByOutput = target > softTokens;
    }
  }

  // The slider sets a preference. Only the chart represents the effective limits.
  const effectivePct = model === null ? null : softTokens * 100 / effectiveWindow;
  const sliderValue = clampPct(isAuto ? Math.round(effectivePct ?? 50) : pct);
  const scope = source === 'session' ? '当前模型' : '默认模型';
  const windowLabel = model === null ? '上下文预算'
    : `${scope} · 有效窗口 ${compactTokens(effectiveWindow)} tok${effectiveWindow < model ? '（预算限制）' : ''}`;
  let summary = '';
  if (!enabled) summary = '上下文压缩已关闭。';
  else if (model === null) summary = '配置模型后显示预算图。';
  else if (!sendLimit) summary = '没有可用的输入空间，请提高上下文预算或调低输出预留。';
  else if (clampedByOutput) summary = '实际软阈值已限制在强制压缩阈值的 95%。';

  return {isAuto, sliderValue, effectivePct, windowLabel, summary, effectiveWindow,
    softTokens, hardLimitTokens, sendLimit, outputReserve, clampedByOutput};
}

export function fromHarnessResponse(response) {
  const effective = plain(response?.effective) ? response.effective : {};
  const defaults = plain(response?.defaults) ? response.defaults : {};
  const runtime = plain(effective.runtime) ? effective.runtime : {};
  const runtimeDefaults = plain(defaults.runtime) ? defaults.runtime : {};
  const compaction = plain(runtime.compaction) ? runtime.compaction : {};
  const compactionDefaults = plain(runtimeDefaults.compaction) ? runtimeDefaults.compaction : {};
  const schemaFields = plain(response?.schema?.fields) ? response.schema.fields : {};
  const rawSkills = plain(runtime.skills) ? runtime.skills : null;
  const skillsSchema = plain(schemaFields['runtime.skills.extra_dirs'])
    && plain(schemaFields['runtime.skills.disabled']);
  const skillsShape = !!rawSkills && plain(rawSkills.extra_dirs) && Array.isArray(rawSkills.disabled)
    && Object.values(rawSkills.extra_dirs).every(value => typeof value === 'string')
    && rawSkills.disabled.every(value => typeof value === 'string');
  const skillsSupported = !!skillsSchema && skillsShape;
  const l2Supported = Object.hasOwn(compaction, 'l2_enabled')
    || Object.hasOwn(schemaFields, 'runtime.compaction.l2_enabled');
  const softTriggerSupported = plain(schemaFields['runtime.compaction.soft_trigger_pct']);
  const prompts = plain(effective.prompts) ? effective.prompts : {};
  const promptDefaults = plain(defaults.prompts) ? defaults.prompts : {};
  const tools = plain(effective.tools) ? effective.tools : {};
  const toolDefaults = plain(defaults.tools) ? defaults.tools : {};
  const executors = plain(tools.executors) ? tools.executors : {};
  const num = (value, fallback) => intText(value, Number.isSafeInteger(fallback) ? fallback : '');
  return {
    runtime: {
      reminders: Object.fromEntries(Object.entries(REMINDER_FIELDS)
        .filter(([field, {toggle}]) => plain(schemaFields['runtime.' + field])
          && (!toggle || (schemaFields['runtime.' + field].type === 'boolean' && typeof runtime[field] === 'boolean')))
        .map(([field, {toggle}]) => [field, toggle ? runtime[field] : num(runtime[field], runtimeDefaults[field])])),
      context_budget_tokens: nullableIntText(runtime.context_budget_tokens, runtimeDefaults.context_budget_tokens),
      cumulative: {
        supported: plain(runtime.cumulative) && plain(schemaFields['runtime.cumulative.max_requests']) && plain(schemaFields['runtime.cumulative.max_tokens']),
        max_requests: runtime.cumulative?.max_requests == null ? '' : textOf(runtime.cumulative.max_requests),
        max_tokens: runtime.cumulative?.max_tokens == null ? '' : textOf(runtime.cumulative.max_tokens),
        pricesText: JSON.stringify(runtime.cumulative?.prices ?? [], null, 2),
      },
      empty_reply_limit: num(runtime.empty_reply_limit, runtimeDefaults.empty_reply_limit),
      model_retry_limit: num(runtime.model_retry_limit, runtimeDefaults.model_retry_limit),
      tool_failure_help_threshold: num(runtime.tool_failure_help_threshold, runtimeDefaults.tool_failure_help_threshold ?? 5),
      tool_failure_help_threshold_supported: Object.hasOwn(runtime, 'tool_failure_help_threshold') && plain(schemaFields['runtime.tool_failure_help_threshold']),
      max_team_members: num(runtime.max_team_members, runtimeDefaults.max_team_members ?? 8),
      max_team_members_supported: Object.hasOwn(runtime, 'max_team_members') && plain(schemaFields['runtime.max_team_members']),
      approval_timeout_seconds: num(runtime.approval_timeout_seconds, runtimeDefaults.approval_timeout_seconds),
      context_policy: {
        supported: plain(runtime.context_policy) && ['scenario', 'explain_read_scope', 'inspection_reasoning_bytes'].every(key => plain(schemaFields['runtime.context_policy.' + key])),
        scenario: textOf(runtime.context_policy?.scenario) || 'off',
        explain_read_scope: boolOf(runtime.context_policy?.explain_read_scope, true),
        inspection_reasoning_bytes: runtime.context_policy?.inspection_reasoning_bytes == null ? '' : textOf(runtime.context_policy.inspection_reasoning_bytes),
      },
      compaction: {
        enabled: boolOf(compaction.enabled, boolOf(compactionDefaults.enabled, false)),
        l1_enabled: boolOf(compaction.l1_enabled, boolOf(compactionDefaults.l1_enabled, false)),
        l2_enabled: boolOf(compaction.l2_enabled, boolOf(compactionDefaults.l2_enabled, false)),
        l2_enabled_supported: l2Supported,
        soft_trigger_pct: nullableIntText(compaction.soft_trigger_pct, compactionDefaults.soft_trigger_pct),
        soft_trigger_pct_supported: softTriggerSupported,
        l1_keep_recent_messages: num(compaction.l1_keep_recent_messages, compactionDefaults.l1_keep_recent_messages),
        l1_min_result_bytes: num(compaction.l1_min_result_bytes, compactionDefaults.l1_min_result_bytes),
        l1_preview_bytes: num(compaction.l1_preview_bytes, compactionDefaults.l1_preview_bytes),
        l1_head_ratio_pct: num(compaction.l1_head_ratio_pct, compactionDefaults.l1_head_ratio_pct),
        l1_max_transforms: num(compaction.l1_max_transforms, compactionDefaults.l1_max_transforms),
        l1_min_savings_bytes: num(compaction.l1_min_savings_bytes, compactionDefaults.l1_min_savings_bytes),
      },
      skills: {
        supported: skillsSupported,
        schema: skillsSchema,
        extra: skillsShape ? skillExtraRows(rawSkills) : [],
        disabledText: skillsShape ? rawSkills.disabled.join('\n') : '',
        preserved: rawSkills ? clone(rawSkills) : null,
      },
    },
    prompts: {
      global: promptDraft(prompts.global ?? promptDefaults.global),
      workspace: promptDraft(prompts.workspace ?? promptDefaults.workspace),
    },
    original: {
      runtime: clone(runtime),
      prompts: clone(prompts),
      tools: clone(tools),
    },
    tools: {
      executors: Object.entries(executors).map(([name, executor]) => ({
        key: nextKey(), name, program: textOf(executor?.program),
        envText: envText(executor?.env_allowlist),
      })),
      timeout_ms: num(tools.timeout_ms, toolDefaults.timeout_ms),
      preview_bytes: num(tools.preview_bytes, toolDefaults.preview_bytes),
      max_output_bytes: num(tools.max_output_bytes, toolDefaults.max_output_bytes),
      max_file_bytes: num(tools.max_file_bytes, toolDefaults.max_file_bytes),
    },
  };
}

function promptValue(item) {
  if (!item || item.mode === 'inherit') return null;
  if (item.mode === 'empty') return '';
  return textOf(item.text);
}

export function toHarnessSettings(draft) {
  const original = plain(draft.original) ? draft.original : {};
  const originalRuntime = plain(original.runtime) ? original.runtime : {};
  const originalCompaction = plain(originalRuntime.compaction) ? originalRuntime.compaction : {};
  const originalExecutors = plain(original.tools?.executors) ? original.tools.executors : {};
  const executors = {};
  for (const executor of draft.tools?.executors ?? []) {
    const name = textOf(executor.name).trim();
    executors[name] = {
      ...(plain(originalExecutors[name]) ? clone(originalExecutors[name]) : {}),
      program: textOf(executor.program).trim(),
      env_allowlist: envList(executor.envText),
    };
  }
  const runtime = draft.runtime ?? {};
  const compaction = runtime.compaction ?? {};
  const compactionPayload = {
    ...clone(originalCompaction),
    enabled: !!compaction.enabled, l1_enabled: !!compaction.l1_enabled,
    l1_keep_recent_messages: Number(compaction.l1_keep_recent_messages),
    l1_min_result_bytes: Number(compaction.l1_min_result_bytes),
    l1_preview_bytes: Number(compaction.l1_preview_bytes),
    l1_head_ratio_pct: Number(compaction.l1_head_ratio_pct),
    l1_max_transforms: Number(compaction.l1_max_transforms),
    l1_min_savings_bytes: Number(compaction.l1_min_savings_bytes),
  };
  // The field is omitted for an older Core that does not advertise it; the
  // local default remains true for rendering. A Core with the field gets it.
  if (compaction.l2_enabled_supported !== false) compactionPayload.l2_enabled = !!compaction.l2_enabled;
  else delete compactionPayload.l2_enabled;
  if (compaction.soft_trigger_pct_supported) {
    compactionPayload.soft_trigger_pct = compaction.soft_trigger_pct === '' || compaction.soft_trigger_pct == null
      ? null : Number(compaction.soft_trigger_pct);
  }
  const runtimePayload = {
    context_budget_tokens: runtime.context_budget_tokens === '' || runtime.context_budget_tokens == null
      ? null : Number(runtime.context_budget_tokens),
    empty_reply_limit: Number(runtime.empty_reply_limit),
    model_retry_limit: Number(runtime.model_retry_limit),
    approval_timeout_seconds: Number(runtime.approval_timeout_seconds),
    compaction: compactionPayload,
  };
  for (const [field, {toggle}] of Object.entries(REMINDER_FIELDS)) {
    if (Object.hasOwn(runtime.reminders ?? {}, field)) runtimePayload[field] = toggle ? runtime.reminders[field] : Number(runtime.reminders[field]);
  }
  // Preserve supported settings without round-tripping unrelated host fields.
  for (const field of ['tool_failure_help_threshold', 'max_team_members', 'context_policy', 'cumulative']) {
    if (Object.hasOwn(originalRuntime, field)) runtimePayload[field] = clone(originalRuntime[field]);
  }
  delete runtimePayload.compaction.l2_enabled_supported;
  delete runtimePayload.compaction.soft_trigger_pct_supported;
  if (runtime.tool_failure_help_threshold_supported) runtimePayload.tool_failure_help_threshold = Number(runtime.tool_failure_help_threshold);
  if (runtime.max_team_members_supported) runtimePayload.max_team_members = Number(runtime.max_team_members);
  if (runtime.context_policy?.supported) {
    runtimePayload.context_policy = {
      ...(plain(originalRuntime.context_policy) ? clone(originalRuntime.context_policy) : {}),
      scenario: runtime.context_policy.scenario,
      explain_read_scope: !!runtime.context_policy.explain_read_scope,
      inspection_reasoning_bytes: runtime.context_policy.inspection_reasoning_bytes === '' ? null : Number(runtime.context_policy.inspection_reasoning_bytes),
    };
  }
  if (runtime.cumulative?.supported) {
    runtimePayload.cumulative = {
      ...(plain(originalRuntime.cumulative) ? clone(originalRuntime.cumulative) : {}),
      max_requests: runtime.cumulative.max_requests === '' ? null : Number(runtime.cumulative.max_requests),
      max_tokens: runtime.cumulative.max_tokens === '' ? null : Number(runtime.cumulative.max_tokens),
      prices: JSON.parse(runtime.cumulative.pricesText),
    };
  }
  // Edit skills only when both the effective field and its schema are present.
  const skills = runtime.skills;
  if (skills?.supported === true) {
    const preserved = plain(originalRuntime.skills) ? clone(originalRuntime.skills) : {};
    const extra_dirs = {};
    for (const row of skills.extra ?? []) {
      const alias = textOf(row.alias);
      const path = textOf(row.path);
      if (alias || path) Object.defineProperty(extra_dirs, alias,
        {value:path, enumerable:true, configurable:true, writable:true});
    }
    runtimePayload.skills = {...preserved, extra_dirs, disabled:skillDisabledLines(skills.disabledText)};
  } else if (Object.hasOwn(originalRuntime, 'skills')) {
    runtimePayload.skills = clone(originalRuntime.skills);
  } else if (plain(skills?.preserved)) {
    runtimePayload.skills = clone(skills.preserved);
  }
  const prompts = {
    ...(plain(original.prompts) ? clone(original.prompts) : {}),
    global: promptValue(draft.prompts?.global), workspace: promptValue(draft.prompts?.workspace),
  };
  const tools = {
    ...(plain(original.tools) ? clone(original.tools) : {}),
    executors,
    timeout_ms: Number(draft.tools?.timeout_ms),
    preview_bytes: Number(draft.tools?.preview_bytes),
    max_output_bytes: Number(draft.tools?.max_output_bytes),
    max_file_bytes: Number(draft.tools?.max_file_bytes),
  };
  return {runtime:runtimePayload, prompts, tools};
}

const FIELD_LABELS = {
  ...Object.fromEntries(Object.entries(REMINDER_FIELDS).map(([field, {label}]) => ['runtime.' + field, label])),
  'runtime.context_budget_tokens': '上下文词元预算',
  'runtime.empty_reply_limit': '空回复上限（含首次）',
  'runtime.model_retry_limit': '模型重试上限（不含首次）',
  'runtime.approval_timeout_seconds': '审批时限',
  'runtime.tool_failure_help_threshold': '连续失败提醒阈值',
  'runtime.max_team_members': '团队子智能体上限',
  'runtime.context_policy.inspection_reasoning_bytes': '推理检查阈值',
  'runtime.cumulative.max_requests': '会话累计请求上限',
  'runtime.cumulative.max_tokens': '会话累计词元上限',
  'runtime.compaction.soft_trigger_pct': '软压缩触发阈值',
  'runtime.compaction.l1_keep_recent_messages': '保留最近消息数',
  'runtime.compaction.l1_min_result_bytes': '工具结果压缩门槛',
  'runtime.compaction.l1_preview_bytes': '压缩预览大小',
  'runtime.compaction.l1_head_ratio_pct': '预览头部占比',
  'runtime.compaction.l1_max_transforms': '单次最大压缩项数',
  'runtime.compaction.l1_min_savings_bytes': '压缩最少节省字节数',
  'tools.timeout_ms': '工具执行超时',
  'tools.preview_bytes': '工具结果预览大小',
  'tools.max_output_bytes': '工具输出大小上限',
  'tools.max_file_bytes': '工具读取文件大小上限',
};
const UNITS = {steps:'步', calls:'次', requests:'次', seconds:'秒', tokens:'词元', replies:'次',
  retries:'次', rounds:'轮', minutes:'分钟', messages:'条', bytes:'字节', percent:'%', items:'项', milliseconds:'毫秒', 'UTF-8 bytes':'UTF-8 字节'};
const SECTION_LABELS = {runtime:'运行参数', prompts:'系统提示', tools:'工具'};
function sectionLabel(key) { return Object.hasOwn(SECTION_LABELS, key) ? SECTION_LABELS[key] : '未知设置项'; }

function checkInt(value, range, label, errors) {
  const number = typeof value === 'string' && /^(0|[1-9][0-9]*)$/.test(value) ? Number(value) : value;
  if (!Number.isSafeInteger(number) || number < range[0] || number > range[1]) {
    errors.push(label + ' 必须是 ' + range[0] + '–' + range[1] + ' 之间的整数');
  }
}
function promptError(item, label, errors, maximum = PROMPT_MAX_BYTES) {
  if (!item || !['inherit', 'empty', 'custom'].includes(item.mode)) errors.push(label + ' 的模式不合法');
  if (!item || typeof item.text !== 'string') errors.push(label + ' 的文本必须是字符串');
  else if (bytes(item.text) > maximum) errors.push(label + ' 超过 Core 上限');
}
function schemaInteger(value, path, fields, errors) {
  const label = FIELD_LABELS[path];
  const spec = fields[path];
  if (!plain(spec) || !Number.isSafeInteger(spec.min) || !Number.isSafeInteger(spec.max)) {
    errors.push('Core 未提供「' + label + '」的取值范围，无法保存');
    return;
  }
  if (value === '' && spec.nullable === true) return;
  checkInt(value, [spec.min, spec.max], label, errors);
}
function validateSkillSettings(skills, fields, errors) {
  if (!skills || skills.supported !== true) return;
  const schemaMax = Number.isSafeInteger(fields['runtime.skills.extra_dirs']?.max_items)
    ? fields['runtime.skills.extra_dirs'].max_items : SKILLS_MAX_EXTRA;
  const maximum = Math.min(SKILLS_MAX_EXTRA, schemaMax > 0 ? schemaMax : SKILLS_MAX_EXTRA);
  const rows = Array.isArray(skills.extra) ? skills.extra : [];
  if (rows.length > maximum) errors.push('附加技能目录不能超过 ' + maximum + ' 项');
  const aliases = new Set();
  for (const row of rows) {
    const alias = textOf(row.alias);
    const path = textOf(row.path);
    const label = '附加技能目录「' + (alias || '未命名') + '」';
    if (!alias) errors.push('附加技能目录的别名 不能为空');
    else if (!SKILL_ALIAS_PATTERN.test(alias)) errors.push(label + '的别名只能包含字母、数字、点、下划线或连字符，且不超过 64 字节');
    else if (aliases.has(alias)) errors.push(label + '的别名重复');
    else aliases.add(alias);
    if (!path) errors.push(label + ' 的目录不能为空');
    else if (controlText(path) || path.includes('\0')) errors.push(label + ' 的目录不能包含控制字符');
    else if (bytes(path) > SKILLS_MAX_PATH_BYTES) errors.push(label + ' 的目录超过 Core 路径上限');
    else if (!absolutePath(path)) errors.push(label + ' 的目录必须是绝对路径');
  }
  const disabled = skillDisabledLines(skills.disabledText);
  if (disabled.length > SKILLS_MAX_DISABLED) errors.push('停用技能不能超过 ' + SKILLS_MAX_DISABLED + ' 项');
  for (const id of disabled) {
    if (!SKILL_ID_PATTERN.test(id)) errors.push('停用技能须使用带来源的标识（builtin:name/user:name/project:name/extra.<alias>:name）');
  }
}

export function validateHarness(draft, {schema = null} = {}) {
  const errors = [];
  if (!plain(draft) || !plain(draft.runtime) || !plain(draft.prompts) || !plain(draft.tools)) {
    return ['Harness 设置尚未加载'];
  }
  const fields = plain(schema?.fields) ? schema.fields : null;
  if (!fields) return ['Core 未提供设置校验规则，无法保存；请升级 Core 或重新读取。'];
  const runtime = draft.runtime;
  for (const [field, value] of Object.entries(runtime.reminders ?? {})) {
    if (REMINDER_FIELDS[field]?.toggle) {
      if (fields['runtime.' + field]?.type !== 'boolean' || typeof value !== 'boolean') errors.push(REMINDER_FIELDS[field].label + '开关不合法');
    } else schemaInteger(value, 'runtime.' + field, fields, errors);
  }
  if (runtime.cumulative?.supported) {
    for (const field of ['max_requests', 'max_tokens']) {
      if (runtime.cumulative[field] !== '') schemaInteger(runtime.cumulative[field], 'runtime.cumulative.' + field, fields, errors);
    }
    try {
      const prices = JSON.parse(runtime.cumulative.pricesText);
      if (!Array.isArray(prices)) errors.push('模型价格必须是 JSON 数组');
      else if (!Number.isSafeInteger(fields['runtime.cumulative.prices']?.max_items)
        || prices.length > fields['runtime.cumulative.prices'].max_items) errors.push('模型价格条目数超过 Core 上限，或 Core 未提供上限');
    } catch { errors.push('模型价格 JSON 格式不合法'); }
  }
  for (const field of ['context_budget_tokens', 'empty_reply_limit', 'model_retry_limit', 'approval_timeout_seconds']) {
    schemaInteger(runtime[field], 'runtime.' + field, fields, errors);
  }
  if (runtime.context_policy?.supported) {
    const policy = runtime.context_policy;
    if (!fields['runtime.context_policy.scenario']?.enum?.includes(policy.scenario)) errors.push('请选择 Core 支持的上下文场景');
    if (typeof policy.explain_read_scope !== 'boolean') errors.push('读取理由开关必须为布尔值');
    if (policy.inspection_reasoning_bytes !== '') schemaInteger(policy.inspection_reasoning_bytes, 'runtime.context_policy.inspection_reasoning_bytes', fields, errors);
  }
  if (runtime.tool_failure_help_threshold_supported) schemaInteger(runtime.tool_failure_help_threshold, 'runtime.tool_failure_help_threshold', fields, errors);
  if (runtime.max_team_members_supported) schemaInteger(runtime.max_team_members, 'runtime.max_team_members', fields, errors);
  const compaction = plain(runtime.compaction) ? runtime.compaction : null;
  if (!compaction) errors.push('缺少上下文压缩设置');
  else {
    if (compaction.soft_trigger_pct_supported) {
      schemaInteger(compaction.soft_trigger_pct, 'runtime.compaction.soft_trigger_pct', fields, errors);
    }
    for (const field of ['l1_keep_recent_messages', 'l1_min_result_bytes', 'l1_preview_bytes',
      'l1_head_ratio_pct', 'l1_max_transforms', 'l1_min_savings_bytes']) {
      schemaInteger(compaction[field], 'runtime.compaction.' + field, fields, errors);
    }
    const preview = Number(compaction.l1_preview_bytes);
    const minimum = Number(compaction.l1_min_result_bytes);
    if (Number.isSafeInteger(preview) && Number.isSafeInteger(minimum) && preview > minimum) {
      errors.push('压缩预览大小不能大于工具结果压缩门槛');
    }
  }
  for (const level of ['global', 'workspace']) {
    const spec = fields['prompts.' + level];
    if (!plain(spec) || !Number.isSafeInteger(spec.max_bytes)) {
      errors.push('Core schema 缺少 prompts.' + level + '.max_bytes，禁止保存');
    } else {
      promptError(draft.prompts[level], level === 'global' ? '全局提示' : '工作区提示', errors, spec.max_bytes);
    }
  }
  validateSkillSettings(runtime.skills, fields, errors);
  const tools = draft.tools;
  for (const field of ['timeout_ms', 'preview_bytes', 'max_output_bytes', 'max_file_bytes']) {
    schemaInteger(tools[field], 'tools.' + field, fields, errors);
  }
  const preview = Number(tools.preview_bytes);
  const output = Number(tools.max_output_bytes);
  if (Number.isSafeInteger(preview) && Number.isSafeInteger(output) && preview > output) {
    errors.push('工具结果预览大小不能大于工具输出大小上限');
  }
  const executors = Array.isArray(tools.executors) ? tools.executors : null;
  const maxExecutors = Number.isSafeInteger(fields['tools.executors']?.max_entries) ? fields['tools.executors'].max_entries : null;
  if (!executors) errors.push('执行器必须是列表');
  else {
    if (maxExecutors !== null && executors.length > maxExecutors) errors.push('执行器不能超过 Core 上限 ' + maxExecutors + ' 项');
    const names = new Set();
    for (const executor of executors) {
      const name = textOf(executor.name).trim();
      const label = '工具 executor「' + (name || '未命名') + '」';
      if (!name) errors.push('工具 executor 名称不能为空');
      else if (!ID_PATTERN.test(name)) errors.push(label + ' 名称只能包含字母、数字、空格、点、下划线或连字符');
      else if (names.has(name)) errors.push(label + ' 名称重复');
      else names.add(name);
      const program = textOf(executor.program).trim();
      if (!program) errors.push(label + ' 的 program 不能为空');
      else if (program.includes('\u0000')) errors.push(label + ' 的 program 不能包含 NUL');
      else if (!absolutePath(program)) errors.push(label + ' 的 program 必须是绝对路径');
      const variables = envList(executor.envText);
      const maxEnv = Number.isSafeInteger(fields['tools.executors.*.env_allowlist']?.max_items)
        ? fields['tools.executors.*.env_allowlist'].max_items : null;
      if (maxEnv !== null && variables.length > maxEnv) errors.push(label + ' 的 env_allowlist 不能超过 Core 上限 ' + maxEnv + ' 项');
      for (const variable of variables) {
        if (!ENV_PATTERN.test(variable)) errors.push(label + ' 的 env_allowlist 包含不合法的环境变量名');
      }
    }
  }
  return errors;
}
function canonicalTools(tools) {
  const source = plain(tools?.executors) ? tools.executors : {};
  const executors = Object.keys(source).sort().map(name => ({
    name,
    program: textOf(source[name]?.program),
    env_allowlist: Array.isArray(source[name]?.env_allowlist) ? [...source[name].env_allowlist].sort() : [],
  }));
  return JSON.stringify({executors, timeout_ms: Number(tools?.timeout_ms),
    preview_bytes: Number(tools?.preview_bytes), max_output_bytes: Number(tools?.max_output_bytes),
    max_file_bytes: Number(tools?.max_file_bytes), document_python: textOf(tools?.document_python)});
}
export function toolsChanged(draft, response) {
  if (!plain(draft) || !plain(response?.effective)) return false;
  return canonicalTools(toHarnessSettings(draft).tools) !== canonicalTools(response.effective.tools);
}
function fallbackOnError(error, target) {
  status(target, String(error?.message ?? error).slice(0, 700) + '；没有自动重试。', 'is-error');
}
function sourceLabel(source) {
  if (source === 'settings') return '本地设置文件';
  if (source === 'config') return '服务端启动配置';
  return '不可得';
}
function applyText(value) {
  if (value === 'next_step') return '下一步生效';
  if (value === 'restart_required') return '重启后生效';
  return '不可得';
}
function ingressText(readOnly) {
  const ingress = readOnly?.ingress;
  if (typeof ingress === 'string' && ingress) return ingress;
  if (plain(ingress) && typeof ingress.name === 'string' && ingress.name) return ingress.name;
  return '不可得';
}

export function createHarnessView(state, {rpc, onError = fallbackOnError, onStatus = (text, kind, opts) => status('settings-status', text, kind, opts),
  onDirty = () => {}, onBusyChange = () => {}, onRender = () => {}} = {}) {
  let response = null, draft = null, loaded = false, busy = null, requestSequence = 0, revision = null;
  let runtimeUnlocked = false, runtimeDirty = false, promptsDirty = false, toolsDirty = false;
  let runtimeBaseline = null, promptBaseline = null, toolsBaseline = null;
  const promptSignature = draft => JSON.stringify([promptValue(draft.prompts.global), promptValue(draft.prompts.workspace)]);
  function dirtyTabs({saving = false} = {}) {
    if (!draft || !loaded) return [];
    const tabs = [];
    if (runtimeDirty && (!saving || runtimeUnlocked)) tabs.push('runtime');
    if (promptsDirty) tabs.push('prompts');
    if (toolsDirty) tabs.push('tools');
    return tabs;
  }
  const isDirty = () => runtimeDirty || promptsDirty || toolsDirty;
  const runtimeFields = [], skillExtraControls = [];
  const runtimeToggle = $('settings-runtime-edit-toggle');
  const expandedExecutors = new Set();
  let detectSequence = 0, detectBusy = false, detectedExecutors = [], detectedLoaded = false;
  const doc = globalThis.document;
  const callGlobalOrScoped = (method, params, timeout) => callGlobalOrScopedRpc(state, rpc, method, params, timeout, HARNESS_CAPABILITIES);
  const setStatus = (text, kind, opts) => onStatus(text, kind, opts);
  function notify() { renderRuntimeEditing(); onBusyChange(); onDirty(isDirty()); }
  const SCHEMA_FIELD_IDS = {
    ...Object.fromEntries(Object.entries(REMINDER_FIELDS).map(([field, {id}]) => ['runtime.' + field, id])),
    'runtime.cumulative.max_requests': 'settings-cumulative-requests',
    'runtime.cumulative.max_tokens': 'settings-cumulative-tokens',
    'runtime.context_budget_tokens': 'settings-runtime-context-budget',
    'runtime.empty_reply_limit': 'settings-runtime-empty-reply-limit',
    'runtime.model_retry_limit': 'settings-runtime-model-retry-limit',
    'runtime.approval_timeout_seconds': 'settings-runtime-approval-timeout',
    'runtime.tool_failure_help_threshold': 'settings-failure-help-threshold',
    'runtime.max_team_members': 'settings-runtime-max-team-members',
    'runtime.context_policy.inspection_reasoning_bytes': 'settings-policy-threshold',
    'runtime.compaction.l2_enabled': 'settings-compaction-l2-enabled',
    'runtime.compaction.l1_keep_recent_messages': 'settings-compaction-keep-recent',
    'runtime.compaction.l1_min_result_bytes': 'settings-compaction-min-result-bytes',
    'runtime.compaction.l1_preview_bytes': 'settings-compaction-preview-bytes',
    'runtime.compaction.l1_head_ratio_pct': 'settings-compaction-head-ratio',
    'runtime.compaction.l1_max_transforms': 'settings-compaction-max-transforms',
    'runtime.compaction.l1_min_savings_bytes': 'settings-compaction-min-savings-bytes',
    'tools.timeout_ms': 'settings-tools-timeout-ms',
    'tools.preview_bytes': 'settings-tools-preview-bytes',
    'tools.max_output_bytes': 'settings-tools-max-output-bytes',
    'tools.max_file_bytes': 'settings-tools-max-file-bytes',
  };
  function applySchema(schema) {
    const fields = plain(schema?.fields) ? schema.fields : {};
    for (const [field, id] of Object.entries(SCHEMA_FIELD_IDS)) {
      const spec = fields[field], node = $(id);
      if (!node) continue;
      if (!plain(spec)) { node.removeAttribute?.('min'); node.removeAttribute?.('max'); node.title = 'Core 未声明该设置项'; continue; }
      if (Number.isSafeInteger(spec.min)) node.min = String(spec.min);
      if (Number.isSafeInteger(spec.max)) node.max = String(spec.max);
      const bounds = Number.isSafeInteger(spec.min) && Number.isSafeInteger(spec.max);
      const unit = Object.hasOwn(UNITS, spec.unit) ? UNITS[spec.unit] : '';
      node.title = bounds ? '允许范围：' + spec.min + '–' + spec.max + (unit ? ' ' + unit : '') : '';
      if (bounds && spec.nullable) node.title += '；可留空';
    }
    const softNode = $('settings-compaction-soft-pct');
    if (softNode) {
      softNode.min = String(SOFT_TRIGGER_PCT_MIN);
      softNode.max = String(SOFT_TRIGGER_PCT_MAX);
      softNode.title = plain(fields['runtime.compaction.soft_trigger_pct'])
        ? `可选 ${SOFT_TRIGGER_PCT_MIN}–${SOFT_TRIGGER_PCT_MAX}%，点击「自动」恢复默认策略`
        : 'Core 未声明该设置项';
    }
    for (const level of ['global', 'workspace']) {
      const spec = fields['prompts.' + level], node = $('settings-prompt-' + level);
      if (plain(spec) && node && Number.isSafeInteger(spec.max_bytes)) node.maxLength = spec.max_bytes;
      else if (node) node.removeAttribute?.('maxlength');
    }
  }
  function current(request) { return request === requestSequence && state.authenticated; }
  function markDirty(runtime = false) {
    if (!draft) return;
    if (runtime) runtimeDirty = JSON.stringify(draft.runtime) !== runtimeBaseline;
    else {
      promptsDirty = promptSignature(draft) !== promptBaseline;
      toolsDirty = JSON.stringify(draft.tools) !== toolsBaseline;
    }
    onBusyChange(); onDirty(isDirty());
  }
  function canUnlockRuntime() { return loaded && !busy && harnessSupported(state); }
  function runtimeEditable() { return runtimeUnlocked && canUnlockRuntime(); }
  function renderRuntimeEditing() {
    const editable = runtimeEditable();
    for (const {node, event, supported} of runtimeFields) {
      if (event === 'oninput') {
        node.readOnly = !editable;
        if (supported) node.disabled = !supported();
      } else node.disabled = !editable || supported?.() === false;
    }
    renderSkillEditControls();
    renderCompactionThreshold();
    if (runtimeToggle) {
      runtimeToggle.disabled = !canUnlockRuntime();
      runtimeToggle.textContent = runtimeUnlocked ? '锁定编辑' : '解锁编辑';
    }
    const hint = runtimeUnlocked ? '运行参数已解锁。离开此页后会自动锁定。'
      : runtimeDirty ? '已锁定，含未保存草稿'
      : '已锁定';
    const note = $('settings-runtime-edit-status');
    if (note && note.textContent !== hint) note.textContent = hint;
  }
  function setRuntimeUnlocked(value) {
    if (runtimeUnlocked === value) return;
    runtimeUnlocked = value;
    renderRuntimeEditing(); onBusyChange(); onDirty(isDirty());
  }
  function toggleRuntimeEditing() {
    if (canUnlockRuntime()) setRuntimeUnlocked(!runtimeUnlocked);
  }
  function bindValue(id, setter, {event = 'oninput', checked = false, runtime = false, supported} = {}) {
    const node = $(id); if (!node) return;
    if (runtime) runtimeFields.push({node, event, supported});
    node[event] = () => {
      if (!draft || (runtime && !runtimeEditable()) || supported?.() === false) return;
      setter(checked ? !!node.checked : node.value); markDirty(runtime);
    };
  }
  function bindRuntime(id, setter, options) { bindValue(id, setter, {...options, runtime: true}); }
  function bindRuntimeCheck(id, setter, supported) {
    bindRuntime(id, setter, {event:'onchange', checked:true, supported});
  }
  function setValue(id, value) { const node = $(id); if (node) node.value = value; }
  function setChecked(id, value) { const node = $(id); if (node) node.checked = !!value; }
  function setText(id, value) { const node = $(id); if (node) node.textContent = value; }
  function setSkillStatus(value, kind = '') { if ($('settings-skills-loaded-status')) status('settings-skills-loaded-status', value, kind); }
  function setHidden(id, hidden) { const node = $(id); if (node) node.hidden = !!hidden; }

  function renderCompactionThreshold() {
    const compaction = draft?.runtime.compaction;
    const supported = !!compaction?.soft_trigger_pct_supported;
    const editable = supported && compaction.enabled && runtimeEditable();
    setHidden('settings-compaction-threshold-field', !supported);
    const range = $('settings-compaction-soft-pct');
    const auto = $('settings-compaction-soft-auto'), custom = $('settings-compaction-soft-custom');
    range.disabled = auto.disabled = custom.disabled = !editable;
    if (!supported) return;

    const preview = compactionThresholdPreview({
      ...resolveCompactionModel(state),
      softPct: compaction.soft_trigger_pct,
      contextBudget: draft.runtime.context_budget_tokens,
      enabled: compaction.enabled,
    });
    const {isAuto, sliderValue, effectiveWindow, softTokens, hardLimitTokens, sendLimit, outputReserve} = preview;
    auto.setAttribute('aria-pressed', String(isAuto));
    custom.setAttribute('aria-pressed', String(!isAuto));
    setHidden('settings-compaction-slider', isAuto || !compaction.enabled);
    range.disabled = !editable || isAuto;
    range.value = String(sliderValue);
    range.setAttribute('aria-valuetext', sliderValue + '%');
    setText('settings-compaction-target', sliderValue + '%');
    setText('settings-compaction-window', preview.windowLabel);
    setText('settings-compaction-soft-summary', preview.summary);
    setHidden('settings-compaction-soft-summary', !preview.summary);
    const showBudget = compaction.enabled && sendLimit > 0;
    setHidden('settings-compaction-meter', !showBudget);
    if (!showBudget) return;

    // Use token counts as flex weights. Coincident limits consume no extra width.
    for (const [key, tokens, width] of [
      ['soft', softTokens, softTokens],
      ['hard', hardLimitTokens, hardLimitTokens - softTokens],
      ['send', sendLimit, sendLimit - hardLimitTokens],
      ['output', outputReserve, outputReserve],
    ]) {
      $('settings-compaction-bar-' + key).style.flexGrow = String(width);
      const value = $('settings-compaction-' + key + '-tokens');
      value.textContent = compactTokens(tokens);
      value.title = tokens.toLocaleString('en-US') + ' tok';
      setText('settings-compaction-' + key + '-percent', Number((tokens * 100 / effectiveWindow).toFixed(1)) + '%');
    }
    $('settings-compaction-bar-margin').style.flexGrow = String(COMPACTION_FIXED_WIRE_MARGIN);
  }

  bindRuntime('settings-runtime-context-budget', value => {
    draft.runtime.context_budget_tokens = value;
    renderCompactionThreshold();
  });
  function renderRetryPreview() {
    const note = $('settings-retry-preview');
    if (!note) return;
    const {empty_reply_limit, model_retry_limit} = draft.runtime;
    const attempts = Number(empty_reply_limit), retries = Number(model_retry_limit);
    note.textContent = String(model_retry_limit).trim() && Number.isSafeInteger(attempts) && attempts > 0 && Number.isSafeInteger(retries) && retries >= 0
      ? '连续空回复 · 首次 1 次，最多再试 ' + Math.min(attempts - 1, retries) + ' 次（受模型重试上限约束）' : '';
  }
  for (const [id, field] of [['settings-runtime-empty-reply-limit', 'empty_reply_limit'],
    ['settings-runtime-model-retry-limit', 'model_retry_limit']]) {
    bindRuntime(id, value => { draft.runtime[field] = value; renderRetryPreview(); });
  }
  const remindersManaged = () => state.workbench && response?.reminders_managed === true;
  for (const [field, {id, toggle}] of Object.entries(REMINDER_FIELDS)) {
    const supported = () => !remindersManaged() && Object.hasOwn(draft?.runtime.reminders ?? {}, field);
    const update = value => { draft.runtime.reminders[field] = value; };
    if (toggle) bindRuntimeCheck(id, update, supported);
    else bindRuntime(id, update, {supported});
  }
  bindRuntime('settings-policy-scenario', value => { draft.runtime.context_policy.scenario = value; }, {event:'onchange'});
  bindRuntimeCheck('settings-policy-explain', value => { draft.runtime.context_policy.explain_read_scope = value; });
  bindRuntime('settings-policy-threshold', value => { draft.runtime.context_policy.inspection_reasoning_bytes = value; });
  bindRuntime('settings-failure-help-threshold', value => { draft.runtime.tool_failure_help_threshold = value; });
  bindRuntime('settings-runtime-max-team-members', value => { draft.runtime.max_team_members = value; });
  bindRuntimeCheck('settings-compaction-enabled', value => {
    draft.runtime.compaction.enabled = value;
    renderCompactionThreshold();
  });
  const softRange = $('settings-compaction-soft-pct');
  function setSoftTrigger(value) {
    const compaction = draft?.runtime.compaction;
    if (!runtimeEditable() || !compaction?.soft_trigger_pct_supported || !compaction.enabled
        || compaction.soft_trigger_pct === value) return;
    compaction.soft_trigger_pct = value;
    markDirty(true);
    renderCompactionThreshold();
  }
  softRange.oninput = () => { if (!softRange.disabled) setSoftTrigger(softRange.value); };
  $('settings-compaction-soft-auto').onclick = () => setSoftTrigger('');
  $('settings-compaction-soft-custom').onclick = () => setSoftTrigger(softRange.value);
  bindRuntime('settings-cumulative-requests', value => { draft.runtime.cumulative.max_requests = value; });
  bindRuntime('settings-cumulative-tokens', value => { draft.runtime.cumulative.max_tokens = value; });
  bindRuntime('settings-cumulative-prices', value => { draft.runtime.cumulative.pricesText = value; });
  bindRuntimeCheck('settings-compaction-l1-enabled', value => { draft.runtime.compaction.l1_enabled = value; });
  bindRuntimeCheck('settings-compaction-l2-enabled', value => { draft.runtime.compaction.l2_enabled = value; },
    () => draft?.runtime.compaction.l2_enabled_supported !== false);
  for (const [id, field] of [['settings-compaction-keep-recent', 'l1_keep_recent_messages'],
    ['settings-compaction-min-result-bytes', 'l1_min_result_bytes'],
    ['settings-compaction-preview-bytes', 'l1_preview_bytes'],
    ['settings-compaction-head-ratio', 'l1_head_ratio_pct'],
    ['settings-compaction-max-transforms', 'l1_max_transforms'],
    ['settings-compaction-min-savings-bytes', 'l1_min_savings_bytes']]) {
    bindRuntime(id, value => { draft.runtime.compaction[field] = value; });
  }
  bindRuntime('settings-runtime-approval-timeout', value => { draft.runtime.approval_timeout_seconds = value; });
  $('settings-prompt-global-builtin') && ($('settings-prompt-global-builtin').onclick = () => restoreBuiltin('global'));
  $('settings-prompt-workspace-builtin') && ($('settings-prompt-workspace-builtin').onclick = () => restoreBuiltin('workspace'));
  for (const level of ['global', 'workspace']) {
    bindValue('settings-prompt-' + level + '-mode', value => {
      draft.prompts[level].mode = value;
      renderPrompt(level);
    }, {event:'onchange'});
    bindValue('settings-prompt-' + level, value => {
      draft.prompts[level].text = value;
      updatePromptCount(level);
    });
  }
  for (const [id, field] of [['settings-tools-timeout-ms', 'timeout_ms'],
    ['settings-tools-preview-bytes', 'preview_bytes'], ['settings-tools-max-output-bytes', 'max_output_bytes'],
    ['settings-tools-max-file-bytes', 'max_file_bytes']]) {
    bindValue(id, value => { draft.tools[field] = value; });
  }
  const addExecutor = $('settings-add-executor');
  if (addExecutor) addExecutor.onclick = () => addExecutorRow();
  const addSkillExtraButton = $('settings-add-skill-extra');
  if (addSkillExtraButton) addSkillExtraButton.onclick = () => addSkillExtra();
  bindRuntime('settings-skills-disabled', value => {
    draft.runtime.skills.disabledText = value;
    renderSkillDiagnostics();
  }, {supported: () => draft?.runtime.skills.supported === true});

  function promptCountText(level) {
    const maximum = response?.schema?.fields?.['prompts.' + level]?.max_bytes;
    return bytes(draft?.prompts?.[level]?.text ?? '') + ' / '
      + (Number.isSafeInteger(maximum) ? maximum + ' 字节' : 'Core 未提供上限');
  }
  function updatePromptCount(level) { setText('settings-prompt-' + level + '-count', promptCountText(level)); }
  function renderPrompt(level) {
    if (!draft) return;
    const item = draft.prompts[level];
    setValue('settings-prompt-' + level + '-mode', item.mode);
    const textarea = $('settings-prompt-' + level);
    if (textarea) {
      textarea.value = item.text;
      textarea.disabled = item.mode !== 'custom';
      const editor = textarea.closest?.('.settings-field');
      if (editor) editor.hidden = textarea.disabled;
    }
    updatePromptCount(level);
    for (const buttonId of ['settings-prompt-' + level + '-builtin']) {
      const button = $(buttonId); if (button) button.disabled = !loaded || !!busy;
    }
  }
  function renderBuiltinPrompt() {
    const node = $('settings-builtin-prompt');
    if (node) node.textContent = typeof response?.builtin_prompt === 'string' && response.builtin_prompt
      ? response.builtin_prompt : 'Core 未提供内置系统提示；请重新读取或升级 Core。';
    const caps = $('settings-builtin-prompt-capabilities');
    if (caps) {
      const list = Array.isArray(response?.prompt_capabilities) ? response.prompt_capabilities : [];
      caps.textContent = 'Core 提示能力：' + (list.length ? list.join('、') : '不可得')
        + '。工具定义与当前上下文由 Core 在每次请求中注入；本页不编辑、重建或授权工具。';
    }
  }
  function restoreBuiltin(level) {
    if (!draft || busy) return;
    draft.prompts[level] = {mode: 'inherit', text: ''};
    markDirty(); renderPrompt(level);
    setStatus(!promptsDirty ? '' : level === 'global'
      ? '已选择全局使用内置提示；点击“保存更改”后生效。'
      : '已选择工作区跟随全局提示；点击“保存更改”后生效。');
  }
  function executorField(parent, id, labelText, value, onInput, placeholder = '') {
    const wrap = el(doc, 'div', 'settings-field');
    const label = el(doc, 'label', '', labelText); label.setAttribute('for', id);
    const input = el(doc, 'input'); input.id = id; input.value = value; input.placeholder = placeholder; input.autocomplete = 'off';
    input.oninput = () => onInput(input.value);
    wrap.append(label, input); parent.append(wrap); return input;
  }
  function renderExecutors() {
    const host = $('settings-tools-executors'); if (!host || !draft) return;
    host.replaceChildren();
    if (!draft.tools.executors.length) {
      host.append(el(doc, 'p', 'empty', executorDiscoverySupported(state) ? '未自定义，使用自动检测' : '暂无自定义执行器'));
      return;
    }
    for (const executor of draft.tools.executors) {
      const card = el(doc, 'article', 'settings-executor');
      const expanded = expandedExecutors.has(executor.key);
      const head = el(doc, 'header', 'settings-executor-head');
      head.append(el(doc, 'h4', '', '执行器 ' + (executor.name || '（未命名）')));
      const actions = el(doc, 'div', 'settings-executor-actions');
      const toggle = el(doc, 'button', 'settings-executor-toggle', expanded ? '收起' : '展开');
      toggle.type = 'button'; toggle.id = 'settings-executor-' + executor.key + '-toggle';
      toggle.setAttribute('aria-expanded', String(expanded));
      toggle.setAttribute('aria-controls', 'settings-executor-body-' + executor.key);
      toggle.onclick = () => {
        if (expandedExecutors.has(executor.key)) expandedExecutors.delete(executor.key);
        else expandedExecutors.add(executor.key);
        renderExecutors();
      };
      const remove = el(doc, 'button', 'danger settings-delete', '删除执行器');
      remove.type = 'button'; remove.setAttribute('aria-label', '删除执行器 ' + (executor.name || '未命名'));
      remove.onclick = () => { if (busy) return; draft.tools.executors = draft.tools.executors.filter(item => item.key !== executor.key); expandedExecutors.delete(executor.key); markDirty(); renderExecutors(); };
      actions.append(toggle, remove); head.append(actions); card.append(head);
      const body = el(doc, 'div', 'settings-executor-body');
      body.id = 'settings-executor-body-' + executor.key;
      body.hidden = !expanded; card.append(body);
      const grid = el(doc, 'div', 'settings-grid'); body.append(grid);
      executorField(grid, 'settings-executor-' + executor.key + '-name', '执行器名称', executor.name,
        value => { executor.name = value; markDirty(); }, 'python3');
      executorField(grid, 'settings-executor-' + executor.key + '-program', '程序绝对路径', executor.program,
        value => { executor.program = value; markDirty(); }, '绝对路径');
      const envWrap = el(doc, 'div', 'settings-field');
      const envLabel = el(doc, 'label', '', '环境变量白名单'); envLabel.setAttribute('for', 'settings-executor-' + executor.key + '-env');
      const envInput = el(doc, 'textarea'); envInput.id = 'settings-executor-' + executor.key + '-env';
      envInput.rows = 2; envInput.value = executor.envText;
      envInput.oninput = () => { executor.envText = envInput.value; markDirty(); };
      envWrap.append(envLabel, envInput, el(doc, 'p', 'hint', '逗号或空白分隔。'));
      grid.append(envWrap);
      host.append(card);
    }
  }
  async function addExecutorRow() {
    if (!draft || busy) return;
    if (executorDiscoverySupported(state) && !detectedLoaded) await refreshDetectedExecutors();
    if (!draft || busy) return;
    const detected = detectedExecutors.find(item => plain(item) && item.name === 'python3')
      ?? detectedExecutors.find(item => plain(item));
    const names = new Set(draft.tools.executors.map(executor => textOf(executor.name).trim()));
    let base = textOf(detected?.name, '').trim();
    let name = base, index = 2;
    while (name && names.has(name)) { name = base + '-' + index; index++; }
    const executor = {key: nextKey(), name, program: textOf(detected?.program), envText: ''};
    draft.tools.executors.push(executor); expandedExecutors.add(executor.key);
    markDirty(); renderExecutors();
    const input = $('settings-executor-' + executor.key + '-name'); input?.focus?.(); input?.select?.();
  }
  function skillExtraRow(parent, row) {
    const card = el(doc, 'article', 'settings-skill-extra');
    const head = el(doc, 'header', 'settings-skill-extra-head');
    head.append(el(doc, 'h4', '', '附加技能目录 · ' + (row.alias || '（未命名）')));
    const remove = el(doc, 'button', 'danger settings-delete', '删除目录');
    remove.type = 'button';
    remove.onclick = () => {
      if (!runtimeEditable() || !draft.runtime.skills.supported) return;
      draft.runtime.skills.extra = draft.runtime.skills.extra.filter(item => item.key !== row.key);
      markDirty(true); renderSkills();
    };
    head.append(remove); card.append(head);
    const grid = el(doc, 'div', 'settings-grid'); card.append(grid);
    const aliasWrap = el(doc, 'div', 'settings-field');
    const aliasLabel = el(doc, 'label', '', '别名');
    const aliasId = 'settings-skill-extra-' + row.key + '-alias';
    aliasLabel.setAttribute('for', aliasId);
    const alias = el(doc, 'input'); alias.id = aliasId; alias.value = row.alias;
    alias.autocomplete = 'off'; alias.maxLength = 64; alias.spellcheck = false;
    alias.placeholder = 'team';
    alias.oninput = () => {
      if (!runtimeEditable()) return;
      row.alias = alias.value; markDirty(true); renderSkillDiagnostics();
    };
    aliasWrap.append(aliasLabel, alias, el(doc, 'p', 'hint', '稳定来源名，用于 extra.<alias>:name。'));
    grid.append(aliasWrap);
    const pathWrap = el(doc, 'div', 'settings-field');
    const pathLabel = el(doc, 'label', '', '目录绝对路径');
    const pathId = 'settings-skill-extra-' + row.key + '-path';
    pathLabel.setAttribute('for', pathId);
    const path = el(doc, 'input'); path.id = pathId; path.value = row.path;
    path.autocomplete = 'off'; path.spellcheck = false; path.maxLength = SKILLS_MAX_PATH_BYTES;
    path.placeholder = '/absolute/path/to/skills';
    path.oninput = () => {
      if (!runtimeEditable()) return;
      row.path = path.value; markDirty(true); renderSkillDiagnostics();
    };
    pathWrap.append(pathLabel, path, el(doc, 'p', 'hint', '只读，不扩大文件访问范围。'));
    grid.append(pathWrap);
    parent.append(card);
    skillExtraControls.push({alias, path, remove});
  }
  function renderSkillEditControls() {
    const editable = runtimeEditable(), skills = draft?.runtime.skills;
    const add = $('settings-add-skill-extra');
    if (add) add.disabled = !editable || !skills?.supported || skills.extra.length >= SKILLS_MAX_EXTRA;
    for (const {alias, path, remove} of skillExtraControls) {
      alias.readOnly = path.readOnly = remove.disabled = !editable;
    }
  }
  function renderSkillDiagnostics() {
    const host = $('settings-skills-diagnostics');
    if (!host) return;
    const skills = draft?.runtime?.skills;
    if (!skillsShapeLike(skills)) {
      setText('settings-skills-diagnostic-scope', '');
      host.replaceChildren();
      return;
    }
    const {scope, lines} = describeSkillConfiguration(skills.extra, skillDisabledLines(skills.disabledText), {
      workspaceId: state.workspaceId,
      workspaceDir: (typeof response?.read_only?.workspace_dir === 'string' && response.read_only.workspace_dir)
        || (typeof state.workspaceLifecycle?.workspace_dir === 'string' && state.workspaceLifecycle.workspace_dir)
        || '',
    });
    const errors = [];
    validateSkillSettings(skills, response?.schema?.fields ?? {}, errors);
    setText('settings-skills-diagnostic-scope', scope);
    host.replaceChildren(...[...lines, ...new Set(errors)].map(text => el(doc, 'li', '', text)));
  }
  function renderSkills() {
    renderSkillDiagnostics();
    const fields = $('settings-skills-fields'), note = $('settings-skills-note');
    const skills = draft?.runtime?.skills;
    const supported = !!draft && skills?.supported === true;
    if (fields) fields.hidden = !supported;
    skillExtraControls.length = 0;
    if (!note) return;
    if (!draft) {
      note.textContent = '—';
      return;
    }
    if (!skills?.schema) {
      note.textContent = '当前 Core 未声明附加目录和停用列表；技能表单已隐藏，保存时保留原配置。';
      setText('settings-skills-status', '');
      return;
    }
    if (!skillsShapeLike(skills)) {
      note.textContent = '当前 Core 返回的技能设置不完整；表单已隐藏，保存时保留原配置。';
      setText('settings-skills-status', '');
      return;
    }
    note.textContent = '技能来源和停用列表下一步生效；不会启动请求或执行脚本。';
    setText('settings-skills-count', '附加技能目录：' + skills.extra.length + ' / ' + SKILLS_MAX_EXTRA);
    setText('settings-skills-status', '');
    const host = $('settings-skills-extra-list');
    if (host) {
      host.replaceChildren();
      if (!skills.extra.length) host.append(el(doc, 'p', 'empty', '未添加额外目录'));
      else for (const row of skills.extra) skillExtraRow(host, row);
    }
    const disabled = $('settings-skills-disabled');
    if (disabled) disabled.value = skills.disabledText;
    renderSkillEditControls();
  }
  function skillsShapeLike(skills) {
    return skills?.supported === true && Array.isArray(skills.extra) && typeof skills.disabledText === 'string';
  }
  function addSkillExtra() {
    if (!runtimeEditable() || !draft.runtime.skills.supported) return;
    const skills = draft.runtime.skills;
    if (skills.extra.length >= SKILLS_MAX_EXTRA) {
      setText('settings-skills-status', '附加技能目录最多 ' + SKILLS_MAX_EXTRA + ' 项。');
      return;
    }
    const row = {key:nextKey(), alias:'', path:''};
    skills.extra.push(row);
    markDirty(true); renderSkills();
    const input = $('settings-skill-extra-' + row.key + '-alias');
    input?.focus?.();
  }
  // Read-only view of the skills Core actually loads for the current session.
  // It only reads (session.skills / session.skills.read); it never selects a
  // skill, executes skill scripts, or changes the saved settings above.
  const SKILLS_CATALOG = 'session.skills', SKILLS_READ = 'session.skills.read';
  const SKILL_SOURCE_LABELS = {user: '用户', project: '项目', builtin: '内置'};
  const SKILL_SOURCE_STATE_LABELS = {available: '可读', missing: '目录不存在', invalid: '目录不可用'};
  // A replacement catalog owns fresh bodies and pending reads, even for the same skill IDs.
  let skillsScope = null, skillsView = null, catalogRead = null;
  const skillSourceLabel = source => Object.hasOwn(SKILL_SOURCE_LABELS, source)
    ? SKILL_SOURCE_LABELS[source] + '（' + source + '）'
    : String(source ?? '未知来源');
  function skillsSession() {
    const id = state?.session?.id;
    return typeof id === 'string' && id ? id : null;
  }
  const skillsSupported = method => state?.authenticated === true && hasScopedCapability(state, method);
  function skillsNote(session, canList, view) {
    if (state?.workbench && !state?.workspaceId) return '请先在左侧打开工作区并选择会话，再读取该会话实际加载的技能快照；上方全局技能目录与停用列表可直接编辑。';
    if (!canList) return '当前 Core 未声明 session.skills；界面无法列出已加载技能。升级 Core 后可只读查看。';
    if (!session) return '先在左侧选择一个会话，再读取 Core 为该会话实际加载的技能来源、列表与正文。只读快照；不执行脚本，也不改变 /skill 选择。';
    if (!view) return '读取会话「' + session + '」实际加载的技能来源、列表与正文。只读快照；不改变 /skill 选择，不执行脚本。';
    return '会话「' + session + '」的技能快照；「来源」「已加载」只反映本次读取，尚未发出的请求不受影响。';
  }
  function renderSkillSources(snapshot) {
    const section = $('settings-skills-sources-section'), host = $('settings-skills-sources');
    if (!section || !host) return;
    const sources = Array.isArray(snapshot?.sources) ? snapshot.sources : null;
    if (!sources) {
      // Older Core: it resolves roots internally but does not report them.
      section.hidden = false;
      host.replaceChildren(el(doc, 'li', 'empty',
        '当前 Core 未返回技能来源列表（session.skills 尚无 sources 字段）。已知内置来源：用户 ~/.agents/skills、项目 .agents/skills，以及上方配置的附加目录。'));
      return;
    }
    section.hidden = false;
    if (!sources.length) { host.replaceChildren(el(doc, 'li', 'empty', '未解析到任何技能来源目录。')); return; }
    host.replaceChildren(...sources.map(row => {
      const source = textOf(row?.source), state_ = textOf(row?.state);
      const item = el(doc, 'li', '');
      item.append(el(doc, 'strong', '', skillSourceLabel(source)));
      item.append(el(doc, 'p', 'hint', (state_ ? '状态：' + (SKILL_SOURCE_STATE_LABELS[state_] ?? state_) : '状态未知')
        + (typeof row?.path === 'string' && row.path ? ' · ' + row.path : '')));
      return item;
    }));
  }
  function renderSkillEntries(view) {
    const {snapshot, bodies, pending} = view;
    const section = $('settings-skills-entries-section'), host = $('settings-skills-entries');
    if (!section || !host) return;
    const catalog = plain(snapshot?.catalog) ? snapshot.catalog : null;
    const entries = Array.isArray(catalog?.entries) ? catalog.entries : [];
    const disabled = Array.isArray(catalog?.disabled) ? catalog.disabled : [];
    const diagnostics = Array.isArray(catalog?.diagnostics) ? catalog.diagnostics : [];
    // Rebuilding the list must not drop keyboard focus: the body toggle is the
    // only control rebuilt here, so restore it by its stable id.
    const focused = doc?.activeElement?.id ?? null;
    section.hidden = false;
    setText('settings-skills-selection', [
      entries.length ? '已加载 ' + entries.length + ' 个技能' : '当前没有已加载技能',
      snapshot?.selected_id ? '已选：' + snapshot.selected_id + '（下一步生效）' : '未显式选择（由模型按需自动加载）',
      disabled.length ? '停用 ' + disabled.length + ' 个' : '',
      diagnostics.length ? '诊断 ' + diagnostics.length + ' 条' : '',
    ].filter(Boolean).join(' · '));
    host.replaceChildren();
    if (!entries.length) {
      host.append(el(doc, 'li', 'empty', '没有可展示的技能。检查来源目录下是否存在 <name>/SKILL.md。'));
      return;
    }
    const canRead = skillsSupported(SKILLS_READ);
    for (const entry of entries) {
      const id = textOf(entry?.id), name = textOf(entry?.name), source = textOf(entry?.source);
      const item = el(doc, 'li', 'settings-skill-loaded');
      item.dataset.skillId = id;
      const head = el(doc, 'div', 'settings-skill-loaded-head');
      head.append(el(doc, 'strong', '', name || id || '（未命名）'));
      head.append(el(doc, 'span', 'badge', skillSourceLabel(source)));
      item.append(head);
      const meta = [];
      meta.push(id);
      const description = textOf(entry?.description);
      if (description) meta.push(description);
      if (Number.isSafeInteger(entry?.bytes)) meta.push(entry.bytes + ' 字节');
      item.append(el(doc, 'p', 'hint', meta.join(' · ')));
      const body = bodies.get(id);
      if (!canRead) {
        item.append(el(doc, 'p', 'hint', '当前 Core 未声明 session.skills.read；只能查看名称与描述。'));
      } else if (body) {
        item.append(el(doc, 'pre', 'settings-prompt-view settings-skill-body', body));
      }
      const actions = el(doc, 'div', 'actions');
      const button = el(doc, 'button', '', body ? '收起正文' : '查看正文');
      button.type = 'button';
      button.id = 'settings-skill-body-' + id;
      button.disabled = !canRead || pending.has(id);
      button.onclick = () => {
        if (view !== skillsView || !view.current()) return;
        if (body) { bodies.delete(id); renderSkillEntries(view); }
        else void loadSkillBody(view, id);
      };
      actions.append(button);
      item.append(actions);
      host.append(item);
    }
    if (focused) {
      const again = $(focused);
      if (again && doc?.activeElement !== again) again.focus?.();
    }
  }
  function discardStaleSkills() {
    if (!skillsScope || skillsScope()) return false;
    skillsScope = skillsView = catalogRead = null;
    setSkillStatus('');
    return true;
  }
  function renderLoadedSkills() {
    discardStaleSkills();
    const refresh = $('settings-skills-loaded-refresh');
    const session = skillsSession(), canList = skillsSupported(SKILLS_CATALOG);
    const view = skillsView, skillsBusy = catalogRead !== null;
    if (refresh) {
      refresh.disabled = !canList || !session || skillsBusy;
      refresh.textContent = skillsBusy ? '正在读取…' : '读取当前会话技能';
    }
    setText('settings-skills-loaded-note', skillsNote(session, canList, view));
    if (!view) {
      for (const id of ['settings-skills-sources', 'settings-skills-entries', 'settings-skills-selection']) setText(id, '');
      setHidden('settings-skills-sources-section', true);
      setHidden('settings-skills-entries-section', true);
      return;
    }
    renderSkillSources(view.snapshot);
    renderSkillEntries(view);
  }
  async function loadSkillCatalog({quiet = false} = {}) {
    const session = skillsSession();
    if (!skillsSupported(SKILLS_CATALOG) || !session || catalogRead?.()) return;
    discardStaleSkills();
    const ctx = context(state), connection = state.connectionEpoch, workspace = state.workspaceId;
    const here = () => currentSession(state, ctx) && state.connectionEpoch === connection && state.workspaceId === workspace;
    skillsScope = catalogRead = here;
    renderLoadedSkills(); if (!quiet) setSkillStatus('加载中…');
    try {
      const result = await rpc.call(SKILLS_CATALOG, {session_id: session});
      if (catalogRead !== here || !here() || !skillsSupported(SKILLS_CATALOG)) return;
      skillsView = plain(result) ? {snapshot: result, current: here, bodies: new Map(), pending: new Set()} : null;
      setSkillStatus('已读取会话技能快照。', 'is-ok');
    } catch (error) {
      if (catalogRead === here && here() && skillsSupported(SKILLS_CATALOG)) {
        setSkillStatus('读取技能失败：' + String(error?.message ?? error).slice(0, 240) + '；没有自动重试。', 'is-error');
      }
    } finally {
      if (catalogRead === here) {
        catalogRead = null;
        if (here()) renderLoadedSkills();
      }
    }
  }
  async function loadSkillBody(view, id) {
    const session = skillsSession();
    if (!skillsSupported(SKILLS_READ) || !session || !id || view.pending.has(id)) return;
    const live = () => view === skillsView && view.current() && skillsSupported(SKILLS_READ);
    view.pending.add(id); renderLoadedSkills();
    try {
      const result = await rpc.call(SKILLS_READ, {session_id: session, id});
      if (!live() || result?.content?.id !== id) return;
      const content = textOf(result?.content?.content);
      if (content) view.bodies.set(id, content);
      setSkillStatus(content ? '已读取 ' + id + ' 的正文。' : '该技能没有可展示的正文。', 'is-ok');
    } catch (error) {
      if (live()) setSkillStatus('读取 ' + id + ' 失败：' + String(error?.message ?? error).slice(0, 240) + '；没有自动重试。', 'is-error');
    } finally {
      view.pending.delete(id);
      if (skillsView === view && view.current()) renderLoadedSkills();
    }
  }
  const skillsRefresh = $('settings-skills-loaded-refresh');
  if (skillsRefresh) skillsRefresh.onclick = () => void loadSkillCatalog();
  const skillsDetails = $('settings-skills-advanced');
  if (skillsDetails) skillsDetails.ontoggle = () => { if (skillsDetails.open && !skillsView?.current()) void loadSkillCatalog({quiet: true}); };
  function renderSystem() {
    setText('settings-system-source', sourceLabel(response?.source));
    setText('settings-system-file', typeof response?.file === 'string' && response.file ? response.file : '不可得');
    setText('settings-system-revision', Number.isSafeInteger(response?.revision) ? String(response.revision) : '不可得');
    setText('settings-system-version', Number.isSafeInteger(response?.version) ? String(response.version) : '不可得');
    const readOnly = plain(response?.read_only) ? response.read_only : {};
    setText('settings-system-data-dir', typeof readOnly.data_dir === 'string' && readOnly.data_dir ? readOnly.data_dir : '不可得');
    const workspaceDir = (typeof readOnly.workspace_dir === 'string' && readOnly.workspace_dir)
      || (typeof state.workspaceLifecycle?.workspace_dir === 'string' && state.workspaceLifecycle.workspace_dir)
      || '';
    setText('settings-system-workspace-dir', workspaceDir
      || (state.workbench && !state.workspaceId
        ? '未打开工作区'
        : state.workspaceLifecycleLoading ? '正在读取…' : '不可得'));
    setText('settings-system-max-clients', Number.isSafeInteger(readOnly.max_clients) ? String(readOnly.max_clients) : '不可得');
    setText('settings-system-ingress', ingressText(readOnly));
    const apply = plain(response?.apply) ? response.apply : {};
    const restart = Array.isArray(response?.restart_required) ? response.restart_required : [];
    const overridden = Array.isArray(response?.overridden) ? response.overridden : null;
    setText('settings-system-restart', restart.length ? restart.map(sectionLabel).join(' · ') : '无');
    const rows = $('settings-system-apply');
    if (rows) {
      rows.replaceChildren();
      for (const [key, label] of Object.entries(SECTION_LABELS)) {
        const row = el(doc, 'tr');
        const heading = el(doc, 'th', '', label);
        heading.setAttribute('scope', 'row');
        const changed = overridden?.includes(key);
        const comparison = el(doc, 'td', changed ? 'is-overridden' : '',
          overridden ? (changed ? '已覆盖' : '一致') : '—');
        const pending = restart.includes(key);
        const timing = el(doc, 'td', pending ? 'is-pending' : '',
          pending ? '待重启' : applyText(apply[key]));
        row.append(heading, comparison, timing);
        rows.append(row);
      }
    }
    const caps = $('settings-system-capabilities');
    if (caps) {
      const supported = displayedHarnessCapabilities(state);
      const labels = ['读取设置', '保存设置', '恢复启动配置'];
      caps.replaceChildren();
      for (const method of supported) {
        const entry = el(doc, 'div');
        const value = el(doc, 'dd');
        value.append(el(doc, 'code', '', method));
        entry.append(el(doc, 'dt', '', labels[HARNESS_CAPABILITIES.indexOf(method)]), value);
        caps.append(entry);
      }
      if (!supported.length) caps.textContent = '不可得';
    }
    const semantics = plain(response?.semantics) ? response.semantics : {};
    setText('settings-system-semantics', semantics.save === 'full_replace'
      ? '保存会完整替换运行参数、系统提示和工具设置；恢复会重新使用启动时的 TOML 和环境变量配置。' : '保存和恢复方式：不可得');
    const warnings = $('settings-system-warnings');
    if (warnings) {
      warnings.replaceChildren();
      const list = Array.isArray(response?.warnings) ? response.warnings : [];
      const alerts = $('settings-system-alerts');
      if (alerts) alerts.hidden = !list.length;
      for (const warning of list.slice(0, 50)) {
        const code = textOf(warning);
        const labels = {
          tools_restart_pending: '工具设置已保存，重启应用后生效。',
          settings_file_invalid: '启动时未能加载保存的设置，已回退到启动配置；原文件已保留，下次保存会覆盖。',
          settings_file_insecure: '设置文件权限或链接不安全，已忽略；请检查 0600 权限和符号链接。',
          settings_file_oversized: '设置文件超过 1 MiB，已忽略。',
          settings_file_unreadable: '设置文件无法读取，已回退启动配置。',
          overlay_overrides_startup_config: '当前使用界面保存的完整替换值；恢复操作才会重新使用启动时的 TOML 和环境变量配置。',
        };
        const node = el(doc, 'li', 'settings-warning', labels[code] ?? code);
        node.dataset.code = code;
        warnings.append(node);
      }
    }
    const toolsRestart = restart.includes('tools');
    const restartNote = $('settings-tools-restart-note');
    if (restartNote) {
      restartNote.hidden = true;
      restartNote.textContent = '';
    }
    const banner = $('settings-restart-banner');
    if (banner) {
      banner.hidden = !toolsRestart;
      banner.textContent = toolsRestart ? '工具设置需重启应用后生效' : '';
      banner.title = toolsRestart ? '工具设置已保存，重启应用后生效；当前运行中的对话不受影响。' : '';
    }
  }
  function render() {
    if (!draft) return;
    const runtime = draft.runtime;
    setHidden('settings-cumulative', !runtime.cumulative?.supported);
    setValue('settings-cumulative-requests', runtime.cumulative?.max_requests ?? '');
    setValue('settings-cumulative-tokens', runtime.cumulative?.max_tokens ?? '');
    setValue('settings-cumulative-prices', runtime.cumulative?.pricesText ?? '[]');
    setValue('settings-runtime-context-budget', runtime.context_budget_tokens);
    setValue('settings-runtime-empty-reply-limit', runtime.empty_reply_limit);
    setValue('settings-runtime-model-retry-limit', runtime.model_retry_limit);
    renderRetryPreview();
    setHidden('settings-failure-help', !runtime.tool_failure_help_threshold_supported);
    setValue('settings-failure-help-threshold', runtime.tool_failure_help_threshold);
    setHidden('settings-max-team-members', !runtime.max_team_members_supported);
    setValue('settings-runtime-max-team-members', runtime.max_team_members);
    const managed = remindersManaged(), reminderKeys = Object.keys(runtime.reminders);
    setHidden('settings-reminders-managed', !managed);
    setHidden('settings-clock-notice', managed || !reminderKeys.some(field => field.startsWith('clock_notice_')));
    setHidden('settings-progress-reminders', true);
    for (const [field, {id, toggle}] of Object.entries(REMINDER_FIELDS)) {
      setHidden(id + '-field', managed || !Object.hasOwn(runtime.reminders, field));
      if (toggle) setChecked(id, runtime.reminders[field]);
      else setValue(id, runtime.reminders[field] ?? '');
    }
    setHidden('settings-context-policy', !runtime.context_policy.supported);
    setValue('settings-policy-scenario', runtime.context_policy.scenario);
    setChecked('settings-policy-explain', runtime.context_policy.explain_read_scope);
    setValue('settings-policy-threshold', runtime.context_policy.inspection_reasoning_bytes);
    setChecked('settings-compaction-enabled', runtime.compaction.enabled);
    setChecked('settings-compaction-l1-enabled', runtime.compaction.l1_enabled);
    setChecked('settings-compaction-l2-enabled', runtime.compaction.l2_enabled);
    const l2Toggle = $('settings-compaction-l2-enabled');
    if (l2Toggle) {
      const supported = runtime.compaction.l2_enabled_supported !== false;
      l2Toggle.title = supported ? '' : '当前 Core 未声明独立 L2 开关；保存时不会发送该字段。';
    }
    setValue('settings-compaction-keep-recent', runtime.compaction.l1_keep_recent_messages);
    setValue('settings-compaction-min-result-bytes', runtime.compaction.l1_min_result_bytes);
    setValue('settings-compaction-preview-bytes', runtime.compaction.l1_preview_bytes);
    setValue('settings-compaction-head-ratio', runtime.compaction.l1_head_ratio_pct);
    setValue('settings-compaction-max-transforms', runtime.compaction.l1_max_transforms);
    setValue('settings-compaction-min-savings-bytes', runtime.compaction.l1_min_savings_bytes);
    setValue('settings-runtime-approval-timeout', runtime.approval_timeout_seconds);
    renderPrompt('global'); renderPrompt('workspace'); renderBuiltinPrompt();
    setValue('settings-tools-timeout-ms', draft.tools.timeout_ms);
    setValue('settings-tools-preview-bytes', draft.tools.preview_bytes);
    setValue('settings-tools-max-output-bytes', draft.tools.max_output_bytes);
    setValue('settings-tools-max-file-bytes', draft.tools.max_file_bytes);
    renderExecutors();
    renderSkills();
    renderLoadedSkills();
    renderSystem();
    renderRuntimeEditing();
    onRender();
  }
  function validResponse(result, method) {
    if (!plain(result) || !plain(result.effective)) throw new Error(method + ' 响应不合法');
    return result;
  }
  function applyResponse(result, retainedRuntime = null) {
    response = result; draft = fromHarnessResponse(result); loaded = true; expandedExecutors.clear();
    runtimeBaseline = JSON.stringify(draft.runtime);
    promptBaseline = promptSignature(draft);
    toolsBaseline = JSON.stringify(draft.tools);
    if (retainedRuntime) draft.runtime = retainedRuntime;
    runtimeDirty = retainedRuntime !== null && JSON.stringify(retainedRuntime) !== runtimeBaseline;
    promptsDirty = toolsDirty = false;
    revision = Number.isSafeInteger(result.revision) && result.revision >= 0 ? result.revision : null;
    applySchema(result.schema); render(); notify();
  }
  function checkedRevision() {
    if (revision === null) setStatus('设置版本不可用，请重新读取后再试。', 'is-error');
    return revision;
  }
  async function load() {
    if (!harnessSupported(state) || busy) return;
    busy = 'load'; notify(); setStatus('加载中…');
    const request = ++requestSequence;
    try {
      const result = await callGlobalOrScoped('harness.settings.get', {});
      if (!current(request)) return;
      applyResponse(validResponse(result, 'harness.settings.get'));
      setStatus('');
    } catch (error) {
      if (current(request)) onError(error, 'settings-status');
    } finally {
      if (current(request)) { busy = null; notify(); }
    }
  }
  async function save() {
    if (!harnessSupported(state) || busy) return;
    if (!loaded || !draft) { setStatus('请先读取设置再保存。', 'is-error'); return; }
    if (!plain(response?.schema?.fields)) { setStatus('服务端未提供设置校验规则，无法保存；请重新读取后再试。', 'is-error'); return; }
    const expectedRevision = checkedRevision();
    if (expectedRevision === null) return;
    // Core replaces the entire Harness configuration. Saving on another page
    // must carry the last-read runtime values, not a locked local draft.
    const retainedRuntime = !runtimeUnlocked && runtimeDirty ? draft.runtime : null;
    const baselineRuntime = !runtimeUnlocked || remindersManaged() ? fromHarnessResponse(response).runtime : null;
    const submitted = !runtimeUnlocked ? {...draft, runtime:baselineRuntime} : remindersManaged()
      ? {...draft, runtime:{...draft.runtime, reminders:baselineRuntime.reminders}} : draft;
    const errors = validateHarness(submitted, {schema: response.schema});
    if (errors.length) {
      setStatus('本地校验未通过：' + errors.slice(0, 8).join('；') + (errors.length > 8 ? '；……' : ''), 'is-error');
      return;
    }
    if (toolsChanged(draft, response) && typeof globalThis.confirm === 'function'
        && !globalThis.confirm('修改工具执行器或限制会影响命令执行范围，保存后需重启应用生效。继续保存？')) {
      setStatus('已取消保存；工具设置草稿仍保留。', '', {autoClearMs: STATUS_AUTO_CLEAR_MS});
      return;
    }
    const settings = toHarnessSettings(submitted);
    const params = {settings};
    params.expected_revision = expectedRevision;
    busy = 'save'; notify(); setStatus('正在保存设置…');
    const request = ++requestSequence;
    try {
      const result = await callGlobalOrScoped('harness.settings.save', params);
      if (!current(request)) return;
      applyResponse(validResponse(result, 'harness.settings.save'), retainedRuntime);
      const saved = retainedRuntime ? '设置已保存（运行参数草稿仍保留，解锁后可单独保存）。'
        : '设置已保存。';
      setStatus(saved, 'is-ok');
    } catch (error) {
      if (current(request)) {
        if (isRevisionConflict(error)) {
          setStatus('设置已在其他窗口更新，请重新读取后再保存；本地草稿保留，不会自动覆盖。', 'is-error');
        } else onError(error, 'settings-status');
      }
    } finally {
      if (current(request)) { busy = null; notify(); }
    }
  }
  async function reset() {
    if (!harnessSupported(state) || busy) return;
    if (!runtimeUnlocked) { setStatus('恢复启动配置会同时重置运行参数，请先在「运行参数」页解锁编辑后再试（未发送）。', 'is-error'); return; }
    if (!loaded) { setStatus('请先读取设置再恢复启动配置。', 'is-error'); return; }
    const expectedRevision = checkedRevision();
    if (expectedRevision === null) return;
    if (typeof globalThis.confirm === 'function'
        && !globalThis.confirm('恢复服务端启动配置？这会重置运行参数、提示词和工具设置。')) return;
    busy = 'reset'; notify(); setStatus('正在恢复服务端配置…');
    const request = ++requestSequence;
    const params = {};
    params.expected_revision = expectedRevision;
    try {
      const result = await callGlobalOrScoped('harness.settings.reset', params);
      if (!current(request)) return;
      applyResponse(validResponse(result, 'harness.settings.reset'));
      setStatus('已恢复服务端启动配置。', 'is-ok');
    } catch (error) {
      if (current(request)) {
        if (isRevisionConflict(error)) setStatus('设置已在其他窗口更新，请重新读取后再恢复；本地草稿保留，不会自动覆盖。', 'is-error');
        else onError(error, 'settings-status');
      }
    } finally {
      if (current(request)) { busy = null; notify(); }
    }
  }
  function renderDetectedExecutors(items, message) {
    const section = $('settings-detected-executors'), list = $('settings-detected-executors-list');
    if (!section || !list) return;
    const supported = executorDiscoverySupported(state);
    detectedExecutors = Array.isArray(items) ? items : [];
    section.hidden = !supported;
    if (!supported) { list.replaceChildren(); return; }
    list.replaceChildren();
    for (const item of items ?? []) {
      if (!plain(item)) continue;
      const row = el(document, 'li', 'settings-detected-item');
      row.append(el(document, 'strong', '', textOf(item.name, '（未命名）')));
      const path = el(document, 'details', 'settings-detected-program');
      path.append(el(document, 'summary', '', '执行路径'), el(document, 'code', '', textOf(item.program, '不可得')));
      row.append(path);
      row.append(el(document, 'span', 'badge', executorSourceLabel(item.source)));
      list.append(row);
    }
    const note = $('settings-detected-executors-status');
    if (note && message) note.textContent = message;
  }
  async function refreshDetectedExecutors() {
    const section = $('settings-detected-executors'), refresh = $('settings-refresh-executors');
    if (!executorDiscoverySupported(state) || detectBusy) {
      if (section) section.hidden = !executorDiscoverySupported(state);
      return;
    }
    detectBusy = true; if (section) section.hidden = false; if (refresh) refresh.disabled = true;
    const request = ++detectSequence;
    const note = $('settings-detected-executors-status');
    if (note) note.textContent = '正在读取检测结果…';
    try {
      const result = await callGlobalOrScopedRpc(state, rpc, 'tool.executors.discover', {});
      if (request !== detectSequence || !state.authenticated) return;
      const items = Array.isArray(result?.executors) ? result.executors : [];
      detectedLoaded = true;
      renderDetectedExecutors(items, executorDiscoveryNote(state, result?.python_status, items.length));
    } catch (error) {
      if (request === detectSequence && state.authenticated) {
        if (note) note.textContent = '检测执行器失败：' + String(error?.message ?? error).slice(0, 240) + '；不会自动重试。';
      }
    } finally { if (request === detectSequence) { detectBusy = false; detectedLoaded = true; if (refresh) refresh.disabled = false; } }
  }
  function collapseDetails() {
    expandedExecutors.clear();
    if (draft) renderExecutors();
  }
  function clear() {
    requestSequence++; busy = null; response = null; draft = null; loaded = false; revision = null; expandedExecutors.clear();
    runtimeUnlocked = runtimeDirty = promptsDirty = toolsDirty = false;
    runtimeBaseline = promptBaseline = toolsBaseline = null;
    skillsScope = skillsView = catalogRead = null;
    setSkillStatus('');
    for (const id of ['settings-reminders-managed', 'settings-clock-notice', 'settings-progress-reminders']) setHidden(id, true);
    renderSkills();
    renderLoadedSkills();
    detectSequence++; detectBusy = false; detectedExecutors = []; detectedLoaded = false;
    const detected = $('settings-detected-executors');
    if (detected) detected.hidden = true;
    $('settings-detected-executors-list')?.replaceChildren?.();
    const detectedStatus = $('settings-detected-executors-status');
    if (detectedStatus) detectedStatus.textContent = '';
    const banner = $('settings-restart-banner');
    if (banner) { banner.hidden = true; banner.textContent = ''; banner.title = ''; }
    const note = $('settings-tools-restart-note');
    if (note) { note.hidden = true; note.textContent = ''; }
    notify();
  }
  const detectedRefresh = $('settings-refresh-executors');
  if (detectedRefresh) detectedRefresh.onclick = () => void refreshDetectedExecutors();
  renderRuntimeEditing();
  return {render, renderCompactionThreshold, renderSystem, renderSkillDiagnostics, load, save, reset, clear, collapseDetails, refreshDetectedExecutors,
    toggleRuntimeEditing, lockRuntime: () => {
      setRuntimeUnlocked(false);
      // Settings sync locks Runtime on connection changes, too.
      if (discardStaleSkills()) renderLoadedSkills();
    }, isRuntimeUnlocked: () => runtimeUnlocked,
    isDetectedSupported: () => executorDiscoverySupported(state),
    isLoaded: () => loaded, isDirty, dirtyTabs,
    hasChangesToSave: () => promptsDirty || toolsDirty || (runtimeUnlocked && runtimeDirty)
      || (Array.isArray(response?.warnings) && response.warnings.includes('settings_file_invalid')),
    isBusy: () => busy !== null, pendingOperation: () => busy, draft: () => draft, response: () => response};
}

// ---------------------------------------------------------------------------
// Editable ingress / plugin startup settings (restart-only). The form edits the
// full persisted ingress object; current process args/env values stay hidden.
const INGRESS_WARNINGS = Object.freeze({
  ingress_settings_file_invalid: '插件设置文件无效，已回退到启动配置。',
  ingress_settings_file_insecure: '插件设置文件权限或链接不安全，已忽略。',
  ingress_settings_file_oversized: '插件设置文件超过 1 MiB，已忽略。',
  ingress_settings_file_unreadable: '插件设置文件无法读取，已回退到启动配置。',
  ingress_settings_file_reserved_environment: '含保留环境变量名的旧插件设置已被忽略。若旧覆盖仍存在，可保存新的设置替换它，或恢复启动配置将其删除。',
});
const INGRESS_FIELD_LABELS = {name:'插件名称', command:'启动命令', args:'启动参数', cwd:'工作目录', env_allowlist:'环境变量白名单', startup_timeout_ms:'启动超时', shutdown_timeout_ms:'关闭超时', restart_attempts:'重试次数', config:'插件配置'};
export function ingressFieldLabel(field) { return Object.hasOwn(INGRESS_FIELD_LABELS, field) ? INGRESS_FIELD_LABELS[field] : '未知字段'; }
export function ingressWarningText(code) {
  return INGRESS_WARNINGS[code] ?? '插件设置警告：' + String(code ?? 'unknown');
}
function isIngressRevisionDecimal(value) {
  return typeof value === 'string' && /^(?:0|[1-9][0-9]{0,19})$/.test(value)
    && (value.length < 20 || value <= '18446744073709551615');
}
function ingressExpectedRevision(result, legacyRevision) {
  if (result != null && Object.hasOwn(result, 'revision_token')) {
    // Explicit null or malformed tokens are not permission to fall back.
    const token = result.revision_token;
    if (!plain(token) || Object.keys(token).length !== 1) return null;
    if (Object.hasOwn(token, 'effective') && isIngressRevisionDecimal(token.effective)) return {effective: token.effective};
    if (Object.hasOwn(token, 'rejected') && token.rejected !== '0' && isIngressRevisionDecimal(token.rejected)) return {rejected: token.rejected};
    return null;
  }
  // Old Core: startup warnings can outlive a rejected overlay. Use only its token.
  const rejected = result?.rejected_revision;
  if (rejected == null) return legacyRevision;
  return rejected !== '0' && isIngressRevisionDecimal(rejected) ? {rejected} : null;
}
export function fromIngressResponse(result) {
  const effective = plain(result?.effective) ? result.effective : {};
  const current = plain(result?.current) ? result.current : null;
  const strings = value => Array.isArray(value) ? value.filter(item => typeof item === 'string') : [];
  const optionalString = value => typeof value === 'string' && value !== '' ? value : null;
  const legacyRevision = Number.isSafeInteger(result?.revision) && result.revision >= 0 ? result.revision : null;
  const expectedRevision = ingressExpectedRevision(result, legacyRevision);
  return {
    effective: {
      name: textOf(effective.name, ''),
      command: optionalString(effective.command),
      args: strings(effective.args),
      cwd: optionalString(effective.cwd),
      env_allowlist: strings(effective.env_allowlist),
      transport: ['stdio','loopback'].includes(effective.transport) ? effective.transport : null,
      startup_timeout_ms: Number.isSafeInteger(effective.startup_timeout_ms) ? effective.startup_timeout_ms : 0,
      shutdown_timeout_ms: Number.isSafeInteger(effective.shutdown_timeout_ms) ? effective.shutdown_timeout_ms : 0,
      restart_attempts: Number.isSafeInteger(effective.restart_attempts) ? effective.restart_attempts : 0,
      config: plain(effective.config) ? effective.config : {},
    },
    source: result?.source === 'settings' ? 'settings' : 'config',
    revision: expectedRevision?.effective ?? legacyRevision,
    expected_revision: expectedRevision,
    restart_required: result?.restart_required !== false,
    warnings: strings(result?.warnings),
    current,
  };
}
export function ingressDraftFrom(response) {
  const effective = response?.effective ?? {};
  return {
    name: textOf(effective.name, ''),
    command: textOf(effective.command, ''),
    argsJson: JSON.stringify(Array.isArray(effective.args) ? effective.args : [], null, 2),
    cwd: textOf(effective.cwd, ''),
    envText: (Array.isArray(effective.env_allowlist) ? effective.env_allowlist : []).join('\n'),
    startup_timeout_ms: intText(effective.startup_timeout_ms, 0),
    shutdown_timeout_ms: intText(effective.shutdown_timeout_ms, 0),
    restart_attempts: intText(effective.restart_attempts, 0),
    configText: JSON.stringify(plain(effective.config) ? effective.config : {}, null, 2),
  };
}
export function ingressEnvFromText(text) {
  const seen = new Set(), out = [];
  for (const piece of String(text ?? '').split(/\r?\n|,/)) {
    const name = piece.trim();
    if (name && !seen.has(name)) { seen.add(name); out.push(name); }
  }
  return out;
}
export function ingressPayload(draft) {
  let config;
  try { config = JSON.parse(String(draft?.configText ?? '').trim() || '{}'); }
  catch { throw new Error('插件配置不是合法的 JSON；未发送。'); }
  if (!plain(config)) throw new Error('插件配置必须是 JSON 对象；未发送。');
  const command = String(draft?.command ?? '');
  const cwd = String(draft?.cwd ?? '');
  let args;
  try { args = JSON.parse(String(draft?.argsJson ?? '[]')); }
  catch { throw new Error('启动参数必须是 JSON 字符串数组；未发送。'); }
  if (!Array.isArray(args) || args.some(item => typeof item !== 'string')) {
    throw new Error('启动参数必须是 JSON 字符串数组；未发送。');
  }
  return {
    ingress: {
      name: String(draft?.name ?? ''),
      command: command.trim() === '' ? null : command,
      args,
      cwd: cwd.trim() === '' ? null : cwd,
      env_allowlist: ingressEnvFromText(draft?.envText),
      startup_timeout_ms: Number(draft?.startup_timeout_ms),
      shutdown_timeout_ms: Number(draft?.shutdown_timeout_ms),
      restart_attempts: Number(draft?.restart_attempts),
      config,
    },
  };
}
export function validateIngressPayload(payload) {
  const ingress = payload?.ingress;
  if (!plain(ingress)) return ['插件启动配置必须是对象'];
  const errors = [];
  if (typeof ingress.name !== 'string' || !ingress.name.trim() || /[\u0000-\u001f\u007f]/.test(ingress.name)) errors.push('插件名称必须非空且不能含控制字符');
  for (const [field, label] of [['command','启动命令'],['cwd','工作目录']]) {
    const value = ingress[field];
    if (value !== null && (typeof value !== 'string' || !absolutePath(value) || /[\u0000-\u001f\u007f]/.test(value))) errors.push(label + '必须是绝对路径且不能含控制字符');
  }
  if (!Array.isArray(ingress.args) || ingress.args.some(arg => typeof arg !== 'string')) errors.push('启动参数必须是字符串数组');
  if (!Array.isArray(ingress.env_allowlist) || ingress.env_allowlist.some(name => typeof name !== 'string')) errors.push('环境变量白名单必须是字符串数组');
  for (const [field, label] of [['startup_timeout_ms','启动超时'],['shutdown_timeout_ms','关闭超时']]) {
    if (!Number.isSafeInteger(ingress[field]) || ingress[field] < 1) errors.push(label + '必须是正整数');
  }
  if (!Number.isSafeInteger(ingress.restart_attempts) || ingress.restart_attempts < 0) errors.push('重试次数必须是非负整数');
  if (!plain(ingress.config)) errors.push('插件配置必须是 JSON 对象');
  return errors;
}

export function createIngressView(state, {rpc, onError = fallbackOnError,
  onStatus = (text, kind, opts) => status('settings-status', text, kind, opts),
  onDirty = () => {}, onBusyChange = () => {}} = {}) {
  const doc = globalThis.document;
  // A revision and its draft belong to the endpoint that served the read.
  let owner = null;
  function readSource() {
    const domain = ingressDomain(state);
    return domain === 'scoped' && state.workbench ? 'workspace:' + state.workspaceId : domain;
  }
  function syncSource() {
    if (owner === null || owner === readSource()) return false;
    clear();
    setStatus('插件设置的读取来源已变更；旧草稿和版本已清除，请重新读取。');
    return true;
  }
  let response = null, draft = null, baseline = null, loaded = false, dirty = false, busy = null, sequence = 0;
  const fieldIds = {
    name: 'settings-ingress-name', command: 'settings-ingress-command', argsJson: 'settings-ingress-args',
    cwd: 'settings-ingress-cwd', envText: 'settings-ingress-env',
    startup_timeout_ms: 'settings-ingress-startup-timeout-ms',
    shutdown_timeout_ms: 'settings-ingress-shutdown-timeout-ms',
    restart_attempts: 'settings-ingress-restart-attempts', configText: 'settings-ingress-config',
  };
  const setValue = (id, value) => { const node = $(id); if (node && node.value !== String(value)) node.value = String(value); };
  const setText = (id, value) => { const node = $(id); if (node) node.textContent = value; };
  function current(request) { return request === sequence && owner !== null && !syncSource(); }
  function notify() { onBusyChange(); onDirty(dirty); }
  function setStatus(text, kind = '', opts) { onStatus(text, kind, opts); }
  function bind() {
    for (const [key, id] of Object.entries(fieldIds)) {
      const node = $(id); if (!node) continue;
      node.oninput = () => {
        if (!draft || busy) return;
        draft[key] = node.value;
        dirty = Object.keys(draft).some(field => draft[field] !== baseline[field]);
        notify();
      };
    }
  }
  function renderCurrent() {
    const current = response?.current;
    setText('settings-ingress-current-name', current && typeof current.name === 'string' ? current.name : '不可得');
    setText('settings-ingress-current-command', current?.command ? current.command : '自动查找/未显式配置');
    setText('settings-ingress-current-args-count', Number.isSafeInteger(current?.args_count) ? String(current.args_count) : '不可得');
    setText('settings-ingress-current-cwd', current?.cwd ? current.cwd : '未指定');
    const env = Array.isArray(current?.env_allowlist) ? current.env_allowlist : [];
    setText('settings-ingress-current-env', env.length ? env.join('、') : '无');
    setText('settings-ingress-current-source', sourceLabel(current?.source));
  }
  function renderWarnings() {
    const host = $('settings-ingress-warnings');
    if (!host) return;
    host.replaceChildren();
    for (const code of response?.warnings ?? []) {
      const node = el(doc, 'p', 'settings-warning', ingressWarningText(code));
      node.dataset.code = code;
      host.append(node);
    }
  }
  function render() {
    renderCurrent();
    renderWarnings();
    const sourceNode = $('settings-ingress-source');
    if (sourceNode) {
      if (!loaded) {
        sourceNode.textContent = '—';
        sourceNode.title = '';
      } else {
        const sourceText = sourceLabel(response.source);
        const mode = response?.effective?.transport;
        const transportNote = mode ? ' Core 与插件通信：' + mode + '（仅由启动 TOML 决定）。' : '';
        sourceNode.textContent = '来源：' + sourceText;
        sourceNode.title = '当前编辑来源：' + sourceText + ' · 版本 ' + (response.revision ?? '不可得')
          + '；重启后生效。' + transportNote;
      }
    }
    if (!draft) {
      for (const id of Object.values(fieldIds)) setValue(id, '');
      return;
    }
    for (const [key, id] of Object.entries(fieldIds)) {
      setValue(id, draft[key] ?? '');
    }
  }
  function apply(result) {
    response = fromIngressResponse(result);
    baseline = ingressDraftFrom(response);
    draft = {...baseline};
    loaded = true; dirty = false; render(); notify();
  }
  async function send(operation, params, pending, success, failed = error => onError(error, 'settings-status')) {
    const request = ++sequence;
    busy = operation; notify(); setStatus(pending);
    try {
      // Recheck after confirmation/notifications, then dispatch only to the bound source.
      if (!current(request)) return;
      if (operation !== 'get' && !ingressOperationSupported(state, operation)) {
        setStatus('插件设置写入能力已变更；请求未发送。', 'is-error'); return;
      }
      const method = 'ingress.settings.' + operation;
      const result = owner === 'host' ? await rpc.host('workbench.' + method, params) : await rpc.call(method, params);
      if (!current(request)) return;
      apply(result);
      setStatus(success, 'is-ok');
    } catch (error) { if (current(request)) failed(error); }
    finally { if (current(request)) { busy = null; notify(); } }
  }
  async function load() {
    syncSource();
    if (busy) return;
    owner = readSource();
    if (!owner) return;
    return send('get', {}, '正在读取插件启动设置… 不会自动重试。', '已读取插件设置。');
  }
  function checkedRevision() {
    const revision = response?.expected_revision ?? null;
    if (revision === null) setStatus('插件设置版本不可用；请重新读取后再试（未发送）。', 'is-error');
    return revision;
  }
  function confirmWrite(question, cancelled) {
    const request = sequence;
    const confirmed = typeof globalThis.confirm !== 'function' || globalThis.confirm(question);
    if (!current(request)) return false;
    if (!confirmed && cancelled) setStatus(cancelled, '', {autoClearMs: STATUS_AUTO_CLEAR_MS});
    return confirmed;
  }
  async function save() {
    if (syncSource() || !ingressOperationSupported(state, 'save') || busy) return;
    if (!loaded || !draft) { setStatus('请先读取插件设置再保存。', 'is-error'); return; }
    const expectedRevision = checkedRevision();
    if (expectedRevision === null) return;
    let params;
    try { params = ingressPayload(draft); }
    catch (error) { setStatus(String(error.message ?? error), 'is-error'); return; }
    const errors = validateIngressPayload(params);
    if (errors.length) { setStatus('本地校验未通过：' + errors.slice(0, 6).join('；') + '（未发送）', 'is-error'); return; }
    if (!confirmWrite('修改插件启动命令或参数会扩大执行面，保存后需重启应用才生效。继续保存？',
      '已取消保存；插件草稿仍保留。')) return;
    params.expected_revision = expectedRevision;
    return send('save', params, '正在保存插件设置…',
      '已保存插件启动设置，重启应用后生效。', error => {
        if (isRevisionConflict(error)) setStatus('插件设置已在其他窗口更新；请“重新读取”后再保存，草稿保留。', 'is-error');
        else if (error?.code === -32602 && error?.data?.field) setStatus('插件设置校验失败：' + ingressFieldLabel(error.data.field) + '（' + String(error.data.code ?? 'invalid') + '）；草稿保留，未热应用。', 'is-error');
        else onError(error, 'settings-status');
      });
  }
  async function reset() {
    if (syncSource() || !ingressOperationSupported(state, 'reset') || busy) return;
    if (!loaded) { setStatus('请先读取插件设置再恢复启动配置。', 'is-error'); return; }
    const expectedRevision = checkedRevision();
    if (expectedRevision === null) return;
    if (!confirmWrite('恢复启动配置会删除已保存的插件设置，需重启应用后才生效。继续恢复？')) return;
    return send('reset', {expected_revision: expectedRevision}, '正在恢复插件启动配置…',
      '已恢复启动配置，重启应用后生效。', error => {
        if (isRevisionConflict(error)) setStatus('插件设置已在其他窗口更新；请重新读取后再恢复。', 'is-error');
        else onError(error, 'settings-status');
      });
  }
  function clear() {
    sequence++; owner = null; busy = null; response = draft = baseline = null; loaded = false; dirty = false;
    render(); notify();
  }
  bind();
  render();
  return {load, save, reset, render, clear, syncSource, isLoaded: () => loaded, isDirty: () => dirty,
    isBusy: () => busy !== null, pendingOperation: () => busy, draft: () => draft, response: () => response};
}

// Read-only detected executors for the Tools tab. It never mutates the explicit
// executor draft and is only requested when the capability is advertised.
export function executorDiscoverySupported(state) {
  return hasGlobalOrScopedCapability(state, 'tool.executors.discover');
}
export function executorSourceLabel(source) {
  return source === 'detected' ? '运行时检测' : '显式配置';
}

function executorDiscoveryNote(state, pythonStatus, count) {
  const location = state.workspaceLifecycle?.location;
  if (location === 'remote' || (state.workbench && state.workspaceId && !location)) {
    return '此处仅检测 PA 主机上的执行器。SSH 工作区使用远端环境。';
  }
  switch (pythonStatus) {
    case 'missing':
      return 'PA 主机未检测到 Python 执行器。如需使用，可从 python.org 安装 Python 3，将解释器目录加入 PATH 后重启 PA。';
    case 'launcher_only':
      return '仅找到 py 启动器。请确认已安装 Python 3，将解释器目录加入 PATH 或配置 python3 执行路径后重启 PA。';
    case 'path_missing':
      return '列表中的 Python 路径已不可用。请检查执行路径或 PATH，修正后重启 PA。';
    default:
      return count ? '仅检查执行路径，未运行程序。显式配置优先。' : '未检测到执行器。';
  }
}
