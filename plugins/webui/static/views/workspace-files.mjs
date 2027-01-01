// Right-pane independent Space switcher & workspace-confined file explorer/editor.
//
// Design boundaries (#14, #16):
// - Core supplies only display-agnostic bytes, SHA-256 digests, and extension/MIME hints.
// - All native viewing & editing (tree, syntax highlight, Markdown, images, CAS editor)
//   run in pure Rust + JS without requiring Python.
// - Space selection stays strictly in memory (no browser persistence per boundary policy).

import {humanizeError} from '../rpc.mjs';
import {bindTabStrip} from './tabs.mjs';
import {cancelStatusAutoClear, scheduleStatusAutoClear, STATUS_AUTO_CLEAR_MS} from './dom.mjs';
import {el, markdown} from '../renderers/safe.mjs';
import {copyPlainText} from '../renderers/messages.mjs';
import {buildCodeViewer, detectLanguage, indentUnitFor, renderHighlightBackdrop, HIGHLIGHT_BACKDROP_MAX_CHARS} from '../renderers/code-highlight.mjs';
import {
  OFFICE_PREVIEW_MAX_BYTES,
  OFFICE_PREVIEW_EXTS,
  PDF_PREVIEW_MAX_BYTES,
  RICH_OFFICE_EXTS,
  SHEET_PREVIEW_EXTS,
  mountDocxPreview,
  mountPdfPreview,
  mountPptxPreview,
  renderOfficePreview,
} from './document-preview.mjs';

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
const IMAGE_CHUNK_BYTES = 384 * 1024;
const IMAGE_MAX_BYTES = 8 * 1024 * 1024;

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

