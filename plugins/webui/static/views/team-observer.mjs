import {el,markdown} from '../renderers/safe.mjs';
import {TURN_LIVE_TAIL,selectLiveTailRange,messageCopyButton,messageNode,transcriptRows,toolCard,userMessageBody} from '../renderers/messages.mjs';
import {formatLocalTime,formatTimeRange} from '../time.mjs';
import {context,current,pendingApprovalId} from '../state.mjs';
import {humanizeError} from '../rpc.mjs';
import {$} from './dom.mjs';
import {modelFailureTags,renderActivitySignal,runNoticeNode} from './run-notices.mjs';

export const TEAM_MEMBER_OBSERVE = 'team.member.observe';
const TEAM_COMPLETION_REPORT = 'team.completion.report';
const LIMIT = 64;
const OBSERVER_RUNS_INITIAL = 3;
const OBSERVER_TOOLS_INITIAL = 4;
const ACTIVITY_DELAY = 700, POLL_DELAY = 14_000, FALLBACK_DELAY = 2_000, SELECT_DELAY = 150;
const ACTIVITY_KINDS = new Set(['run','tool','completion','member','dispatch','message']);
const value = raw => typeof raw === 'string' && raw ? raw.slice(0, 256) : '不可得';
const count = raw => Number.isSafeInteger(raw) && raw >= 0 ? String(raw) : '不可得';
const stateLabel = raw => ({active:'活跃',idle:'空闲',busy:'忙碌',running:'运行中',completed:'已完成',failed:'失败',stopped:'已停止',orphaned:'失联'})[raw] ?? value(raw);
const eligible = member => member?.role === 'member' && typeof member.id === 'string' && !!member.id;

const failedRun = status => ['failed','orphaned','stopped'].includes(status);
const receiptCount = raw => typeof raw === 'string' && /^\d{1,20}$/.test(raw) ? BigInt(raw) : null;
const cacheFraction = (hits, input) => hits + '/' + input + '（' + (Number(hits) * 100 / Number(input)).toFixed(1) + '%）';

function failureLines(failure, source) {
  if (!failure) return [];
  const evidence = [failure.kind && '类别 ' + value(failure.kind), failure.code && '代码 ' + value(failure.code),
    failure.http_status != null && 'HTTP ' + count(failure.http_status)].filter(Boolean);
  return [source + ' · 记录 ID ' + value(failure.record_id), evidence.join(' · ') || '没有可公开的错误分类。'];
}

function stepUsageLabel(usage) {
  if (usage == null) return '逐步用量记录不可得';
  if (usage.prepared === 0) return '已准备步骤 0';
  const percent = Math.round(10_000 * usage.reported / usage.prepared) / 100;
  return '已准备步骤中报告总 token 的比例 ' + count(usage.reported) + '/' + count(usage.prepared) + '（' + percent + '%）';
}

