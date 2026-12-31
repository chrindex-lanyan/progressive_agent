// Two read-only projections of one durable, session-scoped plan (not team tasks or jobs).
import {el,markdown,patchChildren} from '../renderers/safe.mjs';
import {formatLocalTime} from '../time.mjs';
import {current as currentSession} from '../state.mjs';

const GET = 'session.plan.get';
export const TASK_PANEL_INITIAL_LIMIT = 5;
export const TASK_BAR_INITIAL_LIMIT = 6;
function taskStateClass(status) {
  if (status === 'in_progress') return ' is-active';
  if (status === 'blocked') return ' is-blocked';
  if (status === 'done') return ' is-done';
  return '';
}
export function selectVisibleTaskRecords(records, limit, expanded = false) {
  if (expanded || records.length <= limit) return records;
  const urgent = [], pending = [], done = [];
  records.forEach((record, index) => {
    const status = record.status;
    if (status === 'in_progress' || status === 'blocked') urgent.push(index);
    else if (status === 'done') done.push(index);
    else pending.push(index);
  });
  const picked = new Set(urgent);
  const target = Math.max(limit, urgent.length);
  for (const idx of pending) {
    if (picked.size >= target) break;
    picked.add(idx);
  }
  for (let i = done.length - 1; i >= 0 && picked.size < target; i--) {
    picked.add(done[i]);
  }
  return records.filter((_, index) => picked.has(index));
}
const timeText = value => formatLocalTime(value) ?? '—';
const labels = new Map([['pending','待处理'],['in_progress','进行中'],['blocked','阻塞'],['done','已完成']]);
const statusLabel = status => labels.get(status) ?? '状态未知';
function valueText(value) {
  if (Array.isArray(value)) return value.length ? value.join('、') : '—';
  return typeof value === 'object' ? JSON.stringify(value) : String(value);
}
function field(object, key, format = valueText) {
  if (!Object.hasOwn(object, key)) return '—';
  const value = object[key];
  return value === null || value === undefined || value === '' ? '—' : format(value);
}
function order(item, fallback) {
  const raw = item.order_index;
  return raw !== null && raw !== '' && Number.isSafeInteger(Number(raw)) ? Number(raw) : fallback;
}
function detailCard(doc, item) {
  const card = el(doc,'li','card task-plan-item' + taskStateClass(item.status));
  const head = el(doc,'div','task-plan-item-head');
  const badge = el(doc,'span','badge task-status',statusLabel(item.status)); badge.dataset.state = item.status;
  const orderText = '#' + field(item,'order_index',() => order(item,'—'));
  const orderTag = el(doc,'span','task-plan-order',orderText);
  head.append(badge,el(doc,'strong','task-plan-item-title',item.title || '未命名任务'),orderTag);
  const metaTip = ['ID ' + item.id, Number.isSafeInteger(item.revision) ? '修订 ' + item.revision : ''].filter(Boolean).join(' · ');
  card.title = metaTip;
  card.append(head);
  const line = (label, value, cls = 'hint') => card.append(el(doc,'p',cls,label + '：' + value));
  const detailVal=field(item,'detail');
  if(detailVal!=='—'){const p=el(doc,'p','task-plan-detail',detailVal);p.title=detailVal;card.append(p);}
  if (item.status === 'blocked') {
    for (const [key,label] of [['blocked_reason','阻塞原因'],['waiting_for','等待对象'],['unblock_condition','解除条件']]) line(label,field(item,key),'hint task-plan-blocked');
  }
  if (item.status === 'done') { const doneAt=field(item,'completed_at',timeText); if(doneAt!=='—'){const p=el(doc,'p','hint',doneAt);p.title='完成时间';card.append(p);} }
  if (!(Array.isArray(item.depends_on) && !item.depends_on.length)) {
    line('依赖',field(item,'depends_on'));
  }
  return card;
}
function validPlan(plan, id) {
  return plan?.session_id === id && Array.isArray(plan.items)
    && plan.items.every(item => typeof item?.id === 'string' && !!item.id)
    && new Set(plan.items.map(item => item.id)).size === plan.items.length;
}
export function createTaskPlanView(state, {rpc,onUnauthorized,document:doc = globalThis.document}) {
  const $ = id => doc.getElementById(id);
  const bar = $('task-plan-bar'), rows = $('task-plan-rows'), cards = $('task-plan-items');
  const key = () => JSON.stringify([state.authenticated,state.workspaceId,state.session?.id,state.epoch,state.capabilities.has(GET)]);
  let scope, connection, request, signature, unavailable, cache = new Map();
  let lastRecords = [], lastDoneCount = 0, cardsExpanded = false, barExpanded = false;
  function setText(id, text) { const node = $(id); if (node && node.textContent !== text) node.textContent = text; }
  function setProgress(text,tone='') {
    const progress=$('task-progress');
    if(progress){progress.textContent=text;progress.dataset.state=tone;}
  }
  function syncFoldControls() {
    const collapsedBarLen = selectVisibleTaskRecords(lastRecords, TASK_BAR_INITIAL_LIMIT, false).length;
    const collapsedCardsLen = selectVisibleTaskRecords(lastRecords, TASK_PANEL_INITIAL_LIMIT, false).length;
    if (collapsedBarLen >= lastRecords.length) barExpanded = false;
    if (collapsedCardsLen >= lastRecords.length) cardsExpanded = false;
    const visibleBar = selectVisibleTaskRecords(lastRecords, TASK_BAR_INITIAL_LIMIT, barExpanded);
    const visibleCards = selectVisibleTaskRecords(lastRecords, TASK_PANEL_INITIAL_LIMIT, cardsExpanded);
    patchChildren(rows, visibleBar.map(record => record.row));
    patchChildren(cards, visibleCards.map(record => record.card));
    const barMore = $('task-plan-bar-more');
    if (barMore) {
      const hiddenBar = lastRecords.length - visibleBar.length;
      barMore.hidden = collapsedBarLen >= lastRecords.length;
      barMore.setAttribute('aria-expanded', String(barExpanded));
      barMore.textContent = barExpanded
        ? '收起'
        : `展开其余 ${hiddenBar} 项（共 ${lastRecords.length} 项）`;
      barMore.onclick = () => { barExpanded = !barExpanded; syncFoldControls(); };
    }
    const panelMore = $('task-plan-more-btn');
    if (panelMore) {
      const hiddenCards = lastRecords.length - visibleCards.length;
      panelMore.hidden = collapsedCardsLen >= lastRecords.length;
      panelMore.setAttribute('aria-expanded', String(cardsExpanded));
      panelMore.textContent = cardsExpanded
        ? '收起'
        : `展开其余 ${hiddenCards} 项（共 ${lastRecords.length} 项${lastDoneCount ? ' · 已完成 ' + lastDoneCount : ''}）`;
      panelMore.onclick = () => { cardsExpanded = !cardsExpanded; syncFoldControls(); };
    }
  }
  function hideBar() {
    if (bar.contains(doc.activeElement)) {
      const input = $('composer-input'); (input.disabled ? $('inspector-toggle') : input).focus({preventScroll:true});
    }
    bar.hidden = true;
  }
  function resetView(message) {
    signature = null; cache.clear(); lastRecords = []; lastDoneCount = 0; cardsExpanded = false; barExpanded = false;
    hideBar(); bar.open = false; rows.scrollTop = 0; rows.replaceChildren(); cards.replaceChildren();
    const barMore = $('task-plan-bar-more'); if (barMore) barMore.hidden = true;
    const panelMore = $('task-plan-more-btn'); if (panelMore) panelMore.hidden = true;
    const metadata = $('task-plan-metadata'); metadata.hidden = true; metadata.open = false;
    for (const id of ['task-plan-revision','task-plan-interval','task-plan-reminded','task-plan-checked']) setText(id,'');
    $('task-plan-stale').hidden = true; setText('task-plan-counts','');
    setText('task-plan-status',message);
    setProgress('');
  }
  function sync() {
    const next = key(), changed = scope !== next;
    if (!changed && connection === state.connectionEpoch) return;
    scope = next; connection = state.connectionEpoch; request?.controller.abort(); request = null;
    unavailable = !state.capabilities.has(GET);
    if (changed) {
      $('task-panel').hidden = !state.authenticated || !state.session?.id;
      resetView(!state.session ? '请先选择会话' : unavailable ? '暂不支持' : '加载中…');
    } else if (signature !== null) {
      // A new socket invalidates its reads, not the authorized plan on screen.
      $('task-plan-stale').hidden = false;
      setText('task-plan-stale','同步中');
      setProgress('同步中');
      setText('task-plan-status','正在同步个人任务，当前显示上次确认的计划。');
    }
  }
  function project(plan) {
    const entries = plan.items.map((item,index) => ({item,index})).sort((a,b) => order(a.item,a.index) - order(b.item,b.index) || a.index - b.index);
    const next = new Map(), counts = new Map();
    for (const {item} of entries) {
      const previous = cache.get(item.id), token = JSON.stringify(item);
      const row = previous?.row ?? el(doc,'li','task-plan-row');
      if (!previous) row.append(el(doc,'span','task-status'),el(doc,'span','task-plan-title'));
      if (!previous || previous.token !== token) {
        row.className = 'task-plan-row' + taskStateClass(item.status);
        const [badge,title] = row.children;
        badge.dataset.state = item.status; badge.textContent = statusLabel(item.status); title.textContent = item.title || '未命名任务';
      }
      next.set(item.id,{row,token,status:item.status,card:previous?.token === token ? previous.card : detailCard(doc,item)});
      counts.set(item.status,(counts.get(item.status) ?? 0) + 1);
    }
    const scroll = rows.scrollTop;
    cache = next; lastRecords = [...next.values()]; lastDoneCount = counts.get('done') ?? 0;
    if (lastRecords.length <= TASK_PANEL_INITIAL_LIMIT) cardsExpanded = false;
    if (lastRecords.length <= TASK_BAR_INITIAL_LIMIT) barExpanded = false;
    syncFoldControls();
    if (lastRecords.length) { bar.hidden = false; if (bar.open) rows.scrollTop = scroll; } else hideBar();
    setText('task-plan-counts',[...labels].map(([s,label]) => label + ' ' + (counts.get(s) ?? 0)).join(' · '));
    const blocked=counts.get('blocked')??0;
    if(blocked)setProgress(blocked+' 阻塞','blocked');
    else if(lastRecords.length)setProgress(lastDoneCount+' / '+lastRecords.length+' 已完成',lastDoneCount===lastRecords.length?'done':'active');
    else setProgress('');
    $('task-plan-metadata').hidden = false;
    setText('task-plan-revision','修订：' + field(plan,'revision'));
    setText('task-plan-interval','提醒周期：' + field(plan,'reminder_interval_sec',v => v + ' 秒'));
    setText('task-plan-reminded','最近提醒：' + field(plan,'last_reminded_at',timeText));
    setText('task-plan-checked','最近检查的轮次：' + field(plan,'last_checked_turn_id'));
  }
  function reconcile({changed=false} = {}) {
    sync();
    if (!state.authenticated || !state.session?.id || unavailable) return;
    if (request) { if (changed) request.changed = true; return request.promise; }
    const id = state.session.id, captured = scope, generation = connection;
    const ticket = {controller:new AbortController()}; request = ticket;
    const current = () => request === ticket && key() === captured && state.connectionEpoch === generation;
    ticket.promise = (async () => {
      try {
        const plan = await rpc.call(GET,{session_id:id},undefined,ticket.controller.signal);
        if (!current()) return;
        if (!validPlan(plan,id)) throw Error('个人计划响应不符合当前会话');
        const token = JSON.stringify(plan);
        if (token !== signature || !$('task-plan-stale').hidden) { project(plan); signature = token; }
        $('task-plan-stale').hidden = true;
        setText('task-plan-status',plan.items.length ? '共 ' + plan.items.length + ' 项' : '暂无任务');
      } catch (error) {
        if (!current()) return;
        if (error?.status === 401) {
          ticket.changed = false; resetView('登录已失效，无法读取个人任务。'); onUnauthorized?.(error); return;
        }
        // NOT_FOUND is definitive; NOT_READY and other transient errors are not.
        if (error?.status === 403 || error?.status === 404 || error?.code === -32021) {
          resetView('当前无法访问这份个人计划。'); return;
        }
        if (error?.code === -32601) {
          unavailable = true; resetView('当前 Core 未提供个人计划读取能力。'); return;
        }
        $('task-plan-stale').hidden = signature === null;
        setText('task-plan-stale','待刷新');
        setProgress('待刷新');
        setText('task-plan-status','个人计划暂时无法刷新。'
          + (signature !== null ? '当前显示上次读取的数据，可能已过期。' : ''));
      } finally {
        if (current()) {
          request = null;
          // One trailing read when a durable-change hint arrived during this read.
          if (ticket.changed) void reconcile();
        }
      }
    })();
    return ticket.promise;
  }
  return {sync,reconcile};
}

