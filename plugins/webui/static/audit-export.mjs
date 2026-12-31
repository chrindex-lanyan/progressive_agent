import {context, current, decimal} from './state.mjs';
import {cancelStatusAutoClear,markBusy} from './views/dom.mjs';
import {downloadFile,showDownload} from './exports.mjs';

const PAGE_SIZE = 100;
const MAX_PAGES = 50;
const SCAN_LIMIT = PAGE_SIZE * MAX_PAGES;
const RPC_TIMEOUT_MS = 5000;
const UUID = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/;
const TIMESTAMP = /^\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d(?:\.\d{1,9})?(?:Z|[+-]\d\d:\d\d)$/;
// A deliberately narrow subset of journal audit/control evidence. In Core,
// audit_only also includes context summaries and other non-security records.
const AUDIT_TYPES = new Set([
  'audit.note', 'approval.requested', 'approval.decided', 'control.stop', 'control.resume',
  'session.exported', 'session.archived', 'session.deleted', 'session.restored', 'session.settings.changed',
]);

function seq(value) {
  if (typeof value !== 'string' || value.length > 20) throw Error('Invalid sequence');
  const number = decimal(value);
  if (number > 18446744073709551615n) throw Error('Invalid sequence');
  return number;
}

const readable = lifecycle => lifecycle === 'active' || lifecycle === 'archived';
const isUuid = value => typeof value === 'string' && UUID.test(value);
const NOTE_ACTIONS = new Set([
  'approval_started', 'approval_evaluation', 'approval_response', 'member_session_grant', 'manual_escalation_cleared', 'model_not_sent',
]);
const NOTE_TYPES = new Set(['export_operation','operator_verification_controls_closed']);
const APPROVAL_CATEGORIES = new Set(['normal','high_risk','format_error','policy_denied','uncertain','workspace_builtin_policy']);
const APPROVAL_PHASES = new Set(['human','automatic_decided']);

function binding(state) {
  const session = state.data?.session, lifecycle = state.data?.metadata?.lifecycle;
  if (!state.authenticated || !readable(lifecycle) || !state.capabilities.has('session.events')
      || !state.capabilities.has('session.metadata') || !session || session.id !== state.session?.id
      || !isUuid(session.id) || !isUuid(session.workspace_id)
      || (state.workbench && state.workspaceId !== session.workspace_id)
      || (lifecycle === 'active' && state.sessionLifecycleRevocation && current(state,state.sessionLifecycleRevocation))) return null;
  return session;
}

function auditRow(event) {
  if (!AUDIT_TYPES.has(event.type)) return null;
  if (!isUuid(event.event_id) || typeof event.created_at !== 'string'
      || !TIMESTAMP.test(event.created_at)) throw Error('Invalid event metadata');
  const row = {event_id:event.event_id, seq:event.seq, type:event.type, created_at:event.created_at};
  // Select fixed fields and bounded values. Never copy any raw payload objects,
  // approval reasons, request content, tool inputs, strings of unknown origin, or checksums.
  const payload = event.payload;
  for (const field of ['run_id','step_id','call_id','approval_id']) {
    if (isUuid(payload?.[field])) row[field] = payload[field];
  }
  if (event.type === 'audit.note') {
    if (NOTE_ACTIONS.has(payload?.action)) row.action = payload.action;
    else if (NOTE_TYPES.has(payload?.type)) row.action = payload.type;
    if (row.action === 'member_session_grant' && isUuid(payload.member_id)) row.member_id = payload.member_id;
    if ((row.action === 'approval_evaluation' || row.action === 'member_session_grant') && payload.grant_scope === 'session') {
      row.grant_scope = 'session';
    }
    if (row.action === 'approval_evaluation') {
      if (APPROVAL_PHASES.has(payload.phase)) row.phase = payload.phase;
      if (APPROVAL_CATEGORIES.has(payload.category)) row.category = payload.category;
      // The judge's recommendation is not a decision when Core sends the call to a human.
      if (row.phase === 'automatic_decided' && (payload.decision === 'allow' || payload.decision === 'deny')) {
        row.decision = payload.decision;
      }
    }
  } else if (event.type === 'approval.decided' && typeof payload?.approved === 'boolean') {
    row.decision = payload.approved ? 'allow' : 'deny';
  }
  return row;
}