// Resolve only workspace-relative references. The core still authorizes each read.
function markdownPath(documentPath, destination) {
  let relative;
  try {
    relative = decodeURIComponent(destination.split(/[?#]/, 1)[0]).replaceAll('\\', '/');
  } catch { return null; }
  if (!relative || relative.startsWith('/') || /[:\x00-\x1f\x7f]/.test(relative)) return null;
  const parts = documentPath.split('/').slice(0, -1);
  for (const segment of relative.split('/')) {
    if (!segment || segment === '.') continue;
    if (segment === '..') {
      if (!parts.length) return null;
      parts.pop();
    } else parts.push(segment);
  }
  return parts.join('/') || null;
}

function base64Bytes(value) {
  const raw = globalThis.atob(String(value || ''));
  const bytes = new Uint8Array(raw.length);
  for (let i = 0; i < raw.length; i++) bytes[i] = raw.charCodeAt(i);
  return bytes;
}

function base64ChunksToBlobUrl(chunks, mime, urlApi = globalThis.URL) {
  const type = mime || 'application/octet-stream';
  if (!urlApi || typeof urlApi.createObjectURL !== 'function' || typeof globalThis.atob !== 'function' || typeof globalThis.Blob !== 'function') {
    return {url: `data:${type};base64,${chunks.join('')}`, revoke: false};
  }
  const parts = chunks.filter(Boolean).map(base64Bytes);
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
 * Only the selected panel is visible, including capability-gated panels.
 */
export function createInspectorSpaceController({
  nav, scrollPrev, scrollNext,
  sessionBtn,
  filesBtn,
  terminalBtn = null,
  browserBtn = null,
  sessionSpace,
  filesSpace,
  terminalSpace = null,
  browserSpace = null,
  onChange = () => {},
} = {}) {
  let active = 'files';
  const spaces = [
    ['files', filesBtn, filesSpace], ['session', sessionBtn, sessionSpace],
    ['terminal', terminalBtn, terminalSpace], ['browser', browserBtn, browserSpace],
  ];
  const syncTabs = bindTabStrip(nav, spaces.map(([,btn])=>btn).filter(Boolean), {
    document:nav?.ownerDocument ?? globalThis.document, scrollPrev, scrollNext,
  });

  function visibleSpaces() {
    return spaces.filter(([,btn]) => btn && !btn.hidden).map(([name]) => name);
  }

  function apply({focus = false, notify = true} = {}) {
    for (const [name, btn, panel] of spaces) {
      const selected = name === active;
      if (panel) panel.hidden = !selected;
      if (!btn) continue;
      btn.classList.toggle('is-active', selected);
    }
    const selected = spaces.find(([name])=>name===active)?.[1];
    syncTabs(selected, true);
    if (focus) selected?.focus();
    if (notify) onChange(active);
  }

  function select(space, opts = {}) {
    const next = visibleSpaces().includes(space) ? space : 'session';
    if (next === active && !opts.force) return active;
    active = next;
    apply(opts);
    return active;
  }

  for (const [name, btn] of spaces) {
    if (btn) btn.onclick = () => select(name);
  }
  apply({notify: false});

  return {
    current: () => active,
    sync() {
      if (!visibleSpaces().includes(active)) select('files');
    },
    select,
    reset() {
      select('files', {notify: false, force: true});
    },
  };
}

/**
 * Workspace-confined file browser, native pure Rust/JS viewer, and CAS text editor.
 */
export function createWorkspaceFilesView(state, {
  rpc,
  onFileHistory,
  document: doc = globalThis.document,
  urlApi = globalThis.URL,
  docxLoader,
  pptxLoader,
  confirmDiscard = message => (typeof globalThis.confirm === 'function' ? globalThis.confirm(message) : true),
  onUnauthorized = () => {},
} = {}) {
  const byId = id => doc.getElementById(id);
  const refs = {
    unavailable: byId('wf-unavailable'),
    shell: byId('wf-shell'),
    filter: byId('wf-filter'),
    refreshBtn: byId('wf-refresh'),
    copyBtn: byId('wf-copy'),
    downloadBtn: byId('wf-download'),
    newBtn: byId('wf-new-btn'),
    treeToggle: byId('wf-tree-toggle'),
    newBar: byId('wf-new-bar'),
    newForm: byId('wf-new-form'),
    newPath: byId('wf-new-path'),
    newKind: byId('wf-new-kind'),
    newSubmit: byId('wf-new-submit'),
    newCancel: byId('wf-new-cancel'),
    status: byId('wf-status'),
    tree: byId('wf-tree'),
    viewer: byId('wf-viewer'),
    viewerEmpty: byId('wf-viewer-empty'),
    viewerHead: byId('wf-viewer-head'),
    viewerPath: byId('wf-viewer-path'),
    viewerMeta: byId('wf-viewer-meta'),
    viewerDirty: byId('wf-viewer-dirty'),
    viewerActions: byId('wf-viewer-actions'),
    viewerToggle: byId('wf-viewer-toggle'),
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
  let pendingRootLoad = false;
  let rootLoadAttempted = false;
  let filterText = '';
  const dirs = new Map(); // dirPath -> {entries, truncated, total_seen}
  const expanded = new Set(['']);
  const loadingDirs = new Set();

  let readToken = 0;
  let openToken = 0;
  let inspectToken = 0;
  let currentFile = null; // {path, bytes, sha256, encoding, content, binary, truncated, has_more, next_offset, writable, media}
  let readFailure = null;
  let editing = false;
  let markdownRaw = false;
  let svgRaw = false;
  let treeCollapsed = false;
  let viewerCollapsed = true;
  let wordWrap = false;
  let imageActualSize = false;
  let imageDimensions = null; // {width, height} | null
  let imageLoadError = false;
  let creating = false;
  let draftText = '';
  let savedEditorText = '';
  let useCrlf = false;
  let savingToken = 0;
  let loadingMoreToken = 0;
  let conflictActive = false;
  const isSaving = () => savingToken !== 0 && savingToken === openToken;
  const isLoadingMore = () => loadingMoreToken !== 0 && loadingMoreToken === openToken;
  let activeObjectUrl = null;
  let activeDocHandle = null;
  let docPreviewLoading = false;
  let docPreviewError = '';
  let docInspected = null;
  let docBinaryBytes = null;
  let docRichFallback = false;

  function disposeDocPreview() {
    if (activeDocHandle) {
      try { activeDocHandle.dispose?.(); } catch { /* ignore */ }
      activeDocHandle = null;
    }
  }

  function revokeImageUrl() {
    disposeDocPreview();
    if (activeObjectUrl && urlApi && typeof urlApi.revokeObjectURL === 'function') {
      try { urlApi.revokeObjectURL(activeObjectUrl); } catch { /* ignore */ }
    }
    activeObjectUrl = null;
  }

  function setStatus(msg, tone = '', options = null) {
    if (!refs.status) return;
    const text = msg || '';
    const className = tone ? `status ${tone}` : 'status';
    refs.status.textContent = text;
    refs.status.className = className;
    const delayMs = options && typeof options.autoClearMs === 'number'
      ? options.autoClearMs
      : (tone === 'is-ok' && text ? STATUS_AUTO_CLEAR_MS : 0);
    if (delayMs > 0 && text) scheduleStatusAutoClear(refs.status, text, className, delayMs);
    else cancelStatusAutoClear(refs.status);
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

  function resetDraft(content) {
    // A textarea exposes LF even when the source uses CRLF.
    useCrlf = content.includes('\r\n') && !/[\r\n]/.test(content.replaceAll('\r\n', ''));
    savedEditorText = content.replace(/\r\n?/g, '\n');
    draftText = savedEditorText;
  }

  function hasDirty() {
    return editing && currentFile !== null && draftText !== savedEditorText;
  }

  function setPaneToggle(button, expanded, collapseLabel, expandLabel) {
    if (!button) return;
    const label = expanded ? collapseLabel : expandLabel;
    button.setAttribute('aria-expanded', String(expanded));
    button.title = label;
    button.setAttribute('aria-label', label);
  }

  function applyPaneLayout() {
    if (refs.shell) {
      refs.shell.classList.toggle('is-tree-collapsed', treeCollapsed);
      refs.shell.classList.toggle('is-viewer-collapsed', viewerCollapsed);
    }
    if (refs.viewer) refs.viewer.classList.toggle('is-collapsed', viewerCollapsed);
    setPaneToggle(refs.treeToggle, !treeCollapsed, '折叠文件列表', '展开文件列表');
    setPaneToggle(refs.viewerToggle, !viewerCollapsed, '折叠预览与编辑', '展开预览与编辑');
  }

  function toggleTreePane() {
    treeCollapsed = !treeCollapsed;
    applyPaneLayout();
    if (!treeCollapsed) ensureLoaded();
  }

  function toggleViewerPane() {
    viewerCollapsed = !viewerCollapsed;
    applyPaneLayout();
  }

  function guardDirty(reason) {
    if (!hasDirty()) return true;
    return confirmDiscard(`${currentFile.path} 有未保存修改，确定放弃并${reason}？`);
  }

  function syncCapabilityDom() {
    const ready = supportsFiles() && hasWorkspaceScope();
    if (!ready) {
      rootLoadAttempted = false;
    }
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
      const canMkdir = state?.capabilities?.has?.('workspace.files.mkdir') === true;
      refs.newBtn.hidden = !(canWrite || canMkdir);
    }
    return ready;
  }

  function syncCapabilities({visible} = {}) {
    const ready = syncCapabilityDom();
    if (ready && (!rootLoaded || !dirs.has('')) && !loadingDirs.has('')) {
      const shouldAutoLoad = visible === true
        ? (pendingRootLoad || !rootLoadAttempted)
        : (visible === undefined && pendingRootLoad);
      if (shouldAutoLoad) {
        pendingRootLoad = false;
        rootLoadAttempted = true;
        void fetchDirectory('');
      }
    }
    return ready;
  }

  async function fetchDirectory(dirPath = '', {force = false} = {}) {
    if (!syncCapabilityDom()) return false;
    if (!force && dirs.has(dirPath)) return true;
    if (loadingDirs.has(dirPath)) return false;
    const myEpoch = epoch;
    loadingDirs.add(dirPath);
    if (dirPath === '') {
      pendingRootLoad = false;
      rootLoadAttempted = true;
    }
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
      if (myEpoch === epoch) {
        loadingDirs.delete(dirPath);
        renderTree();
      }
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
          if (item.dataset) item.dataset.loading = 'true';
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
        if (!isDir && (currentFile ?? readFailure)?.path === entry.path) {
          btn.classList.add('is-selected');
          btn.setAttribute('aria-current', 'true');
        }
        const icon = el(doc, 'span', 'wf-tree-icon', '');
        icon.setAttribute('aria-hidden', 'true');
        if (isDir) icon.dataset.state = isOpen ? 'open' : 'closed';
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
      const emptyLabel = query
        ? '无匹配'
        : (dirs.has('') ? '空目录' : '目录暂未加载，请点击刷新重试');
      list.append(el(doc, 'li', 'wf-tree-empty', emptyLabel));
    }
    refs.tree.replaceChildren(list);
  }

  async function toggleDir(dirPath) {
    if (expanded.has(dirPath)) {
      expanded.delete(dirPath);
      renderTree();
      return;
    }
    const myEpoch = epoch;
    expanded.add(dirPath);
    renderTree();
    const ok = await fetchDirectory(dirPath);
    if (!ok && myEpoch === epoch && !dirs.has(dirPath) && !loadingDirs.has(dirPath)) {
      expanded.delete(dirPath);
      renderTree();
    }
  }

  async function loadBinaryChunks(path, totalBytes, maxBytes, myEpoch, myToken, active = () => true) {
    if (totalBytes > maxBytes) return null;
    let offset = 0;
    const chunks = [];
    while (active()) {
      const part = await rpc.call('workspace.files.read', {
        path,
        encoding: 'base64',
        offset,
        omit_sha256: true,
        max_bytes: IMAGE_CHUNK_BYTES,
      });
      if (myEpoch !== epoch || myToken !== openToken || !active()) return null;
      if (Number(part?.bytes) > maxBytes || part?.next_offset > maxBytes) return null;
      chunks.push(part?.content || '');
      if (!part?.has_more) return chunks;
      if (!(Number(part.next_offset) > offset)) return null;
      offset = Number(part.next_offset);
    }
    return null;
  }

  function renderMarkdownFile(path, content) {
    const images = new Map(), urls = [];
    const myEpoch = epoch, myToken = openToken;
    let disposed = false;
    const active = () => !disposed && epoch === myEpoch && openToken === myToken;
    const observer = typeof IntersectionObserver === 'function' ? new IntersectionObserver(entries => {
      for (const {target, isIntersecting} of entries) {
        if (!isIntersecting) continue;
        observer.unobserve(target);
        show(target);
      }
    }, {root: refs.viewerBody, rootMargin: '240px'}) : null;
    activeDocHandle = {dispose() {
      disposed = true;
      observer?.disconnect();
      for (const url of urls) urlApi.revokeObjectURL(url);
    }};
    async function load(file) {
      const chunks = await loadBinaryChunks(file, null, IMAGE_MAX_BYTES, myEpoch, myToken, active);
      if (!chunks || !active()) return null;
      const built = base64ChunksToBlobUrl(chunks, IMAGE_MIME_BY_EXT.get(normalizedDocExt(file)), urlApi);
      if (built.revoke) urls.push(built.url);
      return built.url;
    }
    async function show(button) {
      if (!active()) return;
      const file = button.dataset.path;
      if (!images.has(file)) images.set(file, load(file).catch(error => {
        if (active() && error?.status === 401) onUnauthorized(error);
        return null;
      }));
      const url = await images.get(file);
      if (!active()) return;
      const label = button.textContent;
      const failed = () => { button.textContent = '图片无法预览 · ' + label; };
      if (!url) return failed();
      const img = el(doc, 'img');
      img.alt = label;
      img.decoding = 'async';
      img.onerror = failed;
      img.src = url;
      button.replaceChildren(img);
    }
    return markdown(doc, content, {localLink({url, text, image, title}) {
      const file = markdownPath(path, url);
      if (!file || (image && !IMAGE_MIME_BY_EXT.has(normalizedDocExt(file)))) return null;
      const button = el(doc, 'button', image ? 'wf-markdown-image' : 'wf-markdown-link', text || file);
      button.type = 'button';
      button.title = title || file;
      button.onclick = () => void openEntry(file);
      if (image) {
        button.dataset.path = file;
        if (observer) observer.observe(button);
        else show(button);
      }
      return button;
    }});
  }

  function base64ChunksToUint8Array(chunks) {
    const parts = [];
    let total = 0;
    for (const chunk of chunks) {
      if (!chunk) continue;
      const bytes = base64Bytes(chunk);
      parts.push(bytes);
      total += bytes.length;
    }
    const merged = new Uint8Array(total);
    let pos = 0;
    for (const p of parts) {
      merged.set(p, pos);
      pos += p.length;
    }
    return merged;
  }

  async function loadOfficeInspection(path, sheet, myEpoch, myToken) {
    if (myEpoch !== epoch || myToken !== openToken || currentFile?.path !== path) return;
    const myInspectToken = ++inspectToken;
    const keepSheetTabs = Boolean(sheet && docInspected?.kind === 'spreadsheet');
    if (keepSheetTabs) {
      setStatus(`正在切换工作表 ${sheet}…`);
    } else {
      docPreviewLoading = true;
      docPreviewError = '';
      renderViewer();
    }
    try {
      const params = sheet ? {path, sheet} : {path};
      const reply = await rpc.call('workspace.files.inspect_document', params);
      if (myEpoch !== epoch || myToken !== openToken || myInspectToken !== inspectToken || currentFile?.path !== path) return;
      const nextDoc = reply?.document ?? null;
      if (nextDoc) {
        docInspected = nextDoc;
        docPreviewError = '';
        if (keepSheetTabs) setStatus('');
      } else if (keepSheetTabs) {
        setStatus('未获取到目标工作表内容。', 'is-error');
      } else {
        docInspected = null;
        docPreviewError = '未获取到可预览的文档结构。';
      }
    } catch (error) {
      if (myEpoch !== epoch || myToken !== openToken || myInspectToken !== inspectToken || currentFile?.path !== path) return;
      if (error?.status === 401) {
        onUnauthorized(error);
        if (myEpoch !== epoch || myToken !== openToken || myInspectToken !== inspectToken || currentFile?.path !== path) return;
      }
      const msg = humanizeError(error) || '文档结构解析失败。';
      if (keepSheetTabs) {
        setStatus(msg, 'is-error');
      } else {
        docPreviewError = msg;
      }
    } finally {
      if (myEpoch === epoch && myToken === openToken && myInspectToken === inspectToken && currentFile?.path === path) {
        docPreviewLoading = false;
        renderViewer();
      }
    }
  }

  function syncEditorHighlight() {
    if (!editing || !currentFile) return;
    const lang = detectLanguage(currentFile.path);
    const useOverlay = !wordWrap && draftText.length <= HIGHLIGHT_BACKDROP_MAX_CHARS && !!refs.editorCode && !!refs.editorBackdrop;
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

  async function openExternal(path) {
    if (state?.capabilities?.has?.('workspace.files.open_external') !== true) {
      setStatus('当前 Core 不支持用系统默认程序打开文件。', 'is-error');
      return false;
    }
    try {
      await rpc.call('workspace.files.open_external', {path});
      setStatus('已请求系统默认程序打开 ' + path, '', {autoClearMs: STATUS_AUTO_CLEAR_MS});
      return true;
    } catch (error) {
      handleError(error, '系统打开失败');
      return false;
    }
  }

  async function openEntry(path, {force = false, startEdit = false} = {}) {
    const reason = path === currentFile?.path ? '重读磁盘版本' : '切换文件';
    if (!force && !guardDirty(reason)) return false;
    if (!syncCapabilityDom()) return false;
    const initialDraft = draftText;
    const myEpoch = epoch;
    const myReadToken = ++readToken;
    setStatus(`正在读取 ${path}…`);
    try {
      const extHint = normalizedDocExt(path);
      const binary = IMAGE_INLINE_EXTS.has(extHint) || extHint === 'pdf' || OFFICE_PREVIEW_EXTS.has(extHint);
      const res = await rpc.call('workspace.files.read', binary ? {path, omit_sha256:true} : {path});
      if (myEpoch !== epoch || myReadToken !== readToken) return false;
      if (draftText !== initialDraft && !guardDirty(reason)) {
        setStatus('');
        return false;
      }
      const myToken = ++openToken;
      inspectToken++;
      conflictActive = false;
      markdownRaw = false;
      svgRaw = false;
      imageActualSize = false;
      imageDimensions = null;
      imageLoadError = false;
      docPreviewLoading = false;
      docPreviewError = '';
      docInspected = null;
      docBinaryBytes = null;
      docRichFallback = false;
      revokeImageUrl();
      readFailure = null;
      currentFile = res;
      resetDraft(res?.encoding === 'utf8' ? String(res.content ?? '') : '');
      editing = !!(startEdit && res?.writable && res?.encoding === 'utf8');
      const ext = normalizedDocExt(path, res?.media);
      const isPdf = res?.encoding !== 'utf8' && ext === 'pdf';
      const isRichOffice = res?.encoding !== 'utf8' && RICH_OFFICE_EXTS.has(ext);
      const isSheetOffice = res?.encoding !== 'utf8'
        && SHEET_PREVIEW_EXTS.has(ext)
        && state?.capabilities?.has?.('workspace.files.inspect_document') === true;
      if (ext === 'svg' && res?.encoding === 'utf8') {
        const built = textToSvgBlobUrl(String(res.content ?? ''), urlApi);
        if (built.revoke) activeObjectUrl = built.url;
        currentFile = {...currentFile, _imageUrl: built.url};
      }
      if (viewerCollapsed) {
        viewerCollapsed = false;
        applyPaneLayout();
      }
      setStatus('');
      renderTree();
      renderViewer();

      const canonicalPath = res?.path || path;
      if (res?.encoding === 'omitted' && IMAGE_INLINE_EXTS.has(ext) && Number(res.bytes) <= IMAGE_MAX_BYTES) {
        const chunks = await loadBinaryChunks(canonicalPath, Number(res.bytes), IMAGE_MAX_BYTES, myEpoch, myToken);
        if (myEpoch === epoch && myToken === openToken && currentFile?.path === canonicalPath && chunks !== null) {
          const mime = (res.media?.mime && res.media.mime !== 'application/octet-stream')
            ? res.media.mime
            : (IMAGE_MIME_BY_EXT.get(ext) || `image/${ext}`);
          const built = base64ChunksToBlobUrl(chunks, mime, urlApi);
          if (built.revoke) activeObjectUrl = built.url;
          currentFile = {...currentFile, _imageUrl: built.url};
          renderViewer();
        }
      } else if ((isPdf || isRichOffice) && Number(res.bytes) > 0 && Number(res.bytes) <= (isPdf ? PDF_PREVIEW_MAX_BYTES : OFFICE_PREVIEW_MAX_BYTES)) {
        const limit = isPdf ? PDF_PREVIEW_MAX_BYTES : OFFICE_PREVIEW_MAX_BYTES;
        docPreviewLoading = true;
        renderViewer();
        try {
          const chunks = await loadBinaryChunks(canonicalPath, Number(res.bytes), limit, myEpoch, myToken);
          if (myEpoch === epoch && myToken === openToken && currentFile?.path === canonicalPath && chunks !== null) {
            const bytes = base64ChunksToUint8Array(chunks);
            if (isRichOffice && bytes.length === 0 && state?.capabilities?.has?.('workspace.files.inspect_document') === true) {
              docRichFallback = true;
              await loadOfficeInspection(canonicalPath, null, myEpoch, myToken);
            } else {
              docBinaryBytes = bytes;
              docPreviewLoading = false;
              renderViewer();
            }
          }
        } catch (err) {
          if (myEpoch === epoch && myToken === openToken && currentFile?.path === canonicalPath) {
            if (err?.status === 401) {
              onUnauthorized(err);
              if (myEpoch === epoch && myToken === openToken && currentFile?.path === canonicalPath) {
                docPreviewLoading = false;
                docPreviewError = humanizeError(err) || (isPdf ? 'PDF 文件读取失败。' : '文档文件读取失败。');
                renderViewer();
              }
            } else if (isRichOffice && state?.capabilities?.has?.('workspace.files.inspect_document') === true) {
              docRichFallback = true;
              await loadOfficeInspection(canonicalPath, null, myEpoch, myToken);
            } else {
              docPreviewLoading = false;
              docPreviewError = humanizeError(err) || (isPdf ? 'PDF 文件读取失败。' : '文档文件读取失败。');
              renderViewer();
            }
          }
        }
      } else if (isSheetOffice && Number(res.bytes) > 0 && Number(res.bytes) <= OFFICE_PREVIEW_MAX_BYTES) {
        await loadOfficeInspection(canonicalPath, null, myEpoch, myToken);
      }
      if (editing) refs.editor?.focus?.();
      return true;
    } catch (error) {
      if (myEpoch !== epoch || myReadToken !== readToken) return false;
      // A failed navigation must not replace an open editor or discard its draft.
      if (editing || error?.status === 401 || error?.data?.code === 'aborted') {
        handleError(error, '读取文件失败');
        return false;
      }
      openToken++;
      inspectToken++;
      revokeImageUrl();
      currentFile = null;
      readFailure = {path, message: humanizeError(error)};
      viewerCollapsed = false;
      applyPaneLayout();
      setStatus('');
      renderTree();
      renderViewer();
      return false;
    }
  }

  async function loadMoreText() {
    if (!currentFile || !currentFile.has_more || currentFile.encoding !== 'utf8' || isLoadingMore()) return;
    const myEpoch = epoch;
    const myToken = openToken;
    const targetPath = currentFile.path;
    const offset = Number(currentFile.next_offset || 0);
    loadingMoreToken = myToken;
    setStatus('正在加载更多内容…');
    renderViewer();
    try {
      const part = await rpc.call('workspace.files.read', {
        path: targetPath,
        encoding: 'utf8',
        offset,
        omit_sha256: true,
      });
      if (myEpoch !== epoch || myToken !== openToken || currentFile?.path !== targetPath) return;
      currentFile = {
        ...currentFile,
        content: String(currentFile.content ?? '') + String(part?.content ?? ''),
        next_offset: Number(part?.next_offset ?? offset),
        has_more: !!part?.has_more,
      };
      setStatus('');
    } catch (error) {
      if (myEpoch === epoch && myToken === openToken) handleError(error, '继续读取失败');
    } finally {
      if (myEpoch === epoch && loadingMoreToken === myToken) {
        loadingMoreToken = 0;
        if (myToken === openToken) renderViewer();
      }
    }
  }

  async function saveEntry() {
    if (!currentFile || !editing || isSaving()) return false;
    if (typeof currentFile.sha256 !== 'string' || !currentFile.sha256) {
      setStatus('缺少文件摘要，请重读后再保存。', 'is-error');
      return false;
    }
    const myEpoch = epoch;
    const myToken = openToken;
    const targetPath = currentFile.path;
    const submittedDraft = draftText;
    const contentToSave = useCrlf ? submittedDraft.replaceAll('\n', '\r\n') : submittedDraft;
    savingToken = myToken;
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
      const dir = parentDirOf(targetPath);
      if (dirs.has(dir)) void fetchDirectory(dir, {force: true});
      if (myToken !== openToken || currentFile?.path !== targetPath) return true;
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
      savedEditorText = submittedDraft;
      setStatus('已保存', 'is-ok');
      return true;
    } catch (error) {
      if (myEpoch !== epoch || myToken !== openToken || currentFile?.path !== targetPath) return false;
      if (error?.data?.code === 'workspace_file_conflict') {
        conflictActive = true;
        setStatus('保存冲突：磁盘文件已被外部修改，已保留当前草稿。', 'is-error');
      } else {
        handleError(error, '保存失败');
      }
      return false;
    } finally {
      if (myEpoch === epoch && savingToken === myToken) {
        savingToken = 0;
        if (myToken === openToken) renderViewer();
      }
    }
  }

  function setNewBusy(busy) {
    creating = busy;
    if (refs.newSubmit) {
      refs.newSubmit.disabled = busy;
      refs.newSubmit.classList.toggle('is-busy', busy);
      refs.newSubmit.setAttribute?.('aria-busy', String(busy));
    }
    if (refs.newKind) refs.newKind.disabled = busy;
    if (refs.newCancel) refs.newCancel.disabled = busy;
  }

  function closeNewForm() {
    if (refs.newBar) refs.newBar.hidden = true;
    if (refs.newPath) refs.newPath.value = '';
    if (refs.newKind) refs.newKind.value = 'file';
    if (refs.newBtn) refs.newBtn.setAttribute?.('aria-expanded', 'false');
    setNewBusy(false);
  }

  async function createEntry(rawPath, kind = 'file') {
    const clean = String(rawPath || '').trim();
    const isFolder = kind === 'folder';
    if (creating) return false;
    if (!clean) {
      setStatus(isFolder ? '请输入文件夹相对路径（如 notes/archive）。' : '请输入相对路径（如 notes/todo.md）。', 'is-error');
      return false;
    }
    const canWrite = state?.capabilities?.has?.('workspace.files.write') === true;
    const canMkdir = state?.capabilities?.has?.('workspace.files.mkdir') === true;
    if (isFolder ? !canMkdir : !canWrite) {
      setStatus('当前 Core 不支持该新建操作。', 'is-error');
      return false;
    }
    if (!guardDirty(isFolder ? '新建文件夹' : '新建文件')) return false;
    const initialDraft = draftText;
    const initialFile = currentFile;
    const myEpoch = epoch;
    setNewBusy(true);
    setStatus(`正在创建 ${clean}…`);
    try {
      if (isFolder) {
        const res = await rpc.call('workspace.files.mkdir', {path: clean});
        if (myEpoch !== epoch) return false;
        const createdPath = res?.path || clean;
        closeNewForm();
        const parts = createdPath.split('/');
        let prefix = '';
        for (let i = 0; i < parts.length - 1; i++) {
          prefix = prefix ? `${prefix}/${parts[i]}` : parts[i];
          expanded.add(prefix);
        }
        expanded.add(createdPath);
        await fetchDirectory('', {force: true});
        const parent = parentDirOf(createdPath);
        if (parent) await fetchDirectory(parent, {force: true});
        await fetchDirectory(createdPath, {force: true});
        setStatus(`已创建文件夹 ${createdPath}`, 'is-ok');
        return true;
      }
      const res = await rpc.call('workspace.files.write', {
        path: clean,
        content: '',
        create: true,
      });
      if (myEpoch !== epoch) return false;
      const createdPath = res?.path || clean;
      closeNewForm();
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
      const unchanged = initialFile === currentFile && initialDraft === draftText;
      await openEntry(createdPath, {force: unchanged, startEdit: true});
      setStatus(`已创建 ${createdPath}`, 'is-ok');
      return true;
    } catch (error) {
      if (myEpoch === epoch) handleError(error, isFolder ? '创建文件夹失败' : '创建文件失败');
      return false;
    } finally {
      if (myEpoch === epoch) setNewBusy(false);
    }
  }

  async function copyCurrentFile() {
    if (!currentFile || currentFile.encoding !== 'utf8') return false;
    const myEpoch = epoch;
    const text = editing ? String(draftText ?? '') : String(currentFile.content ?? '');
    const copied = await copyPlainText(doc, text);
    if (myEpoch !== epoch) return false;
    if (!copied) {
      setStatus('复制失败，请手动选中内容复制。', 'is-error');
      return false;
    }
    setStatus('已复制文件内容', 'is-ok', {autoClearMs: 1500});
    return true;
  }

  let downloading = false;
  async function downloadCurrentFile() {
    if (!currentFile || downloading) return false;
    const myEpoch = epoch;
    const path = currentFile.path;
    const mime = currentFile.media?.mime || 'application/octet-stream';
    downloading = true;
    try {
      setStatus('正在准备下载…');
      const chunks = [];
      let offset = 0;
      const name = path.split('/').pop() || 'download';
      while (true) {
        const res = await rpc.call('workspace.files.read', {
          path,
          encoding: 'base64',
          offset,
          omit_sha256: true,
        });
        if (myEpoch !== epoch) return false;
        if (res?.content) chunks.push(base64Bytes(res.content));
        if (res?.has_more !== true) break;
        const next = Number(res?.next_offset);
        if (!Number.isFinite(next) || next <= offset) {
          throw new Error('invalid workspace file pagination');
        }
        offset = next;
      }
      if (myEpoch !== epoch) return false;
      const blob = new Blob(chunks, {type: mime});
      const url = urlApi.createObjectURL(blob);
      const anchor = doc.createElement('a');
      anchor.href = url;
      anchor.download = name;
      anchor.rel = 'noopener';
      doc.body.append(anchor);
      anchor.click();
      anchor.remove();
      setTimeout(() => {
        try { urlApi.revokeObjectURL(url); } catch { /* ignore */ }
      }, 1000);
      setStatus(`已下载 ${name}`, 'is-ok');
      return true;
    } catch (error) {
      if (myEpoch === epoch) handleError(error, '下载失败');
      return false;
    } finally {
      downloading = false;
    }
  }

  function viewerIcon(kind) {
    const make = tag => typeof doc.createElementNS === 'function'
      ? doc.createElementNS('http://www.w3.org/2000/svg', tag)
      : doc.createElement(tag);
    const svg = make('svg');
    svg.setAttribute('class', 'wf-icon');
    svg.setAttribute('viewBox', '0 0 16 16');
    svg.setAttribute('aria-hidden', 'true');
    const paths = kind === 'edit'
      ? ['m3 13 1-3 7.6-7.6a1.4 1.4 0 0 1 2 2L6 12l-3 1Z', 'm10.6 3.4 2 2']
      : kind === 'history'
        ? ['M2 3v4h4M2 7a6 6 0 1 1 .5 4M8 5v3l2 1']
      : kind === 'reload'
        ? ['M13.2 8a5.2 5.2 0 1 1-1.7-3.9', 'M13.2 3v3.2H10']
        : ['M3 4h10M3 8h7a2.5 2.5 0 0 1 0 5H8', 'm9.8 10.8-1.8 2.2 1.8 2.2'];
    for (const d of paths) {
      const path = make('path');
      path.setAttribute('d', d);
      svg.append(path);
    }
    return svg;
  }

  function viewerAction(kind, label, title) {
    const button = el(doc, 'button', 'icon-button wf-viewer-icon');
    button.type = 'button';
    button.setAttribute('aria-label', label);
    button.title = title;
    button.append(viewerIcon(kind));
    return button;
  }

  function renderViewer() {
    if (!refs.viewer) return;
    const hasFile = !!currentFile;
    if (refs.downloadBtn) refs.downloadBtn.disabled = !hasFile;
    if (refs.copyBtn) refs.copyBtn.disabled = !hasFile || currentFile?.encoding !== 'utf8';
    if (refs.viewerEmpty) refs.viewerEmpty.hidden = hasFile || !!readFailure;
    if (refs.viewerHead) refs.viewerHead.hidden = false;
    if (refs.conflictBanner) {
      refs.conflictBanner.hidden = !hasFile || !conflictActive;
      if (refs.conflictText && conflictActive) {
        refs.conflictText.textContent = '磁盘文件已变更，当前编辑内容尚未写入。';
      }
    }
    if (!hasFile) {
      if (refs.viewerPath) {
        refs.viewerPath.textContent = readFailure?.path ?? '预览与编辑（未选择文件）';
        refs.viewerPath.title = readFailure?.path ?? '';
        refs.viewerPath.classList?.toggle?.('is-placeholder', !readFailure);
      }
      if (refs.viewerMeta) refs.viewerMeta.textContent = '';
      if (refs.viewerDirty) refs.viewerDirty.hidden = true;
      if (refs.viewerActions) refs.viewerActions.replaceChildren();
      if (refs.viewerBody) {
        refs.viewerBody.hidden = !readFailure;
        refs.viewerBody.classList?.remove?.('is-code-surface', 'is-image-surface', 'is-doc-surface');
        refs.viewerBody.replaceChildren();
        if (readFailure) refs.viewerBody.append(el(doc, 'p', 'hint wf-pad-note', readFailure.message));
      }
      if (refs.editorWrap) refs.editorWrap.hidden = true;
      return;
    }

    const ext = normalizedDocExt(currentFile.path, currentFile.media);
    const isMarkdown = ext === 'md' || ext === 'markdown';
    const isSvg = ext === 'svg' && currentFile.encoding === 'utf8';
    const isRasterImage = currentFile.encoding !== 'utf8' && IMAGE_INLINE_EXTS.has(ext);
    const isPdf = currentFile.encoding !== 'utf8' && ext === 'pdf';
    const isRichOffice = currentFile.encoding !== 'utf8' && RICH_OFFICE_EXTS.has(ext);
    const isSheetOffice = currentFile.encoding !== 'utf8'
      && SHEET_PREVIEW_EXTS.has(ext)
      && state?.capabilities?.has?.('workspace.files.inspect_document') === true;
    const isOffice = isRichOffice || isSheetOffice;
    const showingImage = isRasterImage || (isSvg && !svgRaw);
    const showingDoc = isPdf || isOffice;
    const showingCode = currentFile.encoding === 'utf8' && (!isMarkdown || markdownRaw) && (!isSvg || svgRaw);
    const detected = detectLanguage(currentFile.path);
    const lineCount = currentFile.encoding === 'utf8'
      ? String(editing ? draftText : (currentFile.content ?? '')).split('\n').length
      : null;
    const dirty = hasDirty();

    if (refs.viewerPath) {
      refs.viewerPath.textContent = currentFile.path;
      refs.viewerPath.title = currentFile.path;
      refs.viewerPath.classList?.toggle?.('is-placeholder', false);
    }
    if (refs.viewerMeta) {
      const parts = [];
      if (currentFile.encoding === 'utf8') {
        parts.push(detected.label);
        if (lineCount !== null) parts.push(`${lineCount} 行`);
      } else if (isRasterImage) {
        parts.push(ext.toUpperCase());
        if (imageDimensions) parts.push(`${imageDimensions.width} × ${imageDimensions.height} px`);
      } else if (ext) {
        parts.push(ext.toUpperCase());
      }
      parts.push(formatFileBytes(currentFile.bytes));
      if (isSvg && imageDimensions && !svgRaw) parts.push(`${imageDimensions.width} × ${imageDimensions.height} px`);
      if (showingDoc) parts.push('只读预览');
      else if (currentFile.truncated && !currentFile.binary) parts.push('分段只读');
      else if (!currentFile.writable && currentFile.encoding === 'utf8') parts.push('只读');
      refs.viewerMeta.textContent = parts.join(' · ');
    }
    if (refs.viewerDirty) refs.viewerDirty.hidden = !dirty;

    if (refs.viewerActions) {
      const btns = [];
      if (editing) {
        const wrapBtn = viewerAction('wrap', '自动换行', '自动换行（开启时隐藏行号）');
        wrapBtn.classList.toggle('is-active', wordWrap);
        wrapBtn.onclick = () => {
          wordWrap = !wordWrap;
          renderViewer();
        };
        const savingHere = isSaving();
        const saveBtn = el(doc, 'button', 'primary', savingHere ? '保存中…' : '保存');
        saveBtn.type = 'button';
        saveBtn.id = 'wf-save-btn';
        saveBtn.disabled = savingHere || !dirty;
        saveBtn.onclick = () => void saveEntry();
        const cancelBtn = el(doc, 'button', '', '放弃');
        cancelBtn.type = 'button';
        cancelBtn.id = 'wf-discard-btn';
        cancelBtn.disabled = savingHere;
        cancelBtn.onclick = () => {
          if (!guardDirty('退出编辑')) return;
          draftText = savedEditorText;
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
          const wrapBtn = viewerAction('wrap', '自动换行', '自动换行（开启时隐藏行号）');
          wrapBtn.classList.toggle('is-active', wordWrap);
          wrapBtn.onclick = () => {
            wordWrap = !wordWrap;
            renderViewer();
          };
          btns.push(wrapBtn);
        }
        if (!showingImage && currentFile.encoding !== 'utf8' && state?.capabilities?.has?.('workspace.files.open_external') === true) {
          const systemBtn = el(doc, 'button', '', '外部打开');
          systemBtn.type = 'button';
          systemBtn.title = '用系统默认程序打开 ' + currentFile.path;
          systemBtn.onclick = () => void openExternal(currentFile.path);
          btns.push(systemBtn);
        }
        if (currentFile.writable && currentFile.encoding === 'utf8' && state?.capabilities?.has?.('workspace.files.write') === true) {
          const editBtn = viewerAction('edit', '编辑', '编辑文件');
          editBtn.id = 'wf-edit-btn';
          editBtn.onclick = () => {
            resetDraft(String(currentFile.content ?? ''));
            editing = true;
            conflictActive = false;
            renderViewer();
            refs.editor?.focus?.();
          };
          btns.push(editBtn);
        }
        if (onFileHistory && state.capabilities.has('workspace.git.review')) {
          const historyBtn = viewerAction('history','查看文件历史','查看文件历史');
          historyBtn.onclick = () => onFileHistory(currentFile.path);
          btns.push(historyBtn);
        }
        const reloadBtn = viewerAction('reload', '重读', '重新读取磁盘文件');
        reloadBtn.onclick = () => openEntry(currentFile.path);
        btns.push(reloadBtn);
      }
      refs.viewerActions.replaceChildren(...btns);
    }

    if (editing) {
      disposeDocPreview();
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
    refs.viewerBody.classList.toggle('is-doc-surface', showingDoc);
    disposeDocPreview();

    if (isPdf) {
      if (Number(currentFile.bytes) === 0) {
        refs.viewerBody.replaceChildren(el(doc, 'p', 'hint wf-pad-note', 'PDF 文件为空。'));
      } else if (Number(currentFile.bytes) > PDF_PREVIEW_MAX_BYTES) {
        refs.viewerBody.replaceChildren(el(doc, 'p', 'hint wf-pad-note', `PDF 超过 ${formatFileBytes(PDF_PREVIEW_MAX_BYTES)} 页内预览上限，请下载或用系统默认程序打开。`));
      } else if (docPreviewError) {
        refs.viewerBody.replaceChildren(el(doc, 'p', 'hint wf-pad-note', docPreviewError));
      } else if (docPreviewLoading || !docBinaryBytes) {
        refs.viewerBody.replaceChildren(el(doc, 'p', 'hint wf-pad-note', '正在加载 PDF 文件…'));
      } else {
        activeDocHandle = mountPdfPreview(doc, refs.viewerBody, {bytes: docBinaryBytes});
      }
      return;
    }

    if (isOffice) {
      if (Number(currentFile.bytes) === 0) {
        refs.viewerBody.replaceChildren(el(doc, 'p', 'hint wf-pad-note', '文档文件为空。'));
      } else if (Number(currentFile.bytes) > OFFICE_PREVIEW_MAX_BYTES) {
        refs.viewerBody.replaceChildren(el(doc, 'p', 'hint wf-pad-note', `文档超过 ${formatFileBytes(OFFICE_PREVIEW_MAX_BYTES)} 页内预览上限，请下载或用系统默认程序打开。`));
      } else if (docPreviewError) {
        refs.viewerBody.replaceChildren(el(doc, 'p', 'hint wf-pad-note', docPreviewError));
      } else if (isRichOffice && !docRichFallback) {
        if (docPreviewLoading || !docBinaryBytes) {
          refs.viewerBody.replaceChildren(el(doc, 'p', 'hint wf-pad-note', ext === 'docx' ? '正在加载 Word 文档…' : '正在加载幻灯片…'));
        } else {
          const targetPath = currentFile.path;
          const myEpoch = epoch;
          const myToken = openToken;
          const onFallback = err => {
            if (myEpoch !== epoch || myToken !== openToken || currentFile?.path !== targetPath) return;
            docRichFallback = true;
            if (state?.capabilities?.has?.('workspace.files.inspect_document') === true) {
              void loadOfficeInspection(targetPath, null, myEpoch, myToken);
            } else {
              docPreviewError = `文档渲染失败：${String(err?.message || err).slice(0, 160)}`;
              renderViewer();
            }
          };
          activeDocHandle = ext === 'docx'
            ? mountDocxPreview(doc, refs.viewerBody, {
              bytes: docBinaryBytes,
              ...(docxLoader ? {docxLoader} : {}),
              onFallback,
            })
            : mountPptxPreview(doc, refs.viewerBody, {
              bytes: docBinaryBytes,
              ...(pptxLoader ? {pptxLoader} : {}),
              urlApi,
              onFallback,
            });
        }
      } else if (docPreviewLoading || !docInspected) {
        refs.viewerBody.replaceChildren(el(doc, 'p', 'hint wf-pad-note', '正在解析文档结构…'));
      } else {
        const targetPath = currentFile.path;
        const myEpoch = epoch;
        const myToken = openToken;
        activeDocHandle = renderOfficePreview(doc, refs.viewerBody, docInspected, {
          urlApi,
          onSelectSheet: sheetName => {
            void loadOfficeInspection(targetPath, sheetName, myEpoch, myToken);
          },
        });
      }
      return;
    }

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
        nodes.push(renderMarkdownFile(currentFile.path, content));
      } else {
        const built = buildCodeViewer(doc, content, currentFile.path, {wrap: wordWrap});
        nodes.push(built.node);
        if (built.capped) {
          nodes.push(el(doc, 'p', 'hint wf-pad-note', '文件较长，已对前段语法高亮以保持流畅。'));
        }
      }
      if (currentFile.has_more) {
        const loadingHere = isLoadingMore();
        const more = el(doc, 'button', 'wf-load-more', loadingHere ? '正在加载更多内容…' : `继续加载（已读 ${formatFileBytes(currentFile.next_offset)} / ${formatFileBytes(currentFile.bytes)}）`);
        more.type = 'button';
        more.disabled = loadingHere;
        more.onclick = () => void loadMoreText();
        nodes.push(more);
      }
    } else {
      nodes.push(el(doc, 'p', 'hint wf-pad-note', currentFile.binary
        ? '二进制文件，暂不支持预览。' : '暂不支持预览此文件格式或编码。'));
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
        const myEpoch = epoch;
        const openDirs = Array.from(expanded);
        dirs.clear();
        rootLoaded = false;
        for (const d of openDirs) {
          if (myEpoch !== epoch) break;
          await fetchDirectory(d, {force: true});
        }
      };
    }
    const syncNewInput = () => {
      if (!refs.newPath) return;
      refs.newPath.placeholder = refs.newKind?.value === 'folder'
        ? '文件夹路径，如 notes/archive'
        : '相对路径，如 notes/todo.md';
    };
    if (refs.newKind) {
      refs.newKind.onchange = syncNewInput;
      syncNewInput();
    }
    if (refs.newBtn) {
      refs.newBtn.onclick = () => {
        if (!refs.newBar || creating) return;
        const open = refs.newBar.hidden;
        refs.newBar.hidden = !open;
        refs.newBtn.setAttribute?.('aria-expanded', String(open));
        if (open) {
          syncNewInput();
          refs.newPath?.focus?.();
        }
      };
    }
    if (refs.newCancel) {
      refs.newCancel.onclick = () => closeNewForm();
    }
    if (refs.newForm) {
      refs.newForm.onsubmit = event => {
        event.preventDefault();
        void createEntry(refs.newPath?.value || '', refs.newKind?.value || 'file');
      };
    }
    if (refs.treeToggle) refs.treeToggle.onclick = toggleTreePane;
    if (refs.viewerToggle) refs.viewerToggle.onclick = toggleViewerPane;
    if (refs.copyBtn) refs.copyBtn.onclick = () => void copyCurrentFile();
    if (refs.downloadBtn) refs.downloadBtn.onclick = () => void downloadCurrentFile();
    if (refs.conflictReload) {
      refs.conflictReload.onclick = () => currentFile && openEntry(currentFile.path);
    }
    if (refs.editor) {
      const updateEditorState = () => {
        draftText = refs.editor.value;
        const dirty = hasDirty();
        if (refs.viewerDirty) refs.viewerDirty.hidden = !dirty;
        const saveBtn = byId('wf-save-btn');
        if (saveBtn) saveBtn.disabled = isSaving() || !dirty;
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
          if (hasDirty() && !isSaving()) void saveEntry();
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
    if (!syncCapabilityDom()) {
      pendingRootLoad = true;
      return;
    }
    pendingRootLoad = false;
    if (!rootLoaded || !dirs.has('')) void fetchDirectory('');
  }

  function reset() {
    epoch++;
    revokeImageUrl();
    rootLoaded = false;
    pendingRootLoad = false;
    rootLoadAttempted = false;
    filterText = '';
    dirs.clear();
    expanded.clear();
    expanded.add('');
    loadingDirs.clear();
    readToken++;
    openToken++;
    inspectToken++;
    currentFile = null;
    readFailure = null;
    editing = false;
    markdownRaw = false;
    svgRaw = false;
    treeCollapsed = false;
    viewerCollapsed = true;
    imageActualSize = false;
    imageDimensions = null;
    imageLoadError = false;
    docPreviewLoading = false;
    docPreviewError = '';
    docInspected = null;
    docBinaryBytes = null;
    docRichFallback = false;
    resetDraft('');
    savingToken = 0;
    loadingMoreToken = 0;
    conflictActive = false;
    setNewBusy(false);
    if (refs.filter) refs.filter.value = '';
    if (refs.newBar) refs.newBar.hidden = true;
    if (refs.newBtn) refs.newBtn.setAttribute?.('aria-expanded', 'false');
    if (refs.newPath) refs.newPath.value = '';
    if (refs.tree) refs.tree.replaceChildren();
    setStatus('');
    applyPaneLayout();
    renderViewer();
  }

  bind();
  syncCapabilities();
  applyPaneLayout();
  renderViewer();

  return {
    ensureLoaded,
    syncCapabilities,
    fetchDirectory,
    toggleDir,
    openEntry,
    openExternal,
    saveEntry,
    createEntry,
    downloadCurrentFile,
    hasDirty,
    reset,
    state: () => ({
      rootLoaded,
      currentFile,
      editing,
      draftText,
      conflictActive,
      treeCollapsed,
      viewerCollapsed,
    }),
  };
}