const RUN_TEXT_MAX = 16 * 1024;
const RUN_DETAIL_MAX = 512 * 1024;
const runStatuses = new Set(['prepared','responded','failed','unknown']);
function durationBetween(start, end) {
  const a = typeof start === 'string' ? Date.parse(start) : NaN;
  const b = typeof end === 'string' ? Date.parse(end) : NaN;
  return Number.isFinite(a) && Number.isFinite(b) && b >= a ? b - a : undefined;
}
function textBytes(encoder, raw, limit = RUN_TEXT_MAX) {
  if (typeof raw !== 'string' || raw.length > limit * 3) return -1;
  const size = encoder.encode(raw).length;
  return size <= limit ? size : -1;
}
function validFailure(failure) {
  return failure == null || (typeof failure.record_id === 'string'
    && (failure.kind == null || typeof failure.kind === 'string')
    && (failure.code == null || typeof failure.code === 'string')
    && (failure.http_status == null || Number.isSafeInteger(failure.http_status)));
}
function validMessageRun(run, encoder) {
  if (!run || typeof run !== 'object' || typeof run.run_id !== 'string' || !run.run_id
    || typeof run.status !== 'string' || !run.status || typeof run.truncated !== 'boolean'
    || !validFailure(run.failure) || !Array.isArray(run.steps) || run.steps.length > 64) return false;
  let bytes = 0;
  for (const step of run.steps) {
    if (!step || typeof step !== 'object' || !Number.isSafeInteger(step.index) || step.index <= 0
      || !runStatuses.has(step.status) || typeof step.created_at !== 'string'
      || !(step.completed_at === null || typeof step.completed_at === 'string')
      || !(step.finish_reason === null || typeof step.finish_reason === 'string')
      || !(step.content === null || typeof step.content === 'string')
      || !(step.reasoning_content === null || typeof step.reasoning_content === 'string')
      || typeof step.content_truncated !== 'boolean' || typeof step.reasoning_truncated !== 'boolean'
      || typeof step.truncated !== 'boolean' || !Array.isArray(step.tools) || step.tools.length > 64) return false;
    if (!validFailure(step.failure)) return false;
    for (const raw of [step.content, step.reasoning_content]) {
      if (raw === null) continue;
      const size = textBytes(encoder, raw);
      if (size < 0) return false;
      bytes += size;
    }
    for (const tool of step.tools) {
      if (!tool || typeof tool !== 'object' || typeof tool.provider_tool_id !== 'string'
        || typeof tool.name !== 'string' || typeof tool.arguments !== 'string'
        || !(tool.result === null || typeof tool.result === 'string')
        || typeof tool.status !== 'string'
        || !(tool.effect === null || typeof tool.effect === 'string')
        || typeof tool.created_at !== 'string'
        || !(tool.started_at === null || typeof tool.started_at === 'string')
        || !(tool.finished_at === null || typeof tool.finished_at === 'string')
        || typeof tool.arguments_truncated !== 'boolean' || typeof tool.result_truncated !== 'boolean') return false;
      for (const raw of [tool.arguments, tool.result]) {
        if (raw === null) continue;
        const size = textBytes(encoder, raw);
        if (size < 0) return false;
        bytes += size;
      }
    }
    if (bytes > RUN_DETAIL_MAX) return false;
  }
  return true;
}
// Render one durable member step timeline with the same transcript primitives
// as the main conversation. Only display text/tool fields cross this boundary.
function memberRunActivity(run, finalContent, expanded) {
  const work = el(document, 'section', 'turn-work');
  const entries = [], errors = [];
  const group = el(document, 'div', 'team-observer-run-steps-timeline');
  group.dataset.runId = run.run_id;
  let truncated = run.truncated === true;
  for (const step of run.steps) {
    if (step.truncated || step.content_truncated || step.reasoning_truncated
      || step.tools.some(tool => tool.arguments_truncated || tool.result_truncated)) truncated = true;
    let content = typeof step.content === 'string' ? step.content : '';
    const isFinalStep = step === run.steps.at(-1);
    if (content.trim() && finalContent && (content === finalContent
      || (isFinalStep && step.content_truncated && !step.tools.length && finalContent.startsWith(content)))) {
      content = '';
    }
    const reasoning = typeof step.reasoning_content === 'string' ? step.reasoning_content : '';
    const toolCalls = step.tools.map(tool => ({
      id: tool.provider_tool_id,
      type: 'function',
      function: {name: tool.name, arguments: tool.arguments},
    }));
    const records = [];
    if (content.trim() || reasoning.trim() || toolCalls.length) {
      const message = {role: 'assistant', content};
      if (reasoning.trim()) message.reasoning_content = reasoning;
      if (toolCalls.length) message.tool_calls = toolCalls;
      records.push({
        event_id: 'member-step:' + run.run_id + ':' + step.index + ':assistant',
        type: 'model.response',
        created_at: step.created_at,
        message,
      });
    }
    const effects = new Map();
    for (const tool of step.tools) {
      if (typeof tool.result !== 'string') continue;
      const id = 'member-step:' + run.run_id + ':' + step.index + ':tool:' + tool.provider_tool_id;
      effects.set(id, tool.effect ?? undefined);
      records.push({
        event_id: id,
        type: 'tool.result',
        created_at: tool.finished_at ?? tool.created_at,
        message: {role: 'tool', tool_call_id: tool.provider_tool_id, content: tool.result},
        tool_effect: tool.effect ?? undefined,
        duration_ms: durationBetween(tool.started_at, tool.finished_at),
      });
    }
    const options = {toolEffect: id => effects.get(id)};
    for (const row of transcriptRows(records)) {
      // A tool-only response owns calls but has no visible assistant row.
      if (row.item && !content.trim() && !reasoning.trim()) continue;
      entries.push({row,options});
    }
    if (step.failure && !(isFinalStep && failedRun(run.status))) {
      errors.push(['步骤 ' + count(step.index) + ' 失败', modelFailureTags(step.failure)]);
    }
  }
  const card = entry => {
    const {row,options} = entry;
    return entry.node ??= row.item ? messageNode(document,row.item,options) : toolCard(document,row,options);
  };
  if (entries.length > TURN_LIVE_TAIL) {
    const {start,end} = selectLiveTailRange(entries);
    const details = el(document,'details','turn-work-details');
    const summary = el(document,'summary','turn-work-summary');
    const label = el(document,'span','turn-work-label');
    const body = el(document,'div','turn-work-body');
    summary.append(label,el(document,'span','turn-work-chevron'));
    details.append(summary,body);
    work.append(details);
    details.open = expanded.has(run.run_id);
    const syncFold = () => {
      const open = details.open;
      if (open) expanded.add(run.run_id);
      else expanded.delete(run.run_id);
      label.textContent = open ? '收起过程（共 ' + entries.length + ' 步）'
        : '已收起 ' + (entries.length - TURN_LIVE_TAIL) + ' 步（共 ' + entries.length + ' 步）';
      if (open && !body.childNodes.length) {
        group.replaceChildren();
        body.append(...entries.map(card));
      } else if (!open && !group.childNodes.length) {
        body.replaceChildren();
        group.append(...entries.slice(start,end).map(card));
      }
      group.hidden = open;
    };
    details.ontoggle = syncFold;
    syncFold();
  } else group.append(...entries.map(card));
  if (entries.length) work.append(group);
  if (truncated) work.append(el(document, 'p', 'hint', '部分步骤内容已截断。'));
  if (run.status === 'stopped' || run.failure?.code === 'member_stopped') {
    work.append(runNoticeNode(document,{text:'运行已停止'}));
  } else if (run.status === 'failed' || run.status === 'orphaned') {
    errors.push([run.status === 'failed' ? '本轮运行失败' : '本轮运行中断',
      modelFailureTags(run.failure) || modelFailureTags(run.steps.at(-1)?.failure)]);
  }
  for (const parts of errors) {
    work.append(runNoticeNode(document,{tone:'error',text:parts.filter(Boolean).join(' · ')}));
  }
  return work.childNodes.length ? work : null;
}