function downloadJson(report, filename, isCurrent) {
  const blob = new Blob([JSON.stringify(report, null, 2)+'\n'], {type:'application/json'});
  return downloadFile(blob,filename,isCurrent);
}

export function createAuditExport({state, rpc, button, status, download=downloadJson}) {
  let scope, pending = null;
  function render() {
    const session = binding(state);
    const key = session && JSON.stringify([state.epoch,state.connectionEpoch,state.workbench,state.workspaceId,session.id,session.workspace_id,state.data.metadata.lifecycle]);
    if (key !== scope) {
      scope = key;
      pending = null;
      status.textContent = '';
      cancelStatusAutoClear(status);
    }
    button.disabled = !session || pending !== null;
    markBusy(button,pending !== null);
  }
  async function start() {
    render();
    const session = binding(state);
    if (!session || pending) return false;
    const ticket = {}, ctx = context(state), connection = state.connectionEpoch;
    const workbench = state.workbench, workspace = state.workspaceId, workspaceId = session.workspace_id;
    const revocation = state.sessionLifecycleRevocation, lifecycle = state.data.metadata.lifecycle;
    const valid = () => pending === ticket && current(state,ctx) && connection === state.connectionEpoch
      && workbench === state.workbench && workspace === state.workspaceId && binding(state)?.workspace_id === workspaceId
      && revocation === state.sessionLifecycleRevocation && lifecycle === state.data?.metadata?.lifecycle;
    const read = (method, args) => workbench ? rpc.callAt(workspace,method,args,RPC_TIMEOUT_MS) : rpc.call(method,args,RPC_TIMEOUT_MS);
    pending = ticket;
    render();
    cancelStatusAutoClear(status);
    status.className = 'status';
    status.textContent = '正在导出审计日志…';
    try {
      const events = [];
      let after = '0', full = false;
      for (let page = 0; page < MAX_PAGES && valid(); page++) {
        const result = await read('session.events',{session_id:ctx.session_id,after_seq:after,limit:PAGE_SIZE});
        if (!valid()) return false;
        if (!Array.isArray(result?.events) || result.events.length > PAGE_SIZE) throw Error('Invalid event page');
        let last = after;
        for (const event of result.events) {
          if (event?.session_id !== ctx.session_id || seq(event.seq) <= seq(last)) throw Error('Invalid event scope or order');
          if (event.workspace_id !== undefined && event.workspace_id !== workspaceId) throw Error('Invalid event workspace');
          last = event.seq;
          const row = auditRow(event);
          if (row) events.push(row);
        }
        if (result.next_seq !== last) throw Error('Invalid next cursor');
        after = last;
        full = result.events.length === PAGE_SIZE;
        if (!full) break;
      }
      if (!valid()) return false;
      // Recheck lifecycle with the server after the last page; notifications can be lost.
      const metadata = await read('session.metadata',{session_id:ctx.session_id});
      if (!valid()) return false;
      if (metadata?.session_id !== ctx.session_id || metadata.lifecycle !== lifecycle) throw Error('Session lifecycle changed');
      const report = {format:'progressive-agent-audit-metadata',schema_version:1,session_id:ctx.session_id,
        workspace_id:workspaceId,scan_through_seq:after,scan_limit_reached:full,events};
      const filename = 'session-audit-'+ctx.session_id+'.json';
      const url = download(report,filename,valid);
      if (!url || !valid()) return false;
      showDownload(status,url,filename,' · '+events.length+' 条'+(full?'（达 '+SCAN_LIMIT+' 条上限）':''));
      return true;
    } catch {
      if (valid()) { cancelStatusAutoClear(status); status.className='status is-error'; status.textContent = '导出失败，请重试'; }
      return false;
    } finally {
      if (pending === ticket) { pending = null; render(); }
    }
  }
  return {bind(){button.onclick=()=>void start();render();return this;},render,start};
}
