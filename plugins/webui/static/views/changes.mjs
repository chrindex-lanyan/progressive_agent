import {humanizeError} from '../rpc.mjs';
import {bindTabStrip} from './tabs.mjs';
import {buildCodeViewer} from '../renderers/code-highlight.mjs';
import {editSections, parsePatch, renderDiff} from '../renderers/change-diff.mjs';

const groups = {unstaged:'未暂存', staged:'已暂存', untracked:'未跟踪'};
const statuses = {A:'新增', M:'修改', D:'删除', R:'重命名', T:'类型变更', U:'冲突', '?':'未跟踪'};

export function createChangesView(state, {rpc, onUnauthorized, document: doc = globalThis.document}) {
  const get = id => doc.getElementById('changes-'+id);
  const body = get('body'), list = get('list'), round = get('round');
  const modes = ['tree','turn','git'];
  const syncTabs = bindTabStrip(get('switch'), modes.map(get), {
    document: doc, scrollPrev: get('scroll-prev'), scrollNext: get('scroll-next'),
  });
  let mode = 'tree', turns = [], selected = null, roundKey = '', sessionId;
  // Keep only the selection. Always render from the current list on return.
  let lastGit, lastTurn;
  let listing, reading, signature = '';
  const make = (tag, cls, text) => {
    const el = doc.createElement(tag);
    el.className = cls;
    if (text !== undefined) el.textContent = text;
    return el;
  };
  const note = text => make('p','change-note',text);
  const currentRound = () => turns.find(turn => turn.key === roundKey) ?? turns[0];
  const gitAvailable = () => state.capabilities.has('workspace.git.status') && state.capabilities.has('workspace.git.diff');

  function clearPreview() {
    reading?.abort();
    selected = null;
    get('preview').hidden = true;
    body.replaceChildren();
    get('prev').onclick = get('next').onclick = null;
  }

  async function preview(file, source = false) {
    reading?.abort();
    reading = new AbortController();
    const {signal} = reading;
    selected = file;
    if (mode === 'git') lastGit = {key:file.key,source};
    else lastTurn = {key:file.key,source,round:roundKey};
    get('preview').hidden = false;
    for (const row of list.querySelectorAll('button')) {
      const active = row.dataset.key === file.key;
      row.setAttribute('aria-pressed', String(active));
      if (active) row.scrollIntoView?.({block:'nearest'});
    }
    get('diff').setAttribute('aria-pressed', String(!source));
    get('source').setAttribute('aria-pressed', String(source));
    get('source').hidden = file.canOpen === false || file.status === 'D';
    get('stat').replaceChildren();
    const prev = get('prev'), next = get('next');
    prev.hidden = next.hidden = true;
    prev.onclick = next.onclick = null;
    body.scrollTop = body.scrollLeft = 0;
    body.replaceChildren(note('读取中…'));
    try {
      if (source) {
        const data = await rpc.call('workspace.files.read', {path:file.path}, undefined, signal);
        if (signal.aborted) return;
        if (data.encoding !== 'utf8') {
          body.replaceChildren(note('二进制文件，无法预览文本。'));
          return;
        }
        body.replaceChildren(buildCodeViewer(doc, data.content, file.path).node);
        if (data.truncated || data.has_more) body.append(note('仅显示文件开头。'));
        return;
      }
      let sections, message = '';
      if (mode === 'git') {
        if (file.status === 'U') {
          body.replaceChildren(note('存在合并冲突，请查看当前文件。'));
          return;
        }
        const result = await rpc.call('workspace.git.diff', {path:file.path,group:file.group}, undefined, signal);
        if (signal.aborted) return;
        sections = parsePatch(result.patch);
        if (result.binary) message = '二进制文件，无法显示文本差异。';
        else if (result.truncated) message = '差异较大，仅显示部分内容。';
        else if (file.old_path) message = '重命名自 '+file.old_path+'，以下显示目标文件内容。';
        else if (!sections.length) message = '没有可显示的文本差异。';
      } else {
        const detail = file.load ? await file.load(signal) : file;
        if (signal.aborted) return;
        sections = editSections(detail);
      }
      body.replaceChildren();
      if (message) body.append(note(message));
      if (sections.length) {
        const {added, removed, jump} = renderDiff(doc, file.path, sections, body);
        if (!file.old_path && (added || removed)) get('stat').append(make('span','change-add','+'+added), make('span','change-del','−'+removed));
        if (sections.length > 1) {
          prev.hidden = next.hidden = false;
          prev.onclick = () => jump(-1);
          next.onclick = () => jump(1);
        }
      }
    } catch (error) {
      if (signal.aborted) return;
      body.replaceChildren(note(humanizeError(error)));
      if (error?.status === 401) onUnauthorized(error);
    }
  }

  function fileRow(file) {
    const row = make('button','change-file');
    row.type = 'button';
    row.dataset.key = file.key;
    const path = file.path;
    const split = path.lastIndexOf('/');
    const label = statuses[file.status] ?? file.status;
    row.title = label+' · '+(file.old_path ? file.old_path+' → ' : '')+path;
    row.setAttribute('aria-label', row.title);
    row.setAttribute('aria-pressed', String(file.key === selected?.key));
    const badge = make('span','change-kind',file.status);
    badge.dataset.kind = file.status;
    row.append(badge,make('span','change-name',path.slice(split+1)));
    if (split >= 0) row.append(make('span','change-dir',path.slice(0,split)));
    row.onclick = () => void preview(file);
    return row;
  }

  async function refreshGit() {
    listing?.abort();
    listing = new AbortController();
    const {signal} = listing;
    clearPreview();
    get('branch').textContent = 'Git';
    list.replaceChildren(note('正在读取变更…'));
    try {
      const data = await rpc.call('workspace.git.status', {}, undefined, signal);
      if (signal.aborted) return;
      get('branch').title = get('branch').textContent = data.branch || 'HEAD';
      const rows = [];
      let match;
      for (const [group, label] of Object.entries(groups)) {
        const files = data.files.filter(file => file.group === group);
        if (!files.length) continue;
        rows.push(make('div','change-group',label+' · '+files.length));
        for (const item of files) {
          const file = {...item,key:group+':'+item.path};
          if (file.key === lastGit?.key) match = file;
          rows.push(fileRow(file));
        }
      }
      if (data.truncated) rows.push(note('仅显示部分变更。'));
      if (!rows.length) rows.push(note('工作区没有改动'));
      list.replaceChildren(...rows);
      if (match) await preview(match,lastGit.source && match.status !== 'D');
      else lastGit = null;
    } catch (error) {
      if (signal.aborted) return;
      list.replaceChildren(note(humanizeError(error)));
      if (error?.status === 401) onUnauthorized(error);
    }
  }

  function renderTurns() {
    const turn = currentRound();
    round.hidden = !turn;
    round.replaceChildren(...turns.map(entry => {
      const option = make('option','',entry.label+' · '+entry.files.length+' 个文件'+(entry.partial ? '（部分）' : ''));
      option.value = entry.key;
      return option;
    }));
    if (!turn) {
      clearPreview();
      list.replaceChildren(note(state.session ? '已加载的会话中暂无文件改动' : '请先打开会话'));
      return;
    }
    roundKey = round.value = turn.key;
    const file = lastTurn?.round === turn.key && turn.files.find(item => item.key === lastTurn.key);
    if (!file) clearPreview();
    list.replaceChildren(...turn.files.map(fileRow));
    if (file && (!selected || file.revision !== selected.revision)) void preview(file,lastTurn.source);
  }

  function updateTurns(items) {
    const turn = state.session?.id;
    if (sessionId !== turn) {
      sessionId = turn;
      roundKey = '';
      lastTurn = null;
      signature = '';
      if (mode === 'turn') clearPreview();
    }
    // Paging the transcript can evict the turn being reviewed. Keep that
    // one list until the operator moves on, never across sessions.
    let pinned = mode === 'turn' && selected && turns.find(t => t.key === roundKey);
    // Loading the beginning of a partial turn replaces its provisional key.
    // A shared tool result identifies that turn even if later edits arrived.
    if (pinned?.partial && selected.resultId && !items.some(t => t.key === roundKey)) {
      const expanded = items.find(t => t.files.some(f => f.includesResult(selected.resultId)));
      if (expanded) {
        roundKey = expanded.key;
        lastTurn.round = roundKey;
        pinned = null;
      }
    }
    turns = pinned && !items.some(t => t.key === roundKey) ? [...items,pinned] : items;
    const latest = items[0];
    const count = latest ? String(latest.files.length) : '';
    if (get('count').textContent !== count) {
      get('count').hidden = !latest;
      get('count').textContent = count;
      syncTabs(get(mode), true);
    }
    get('count').title = latest ? latest.label+'改动文件数' : '';
    if (mode !== 'turn') return;
    const key = JSON.stringify(turns.map(t => [t.key,t.label,t.partial,t.files.map(f => [f.key,f.revision])]));
    if (signature === key) return;
    signature = key;
    renderTurns();
  }

  function select(next) {
    if (mode === next || (next === 'git' && !gitAvailable())) return;
    listing?.abort();
    clearPreview();
    mode = next;
    signature = '';
    get('tree-pane').hidden = mode !== 'tree';
    get('pane').hidden = mode === 'tree';
    if (mode !== 'tree') get('pane').setAttribute('aria-labelledby','changes-'+mode);
    syncTabs(get(mode), true);
    get('branch').hidden = get('refresh').hidden = mode !== 'git';
    round.hidden = mode !== 'turn';
    if (mode === 'git') void refreshGit();
    else if (mode === 'turn') renderTurns();
  }

  for (const name of modes) get(name).onclick = () => select(name);
  syncTabs(get(mode));
  get('refresh').onclick = () => void refreshGit();
  get('diff').onclick = () => { if (selected) void preview(selected); };
  get('source').onclick = () => { if (selected) void preview(selected,true); };
  round.onchange = () => {
    roundKey = round.value;
    lastTurn = null;
    clearPreview();
    renderTurns();
  };
  return {
    select, updateTurns,
    sync() {
      const git = get('git'), hidden = !gitAvailable();
      if (git.hidden !== hidden) {
        const lostFocus = hidden && (doc.activeElement === git || (mode === 'git' && get('pane').contains(doc.activeElement)));
        git.hidden = hidden;
        if (hidden && mode === 'git') select('tree');
        else syncTabs(get(mode));
        if (lostFocus) get(mode).focus({preventScroll:true});
      }
      if (sessionId !== state.session?.id) updateTurns([]);
    },
    open(turn,file) {
      if (!turns.some(t => t.key === turn.key)) turns = [turn,...turns];
      roundKey = turn.key;
      lastTurn = null;
      clearPreview();
      if (mode === 'turn') renderTurns();
      else select('turn');
      void preview(file);
    },
    reset() {
      select('tree');
      lastTurn = lastGit = null;
      turns = [];
      roundKey = '';
      sessionId = undefined;
      get('count').hidden = true;
      get('count').textContent = '';
      list.replaceChildren();
      round.replaceChildren();
      get('branch').textContent = '';
    },
  };
}
