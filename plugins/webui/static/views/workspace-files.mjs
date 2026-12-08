// Right-pane independent Space switcher & workspace-confined file explorer/editor.
//
// Design boundaries (#14, #16):
// - Core supplies only display-agnostic bytes, SHA-256 digests, and extension/MIME hints.
// - All native viewing & editing (tree, syntax highlight, Markdown, images, CAS editor)
//   run in pure Rust + JS without requiring Python.
// - Optional Python3 dedicated venv (`webui.venv.*`) is probed lazily ONLY when the user
//   opens a PDF/Office document or explicitly expands the optional preview panel;
//   absence of python3 degrades cleanly with zero startup subprocesses or errors.
// - Space selection stays strictly in memory (no browser persistence per boundary policy).

import {humanizeError} from '../rpc.mjs';
import {boundedPre, el, markdown} from '../renderers/safe.mjs';
import {buildCodeViewer, detectLanguage, indentUnitFor, renderHighlightBackdrop} from '../renderers/code-highlight.mjs';

const IMAGE_INLINE_EXTS = new Set(['png', 'jpeg', 'webp', 'gif', 'bmp', 'ico', 'avif']);
const IMAGE_MIME_BY_EXT = new Map([
  ['png', 'image/png'],
  ['jpeg', 'image/jpeg'],
  ['webp', 'image/webp'],
  ['gif', 'image/gif'],
  ['bmp', 'image/bmp'],
  ['ico', 'image/x-icon'],
  ['avif', 'image/avif'],
  ['svg', 'image/svg+xml;charset=utf-8'],
]);
const DOC_GROUP_BY_EXT = new Map([
  ['pdf', 'pdf'],
  ['docx', 'office'],
  ['xlsx', 'office'],
  ['pptx', 'office'],
]);
const IMAGE_CHUNK_BYTES = 384 * 1024;
const IMAGE_MAX_BYTES = 8 * 1024 * 1024;
const VENV_INSTALL_TIMEOUT_MS = 200_000;
const VENV_UNINSTALL_TIMEOUT_MS = 70_000;
const VENV_EXTRACT_TIMEOUT_MS = 25_000;

export function formatFileBytes(bytes) {
  const n = Number(bytes);
  if (!Number.isFinite(n) || n < 0) return '0 B';
  if (n < 1024) return `${Math.round(n)} B`;
  if (n < 1024 * 1024) return `${(n / 1024).toFixed(n < 10 * 1024 ? 1 : 0)} KB`;
  return `${(n / (1024 * 1024)).toFixed(1)} MB`;
}

function fileExt(path) {
  const match = /\.([a-z0-9]+)$/i.exec(String(path || ''));
  return match ? match[1].toLowerCase() : '';
}

function normalizedDocExt(path, media) {
  const mediaExt = (media?.extension || '').toLowerCase();
  const ext = (mediaExt && mediaExt !== 'code' ? mediaExt : fileExt(path)).toLowerCase();
  if (ext === 'jpg' || ext === 'jfif') return 'jpeg';
  return ext;
}

function parentDirOf(path) {
  const idx = String(path || '').lastIndexOf('/');
  return idx > 0 ? path.slice(0, idx) : '';
}

function base64ChunksToBlobUrl(chunks, mime, urlApi = globalThis.URL) {
  const type = mime || 'application/octet-stream';
  if (!urlApi || typeof urlApi.createObjectURL !== 'function' || typeof globalThis.atob !== 'function' || typeof globalThis.Blob !== 'function') {
    return {url: `data:${type};base64,${chunks.join('')}`, revoke: false};
  }
  const parts = [];
  for (const chunk of chunks) {
    if (!chunk) continue;
    const binary = globalThis.atob(chunk);
    const bytes = new Uint8Array(binary.length);
    for (let i = 0; i < binary.length; i++) bytes[i] = binary.charCodeAt(i);
    parts.push(bytes);
  }
  const blob = new globalThis.Blob(parts, {type});
  return {url: urlApi.createObjectURL(blob), revoke: true};
}

function textToSvgBlobUrl(svgText, urlApi = globalThis.URL) {
  const type = 'image/svg+xml;charset=utf-8';
  if (!urlApi || typeof urlApi.createObjectURL !== 'function' || typeof globalThis.Blob !== 'function') {
    return {url: `data:${type},${encodeURIComponent(svgText)}`, revoke: false};
  }
  const blob = new globalThis.Blob([svgText], {type});
  return {url: urlApi.createObjectURL(blob), revoke: true};
}

/**
 * In-memory segmented Space switcher for the right pane (`#inspector`).
 * Keeps `#inspector-session-space` and `#inspector-files-space` mutually exclusive.
 */
export function createInspectorSpaceController({
  sessionBtn,
  filesBtn,
  sessionSpace,
  filesSpace,
  moreBtn = null,
  onChange = () => {},
} = {}) {
  let active = 'session';
  let rememberedMoreHidden = false;

  function apply({focus = false, notify = true} = {}) {
    const isFiles = active === 'files';
    if (sessionBtn) {
      sessionBtn.setAttribute('aria-selected', String(!isFiles));
      sessionBtn.classList.toggle('is-active', !isFiles);
      if (focus && !isFiles) sessionBtn.focus?.();
    }
    if (filesBtn) {
      filesBtn.setAttribute('aria-selected', String(isFiles));
      filesBtn.classList.toggle('is-active', isFiles);
      if (focus && isFiles) filesBtn.focus?.();
    }
    if (sessionSpace) sessionSpace.hidden = isFiles;
    if (filesSpace) filesSpace.hidden = !isFiles;
    if (moreBtn) {
      if (isFiles) {
        rememberedMoreHidden = !!moreBtn.hidden;
        moreBtn.hidden = true;
      } else {
        moreBtn.hidden = rememberedMoreHidden;
      }
    }
    if (notify) onChange(active);
  }

  function select(space, opts = {}) {
    const next = space === 'files' ? 'files' : 'session';
    if (next === active && !opts.force) return active;
    active = next;
    apply(opts);
    return active;
  }

  function bindKeys(btn) {
    if (!btn) return;
    btn.addEventListener?.('keydown', event => {
      if (event.key === 'ArrowRight' || event.key === 'ArrowLeft') {
        event.preventDefault();
        select(active === 'session' ? 'files' : 'session', {focus: true});
      } else if (event.key === 'Home') {
        event.preventDefault();
        select('session', {focus: true});
      } else if (event.key === 'End') {
        event.preventDefault();
        select('files', {focus: true});
      }
    });
  }

  if (sessionBtn) sessionBtn.onclick = () => select('session');
  if (filesBtn) filesBtn.onclick = () => select('files');
  bindKeys(sessionBtn);
  bindKeys(filesBtn);
  apply({notify: false});

  return {
    current: () => active,
    select,
    syncMoreButton(shouldHide) {
      rememberedMoreHidden = !!shouldHide;
      if (moreBtn && active === 'session') moreBtn.hidden = rememberedMoreHidden;
    },
    reset() {
      select('session', {notify: false, force: true});
    },
  };
}

