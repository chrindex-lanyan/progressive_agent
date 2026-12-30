import {humanizeError} from '../rpc.mjs';
import {bindTabStrip} from './tabs.mjs';
import {createGitActions} from './git-actions.mjs';
import {buildCodeViewer} from '../renderers/code-highlight.mjs';
import {editSections, parsePatch, renderDiff} from '../renderers/change-diff.mjs';

const groups = {unstaged:'未暂存', staged:'已暂存', untracked:'未跟踪', committed:''};
const statuses = {A:'新增', M:'修改', D:'删除', R:'重命名', T:'类型变更', U:'冲突', '?':'未跟踪'};

export function createChangesView(state, {rpc, onUnauthorized, isVisible = () => true, document: doc = globalThis.document}) {
  const get = id => doc.getElementById('changes-'+id);
  const body = get('body'), list = get('list'), round = get('round');
  const scope = get('scope'), picker = get('picker'), target = get('target'), summary = get('summary');
  const pages = [0];
  const filter = get('filter'), navigation = get('navigation');
  let historyPath = '', historyHead, files = [], visibleFiles = [], partial = false;
  let observedRun, refreshPending = false;
  scope.value = 'worktree';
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
  // Follow the latest changes until the operator picks a round or a file.
  const currentRound = () => roundKey ? turns.find(turn => turn.key === roundKey) : turns[0];
  const gitAvailable = () => state.capabilities.has('workspace.git.status') && state.capabilities.has('workspace.git.diff');
  const actions = createGitActions(state, {
    doc, get, rpc, onUnauthorized, refresh:refreshGit, render:renderReview,
    active:() => mode === 'git' && scope.value === 'worktree',
  });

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
    get('log').hidden = !gitAvailable() || !state.capabilities.has('workspace.git.review') ||
      (mode === 'git' && !!historyPath);
    if (mode === 'git') lastGit = {key:file.key,path:file.path,source};
    else {
      roundKey = round.value;
      lastTurn = {key:file.key,source,round:roundKey};
    }
    get('preview').hidden = false;
    for (const row of list.querySelectorAll('button[data-key]')) {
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
      let sections, message = '', truncated = false, wholeRename = false;
      if (mode === 'git') {
        if (file.status === 'U') {
          body.replaceChildren(note('存在合并冲突，请查看当前文件。'));
          return;
        }
        const result = file.target
          ? await rpc.call('workspace.git.review', {action:'changes',target:file.target,
              file:{path:file.path,old_path:file.old_path,range:file.range}}, undefined, signal)
          : await rpc.call('workspace.git.diff', {path:file.path,group:file.group}, undefined, signal);
        if (signal.aborted) return;
        sections = parsePatch(result.patch);
        truncated = result.truncated === true;
        // Older helpers can only return the new file for a staged rename.
        wholeRename = !!file.old_path && !file.target && !result.old_path;
        if (result.binary) message = '二进制文件，无法显示文本差异。';
        else if (result.truncated) message = '差异较大，仅显示部分内容。';
        else if (result.old_path || file.old_path) message = '重命名自 '+(result.old_path || file.old_path)+(wholeRename ? '，以下显示目标文件内容。' : '');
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
        // The working file may have changed since the list was loaded.
        const counts = truncated ? (file.target && file.lines) : {added,removed};
        if (counts && !wholeRename && (counts.added || counts.removed)) get('stat').append(lineCounts(counts));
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

  function lineCounts({added,removed}) {
    const counts = make('span','change-lines');
    counts.append(make('span','change-add','+'+added),make('span','change-del','−'+removed));
    return counts;
  }

  function showSummary() {
    summary.hidden = !files.length || actions.reviewing();
    const count = items => new Set(items.map(file=>file.path)).size;
    const label = visibleFiles === files ? count(files) : count(visibleFiles)+' / '+count(files);
    summary.replaceChildren(make('span','',label+' 个文件'));
    const untracked = visibleFiles.filter(file=>file.group === 'untracked').length;
    if (untracked) summary.append(make('span','',untracked+' 个未跟踪'));
    const counted = visibleFiles.filter(file=>file.lines);
    if (counted.length) {
      const total = counted.reduce((sum,{lines})=>({
        added:sum.added+lines.added,removed:sum.removed+lines.removed,
      }),{added:0,removed:0});
      summary.append(lineCounts(total));
      if (counted.length + untracked < visibleFiles.length || partial) summary.append(make('span','','部分统计'));
    }
    summary.title = scope.value === 'worktree'
      ? '文件按路径去重，行数分别累加已暂存和未暂存的文本改动，不含未跟踪文件。'
      : '统计已列出的文本改动，二进制文件只计文件数。';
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
    if (actions.reviewing()) {
      row.append(badge,make('span','change-full-path',(file.old_path ? file.old_path+' → ' : '')+path));
    } else {
      row.append(badge,make('span','change-name',path.slice(split+1)));
      if (split >= 0) row.append(make('span','change-dir',path.slice(0,split)));
    }
    if (file.lines) row.append(lineCounts(file.lines));
    row.onclick = () => void preview(file);
    return actions.decorate(row,file);
  }

  function resetFiles() {
    files = visibleFiles = [];
    list.hidden = false;
    navigation.hidden = true;
    partial = false;
  }

  function renderReview() {
    const path = selected?.path;
    renderFiles();
    // A disk preview may contain later edits to a partially staged file.
    if (actions.reviewing() && path && (!selected || lastGit?.source)) {
      const staged = visibleFiles.find(file=>file.path === path);
      if (staged) void preview(staged);
    }
  }

  function renderFiles() {
    const query = filter.value.trim().replaceAll('\\','/').toLowerCase();
    visibleFiles = actions.reviewing() ? files.filter(f=>f.group === 'staged')
      : query ? files.filter(f=>[f.path,f.old_path].some(p=>p?.toLowerCase().includes(query))) : files;
    list.hidden = mode === 'git' && !!historyPath && visibleFiles.length === 1;
    if (mode === 'git' && !list.hidden) showSummary();
    navigation.hidden = actions.reviewing() || (files.length < 2 && !filter.value);
    get('file-prev').disabled = get('file-next').disabled = !visibleFiles.length;
    if (selected && !visibleFiles.some(f=>f.key === selected.key)) clearPreview();
    const rows = [];
    let previousGroup;
    for (const file of visibleFiles) {
      if (mode === 'git' && groups[file.group] && previousGroup !== file.group) {
        previousGroup = file.group;
        const count = visibleFiles.filter(f=>f.group === file.group).length;
        rows.push(make('div','change-group',groups[file.group]+' · '+count));
      }
      rows.push(fileRow(file));
    }
    if (partial) rows.push(note('仅显示部分变更。'));
    if (!rows.length) rows.push(note(query ? '没有匹配的文件' :
      scope.value === 'worktree' ? '工作区没有改动' : '没有文件差异'));
    list.replaceChildren(...rows);
  }

  function moveFile(step) {
    if (!visibleFiles.length) return;
    const index = visibleFiles.findIndex(file=>file.key === selected?.key);
    const start = index < 0 && step < 0 ? 0 : index;
    void preview(visibleFiles[(start+step+visibleFiles.length)%visibleFiles.length]);
  }

  async function loadPicker(signal) {
    const history = scope.value === 'history';
    const params = history ? {action:'history',skip:pages.at(-1)} : {action:'branches'};
    if (history && historyPath) params.path = historyPath;
    if (history && historyHead) params.head = historyHead;
    const data = await rpc.call('workspace.git.review', params, undefined, signal);
    if (signal.aborted) return;
    historyHead = data.head;
    const previous = target.value;
    const choices = history ? data.commits.map(c=>({
      value:c.id,label:c.subject+' · '+c.author+' · '+c.date+' · '+c.id.slice(0,8),
    })) : data.branches.map(ref=>({
      value:ref,label:ref.startsWith('refs/heads/') ? ref.slice(11) : '远端 · '+ref.slice(13),
    }));
    target.setAttribute('aria-label',history ? '选择提交' : '选择对比基准分支');
    target.replaceChildren(...choices.map(({value,label})=>{
      const option = make('option','',label);
      option.value = value;
      return option;
    }));
    const defaults = ['refs/heads/main','refs/heads/master','refs/remotes/origin/main','refs/remotes/origin/master'];
    target.value = [previous,...defaults].find(value=>choices.some(c=>c.value===value)) ?? choices[0]?.value ?? '';
    target.hidden = !choices.length;
    picker.hidden = !choices.length && pages.length === 1;
    get('newer').hidden = get('older').hidden = !history || (!data.more && pages.length === 1);
    get('newer').disabled = pages.length === 1;
    get('older').disabled = !data.more;
    if (data.truncated) target.append(Object.assign(make('option','','仅显示部分分支'),{disabled:true}));
    if (!choices.length) list.replaceChildren(note(historyPath ? '该路径暂无提交记录' : history ? '暂无更多提交' : '没有其他可对比的分支'));
  }

  async function refreshGit(reloadPicker = true) {
    refreshPending = false;
    const scroll = scope.value === 'worktree' ? list.scrollTop : 0;
    listing?.abort();
    listing = new AbortController();
    const {signal} = listing;
    clearPreview();
    resetFiles();
    get('history').hidden = !historyPath;
    get('path').title = get('path').textContent = historyPath;
    const worktree = scope.value === 'worktree';
    if (worktree) actions.suspend();
    else actions.leave();
    get('branch').title = get('branch').textContent = worktree ? 'Git' : 'HEAD';
    summary.hidden = true;
    if (reloadPicker) picker.hidden = true;
    list.replaceChildren(note('正在读取变更…'));
    try {
      let revision;
      if (!worktree) {
        if (reloadPicker) await loadPicker(signal);
        if (signal.aborted || !target.value) return;
        const history = scope.value === 'history';
        revision = history ? {commit:target.value} : {branch:target.value};
        target.title = target.selectedOptions?.[0]?.textContent || target.value;
        get('branch').textContent = history ? target.value.slice(0,8) : '→ HEAD';
        get('branch').title = history ? target.value+' · 合并提交相对第一父提交' : '从所选分支与 HEAD 的共同祖先对比到 HEAD';
      }
      const data = worktree ? await rpc.call('workspace.git.status', {}, undefined, signal)
        : await rpc.call('workspace.git.review', {action:'changes',target:revision}, undefined, signal);
      if (signal.aborted) return;
      if (worktree) {
        get('branch').title = get('branch').textContent = data.branch || 'HEAD';
        actions.status(data);
      }
      const items = historyPath ? data.files.filter(f=>f.path === historyPath || f.old_path === historyPath) : data.files;
      partial = data.truncated;
      // The file list is bounded independently of the exact-path patch endpoint.
      if (historyPath && partial && !items.length) items.push({path:historyPath,group:'committed',status:''});
      if (historyPath && !items.length) {
        list.replaceChildren(note('该提交没有可显示的文件差异。'));
        return;
      }
      files = Object.keys(groups).flatMap(group=>items.filter(f=>f.group === group).map(item=>({
        ...item,key:(revision?.branch ?? data.range ?? group)+':'+item.path,target:revision,range:data.range,
      })));
      renderFiles();
      list.scrollTop = scroll;
      const match = visibleFiles.find(file=>file.key === lastGit?.key) ??
        (worktree && visibleFiles.find(file=>file.path === lastGit?.path));
      if (match) await preview(match,lastGit.source && match.status !== 'D');
      else if (historyPath && visibleFiles.length) await preview(visibleFiles[0]);
      else lastGit = null;
    } catch (error) {
      if (signal.aborted) return;
      list.replaceChildren(note(humanizeError(error)));
      if (error?.status === 401) onUnauthorized(error);
    }
  }

  function showTurnCount(turn) {
    const badge = get('count');
    const count = turn ? String(turn.files.length)+(turn.partial ? '+' : '') : '';
    badge.title = turn ? turn.label+(turn.partial ? ' · 仅统计已加载的改动文件' : '改动文件数') : '';
    if (badge.textContent === count) return;
    badge.hidden = !turn;
    badge.textContent = count;
    syncTabs(get(mode), true);
  }

  function renderTurns() {
    const turn = currentRound();
    showTurnCount(turn);
    round.hidden = !turn;
    round.replaceChildren(...turns.map(entry => {
      const option = make('option','',entry.label+' · '+entry.files.length+' 个文件'+(entry.partial ? '（部分）' : ''));
      option.value = entry.key;
      return option;
    }));
    if (!turn) {
      resetFiles();
      clearPreview();
      list.replaceChildren(note(state.session ? '已加载的会话中暂无文件改动' : '请先打开会话'));
      return;
    }
    round.value = turn.key;
    const file = lastTurn?.round === turn.key && turn.files.find(item => item.key === lastTurn.key);
    if (!file) clearPreview();
    files = turn.files;
    renderFiles();
    if (file && visibleFiles.includes(file) && (!selected || file.revision !== selected.revision)) void preview(file,lastTurn.source);
  }

  function updateTurns(items) {
    const turn = state.session?.id;
    if (sessionId !== turn) {
      sessionId = turn;
      if (mode === 'turn') filter.value = '';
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
    if (roundKey && !turns.some(t => t.key === roundKey)) {
      roundKey = '';
      lastTurn = null;
    }
    if (mode !== 'turn') return showTurnCount(currentRound());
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
    actions.leave();
    resetFiles();
    filter.value = '';
    signature = '';
    get('tree-pane').hidden = mode !== 'tree';
    get('pane').hidden = mode === 'tree';
    if (mode !== 'tree') get('pane').setAttribute('aria-labelledby','changes-'+mode);
    syncTabs(get(mode), true);
    get('branch').hidden = get('refresh').hidden = mode !== 'git';
    scope.hidden = mode !== 'git' || !state.capabilities.has('workspace.git.review');
    if (scope.hidden && mode === 'git') {
      scope.value = 'worktree';
      historyPath = '';
    }
    picker.hidden = summary.hidden = get('history').hidden = true;
    round.hidden = mode !== 'turn';
    if (pages.length === 1) historyHead = undefined;
    if (mode === 'git') void refreshGit();
    else if (mode === 'turn') renderTurns();
  }

  for (const name of modes) get(name).onclick = () => select(name);
  syncTabs(get(mode));
  get('refresh').onclick = () => {
    pages.length = 1;
    historyHead = undefined;
    void refreshGit();
  };
  function changeScope(path = '') {
    historyPath = path;
    historyHead = undefined;
    filter.value = '';
    pages.length = 1;
    target.replaceChildren();
    lastGit = null;
    if (mode === 'git') void refreshGit();
    else select('git');
  }
  function openHistory(path) {
    if (!gitAvailable() || !state.capabilities.has('workspace.git.review')) return;
    scope.value = 'history';
    changeScope(path);
  }
  scope.onchange = () => changeScope();
  get('all').onclick = () => changeScope();
  get('log').onclick = () => {
    if (!selected) return;
    // History starts at HEAD, where a staged rename still has its old name.
    const rename = mode === 'git' && scope.value === 'worktree' &&
      files.find(f=>f.group === 'staged' && f.status === 'R' && f.path === selected.path);
    openHistory(rename?.old_path ?? selected.path);
  };
  filter.oninput = renderFiles;
  get('file-prev').onclick = () => moveFile(-1);
  get('file-next').onclick = () => moveFile(1);
  get('older').onclick = () => {
    pages.push(pages.at(-1)+target.children.length);
    void refreshGit();
  };
  get('newer').onclick = () => {
    pages.pop();
    void refreshGit();
  };
  target.onchange = () => void refreshGit(false);
  get('diff').onclick = () => { if (selected) void preview(selected); };
  get('source').onclick = () => { if (selected) void preview(selected,true); };
  round.onchange = () => {
    roundKey = round.value;
    filter.value = '';
    lastTurn = null;
    clearPreview();
    renderTurns();
  };
  return {
    select, updateTurns, openHistory,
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
      if (state.data && state.session) {
        const active = state.data.active_run_id;
        const last = state.data.runs?.at(-1)?.id;
        if (mode === 'git' && observedRun?.session === state.session.id) {
          const ended = observedRun.active && observedRun.active !== active;
          const completedBetweenRenders = !active && last && observedRun.last !== last;
          if (ended || completedBetweenRenders) refreshPending = true;
        }
        observedRun = {session:state.session.id,active,last};
      }
      if (mode === 'git' && refreshPending && isVisible()) {
        if (pages.length === 1) historyHead = undefined;
        void refreshGit();
      }
    },
    open(turn,file) {
      filter.value = '';
      if (!turns.some(t => t.key === turn.key)) turns = [turn,...turns];
      roundKey = turn.key;
      lastTurn = null;
      clearPreview();
      if (mode === 'turn') renderTurns();
      else select('turn');
      void preview(file);
    },
    reset() {
      actions.reset();
      select('tree');
      lastTurn = lastGit = null;
      pages.length = 1;
      observedRun = undefined;
      refreshPending = false;
      historyPath = '';
      historyHead = undefined;
      get('path').title = get('path').textContent = '';
      filter.value = '';
      resetFiles();
      scope.value = 'worktree';
      target.replaceChildren();
      summary.replaceChildren();
      turns = [];
      roundKey = '';
      sessionId = undefined;
      showTurnCount(null);
      list.replaceChildren();
      round.replaceChildren();
      get('branch').textContent = '';
    },
  };
}
