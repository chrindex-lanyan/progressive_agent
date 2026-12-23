// Pure-DOM read-only document preview renderers for PDF and Office documents.
//
// Security & boundary design:
// - Zero `innerHTML` / HTML parsing: every Office cell, heading, paragraph,
//   table, and speaker note is rendered through `el()` and `textContent`.
// - Embedded Office images (pre-validated PNG/JPEG from Core's `office_inspect`)
//   are decoded to Blob URLs and revoked deterministically on dispose().
// - PDF rendering lazy-loads vendored Apache-2.0 `pdfjs-dist` (`legacy/build`)
//   with `isEvalSupported: false`, same-origin Web Worker, and vendored CJK
//   CMaps so Browser, Windows WebView2, Linux WebKitGTK, and Remote SSH share
//   the exact same viewer.

import {el} from '../renderers/safe.mjs';

export const PDF_PREVIEW_MAX_BYTES = 16 * 1024 * 1024;
export const OFFICE_PREVIEW_MAX_BYTES = 16 * 1024 * 1024;
export const OFFICE_PREVIEW_EXTS = new Set(['xlsx', 'xls', 'ods', 'docx', 'pptx']);

const PDFJS_MODULE_URL = '/static/vendor/pdfjs/pdf.min.mjs';
const PDFJS_WORKER_URL = '/static/vendor/pdfjs/pdf.worker.min.mjs';
const PDFJS_CMAP_URL = '/static/vendor/pdfjs/cmaps/';

let pdfjsPromise = null;

export function colIndexToLetters(index) {
  let n = Number(index);
  if (!Number.isFinite(n) || n < 0) return 'A';
  let out = '';
  do {
    out = String.fromCharCode(65 + (n % 26)) + out;
    n = Math.floor(n / 26) - 1;
  } while (n >= 0);
  return out;
}

function base64ToBlobUrl(b64, mediaType, urlApi = globalThis.URL) {
  const mime = mediaType === 'image/jpeg' ? 'image/jpeg' : 'image/png';
  if (!urlApi || typeof urlApi.createObjectURL !== 'function' || typeof globalThis.atob !== 'function' || typeof globalThis.Blob !== 'function') {
    return {url: `data:${mime};base64,${b64}`, revoke: false};
  }
  const binary = globalThis.atob(String(b64 || ''));
  const bytes = new Uint8Array(binary.length);
  for (let i = 0; i < binary.length; i++) bytes[i] = binary.charCodeAt(i);
  const blob = new globalThis.Blob([bytes], {type: mime});
  return {url: urlApi.createObjectURL(blob), revoke: true};
}

function renderWarnings(doc, warnings) {
  if (!Array.isArray(warnings) || warnings.length === 0) return null;
  const box = el(doc, 'div', 'wf-doc-warnings');
  for (const note of warnings) {
    if (typeof note === 'string' && note) {
      box.append(el(doc, 'p', 'wf-doc-warning', note));
    }
  }
  return box.children.length > 0 ? box : null;
}

function renderSimpleTable(doc, rows) {
  const wrap = el(doc, 'div', 'wf-doc-table-wrap');
  const table = el(doc, 'table', 'wf-doc-table');
  const safeRows = Array.isArray(rows) ? rows : [];
  safeRows.forEach((row, rIdx) => {
    const tr = el(doc, 'tr');
    const cells = Array.isArray(row) ? row : [];
    for (const cellText of cells) {
      const cell = el(doc, rIdx === 0 ? 'th' : 'td', '', String(cellText ?? ''));
      tr.append(cell);
    }
    table.append(tr);
  });
  wrap.append(table);
  return wrap;
}

