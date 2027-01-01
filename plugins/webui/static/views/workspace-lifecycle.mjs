import {$,setText,status} from './dom.mjs';
import {el} from '../renderers/safe.mjs';
import {operationId} from '../state.mjs';
import {humanizeError} from '../rpc.mjs';
import {matchesWorkspace} from '../search-match.mjs';
import {formatFileBytes} from './workspace-files.mjs';

export const WORKSPACE_LIFECYCLE_CAPABILITIES = Object.freeze(['workspace.get','workspace.list','workspace.archive','workspace.restore']);
export const workspaceStateSupported = state => !!state?.authenticated && state.capabilities?.has?.('workspace.get') === true;
export const workspaceLifecycleSupported = state => !!state?.authenticated && WORKSPACE_LIFECYCLE_CAPABILITIES.every(cap => state.capabilities?.has?.(cap));
const uuid = value => typeof value === 'string' && /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i.test(value) && value !== '00000000-0000-0000-0000-000000000000';
const identityError = message => Object.assign(Error(message), {identityConflict: true});
function parseWorkspace(value, current = false) {
  if (!value || !uuid(value.workspace_id) || !['active','archived'].includes(value.lifecycle)
      || !Number.isSafeInteger(value.revision) || value.revision < 1 || typeof value.workspace_dir !== 'string'
      || typeof value.path_utf8 !== 'boolean' || (current && typeof value.execution_available !== 'boolean')
      || (value.location !== undefined && !['local','remote'].includes(value.location))) throw identityError('工作区状态格式无效，请刷新。');
  if (current && value.lifecycle === 'archived' && value.execution_available) throw identityError('工作区执行状态不一致，请刷新。');
  return {...value};
}
const label = value => value === 'archived' ? '已归档' : '活动';
const locationLabel = value => value === 'remote' ? '远端' : value === 'local' ? '本地' : '';
const stateLabel = workspace => label(workspace.lifecycle) + (workspace.location ? ' · ' + locationLabel(workspace.location) : '');

const NOTE_LIMIT = 4096;
function createNoteEditor(state, rpc) {
  const panel = $('workspace-note'), editor = $('workspace-note-editor');
  const save = $('workspace-note-save'), clear = $('workspace-note-clear'), reload = $('workspace-note-reload');
  let saved = null, request = 0, busy = null;
  const supported = () => state.authenticated && state.capabilities.has('workspace.note.get');
  const writable = () => state.workspaceLifecycle?.lifecycle === 'active' && state.capabilities.has('workspace.note.set');
  const dirtyDraft = () => saved && editor.value !== saved.content ? editor.value : null;
  const message = (text, kind) => status('workspace-note-status',text,kind);
  function render() {
    if (!panel) return;
    panel.hidden = !supported();
    if (panel.hidden) return;
    const dirty = dirtyDraft() !== null, readOnly = !writable();
    setText($('workspace-note-state'),busy === 'set' ? '保存中' : dirty ? '未保存' : readOnly ? '只读' : '');
    if (!panel.open) return;
    const bytes = new TextEncoder().encode(editor.value).length;
    setText($('workspace-note-bytes'),saved ? bytes + ' / ' + NOTE_LIMIT + ' 字节' : '');
    editor.readOnly = readOnly || !saved || !!busy;
    editor.setAttribute('aria-invalid',String(bytes > NOTE_LIMIT));
    reload.disabled = !!busy;
    clear.hidden = save.hidden = readOnly;
    clear.disabled = editor.readOnly || !editor.value;
    save.disabled = editor.readOnly || !dirty || bytes > NOTE_LIMIT;
  }
  function reset() {
    request++; busy = null; saved = null;
    if (panel) { panel.open = false; editor.value = ''; message(''); }
  }
  function canDiscard() {
    return busy !== 'set' && (dirtyDraft() === null || globalThis.confirm('工作区备忘有未保存的修改，确认放弃？'));
  }
  async function update(action) {
    if (!supported() || busy || !panel.open) return;
    const writing = action === 'set';
    if (writing ? !writable() || save.disabled : !canDiscard()) return;
    const pass = ++request, workspace = state.workspaceId;
    const current = () => pass === request && state.workspaceId === workspace && supported();
    busy = action; render();
    message(writing ? '正在保存…' : '正在读取…');
    try {
      const params = writing ? {content:editor.value,expected_sha256:saved.sha256} : {};
      const value = await rpc.call('workspace.note.' + action,params);
      if (!current()) return;
      if (typeof value?.content !== 'string' || typeof value.sha256 !== 'string' || !value.sha256) throw Error('备忘数据无效');
      editor.value = value.content;
      // Textareas normalize CRLF. The hash still refers to the original bytes.
      saved = {content:editor.value,sha256:value.sha256};
      message(writing ? '已保存' : '','is-ok');
    } catch (error) {
      if (current()) message(error.data?.reason === 'workspace_note_conflict'
        ? '备忘已在别处更新。草稿已保留，请复制修改后重新读取。'
        : humanizeError(error),'is-error');
    } finally {
      if (pass === request) { busy = null; render(); }
    }
  }
  if (panel) {
    panel.ontoggle = () => {
      if (panel.open && dirtyDraft() === null) return update('get');
      render();
    };
    editor.oninput = () => { message(''); render(); };
    clear.onclick = () => { editor.value = ''; render(); message(saved.content ? '保存后清空备忘。' : ''); };
    save.onclick = () => update('set');
    reload.onclick = () => update('get');
  }
  return {render,reset,dirtyDraft,close() {
    if (!canDiscard()) return false;
    reset(); return true;
  }};
}