export function createTeamObserver(state, {rpc, onClosedStatus, onUnauthorized, onPage, onStateChange, completionReportReady, clock = globalThis}) {
  const dialog = $('team-member-observer');
  const titleEl = $('team-observer-title');
  const stateBadge = $('team-observer-state');
  const select = $('team-observer-member');
  const status = $('team-observer-status');
  const history = $('team-observer-history');
  const signal = $('team-observer-activity');
  const expanded = new Set();
  const runs = $('team-observer-runs');
  const tools = $('team-observer-tools');
  const stepPanel = $('team-observer-steps');
  let stepPage = null, runsExpanded = false, toolsExpanded = false, lastDto = null;  const older = $('team-observer-older');
  const newer = $('team-observer-newer');
  const latest = $('team-observer-latest');
  const refresh = $('team-observer-refresh');
  const closeButton = $('team-observer-close');
  const backButton = $('team-observer-back');
  const freshness = $('team-observer-freshness');
  // The RPC cannot be cancelled here. Hold the physical slot until it settles,
  // but fence off its response immediately when selection, scope or connection changes.
  // `before` describes what is painted; the desired cursor survives a
  // connection change even when the corresponding read has not completed.
  let view = null, inFlight = null, queued = null, timer = null, before = null, next = null, desiredCursor = null;
  const newerCursors = [];
  let revision = 0, activity = 0, unread = false, waiting = false, stale = false;
  const cap = () => state.capabilities?.has(TEAM_MEMBER_OBSERVE) === true;
  const removed = () => ['deleted','retired'].includes(state.data?.metadata?.lifecycle)
    || ['deleted','retired'].includes(state.session?.lifecycle)
    || (state.sessionLifecycleRevocation && current(state, state.sessionLifecycleRevocation)
      && state.sessionLifecycleRevocation.lifecycle === 'deleted');
  const supported = () => !!(dialog?.show || dialog?.showModal) && state.authenticated && !!state.session?.id && cap() && !removed();
  const sameScope = () => !!view && dialog.open && supported() && current(state, view.context)
    && state.workspaceId === view.workspace;
  const live = () => sameScope() && state.connectionEpoch === view.connection;
  const activeRead = () => inFlight?.revision === revision ? inFlight : null;
  const busy = () => !!(activeRead() || queued || timer?.kind === 'select');

  function controls() {
    const reading = busy();
    if (signal) {
      signal.hidden = !view?.hasPage || before !== null || waiting || stale
        || !lastDto?.runs.some(run => run.status === 'running');
      if (!signal.hidden) renderActivitySignal($('team-observer-activity-icon'),$('team-observer-activity-label'),'正在运行…',true);
    }
    older.setAttribute('aria-disabled', String(reading || !next));
    newer.setAttribute('aria-disabled', String(reading || newerCursors.length === 0));
    latest.setAttribute('aria-disabled', String(reading || (before === null && desiredCursor === null)));
    refresh.setAttribute('aria-disabled', String(reading));
    history.setAttribute('aria-busy', String(reading));
    if (freshness) {
      const copy = !view ? '' : [
        waiting ? '连接待确认；已清除上次连接的数据。' : '',
        stale ? '数据未更新（可能已过时）。可手动刷新。' : '',
        unread && before !== null ? '有新活动；按「最新一页」重新读取。' : '',
      ].filter(Boolean).join(' ');
      if (freshness.textContent !== copy) freshness.textContent = copy;
      freshness.hidden = !copy;
    }
  }
  function cancelTimer() {
    if (timer) clock.clearTimeout(timer.id);
    timer = null;
  }
  function delay(kind, ms, callback) {
    cancelTimer();
    const scheduled = {kind, id:clock.setTimeout(() => {
      if (timer !== scheduled) return;
      timer = null;
      sync();
      if (live() && !timer) callback();
    }, ms)};
    timer = scheduled;
  }
  function schedulePoll() {
    if (!timer && live() && desiredCursor === null) delay('poll', POLL_DELAY, () => load(null, 'poll'));
  }
  function closeSteps() {
    if (queued?.steps) queued = null;
    stepPage = null;
    if (stepPanel) { stepPanel.hidden = true; stepPanel.replaceChildren(); }
  }
  function clearRows() {
    expanded.clear();
    closeSteps();
    for (const list of [history, runs, tools]) list.replaceChildren();
  }
  function close({restore = true, notice = '', updateLink = true} = {}) {
    if (!view) return;
    const id = view.entry;
    if (updateLink) onPage?.(view.context.session_id, view.workspace, null, null);
    revision++; cancelTimer();
    view = queued = before = next = desiredCursor = null;
    runsExpanded = false; toolsExpanded = false; lastDto = null;
    const runsToggle = $('team-observer-runs-toggle'); if (runsToggle) runsToggle.hidden = true;
    const toolsToggle = $('team-observer-tools-toggle'); if (toolsToggle) toolsToggle.hidden = true;
    const runsDrawer = $('team-observer-runs-drawer'); if (runsDrawer) runsDrawer.open = false;
    const toolsDrawer = $('team-observer-tools-drawer'); if (toolsDrawer) toolsDrawer.open = false;
    newerCursors.length = 0;
    activity = 0; waiting = stale = unread = false;
    clearRows(); controls(); select.replaceChildren(); status.textContent = '';
    if (titleEl) titleEl.textContent = '成员子会话';
    if (stateBadge) { stateBadge.textContent = ''; stateBadge.hidden = true; }
    if (dialog.open) dialog.close();
    onStateChange?.(null);
    if (notice) onClosedStatus?.(notice, 'is-error');
    // Team snapshots may replace the invoking card while the modal is open.
    if (restore) {
      const entry = Array.from($('settings-team-members')?.querySelectorAll('.team-member-observe') ?? [])
        .find(node => node.dataset.memberId === id);
      (entry ?? $('settings-team-refresh'))?.focus();
    }
  }
  function syncBackButton() {
    if (!backButton) return;
    const label = pendingApprovalId(state) ? '返回主会话处理审批' : '返回主会话';
    if (backButton.textContent !== label) backButton.textContent = label;
  }
  function sync() {
    if (!view) return;
    if (!sameScope()) { close({restore:false, notice:removed() ? '子会话已不可用：主会话已删除。' : ''}); return; }
    syncBackButton();
    if (live()) return;
    view.connection = state.connectionEpoch;
    revision++; cancelTimer(); queued = next = null;
    // Fence old data and callbacks, not the selected page or known activity.
    waiting = true; stale = false;
    clearRows(); status.textContent = ''; controls();
    // The notification connection can drop while HTTP reads remain usable.
    delay('fallback', FALLBACK_DELAY, () => load(desiredCursor, 'fallback'));
  }
  function reconnect() {
    sync();
    if (!live() || view.reconnected === view.connection) return;
    view.reconnected = view.connection;
    if (timer?.kind === 'select') return;
    if (waiting && (activeRead() || queued)) return; // A new-epoch read is already underway.
    return load(desiredCursor, 'reconnect');
  }
  function noteActivity(payload) {
    sync();
    if (!live() || !payload || !ACTIVITY_KINDS.has(payload.kind)
      || payload.session_id !== view.context.session_id || payload.member_id !== view.member) return false;
    activity++; unread = true; controls();
    if (desiredCursor === null && !waiting && !stale && !queued
      && (!timer || timer.kind === 'poll')) {
      delay('activity', ACTIVITY_DELAY, () => { if (desiredCursor === null) return load(null, 'activity'); });
    }
    return true;
  }
  function renderRows(host, rows, empty, render) {
    if (!rows.length) host.append(el(document, host.tagName === 'UL' ? 'li' : 'p', 'empty', empty));
    else for (const row of rows) host.append(render(row));
  }
  function row(title, lines) {
    const item = el(document, 'li', 'card');
    item.append(el(document, 'strong', '', title));
    for (const line of lines) item.append(el(document, 'p', 'hint', line));
    return item;
  }
  function action(text, click, className = '') {
    const button = el(document, 'button', className, text);
    button.type = 'button';
    button.onclick = click;
    return button;
  }
  function completionReportEntry(sessionId, completionId) {
    const details = el(document, 'details', 'team-observer-report');
    const toggle = el(document, 'summary', '', '查看完整报告');
    const body = el(document, 'pre', 'tool-pretty-pre');
    details.append(toggle, body);
    let loaded = false;
    details.addEventListener('toggle', async () => {
      if (!details.open || loaded) return;
      const myRev = revision;
      loaded = true;
      body.textContent = '读取中…';
      try {
        const result = await rpc.call(TEAM_COMPLETION_REPORT, {
          session_id: sessionId,
          completion_id: completionId,
        });
        if (revision !== myRev || !sameScope()) return;
        toggle.textContent = result?.report_truncated === true
          ? '查看完整报告（已截断）' : '查看完整报告';
        const report = typeof result?.untrusted_report === 'string' ? result.untrusted_report : '';
        body.textContent = report || '该通知没有完整报告。';
      } catch (error) {
        loaded = false;
        if (error?.status === 401) {
          onUnauthorized?.(error);
          return;
        }
        if (revision !== myRev || !sameScope()) return;
        body.textContent = '读取失败：' + humanizeError(error);
      }
    });
    return details;
  }
  async function loadSteps(run, after = null, previous = []) {
    if (!live() || !state.capabilities.has('team.member.observe.steps')) return;
    if (inFlight) {
      closeSteps();
      stepPanel.hidden = false;
      stepPanel.textContent = '正在读取步骤…';
      queued = {steps: () => loadSteps(run, after, previous)};
      controls();
      return;
    }
    const page = {run, revision};
    inFlight = stepPage = page;
    controls();
    const title = el(document, 'h4', '', '运行步骤 · ' + value(run));
    title.tabIndex = -1;
    const record = el(document, 'div', '');
    const status = el(document, 'p', 'hint', '正在读取步骤…');
    status.setAttribute('role', 'status');
    const actions = el(document, 'div', 'actions');
    actions.append(action('收起步骤', () => {
      closeSteps();
      Array.from(runs.querySelectorAll('.team-observer-run-steps')).find(button => button.dataset.run === run)?.focus();
    }));
    const list = el(document, 'ul', 'cards');
    stepPanel.hidden = false;
    stepPanel.replaceChildren(title, record, status, list, actions);
    title.focus();
    const params = {session_id:view.context.session_id, member_id:view.member, run_id:run, limit:20};
    if (after !== null) params.after_step = after;
    const accepts = () => live() && stepPage === page;
    try {
      const dto = await rpc.call(TEAM_MEMBER_OBSERVE, params);
      if (!accepts()) return;
      if (dto?.session_id !== params.session_id || dto.member_id !== params.member_id || dto.run_id !== run
        || !(dto.steps === null || (Array.isArray(dto.steps) && dto.steps.length <= params.limit)))
        throw new Error('Unexpected run page');
      if (dto.record) {
        const info = dto.record;
        const lines = ['运行 · ' + stateLabel(info.status) + ' · ' + (formatTimeRange(info.created_at, info.finished_at) ?? '—'),
          ...(info.task_id ? ['关联任务 ' + value(info.task_id)] : []),
          ...(info.dispatch_id ? ['关联派发 ' + value(info.dispatch_id)] : []),
          ...(info.completion_id ? ['关联完成记录 ' + value(info.completion_id)] : []),
          ...failureLines(info.failure, '运行终态')];
        if (failedRun(info.status) && !info.failure) lines.push('运行终态未记录错误原因。');
        for (const line of lines) record.append(el(document, 'p', 'hint', line));
        if (typeof info.completion_id === 'string' && info.completion_id
            && completionReportReady?.() === true) {
          record.append(completionReportEntry(view.context.session_id, info.completion_id));
        }
      }
      let reported = 0, subtotal = 0n, paired = 0, cacheHits = 0n, cacheInput = 0n;
      const labels = {prepared:'已准备，尚无回执', responded:'已收到回复', failed:'已记录失败', unknown:'回执状态不详'};
      for (const step of dto.steps ?? []) {
        const total = receiptCount(step.reported_total_tokens);
        const input = receiptCount(step.reported_prompt_tokens), output = receiptCount(step.reported_completion_tokens);
        const hits = receiptCount(step.reported_cached_tokens);
        if (total !== null) { reported++; subtotal += total; }
        const cachePair = hits !== null && input !== null && input > 0n && hits <= input;
        if (cachePair) { paired++; cacheHits += hits; cacheInput += input; }
        const elapsed = Date.parse(step.completed_at) - Date.parse(step.created_at);
        const outputRate = elapsed > 0 && output !== null ? (Number(output) * 1000 / elapsed).toFixed(1) + ' token/秒' : '不可得';
        list.append(row('步骤 ' + count(step.index) + ' · ' + (labels[step.status] ?? labels.unknown), [
          (formatTimeRange(step.created_at, step.completed_at) ?? '—')
            + (elapsed >= 0 ? ' · 准备至回执 ' + elapsed + ' ms' : ''),
          step.reported_total_tokens != null ? '回执报告总 token ' + value(step.reported_total_tokens)
            : step.status === 'prepared' ? '尚无用量回执' : '回执未报告总 token',
          '回执输入 ' + (input ?? '未报告') + ' · 输出 ' + (output ?? '未报告') + ' token',
          '缓存命中/输入 token ' + (cachePair ? cacheFraction(hits, input) : (hits ?? '未报告') + '/' + (input ?? '未报告') + '（比例不可得）'),
          '准备至回执的平均输出速率 ' + outputRate,
          ...failureLines(step.failure, '步骤回执'),
        ]));
      }
      if (dto.steps?.length) {
        status.textContent = '本页已报总 token 小计 ' + (reported ? subtotal.toString() : '不可得')
          + '（' + reported + '/' + dto.steps.length + ' 步有报告）。本页缓存命中/输入 token '
          + (paired ? cacheFraction(cacheHits, cacheInput) : '不可得') + '，有成对计数 ' + paired + '/' + dto.steps.length + ' 步。';
      } else {
        status.textContent = dto.steps === null ? '此运行没有逐步记录。' : '此页没有已记录的步骤。';
      }
      status.textContent += ' 供应商自身的生成速率与成员单项费用不可得。';
      if (previous.length) actions.append(action('上一页步骤', () => loadSteps(run, previous.at(-1), previous.slice(0,-1))));
      if (Number.isSafeInteger(dto.next_after_step) && dto.next_after_step > (after ?? 0))
        actions.append(action('下一页步骤', () => loadSteps(run, dto.next_after_step, [...previous, after])));
    } catch (error) {
      if (!accepts() || unavailable(error)) return;
      status.textContent = error?.code === -32021 || error?.status === 404
        ? '该运行已不在此成员最近十次运行中。' : '步骤读取失败。';
    } finally {
      if (accepts()) actions.append(action('刷新步骤', () => loadSteps(run, after, previous)));
      finishRead();
    }
  }
  function renderObserverRunsAndTools(dto) {
    runs.replaceChildren();
    tools.replaceChildren();
    const allRuns = dto.runs ?? [];
    if (allRuns.length <= OBSERVER_RUNS_INITIAL) runsExpanded = false;
    const shownRuns = runsExpanded ? allRuns : allRuns.slice(0, OBSERVER_RUNS_INITIAL);
    const runsCount = $('team-observer-runs-count');
    if (runsCount) { runsCount.textContent = String(allRuns.length); runsCount.hidden = allRuns.length === 0; }
    renderRows(runs, shownRuns, '暂无运行记录', run => {
      const item = row(stateLabel(run.status), [
        '运行：' + value(run.run_id) + ' · 任务：' + value(run.task_id) + ' · 派发：' + value(run.dispatch_id)
          + (run.dispatch_attempt == null ? '' : ' · 第 ' + count(run.dispatch_attempt) + ' 次任务派发'),
        (formatTimeRange(run.created_at, run.finished_at) ?? '—'),
        '步骤：' + count(run.steps) + ' · 请求：' + count(run.requests) + ' · 工具调用：' + count(run.tool_calls)
          + ' · 活跃耗时 (ms)：' + count(run.active_ms),
        stepUsageLabel(run.step_usage),
        '末次结算总 token ' + (run.usage_tokens != null ? count(run.usage_tokens) : run.finished_at ? '未报告' : '尚无结算记录'),
      ]);
      if ((run.step_usage?.prepared > 0 || failedRun(run.status)) && state.capabilities.has('team.member.observe.steps')) {
        const button = action(failedRun(run.status) ? '查看失败记录' : '查看步骤', () => loadSteps(run.run_id), 'team-observer-run-steps');
        button.dataset.run = run.run_id;
        item.append(button);
      }
      return item;
    });
    const runsToggle = $('team-observer-runs-toggle');
    if (runsToggle) {
      const hiddenRuns = allRuns.length - shownRuns.length;
      const canFoldRuns = allRuns.length > OBSERVER_RUNS_INITIAL;
      runsToggle.hidden = !canFoldRuns;
      runsToggle.setAttribute('aria-expanded', String(runsExpanded));
      runsToggle.textContent = runsExpanded
        ? '收起'
        : `展开其余 ${hiddenRuns} 条（共 ${allRuns.length} 条）`;
      runsToggle.onclick = () => { if (!lastDto) return; runsExpanded = !runsExpanded; renderObserverRunsAndTools(lastDto); };
    }

    const allTools = dto.tools ?? [];
    if (allTools.length <= OBSERVER_TOOLS_INITIAL) toolsExpanded = false;
    const shownTools = toolsExpanded ? allTools : allTools.slice(0, OBSERVER_TOOLS_INITIAL);
    const toolsCount = $('team-observer-tools-count');
    if (toolsCount) { toolsCount.textContent = String(allTools.length); toolsCount.hidden = allTools.length === 0; }
    renderRows(tools, shownTools, '暂无工具调用', tool => row(value(tool.name) + ' · ' + stateLabel(tool.status), [
      (formatTimeRange(tool.created_at, tool.finished_at) ?? '—') + ' · ' + value(tool.run_id),
    ]));
    const toolsToggle = $('team-observer-tools-toggle');
    if (toolsToggle) {
      const hiddenTools = allTools.length - shownTools.length;
      const canFoldTools = allTools.length > OBSERVER_TOOLS_INITIAL;
      toolsToggle.hidden = !canFoldTools;
      toolsToggle.setAttribute('aria-expanded', String(toolsExpanded));
      toolsToggle.textContent = toolsExpanded
        ? '收起'
        : `展开其余 ${hiddenTools} 条（共 ${allTools.length} 条）`;
      toolsToggle.onclick = () => { if (!lastDto) return; toolsExpanded = !toolsExpanded; renderObserverRunsAndTools(lastDto); };
    }
  }
  function render(dto) {
    lastDto = dto;
    if (titleEl) titleEl.textContent = value(dto.member.name);
    if (stateBadge) {
      const running = dto.runs.some(run => run.status === 'running');
      stateBadge.textContent = running ? '运行中' : stateLabel(dto.member.status);
      stateBadge.className = 'badge team-observer-state' + (running ? ' is-running' : dto.member.status === 'active' ? '' : ' is-warn');
      stateBadge.hidden = false;
    }
    history.replaceChildren();
    if (stepPage && !dto.runs.some(run => run.run_id === stepPage.run)) closeSteps();
    if (!dto.history.messages.length) history.append(el(document, 'p', 'empty', '暂无消息'));
    for (const message of dto.history.messages) {
      const isUser = message.role === 'user';
      const item = el(document, 'article', 'msg-row ' + (isUser ? 'msg-user' : 'msg-assistant') + ' team-observer-msg is-' + message.role);
      item.dataset.role = message.role;
      const head = el(document, 'div', 'msg-head');
      head.append(el(document, 'strong', '', isUser ? '主控' : '子智能体'));
      const timeText = formatLocalTime(message.created_at);
      if (timeText) head.append(el(document, 'span', 'badge', timeText));
      const copyable = typeof message.content === 'string' && message.content.trim().length > 0;
      if (isUser && copyable) {
        head.append(messageCopyButton(document, message.content, {role: 'user', clippedBody: message.truncated === true}));
      }
      item.append(head);
      if (isUser) {
        item.append(userMessageBody(document, message.content, {truncated: message.truncated, cls: 'message-text team-observer-message'}));
      } else {
        item.append(markdown(document, message.content));
        if (copyable) {
          const actions = el(document, 'div', 'msg-actions');
          actions.append(messageCopyButton(document, message.content, {role: 'assistant', clippedBody: message.truncated === true}));
          item.append(actions);
        }
      }
      if (message.truncated) item.append(el(document, 'p', 'hint', '正文已截断。'));
      const activity = message.run ? memberRunActivity(message.run, isUser ? '' : message.content, expanded) : null;
      if (isUser) {
        history.append(item);
        if (activity) history.append(activity);
      } else {
        if (activity) history.append(activity);
        history.append(item);
      }
    }
    renderObserverRunsAndTools(dto);
  }
  function valid(dto, params) {
    const page = dto?.history, rows = page?.messages;
    if (dto?.session_id !== params.session_id || dto?.member?.id !== params.member_id
      || !Array.isArray(rows) || rows.length > LIMIT
      || !Array.isArray(dto.runs) || dto.runs.length > 10 || !dto.runs.every(item => typeof item?.run_id === 'string')
      || !Array.isArray(dto.tools) || dto.tools.length > 10 || !dto.tools.every(item => typeof item?.name === 'string')) return false;
    if (page.before_message_id !== null && (typeof page.before_message_id !== 'string' || !page.before_message_id || !rows.length
      || page.before_message_id === params.before_message_id)) return false;
    const encoder = new TextEncoder();
    let bytes = 0;
    return rows.every(message => {
      if (typeof message?.id !== 'string' || !['user','assistant'].includes(message.role)
        || typeof message.truncated !== 'boolean' || typeof message.content !== 'string'
        || message.content.length > 32 * 1024) return false;
      if (message.run != null && !validMessageRun(message.run, encoder)) return false;
      const size = encoder.encode(message.content).length;
      bytes += size;
      return size <= 32 * 1024 && bytes <= 96 * 1024;
    });
  }
  function unavailable(error) {
    if (error?.status === 401) {
      close({restore:false, notice:onUnauthorized ? '' : '登录已失效；无法读取子会话。'});
      onUnauthorized?.(error);
    } else if (error?.data?.code === 'team_observe_session_deleted') {
      close({notice:'子会话已不可用：主会话已删除。'});
    } else if (error?.code === -32011) {
      close({restore:false, notice:'连接已失效；无法读取子会话。'});
    } else if (error?.status === 403 || error?.code === -32012) {
      close({notice:'没有权限读取此子会话。'});
    } else return false;
    return true;
  }
  async function load(cursor, kind = 'manual') {
    if (!live()) { sync(); return; }
    cancelTimer();
    desiredCursor = cursor;
    if (inFlight) {
      if (queued?.steps) {
        if (kind !== 'manual') return;
        closeSteps();
      }
      queued = {cursor, kind}; controls();
      return;
    }
    const request = {revision}, seen = activity;
    const params = {session_id:view.context.session_id, member_id:view.member, limit:LIMIT};
    if (cursor !== null) params.before_message_id = cursor;
    const accepts = () => request.revision === revision && live();
    const failed = copy => {
      status.textContent = copy;
      stale = true;
      // Burst hints must not chain retries after a failure; only the periodic read (latest page) remains.
      if (timer?.kind === 'activity') cancelTimer();
      if (queued?.kind === 'activity') queued = null;
    };
    inFlight = request;
    if (kind === 'manual') status.textContent = '正在读取子会话…';
    controls();
    try {
      const dto = await rpc.call(TEAM_MEMBER_OBSERVE, params);
      if (!accepts()) return;
      if (!valid(dto, params)) { failed('子会话响应不符合读取合同。'); return; }
      if (cursor !== before) expanded.clear();
      render(dto);
      if (cursor === null) newerCursors.length = 0;
      else if (cursor !== before && view.hasPage) {
        if (cursor === newerCursors.at(-1)) newerCursors.pop();
        else newerCursors.push(before);
      }
      view.hasPage = true;
      before = cursor; next = dto.history.before_message_id;
      onPage?.(view.context.session_id, view.workspace, view.member, before);
      waiting = stale = false;
      if (cursor === null && seen === activity) unread = false;
      status.textContent = value(dto.member.name) + ' · ' + stateLabel(dto.member.status)
        + ' · ' + (cursor === null ? '最新一页' : '较早一页') + ' · ' + dto.history.messages.length + ' 条消息';
    } catch (error) {
      if (!accepts()) return;
      if (unavailable(error)) return;
      if (error?.code === -32021 || error?.status === 404) {
        close({notice:'子会话不存在或已不可用（主会话或团队成员不可访问）。'});
      } else if (error?.data?.code === 'team_observe_invalid_cursor') {
        failed('历史分页位置已失效。请返回最新一页。');
      } else {
        failed('子会话读取失败。可手动刷新。');
      }
    } finally {
      finishRead();
    }
  }
  function finishRead() {
    inFlight = null;
    sync();
    if (!live()) return;
    const intent = queued;
    queued = null;
    controls();
    if (intent?.steps) void intent.steps();
    else if (intent) void load(intent.cursor, intent.kind);
    else schedulePoll();
  }
  function open(id, members, cursor = null) {
    if (!supported()) return;
    const roster = members.filter(eligible);
    const chosen = roster.find(member => member.id === id);
    if (!chosen) return;
    syncBackButton();
    runsExpanded = false; toolsExpanded = false; lastDto = null;
    const runsDrawer = $('team-observer-runs-drawer'); if (runsDrawer) runsDrawer.open = false;
    const toolsDrawer = $('team-observer-tools-drawer'); if (toolsDrawer) toolsDrawer.open = false;
    select.replaceChildren();
    for (const member of roster) {
      const option = el(document, 'option', '', value(member.name));
      option.value = member.id; select.append(option);
    }
    select.value = id;
    if (titleEl) titleEl.textContent = value(chosen.name);
    if (dialog.open) {
      if (!view || !live()) return;
      if (view.member === id && cursor === before && view.hasPage) return;
      view.entry = id; view.member = id; view.hasPage = false; revision++;
      cancelTimer();
      queued = before = next = desiredCursor = null;
      newerCursors.length = 0;
      stale = unread = false;
      clearRows();
      status.textContent = '正在读取子会话…';
      if (stateBadge) stateBadge.hidden = true;
      onStateChange?.(id);
      return load(cursor);
    }
    view = {context:context(state), workspace:state.workspaceId, connection:state.connectionEpoch, entry:id, member:id, hasPage:false};
    if (stateBadge) stateBadge.hidden = true;
    if (typeof dialog.show === 'function') dialog.show();
    else dialog.showModal();
    closeButton.focus();
    onStateChange?.(id);
    return load(cursor);
  }
  if (dialog) {
    closeButton.onclick = () => close();
    if (backButton) backButton.onclick = () => close();
    dialog.addEventListener('cancel', event => { event.preventDefault(); close(); });
    dialog.addEventListener('close', () => { if (!dialog.open) close({restore:false}); });
    document.addEventListener?.('keydown', event => {
      if (event.defaultPrevented || event.key !== 'Escape' || !dialog.open) return;
      if (['settings-dialog', 'workbench-directory-dialog', 'workbench-management-dialog'].some(id => $(id)?.open)) return;
      event.preventDefault();
      close();
    });
    select.onchange = () => {
      sync();
      if (!live() || view.member === select.value || !Array.from(select.options).some(item => item.value === select.value)) return;
      view.member = select.value; view.hasPage = false; revision++;
      queued = before = next = desiredCursor = null;
      newerCursors.length = 0;
      stale = unread = false;
      const chosenOption = Array.from(select.options).find(item => item.value === select.value);
      if (titleEl && chosenOption) titleEl.textContent = chosenOption.textContent || '成员子会话';
      if (stateBadge) stateBadge.hidden = true;
      runsExpanded = false; toolsExpanded = false; lastDto = null;
      const runsDrawer = $('team-observer-runs-drawer'); if (runsDrawer) runsDrawer.open = false;
      const toolsDrawer = $('team-observer-tools-drawer'); if (toolsDrawer) toolsDrawer.open = false;
      clearRows(); status.textContent = '正在读取子会话…';
      onStateChange?.(select.value);
      delay('select', SELECT_DELAY, () => load(null));
      controls();
    };
    older.onclick = () => { if (!busy() && next) return load(next); };
    newer.onclick = () => { if (!busy() && newerCursors.length) return load(newerCursors.at(-1)); };
    latest.onclick = () => { if (!busy() && (before !== null || desiredCursor !== null)) return load(null); };
    refresh.onclick = () => { if (!busy()) return load(desiredCursor); };
  }
  return {open, close, sync, noteActivity, reconnect, activeMember: () => (dialog?.open && view ? view.member : null), canOpen: member => supported() && eligible(member)};
}