function renderSpreadsheet(doc, container, inspected, {onSelectSheet} = {}) {
  const root = el(doc, 'div', 'wf-doc-surface wf-sheet-surface');
  const sheets = Array.isArray(inspected?.sheets) ? inspected.sheets : [];
  const activeSheet = inspected?.active_sheet ?? sheets[0] ?? '';

  if (sheets.length > 0) {
    const tabBar = el(doc, 'div', 'wf-sheet-tabs');
    tabBar.setAttribute('role', 'tablist');
    tabBar.setAttribute('aria-label', '工作表切换');
    for (const name of sheets) {
      const btn = el(doc, 'button', name === activeSheet ? 'wf-sheet-tab is-active' : 'wf-sheet-tab', String(name));
      btn.type = 'button';
      btn.setAttribute('role', 'tab');
      btn.setAttribute('aria-selected', String(name === activeSheet));
      btn.onclick = () => {
        if (name !== activeSheet && typeof onSelectSheet === 'function') {
          onSelectSheet(String(name));
        }
      };
      tabBar.append(btn);
    }
    root.append(tabBar);
  }

  const formulaBar = el(doc, 'div', 'wf-formula-bar');
  const cellRefEl = el(doc, 'span', 'wf-formula-ref', '—');
  const cellExprEl = el(doc, 'code', 'wf-formula-expr', '点击任意单元格查看内容或公式');
  formulaBar.append(cellRefEl, cellExprEl);
  root.append(formulaBar);

  const warnBox = renderWarnings(doc, inspected?.warnings);
  if (warnBox) root.append(warnBox);

  const rows = Array.isArray(inspected?.rows) ? inspected.rows : [];
  const startRow = Number.isFinite(Number(inspected?.start_row)) ? Number(inspected.start_row) : 0;
  const startCol = Number.isFinite(Number(inspected?.start_col)) ? Number(inspected.start_col) : 0;
  let colCount = 0;
  for (const row of rows) {
    if (Array.isArray(row) && row.length > colCount) colCount = row.length;
  }

  if (rows.length === 0 || colCount === 0) {
    root.append(el(doc, 'p', 'hint wf-pad-note', '当前工作表为空。'));
    container.replaceChildren(root);
    return {dispose() {}};
  }

  const wrap = el(doc, 'div', 'wf-sheet-wrap');
  const table = el(doc, 'table', 'wf-sheet-table');
  const thead = el(doc, 'thead');
  const headTr = el(doc, 'tr');
  headTr.append(el(doc, 'th', 'wf-sheet-corner', ''));
  for (let c = 0; c < colCount; c++) {
    headTr.append(el(doc, 'th', 'wf-sheet-col-head', colIndexToLetters(startCol + c)));
  }
  thead.append(headTr);
  table.append(thead);

  const tbody = el(doc, 'tbody');
  let selectedCell = null;
  for (let r = 0; r < rows.length; r++) {
    const tr = el(doc, 'tr');
    const rowNum = startRow + r + 1;
    tr.append(el(doc, 'th', 'wf-sheet-row-head', String(rowNum)));
    const cells = Array.isArray(rows[r]) ? rows[r] : [];
    for (let c = 0; c < colCount; c++) {
      const entry = cells[c];
      const val = entry && typeof entry === 'object' ? String(entry.v ?? '') : String(entry ?? '');
      const formula = entry && typeof entry === 'object' && typeof entry.f === 'string' ? entry.f : '';
      const td = el(doc, 'td', formula ? 'wf-sheet-cell has-formula' : 'wf-sheet-cell', val);
      if (formula) {
        td.title = `${formula} → ${val}`;
      }
      const refText = `${colIndexToLetters(startCol + c)}${rowNum}`;
      td.onclick = () => {
        if (selectedCell) selectedCell.classList?.remove?.('is-selected');
        selectedCell = td;
        td.classList?.add?.('is-selected');
        cellRefEl.textContent = refText;
        if (formula) {
          cellExprEl.textContent = val ? `${formula}   ⇒   ${val}` : formula;
        } else {
          cellExprEl.textContent = val || '（空单元格）';
        }
      };
      tr.append(td);
    }
    tbody.append(tr);
  }
  table.append(tbody);
  wrap.append(table);
  root.append(wrap);
  container.replaceChildren(root);
  return {dispose() {}};
}

