// Team observation and explicit session-mode selection. All state comes from Core RPC.
import {el,clipped} from '../renderers/safe.mjs';
import {formatLocalTime} from '../time.mjs';
import {$,status} from './dom.mjs';
import {createTeamObserver,TEAM_MEMBER_OBSERVE} from './team-observer.mjs';
import {current as stateContextCurrent,sessionSettingBlock,LIVE_SESSION_SETTINGS,teamSupported} from '../state.mjs';
import {humanizeError} from '../rpc.mjs';

const TEAM_MODE_SET = 'team.mode.set';
const TEAM_COMPLETION_LIST = 'team.completion.list';
const COMPLETION_LIMIT = 50;
const COMPLETION_STATUSES = ['completed', 'failed', 'stopped', 'orphaned'];
const MEMBER_ACTIVITY_STATES = ['idle', 'busy', 'stopped'];
const ASSIGNMENT_MODES = ['auto', 'manual'];
export const TEAM_MEMBER_TOOLS_CAPABILITY = 'team.member.tools';
export const TEAM_MEMBER_KB_PROPOSAL_CAPABILITY = 'team.member.kb_proposal';
export const TEAM_TASK_REDISPATCH_CAPABILITY = 'team.task.redispatch';
export const TEAM_MESSAGE_WAKE_CAPABILITY = 'team.message.wake';
export const TEAM_COMPLETION_WAKE_CAPABILITY = 'team.completion.wake';
export const TEAM_MANUAL_COMPLETION_WAKE_CAPABILITY = 'team.manual_completion.wake';
export const TEAM_TASK_INVOKE_CAPABILITY = 'team.member.task_invoke';
const RECENT_TOOLS_LIMIT = 20;
function text(value, fallback = '') { return typeof value === 'string' ? value : value === undefined || value === null ? fallback : String(value); }
function list(value) { return Array.isArray(value) ? value : []; }
function plain(value) { return !!value && typeof value === 'object' && !Array.isArray(value); }
function shortId(value) { const v = text(value); return v.length > 8 ? v.slice(0, 8) : v; }
function json(value) { try { return JSON.stringify(value ?? null, null, 2); } catch { return 'null'; } }
function statusLabel(value) {
  return ({pending: '待处理', in_progress: '进行中', completed: '已完成', blocked: '阻塞', cancelled: '取消',
    done: '完成', active: '活跃', stopped: '已停止', idle: '空闲', busy: '忙碌',
    leader: '负责人', member: '成员'})[value] ?? text(value, '未知');
}
function sourceLabel(source) { return source === 'explicit' ? '显式' : source === 'detected' ? '检测' : source; }

export function teamToolsEnabled(state, data) {
  return state?.capabilities?.has?.(TEAM_MEMBER_TOOLS_CAPABILITY) === true
    && data?.capabilities?.tools === true;
}

export function teamMemberKbProposalStatus(state, data) {
  const systemCap = state?.capabilities?.has?.(TEAM_MEMBER_KB_PROPOSAL_CAPABILITY) === true;
  const teamCap = data?.capabilities?.kb_proposal === true;
  if (systemCap && teamCap) return 'ready';
  if (!systemCap && !teamCap) return 'legacy';
  return 'mismatch';
}
export function teamMemberKbProposalEnabled(state, data) {
  return teamToolsEnabled(state, data) && teamMemberKbProposalStatus(state, data) === 'ready';
}

export function taskRedispatchSupported(state) {
  return state?.capabilities?.has?.(TEAM_TASK_REDISPATCH_CAPABILITY) === true;
}

export function teamCompletionWakeStatus(state, data) {
  const systemCap = state?.capabilities?.has?.(TEAM_COMPLETION_WAKE_CAPABILITY) === true;
  const teamCap = data?.capabilities?.completion_wake === true;
  if (systemCap && teamCap) return 'ready';
  if (!systemCap && !teamCap) return 'legacy';
  return 'mismatch';
}
export function teamCompletionWakeSupported(state, data) {
  return teamCompletionWakeStatus(state, data) === 'ready';
}

export function teamManualCompletionWakeStatus(state, data) {
  const systemCap = state?.capabilities?.has?.(TEAM_MANUAL_COMPLETION_WAKE_CAPABILITY) === true;
  const teamCap = data?.capabilities?.manual_completion_wake === true;
  if (systemCap && teamCap) return 'ready';
  if (!systemCap && !teamCap) return 'legacy';
  return 'mismatch';
}
export function teamManualCompletionWakeSupported(state, data) {
  return teamManualCompletionWakeStatus(state, data) === 'ready';
}

export function canonicalTaskInput(subject, description) {
  if (typeof subject !== 'string' || typeof description !== 'string') return null;
  return description === '' ? subject : subject + '\n\n' + description;
}
export function teamTaskInvokeStatus(state, data) {
  const systemCap = state?.capabilities?.has?.(TEAM_TASK_INVOKE_CAPABILITY) === true;
  const teamCap = data?.capabilities?.task_invoke === true;
  if (systemCap && teamCap) return 'ready';
  if (!systemCap && !teamCap) return 'legacy';
  return 'mismatch';
}
export function teamTaskInvokeSupported(state, data) {
  return teamTaskInvokeStatus(state, data) === 'ready';
}

export function teamMessageWakeStatus(state, data) {
  const systemCap = state?.capabilities?.has?.(TEAM_MESSAGE_WAKE_CAPABILITY) === true;
  const teamCap = data?.capabilities?.message_wake === true;
  if (systemCap && teamCap) return 'ready';
  if (!systemCap && !teamCap) return 'legacy';
  return 'mismatch';
}
export function teamMessageWakeSupported(state, data) {
  return teamMessageWakeStatus(state, data) === 'ready';
}

