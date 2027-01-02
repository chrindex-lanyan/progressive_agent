// Team observation and explicit session-mode selection. All state comes from Core RPC.
import {el,clipped} from '../renderers/safe.mjs';
import {formatLocalTime} from '../time.mjs';
import {$,status} from './dom.mjs';
import {createTeamObserver,TEAM_MEMBER_OBSERVE} from './team-observer.mjs';
import {current as stateContextCurrent,sessionSettingBlock,LIVE_SESSION_SETTINGS,teamSupported} from '../state.mjs';
import {humanizeError} from '../rpc.mjs';

const TEAM_MODE_SET = 'team.mode.set';
const TEAM_MEMBER_STOP = 'team.member.stop';
const TEAM_COMPLETION_LIST = 'team.completion.list';
const TEAM_COMPLETION_REPORT = 'team.completion.report';
const COMPLETION_LIMIT = 100;
const TEAM_MESSAGE_LIMIT = 1000;
const COMPLETION_STATUSES = ['completed', 'failed', 'stopped', 'orphaned'];
const MEMBER_ACTIVITY_STATES = ['idle', 'busy', 'stopped'];
export const TEAM_MEMBER_TOOLS_CAPABILITY = 'team.member.tools';
export const TEAM_MESSAGE_WAKE_CAPABILITY = 'team.message.wake';
export const TEAM_COMPLETION_WAKE_CAPABILITY = 'team.completion.wake';
export const TEAM_MANUAL_COMPLETION_WAKE_CAPABILITY = 'team.manual_completion.wake';
export const TEAM_TASK_INVOKE_CAPABILITY = 'team.member.task_invoke';
const RECENT_TOOLS_LIMIT = 20;
function text(value, fallback = '') { return typeof value === 'string' ? value : value === undefined || value === null ? fallback : String(value); }
function plain(value) { return !!value && typeof value === 'object' && !Array.isArray(value); }
function shortId(value) { const v = text(value); return v.length > 8 ? v.slice(0, 8) : v; }
function statusLabel(value) {
  return ({pending: '待处理', in_progress: '进行中', completed: '已完成', blocked: '阻塞', cancelled: '取消',
    done: '完成', active: '活跃', stopped: '已停止', idle: '空闲', busy: '忙碌',
    leader: '负责人', member: '成员'})[value] ?? text(value, '未知');
}

export function teamToolsEnabled(state, data) {
  return state?.capabilities?.has?.(TEAM_MEMBER_TOOLS_CAPABILITY) === true
    && data?.capabilities?.tools === true;
}

function teamCapabilityStatus(state, data, capability, field) {
  const announced = state?.capabilities?.has?.(capability) === true;
  const enabled = data?.capabilities?.[field] === true;
  if (announced !== enabled) return 'mismatch';
  return enabled ? 'ready' : 'legacy';
}

export function teamCompletionWakeStatus(state, data) {
  return teamCapabilityStatus(state, data, TEAM_COMPLETION_WAKE_CAPABILITY, 'completion_wake');
}

