import {el} from './renderers/safe.mjs';
import {callGlobalOrScopedRpc} from './rpc.mjs';
import {currentModelSelection,hasGlobalOrScopedCapability} from './state.mjs';
import {formatLocalTime} from './time.mjs';

const method = 'provider.quota';
const plans = new Map([
  ['openai-oauth', 'OpenAI OAuth'], ['minimax-m-plan', 'MiniMax M Plan'], ['kimi-code', 'Kimi Code'],
]);
const periods = new Map([
  ['week', ['周余', '周额度']], ['month', ['月余', '会员月总额']],
  ['code_month', ['Code 月余', 'Code 月额']], ['five_hour', ['', '5 小时额度']],
]);
const errors = new Map([
  ['unauthorized', '当前账号无法查询额度'], ['rate_limited', '查询过于频繁'],
  ['timeout', '额度查询超时'], ['invalid_response', '服务商未返回有效额度'],
]);

function localTime(ms, seconds = false) {
  const date = new Date(ms);
  return Number.isFinite(ms) && Number.isFinite(+date)
    ? formatLocalTime(date.toISOString())?.slice(5, seconds ? 19 : 16) : null;
}

function amount(row, now) {
  if (Number.isFinite(row.reset_at_ms) && row.reset_at_ms <= now) return null;
  if (row.unlimited) return '不限';
  const value = row.remaining_percent;
  if (!Number.isFinite(value) || value < 0 || value > 100) return null;
  if (value === 0 && row.approximate) return '≈0%';
  if (value > 0 && value < 1) return '<1%';
  return Math.round(value) + '%';
}

// Keep month pools separate. A short window can warn without replacing the main one.
export function quotaSummary(kind, windows, now) {
  const week = windows.find(w => w.period === 'week' && w.model_specific)
    ?? windows.find(w => w.period === 'week');
  const main = week ?? (kind === 'kimi-code'
    ? windows.find(w => w.period === 'month') ?? windows.find(w => w.period === 'code_month')
    : null);
  const value = main && amount(main, now);
  return {
    text: value ? periods.get(main.period)[0] + ' ' + value : '额度 —',
    exhausted: windows.some(w => amount(w, now) === '0%'),
    modelSpecific: !!main?.model_specific,
  };
}