export function createWorkspaceLifecycle(state, {rpc, onChange = () => {}, canOpenMerge = () => false, onOpenMerge = () => false, onStatus = (message, kind) => { if ($('workspace-lifecycle-status')) status('workspace-lifecycle-status',message,kind); }} = {}) {
  const noteEditor = createNoteEditor(state,rpc);
  let generation = 0, connection = state.connectionEpoch, workspaceId = state.workspaceId, reading = null, mutation = null, stale = true, rows = [], filter = 'active', placeholderStatus = true;
  let renderedIdentities = null;
  const readable = () => workspaceStateSupported(state);
  const supported = () => workspaceLifecycleSupported(state);
  function clear({loading = false} = {}) {
    noteEditor.reset();
    generation++; reading = null; mutation = null; stale = true; rows = []; filter = 'active'; state.workspaceLifecycle = null; state.workspaceLifecycleLoading = loading;
    connection = state.connectionEpoch; workspaceId = state.workspaceId;
    const select = $('workspace-lifecycle-filter'); if (select) select.value = filter;
    onStatus('—');placeholderStatus = true;
  }
  function sync() {
    if (workspaceId !== state.workspaceId) {
      clear({loading: readable()});
    } else if (!readable() && (state.workspaceLifecycle || state.workspaceLifecycleLoading || reading || mutation)) {
      clear();
    } else if (connection !== state.connectionEpoch) {
      // A physical connection generation is not a workspace identity change.
      // Keep the last confirmed workspace while the new generation re-reads it,
      // so a transient reconnect cannot disable writing or blank the panel.
      connection = state.connectionEpoch;
      generation++;
      reading = null; mutation = null;
      stale = true;
      state.workspaceLifecycleLoading = !state.workspaceLifecycle && readable();
      render();
      return;
    } else if (!supported() && (rows.length || mutation || reading?.list)) {
      rows = []; mutation = null;
      if (reading?.list) { reading = null; state.workspaceLifecycleLoading = false; }
    }
    render();
  }
  function render() {
    noteEditor.render();
    const canManage = supported();
    const section = $('workspace-lifecycle'); if (section) section.hidden = !canManage;
    const workspace = state.workspaceLifecycle;
    for (const [id,value] of Object.entries({
      'workspace-lifecycle-id': workspace?.workspace_id ?? '—',
      'workspace-lifecycle-path': workspace?.workspace_dir ?? '—',
      'workspace-lifecycle-state': workspace ? stateLabel(workspace) + (stale ? '（待核对）' : '') : '—',
      'workspace-lifecycle-revision': workspace?.revision ?? '—',
    })) setText($(id),String(value));
    const disabled = !canManage || stale || !!reading || !!mutation || !workspace;
    const archive = $('workspace-lifecycle-archive'), restore = $('workspace-lifecycle-restore');
    if (archive) archive.disabled = disabled || workspace?.lifecycle !== 'active' || !workspace?.execution_available;
    if (restore) restore.disabled = disabled || workspace?.lifecycle !== 'archived';
    const merge = $('workspace-lifecycle-merge'), mergeHelp = $('workspace-lifecycle-merge-help');
    const showMerge = canManage && (merge || mergeHelp) && canOpenMerge();
    if (merge) {
      merge.hidden = !showMerge;
      merge.disabled = disabled || workspace?.lifecycle !== 'active' || !workspace?.execution_available;
    }
    if (mergeHelp) mergeHelp.hidden = !showMerge;
    const refresh = $('workspace-lifecycle-refresh'); if (refresh) refresh.disabled = !canManage || !!reading || !!mutation;
    const select = $('workspace-lifecycle-filter'); if (select) select.disabled = !canManage || !!reading || !!mutation;
    const list = $('workspace-lifecycle-list');
    if (!list) { renderedIdentities = null; return; }
    // List reads and invalidations always replace the rows array, never mutate it.
    if (renderedIdentities?.list === list && renderedIdentities.rows === rows && renderedIdentities.filter === filter) return;
    list.replaceChildren(...rows.filter(row=>filter==='all'||row.lifecycle===filter).map(row => {
      const item = el(document,'li','card');
      item.append(el(document,'strong','',stateLabel(row) + (row.current ? ' · 当前工作区' : '')),
        el(document,'p','history-reference',row.workspace_dir),el(document,'p','hint',`ID：${row.workspace_id} · 修订 ${row.revision}`));
      return item;
    }));
    renderedIdentities = {list,rows,filter};
  }
  function accept(value, forceNotify = false) {
    const workspace = parseWorkspace(value,true), previous = state.workspaceLifecycle;
    if (previous && previous.workspace_id !== workspace.workspace_id) throw identityError('当前工作区已变化，请重新连接。');
    if (previous && workspace.revision < previous.revision) return false;
    if (previous && workspace.revision === previous.revision && workspace.lifecycle !== previous.lifecycle) throw identityError('工作区修订状态不一致，请刷新。');
    const changed = JSON.stringify(previous) !== JSON.stringify(workspace);
    state.workspaceLifecycle = workspace;
    if (changed || forceNotify) onChange();
    return true;
  }
  async function refresh({list = false, quiet = false} = {}) {
    const allowed = () => list ? supported() : readable();
    sync(); if (!allowed() || mutation) return false;
    const epoch = generation, socket = state.connectionEpoch;
    if (reading) {
      if (!list) return false;
      const inflight=reading, result=await inflight.done;
      if (generation!==epoch||state.connectionEpoch!==socket||!allowed()) return false;
      return inflight.list ? result : refresh({list,quiet});
    }
    let complete, success=false, stateRead=false;
    const token = {list,done:new Promise(resolve=>{complete=resolve;})};
    const valid = () => allowed() && generation === epoch && state.connectionEpoch === socket && reading === token;
    if (!state.workspaceLifecycle) state.workspaceLifecycleLoading = true;
    reading = token; render();
    if (!quiet) onStatus('正在读取工作区状态…');
    try {
      const result = await rpc.call('workspace.get',{});
      if (!valid()) return false;
      const wasLoading = state.workspaceLifecycleLoading;
      state.workspaceLifecycleLoading = false;
      if (!accept(result?.workspace, wasLoading)) { stale = true; if (wasLoading) onChange(); return false; }
      stale = false; stateRead = true;
      if (list) {
        const result = await rpc.call('workspace.list',{lifecycle:'all'});
        if (!valid()) return false;
        stateRead = false; // A contradictory identity response must fail closed.
        if (result?.current_workspace_id !== state.workspaceLifecycle.workspace_id || result.management_scope !== 'current_workspace'
            || !Array.isArray(result.workspaces) || result.workspaces.length > 10000) throw identityError('工作区列表不匹配，请刷新。');
        const parsed = result.workspaces.map(row => {
          const value = parseWorkspace(row);
          if (typeof row.current !== 'boolean' || row.current !== (value.workspace_id === result.current_workspace_id)) throw identityError('工作区列表状态不一致，请刷新。');
          if (row.current && (value.revision !== state.workspaceLifecycle.revision || value.lifecycle !== state.workspaceLifecycle.lifecycle)) throw identityError('读取期间工作区已变化，请刷新。');
          return value;
        });
        if (new Set(parsed.map(row => row.workspace_id)).size !== parsed.length) throw identityError('工作区列表包含重复身份。');
        rows = parsed; stateRead = true;
      }
      if (!quiet) {
        onStatus('已刷新','is-ok');
        placeholderStatus = false;
      } else if (placeholderStatus && state.workspaceLifecycle) {
        // Quiet reconciliation still must replace the initial placeholder,
        // otherwise the line says "尚未读取" after a successful read (WEBUI-B-07).
        placeholderStatus = false;
        onStatus('已读取工作区状态：'+label(state.workspaceLifecycle.lifecycle)+' · 修订 '+state.workspaceLifecycle.revision+'。','is-ok');
      }
      success = true; return true;
    } catch (error) {
      if (valid()) {
        const wasLoading = state.workspaceLifecycleLoading;
        state.workspaceLifecycleLoading = false;
        if (!stateRead) {
          stale = true;
          // Keep the last snapshot across transient transport failures, but
          // fail closed when the server returns a contradictory identity.
          if (error?.identityConflict) {
            rows = [];
            if (state.workspaceLifecycle?.execution_available) {
              state.workspaceLifecycle = {...state.workspaceLifecycle, execution_available: false};
            }
          }
          if (state.workspaceLifecycle || wasLoading) onChange();
        }
        onStatus(humanizeError(error).slice(0,700),'is-error');placeholderStatus = false;
      }
      return false;
    } finally {
      if (reading === token) {
        const wasLoading = state.workspaceLifecycleLoading;
        reading = null; state.workspaceLifecycleLoading = false; render();
        if (wasLoading && !stateRead) onChange();
      }
      complete(success);
    }
  }
  function note(payload) {
    sync(); if (!readable()) return false;
    try {
      state.workspaceLifecycleLoading = false;
      if (!accept(payload?.workspace)) return false;
      stale = true; rows = []; render(); return true;
    } catch (error) {
      stale = true; rows = [];
      if (error?.identityConflict && state.workspaceLifecycle?.execution_available) {
        state.workspaceLifecycle = {...state.workspaceLifecycle, execution_available: false};
        onChange();
      }
      render(); return false;
    }
  }
  function openMerge() {
    sync(); const workspace = state.workspaceLifecycle;
    if (!supported() || !canOpenMerge() || stale || reading || mutation || !workspace
        || workspace.lifecycle !== 'active' || !workspace.execution_available) return false;
    // Opening review options never queues an archive or creates a merge job.
    return onOpenMerge({workspace_id:workspace.workspace_id,revision:workspace.revision}) === true;
  }
  async function change(lifecycle) {
    sync(); const workspace = state.workspaceLifecycle;
    if (!supported() || stale || reading || mutation || !workspace || !['active','archived'].includes(lifecycle) || workspace.lifecycle === lifecycle) return false;
    if (lifecycle === 'archived' && noteEditor.dirtyDraft() !== null) {
      onStatus('请先保存工作区备忘，或重新读取以放弃修改。','is-error');
      return false;
    }
    const message = lifecycle === 'archived'
      ? '归档当前工作区？项目文件与会话历史会保留，所有活动会话将停止。请先保存大黑板草稿。'
      : '恢复当前工作区？会话仍保持停止，需要手动恢复运行。';
    if (typeof globalThis.confirm !== 'function' || !globalThis.confirm(message)) return false;
    const token = {}, epoch = generation, socket = state.connectionEpoch;
    const valid = () => supported() && generation === epoch && state.connectionEpoch === socket && mutation === token;
    const params = {workspace_id:workspace.workspace_id,expected_revision:workspace.revision,operation_id:operationId(),confirm:true};
    mutation = token; render(); onStatus(lifecycle === 'archived' ? '正在归档工作区…' : '正在恢复工作区…');
    try {
      const result = await rpc.call(lifecycle === 'archived' ? 'workspace.archive' : 'workspace.restore',params);
      if (!valid()) return false;
      if (result?.operation_id !== params.operation_id || result?.workspace?.workspace_id !== params.workspace_id) throw Error('操作回执不匹配，请刷新状态。');
      // Receipts may describe an earlier transition. Only a fresh read can
      // establish the current state; notifications never release this mutation.
      mutation = null; stale = true;
      const read = await refresh({list:true,quiet:true});
      if (generation !== epoch || state.connectionEpoch !== socket || !supported()) return false;
      onStatus(read ? '已完成' : '状态待核对，请刷新',read ? 'is-ok' : 'is-error');
      return read;
    } catch (error) {
      if (valid()) { stale = true; rows = []; placeholderStatus = false; onStatus(humanizeError(error).slice(0,500) + '；请刷新状态后再决定，没有自动重试操作。','is-error'); }
      return false;
    } finally { if (mutation === token) { mutation = null; render(); } }
  }
  const refreshButton = $('workspace-lifecycle-refresh'); if (refreshButton) refreshButton.onclick = () => void refresh({list:true});
  const merge = $('workspace-lifecycle-merge'); if (merge) merge.onclick = openMerge;
  const archive = $('workspace-lifecycle-archive'); if (archive) archive.onclick = () => void change('archived');
  const restore = $('workspace-lifecycle-restore'); if (restore) restore.onclick = () => void change('active');
  const select = $('workspace-lifecycle-filter'); if (select) select.onchange = () => {
    if (!['active','archived','all'].includes(select.value)) return;
    filter = select.value; render();
  };
  return {sync,render,clear,refresh,note,change,openMerge,noteEditor,listArchived:async () => {
    if (!await refresh({list:true,quiet:true})) throw Error('未能核对工作区状态');
    return rows.filter(row => row.lifecycle === 'archived').map(row => ({
      id:row.workspace_id,path:row.workspace_dir,name:row.workspace_dir.split(/[\\/]/).filter(Boolean).at(-1) || row.workspace_dir || '未命名工作区',manageable:row.current,
    }));
  },isBusy:() => !!mutation,isLoaded:() => !!state.workspaceLifecycle && !stale};
}