function renderWord(doc, container, inspected, {urlApi = globalThis.URL} = {}) {
  const revokedUrls = [];
  const root = el(doc, 'div', 'wf-doc-surface wf-word-surface');
  const warnBox = renderWarnings(doc, inspected?.warnings);
  if (warnBox) root.append(warnBox);

  const blocks = Array.isArray(inspected?.blocks) ? inspected.blocks : [];
  if (blocks.length === 0) {
    root.append(el(doc, 'p', 'hint wf-pad-note', '未提取到可显示的文档正文。'));
    container.replaceChildren(root);
    return {dispose() {}};
  }

  const page = el(doc, 'article', 'wf-word-page');
  for (const block of blocks) {
    if (!block || typeof block !== 'object') continue;
    if (block.type === 'heading') {
      const lvl = Math.min(6, Math.max(1, Number(block.level) || 1));
      const tag = `h${Math.min(6, lvl + 1)}`;
      page.append(el(doc, tag, `wf-word-heading is-h${lvl}`, String(block.text ?? '')));
    } else if (block.type === 'paragraph') {
      const cls = block.list ? 'wf-word-para is-list-item' : 'wf-word-para';
      page.append(el(doc, 'p', cls, String(block.text ?? '')));
    } else if (block.type === 'table') {
      page.append(renderSimpleTable(doc, block.rows));
    } else if (block.type === 'image' && typeof block.data_base64 === 'string') {
      const built = base64ToBlobUrl(block.data_base64, block.media_type, urlApi);
      if (built.revoke) revokedUrls.push(built.url);
      const fig = el(doc, 'figure', 'wf-doc-figure');
      const img = el(doc, 'img', 'wf-doc-img');
      img.src = built.url;
      img.alt = '内嵌图片';
      img.decoding = 'async';
      fig.append(img);
      page.append(fig);
    }
  }
  root.append(page);
  container.replaceChildren(root);
  return {
    dispose() {
      for (const u of revokedUrls) {
        try { urlApi?.revokeObjectURL?.(u); } catch { /* ignore */ }
      }
      revokedUrls.length = 0;
    },
  };
}

function renderPresentation(doc, container, inspected, {urlApi = globalThis.URL} = {}) {
  const revokedUrls = [];
  const slides = Array.isArray(inspected?.slides) ? inspected.slides : [];
  const root = el(doc, 'div', 'wf-doc-surface wf-pptx-surface');
  const warnBox = renderWarnings(doc, inspected?.warnings);
  if (warnBox) root.append(warnBox);

  if (slides.length === 0) {
    root.append(el(doc, 'p', 'hint wf-pad-note', '未提取到可显示的幻灯片内容。'));
    container.replaceChildren(root);
    return {dispose() {}};
  }

  let currentIndex = 0;
  const navBar = el(doc, 'div', 'wf-doc-bar');
  const prevBtn = el(doc, 'button', 'wf-doc-btn', '上一页');
  prevBtn.type = 'button';
  const counterEl = el(doc, 'span', 'wf-doc-counter', '');
  const nextBtn = el(doc, 'button', 'wf-doc-btn', '下一页');
  nextBtn.type = 'button';
  navBar.append(prevBtn, counterEl, nextBtn);

  const pills = el(doc, 'div', 'wf-slide-pills');
  const stage = el(doc, 'div', 'wf-slide-stage');

  function revokeCurrentImages() {
    for (const u of revokedUrls) {
      try { urlApi?.revokeObjectURL?.(u); } catch { /* ignore */ }
    }
    revokedUrls.length = 0;
  }

  function renderSlide(idx) {
    revokeCurrentImages();
    currentIndex = Math.max(0, Math.min(slides.length - 1, idx));
    const slide = slides[currentIndex];
    const total = Number(inspected?.slide_count) || slides.length;
    counterEl.textContent = `第 ${slide.index ?? (currentIndex + 1)} / ${total} 页`;
    prevBtn.disabled = currentIndex <= 0;
    nextBtn.disabled = currentIndex >= slides.length - 1;

    pills.replaceChildren();
    slides.forEach((s, i) => {
      const pill = el(doc, 'button', i === currentIndex ? 'wf-slide-pill is-active' : 'wf-slide-pill', String(s.index ?? (i + 1)));
      pill.type = 'button';
      pill.title = s.title ? `第 ${s.index ?? (i + 1)} 页：${s.title}` : `第 ${s.index ?? (i + 1)} 页`;
      pill.onclick = () => renderSlide(i);
      pills.append(pill);
    });

    const card = el(doc, 'article', 'wf-slide-card');
    if (typeof slide.title === 'string' && slide.title) {
      card.append(el(doc, 'h3', 'wf-slide-title', slide.title));
    }
    for (const para of Array.isArray(slide.paragraphs) ? slide.paragraphs : []) {
      card.append(el(doc, 'p', 'wf-slide-para', String(para ?? '')));
    }
    for (const tbl of Array.isArray(slide.tables) ? slide.tables : []) {
      card.append(renderSimpleTable(doc, tbl));
    }
    for (const imgData of Array.isArray(slide.images) ? slide.images : []) {
      if (imgData && typeof imgData.data_base64 === 'string') {
        const built = base64ToBlobUrl(imgData.data_base64, imgData.media_type, urlApi);
        if (built.revoke) revokedUrls.push(built.url);
        const fig = el(doc, 'figure', 'wf-doc-figure');
        const img = el(doc, 'img', 'wf-doc-img');
        img.src = built.url;
        img.alt = `幻灯片 ${slide.index ?? (currentIndex + 1)} 配图`;
        img.decoding = 'async';
        fig.append(img);
        card.append(fig);
      }
    }
    if (card.children.length === 0) {
      card.append(el(doc, 'p', 'hint', '（此页无提取文本或图片）'));
    }

    const nodes = [card];
    if (typeof slide.notes === 'string' && slide.notes) {
      const notesBox = el(doc, 'section', 'wf-slide-notes');
      notesBox.append(el(doc, 'h4', 'wf-slide-notes-head', '演讲者备注'));
      notesBox.append(el(doc, 'p', 'wf-slide-notes-body', slide.notes));
      nodes.push(notesBox);
    }
    stage.replaceChildren(...nodes);
  }

  prevBtn.onclick = () => renderSlide(currentIndex - 1);
  nextBtn.onclick = () => renderSlide(currentIndex + 1);

  root.append(navBar, pills, stage);
  container.replaceChildren(root);
  renderSlide(0);
  return {
    dispose() {
      revokeCurrentImages();
    },
  };
}