// Independent per-session Markdown scratchpad (`@blackboard.md`).
export function createBlackboardView(state,{rpc,onUnauthorized,document:doc=globalThis.document}) {
  const method='session.blackboard.list', setMethod='session.blackboard.set';
  const panel=doc.getElementById('blackboard-panel'), toggle=doc.getElementById('blackboard-enabled');
  const inspector=doc.getElementById?.('inspector');
  const preview=doc.getElementById('blackboard-preview'), editor=doc.getElementById('blackboard-editor');
  const editBtn=doc.getElementById('blackboard-edit-btn'), saveBtn=doc.getElementById('blackboard-save-btn');
  const cancelBtn=doc.getElementById('blackboard-cancel-btn'), status=doc.getElementById('blackboard-status');
  const removed=()=>state.data?.metadata?.lifecycle==='deleted' ||
    (state.sessionLifecycleRevocation?.lifecycle==='deleted' && currentSession(state,state.sessionLifecycleRevocation));
  const archived=()=>state.data?.metadata?.lifecycle==='archived' ||
    state.workspaceLifecycle?.lifecycle==='archived' ||
    (state.sessionLifecycleRevocation?.lifecycle==='archived' && currentSession(state,state.sessionLifecycleRevocation));
  const available=()=>!!(state.authenticated && state.session?.id && state.capabilities.has(method) && !removed());
  const canEdit=()=>available() && state.capabilities.has(setMethod) && !archived();
  const boardKey=()=>JSON.stringify([available(),canEdit(),state.workspaceId,state.session?.id,state.epoch]);
  const key=()=>boardKey()+':'+state.connectionEpoch;
  let scope, boardScope, request, pending=false, enabled=false, pendingEnabled=null, content='', lineCount=0, saving=false, editing=false, dirtyRefresh=false;
  let lifecycleBusy=false;
  const locked=()=>saving || lifecycleBusy;
  function statusSummary() {
    if (!enabled) return lineCount ? '已有 ' + lineCount + ' 行' : '';
    return lineCount ? '@blackboard.md · ' + lineCount + ' 行' : '暂无内容';
  }
  function resetPreviewFit() {
    if (!preview?.style) return;
    preview.style.height='';
    preview.style.maxHeight='';
  }
  function fitPreview() {
    if (!preview || !panel || panel.hidden || !panel.open || preview.hidden || editing) return;
    if (!inspector || !preview.style || typeof preview.getBoundingClientRect!=='function'
      || typeof inspector.getBoundingClientRect!=='function') return;
    const rect=preview.getBoundingClientRect(), frame=inspector.getBoundingClientRect();
    // A hidden inspector space reports a zero rect; clear the previous inline
    // fit instead of measuring against the viewport origin.
    if (!rect || !frame || rect.width===0 || rect.height===0
      || !Number.isFinite(rect.top) || !Number.isFinite(frame.bottom) || frame.bottom<=0) {
      resetPreviewFit();
      return;
    }
    const top=Math.max(rect.top,frame.top);
    preview.style.maxHeight='none';
    preview.style.height=Math.max(240, Math.floor(frame.bottom-top-24))+'px';
  }
  function scheduleFit() {
    const raf=doc.defaultView?.requestAnimationFrame;
    if (typeof raf==='function') raf(()=>fitPreview());
    else fitPreview();
  }
  function syncControls() {
    const summary=doc.getElementById('board-summary');
    if(summary)summary.textContent=editing?'编辑中':enabled?'已启用':'';
    if (toggle) { toggle.checked=pendingEnabled??enabled; toggle.disabled=locked() || !canEdit(); }
    const allowWrite=enabled && canEdit();
    if (editBtn) { editBtn.hidden=!allowWrite || editing; editBtn.disabled=locked(); }
    if (saveBtn) { saveBtn.hidden=!editing; saveBtn.disabled=locked() || !!request; }
    if (cancelBtn) { cancelBtn.hidden=!editing; cancelBtn.disabled=locked(); }
    if (editor) { editor.hidden=!editing; editor.disabled=locked(); }
    if (preview) { preview.hidden=editing || !content; }
    scheduleFit();
  }
  function renderContent() {
    if (preview) {
      if (content) preview.replaceChildren(markdown(doc,content));
      else preview.replaceChildren();
    }
    syncControls();
    status.textContent=statusSummary();
  }
  function applyBoard(result) {
    enabled=result.enabled===true;
    content=typeof result.content==='string'?result.content:'';
    lineCount=Number.isSafeInteger(result.lines)?result.lines:(content?content.split(/\r?\n/).length:0);
    if (!enabled) editing=false;
    renderContent();
  }
  async function read(reconnecting=false) {
    if (editing && !reconnecting) { dirtyRefresh=true; return; }
    if (request) { pending=true; return; }
    const id=state.session.id, controller=new AbortController(); request=controller;
    if (editing) syncControls();
    const current=()=>request===controller && key()===scope;
    try {
      const result=await rpc.call(method,{session_id:id},undefined,controller.signal);
      if (!current()) return;
      if (result?.session_id!==id || typeof result.content!=='string') throw Error('invalid board');
      if (editing) {
        dirtyRefresh=true;
        status.textContent=result.content!==content || result.enabled!==enabled
          ? '大黑板已在其他位置更新。保存会覆盖原文，取消编辑可查看最新内容。' : statusSummary();
        return;
      }
      applyBoard(result);
    } catch(error) {
      if (!current()) return;
      const accessLost=[401,403,404].includes(error?.status);
      if (editing && !accessLost) {
        dirtyRefresh=true;
        status.textContent='暂时无法核对大黑板最新内容，已保留草稿。';
      } else {
        content=''; lineCount=0; editing=false; enabled=false;
        if (editor) editor.value='';
        if (preview) preview.replaceChildren();
        syncControls();
        status.textContent='当前无法读取会话大黑板。';
      }
      if (accessLost) pending=false;
      if (error?.status===401) onUnauthorized?.(error);
    } finally {
      if (current()) {
        request=null;
        if (editing) syncControls();
        if (pending) { pending=false; void read(); }
      }
    }
  }
  // Compare the textarea's own values so CRLF normalization isn't an edit.
  let originalText='';
  function dirtyDraft() {
    return editing && editor.value!==originalText ? editor.value : null;
  }
  async function changeMode() {
    if (!toggle || locked() || !canEdit()) return;
    const id=state.session.id, captured=scope, target=!!toggle.checked;
    if (!target && dirtyDraft()!==null && !doc.defaultView.confirm('大黑板有未保存修改。确定放弃修改并停用大黑板？')) {
      toggle.checked=enabled;
      return;
    }
    saving=true; pendingEnabled=target; syncControls();
    try {
      const result=await rpc.call(setMethod,{session_id:id,enabled:target});
      if (key()!==captured) return;
      if (typeof result?.content==='string') applyBoard(result);
      else { enabled=result?.enabled===true; if (!enabled) editing=false; renderContent(); }
    } catch(error) {
      if (key()!==captured) return;
      if (error?.status===401) onUnauthorized?.(error);
      status.textContent='切换大黑板状态失败。';
    } finally {
      if (key()===captured) { saving=false; pendingEnabled=null; syncControls(); }
    }
  }
  function beginEdit() {
    if (!enabled || !canEdit() || locked() || !editor) return;
    editing=true; dirtyRefresh=false; editor.value=content; originalText=editor.value;
    syncControls();
    editor.focus?.();
  }
  function cancelEdit() {
    if (!editing || locked()) return;
    editing=false;
    renderContent();
    if (dirtyRefresh) { dirtyRefresh=false; void read(); }
  }
  async function saveEdit() {
    if (!editing || locked() || request || !canEdit() || !editor) return;
    const id=state.session.id, captured=scope, nextText=editor.value;
    saving=true; syncControls();
    try {
      const result=await rpc.call(setMethod,{session_id:id,content:nextText});
      if (key()!==captured) return;
      editing=false; dirtyRefresh=false;
      if (typeof result?.content==='string') applyBoard(result);
      else { content=nextText; lineCount=content?content.split(/\r?\n/).length:0; renderContent(); }
    } catch(error) {
      if (key()!==captured) return;
      if (error?.status===401) onUnauthorized?.(error);
      status.textContent='保存大黑板失败（内容需 ≤ 64 KiB）。';
    } finally {
      if (key()===captured) { saving=false; syncControls(); }
    }
  }
  if (toggle) toggle.onchange=()=>void changeMode();
  if (editBtn) editBtn.onclick=()=>beginEdit();
  if (cancelBtn) cancelBtn.onclick=()=>cancelEdit();
  if (saveBtn) saveBtn.onclick=()=>void saveEdit();
  panel?.addEventListener?.('toggle',()=>{ if (panel.open) scheduleFit(); });
  doc.defaultView?.addEventListener?.('resize',scheduleFit);
  const Observer=doc.defaultView?.ResizeObserver;
  if (typeof Observer==='function') {
    const observer=new Observer(scheduleFit);
    if (inspector) observer.observe(inspector);
    // The panel's box changes when its inspector space/tab becomes visible, so
    // a fit deferred while hidden is recomputed when it returns.
    if (panel) observer.observe(panel);
  }
  function sync() {
    const next=key(), busy=state.busy.has('lifecycle');
    if (next===scope && busy===lifecycleBusy) return;
    lifecycleBusy=busy;
    if (next===scope) return syncControls();
    scope=next; request?.abort(); request=null; pending=false; saving=false; pendingEnabled=null;
    // A new socket invalidates old reads, but the editor still belongs to this board.
    if (editing && canEdit() && boardScope===boardKey()) return read(true);
    boardScope=boardKey();
    enabled=false; content=''; lineCount=0; editing=false; dirtyRefresh=false;
    panel.hidden=!available();
    if (preview) preview.replaceChildren();
    if (editor) editor.value='';
    syncControls();
    status.textContent=panel.hidden?'':'正在读取会话大黑板…';
    if (!panel.hidden) return read();
  }
  function invalidate(){ if (key()!==scope) return sync(); if (available()) return read(); }
  return {sync,invalidate,dirtyDraft};
}