// Only the active picker owns a result. Core shares the short-lived account cache.
export function createSubscriptionQuota(doc, {state, rpc}, controls, fit) {
  const get = id => doc.getElementById('composer-quota-' + id);
  const control = get('control'), trigger = get('trigger'), popover = get('popover');
  const rows = get('rows'), note = get('note'), refresh = get('refresh'), updated = get('updated');
  let view = null, timer;

  function close({restoreFocus = false} = {}) {
    controls.forget(api);
    popover.hidden = true;
    trigger.setAttribute('aria-expanded', 'false');
    if (restoreFocus) trigger.focus();
  }
  function clear() {
    clearTimeout(timer);
    view = null;
    close();
    control.hidden = true;
    rows.replaceChildren();
  }
  function refit() {
    if (!popover.hidden) fit(doc, popover);
  }
  function draw() {
    clearTimeout(timer);
    const {provider, result, busy} = view;
    if (result?.error === 'unsupported') {
      close();
      control.hidden = true;
      return;
    }
    control.hidden = false;
    const kind = provider.quota_kind;
    const now = Date.now();
    const windows = result?.windows ?? [];
    const summary = quotaSummary(kind, windows, now);
    trigger.textContent = summary.text;
    trigger.dataset.exhausted = String(summary.exhausted);
    trigger.dataset.stale = String(!!result?.stale);
    trigger.title = [plans.get(kind), summary.modelSpecific ? '当前模型' : '', summary.text,
      summary.exhausted ? '有额度已用尽' : '', result?.stale ? '上次查询结果' : ''].filter(Boolean).join(' · ');
    trigger.setAttribute('aria-label', trigger.title + '，查看订阅余量');
    const retry = result?.retry_at_ms;
    // Expire the labels locally, without polling the provider.
    const next = Math.min(...windows.map(w => w.reset_at_ms).concat(retry).filter(ms => ms > now));
    if (Number.isFinite(next)) timer = setTimeout(draw, Math.min(next - now, 2147483647));
    if (popover.hidden) return;

    refresh.disabled = busy || retry > now;
    refresh.textContent = busy ? '查询中…' : '刷新';
    const time = localTime(result?.updated_at_ms);
    updated.textContent = time ? (result.stale ? '上次成功 ' : '更新于 ') + time : '';
    const detail = [];
    for (const w of windows) {
      const name = periods.get(w.period)?.[1] ?? (w.minutes ? w.minutes + ' 分钟额度' : '其他额度');
      const value = amount(w, now);
      const row = el(doc, 'div', 'quota-row');
      row.append(el(doc, 'span', '', (w.model_specific ? '当前模型 · ' : '') + name),
        el(doc, 'strong', value === '0%' ? 'is-error' : '', value === '0%' ? '0% · 已用尽' : value ?? '未知'));
      const reset = localTime(w.reset_at_ms);
      if (reset && !w.unlimited) {
        row.append(el(doc, 'small', '', w.reset_at_ms <= now ? '已到重置时间，请刷新' : reset + ' 重置'));
      }
      detail.push(row);
    }
    if (result?.credits_unlimited || Number.isFinite(result?.credits)) {
      const row = el(doc, 'div', 'quota-row');
      row.append(el(doc, 'span', '', '可用积分'), el(doc, 'strong', '', result.credits_unlimited ? '不限' : String(result.credits)));
      detail.push(row);
    }
    rows.replaceChildren(...detail);
    note.textContent = result?.error
      ? (errors.get(result.error) ?? '暂时无法查询额度') + (retry > now ? '，' + localTime(retry, true) + ' 后可重试' : '')
      : !detail.length && !busy ? '暂无额度数据' : '';
    note.hidden = !note.textContent;
    refit();
  }
  function current(target) {
    const binding = currentModelSelection(state);
    return view === target && state.authenticated && state.session?.id === target.session
      && state.connectionEpoch === target.connection && state.workspaceId === target.workspace
      && binding?.provider_id === target.provider_id && binding?.model_id === target.model_id
      && state.catalog?.providers?.[target.provider_id] === target.provider;
  }
  async function load(manual = false) {
    const target = view;
    if (!target || !current(target) || target.busy || doc.hidden || target.result?.retry_at_ms > Date.now()) return;
    const {provider_id, model_id} = target;
    target.busy = true;
    draw();
    try {
      const params = {provider_id, model_id};
      if (manual) params.refresh = true;
      const result = await callGlobalOrScopedRpc(state, rpc, method, params);
      if (!current(target)) return;
      if (result?.provider_id !== provider_id || result?.model_id !== model_id || !Array.isArray(result.windows)) {
        throw new Error('invalid_quota');
      }
      target.result = result;
    } catch (error) {
      if (!current(target)) return;
      // Core retains failed upstream queries for this account. A rejected
      // selection may have been removed or reassigned in another window.
      const previous = ['network_unreachable', 'timeout'].includes(error?.code) ? target.result : null;
      target.result = {...previous, error: error?.code === -32602 ? 'unsupported' : 'unavailable',
        stale: !!previous?.updated_at_ms};
    } finally {
      target.busy = false;
      if (current(target)) draw();
    }
  }
  function sync() {
    const {provider_id, model_id} = currentModelSelection(state) ?? {};
    const provider = state.catalog?.providers?.[provider_id];
    const model = provider?.models?.[model_id];
    if (!state.session || !model || model.enabled === false || provider.enabled === false
        || !plans.has(provider.quota_kind) || !hasGlobalOrScopedCapability(state, method)) {
      if (view) clear();
      return;
    }
    const run = state.data?.active_run_id;
    if (!view || !current(view)) {
      clear();
      view = {provider_id, model_id, provider, session:state.session.id, workspace:state.workspaceId,
        connection:state.connectionEpoch, run, due:true};
      get('plan').textContent = plans.get(provider.quota_kind);
      const name = provider.name || provider.label || provider_id;
      get('owner').textContent = (name === get('plan').textContent ? '' : name + ' · ') + (model.label || model_id);
    }
    if (view.run && run !== view.run) view.due = true;
    view.run = run;
    if (doc.hidden) {
      close();
      view.due = true;
    } else if (view.due) {
      view.due = false;
      void load();
    }
  }
  const api = {sync, close, clear, refit, contains: target => control.contains(target),
    accountChanged() {
      if (view?.provider.quota_kind === 'openai-oauth') { clear(); sync(); }
    }};
  trigger.onclick = () => {
    if (!view) return;
    if (!popover.hidden) { close({restoreFocus:true}); return; }
    controls.remember(api);
    popover.hidden = false;
    trigger.setAttribute('aria-expanded', 'true');
    draw();
  };
  refresh.onclick = () => { if (!refresh.disabled) void load(true); };
  return api;
}
