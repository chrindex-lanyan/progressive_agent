// Two read-only projections of one durable, session-scoped plan (not team tasks or jobs).
import {el,patchChildren} from '../renderers/safe.mjs';
import {formatLocalTime} from '../time.mjs';
import {current as currentSession} from '../state.mjs';

const GET = 'session.plan.get';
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
  const card = el(doc,'li','card task-plan-item');
  const head = el(doc,'div','task-plan-item-head');
  const badge = el(doc,'span','badge task-status',statusLabel(item.status)); badge.dataset.state = item.status;
  const orderText = '#' + field(item,'order_index',() => order(item,'—'));
  const orderTag = el(doc,'span','task-plan-order',orderText);
  head.append(badge,el(doc,'strong','',item.title || '未命名任务'),orderTag);
  const metaTip = ['ID ' + item.id, Number.isSafeInteger(item.revision) ? '修订 ' + item.revision : ''].filter(Boolean).join(' · ');
  card.title = metaTip;
  card.append(head);
  const line = (label, value, cls = 'hint') => card.append(el(doc,'p',cls,label + '：' + value));
  const detailVal=field(item,'detail'); if(detailVal!=='—')card.append(el(doc,'p','task-plan-detail',detailVal));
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
  function setText(id, text) { const node = $(id); if (node.textContent !== text) node.textContent = text; }
  function hideBar() {
    if (bar.contains(doc.activeElement)) {
      const input = $('composer-input'); (input.disabled ? $('inspector-toggle') : input).focus({preventScroll:true});
    }
    bar.hidden = true;
  }
  function resetView(message) {
    signature = null; cache.clear();
    hideBar(); bar.open = false; rows.scrollTop = 0; rows.replaceChildren(); cards.replaceChildren();
    const metadata = $('task-plan-metadata'); metadata.hidden = true; metadata.open = false;
    for (const id of ['task-plan-revision','task-plan-interval','task-plan-reminded','task-plan-checked']) setText(id,'');
    $('task-plan-stale').hidden = true; setText('task-plan-counts','');
    setText('task-plan-status',message);
  }
  function sync() {
    const next = key(), changed = scope !== next;
    if (!changed && connection === state.connectionEpoch) return;
    scope = next; connection = state.connectionEpoch; request?.controller.abort(); request = null;
    unavailable = !state.capabilities.has(GET);
    if (changed) {
      $('task-panel').hidden = !state.authenticated || !state.session?.id;
      resetView(!state.session ? '[空]' : unavailable ? '暂不支持' : '加载中…');
    } else if (signature !== null) {
      // A new socket invalidates its reads, not the authorized plan on screen.
      $('task-plan-stale').hidden = false;
      setText('task-plan-stale','同步中');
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
        const [badge,title] = row.children;
        badge.dataset.state = item.status; badge.textContent = statusLabel(item.status); title.textContent = item.title || '未命名任务';
      }
      next.set(item.id,{row,token,card:previous?.token === token ? previous.card : detailCard(doc,item)});
      counts.set(item.status,(counts.get(item.status) ?? 0) + 1);
    }
    const scroll = rows.scrollTop;
    cache = next; const records = [...next.values()];
    patchChildren(rows,records.map(record => record.row)); patchChildren(cards,records.map(record => record.card));
    if (records.length) { bar.hidden = false; if (bar.open) rows.scrollTop = scroll; } else hideBar();
    setText('task-plan-counts',[...labels].map(([s,label]) => label + ' ' + (counts.get(s) ?? 0)).join(' · '));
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
        if (token !== signature) { project(plan); signature = token; }
        $('task-plan-stale').hidden = true;
        setText('task-plan-status',plan.items.length ? '共 ' + plan.items.length + ' 项' : '[空]');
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