const AUTO_CONTINUE_SET = 'session.auto_continue.set';
const AUTO_CONTINUE_LABELS = new Map([
  ['active', '自动续跑'],
  ['paused', '已暂停'],
  ['completed', '已完成'],
  ['blocked', '已阻塞'],
  ['exhausted', '已达上限'],
]);

function autoContinueActivity(data) {
  if (data.pending_question_id) return {label: '等待回答'};
  if (data.pending_approval_id) return {label: '等待审批'};
  if (data.active_run_id) return {label: '主控运行中'};
  const members = Array.isArray(data.auto_continue_waiting_members)
    ? data.auto_continue_waiting_members.filter(name => typeof name === 'string' && name.trim()) : [];
  if (members.length) {
    const first = Array.from(members[0]);
    const name = first.length > 8 ? first.slice(0, 8).join('') + '…' : members[0];
    return {
      label: '等待成员 ' + name + (members.length > 1 ? ` 等 ${members.length} 人` : ''),
      title: '等待成员：' + members.join('、'),
    };
  }
  return {label: data.active_run_id === null ? '主控空闲' : ''};
}

// Single pinned control row at the top of the Tasks tab; hidden whenever idle.
export function createAutoContinueView(state, {rpc, onUnauthorized, onError, onRefresh, document: doc = globalThis.document}) {
  const bar = doc.getElementById('auto-continue-bar');
  const badge = doc.getElementById('auto-continue-badge');
  const meta = doc.getElementById('auto-continue-meta');
  const pauseBtn = doc.getElementById('auto-continue-pause-btn');
  const offBtn = doc.getElementById('auto-continue-off-btn');
  let busy = false;
  let lastSession = null;

  const archived = () => state.data?.metadata?.lifecycle === 'archived'
    || state.workspaceLifecycle?.lifecycle === 'archived'
    || (state.sessionLifecycleRevocation?.lifecycle === 'archived' && currentSession(state, state.sessionLifecycleRevocation));
  const removed = () => state.data?.metadata?.lifecycle === 'deleted'
    || (state.sessionLifecycleRevocation?.lifecycle === 'deleted' && currentSession(state, state.sessionLifecycleRevocation));
  const canControl = () => !!(state.authenticated && state.session?.id && state.capabilities.has(AUTO_CONTINUE_SET) && !archived() && !removed());

  function sync() {
    if (!bar) return;
    const sid = state.session?.id ?? null;
    if (sid !== lastSession) { lastSession = sid; busy = false; }
    const ac = state.data?.auto_continue;
    const status = typeof ac?.status === 'string' ? ac.status : 'idle';
    if (!state.authenticated || !sid || removed() || status === 'idle' || !AUTO_CONTINUE_LABELS.has(status)) {
      bar.hidden = true;
      return;
    }
    bar.hidden = false;
    const used = Number.isSafeInteger(ac.rounds_used) ? ac.rounds_used : 0;
    const max = Number.isSafeInteger(ac.max_rounds) ? ac.max_rounds : 0;
    const reason = typeof ac.reason === 'string' ? ac.reason : '';
    const activity = status === 'active' ? autoContinueActivity(state.data) : null;
    if (badge) {
      badge.textContent = AUTO_CONTINUE_LABELS.get(status);
      badge.dataset.state = status;
    }
    if (meta) {
      meta.textContent = [max > 0 ? `${used}/${max} 轮` : '', activity?.label].filter(Boolean).join(' · ');
    }
    bar.title = activity?.title ?? reason;
    const controllable = canControl();
    if (pauseBtn) {
      if (status === 'active') {
        pauseBtn.hidden = false;
        pauseBtn.textContent = '暂停';
        pauseBtn.disabled = busy || !controllable;
      } else if (status === 'paused') {
        pauseBtn.hidden = false;
        pauseBtn.textContent = '恢复';
        pauseBtn.disabled = busy || !controllable || (max > 0 && used >= max);
      } else {
        pauseBtn.hidden = true;
      }
    }
    if (offBtn) {
      offBtn.hidden = false;
      offBtn.disabled = busy || !controllable;
    }
  }

  async function send(action) {
    if (busy || !canControl()) return;
    const sid = state.session.id;
    const epoch = state.epoch;
    busy = true;
    sync();
    try {
      const result = await rpc.call(AUTO_CONTINUE_SET, {session_id: sid, action});
      if (state.session?.id !== sid || state.epoch !== epoch) return;
      if (state.data && result?.auto_continue) {
        state.data.auto_continue = result.auto_continue;
      }
    } catch (error) {
      if (state.session?.id !== sid || state.epoch !== epoch) return;
      if (error?.status === 401) onUnauthorized?.(error);
      else { onError?.(error); onRefresh?.(); }
    } finally {
      if (state.session?.id === sid && state.epoch === epoch) {
        busy = false;
        sync();
      }
    }
  }

  if (pauseBtn) {
    pauseBtn.onclick = () => {
      const status = state.data?.auto_continue?.status;
      if (status === 'active') void send('pause');
      else if (status === 'paused') void send('resume');
    };
  }
  if (offBtn) {
    offBtn.onclick = () => void send('off');
  }
  return {sync};
}