export function createWorkspaceArchive({available, active, scope, list, openManagement, changeArchive}) {
  const search = $('settings-archive-search'), reload = $('settings-archive-reload');
  const output = $('settings-archive-list');
  let identity, request = 0, rows = [], loading = false, error = '', opening = false;
  const message = (text, kind) => status('settings-archive-status',text,kind);
  const describe = error => humanizeError(error).slice(0,450);
  function confirmChange(row, deleting) {
    const title = row.deleting ? '继续清理此工作区的 PA 数据' : deleting ? '永久删除此工作区的 PA 数据' : '恢复工作区';
    const details = deleting
      ? '将清除本机的会话、附件和工作区记录，无法撤销。项目目录和远端文件都会保留。'
      : '会话将保持停止，可稍后手动恢复运行。';
    return globalThis.confirm?.(`${title}？\n${row.path}\n\n${details}`);
  }
  function setBusy(action) {
    opening = action;
    reload.disabled = loading || !!action;
    for (const node of output.querySelectorAll('button')) node.disabled = !!action;
  }
  async function act(row, action, button) {
    if (opening || loading || !active() || !rows.includes(row)) return;
    const manage = action === 'manage';
    if (!manage && !confirmChange(row, action === 'delete')) return;
    const pass = request;
    setBusy(action);
    message(manage ? '正在打开工作区管理…' : action === 'delete' ? '正在删除 PA 数据…' : '正在恢复工作区…');
    try {
      if (manage) return await openManagement(row);
      await changeArchive(row, action);
      if (pass !== request) return;
      rows = rows.filter(item => item.id !== row.id);
      opening = false;
      render();
      if (active()) (output.querySelectorAll('button')[0] ?? search).focus();
    } catch (cause) {
      if (pass !== request) return;
      if (cause?.data?.code === 'workspace_cleanup_pending') {
        row.deleting = true;
        render();
      }
      message(describe(cause),'is-error');
    } finally {
      if (pass === request && opening) {
        setBusy(false);
        if (active()) (button.isConnected === false ? search : button).focus();
      }
    }
  }
  function render() {
    if (!output) return;
    reload.disabled = loading || !!opening;
    output.setAttribute('aria-busy',String(loading));
    const query = search.value;
    const matches = rows.filter(row => matchesWorkspace(row, query));
    output.replaceChildren(...matches.map(row => {
      const item = el(document,'li','card');
      item.append(el(document,'strong','',row.name), el(document,'p','history-reference',row.path), el(document,'p','hint',`ID：${row.id}`));
      if (row.direct && changeArchive && Number.isSafeInteger(row.revision)) {
        const actions = el(document,'div','actions');
        const usage = row.deleting ? '清理未完成' : row.default ? '默认工作区 · 共用数据目录，仅可恢复'
          : Number.isSafeInteger(row.usage?.bytes)
            ? `PA 数据 ${row.usage.partial ? '≥ ' : ''}${formatFileBytes(row.usage.bytes)}` : 'PA 数据大小未知';
        actions.append(el(document,'span','hint',usage));
        for (const action of row.deleting ? ['delete'] : row.default ? ['restore'] : ['restore','delete']) {
          const label = row.deleting ? '重试清理' : action === 'delete' ? '删除 PA 数据' : '恢复';
          const btn = el(document,'button',action === 'delete' ? 'danger' : '',label);
          btn.type = 'button';
          btn.disabled = !!opening;
          btn.setAttribute('aria-label',`${btn.textContent} ${row.name}（${row.path}）`);
          btn.onclick = () => act(row,action,btn);
          actions.append(btn);
        }
        item.append(actions);
      } else if (row.manageable) {
        const manage = el(document,'button','','管理与恢复');
        manage.type = 'button'; manage.disabled = !!opening; manage.dataset.archiveId = row.id;
        manage.setAttribute('aria-label',`管理与恢复 ${row.name}（${row.path}）`);
        manage.onclick = () => act(row,'manage',manage);
        item.append(manage);
      } else {
        item.append(el(document,'p','hint','仅能恢复当前工作区；请按此 ID 启动对应工作区后再恢复。'));
      }
      return item;
    }));
    if (opening) return;
    if (loading) message('正在加载已归档工作区…');
    else if (error) message(error,'is-error');
    else if (!rows.length) message('没有已归档的工作区。');
    else if (!matches.length) message('没有匹配的已归档工作区。');
    else message(`显示 ${matches.length} 个已归档工作区。`);
  }
  async function load() {
    if (!output || !available() || !active() || opening) return false;
    const pass = ++request;
    identity = scope(); rows = []; error = ''; loading = true; render();
    const valid = () => pass === request && available();
    try {
      const result = await list();
      if (!valid()) return false;
      rows = result;
      return true;
    } catch (cause) {
      if (valid()) error = '无法读取已归档工作区：' + describe(cause) + '；请重新加载。';
      return false;
    } finally {
      if (valid()) { loading = false; render(); }
    }
  }
  function clear() {
    request++; identity = undefined; rows = []; error = ''; loading = opening = false;
    if (search) search.value = '';
    output?.replaceChildren();
    if (output) message('');
  }
  function sync() {
    if (!available()) { if (identity !== undefined) clear(); return; }
    if (active() && identity !== scope()) void load();
  }
  if (search) search.oninput = render;
  if (reload) reload.onclick = () => void load();
  return {load,clear,sync,isChanging:() => opening === 'restore' || opening === 'delete'};
}