// Independent of the personal plan and of optional Team functionality.
export function createBlackboardView(state,{rpc,onUnauthorized,document:doc=globalThis.document}) {
  const method='session.blackboard.list', setMethod='session.blackboard.set';
  const panel=doc.getElementById('blackboard-panel'), toggle=doc.getElementById('blackboard-enabled');
  const list=doc.getElementById('blackboard-entries'), status=doc.getElementById('blackboard-status');
  const removed=()=>state.data?.metadata?.lifecycle==='deleted' ||
    (state.sessionLifecycleRevocation?.lifecycle==='deleted' && currentSession(state,state.sessionLifecycleRevocation));
  const archived=()=>state.data?.metadata?.lifecycle==='archived' ||
    state.workspaceLifecycle?.lifecycle==='archived' ||
    (state.sessionLifecycleRevocation?.lifecycle==='archived' && currentSession(state,state.sessionLifecycleRevocation));
  const available=()=>!!(state.authenticated && state.session?.id && state.capabilities.has(method) && !removed());
  const canToggle=()=>available() && state.capabilities.has(setMethod) && !archived();
  const key=()=>JSON.stringify([available(),canToggle(),state.workspaceId,state.session?.id,state.epoch,state.connectionEpoch]);
  let scope, request, pending=false, enabled=false, entryCount=0, saving=false;
  function statusSummary() {
    if (!enabled) return entryCount ? '未启用 · 已有 ' + entryCount + ' 项' : '未启用';
    return entryCount ? '共 ' + entryCount + ' 项' : '[空]';
  }
  function syncToggle() {
    if (!toggle) return;
    toggle.checked=enabled;
    toggle.disabled=saving || !canToggle();
  }
  async function read() {
    if(request){pending=true;return;}
    const id=state.session.id, controller=new AbortController(); request=controller;
    const current=()=>request===controller && key()===scope;
    try {
      const result=await rpc.call(method,{session_id:id},undefined,controller.signal);
      if(!current())return;
      if(result?.session_id!==id || !Array.isArray(result.entries) || result.entries.length>64 ||
        !result.entries.every(e=>typeof e?.key==='string' && typeof e.text==='string' && Number.isSafeInteger(e.revision)))throw Error('invalid board');
      enabled=result.enabled===true;
      const entries=[...result.entries].sort((a,b)=>a.key<b.key?-1:a.key>b.key?1:0);
      entryCount=entries.length;
      list.replaceChildren(...entries.map(({key,text,revision})=>{
        const card=el(doc,'li','card task-plan-item');
        card.title='修订 '+revision;card.append(el(doc,'strong','',key),el(doc,'p','task-plan-detail',text));
        return card;
      }));
      syncToggle();
      status.textContent=statusSummary();
    } catch(error) {
      if(!current())return;
      list.replaceChildren();entryCount=0;syncToggle();status.textContent='当前无法读取会话大黑板。';
      if([401,403,404].includes(error?.status))pending=false;
      if(error?.status===401)onUnauthorized?.(error);
    } finally {
      if(current()){request=null;if(pending){pending=false;void read();}}
    }
  }
  async function changeMode() {
    if (!toggle || saving || !canToggle()) return;
    const id=state.session.id, captured=scope, target=!!toggle.checked;
    saving=true; syncToggle();
    try {
      const result=await rpc.call(setMethod,{session_id:id,enabled:target});
      if (key()!==captured) return;
      enabled=result?.enabled===true;
      status.textContent=statusSummary();
    } catch(error) {
      if (key()!==captured) return;
      if (error?.status===401) onUnauthorized?.(error);
      status.textContent='切换大黑板状态失败。';
    } finally {
      if (key()===captured) { saving=false; syncToggle(); }
    }
  }
  if (toggle) toggle.onchange=()=>void changeMode();
  function sync() {
    const next=key();if(next===scope)return;
    scope=next;request?.abort();request=null;pending=false;saving=false;enabled=false;entryCount=0;
    panel.hidden=!available();list.replaceChildren();syncToggle();status.textContent=panel.hidden?'':'正在读取会话大黑板…';
    if(!panel.hidden)return read();
  }
  function invalidate(){if(key()!==scope)return sync();if(available())return read();}
  return {sync,invalidate};
}