export function renderOfficePreview(doc, container, inspected, opts = {}) {
  if (!container) return {dispose() {}};
  const kind = inspected?.kind;
  if (kind === 'spreadsheet') return renderSpreadsheet(doc, container, inspected, opts);
  if (kind === 'word') return renderWord(doc, container, inspected, opts);
  if (kind === 'presentation') return renderPresentation(doc, container, inspected, opts);
  container.replaceChildren(el(doc, 'p', 'hint wf-pad-note', '暂不支持预览该文档结构。'));
  return {dispose() {}};
}

async function defaultPdfLoader() {
  if (!pdfjsPromise) {
    pdfjsPromise = import(PDFJS_MODULE_URL).then(mod => {
      if (mod?.GlobalWorkerOptions && !mod.GlobalWorkerOptions.workerSrc) {
        mod.GlobalWorkerOptions.workerSrc = PDFJS_WORKER_URL;
      }
      return mod;
    }).catch(err => {
      pdfjsPromise = null;
      throw err;
    });
  }
  return pdfjsPromise;
}

export function mountPdfPreview(doc, container, {
  bytes,
  pdfLoader = defaultPdfLoader,
  win = globalThis,
} = {}) {
  if (!container) return {dispose() {}};
  let disposed = false;
  let loadingTask = null;
  let pdfDoc = null;
  let activeRenderTask = null;
  let renderSeq = 0;
  let pageNum = 1;
  let totalPages = 0;
  let scale = 1.0;
  let fitWidth = true;

  const root = el(doc, 'div', 'wf-doc-surface wf-pdf-surface');
  const bar = el(doc, 'div', 'wf-doc-bar');
  const prevBtn = el(doc, 'button', 'wf-doc-btn', '上一页');
  prevBtn.type = 'button';
  const pageInput = el(doc, 'input', 'wf-pdf-page-input');
  pageInput.type = 'number';
  pageInput.min = '1';
  pageInput.value = '1';
  pageInput.setAttribute('aria-label', '页码');
  const pageTotalEl = el(doc, 'span', 'wf-doc-counter', '/ —');
  const nextBtn = el(doc, 'button', 'wf-doc-btn', '下一页');
  nextBtn.type = 'button';
  const zoomOutBtn = el(doc, 'button', 'wf-doc-btn', '−');
  zoomOutBtn.type = 'button';
  zoomOutBtn.title = '缩小';
  const zoomLabel = el(doc, 'span', 'wf-doc-zoom', '适应');
  const zoomInBtn = el(doc, 'button', 'wf-doc-btn', '+');
  zoomInBtn.type = 'button';
  zoomInBtn.title = '放大';
  const fitBtn = el(doc, 'button', 'wf-doc-btn is-active', '适应宽度');
  fitBtn.type = 'button';

  const navGroup = el(doc, 'div', 'wf-doc-bar-group');
  navGroup.append(prevBtn, pageInput, pageTotalEl, nextBtn);
  const zoomGroup = el(doc, 'div', 'wf-doc-bar-group');
  zoomGroup.append(zoomOutBtn, zoomLabel, zoomInBtn, fitBtn);
  bar.append(navGroup, zoomGroup);

  const statusEl = el(doc, 'p', 'hint wf-pad-note', '正在加载 PDF 渲染引擎…');
  const stage = el(doc, 'div', 'wf-pdf-stage');
  const canvas = el(doc, 'canvas', 'wf-pdf-canvas');
  canvas.hidden = true;
  stage.append(statusEl, canvas);
  root.append(bar, stage);
  container.replaceChildren(root);

  function syncToolbar() {
    prevBtn.disabled = !pdfDoc || pageNum <= 1;
    nextBtn.disabled = !pdfDoc || pageNum >= totalPages;
    pageInput.disabled = !pdfDoc;
    pageInput.max = String(Math.max(1, totalPages));
    pageInput.value = String(pageNum);
    pageTotalEl.textContent = totalPages > 0 ? `/ ${totalPages}` : '/ —';
    zoomOutBtn.disabled = !pdfDoc || (!fitWidth && scale <= 0.5);
    zoomInBtn.disabled = !pdfDoc || (!fitWidth && scale >= 3.0);
    fitBtn.disabled = !pdfDoc;
    fitBtn.classList?.toggle?.('is-active', fitWidth);
    zoomLabel.textContent = fitWidth ? '适应' : `${Math.round(scale * 100)}%`;
  }

  async function renderPage(targetPage) {
    if (disposed || !pdfDoc) return;
    const mySeq = ++renderSeq;
    pageNum = Math.max(1, Math.min(totalPages, Number(targetPage) || 1));
    syncToolbar();
    if (activeRenderTask) {
      const prevTask = activeRenderTask;
      activeRenderTask = null;
      try { prevTask.cancel(); } catch { /* ignore */ }
      try { await prevTask.promise; } catch { /* ignore cancelled render */ }
      if (disposed || mySeq !== renderSeq) return;
    }
    try {
      const page = await pdfDoc.getPage(pageNum);
      if (disposed || mySeq !== renderSeq) return;
      const baseViewport = page.getViewport({scale: 1});
      let cssScale = scale;
      if (fitWidth) {
        const avail = Math.max(240, (stage.clientWidth || container.clientWidth || 560) - 24);
        cssScale = Math.max(0.4, Math.min(2.5, avail / Math.max(1, baseViewport.width)));
        scale = cssScale;
      }
      const dpr = Math.min(2, Math.max(1, Number(win?.devicePixelRatio) || 1));
      const viewport = page.getViewport({scale: cssScale * dpr});
      canvas.width = Math.max(1, Math.floor(viewport.width));
      canvas.height = Math.max(1, Math.floor(viewport.height));
      if (canvas.style) {
        canvas.style.width = `${Math.max(1, Math.floor(viewport.width / dpr))}px`;
        canvas.style.height = `${Math.max(1, Math.floor(viewport.height / dpr))}px`;
      }
      const ctx = canvas.getContext?.('2d');
      if (!ctx) {
        statusEl.textContent = '当前环境不支持 Canvas 2D 渲染。';
        statusEl.hidden = false;
        canvas.hidden = true;
        return;
      }
      statusEl.hidden = true;
      canvas.hidden = false;
      const task = page.render({canvasContext: ctx, viewport});
      activeRenderTask = task;
      await task.promise;
      if (activeRenderTask === task) activeRenderTask = null;
    } catch (error) {
      if (disposed || mySeq !== renderSeq || error?.name === 'RenderingCancelledException') return;
      statusEl.textContent = `PDF 第 ${pageNum} 页渲染失败：${String(error?.message || error).slice(0, 160)}`;
      statusEl.hidden = false;
      canvas.hidden = true;
    }
  }

  prevBtn.onclick = () => void renderPage(pageNum - 1);
  nextBtn.onclick = () => void renderPage(pageNum + 1);
  pageInput.onchange = () => void renderPage(Number(pageInput.value));
  zoomOutBtn.onclick = () => {
    fitWidth = false;
    scale = Math.max(0.5, Math.round((scale - 0.2) * 10) / 10);
    void renderPage(pageNum);
  };
  zoomInBtn.onclick = () => {
    fitWidth = false;
    scale = Math.min(3.0, Math.round((scale + 0.2) * 10) / 10);
    void renderPage(pageNum);
  };
  fitBtn.onclick = () => {
    fitWidth = true;
    void renderPage(pageNum);
  };

  syncToolbar();

  let resizeObserver = null;
  let resizeTimer = null;
  let lastStageWidth = stage.clientWidth || 0;
  if (typeof win?.ResizeObserver === 'function') {
    try {
      resizeObserver = new win.ResizeObserver(() => {
        if (disposed || !fitWidth || !pdfDoc) return;
        const w = stage.clientWidth || 0;
        if (w <= 0 || Math.abs(w - lastStageWidth) < 8) return;
        lastStageWidth = w;
        if (resizeTimer) clearTimeout(resizeTimer);
        resizeTimer = setTimeout(() => {
          resizeTimer = null;
          if (!disposed && fitWidth && pdfDoc) void renderPage(pageNum);
        }, 120);
      });
      resizeObserver.observe(stage);
    } catch { /* ignore unsupported ResizeObserver */ }
  }

  const ready = (async () => {
    try {
      const pdfjs = await pdfLoader();
      if (disposed) return;
      if (typeof pdfjs?.getDocument !== 'function') {
        throw new Error('PDF.js module unavailable');
      }
      const dataCopy = bytes instanceof Uint8Array ? bytes.slice() : bytes;
      const task = pdfjs.getDocument({
        data: dataCopy,
        cMapUrl: PDFJS_CMAP_URL,
        cMapPacked: true,
        isEvalSupported: false,
        useSystemFonts: true,
      });
      loadingTask = task;
      const loaded = await task.promise;
      if (disposed) {
        try { await loaded.destroy?.(); } catch { /* ignore */ }
        return;
      }
      pdfDoc = loaded;
      totalPages = Number(loaded.numPages) || 1;
      syncToolbar();
      await renderPage(1);
    } catch (error) {
      if (disposed) return;
      statusEl.textContent = `PDF 解析失败：${String(error?.message || error).slice(0, 180)}`;
      statusEl.hidden = false;
      canvas.hidden = true;
    }
  })();

  return {
    ready,
    dispose() {
      disposed = true;
      renderSeq += 1;
      if (resizeTimer) {
        clearTimeout(resizeTimer);
        resizeTimer = null;
      }
      if (resizeObserver) {
        try { resizeObserver.disconnect(); } catch { /* ignore */ }
        resizeObserver = null;
      }
      if (activeRenderTask) {
        try { activeRenderTask.cancel(); } catch { /* ignore */ }
        activeRenderTask = null;
      }
      if (loadingTask) {
        const t = loadingTask;
        loadingTask = null;
        try { Promise.resolve(t.destroy?.()).catch(() => {}); } catch { /* ignore */ }
      }
      if (pdfDoc) {
        const d = pdfDoc;
        pdfDoc = null;
        try { Promise.resolve(d.destroy?.()).catch(() => {}); } catch { /* ignore */ }
      }
    },
  };
}