export function createTeamView(state, {rpc, onStatus = (value, kind) => status('settings-team-status', value, kind), onUnauthorized, onObservationPage, onMembersLoaded, clock = globalThis} = {}) {
  let data = null, messages = [], messagesError = '', loaded = false, busy = null, sequence = 0, sessionId = null;
  let activeAction = null, renderedReadOnly = false;
  let boardCursors = [null], historyCursors = [null], historyKey = null, nextHistoryCursor = null;
  let scope = null;
  const captureScope = () => ({epoch:state.epoch, connection:state.connectionEpoch, workspace:state.workspaceId, authenticated:state.authenticated});
  const scopeCurrent = () => scope !== null && scope.epoch === state.epoch
    && scope.connection === state.connectionEpoch && scope.workspace === state.workspaceId
    && scope.authenticated === state.authenticated;
  let activity = null, activityError = '', activityStale = false, activityEventNote = '';
  let activityTimer = null, activityReloadPending = false, activeView = false;
  let completionRows = [], completionBusy = false, completionSequence = 0, completionSessionId = null;
  let completionGeneration = 0, completionLoaded = false, completionError = '', completionStale = false;
  const capabilitySignature = () => (state.capabilities?.has?.(TEAM_COMPLETION_LIST) ? '1' : '0')
    + ':' + (state.capabilities?.has?.(TEAM_MEMBER_TOOLS_CAPABILITY) ? '1' : '0')
    + ':' + (taskRedispatchSupported(state) ? '1' : '0')
    + ':' + (state.capabilities?.has?.(TEAM_MESSAGE_WAKE_CAPABILITY) ? '1' : '0')
    + ':' + (state.capabilities?.has?.(TEAM_COMPLETION_WAKE_CAPABILITY) ? '1' : '0')
    + ':' + (state.capabilities?.has?.(TEAM_TASK_INVOKE_CAPABILITY) ? '1' : '0')
    + ':' + (state.capabilities?.has?.(TEAM_MANUAL_COMPLETION_WAKE_CAPABILITY) ? '1' : '0')
     + ':' + (state.capabilities?.has?.(TEAM_MEMBER_KB_PROPOSAL_CAPABILITY) ? '1' : '0')
    + ':' + (modeSupported() ? '1' : '0')
    + ':' + (teamSupported(state) ? '1' : '0')
    + ':' + (state.capabilities?.has(TEAM_MEMBER_OBSERVE) ? '1' : '0');
  let completionCapabilitySignature = capabilitySignature();
  const setStatus = (value, kind) => onStatus(value, kind);
  const observer = createTeamObserver(state, {rpc, onClosedStatus:setStatus, onUnauthorized, onPage:onObservationPage, clock});
  let observationEntries = false;
  const observationScope = () => scopeCurrent() && sessionId === state.session?.id;
  const observable = member => observationScope() && observer.canOpen(member);
  // Missing lifecycle metadata on old Core is not evidence of archival.
  function readOnly() {
    const revocation = state.sessionLifecycleRevocation;
    const workspaceLifecycle = state.workspaceLifecycle?.lifecycle;
    const workspaceArchived = workspaceLifecycle === 'archived'
      || (workspaceLifecycle !== 'active' && state.workbenchArchived === true);
    return workspaceArchived || ['archived', 'deleted'].includes(state.data?.metadata?.lifecycle)
      || (!!revocation && stateContextCurrent(state, revocation));
  }
  function current(request, id = sessionId) { return request === sequence && scopeCurrent() && state.authenticated && !!id && state.session?.id === id && sessionId === id; }
  // An action keeps ownership across its follow-up load (which advances sequence).
  // Session changes revoke the token, including an A -> B -> A round trip.
  function beginAction(id) {
    if (sessionId === null) { sessionId = id; scope = captureScope(); }
    activeAction = {id};
    return activeAction;
  }
  function currentAction(action) {
    return activeAction === action && scopeCurrent() && state.authenticated
      && sessionId === action.id && state.session?.id === action.id;
  }
  function finishAction(action) {
    if (!currentAction(action)) return;
    activeAction = null; busy = null; render();
    consumeActivityReload();
  }
  function clearSessionResults() {
    activeAction = null;
    boardCursors = [null]; historyCursors = [null]; historyKey = null; nextHistoryCursor = null;
    setValue('settings-team-board-key', '');
    for (const id of ['settings-team-board-history-result']) {
      setText(id, ''); setHidden(id, true);
    }
    setStatus('');
  }
  function value(id) { return text($(id)?.value); }
  function setValue(id, next) { const node = $(id); if (node) node.value = text(next); }
  function setText(id, next) { const node = $(id); if (node) node.textContent = text(next); }
  function setHidden(id, hidden) { const node = $(id); if (node) node.hidden = !!hidden; }
  function members() { return Array.isArray(data?.members) ? data.members : []; }
  function memberName(id) { const found = members().find(m => m.id === id); return found ? found.name : shortId(id); }
  function boardPagesReady() { return state.capabilities?.has?.('team.board.pages') === true; }
  function completionReadReady() { return state.capabilities?.has?.(TEAM_COMPLETION_LIST) === true; }
  function autoDispatchReady() { return data?.capabilities?.auto_dispatch === true; }
  function assignmentUiAvailable() { return completionReadReady(); }

  function toolsEnabled() { return teamToolsEnabled(state, data); }
  function kbProposalEnabled() { return teamMemberKbProposalEnabled(state, data); }
  function memberToolsLabel(enabled = toolsEnabled()) {
    if (!enabled) return '无工具';
    return kbProposalEnabled() ? 'KB 检索 + 待审核提案' : '只读工具';
  }
  function safeCounter(value) { return Number.isSafeInteger(value) && value >= 0 ? value : null; }
  function counterSummary(run) {
    const fields = [['steps_used', run?.steps_used], ['requests_used', run?.requests_used], ['tools_used', run?.tools_used]];
    const parts = [];
    for (const [label, raw] of fields) {
      const value = safeCounter(raw);
      if (value !== null) parts.push(label + '=' + value);
    }
    const active = safeCounter(run?.active_ms);
    if (active !== null) parts.push('active_ms=' + active);
    return parts.join(' · ');
  }
  function toolRow(row) {
    if (!plain(row) || typeof row.member_id !== 'string' || typeof row.run_id !== 'string'
        || typeof row.tool_name !== 'string' || !row.tool_name) return null;
    const status = typeof row.status === 'string' && row.status ? row.status : '未知';
    const effect = typeof row.effect === 'string' && row.effect ? row.effect : '未知';
    const created = typeof row.created_at === 'string' ? row.created_at : '';
    return {row, status, effect, created};
  }
  function renderActivityTools() {
    const enabled = toolsEnabled();
    const section = $('settings-team-activity-tools-section');
    const list = $('settings-team-activity-tools');
    if (section) section.hidden = !enabled;
    if (!list) return;
    list.replaceChildren();
    if (!enabled) return;
    if (activityError) {
      list.append(el(document, 'li', 'empty', 'activity 不符合合同，未渲染最近工具。'));
      return;
    }
    if (!activity) {
      list.append(el(document, 'li', 'empty', 'team.get 未提供 activity 快照；不能推断最近工具。'));
      return;
    }
    const rows = Array.isArray(activity.recent_tools) ? activity.recent_tools.slice(0, 200) : [];
    const safeRows = [];
    for (const row of rows) {
      const item = toolRow(row);
      if (!item) continue;
      safeRows.push(item);
      if (safeRows.length >= RECENT_TOOLS_LIMIT) break;
    }
    if (!safeRows.length) {
      list.append(el(document, 'li', 'empty', '暂无最近工具记录。'));
      return;
    }
    for (const item of safeRows) {
      const row = item.row;
      const li = el(document, 'li', 'card settings-team-activity-row settings-team-tool-row');
      const head = el(document, 'div', 'settings-team-activity-head');
      head.append(el(document, 'strong', '', '工具 ' + clipped(text(row.tool_name), 80)));
      head.append(el(document, 'span', 'badge', clipped(text(item.status, '未知'), 80)));
      li.append(head);
      li.append(el(document, 'p', 'hint', 'member：' + clipped(activityMemberName(row.member_id), 80) + ' · run：' + clipped(text(row.run_id), 96)
        + ' · step：' + (Number.isSafeInteger(row.step_index) ? row.step_index : '不可得')
        + ' · effect：' + clipped(text(item.effect, '未知'), 120)));
      li.append(el(document, 'p', 'hint', 'created：' + (formatLocalTime(item.created) ?? '不可得')));
      list.append(li);
    }
  }

  function identifier(value) { return typeof value === 'string' && value.length > 0 && value.length <= 256; }
  function optionalIdentifier(value) { return value === null || value === undefined || identifier(value); }
  function completionValid(row) {
    return plain(row) && identifier(row.id) && identifier(row.member_id) && identifier(row.run_id)
      && optionalIdentifier(row.task_id) && COMPLETION_STATUSES.includes(row.status)
      && typeof row.summary === 'string' && (row.summary.length <= 16384)
      && (row.error_kind === null || row.error_kind === undefined || typeof row.error_kind === 'string')
      && (row.error_code === null || row.error_code === undefined || typeof row.error_code === 'string')
      && optionalIdentifier(row.notice_input_id)
      && typeof row.created_at === 'string';
  }
  function activityValid(value) {
    if (!plain(value) || !Array.isArray(value.members) || !Array.isArray(value.active_dispatches)
        || !Array.isArray(value.active_runs) || !Array.isArray(value.recent_completions)) return false;
    if (!value.members.every(m => plain(m) && identifier(m.member_id) && typeof m.name === 'string'
        && MEMBER_ACTIVITY_STATES.includes(m.state) && optionalIdentifier(m.active_dispatch_id)
        && optionalIdentifier(m.active_run_id) && (m.lease_deadline == null || typeof m.lease_deadline === 'string'))) return false;
    if (!value.active_dispatches.every(d => plain(d) && identifier(d.id) && identifier(d.task_id)
        && identifier(d.member_id) && identifier(d.run_id) && ['dispatched','running'].includes(d.status)
        && Number.isSafeInteger(d.attempt) && d.attempt >= 1 && typeof d.process_epoch === 'string'
        && (d.lease_deadline == null || typeof d.lease_deadline === 'string')
        && typeof d.created_at === 'string')) return false;
    if (!value.active_runs.every(r => plain(r) && identifier(r.id) && identifier(r.member_id)
        && optionalIdentifier(r.task_id) && ['running'].includes(r.status) && typeof r.created_at === 'string')) return false;
    return value.recent_completions.every(completionValid);
  }
  function activityMember(memberId) {
    if (!activity || !Array.isArray(activity.members)) return null;
    return activity.members.find(m => m.member_id === memberId) || null;
  }
  function activityMemberName(memberId) {
    const state = activityMember(memberId);
    return state?.name ? state.name : memberName(memberId);
  }
  function completionStateLabel(value) {
    return ({completed:'完成',failed:'失败',stopped:'已停止',orphaned:'失联（孤儿）'})[value] ?? text(value, '未知');
  }
  function completionNoticeMeta(row) {
    if (!plain(row) || !Object.hasOwn(row, 'notice_input_id')) {
      return {id:null, text:'通知入队：不可得（旧 Core 未提供派生 notice_input_id；不推断原因；字段缺失不表示 completion 缺失）。'};
    }
    if (row.notice_input_id === null || row.notice_input_id === undefined) {
      return {id:null, text:'通知入队：NULL（未登记通知输入；不推断 manual/stopped/orphaned/旧记录等原因，也不表示 completion 缺失）。'};
    }
    return {id:row.notice_input_id, text:'通知入队登记 notice_input_id=' + text(row.notice_input_id)
      + '（仅证明通知已保存并排队；不代表已注入、已消费或服务商已执行；完整来源由 Core 的执行权限模块验证）。'};
  }
  function assignmentValueLabel(value) {
    return value === 'auto' ? 'auto' : value === 'manual' ? 'manual' : '不可识别';
  }
  function renderMembers() {
    const list = $('settings-team-members'); if (!list) return;
    list.replaceChildren();
    const leader = data?.leader;
    setText('settings-team-leader', leader ? '负责人：' + leader.name + ' · ' + leader.id : (data?.team ? '负责人：不可得' : '尚无团队；创建成员会按需建立团队并指定负责人。'));
    observationEntries = members().some(observable);
    for (const member of members()) {
      const li = el(document, 'li', 'card settings-team-member');
      const head = el(document, 'div', 'settings-team-member-head');
      const activityState = activityMember(member.id);
      head.append(el(document, 'strong', '', activityState?.name || member.name));
      head.append(el(document, 'span', 'badge', member.role === 'leader' ? '负责人' : '成员'));
      head.append(el(document, 'span', 'badge ' + (member.status === 'active' ? '' : 'is-warn'), statusLabel(member.status)));
      if (completionReadReady()) {
        const state = activityMember(member.id);
        if (state) head.append(el(document, 'span', 'badge settings-team-member-activity',
          '活动：' + statusLabel(state.state)));
        else if (activity) head.append(el(document, 'span', 'badge is-warn settings-team-member-activity', '活动：不可得'));
      }
      if (toolsEnabled()) {
        const state = activityMember(member.id);
        if (state?.tools === true) head.append(el(document, 'span', 'badge settings-team-tools', '工具循环'));
      }
      li.append(head);
      if (toolsEnabled()) {
        const counters = counterSummary(activityMember(member.id));
        if (counters) li.append(el(document, 'p', 'hint settings-team-counters', counters));
      }
      li.append(el(document, 'p', 'hint', 'id：' + member.id + ' · revision：' + member.revision));
      if (completionReadReady()) {
        const state = activityMember(member.id);
        if (state && (state.active_dispatch_id || state.active_run_id || state.lease_deadline)) {
          li.append(el(document, 'p', 'hint', '活动 dispatch：' + text(state.active_dispatch_id, '无')
            + ' · run：' + text(state.active_run_id, '无') + ' · lease：' + (formatLocalTime(state.lease_deadline) ?? '无')));
        }
      }
      if (member.context) li.append(el(document, 'p', 'settings-team-context', member.context));
      if (observable(member)) {
        const button = el(document, 'button', 'team-member-observe', '查看子会话');
        button.type = 'button'; button.dataset.memberId = member.id;
        button.setAttribute('aria-haspopup', 'dialog');
        button.setAttribute('aria-label', '查看子会话：' + member.name);
        button.onclick = () => { if (observable(member)) void observer.open(member.id, members()); };
        li.append(button);
      }
      list.append(li);
    }
  }
  function renderMessages() {
    const list = $('settings-team-messages'); if (!list) return;
    list.replaceChildren();
    if (messagesError) { list.append(el(document, 'li', 'empty', '团队消息列表读取失败：' + messagesError + '；不会自动重试，团队其他状态仍可用。')); return; }
    if (!messages.length) { list.append(el(document, 'li', 'empty', '暂无团队消息。')); return; }
    for (const message of messages.slice(-100).reverse()) {
      const li = el(document, 'li', 'card settings-team-message');
      const senderMember = message.sender_member_id ? messageMember(message.sender_member_id) : null;
      const recipientMember = message.recipient_member_id ? messageMember(message.recipient_member_id) : null;
      const leaderDirected = !!senderMember && !!recipientMember
        && senderMember.role === 'member' && recipientMember.role === 'leader';
      const workerDirected = recipientMember?.role === 'member'
        && (senderMember?.role === 'leader' || message.sender_member_id === null);
      li.setAttribute('data-message-direction', !message.recipient_member_id ? 'external'
        : leaderDirected ? 'leader-directed' : workerDirected ? 'worker-directed' : 'other');
      const route = (message.sender_member_id ? memberName(message.sender_member_id) : '操作者/外部')
        + ' → ' + (message.recipient_member_id ? memberName(message.recipient_member_id) : '团队/外部（不唤醒）');
      const head = el(document, 'p', 'hint');
      head.append(el(document, 'span', 'badge' + (leaderDirected ? ' source' : ''), leaderDirected ? '发给负责人' : workerDirected ? '发给成员' : '团队消息'));
      head.append(document.createTextNode(' ' + route + ' · ' + text(message.role) + ' · ' + (formatLocalTime(message.created_at) ?? '不可得')));
      li.append(head);
      li.append(el(document, 'p', '', message.content));
      if (message.status === 'delivered') li.append(el(document, 'p', 'hint', '已收（不代表已处理）'));
      if (message.injected_at) li.append(el(document, 'p', 'hint', '已注入：' + (formatLocalTime(message.injected_at) ?? message.injected_at)));
      if (message.consumed_by) li.append(el(document, 'p', 'hint', '消费步骤：' + message.consumed_by));
      if (message.run_id) li.append(el(document, 'p', 'hint', '成员运行：' + message.run_id));
      if (!message.recipient_member_id) {
        li.append(el(document, 'p', 'hint', '团队/外部消息：不加入负责人的输入队列，也不唤醒负责人。'));
      }
      list.append(li);
    }
  }
  function completionCard(row, cls = 'settings-team-completion') {
    const li = el(document, 'li', 'card settings-team-activity-row ' + cls);
    const head = el(document, 'div', 'settings-team-activity-head');
    head.append(el(document, 'strong', '', completionStateLabel(row.status)));
    head.append(el(document, 'span', 'badge', text(row.status)));
    li.append(head);
    li.append(el(document, 'p', 'hint', 'member：' + memberName(row.member_id) + ' · run：' + text(row.run_id)
      + ' · task：' + text(row.task_id, '无') + ' · created：' + (formatLocalTime(row.created_at) ?? '不可得')));
    const notice = completionNoticeMeta(row);
    if (notice.id) li.setAttribute('data-notice-input-id', notice.id);
    li.append(el(document, 'p', 'hint settings-team-completion-notice', notice.text));
    li.append(el(document, 'p', 'settings-team-activity-summary', clipped(text(row.summary), 2000)));
    li.append(el(document, 'p', 'hint settings-team-completion-readonly', '完成记录只读；本页不派发、不唤醒、不重试，也不把 notice_input_id 当作注入/消费/Provider 执行证明。'));
    if (row.error_kind || row.error_code) {
      li.append(el(document, 'p', 'hint', 'error kind：' + text(row.error_kind, '无') + ' · code：' + text(row.error_code, '无')));
    }
    return li;
  }
  function completionForRun(runId) {
    const rows = [...(activity?.recent_completions ?? []), ...completionRows];
    return rows.find(row => row.run_id === runId) ?? null;
  }
  function runStatusText(run) {
    if (run.status === 'failed') {
      const completion = completionForRun(run.id);
      return 'failed（provider attempt；' + (completion
        ? 'completion=' + completion.status + '，业务终态看 completion/dispatch'
        : 'completion 不可得，不能据此判业务失败') + '）';
    }
    return text(run.status) + '（provider attempt；业务终态看 completion/dispatch）';
  }
  function emptyActivity(host, message) {
    host.replaceChildren(el(document, 'li', 'empty', message));
  }
  function renderActivity() {
    const details = $('settings-team-activity-details');
    if (!details) return;
    const ready = completionReadReady() || toolsEnabled();
    details.hidden = !ready;
    if (!ready) return;
    setText('settings-team-activity-note', '只读：team.get.activity 快照 + team.completion.list（' + COMPLETION_LIMIT
      + ' 条上限）。auto_dispatch=' + (autoDispatchReady() ? 'true' : 'false')
      + (autoDispatchReady() ? '；auto 是否执行由 Core coordinator 决定。' : '；runtime/coordinator 不可用，历史/活动仍可读，但不会立即自动执行。'));
    const activityStatus = activityError ? 'team.get.activity 缺失或不符合合同；自动活动子区已隐藏，基础团队页仍可用。'
      : activity ? 'team.get.activity 快照已读取。' : 'team.get 未提供 activity 快照；自动活动区不可得，completion 仍可独立读取。';
    setText('settings-team-activity-status', activityStatus);
    const event = $('settings-team-activity-event');
    if (event) { event.hidden = !activityEventNote; event.textContent = activityEventNote; }
    const skipSection = $('settings-team-dispatch-skips');
    const skipList = $('settings-team-dispatch-skip-list');
    if (skipSection && skipList) {
      const rows = !activityError && Array.isArray(activity?.recent_dispatch_skips)
        ? activity.recent_dispatch_skips.slice(0, 32).filter(row => plain(row)
          && identifier(row.task_id) && identifier(row.member_id) && typeof row.reason === 'string') : [];
      skipSection.hidden = rows.length === 0;
      skipList.replaceChildren(...rows.map(row => el(document, 'li', 'card',
        '任务 ' + row.task_id + ' · 成员 ' + memberName(row.member_id) + ' · ' + clipped(row.reason, 160))));
    }
    const dispatches = $('settings-team-activity-dispatches');
    const runs = $('settings-team-activity-runs');
    const recent = $('settings-team-activity-completions');
    if (activityError || !activity) {
      if (dispatches) emptyActivity(dispatches, activityError ? 'activity 不符合合同，未渲染。' : 'activity 不可得。');
      if (runs) emptyActivity(runs, activityError ? 'activity 不符合合同，未渲染。' : 'activity 不可得。');
      if (recent) emptyActivity(recent, activityError ? 'activity 不符合合同，未渲染。' : 'activity 不可得。');
    } else {
      if (dispatches) {
        dispatches.replaceChildren();
        if (!activity.active_dispatches.length) dispatches.append(el(document, 'li', 'empty', '当前无活动 dispatch。'));
        for (const dispatch of activity.active_dispatches) {
          const li = el(document, 'li', 'card settings-team-activity-row settings-team-activity-dispatch');
          const head = el(document, 'div', 'settings-team-activity-head');
          head.append(el(document, 'strong', '', 'dispatch ' + text(dispatch.status)));
          head.append(el(document, 'span', 'badge', 'attempt ' + text(dispatch.attempt)));
          li.append(head);
          li.append(el(document, 'p', 'hint', 'id：' + text(dispatch.id) + ' · task：' + text(dispatch.task_id)
            + ' · member：' + memberName(dispatch.member_id) + ' · run：' + text(dispatch.run_id)));
          li.append(el(document, 'p', 'hint', 'process_epoch：' + text(dispatch.process_epoch) + ' · lease：'
            + (formatLocalTime(dispatch.lease_deadline) ?? '无') + ' · created：' + (formatLocalTime(dispatch.created_at) ?? '不可得')));
          dispatches.append(li);
        }
      }
      if (runs) {
        runs.replaceChildren();
        if (!activity.active_runs.length) runs.append(el(document, 'li', 'empty', '当前无活动 run。'));
        for (const run of activity.active_runs) {
          const li = el(document, 'li', 'card settings-team-activity-row settings-team-activity-run');
          const head = el(document, 'div', 'settings-team-activity-head');
          head.append(el(document, 'strong', '', 'run ' + runStatusText(run)));
          if (toolsEnabled() && run.tools === true) head.append(el(document, 'span', 'badge settings-team-tools', '工具循环'));
          li.append(head);
          li.append(el(document, 'p', 'hint', 'id：' + text(run.id) + ' · member：' + memberName(run.member_id)
            + ' · task：' + text(run.task_id, '无') + ' · created：' + (formatLocalTime(run.created_at) ?? '不可得')));
          const counters = toolsEnabled() ? counterSummary(run) : '';
          if (counters) li.append(el(document, 'p', 'hint settings-team-counters', counters));
          runs.append(li);
        }
      }
      if (recent) {
        recent.replaceChildren();
        if (!activity.recent_completions.length) recent.append(el(document, 'li', 'empty', '暂无 recent completion。'));
        for (const row of activity.recent_completions) recent.append(completionCard(row));
      }
    }
    setText('settings-team-completion-meta', 'team.completion.list 只读；固定 limit=' + COMPLETION_LIMIT + '，无分页/轮询。');
    const completionStatus = $('settings-team-completion-status');
    const list = $('settings-team-completion-list');
    if (completionStatus) {
      completionStatus.textContent = completionBusy
        ? '正在只读读取 team.completion.list… 不写、不重试。'
        : completionError
        ? completionError + (completionRows.length ? '；保留上次成功数据，可能过期；不会自动重试。' : '；不会自动重试。')
        : completionLoaded
          ? '已读取 ' + completionRows.length + ' 条完成记录（只读，最多 ' + COMPLETION_LIMIT + ' 条）。'
            + (completionStale ? '可能已有新记录，点击刷新。' : '')
          : '尚未读取完整完成记录；点击按钮按当前会话只读读取。';
      completionStatus.className = 'status' + (completionError ? ' is-error' : completionLoaded ? ' is-ok' : '');
    }
    if (list) {
      list.replaceChildren();
      if (completionError) {
        if (completionRows.length) {
          for (const row of completionRows) list.append(completionCard(row, 'settings-team-completion is-stale'));
        } else list.append(el(document, 'li', 'empty', 'completion 读取失败；没有本地猜测或自动重试。'));
      } else if (!completionLoaded) {
        list.append(el(document, 'li', 'empty', '尚未读取完整完成记录。'));
      } else if (!completionRows.length) {
        list.append(el(document, 'li', 'empty', '当前没有持久 completion；读取成功不代表 auto 可用。'));
      } else {
        for (const row of completionRows) list.append(completionCard(row));
      }
    }
    const activityRefresh = $('settings-team-activity-refresh');
    if (activityRefresh) activityRefresh.disabled = !!busy;
    const completionRefresh = $('settings-team-completion-refresh');
    if (completionRefresh) { completionRefresh.hidden = !completionReadReady(); completionRefresh.disabled = !!completionBusy || !completionReadReady(); }
    renderActivityTools();
  }
  function renderTasks() {
    const list = $('settings-team-tasks'); if (!list) return;
    const tasks = Array.isArray(data?.tasks) ? data.tasks : [];
    list.replaceChildren();
    if (!tasks.length) list.append(el(document, 'li', 'empty', '暂无团队任务。'));
    for (const task of tasks) {
      const li = el(document, 'li', 'card settings-team-task');
      li.dataset.taskId = task.id;
      const head = el(document, 'div', 'settings-team-task-head');
      head.append(el(document, 'strong', '', task.subject));
      head.append(el(document, 'span', 'badge', statusLabel(task.status)));
      head.append(el(document, 'span', 'badge', 'priority ' + text(task.priority, '0')));
      if (assignmentUiAvailable() && own(task, 'assignment_mode')) {
        const mode = text(task.assignment_mode);
        if (ASSIGNMENT_MODES.includes(mode)) {
          head.append(el(document, 'span', 'badge settings-team-task-assignment', 'assignment ' + mode));
        } else {
          head.append(el(document, 'span', 'badge is-warn settings-team-task-assignment', 'assignment_mode 不可识别'));
        }
      }
      if (toolsEnabled() && task.tools === true) {
        head.append(el(document, 'span', 'badge settings-team-task-tools', '成员 ' + memberToolsLabel()));
      }
      li.append(head);
      li.append(el(document, 'p', 'hint', 'id：' + task.id + ' · revision：' + task.revision + ' · owner：' + (task.owner_member_id ? memberName(task.owner_member_id) : '未指定')));
      if (assignmentUiAvailable() && own(task, 'assignment_mode') && task.assignment_mode === 'auto' && !autoDispatchReady()) {
        li.append(el(document, 'p', 'hint is-warn', 'auto 资格已保存，但当前 Core auto_dispatch=false（runtime/coordinator 未就绪），不会立即执行。'));
      }
      if (task.description) li.append(el(document, 'p', 'settings-team-task-description', task.description));
      if (Array.isArray(task.blocked_by) && task.blocked_by.length) li.append(el(document, 'p', 'hint', 'blocked_by：' + task.blocked_by.join(', ')));
      if (Array.isArray(task.write_scopes) && task.write_scopes.length) li.append(el(document, 'p', 'hint', 'write_scopes：' + task.write_scopes.join(', ')));
      list.append(li);
    }
  }
  function renderBoard() {
    const list = $('settings-team-board'); if (!list) return;
    list.replaceChildren();
    const entries = Array.isArray(data?.board?.entries) ? data.board.entries : [];
    const locks = Array.isArray(data?.board?.locks) ? data.board.locks : [];
    const nextKey = data?.board?.next_key;
    if (!entries.length && !locks.length && nextKey !== '') list.append(el(document, 'li', 'empty', '黑板为空。'));
    for (const entry of entries) {
      const li = el(document, 'li', 'card settings-team-board-entry');
      li.append(el(document, 'strong', '', entry.key));
      li.append(el(document, 'p', 'hint', 'revision ' + entry.revision + ' · ' + (formatLocalTime(entry.updated_at) ?? '不可得')));
      if (entry.text) li.append(el(document, 'p', '', entry.text));
      if (entry.relative_link) li.append(el(document, 'p', 'hint', 'link：' + entry.relative_link));
      list.append(li);
    }
    for (const lock of locks) {
      const li = el(document, 'li', 'card settings-team-board-lock');
      li.append(el(document, 'strong', '', '锁：' + lock.key));
      li.append(el(document, 'p', 'hint', 'owner：' + (lock.owner_member_id ? memberName(lock.owner_member_id) : '未指定') + ' · 到期：' + (formatLocalTime(lock.expires_at) ?? '不可得')));
      list.append(li);
    }
    if ((boardCursors.length > 1 || typeof nextKey === 'string') && state.capabilities?.has?.('team.board.list')) {
      const row = el(document, 'li', 'actions');
      if (boardCursors.length > 1) row.append(pageButton('settings-team-board-previous','上一页条目与锁', () => boardPage(true)));
      if (typeof nextKey === 'string') row.append(pageButton('settings-team-board-next', nextKey === '' ? '查看黑板第一页' : '下一页条目与锁', () => boardPage(false)));
      list.append(row);
    }
  }
  function pageButton(id, label, action) {
    const button = el(document, 'button', '', label);
    button.id = id; button.type = 'button'; button.disabled = !!busy;
    button.onclick = () => void action();
    return button;
  }
  function own(object, key) { return plain(object) && Object.hasOwn(object, key); }
  function renderMetrics() {
    if (!data) {
      setText('session-team-metrics', busy === 'load' ? '正在读取团队…' : '尚未读取团队');
      return;
    }
    const tasks = list(data.tasks);
    const activeMembers = members().filter(member => member.role === 'member' && member.status === 'active').length;
    const completedTasks = tasks.filter(task => task?.status === 'completed').length;
    const taskWork = tasks.filter(task => task?.status === 'in_progress').length;
    const snapshot = completionReadReady() || toolsEnabled() ? activity : null;
    const recent = snapshot?.recent_completions ?? (completionLoaded ? completionRows : null);
    setText('session-team-metrics', '在用成员 ' + activeMembers
      + ' · 任务 ' + tasks.length + '（进行中 ' + taskWork + '，已完成 ' + completedTasks + '）'
      + ' · 正在运行 ' + (snapshot ? snapshot.active_runs.length : '—')
      + ' · 最近执行结果 ' + (recent ? recent.length + ' 条' : '—')
      + (activityStale || (!snapshot && completionStale) ? '（数据待刷新）' : ''));
  }
  function modeSupported() { return state.capabilities?.has?.(TEAM_MODE_SET) === true; }
  function modeKnown() { return modeSupported() && typeof data?.enabled === 'boolean' && data.session_id === state.session?.id && scopeCurrent(); }
  function modeBlock() { return sessionSettingBlock(state, TEAM_MODE_SET) ?? (readOnly() ? 'inactive' : null); }
  function renderMode() {
    const node = $('settings-team-mode');
    if (!node) return;
    const known = modeKnown(), block = modeBlock();
    setHidden('settings-team-mode-field', !modeSupported());
    node.checked = known && data.enabled;
    node.indeterminate = modeSupported() && !known;
    node.disabled = !known || !!busy || !!block;
    const note = block === 'legacy_active' ? '运行期间不能切换团队模式，请等待本次运行结束。'
      : block === 'loading' ? '正在读取会话状态。'
      : block === 'inactive' || block === 'workspace' ? '当前会话或工作区不可写。'
      : block === 'busy' ? '会话尚不可切换团队模式，请等待操作完成或检查服务状态。'
      : !block && state.data?.active_run_id ? '从下一个推理步骤更新团队工具，已冻结的请求不变。' : '';
    setText('settings-team-mode-note', note);
    setHidden('settings-team-mode-note', !modeSupported() || !note);
  }
  async function changeMode() {
    const node = $('settings-team-mode');
    if (!node || !modeKnown() || busy || modeBlock()) { renderMode(); return; }
    const id = state.session.id, enabled = node.checked, live = state.capabilities.has(LIVE_SESSION_SETTINGS);
    if (data.enabled === enabled) return;
    const action = beginAction(id);
    busy = 'mode'; renderMode();
    let failure = '', noticeQueued = false;
    try {
      const saved = await rpc.call(TEAM_MODE_SET, {session_id: id, enabled});
      if (!currentAction(action)) return;
      if (!plain(saved) || saved.session_id !== id || saved.enabled !== enabled) throw new Error('团队模式回包不符合当前会话');
      data = {...data, enabled: saved.enabled};
      noticeQueued = saved.notice_queued === true;
    } catch (error) {
      if (!currentAction(action)) return;
      const code = error?.data?.code;
      failure = code === 'team_tools_protected_continuation'
        ? '供应商已锁定此会话的工具清单。开关未更改；请新建会话后切换。'
        : code === 'team_mode_busy' ? (live ? '当前会话正在处理控制或管理请求，请等待结束后再切换。'
          : '当前会话正在运行或处理控制请求，请等待结束后再切换。')
        : humanizeError(error).slice(0, 500);
      data = {...data, enabled: undefined};
    }
    if (!currentAction(action)) return;
    busy = null;
    const read = await load({preserveStatus:true});
    if (!currentAction(action)) return;
    const savedMessage = '团队模式已保存。'
      + (live ? '从下一个推理步骤更新团队工具，已冻结的请求不变。' : '关闭不会停止已有成员。')
      + (noticeQueued ? '工具变化已记录，将随下一次新建的主模型请求发送。' : '');
    setStatus(failure ? '设置团队模式失败：' + failure
      : savedMessage + (read ? '' : '团队快照刷新失败。'), failure || !read ? 'is-error' : 'is-ok');
    finishAction(action);
  }
  function capabilityFact(value) { return typeof value === 'boolean' ? (value ? '是' : '否') : '不可得'; }
  function renderCapabilities() {
    const caps = data?.capabilities;
    if (!caps) { setText('settings-team-capabilities', '团队状态尚未读取。'); return; }
    const toolLoop = toolsEnabled();
    const proposalStatus = teamMemberKbProposalStatus(state, data);
    const completionWakeStatus = teamCompletionWakeStatus(state, data);
    const systemCompletionWake = state.capabilities?.has?.(TEAM_COMPLETION_WAKE_CAPABILITY) === true;
    setText('settings-team-capabilities',
      'Core 声明：单轮 ' + capabilityFact(caps.single_turn) + ' · 工具 ' + capabilityFact(caps.tools)
      + (caps.tools === true ? (toolLoop ? '（仅展示运行记录）' : '（前端能力门未同时满足，不声明可用）') : '')
      + ' · KB 待审核提案 ' + (proposalStatus === 'ready' && toolLoop ? '是（仅 pending_review；active 知识不变；无成员审批工具）' : proposalStatus === 'mismatch' ? '能力状态不一致（不声称可创建提案）' : toolLoop ? '否（保留只读 KB 工具，不声称可创建提案）' : '否（工具未就绪；不声称可创建提案）')
      + ' · 自动派发 ' + capabilityFact(caps.auto_dispatch) + ' · await ' + capabilityFact(caps.await)
      + ' · 自动唤醒 ' + capabilityFact(caps.auto_wake)
      + '（通用 auto_wake；完成通知是独立窄 v1，不改变该语义）'
      + ' · 完成通知唤醒 ' + (completionWakeStatus === 'ready' ? '是' : completionWakeStatus === 'mismatch' ? '能力状态不一致' : '否')
      + (completionWakeStatus === 'ready'
        ? '（仅自动派发的 completed/failed 终态通知；不保证 runtime 激活或立即执行，也不保证 Provider 执行；与通用 auto_wake 独立）'
        : completionWakeStatus === 'mismatch'
          ? '（system.info=' + capabilityFact(systemCompletionWake) + ' · team.get=' + capabilityFact(caps.completion_wake)
            + '；不声称完成通知唤醒）'
          : '（旧 Core/未声明；不声称完成通知唤醒）')
      + '。本页仅供观察。');
  }
  function render() {
    renderedReadOnly = readOnly();
    renderMetrics();
    const id = state.session?.id ?? null;
    setText('settings-team-session', id ? '会话：' + id + (renderedReadOnly ? ' · 只读' : '') : '尚未选择会话；选择会话后才能读取团队。');
    renderMode(); renderMembers(); renderMessages(); renderTasks(); renderActivity(); renderBoard();
    renderCapabilities();
    const historyPages = $('settings-team-board-history-pages');
    if (historyPages) {
      historyPages.replaceChildren();
      if (historyCursors.length > 1) historyPages.append(pageButton('settings-team-board-history-previous', '上一页历史', () => boardHistory(true)));
    }
    setText('settings-team-board-history', nextHistoryCursor !== null && historyKey === value('settings-team-board-key').trim() ? '下一页历史' : '查看历史');
    for (const buttonId of ['settings-team-board-history', 'settings-team-refresh']) {
      const button = $(buttonId); if (button) button.disabled = !id || !!busy || (buttonId === 'settings-team-board-history' && !state.capabilities?.has?.('team.board.history'));
    }
  }
  function apply(view) {
    // Personal tasks are read exclusively via session.plan.get, not the team snapshot.
    const {plan, ...team} = view;
    data = team;
    boardCursors = [null];
    loaded = true;
    render();
  }
  function scheduleActivityReload() {
    if (activityTimer !== null) return;
    activityTimer = clock.setTimeout(() => {
      activityTimer = null;
      if (!state.authenticated || (!completionReadReady() && !toolsEnabled() && !modeSupported()) || !activeView || !state.session?.id) return;
      if (state.session.id !== sessionId || !scopeCurrent()) return;
      if (busy) { activityReloadPending = true; return; }
      void load({preserveStatus:true});
    }, 150);
  }
  function consumeActivityReload() {
    if (!activityReloadPending) return;
    activityReloadPending = false;
    if (activeView && activityStale) scheduleActivityReload();
  }
  function clearActivityRuntime() {
    if (activityTimer !== null) clock.clearTimeout(activityTimer);
    activityTimer = null; activityReloadPending = false; activityStale = false; activityEventNote = '';
  }
  function noteActivity(payload, {active = activeView} = {}) {
    // An open member view has its own scoped, bounded reconciliation. It
    // must not depend on the parent activity panel or completion capability.
    const observed = observer.noteActivity(payload);
    if ((!completionReadReady() && !toolsEnabled() && !modeSupported()) || !plain(payload) || !state.authenticated) return observed;
    if (payload.session_id !== state.session?.id || payload.session_id !== sessionId || !scopeCurrent()) return observed;
    if (!['dispatch','dispatch_skip','run','completion','tool','recovery_required','member','mode','message'].includes(payload.kind)) return observed;
    activityStale = true;
    completionGeneration++;
    if (completionLoaded || completionBusy) completionStale = true;
    const toolDetail = payload.kind === 'tool'
      ? '，tool=' + clipped(text(payload.tool_name, '无'), 80) + '，run=' + shortId(payload.run_id)
        + '，step=' + (Number.isSafeInteger(payload.step_index) ? payload.step_index : '不可得')
      : '';
    activityEventNote = '最近收到 team.activity（kind=' + text(payload.kind) + '，status=' + text(payload.status, '无')
      + toolDetail + '）；仅作失效通知，已请求只读刷新；不把事件内容当业务真源。';
    if (busy) activityReloadPending = true;
    else if (active) scheduleActivityReload();
    renderMetrics(); renderActivity();
    return true;
  }
  function completionCurrent(request, id) {
    return request === completionSequence && scopeCurrent() && state.authenticated && sessionId === id && state.session?.id === id;
  }
  async function loadCompletion() {
    const id = state.session?.id;
    if (!completionReadReady()) { setStatus('当前 Core 未声明 team.completion.list；不读取或猜测完成历史。', 'is-error'); return false; }
    if (!id || completionBusy) return false;
    if (sessionId === null) { sessionId = id; scope = captureScope(); }
    const request = ++completionSequence, generation = completionGeneration;
    completionSessionId = id; completionBusy = true; completionError = ''; renderActivity();
    try {
      const result = await rpc.call('team.completion.list', {session_id:id, limit:COMPLETION_LIMIT});
      if (!completionCurrent(request, id)) return false;
      const rows = Array.isArray(result) ? result : null;
      if (!rows || !rows.every(completionValid)) {
        completionError = 'team.completion.list 响应不符合合同（数组/行校验失败）；未替换当前完成列表，不自动重试。';
        completionStale = completionLoaded || completionGeneration !== generation;
        setStatus(completionError, 'is-error');
        return false;
      }
      completionRows = rows; completionLoaded = true; completionError = ''; completionStale = completionGeneration !== generation;
      setStatus('已读取 ' + rows.length + ' 条 completion（只读；不会派发/唤醒/完成任务）。', 'is-ok');
      return true;
    } catch (error) {
      if (!completionCurrent(request, id)) return false;
      completionError = humanizeError(error).slice(0, 500);
      completionStale = completionLoaded || completionGeneration !== generation;
      setStatus(completionError + '；保留上次成功 completion 数据（若有），不自动重试。', 'is-error');
      return false;
    } finally {
      if (completionCurrent(request, id)) { completionBusy = false; renderMetrics(); renderActivity(); }
    }
  }
  async function load({preserveStatus = false} = {}) {
    const id = state.session?.id;
    if (!teamSupported(state)) { setStatus('服务端未声明完整团队能力。', 'is-error'); return false; }
    if (!id) { setStatus('请先选择会话，再读取团队。', 'is-error'); return false; }
    if (busy) return false;
    if (sessionId === null) { sessionId = id; scope = captureScope(); }
    // An event received after this read starts may require one follow-up read.
    if (!activeAction) activityReloadPending = false;
    busy = 'load'; render();
    if (!preserveStatus) setStatus('正在读取团队状态… 不会自动重试');
    const request = ++sequence;
    try {
      const view = await rpc.call('team.get', boardPagesReady() ? {session_id:id, board_window:true} : {session_id:id});
      if (!current(request, id)) return false;
      if (!plain(view) || view.session_id !== id) throw new Error('team.get 响应的 session_id 与请求不一致');
      let nextActivity = null, nextActivityError = '';
      if (own(view, 'activity')) {
        if (activityValid(view.activity)) nextActivity = view.activity;
        else nextActivityError = 'team.get.activity 不符合合同';
      }
      activity = nextActivity; activityError = nextActivityError;
      activityStale = activityReloadPending;
      apply(view);
      onMembersLoaded?.();
      let list = [], listError = '';
      if (state.capabilities?.has?.('team.message.list')) try {
        const result = await rpc.call('team.message.list', {session_id: id, limit: 100});
        list = Array.isArray(result) ? result : (Array.isArray(result?.messages) ? result.messages : []);
      } catch (error) { list = []; listError = humanizeError(error).slice(0, 500); }
      if (!current(request, id)) return false;
      messages = list; messagesError = listError;
      renderMessages();
      if (!preserveStatus || listError) {
        setStatus(listError
          ? '团队已读取；团队消息列表读取失败：' + listError + '；不会自动重试，其他面板仍可用。'
          : '已读取团队；团队任务与黑板为持久状态。', listError ? 'is-error' : 'is-ok');
      }
      return true;
    } catch (error) {
      if (current(request, id)) setStatus(humanizeError(error).slice(0, 700) + '；没有自动重试。', 'is-error');
      return false;
    } finally {
      if (current(request, id)) {
        busy = null; render();
        consumeActivityReload();
      }
    }
  }
  async function refresh() { return load(); }
  function messageMember(id) {
    return members().find(member => member.id === id) ?? null;
  }
  async function boardPage(previous) {
    const id = state.session?.id;
    const cursor = previous ? boardCursors.at(-2) : data?.board?.next_key;
    if (!id || busy || (previous ? boardCursors.length < 2 : typeof cursor !== 'string')) return;
    const params = {session_id:id};
    if (cursor !== null || boardPagesReady()) params.after_key = cursor ?? '';
    const action = beginAction(id);
    busy = 'board'; render();
    try {
      const board = await rpc.call('team.board.list', params);
      if (!currentAction(action)) return;
      if (previous) boardCursors.pop(); else if (cursor !== '') boardCursors.push(cursor);
      data = {...data, board};
      setStatus('已读取黑板。', 'is-ok');
    } catch (error) { if (currentAction(action)) setStatus(humanizeError(error).slice(0,700), 'is-error'); }
    finally { finishAction(action); }
  }
  async function boardHistory(previous = false) {
    const id = state.session?.id, key = value('settings-team-board-key').trim();
    if (!id || busy || !state.capabilities?.has?.('team.board.history')) return;
    if (!key) { setStatus('查看黑板历史需要 key。', 'is-error'); return; }
    const trail = historyCursors;
    if (previous && (key !== historyKey || trail.length < 2)) return;
    const cursor = previous ? trail.at(-2) : key === historyKey ? nextHistoryCursor : null;
    const params = {session_id:id, key};
    if (cursor !== null || boardPagesReady()) params.after_revision = cursor?.revision ?? 0;
    if (cursor?.id) params.after_id = cursor.id;
    const action = beginAction(id);
    busy = 'board'; render(); setStatus('正在读取黑板历史…');
    try {
      const result = await rpc.call('team.board.history', params);
      if (!currentAction(action) || historyCursors !== trail || key !== value('settings-team-board-key').trim()) return;
      if (previous) trail.pop(); else if (cursor !== null) trail.push(cursor); else historyCursors = [null];
      historyKey = key; nextHistoryCursor = result?.next_revision == null ? null : {revision:result.next_revision,id:result.next_id};
      const out = $('settings-team-board-history-result');
      if (out) { out.hidden = false; out.textContent = json(Array.isArray(result) ? result : result.revisions); }
      setStatus('已读取黑板历史。', 'is-ok');
    } catch (error) { if (currentAction(action) && historyCursors === trail) setStatus(humanizeError(error).slice(0,700), 'is-error'); }
    finally { finishAction(action); }
  }
  function syncSession(active = false) {
    observer.sync();
    const id = state.session?.id ?? null;
    const signature = capabilitySignature();
    const opening = !!active && !activeView;
    activeView = !!active;
    const changed = id !== sessionId || !scopeCurrent();
    const capabilityChanged = signature !== completionCapabilitySignature;
    if (!changed && !capabilityChanged) {
      if (renderedReadOnly !== readOnly() || observationEntries !== members().some(observable)) render();
      else renderMode();
      if (opening && id && teamSupported(state) && !loaded && !busy) void load();
      else if (opening && activityStale) {
        if (busy) activityReloadPending = true;
        else scheduleActivityReload();
      }
      return false;
    }
    sequence++; sessionId = id; scope = captureScope(); data = null; messages = []; messagesError = ''; loaded = false; busy = null;
    clearSessionResults();
    clearActivityRuntime();
    activity = null; activityError = '';
    completionSequence++; completionRows = []; completionBusy = false; completionSessionId = null;
    completionLoaded = false; completionError = ''; completionStale = false;
    completionCapabilitySignature = signature;
    render();
    if (id && active && teamSupported(state)) void load();
    return changed;
  }
  function clear() {
    observer.close({restore:false});
    sequence++; completionSequence++; data = null; messages = []; messagesError = ''; loaded = false; busy = null; sessionId = null;
    clearSessionResults();
    scope = null;
    activeView = false;
    clearActivityRuntime();
    activity = null; activityError = '';
    completionRows = []; completionBusy = false; completionSessionId = null;
    completionLoaded = false; completionError = ''; completionStale = false;
    render();
  }
  $('settings-team-activity-refresh') && ($('settings-team-activity-refresh').onclick = () => void load());
  $('settings-team-completion-refresh') && ($('settings-team-completion-refresh').onclick = () => void loadCompletion());
  $('settings-team-refresh') && ($('settings-team-refresh').onclick = () => void refresh());
  if ($('settings-team-mode')) $('settings-team-mode').onchange = () => void changeMode();
  if ($('settings-team-board-key')) $('settings-team-board-key').oninput = () => {
    historyCursors = [null]; historyKey = null; nextHistoryCursor = null;
    setHidden('settings-team-board-history-result', true); render();
  };
  $('settings-team-board-history') && ($('settings-team-board-history').onclick = () => void boardHistory());
  function openObservation(member, before) {
    if (!members().some(item => item.id === member && observable(item))) return false;
    void observer.open(member, members(), before);
    return true;
  }
  return {render, load, refresh, clear, syncSession, noteActivity, openObservation, closeObservation:observer.close,
    reconnectObservation:observer.reconnect, loadCompletion,
    hasDirty: () => false, isLoaded: () => loaded, isBusy: () => busy !== null,
    isCompletionBusy: () => completionBusy, activityState: () => activity,
    activityStale: () => activityStale, completionRows: () => completionRows,
    toolsEnabled: () => toolsEnabled(), data: () => data, messages: () => messages};

}