/**
 * Workspace-confined file browser, native viewer, CAS text editor,
 * and lazy opt-in WebUI Python venv panel for PDF/Office extraction.
 */
export function createWorkspaceFilesView(state, {
  rpc,
  document: doc = globalThis.document,
  urlApi = globalThis.URL,
  confirmDiscard = message => (typeof globalThis.confirm === 'function' ? globalThis.confirm(message) : true),
  onUnauthorized = () => {},
} = {}) {
  const byId = id => doc.getElementById(id);
  const refs = {
    unavailable: byId('wf-unavailable'),
    shell: byId('wf-shell'),
    filter: byId('wf-filter'),
    refreshBtn: byId('wf-refresh'),
    newBtn: byId('wf-new-btn'),
    venvToggle: byId('wf-venv-toggle'),
    newBar: byId('wf-new-bar'),
    newForm: byId('wf-new-form'),
    newPath: byId('wf-new-path'),
    newCancel: byId('wf-new-cancel'),
    venvPanel: byId('wf-venv-panel'),
    venvSummary: byId('wf-venv-summary'),
    venvGroups: byId('wf-venv-groups'),
    venvLog: byId('wf-venv-log'),
    venvRefresh: byId('wf-venv-refresh'),
    venvRemoveAll: byId('wf-venv-remove-all'),
    status: byId('wf-status'),
    tree: byId('wf-tree'),
    viewer: byId('wf-viewer'),
    viewerEmpty: byId('wf-viewer-empty'),
    viewerHead: byId('wf-viewer-head'),
    viewerPath: byId('wf-viewer-path'),
    viewerMeta: byId('wf-viewer-meta'),
    viewerDirty: byId('wf-viewer-dirty'),
    viewerActions: byId('wf-viewer-actions'),
    conflictBanner: byId('wf-conflict-banner'),
    conflictText: byId('wf-conflict-text'),
    conflictReload: byId('wf-conflict-reload'),
    viewerBody: byId('wf-viewer-body'),
    editorWrap: byId('wf-editor-wrap'),
    editorGutter: byId('wf-editor-gutter'),
    editorBackdrop: byId('wf-editor-backdrop'),
    editorCode: byId('wf-editor-code'),
    editorFooter: byId('wf-editor-footer'),
    editor: byId('wf-editor'),
  };

  let epoch = 0;
  let rootLoaded = false;
  let filterText = '';
  const dirs = new Map(); // dirPath -> {entries, truncated, total_seen}
  const expanded = new Set(['']);
  const loadingDirs = new Set();

  let openToken = 0;
  let currentFile = null; // {path, bytes, sha256, encoding, content, binary, truncated, has_more, next_offset, writable, media}
  let editing = false;
  let markdownRaw = false;
  let svgRaw = false;
  let wordWrap = false;
  let imageActualSize = false;
  let imageDimensions = null; // {width, height} | null
  let imageLoadError = false;
  let copyTimer = null;
  let copiedPath = null;
  let draftText = '';
  let saving = false;
  let conflictActive = false;
  let activeObjectUrl = null;
  let docPreview = null; // {path, data}
  let docExtracting = false;

  // Optional Python venv state — strictly lazy (never probed until user opens PDF/Office or venv panel).
  let venvStatus = null;
  let venvLoading = false;
  let venvBusy = false;
  let venvLogText = '';
  let venvConfirmKey = null; // e.g. 'install:pdf' | 'uninstall:pdf' | 'uninstall:all'
  let venvError = '';

  function revokeImageUrl() {
    if (activeObjectUrl && urlApi && typeof urlApi.revokeObjectURL === 'function') {
      try { urlApi.revokeObjectURL(activeObjectUrl); } catch { /* ignore */ }
    }
    activeObjectUrl = null;
  }

  function setStatus(msg, tone = '') {
    if (!refs.status) return;
    refs.status.textContent = msg || '';
    refs.status.className = tone ? `status ${tone}` : 'status';
  }

  function handleError(error, fallback) {
    if (error?.status === 401) onUnauthorized(error);
    const code = error?.data?.code;
    if (code === 'aborted') return;
    setStatus(humanizeError(error) || fallback || '操作失败', 'is-error');
  }

  function supportsFiles() {
    return state?.capabilities?.has?.('workspace.files.list') === true;
  }

  function hasWorkspaceScope() {
    if (!state?.authenticated) return false;
    return !state.workbench || !!state.workspaceId;
  }

  function hasDirty() {
    return editing && currentFile !== null && draftText !== (currentFile.content ?? '');
  }

  function guardDirty(reason) {
    if (!hasDirty()) return true;
    return confirmDiscard(`${currentFile.path} 有未保存修改，确定放弃并${reason}？`);
  }

  function syncCapabilities() {
    const ready = supportsFiles() && hasWorkspaceScope();
    if (refs.unavailable) {
      refs.unavailable.hidden = ready;
      if (!ready) {
        refs.unavailable.textContent = !hasWorkspaceScope()
          ? '请先选择工作区。'
          : '当前 Core 未提供工作区文件浏览能力。';
      }
    }
    if (refs.shell) refs.shell.hidden = !ready;
    if (refs.newBtn) {
      const canWrite = state?.capabilities?.has?.('workspace.files.write') === true;
      refs.newBtn.hidden = !canWrite;
    }
    return ready;
  }

  async function fetchDirectory(dirPath = '', {force = false} = {}) {
    if (!syncCapabilities()) return false;
    if (!force && dirs.has(dirPath)) return true;
    if (loadingDirs.has(dirPath)) return false;
    const myEpoch = epoch;
    loadingDirs.add(dirPath);
    renderTree();
    try {
      const res = await rpc.call('workspace.files.list', dirPath ? {path: dirPath} : {});
      if (myEpoch !== epoch) return false;
      dirs.set(dirPath, {
        entries: Array.isArray(res?.entries) ? res.entries : [],
        truncated: !!res?.truncated,
        total_seen: Number(res?.total_seen ?? 0),
      });
      if (dirPath === '') rootLoaded = true;
      setStatus('');
      return true;
    } catch (error) {
      if (myEpoch === epoch) handleError(error, '读取目录失败');
      return false;
    } finally {
      loadingDirs.delete(dirPath);
      if (myEpoch === epoch) renderTree();
    }
  }

  function renderTree() {
    if (!refs.tree) return;
    const query = filterText.trim().toLowerCase();
    const list = el(doc, 'ul', 'wf-tree-list');
    list.setAttribute('role', 'tree');

    function appendDir(dirPath, depth) {
      const record = dirs.get(dirPath);
      if (!record) {
        if (loadingDirs.has(dirPath)) {
          const item = el(doc, 'li', 'wf-tree-empty', '加载中…');
          item.style.paddingLeft = `${10 + depth * 14}px`;
          list.append(item);
        }
        return 0;
      }
      let shown = 0;
      for (const entry of record.entries) {
        const isDir = entry.kind === 'dir';
        const isOpen = isDir && expanded.has(entry.path);
        const matchesSelf = !query
          || entry.name.toLowerCase().includes(query)
          || entry.path.toLowerCase().includes(query);

        const li = el(doc, 'li', 'wf-tree-item');
        li.setAttribute('role', 'treeitem');
        if (isDir) li.setAttribute('aria-expanded', String(isOpen));
        const btn = el(doc, 'button', 'wf-tree-row');
        btn.type = 'button';
        btn.dataset.path = entry.path;
        btn.dataset.kind = entry.kind;
        btn.style.paddingLeft = `${8 + depth * 14}px`;
        if (!isDir && currentFile?.path === entry.path) {
          btn.classList.add('is-selected');
          btn.setAttribute('aria-current', 'true');
        }
        const icon = el(doc, 'span', 'wf-tree-icon', isDir ? (isOpen ? '▾' : '▸') : '·');
        icon.setAttribute('aria-hidden', 'true');
        const name = el(doc, 'span', 'wf-tree-name', entry.name);
        btn.append(icon, name);
        if (!isDir) {
          const meta = el(doc, 'span', 'wf-tree-size', formatFileBytes(entry.bytes));
          btn.append(meta);
        } else if (loadingDirs.has(entry.path)) {
          btn.append(el(doc, 'span', 'wf-tree-size', '…'));
        }
        btn.onclick = () => {
          if (isDir) void toggleDir(entry.path);
          else void openEntry(entry.path);
        };

        if (query && isDir && !matchesSelf) {
          // Only show non-matching expanded dir if it has loaded matching descendants.
          const before = list.children.length;
          if (isOpen) {
            list.append(li);
            li.append(btn);
            const childCount = appendDir(entry.path, depth + 1);
            if (childCount === 0) {
              list.removeChild(li);
            } else {
              shown += 1 + childCount;
            }
          }
          void before;
          continue;
        }
        if (query && !matchesSelf) continue;

        li.append(btn);
        list.append(li);
        shown++;
        if (isOpen) {
          shown += appendDir(entry.path, depth + 1);
        }
      }
      if (record.truncated) {
        const note = el(doc, 'li', 'wf-tree-empty', `已截断：显示前 ${record.entries.length} / ${record.total_seen} 项`);
        note.style.paddingLeft = `${10 + depth * 14}px`;
        list.append(note);
      }
      return shown;
    }

    const totalShown = appendDir('', 0);
    if (totalShown === 0 && !loadingDirs.has('')) {
      list.append(el(doc, 'li', 'wf-tree-empty', query ? '无匹配文件（仅过滤已展开目录）' : '工作区为空'));
    }
    refs.tree.replaceChildren(list);
  }

  async function toggleDir(dirPath) {
    if (expanded.has(dirPath)) {
      expanded.delete(dirPath);
      renderTree();
      return;
    }
    expanded.add(dirPath);
    renderTree();
    await fetchDirectory(dirPath);
  }

  async function loadImageChunks(path, totalBytes, myEpoch, myToken) {
    if (totalBytes > IMAGE_MAX_BYTES) return null;
    let offset = 0;
    const chunks = [];
    while (offset < totalBytes || (totalBytes === 0 && chunks.length === 0)) {
      const part = await rpc.call('workspace.files.read', {
        path,
        encoding: 'base64',
        offset,
        max_bytes: IMAGE_CHUNK_BYTES,
      });
      if (myEpoch !== epoch || myToken !== openToken) return null;
      chunks.push(part?.content || '');
      if (!part?.has_more || Number(part?.next_offset ?? 0) <= offset) break;
      offset = Number(part.next_offset);
    }
    return chunks;
  }

  function syncEditorHighlight() {
    if (!editing || !currentFile) return;
    const lang = detectLanguage(currentFile.path);
    const useOverlay = !wordWrap && draftText.length <= 131_072 && !!refs.editorCode && !!refs.editorBackdrop;
    if (refs.editorWrap) {
      refs.editorWrap.classList.toggle('is-highlighted', useOverlay);
      refs.editorWrap.classList.toggle('is-wrap', wordWrap);
    }
    if (refs.editorBackdrop) refs.editorBackdrop.hidden = !useOverlay;
    let lineCount = 1;
    if (useOverlay) {
      ({lineCount} = renderHighlightBackdrop(doc, refs.editorCode, draftText, lang.id));
    } else {
      lineCount = draftText.split('\n').length;
    }
    if (refs.editorGutter) {
      refs.editorGutter.hidden = wordWrap;
      if (!wordWrap) {
        const digits = String(lineCount).length;
        refs.editorGutter.style.minWidth = `${Math.max(2, digits) + 1.5}ch`;
        const nums = [];
        for (let i = 1; i <= lineCount; i++) nums.push(String(i));
        refs.editorGutter.textContent = draftText.endsWith('\n') ? `${nums.join('\n')} ` : nums.join('\n');
      }
    }
    syncEditorScroll();
    syncEditorCursorFooter(lineCount, lang.label);
  }

  function syncEditorScroll() {
    if (!refs.editor) return;
    const top = refs.editor.scrollTop || 0;
    const left = refs.editor.scrollLeft || 0;
    if (refs.editorBackdrop) {
      refs.editorBackdrop.scrollTop = top;
      refs.editorBackdrop.scrollLeft = left;
    }
    if (refs.editorGutter) {
      refs.editorGutter.scrollTop = top;
    }
  }

  function syncEditorCursorFooter(knownLines, knownLabel) {
    if (!refs.editorFooter || !currentFile) return;
    const pos = Number.isFinite(refs.editor?.selectionStart) ? refs.editor.selectionStart : 0;
    const before = draftText.slice(0, pos);
    const lastNl = before.lastIndexOf('\n');
    const row = (before.match(/\n/g)?.length ?? 0) + 1;
    const col = lastNl >= 0 ? pos - lastNl : pos + 1;
    const total = knownLines ?? draftText.split('\n').length;
    const label = knownLabel ?? detectLanguage(currentFile.path).label;
    refs.editorFooter.textContent = `${label} · 行 ${row}, 列 ${col} · 共 ${total} 行 · UTF-8 · Ctrl/⌘+S 保存`;
  }

  async function openEntry(path, {force = false, startEdit = false} = {}) {
    if (!force && !guardDirty('切换文件')) return false;
    if (!syncCapabilities()) return false;
    const myEpoch = epoch;
    const myToken = ++openToken;
    setStatus(`正在读取 ${path}…`);
    conflictActive = false;
    docPreview = null;
    docExtracting = false;
    markdownRaw = false;
    svgRaw = false;
    imageActualSize = false;
    imageDimensions = null;
    imageLoadError = false;
    try {
      const res = await rpc.call('workspace.files.read', {path});
      if (myEpoch !== epoch || myToken !== openToken) return false;
      revokeImageUrl();
      currentFile = res;
      draftText = res?.encoding === 'utf8' ? String(res.content ?? '') : '';
      editing = !!(startEdit && res?.writable && res?.encoding === 'utf8');
      const ext = normalizedDocExt(path, res?.media);
      if (ext === 'svg' && res?.encoding === 'utf8') {
        const built = textToSvgBlobUrl(String(res.content ?? ''), urlApi);
        if (built.revoke) activeObjectUrl = built.url;
        currentFile = {...currentFile, _imageUrl: built.url};
      }
      setStatus('');
      renderTree();
      renderViewer();

      if (res?.encoding === 'omitted' && IMAGE_INLINE_EXTS.has(ext) && Number(res.bytes) <= IMAGE_MAX_BYTES) {
        const chunks = await loadImageChunks(path, Number(res.bytes), myEpoch, myToken);
        if (myEpoch === epoch && myToken === openToken && currentFile?.path === path && chunks !== null) {
          const mime = (res.media?.mime && res.media.mime !== 'application/octet-stream')
            ? res.media.mime
            : (IMAGE_MIME_BY_EXT.get(ext) || `image/${ext}`);
          const built = base64ChunksToBlobUrl(chunks, mime, urlApi);
          if (built.revoke) activeObjectUrl = built.url;
          currentFile = {...currentFile, _imageUrl: built.url};
          renderViewer();
        }
      } else if (res?.encoding === 'omitted' && DOC_GROUP_BY_EXT.has(ext) && !venvStatus && !venvLoading) {
        // Lazy probe ONLY when the user explicitly opens a PDF/Office document.
        void refreshVenvStatus({quiet: true});
      }
      if (editing) refs.editor?.focus?.();
      return true;
    } catch (error) {
      if (myEpoch === epoch && myToken === openToken) handleError(error, '读取文件失败');
      return false;
    }
  }

  async function loadMoreText() {
    if (!currentFile || !currentFile.has_more || currentFile.encoding !== 'utf8') return;
    const myEpoch = epoch;
    const targetPath = currentFile.path;
    const offset = Number(currentFile.next_offset || 0);
    setStatus('正在加载更多内容…');
    try {
      const part = await rpc.call('workspace.files.read', {
        path: targetPath,
        encoding: 'utf8',
        offset,
      });
      if (myEpoch !== epoch || currentFile?.path !== targetPath) return;
      currentFile = {
        ...currentFile,
        content: String(currentFile.content ?? '') + String(part?.content ?? ''),
        next_offset: Number(part?.next_offset ?? offset),
        has_more: !!part?.has_more,
      };
      setStatus('');
      renderViewer();
    } catch (error) {
      if (myEpoch === epoch) handleError(error, '继续读取失败');
    }
  }

  async function saveEntry() {
    if (!currentFile || !editing || saving) return false;
    if (typeof currentFile.sha256 !== 'string' || !currentFile.sha256) {
      setStatus('缺少文件摘要，请重读后再保存。', 'is-error');
      return false;
    }
    const myEpoch = epoch;
    const targetPath = currentFile.path;
    const contentToSave = draftText;
    saving = true;
    conflictActive = false;
    setStatus('正在保存…');
    renderViewer();
    try {
      const res = await rpc.call('workspace.files.write', {
        path: targetPath,
        content: contentToSave,
        expected_sha256: currentFile.sha256,
      });
      if (myEpoch !== epoch) return false;
      const updated = {
        ...currentFile,
        content: contentToSave,
        bytes: Number(res?.bytes ?? contentToSave.length),
        sha256: res?.sha256 ?? currentFile.sha256,
      };
      if (normalizedDocExt(targetPath, updated.media) === 'svg') {
        revokeImageUrl();
        const built = textToSvgBlobUrl(contentToSave, urlApi);
        if (built.revoke) activeObjectUrl = built.url;
        updated._imageUrl = built.url;
      }
      currentFile = updated;
      setStatus('已保存', 'is-ok');
      const dir = parentDirOf(targetPath);
      if (dirs.has(dir)) void fetchDirectory(dir, {force: true});
      return true;
    } catch (error) {
      if (myEpoch !== epoch) return false;
      if (error?.data?.code === 'workspace_file_conflict') {
        conflictActive = true;
        setStatus('保存冲突：磁盘文件已被外部修改，已保留当前草稿。', 'is-error');
      } else {
        handleError(error, '保存失败');
      }
      return false;
    } finally {
      saving = false;
      if (myEpoch === epoch) renderViewer();
    }
  }

  async function createEntry(rawPath) {
    const clean = String(rawPath || '').trim();
    if (!clean) {
      setStatus('请输入相对路径（如 notes/todo.md）。', 'is-error');
      return false;
    }
    if (!guardDirty('新建文件')) return false;
    const myEpoch = epoch;
    setStatus(`正在创建 ${clean}…`);
    try {
      const res = await rpc.call('workspace.files.write', {
        path: clean,
        content: '',
        create: true,
      });
      if (myEpoch !== epoch) return false;
      const createdPath = res?.path || clean;
      if (refs.newBar) refs.newBar.hidden = true;
      if (refs.newPath) refs.newPath.value = '';
      // Expand ancestor directories so the new file is visible in the tree.
      const parts = createdPath.split('/');
      let prefix = '';
      for (let i = 0; i < parts.length - 1; i++) {
        prefix = prefix ? `${prefix}/${parts[i]}` : parts[i];
        expanded.add(prefix);
      }
      await fetchDirectory('', {force: true});
      const parent = parentDirOf(createdPath);
      if (parent) await fetchDirectory(parent, {force: true});
      await openEntry(createdPath, {force: true, startEdit: true});
      setStatus(`已创建 ${createdPath}`, 'is-ok');
      return true;
    } catch (error) {
      if (myEpoch === epoch) handleError(error, '创建文件失败');
      return false;
    }
  }

  async function refreshVenvStatus({quiet = false} = {}) {
    if (typeof rpc?.host !== 'function') return null;
    if (venvLoading) return venvStatus;
    const myEpoch = epoch;
    venvLoading = true;
    venvError = '';
    renderVenvPanel();
    if (currentFile) renderViewer();
    try {
      const res = await rpc.host('webui.venv.status', {});
      if (myEpoch !== epoch) return null;
      venvStatus = res;
      venvError = '';
      return res;
    } catch (error) {
      if (myEpoch === epoch) {
        if (error?.status === 401) onUnauthorized(error);
        venvError = quiet ? '' : (humanizeError(error) || '无法读取可选依赖状态');
      }
      return null;
    } finally {
      venvLoading = false;
      if (myEpoch === epoch) {
        renderVenvPanel();
        if (currentFile) renderViewer();
      }
    }
  }

  async function mutateVenv(action, group) {
    if (venvBusy || typeof rpc?.host !== 'function') return false;
    const myEpoch = epoch;
    venvBusy = true;
    venvConfirmKey = null;
    venvError = '';
    const isInstall = action === 'install';
    setStatus(isInstall ? `正在安装可选依赖 (${group}) 到 WebUI 专用 venv…` : `正在移除可选依赖 (${group})…`);
    renderVenvPanel();
    if (currentFile) renderViewer();
    try {
      const method = isInstall ? 'webui.venv.install' : 'webui.venv.uninstall';
      const timeout = isInstall ? VENV_INSTALL_TIMEOUT_MS : VENV_UNINSTALL_TIMEOUT_MS;
      const res = await rpc.host(method, {group, confirm: true}, timeout);
      if (myEpoch !== epoch) return false;
      if (res?.status) venvStatus = res.status;
      venvLogText = String(res?.output || '');
      setStatus(isInstall ? `已安装 ${group} 可选预览依赖` : `已移除 ${group} 可选依赖`, 'is-ok');
      return true;
    } catch (error) {
      if (myEpoch !== epoch) return false;
      if (error?.data?.output) venvLogText = String(error.data.output);
      handleError(error, isInstall ? '安装可选依赖失败' : '移除可选依赖失败');
      return false;
    } finally {
      venvBusy = false;
      if (myEpoch === epoch) {
        renderVenvPanel();
        if (currentFile) renderViewer();
      }
    }
  }

  async function extractDocumentPreview(path) {
    if (docExtracting) return false;
    const myEpoch = epoch;
    docExtracting = true;
    setStatus('正在提取文档预览…');
    renderViewer();
    try {
      const data = await rpc.call('webui.venv.extract_preview', {path}, VENV_EXTRACT_TIMEOUT_MS);
      if (myEpoch !== epoch || currentFile?.path !== path) return false;
      docPreview = {path, data};
      setStatus('');
      return true;
    } catch (error) {
      if (myEpoch !== epoch) return false;
      if (error?.data?.code === 'webui_venv_missing_group') {
        void refreshVenvStatus({quiet: true});
      }
      handleError(error, '文档预览提取失败');
      return false;
    } finally {
      docExtracting = false;
      if (myEpoch === epoch) renderViewer();
    }
  }

  function makeConfirmButtons(key, idleLabel, confirmLabel, onConfirm, danger = false) {
    const wrap = el(doc, 'div', 'wf-inline-actions');
    if (venvConfirmKey === key) {
      const yes = el(doc, 'button', danger ? 'danger' : 'primary', confirmLabel);
      yes.type = 'button';
      yes.disabled = venvBusy;
      yes.onclick = () => void onConfirm();
      const no = el(doc, 'button', '', '取消');
      no.type = 'button';
      no.disabled = venvBusy;
      no.onclick = () => {
        venvConfirmKey = null;
        renderVenvPanel();
        if (currentFile) renderViewer();
      };
      wrap.append(yes, no);
    } else {
      const btn = el(doc, 'button', danger ? 'danger' : '', idleLabel);
      btn.type = 'button';
      btn.disabled = venvBusy;
      btn.onclick = () => {
        venvConfirmKey = key;
        renderVenvPanel();
        if (currentFile) renderViewer();
      };
      wrap.append(btn);
    }
    return wrap;
  }

  function renderVenvPanel() {
    if (!refs.venvPanel || refs.venvPanel.hidden) return;
    if (refs.venvSummary) {
      if (venvLoading && !venvStatus) {
        refs.venvSummary.textContent = '正在检测宿主 python3 与专用 venv…';
      } else if (venvError) {
        refs.venvSummary.textContent = venvError;
      } else if (!venvStatus) {
        refs.venvSummary.textContent = '尚未检测。';
      } else if (!venvStatus.python3_available) {
        refs.venvSummary.textContent = '未检测到宿主 python3；基础文件浏览、编辑与图片预览不受影响。';
      } else if (!venvStatus.venv_module_available) {
        refs.venvSummary.textContent = `已检测到 ${venvStatus.python3_version || 'python3'}，但缺少 venv 模块（如 python3-venv）。`;
      } else {
        const stateText = venvStatus.exists ? `专用 venv 已就绪：${venvStatus.venv_dir}` : '专用 venv 未创建（启用任一扩展时按需创建）';
        refs.venvSummary.textContent = `${venvStatus.python3_version || 'python3'} · ${stateText}`;
      }
    }
    if (refs.venvGroups) {
      const nodes = [];
      const groups = Array.isArray(venvStatus?.groups) ? venvStatus.groups : [];
      const canInstall = !!venvStatus?.python3_available && !!venvStatus?.venv_module_available;
      for (const g of groups) {
        const row = el(doc, 'div', 'wf-venv-row');
        const info = el(doc, 'div', 'wf-venv-info');
        const titleRow = el(doc, 'div', 'wf-venv-title');
        titleRow.append(
          el(doc, 'strong', '', g.label || g.id),
          el(doc, 'span', g.installed ? 'badge is-ok' : 'badge', g.installed ? '已安装' : '未安装'),
        );
        const pkgs = Array.isArray(g.packages) ? g.packages.join(', ') : '';
        info.append(titleRow, el(doc, 'span', 'hint', `${g.description || ''} (${pkgs})`));
        row.append(info);
        if (g.installed) {
          row.append(makeConfirmButtons(`uninstall:${g.id}`, '卸载', '确认卸载', () => mutateVenv('uninstall', g.id), true));
        } else if (canInstall) {
          row.append(makeConfirmButtons(`install:${g.id}`, '安装', '确认安装到 venv', () => mutateVenv('install', g.id)));
        }
        nodes.push(row);
      }
      refs.venvGroups.replaceChildren(...nodes);
    }
    if (refs.venvRemoveAll) {
      const showAll = !!venvStatus?.exists;
      refs.venvRemoveAll.hidden = !showAll;
      refs.venvRemoveAll.disabled = venvBusy;
      refs.venvRemoveAll.textContent = venvConfirmKey === 'uninstall:all' ? '确认删除整个 venv' : '删除 venv';
    }
    if (refs.venvLog) {
      refs.venvLog.hidden = !venvLogText;
      refs.venvLog.textContent = venvLogText;
    }
  }

  function renderDocPreviewBox(file, ext, groupId) {
    const box = el(doc, 'div', 'wf-doc-box');
    const groupInfo = Array.isArray(venvStatus?.groups)
      ? venvStatus.groups.find(g => g.id === groupId)
      : null;

    if (docPreview && docPreview.path === file.path) {
      const data = docPreview.data || {};
      const header = el(doc, 'p', 'hint wf-doc-meta');
      const parts = [`${ext.toUpperCase()} 文本提取`];
      if (data.title) parts.push(data.title);
      if (Number.isFinite(data.total_sections)) parts.push(`共 ${data.total_sections} 节`);
      if (data.truncated) parts.push('已截断');
      header.textContent = parts.join(' · ');
      box.append(header);
      const sections = Array.isArray(data.sections) ? data.sections : [];
      for (const sec of sections) {
        const card = el(doc, 'section', 'wf-doc-section');
        card.append(el(doc, 'h4', 'wf-doc-section-title', sec.label || '内容'));
        card.append(boundedPre(doc, String(sec.text ?? ''), 'wf-doc-section-text'));
        box.append(card);
      }
      return box;
    }

    if (venvLoading && !venvStatus) {
      box.append(el(doc, 'p', 'hint', '正在检查可选文档预览依赖…'));
      return box;
    }
    if (venvStatus && !venvStatus.python3_available) {
      box.append(el(doc, 'p', 'hint', `未检测到宿主 python3，无法在页内提取 ${ext.toUpperCase()} 文本；基础文件浏览、编辑与图片预览不受影响。`));
      return box;
    }
    if (venvStatus && !venvStatus.venv_module_available) {
      box.append(el(doc, 'p', 'hint', `宿主 python3 缺少 venv 模块，无法安装可选 ${groupId} 预览依赖。`));
      return box;
    }
    if (groupInfo?.installed) {
      const bar = el(doc, 'div', 'wf-optin-card');
      bar.append(el(doc, 'p', 'hint', `可选 ${groupInfo.label} 依赖已就绪，可按需提取文本/表格用于页内浏览。`));
      const btn = el(doc, 'button', 'primary', docExtracting ? '提取中…' : '提取文本预览');
      btn.type = 'button';
      btn.disabled = docExtracting;
      btn.onclick = () => void extractDocumentPreview(file.path);
      bar.append(btn);
      box.append(bar);
      return box;
    }

    const card = el(doc, 'div', 'wf-optin-card');
    const pkgs = Array.isArray(groupInfo?.packages) ? groupInfo.packages.join(', ') : (groupId === 'pdf' ? 'pypdf' : 'python-docx, openpyxl, python-pptx');
    card.append(
      el(doc, 'p', 'wf-optin-title', `${ext.toUpperCase()} 预览需要可选 Python 依赖`),
      el(doc, 'p', 'hint', `纯 Rust/JS 不内置该格式解析；启用后仅安装 ${pkgs} 到 WebUI 专用 venv（默认未安装）。`),
    );
    if (venvStatus) {
      card.append(makeConfirmButtons(
        `install:${groupId}`,
        `启用 ${groupInfo?.label || groupId}`,
        '确认安装到 WebUI venv',
        async () => {
          const ok = await mutateVenv('install', groupId);
          if (ok && currentFile?.path === file.path) void extractDocumentPreview(file.path);
        },
      ));
    } else {
      const checkBtn = el(doc, 'button', '', '检查可选依赖');
      checkBtn.type = 'button';
      checkBtn.onclick = () => void refreshVenvStatus();
      card.append(checkBtn);
    }
    box.append(card);
    return box;
  }

  function renderViewer() {
    if (!refs.viewer) return;
    const hasFile = !!currentFile;
    if (refs.viewerEmpty) refs.viewerEmpty.hidden = hasFile;
    if (refs.viewerHead) refs.viewerHead.hidden = !hasFile;
    if (refs.conflictBanner) {
      refs.conflictBanner.hidden = !hasFile || !conflictActive;
      if (refs.conflictText && conflictActive) {
        refs.conflictText.textContent = '磁盘文件已变更，当前编辑内容尚未写入。';
      }
    }
    if (!hasFile) {
      if (refs.viewerBody) refs.viewerBody.replaceChildren();
      if (refs.editorWrap) refs.editorWrap.hidden = true;
      return;
    }

    const ext = normalizedDocExt(currentFile.path, currentFile.media);
    const isMarkdown = ext === 'md' || ext === 'markdown';
    const isSvg = ext === 'svg' && currentFile.encoding === 'utf8';
    const isRasterImage = currentFile.encoding !== 'utf8' && IMAGE_INLINE_EXTS.has(ext);
    const showingImage = isRasterImage || (isSvg && !svgRaw);
    const showingCode = currentFile.encoding === 'utf8' && (!isMarkdown || markdownRaw) && (!isSvg || svgRaw);
    const detected = detectLanguage(currentFile.path);
    const lineCount = currentFile.encoding === 'utf8'
      ? String(editing ? draftText : (currentFile.content ?? '')).split('\n').length
      : null;
    const dirty = hasDirty();

    if (refs.viewerPath) {
      refs.viewerPath.textContent = currentFile.path;
      refs.viewerPath.title = currentFile.path;
    }
    if (refs.viewerMeta) {
      const parts = [];
      if (currentFile.encoding === 'utf8') {
        parts.push(detected.label);
        if (lineCount !== null) parts.push(`${lineCount} 行`);
      } else if (isRasterImage) {
        parts.push(ext.toUpperCase());
        if (imageDimensions) parts.push(`${imageDimensions.width} × ${imageDimensions.height} px`);
      } else if (currentFile.media?.mime) {
        parts.push(currentFile.media.mime);
      }
      parts.push(formatFileBytes(currentFile.bytes));
      if (isSvg && imageDimensions && !svgRaw) parts.push(`${imageDimensions.width} × ${imageDimensions.height} px`);
      if (currentFile.truncated && !currentFile.binary) parts.push('分段只读');
      else if (!currentFile.writable && currentFile.encoding === 'utf8') parts.push('只读');
      refs.viewerMeta.textContent = parts.join(' · ');
    }
    if (refs.viewerDirty) refs.viewerDirty.hidden = !dirty;

    if (refs.viewerActions) {
      const btns = [];
      if (editing) {
        const wrapBtn = el(doc, 'button', wordWrap ? 'is-active' : '', wordWrap ? '不换行' : '换行');
        wrapBtn.type = 'button';
        wrapBtn.onclick = () => {
          wordWrap = !wordWrap;
          renderViewer();
        };
        const saveBtn = el(doc, 'button', 'primary', saving ? '保存中…' : '保存');
        saveBtn.type = 'button';
        saveBtn.id = 'wf-save-btn';
        saveBtn.disabled = saving || !dirty;
        saveBtn.onclick = () => void saveEntry();
        const cancelBtn = el(doc, 'button', '', '放弃');
        cancelBtn.type = 'button';
        cancelBtn.id = 'wf-discard-btn';
        cancelBtn.disabled = saving;
        cancelBtn.onclick = () => {
          if (!guardDirty('退出编辑')) return;
          draftText = String(currentFile.content ?? '');
          editing = false;
          conflictActive = false;
          setStatus('');
          renderViewer();
        };
        btns.push(wrapBtn, saveBtn, cancelBtn);
      } else {
        if (isMarkdown && currentFile.encoding === 'utf8') {
          const modeBtn = el(doc, 'button', '', markdownRaw ? '渲染' : '源码');
          modeBtn.type = 'button';
          modeBtn.onclick = () => {
            markdownRaw = !markdownRaw;
            renderViewer();
          };
          btns.push(modeBtn);
        }
        if (isSvg) {
          const modeBtn = el(doc, 'button', '', svgRaw ? '预览' : '源码');
          modeBtn.type = 'button';
          modeBtn.onclick = () => {
            svgRaw = !svgRaw;
            renderViewer();
          };
          btns.push(modeBtn);
        }
        if (showingImage && currentFile._imageUrl && !imageLoadError) {
          const zoomBtn = el(doc, 'button', imageActualSize ? 'is-active' : '', imageActualSize ? '适应' : '原图');
          zoomBtn.type = 'button';
          zoomBtn.onclick = () => {
            imageActualSize = !imageActualSize;
            renderViewer();
          };
          btns.push(zoomBtn);
        }
        if (showingCode) {
          const wrapBtn = el(doc, 'button', wordWrap ? 'is-active' : '', wordWrap ? '不换行' : '换行');
          wrapBtn.type = 'button';
          wrapBtn.onclick = () => {
            wordWrap = !wordWrap;
            renderViewer();
          };
          btns.push(wrapBtn);
        }
        if (currentFile.encoding === 'utf8' && globalThis.navigator?.clipboard?.writeText) {
          const isCopied = copiedPath === currentFile.path;
          const copyBtn = el(doc, 'button', '', isCopied ? '已复制' : '复制');
          copyBtn.type = 'button';
          copyBtn.onclick = () => {
            const p = currentFile.path;
            void globalThis.navigator.clipboard.writeText(String(currentFile.content ?? '')).then(() => {
              copiedPath = p;
              if (copyTimer) clearTimeout(copyTimer);
              copyTimer = setTimeout(() => { copiedPath = null; renderViewer(); }, 1500);
              renderViewer();
            }).catch(() => {});
          };
          btns.push(copyBtn);
        }
        if (currentFile.writable && currentFile.encoding === 'utf8' && state?.capabilities?.has?.('workspace.files.write') === true) {
          const editBtn = el(doc, 'button', '', '编辑');
          editBtn.type = 'button';
          editBtn.id = 'wf-edit-btn';
          editBtn.onclick = () => {
            draftText = String(currentFile.content ?? '');
            editing = true;
            conflictActive = false;
            renderViewer();
            refs.editor?.focus?.();
          };
          btns.push(editBtn);
        }
        const reloadBtn = el(doc, 'button', '', '重读');
        reloadBtn.type = 'button';
        reloadBtn.onclick = () => void openEntry(currentFile.path, {force: true});
        btns.push(reloadBtn);
      }
      refs.viewerActions.replaceChildren(...btns);
    }

    if (editing) {
      if (refs.viewerBody) refs.viewerBody.hidden = true;
      if (refs.editorWrap) refs.editorWrap.hidden = false;
      if (refs.editor && refs.editor.value !== draftText) {
        refs.editor.value = draftText;
      }
      syncEditorHighlight();
      if (typeof globalThis.requestAnimationFrame === 'function') {
        globalThis.requestAnimationFrame(syncEditorScroll);
      }
      return;
    }

    if (refs.editorWrap) refs.editorWrap.hidden = true;
    if (!refs.viewerBody) return;
    refs.viewerBody.hidden = false;
    refs.viewerBody.classList.toggle('is-code-surface', showingCode);
    refs.viewerBody.classList.toggle('is-image-surface', showingImage);

    const nodes = [];
    if (showingImage) {
      if (imageLoadError) {
        nodes.push(el(doc, 'p', 'hint wf-pad-note', '图片解码失败或浏览器不支持该格式。'));
      } else if (currentFile._imageUrl) {
        const stage = el(doc, 'div', imageActualSize ? 'wf-image-stage is-actual' : 'wf-image-stage');
        const img = el(doc, 'img', imageActualSize ? 'wf-image-preview is-actual' : 'wf-image-preview');
        img.src = currentFile._imageUrl;
        img.alt = currentFile.path;
        img.decoding = 'async';
        const targetPath = currentFile.path;
        img.onload = () => {
          if (currentFile?.path !== targetPath) return;
          const w = Number(img.naturalWidth || 0);
          const h = Number(img.naturalHeight || 0);
          if (w > 0 && h > 0 && (!imageDimensions || imageDimensions.width !== w || imageDimensions.height !== h)) {
            imageDimensions = {width: w, height: h};
            if (refs.viewerMeta && !refs.viewerMeta.textContent.includes(`${w} × ${h}`)) {
              refs.viewerMeta.textContent = `${isSvg ? 'SVG' : ext.toUpperCase()} · ${w} × ${h} px · ${formatFileBytes(currentFile.bytes)}`;
            }
          }
        };
        img.onerror = () => {
          if (currentFile?.path !== targetPath) return;
          imageLoadError = true;
          renderViewer();
        };
        stage.append(img);
        nodes.push(stage);
      } else if (Number(currentFile.bytes) > IMAGE_MAX_BYTES) {
        nodes.push(el(doc, 'p', 'hint wf-pad-note', `图片超过 ${formatFileBytes(IMAGE_MAX_BYTES)} 页内预览上限。`));
      } else {
        nodes.push(el(doc, 'p', 'hint wf-pad-note', '正在加载图片…'));
      }
    } else if (currentFile.encoding === 'utf8') {
      const content = String(currentFile.content ?? '');
      if (isMarkdown && !markdownRaw) {
        nodes.push(markdown(doc, content));
      } else {
        const built = buildCodeViewer(doc, content, currentFile.path, {wrap: wordWrap});
        nodes.push(built.node);
        if (built.capped) {
          nodes.push(el(doc, 'p', 'hint wf-pad-note', '文件较长，已对前段语法高亮以保持流畅。'));
        }
      }
      if (currentFile.has_more) {
        const more = el(doc, 'button', 'wf-load-more', `继续加载（已读 ${formatFileBytes(currentFile.next_offset)} / ${formatFileBytes(currentFile.bytes)}）`);
        more.type = 'button';
        more.onclick = () => void loadMoreText();
        nodes.push(more);
      }
    } else if (DOC_GROUP_BY_EXT.has(ext)) {
      nodes.push(renderDocPreviewBox(currentFile, ext, DOC_GROUP_BY_EXT.get(ext)));
    } else {
      nodes.push(el(doc, 'p', 'hint wf-pad-note', `二进制或非 UTF-8 文件（${formatFileBytes(currentFile.bytes)}），暂不支持页内文本编辑。`));
    }
    refs.viewerBody.replaceChildren(...nodes);
  }

  function bind() {
    if (refs.filter) {
      refs.filter.oninput = () => {
        filterText = refs.filter.value || '';
        renderTree();
      };
    }
    if (refs.refreshBtn) {
      refs.refreshBtn.onclick = async () => {
        const openDirs = Array.from(expanded);
        dirs.clear();
        for (const d of openDirs) await fetchDirectory(d, {force: true});
      };
    }
    if (refs.newBtn) {
      refs.newBtn.onclick = () => {
        if (!refs.newBar) return;
        refs.newBar.hidden = !refs.newBar.hidden;
        if (!refs.newBar.hidden) refs.newPath?.focus?.();
      };
    }
    if (refs.newCancel) {
      refs.newCancel.onclick = () => {
        if (refs.newBar) refs.newBar.hidden = true;
        if (refs.newPath) refs.newPath.value = '';
      };
    }
    if (refs.newForm) {
      refs.newForm.onsubmit = event => {
        event.preventDefault();
        void createEntry(refs.newPath?.value || '');
      };
    }
    if (refs.venvToggle) {
      refs.venvToggle.onclick = () => {
        if (!refs.venvPanel) return;
        const willOpen = refs.venvPanel.hidden;
        refs.venvPanel.hidden = !willOpen;
        refs.venvToggle.setAttribute('aria-expanded', String(willOpen));
        if (willOpen) {
          renderVenvPanel();
          if (!venvStatus && !venvLoading) void refreshVenvStatus();
        }
      };
    }
    if (refs.venvRefresh) {
      refs.venvRefresh.onclick = () => void refreshVenvStatus();
    }
    if (refs.venvRemoveAll) {
      refs.venvRemoveAll.onclick = () => {
        if (venvConfirmKey === 'uninstall:all') {
          void mutateVenv('uninstall', 'all');
        } else {
          venvConfirmKey = 'uninstall:all';
          renderVenvPanel();
        }
      };
    }
    if (refs.conflictReload) {
      refs.conflictReload.onclick = () => {
        if (currentFile) void openEntry(currentFile.path, {force: true});
      };
    }
    if (refs.editor) {
      const updateEditorState = () => {
        draftText = refs.editor.value;
        const dirty = hasDirty();
        if (refs.viewerDirty) refs.viewerDirty.hidden = !dirty;
        const saveBtn = byId('wf-save-btn');
        if (saveBtn) saveBtn.disabled = saving || !dirty;
        syncEditorHighlight();
      };
      refs.editor.oninput = updateEditorState;
      refs.editor.addEventListener?.('scroll', syncEditorScroll, {passive: true});
      refs.editor.addEventListener?.('mouseup', syncEditorScroll, {passive: true});
      refs.editor.addEventListener?.('click', () => { syncEditorScroll(); syncEditorCursorFooter(); });
      refs.editor.addEventListener?.('keyup', () => { syncEditorScroll(); syncEditorCursorFooter(); });
      refs.editor.addEventListener?.('keydown', event => {
        if ((event.ctrlKey || event.metaKey) && event.key?.toLowerCase?.() === 's') {
          event.preventDefault();
          if (hasDirty() && !saving) void saveEntry();
          return;
        }
        if (event.key === 'Tab' && Number.isFinite(refs.editor.selectionStart) && Number.isFinite(refs.editor.selectionEnd)) {
          event.preventDefault();
          const unit = indentUnitFor(detectLanguage(currentFile?.path).id);
          const start = refs.editor.selectionStart;
          const end = refs.editor.selectionEnd;
          const val = refs.editor.value;
          if (event.shiftKey) {
            const lineStart = val.lastIndexOf('\n', Math.max(0, start - 1)) + 1;
            const prefix = val.slice(lineStart, lineStart + unit.length);
            const remove = prefix === unit ? unit.length : (val[lineStart] === '\t' || val[lineStart] === ' ' ? 1 : 0);
            if (remove > 0) {
              refs.editor.value = val.slice(0, lineStart) + val.slice(lineStart + remove);
              refs.editor.selectionStart = Math.max(lineStart, start - remove);
              refs.editor.selectionEnd = Math.max(lineStart, end - remove);
              updateEditorState();
            }
          } else {
            refs.editor.value = val.slice(0, start) + unit + val.slice(end);
            refs.editor.selectionStart = refs.editor.selectionEnd = start + unit.length;
            updateEditorState();
          }
        }
      });
    }
  }

  function ensureLoaded() {
    if (!syncCapabilities()) return;
    if (!rootLoaded) void fetchDirectory('');
  }

  function reset() {
    epoch++;
    revokeImageUrl();
    rootLoaded = false;
    filterText = '';
    dirs.clear();
    expanded.clear();
    expanded.add('');
    loadingDirs.clear();
    openToken++;
    if (copyTimer) { clearTimeout(copyTimer); copyTimer = null; }
    copiedPath = null;
    currentFile = null;
    editing = false;
    markdownRaw = false;
    svgRaw = false;
    imageActualSize = false;
    imageDimensions = null;
    imageLoadError = false;
    draftText = '';
    saving = false;
    conflictActive = false;
    docPreview = null;
    docExtracting = false;
    venvStatus = null;
    venvLoading = false;
    venvBusy = false;
    venvLogText = '';
    venvConfirmKey = null;
    venvError = '';
    if (refs.filter) refs.filter.value = '';
    if (refs.newBar) refs.newBar.hidden = true;
    if (refs.newPath) refs.newPath.value = '';
    if (refs.venvPanel) refs.venvPanel.hidden = true;
    if (refs.venvToggle) refs.venvToggle.setAttribute('aria-expanded', 'false');
    if (refs.tree) refs.tree.replaceChildren();
    setStatus('');
    renderViewer();
  }

  bind();
  syncCapabilities();
  renderViewer();

  return {
    ensureLoaded,
    syncCapabilities,
    fetchDirectory,
    toggleDir,
    openEntry,
    saveEntry,
    createEntry,
    refreshVenvStatus,
    extractDocumentPreview,
    hasDirty,
    reset,
    state: () => ({
      rootLoaded,
      currentFile,
      editing,
      draftText,
      conflictActive,
      venvStatus,
      docPreview,
    }),
  };
}