export function createTeamView(state, {rpc, onStatus = (value, kind) => status('settings-team-status', value, kind), onUnauthorized, onObservationPage, onMembersLoaded, clock = globalThis} = {}) {
  let data = null, messages = [], messagesError = '', loaded = false, busy = null, sequence = 0, sessionId = null;
  let activeAction = null, renderedReadOnly = false;
  let scope = null;
  const captureScope = () => ({epoch:state.epoch, connection:state.connectionEpoch, workspace:state.workspaceId, authenticated:state.authenticated});
  const scopeCurrent = () => scope !== null && scope.epoch === state.epoch
    && scope.connection === state.connectionEpoch && scope.workspace === state.workspaceId
    && scope.authenticated === state.authenticated;
  let activity = null, activityError = '', activityStale = false, activityEventNote = '';
  let activityTimer = null, activityReloadPending = false, activeView = false;
  let completionRows = [], completionBusy = false, completionSequence = 0;
  let completionGeneration = 0, completionLoaded = false, completionError = '', completionStale = false;
  const capabilitySignature = () => (state.capabilities?.has?.(TEAM_COMPLETION_LIST) ? '1' : '0')
    + ':' + (state.capabilities?.has?.(TEAM_COMPLETION_REPORT) ? '1' : '0')
    + ':' + (state.capabilities?.has?.(TEAM_MEMBER_TOOLS_CAPABILITY) ? '1' : '0')
    + ':' + (state.capabilities?.has?.(TEAM_MESSAGE_WAKE_CAPABILITY) ? '1' : '0')
    + ':' + (state.capabilities?.has?.(TEAM_COMPLETION_WAKE_CAPABILITY) ? '1' : '0')
    + ':' + (state.capabilities?.has?.(TEAM_TASK_INVOKE_CAPABILITY) ? '1' : '0')
    + ':' + (state.capabilities?.has?.(TEAM_MANUAL_COMPLETION_WAKE_CAPABILITY) ? '1' : '0')
    + ':' + (modeSupported() ? '1' : '0')
    + ':' + (teamSupported(state) ? '1' : '0')
    + ':' + (state.capabilities?.has(TEAM_MEMBER_OBSERVE) ? '1' : '0');
  let completionCapabilitySignature = capabilitySignature();
  const setStatus = (value, kind) => onStatus(value, kind);
  const TEAM_MEMBERS_INITIAL_LIMIT = 4;
  let observedMemberId = null, membersExpanded = false;
  const observer = createTeamObserver(state, {
    rpc,
    onClosedStatus:setStatus,
    onUnauthorized,
    onPage:onObservationPage,
    onStateChange:id => { observedMemberId = id; renderMembers(); },
    completionReportReady,
    clock,
  });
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
    setStatus('');
  }
  function setText(id, next) { const node = $(id); if (node) node.textContent = text(next); }
  function setHidden(id, hidden) { const node = $(id); if (node) node.hidden = !!hidden; }
  function members() { return Array.isArray(data?.members) ? data.members : []; }
  function memberName(id) { const found = members().find(m => m.id === id); return found ? found.name : shortId(id); }
  function completionReadReady() { return state.capabilities?.has?.(TEAM_COMPLETION_LIST) === true; }
  function completionReportReady() { return state.capabilities?.has?.(TEAM_COMPLETION_REPORT) === true; }

  function toolsEnabled() { return teamToolsEnabled(state, data); }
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
      list.append(el(document, 'li', 'empty', '暂无工具调用'));
      return;
    }
    for (const item of safeRows) {
      const row = item.row;
      const li = el(document, 'li', 'card settings-team-activity-row settings-team-tool-row');
      const head = el(document, 'div', 'settings-team-activity-head');
      head.append(el(document, 'strong', '', '工具 ' + clipped(text(row.tool_name), 80)));
      head.append(el(document, 'span', 'badge', clipped(text(item.status, '未知'), 80)));
      li.append(head);
      li.append(el(document, 'p', 'hint', clipped(activityMemberName(row.member_id), 80) + ' · ' + clipped(text(row.run_id), 96)
        + ' · 步 ' + (Number.isSafeInteger(row.step_index) ? row.step_index : '—')
        + ' · ' + clipped(text(item.effect, '—'), 120)));
      li.append(el(document, 'p', 'hint', formatLocalTime(item.created) ?? '—'));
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
      && (row.has_full_report === undefined || typeof row.has_full_report === 'boolean')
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
    if (!plain(row) || !Object.hasOwn(row, 'notice_input_id')) return {id:null, text:'通知：—'};
    if (row.notice_input_id === null || row.notice_input_id === undefined) return {id:null, text:'通知：未登记'};
    return {id:row.notice_input_id, text:'通知 ' + text(row.notice_input_id)};
  }
  async function stopMember(member, button) {
    const id = sessionId;
    if (!id || state.session?.id !== id || readOnly()) return;
    let confirmed = false;
    try {
      confirmed = typeof globalThis.confirm === 'function'
        && globalThis.confirm('停止成员「' + member.name + '」？只停止该成员，不影响主会话和其他成员。') === true;
    } catch { confirmed = false; }
    if (!confirmed) return;
    if (button) button.disabled = true;
    try {
      await rpc.call(TEAM_MEMBER_STOP, {session_id:id, member_id:member.id});
      if (sessionId !== id) return;
      setStatus('已停止成员 ' + member.name, 'is-ok');
      activityStale = true;
      if (busy) {
        activityReloadPending = true;
        scheduleActivityReload();
      } else {
        await load({preserveStatus:true});
      }
    } catch (error) {
      if (error?.status === 401) {
        onUnauthorized?.(error);
        return;
      }
      if (sessionId !== id) return;
      setStatus(humanizeError(error), 'is-error');
      if (button) button.disabled = false;
    }
  }
  function memberPriority(member) {
    const act = activityMember(member.id);
    const liveBusy = act && (act.state === 'running' || act.state === 'busy');
    if (observedMemberId === member.id || liveBusy) return 0;
    if (member.status === 'active' && member.role !== 'leader') return 1;
    if (member.role === 'leader') return 2;
    return 3;
  }
  function renderMembers() {
    const list = $('settings-team-members'); if (!list) return;
    const expanded = new Set(Array.from(list.children, row => row.children[0])
      .filter(details => details?.open).map(details => details.dataset.memberId));
    list.replaceChildren();
    const allMembers = members();
    observationEntries = allMembers.some(observable);
    const ordered = allMembers
      .map((member, index) => ({member, index, rank: memberPriority(member)}))
      .sort((a, b) => a.rank - b.rank || a.index - b.index)
      .map(entry => entry.member);
    const urgentCount = ordered.filter(member => memberPriority(member) === 0).length;
    const collapsedLimit = Math.max(TEAM_MEMBERS_INITIAL_LIMIT, urgentCount);
    if (collapsedLimit >= ordered.length) membersExpanded = false;
    const visible = membersExpanded ? ordered : ordered.slice(0, collapsedLimit);
    const leader = data?.leader;
    const showLeader = leader && !visible.some(member => member.id === leader.id);
    setText('settings-team-leader', showLeader ? '负责人：' + leader.name : '');
    setHidden('settings-team-leader', !showLeader);
    const countBadge = $('settings-team-members-count');
    if (countBadge) {
      countBadge.textContent = String(ordered.length);
      countBadge.hidden = ordered.length === 0;
    }
    for (const member of visible) {
      const act = activityMember(member.id);
      const isRunning = !!(act && (act.state === 'running' || act.state === 'busy'));
      const isInactive = member.status !== 'active';
      const observing = observable(member) && observedMemberId === member.id;
      const li = el(
        document,
        'li',
        'settings-team-member'
          + (observing ? ' is-observing' : isRunning ? ' is-running' : isInactive ? ' is-inactive' : ''),
      );
      const metaDetails = el(document, 'details', 'team-member-meta');
      metaDetails.dataset.memberId = member.id;
      metaDetails.open = expanded.has(member.id);
      const summary = el(document, 'summary');
      const head = el(document, 'span', 'settings-team-member-head');
      head.append(el(document, 'strong', 'settings-team-member-name', act?.name || member.name));
      if (member.role === 'leader') {
        head.append(el(document, 'span', 'badge', '负责人'));
      }
      if (isRunning) {
        head.append(el(document, 'span', 'badge is-warn settings-team-member-activity', statusLabel(act.state)));
      } else if (member.status === 'active') {
        const label = completionReadReady() && act ? statusLabel(act.state) : statusLabel(member.status);
        head.append(el(document, 'span', 'badge is-ok settings-team-member-activity', label));
      } else {
        head.append(el(document, 'span', 'badge is-muted', statusLabel(member.status)));
      }
      if (member.read_only === true) {
        head.append(el(document, 'span', 'badge settings-team-tools', '只读'));
      } else if (toolsEnabled() && act?.tools === true) {
        head.append(el(document, 'span', 'badge settings-team-tools', '工具'));
      }
      summary.append(head);
      metaDetails.append(summary);
      li.append(metaDetails);

      const metaParts = [];
      if (member.model_selection?.provider_id && member.model_selection?.model_id) {
        metaParts.push(member.model_selection.provider_id + '/' + member.model_selection.model_id);
      }
      if (member.thinking_level) metaParts.push('思考：' + member.thinking_level);
      if (toolsEnabled()) {
        const counters = counterSummary(act);
        if (counters) metaParts.push(counters);
      }
      if (metaParts.length) {
        summary.append(el(document, 'span', 'settings-team-member-model', metaParts.join(' · ')));
      }
      if (member.context) {
        summary.append(el(document, 'span', 'settings-team-context', member.context));
      }
      if (member.role !== 'leader' && isInactive) {
        const completion = [...(activity?.recent_completions ?? []), ...completionRows]
          .find(row => row.member_id === member.id);
        const stoppedText = completion?.error_code === 'member_stopped'
          ? '已手动停止 · 可发消息唤醒'
          : '已停用 · 可发消息唤醒';
        metaDetails.append(el(document, 'p', 'hint settings-team-member-stopped', stoppedText));
      }

      const actions = el(document, 'div', 'team-member-actions');
      if (observable(member)) {
        const button = el(document, 'button', 'team-member-observe', observing ? '查看中' : '查看子会话');
        button.type = 'button'; button.dataset.memberId = member.id;
        if (observing) button.setAttribute('aria-current', 'page');
        button.setAttribute('aria-label', '查看子会话：' + member.name);
        button.onclick = () => { if (observable(member)) void observer.open(member.id, allMembers); };
        actions.append(button);
      }
      if (member.role !== 'leader' && member.status === 'active'
          && !readOnly()
          && state.capabilities?.has?.(TEAM_MEMBER_STOP) === true) {
        const stop = el(document, 'button', 'team-member-stop', '停止成员');
        stop.type = 'button';
        stop.setAttribute('aria-label', '停止成员：' + member.name);
        stop.onclick = () => { void stopMember(member, stop); };
        actions.append(stop);
      }
      if (actions.children.length) li.append(actions);

      metaDetails.append(el(document, 'p', 'hint', 'id：' + member.id + (member.revision != null ? ' · revision：' + member.revision : '')));
      if (completionReadReady() && act && (act.active_dispatch_id || act.active_run_id || act.lease_deadline)) {
        metaDetails.append(el(document, 'p', 'hint', 'dispatch：' + text(act.active_dispatch_id, '无')
          + ' · run：' + text(act.active_run_id, '无') + ' · lease：' + (formatLocalTime(act.lease_deadline) ?? '无')));
      }
      list.append(li);
    }

    const toggle = $('settings-team-members-toggle');
    if (toggle) {
      const hiddenCount = ordered.length - visible.length;
      toggle.hidden = collapsedLimit >= ordered.length;
      toggle.setAttribute('aria-expanded', String(membersExpanded));
      toggle.textContent = membersExpanded
        ? '收起'
        : `展开其余 ${hiddenCount} 名成员（共 ${ordered.length} 名）`;
      toggle.onclick = () => { membersExpanded = !membersExpanded; renderMembers(); };
    }
  }
  function renderMessages() {
    const list = $('settings-team-messages'); if (!list) return;
    list.replaceChildren();
    if (messagesError) { list.append(el(document, 'li', 'empty', '消息读取失败：' + messagesError)); return; }
    if (!messages.length) { list.append(el(document, 'li', 'empty', '暂无团队消息')); return; }
    for (const message of messages.slice(-TEAM_MESSAGE_LIMIT).reverse()) {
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
        + ' → ' + (message.recipient_member_id ? memberName(message.recipient_member_id) : '团队/外部');
      const head = el(document, 'p', 'hint');
      head.append(el(document, 'span', 'badge' + (leaderDirected ? ' source' : ''), leaderDirected ? '发给负责人' : workerDirected ? '发给成员' : '团队消息'));
      head.append(document.createTextNode(' ' + route + ' · ' + text(message.role) + ' · ' + (formatLocalTime(message.created_at) ?? '—')));
      li.append(head);
      li.append(el(document, 'p', '', message.content));
      if (message.status === 'delivered') li.append(el(document, 'p', 'hint', '已送达'));
      if (message.injected_at) li.append(el(document, 'p', 'hint', '已注入：' + (formatLocalTime(message.injected_at) ?? message.injected_at)));
      if (message.consumed_by) li.append(el(document, 'p', 'hint', '消费步骤：' + message.consumed_by));
      if (message.run_id) li.append(el(document, 'p', 'hint', '成员运行：' + message.run_id));
      list.append(li);
    }
  }
  function completionReportEntry(row) {
    const details = el(document, 'details', 'settings-team-completion-report');
    const toggle = el(document, 'summary', '', '查看完整报告');
    const body = el(document, 'pre', 'tool-pretty-pre');
    details.append(toggle, body);
    details.addEventListener('toggle', async () => {
      if (!details.open || details.dataset.loaded === '1') return;
      details.dataset.loaded = '1';
      body.textContent = '读取中…';
      const id = sessionId;
      try {
        const result = await rpc.call(TEAM_COMPLETION_REPORT, {session_id:id, completion_id:row.id});
        if (sessionId !== id) return;
        const report = typeof result?.untrusted_report === 'string' ? result.untrusted_report : '';
        toggle.textContent = result?.report_truncated === true
          ? '查看完整报告（已截断）' : '查看完整报告';
        body.textContent = report || '该通知没有完整报告。';
      } catch (error) {
        details.dataset.loaded = '';
        if (error?.status === 401) {
          onUnauthorized?.(error);
          return;
        }
        if (sessionId !== id) return;
        body.textContent = '读取失败：' + humanizeError(error);
      }
    });
    return details;
  }
  function completionCard(row, cls = 'settings-team-completion') {
    const li = el(document, 'li', 'card settings-team-activity-row ' + cls);
    const head = el(document, 'div', 'settings-team-activity-head');
    head.append(el(document, 'strong', '', completionStateLabel(row.status)));
    head.append(el(document, 'span', 'badge', text(row.status)));
    li.append(head);
    li.append(el(document, 'p', 'hint', memberName(row.member_id) + ' · ' + text(row.run_id)
      + (row.task_id ? ' · ' + text(row.task_id) : '') + ' · ' + (formatLocalTime(row.created_at) ?? '—')));
    const notice = completionNoticeMeta(row);
    if (notice.id) li.setAttribute('data-notice-input-id', notice.id);
    const noticeNode = el(document, 'p', 'hint settings-team-completion-notice', notice.text);
    if (notice.id) noticeNode.title = '已入队通知 ID';
    li.append(noticeNode);
    li.append(el(document, 'p', 'settings-team-activity-summary', clipped(text(row.summary), 2000)));
    if (row.has_full_report === true && completionReportReady()) li.append(completionReportEntry(row));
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
    setText('settings-team-activity-note', '');
    const activityStatus = activityError ? '活动数据格式异常，已隐藏' : activity ? '' : '未提供活动快照';
    setText('settings-team-activity-status', activityStatus);
    const event = $('settings-team-activity-event');
    if (event) { event.hidden = !activityEventNote; event.textContent = activityEventNote; }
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
        if (!activity.recent_completions.length) recent.append(el(document, 'li', 'empty', '暂无完成记录'));
        for (const row of activity.recent_completions) recent.append(completionCard(row));
      }
    }
    setText('settings-team-completion-meta', '');
    const completionStatus = $('settings-team-completion-status');
    const list = $('settings-team-completion-list');
    if (completionStatus) {
      completionStatus.textContent = completionBusy
        ? '加载中…'
        : completionError
        ? completionError + (completionRows.length ? '（显示上次记录）' : '')
        : completionLoaded
          ? '共 ' + completionRows.length + ' 条' + (completionStale ? ' · 有新记录，请刷新' : '')
          : '';
      completionStatus.className = 'status' + (completionError ? ' is-error' : completionLoaded ? ' is-ok' : '');
    }
    if (list) {
      list.replaceChildren();
      if (completionError) {
        if (completionRows.length) {
          for (const row of completionRows) list.append(completionCard(row, 'settings-team-completion is-stale'));
        } else list.append(el(document, 'li', 'empty', '读取失败'));
      } else if (completionLoaded && !completionRows.length) {
        list.append(el(document, 'li', 'empty', '暂无完成记录'));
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
  function own(object, key) { return plain(object) && Object.hasOwn(object, key); }
  function renderMetrics() {
    const inactive = modeKnown() && !data.enabled;
    const empty = inactive && !members().some(member=>member.role !== 'leader')
      && !activity?.active_runs?.length && !activity?.recent_completions?.length && !completionRows.length;
    setHidden('settings-team-members-details',empty);
    setHidden('session-team-metrics',empty);
    if (!data) {
      setText('team-summary','');
      setText('session-team-metrics', busy === 'load' ? '加载中…' : '');
      return;
    }
    const activeMembers = members().filter(member => member.role === 'member' && member.status === 'active').length;
    const snapshot = completionReadReady() || toolsEnabled() ? activity : null;
    const running = !activityStale && snapshot?.active_runs?.length;
    if($('team-summary'))$('team-summary').dataset.state=running?'active':'';
    setText('team-summary', running ? running+' 运行中' : data.enabled ? '已启用' : '');
    const recent = snapshot?.recent_completions ?? (completionLoaded ? completionRows : null);
    setText('session-team-metrics', '在用成员 ' + activeMembers
      + ' · 运行中 ' + (snapshot ? snapshot.active_runs.length : '—')
      + ' · 最近结果 ' + (recent ? recent.length + ' 条' : '—')
      + (activityStale || (!snapshot && completionStale) ? '（待刷新）' : ''));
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
    const note = block === 'legacy_active' ? '运行期间不可切换'
      : block === 'inactive' || block === 'workspace' ? '当前不可写'
      : block === 'busy' ? '请稍候'
      : known && !data.enabled ? '启用后可让子智能体分工处理任务。' : '';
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
    const savedMessage = (enabled ? '已启用团队' : '已关闭团队')
      + (noticeQueued ? '（下轮生效）' : '');
    setStatus(failure ? '设置团队模式失败：' + failure
      : savedMessage + (read ? '' : '；团队快照刷新失败。'), failure || !read ? 'is-error' : 'is-ok');
    finishAction(action);
  }
  function capabilityFact(value) { return typeof value === 'boolean' ? (value ? '支持' : '未启用') : '—'; }
  function renderCapabilities() {
    const caps = data?.capabilities;
    if (!caps) { setText('settings-team-capabilities', '—'); return; }
    const toolLoop = toolsEnabled();
    const completionWakeStatus = teamCompletionWakeStatus(state, data);
    const systemCompletionWake = state.capabilities?.has?.(TEAM_COMPLETION_WAKE_CAPABILITY) === true;
    const enabled = [];
    if (caps.single_turn) enabled.push('单轮');
    if (caps.tools && toolLoop) enabled.push('工具');
    if (caps.await) enabled.push('等待');
    if (caps.auto_wake) enabled.push('自动唤醒');
    if (completionWakeStatus === 'ready') enabled.push('完成通知唤醒');
    const warns = [];
    if (caps.tools === true && !toolLoop) warns.push('工具能力门未就绪');
    if (completionWakeStatus === 'mismatch') warns.push(`完成唤醒不一致(${capabilityFact(systemCompletionWake)}/${capabilityFact(caps.completion_wake)})`);
    setText('settings-team-capabilities',
      (enabled.length ? '已启用：' + enabled.join(' · ') : '无已启用能力')
      + (warns.length ? ' ｜ 异常：' + warns.join('、') : ''));
  }
  function render() {
    renderedReadOnly = readOnly();
    renderMetrics();
    const id = state.session?.id ?? null;
    setText('settings-team-session', renderedReadOnly ? '只读' : '');
    setHidden('settings-team-session', !renderedReadOnly);
    renderMode(); renderMembers(); renderMessages(); renderActivity();
    renderCapabilities();
    const refreshButton = $('settings-team-refresh');
    if (refreshButton) refreshButton.disabled = !id || !!busy;
  }
  function apply(view) {
    // Personal tasks are read exclusively via session.plan.get, not the team snapshot.
    const {plan, ...team} = view;
    data = team;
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
    if (!['dispatch','run','completion','tool','recovery_required','member','mode','message'].includes(payload.kind)) return observed;
    activityStale = true;
    completionGeneration++;
    if (completionLoaded || completionBusy) completionStale = true;
    const toolDetail = payload.kind === 'tool'
      ? '，tool=' + clipped(text(payload.tool_name, '无'), 80) + '，run=' + shortId(payload.run_id)
        + '，step=' + (Number.isSafeInteger(payload.step_index) ? payload.step_index : '不可得')
      : '';
    activityEventNote = '活动更新（kind=' + text(payload.kind) + '，status=' + text(payload.status, '—')
      + toolDetail + '）';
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
    completionBusy = true; completionError = ''; renderActivity();
    try {
      const result = await rpc.call('team.completion.list', {session_id:id, limit:COMPLETION_LIMIT});
      if (!completionCurrent(request, id)) return false;
      const rows = Array.isArray(result) ? result : null;
      if (!rows || !rows.every(completionValid)) {
        completionError = '完成记录格式异常';
        completionStale = completionLoaded || completionGeneration !== generation;
        setStatus(completionError, 'is-error');
        return false;
      }
      completionRows = rows; completionLoaded = true; completionError = ''; completionStale = completionGeneration !== generation;
      setStatus('已加载 ' + rows.length + ' 条完成记录', 'is-ok');
      return true;
    } catch (error) {
      if (!completionCurrent(request, id)) return false;
      completionError = humanizeError(error).slice(0, 500);
      completionStale = completionLoaded || completionGeneration !== generation;
      setStatus(completionError, 'is-error');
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
    if (!preserveStatus) setStatus('加载中…');
    const request = ++sequence;
    try {
      const view = await rpc.call('team.get', {session_id:id});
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
        const result = await rpc.call('team.message.list', {session_id: id, limit: TEAM_MESSAGE_LIMIT});
        list = Array.isArray(result) ? result : (Array.isArray(result?.messages) ? result.messages : []);
      } catch (error) { list = []; listError = humanizeError(error).slice(0, 500); }
      if (!current(request, id)) return false;
      messages = list; messagesError = listError;
      renderMessages();
      if (!preserveStatus || listError) {
        setStatus(listError ? '团队消息列表读取失败：' + listError : '', listError ? 'is-error' : '');
      }
      return true;
    } catch (error) {
      if (current(request, id)) setStatus(humanizeError(error).slice(0, 700), 'is-error');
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
    membersExpanded = false;
    clearActivityRuntime();
    activity = null; activityError = '';
    completionSequence++; completionRows = []; completionBusy = false;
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
    membersExpanded = false;
    clearActivityRuntime();
    activity = null; activityError = '';
    completionRows = []; completionBusy = false;
    completionLoaded = false; completionError = ''; completionStale = false;
    render();
  }
  $('settings-team-activity-refresh') && ($('settings-team-activity-refresh').onclick = () => void load());
  $('settings-team-completion-refresh') && ($('settings-team-completion-refresh').onclick = () => void loadCompletion());
  $('settings-team-refresh') && ($('settings-team-refresh').onclick = () => void refresh());
  if ($('settings-team-mode')) $('settings-team-mode').onchange = () => void changeMode();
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
