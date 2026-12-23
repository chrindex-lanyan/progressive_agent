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

const HEX_COLOR_RE = /^#[0-9a-fA-F]{6}$/;

function isSafeHex(color) {
  return typeof color === 'string' && HEX_COLOR_RE.test(color);
}

function srgbLinear(byte) {
  const c = byte / 255;
  return c <= 0.04045 ? c / 12.92 : ((c + 0.055) / 1.055) ** 2.4;
}

function relativeLuminance(hex) {
  const r = srgbLinear(parseInt(hex.slice(1, 3), 16));
  const g = srgbLinear(parseInt(hex.slice(3, 5), 16));
  const b = srgbLinear(parseInt(hex.slice(5, 7), 16));
  return 0.2126 * r + 0.7152 * g + 0.0722 * b;
}

function visualTextWidth(text) {
  let width = 0;
  for (const ch of String(text || '')) {
    const cp = ch.codePointAt(0) || 0;
    width += (cp > 0x2e7f) ? 1.8 : 1;
  }
  return width;
}

function borderSpec(code, hasBg, bgIsLight) {
  if (hasBg) {
    if (code === '2') return bgIsLight ? '2px solid rgba(15,23,42,0.72)' : '2px solid rgba(248,250,252,0.78)';
    if (code === '1') return bgIsLight ? '1px solid rgba(15,23,42,0.28)' : '1px solid rgba(248,250,252,0.34)';
    return '';
  }
  if (code === '2') return '2px solid var(--text-strong)';
  if (code === '1') return '1px solid var(--line)';
  return '';
}

function applySheetCellStyle(td, st, isNumeric, zoom, isDarkTheme = false) {
  if (!td.style) return;
  if (st && typeof st === 'object') {
    if (st.b) td.style.fontWeight = '600';
    if (st.i) td.style.fontStyle = 'italic';
    if (st.u && st.st) td.style.textDecoration = 'underline line-through';
    else if (st.u) td.style.textDecoration = 'underline';
    else if (st.st) td.style.textDecoration = 'line-through';
    const hasBg = isSafeHex(st.bg);
    const bgIsLight = hasBg ? relativeLuminance(st.bg) > 0.18 : !isDarkTheme;
    if (hasBg) td.style.backgroundColor = st.bg;
    if (isSafeHex(st.fg)) {
      if (hasBg) {
        td.style.color = st.fg;
      } else {
        const fgLum = relativeLuminance(st.fg);
        const legibleOnSurface = isDarkTheme ? fgLum >= 0.22 : fgLum <= 0.55;
        if (legibleOnSurface) td.style.color = st.fg;
      }
    } else if (hasBg) {
      td.style.color = bgIsLight ? '#1a1d24' : '#f8fafc';
    }
    if (st.h === 'left' || st.h === 'center' || st.h === 'right' || st.h === 'justify') {
      td.style.textAlign = st.h;
    } else if (isNumeric) {
      td.style.textAlign = 'right';
    }
    if (st.v === 'top' || st.v === 'middle' || st.v === 'bottom') {
      td.style.verticalAlign = st.v;
    }
    if (Number.isFinite(Number(st.fs)) && Number(st.fs) >= 10 && Number(st.fs) <= 24) {
      td.style.fontSize = `${Math.round(Number(st.fs) * zoom)}px`;
    }
    if (typeof st.bd === 'string' && st.bd.length === 4) {
      const [t, r, b, l] = st.bd;
      const bt = borderSpec(t, hasBg, bgIsLight); if (bt) td.style.borderTop = bt;
      const br = borderSpec(r, hasBg, bgIsLight); if (br) td.style.borderRight = br;
      const bb = borderSpec(b, hasBg, bgIsLight); if (bb) td.style.borderBottom = bb;
      const bl = borderSpec(l, hasBg, bgIsLight); if (bl) td.style.borderLeft = bl;
    }
  } else if (isNumeric) {
    td.style.textAlign = 'right';
  }
}

function renderSpreadsheet(doc, container, inspected, {onSelectSheet} = {}) {
  const root = el(doc, 'div', 'wf-doc-surface wf-sheet-surface');
  const sheets = Array.isArray(inspected?.sheets) ? inspected.sheets : [];
  const activeSheet = inspected?.active_sheet ?? sheets[0] ?? '';

  const rows = Array.isArray(inspected?.rows) ? inspected.rows : [];
  const startRow = Number.isFinite(Number(inspected?.start_row)) ? Number(inspected.start_row) : 0;
  const startCol = Number.isFinite(Number(inspected?.start_col)) ? Number(inspected.start_col) : 0;
  const styles = Array.isArray(inspected?.styles) ? inspected.styles : [];
  const rawMerges = Array.isArray(inspected?.merges) ? inspected.merges : [];
  const explicitWidths = Array.isArray(inspected?.col_widths) ? inspected.col_widths : [];
  const rawRowHeights = Array.isArray(inspected?.row_heights) ? inspected.row_heights : [];
  const freezeRows = Math.max(0, Math.min(16, Number(inspected?.freeze_rows) || 0));
  const freezeCols = Math.max(0, Math.min(8, Number(inspected?.freeze_cols) || 0));

  let colCount = 0;
  for (const row of rows) {
    if (Array.isArray(row) && row.length > colCount) colCount = row.length;
  }
  const mergeStarts = new Map();
  const coveredCells = new Set();
  for (const m of rawMerges) {
    if (!Array.isArray(m) || m.length !== 4) continue;
    const [r1, c1, r2, c2] = m.map(Number);
    if (!Number.isInteger(r1) || !Number.isInteger(c1) || !Number.isInteger(r2) || !Number.isInteger(c2)) continue;
    if (r1 < 0 || c1 < 0 || r2 < r1 || c2 < c1 || r1 >= rows.length) continue;
    const clampedR2 = Math.min(r2, rows.length - 1);
    if (c2 + 1 > colCount) colCount = c2 + 1;
    if (r1 === clampedR2 && c1 === c2) continue;
    mergeStarts.set(`${r1},${c1}`, {rowSpan: clampedR2 - r1 + 1, colSpan: c2 - c1 + 1, r2: clampedR2, c2});
    for (let mr = r1; mr <= clampedR2; mr++) {
      for (let mc = c1; mc <= c2; mc++) {
        if (mr !== r1 || mc !== c1) coveredCells.add(`${mr},${mc}`);
      }
    }
  }

  const rowHeightMap = new Map();
  for (const pair of rawRowHeights) {
    if (Array.isArray(pair) && pair.length === 2) {
      const r = Number(pair[0]), px = Number(pair[1]);
      if (Number.isInteger(r) && r >= 0 && Number.isFinite(px) && px >= 18 && px <= 260) {
        rowHeightMap.set(r, px);
      }
    }
  }

  // Estimate natural widths for columns lacking explicit OOXML col widths,
  // skipping horizontal merge anchors so wide banner titles don't bloat col A.
  const baseColWidths = [];
  const sampleLimit = Math.min(rows.length, 80);
  for (let c = 0; c < colCount; c++) {
    const explicit = Number(explicitWidths[c]);
    if (Number.isFinite(explicit) && explicit > 0) {
      baseColWidths.push(Math.round(Math.max(40, Math.min(420, explicit))));
      continue;
    }
    let maxUnits = 5;
    for (let r = 0; r < sampleLimit; r++) {
      if (coveredCells.has(`${r},${c}`)) continue;
      const m = mergeStarts.get(`${r},${c}`);
      if (m && m.colSpan > 1) continue;
      const entry = Array.isArray(rows[r]) ? rows[r][c] : null;
      const val = entry && typeof entry === 'object' ? String(entry.v ?? '') : String(entry ?? '');
      if (!val) continue;
      for (const line of val.split('\n')) {
        const w = visualTextWidth(line);
        if (w > maxUnits) maxUnits = w;
      }
    }
    baseColWidths.push(Math.round(Math.max(72, Math.min(280, maxUnits * 7.8 + 20))));
  }

  let zoom = 1.0;
  const ZOOM_STEPS = [0.75, 0.85, 1.0, 1.15, 1.3];
  const topBar = el(doc, 'div', 'wf-sheet-bar');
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
  const zoomGroup = el(doc, 'div', 'wf-doc-bar-group wf-sheet-zoom');
  const zoomOutBtn = el(doc, 'button', 'wf-doc-btn', '−');
  zoomOutBtn.type = 'button';
  zoomOutBtn.title = '缩小表格';
  const zoomLabel = el(doc, 'span', 'wf-doc-zoom', '100%');
  const zoomInBtn = el(doc, 'button', 'wf-doc-btn', '+');
  zoomInBtn.type = 'button';
  zoomInBtn.title = '放大表格';
  zoomGroup.append(zoomOutBtn, zoomLabel, zoomInBtn);
  topBar.append(tabBar, zoomGroup);
  root.append(topBar);

  const formulaBar = el(doc, 'div', 'wf-formula-bar');
  const cellRefEl = el(doc, 'span', 'wf-formula-ref', '—');
  const cellExprEl = el(doc, 'code', 'wf-formula-expr', '点击任意单元格查看内容或公式');
  formulaBar.append(cellRefEl, cellExprEl);
  root.append(formulaBar);

  const warnBox = renderWarnings(doc, inspected?.warnings);
  if (warnBox) root.append(warnBox);

  if (rows.length === 0 || colCount === 0) {
    zoomOutBtn.disabled = true;
    zoomInBtn.disabled = true;
    root.append(el(doc, 'p', 'hint wf-pad-note', '当前工作表为空。'));
    container.replaceChildren(root);
    return {dispose() {}};
  }

  const wrap = el(doc, 'div', 'wf-sheet-wrap');
  const ROW_HEAD_WIDTH = 44;
  const COL_HEAD_HEIGHT = 24;
  let disposed = false;

  function renderGrid() {
    zoomLabel.textContent = `${Math.round(zoom * 100)}%`;
    zoomOutBtn.disabled = zoom <= ZOOM_STEPS[0];
    zoomInBtn.disabled = zoom >= ZOOM_STEPS[ZOOM_STEPS.length - 1];

    const scaledWidths = baseColWidths.map(w => Math.round(w * zoom));
    const totalWidth = ROW_HEAD_WIDTH + scaledWidths.reduce((a, b) => a + b, 0);
    const colOffsets = [];
    let accLeft = ROW_HEAD_WIDTH;
    for (let c = 0; c < colCount; c++) {
      colOffsets.push(accLeft);
      accLeft += scaledWidths[c];
    }

    const table = el(doc, 'table', 'wf-sheet-table');
    if (table.style) {
      table.style.width = `${totalWidth}px`;
      table.style.fontSize = `${Math.round(12 * zoom)}px`;
    }
    const colgroup = el(doc, 'colgroup');
    const rowHeadCol = el(doc, 'col');
    if (rowHeadCol.style) rowHeadCol.style.width = `${ROW_HEAD_WIDTH}px`;
    colgroup.append(rowHeadCol);
    for (let c = 0; c < colCount; c++) {
      const colEl = el(doc, 'col');
      if (colEl.style) colEl.style.width = `${scaledWidths[c]}px`;
      colgroup.append(colEl);
    }
    table.append(colgroup);

    const thead = el(doc, 'thead');
    const headTr = el(doc, 'tr');
    const corner = el(doc, 'th', 'wf-sheet-corner', '');
    headTr.append(corner);
    for (let c = 0; c < colCount; c++) {
      const cls = c < freezeCols
        ? (c === freezeCols - 1 ? 'wf-sheet-col-head is-frozen-col is-freeze-col-edge' : 'wf-sheet-col-head is-frozen-col')
        : 'wf-sheet-col-head';
      const th = el(doc, 'th', cls, colIndexToLetters(startCol + c));
      if (c < freezeCols && th.style) th.style.left = `${colOffsets[c]}px`;
      headTr.append(th);
    }
    thead.append(headTr);
    table.append(thead);

    const tbody = el(doc, 'tbody');
    let selectedCell = null;
    const frozenRowEls = [];
    let estTop = COL_HEAD_HEIGHT;
    for (let r = 0; r < rows.length; r++) {
      const isFrozenRow = r < freezeRows;
      const tr = el(doc, 'tr', isFrozenRow ? 'wf-sheet-row is-frozen-row' : 'wf-sheet-row');
      const explicitHt = rowHeightMap.get(r);
      const scaledHt = explicitHt ? Math.round(explicitHt * zoom) : 0;
      if (scaledHt && tr.style) tr.style.height = `${scaledHt}px`;
      const rowNum = startRow + r + 1;
      const rowHead = el(
        doc,
        'th',
        isFrozenRow
          ? (r === freezeRows - 1 ? 'wf-sheet-row-head is-frozen-row is-freeze-row-edge' : 'wf-sheet-row-head is-frozen-row')
          : 'wf-sheet-row-head',
        String(rowNum),
      );
      if (isFrozenRow && rowHead.style) rowHead.style.top = `${estTop}px`;
      tr.append(rowHead);

      const cells = Array.isArray(rows[r]) ? rows[r] : [];
      const rowFrozenCells = isFrozenRow ? [rowHead] : [];
      const isDarkTheme = doc?.documentElement?.dataset?.theme === 'dark';
      for (let c = 0; c < colCount; c++) {
        if (coveredCells.has(`${r},${c}`)) continue;
        const merge = mergeStarts.get(`${r},${c}`);
        const entry = cells[c];
        const val = entry && typeof entry === 'object' ? String(entry.v ?? '') : String(entry ?? '');
        const formula = entry && typeof entry === 'object' && typeof entry.f === 'string' ? entry.f : '';
        const styleIdx = entry && typeof entry === 'object' && Number.isInteger(entry.s) ? entry.s : -1;
        const st = styleIdx >= 0 ? styles[styleIdx] : null;
        const isNumeric = entry && typeof entry === 'object' && entry.t === 'n';
        // Only stick a cell along an axis if its full merged span stays inside
        // the frozen pane; otherwise a wide banner would slide over scrolling cells.
        const cellFrozenRow = isFrozenRow && (!merge || merge.r2 < freezeRows);
        const cellFrozenCol = c < freezeCols && (!merge || merge.c2 < freezeCols);
        const wrapText = Boolean(st?.w) || val.includes('\n') || (merge && merge.rowSpan > 1);

        const clsParts = ['wf-sheet-cell'];
        if (formula) clsParts.push('has-formula');
        if (wrapText) clsParts.push('is-wrap');
        if (cellFrozenRow) clsParts.push('is-frozen-row');
        if (cellFrozenCol) clsParts.push('is-frozen-col');
        if (cellFrozenRow && ((merge ? merge.r2 : r) === freezeRows - 1)) clsParts.push('is-freeze-row-edge');
        if (cellFrozenCol && ((merge ? merge.c2 : c) === freezeCols - 1)) clsParts.push('is-freeze-col-edge');

        const td = el(doc, 'td', clsParts.join(' '), val);
        if (merge) {
          if (merge.rowSpan > 1) td.rowSpan = merge.rowSpan;
          if (merge.colSpan > 1) td.colSpan = merge.colSpan;
        }
        applySheetCellStyle(td, st, isNumeric, zoom, isDarkTheme);
        if (cellFrozenRow && td.style) td.style.top = `${estTop}px`;
        if (cellFrozenCol && td.style) td.style.left = `${colOffsets[c]}px`;
        if (cellFrozenRow) rowFrozenCells.push(td);
        if (formula) td.title = `${formula} → ${val}`;

        const refStart = `${colIndexToLetters(startCol + c)}${rowNum}`;
        const refText = merge
          ? `${refStart}:${colIndexToLetters(startCol + merge.c2)}${startRow + merge.r2 + 1}`
          : refStart;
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
      if (isFrozenRow) {
        frozenRowEls.push({tr, cells: rowFrozenCells});
        estTop += scaledHt || Math.round(25 * zoom);
      }
      tbody.append(tr);
    }
    table.append(tbody);
    wrap.replaceChildren(table);

    // Refine sticky top offsets from actual rendered row heights in real browsers.
    if (frozenRowEls.length > 0 && typeof globalThis.requestAnimationFrame === 'function') {
      globalThis.requestAnimationFrame(() => {
        if (disposed) return;
        let topPx = headTr.offsetHeight || COL_HEAD_HEIGHT;
        for (const item of frozenRowEls) {
          for (const cellEl of item.cells) {
            if (cellEl.style) cellEl.style.top = `${topPx}px`;
          }
          topPx += item.tr.offsetHeight || Math.round(25 * zoom);
        }
      });
    }
  }

  zoomOutBtn.onclick = () => {
    const idx = ZOOM_STEPS.indexOf(zoom);
    if (idx > 0) { zoom = ZOOM_STEPS[idx - 1]; renderGrid(); }
  };
  zoomInBtn.onclick = () => {
    const idx = ZOOM_STEPS.indexOf(zoom);
    if (idx >= 0 && idx < ZOOM_STEPS.length - 1) { zoom = ZOOM_STEPS[idx + 1]; renderGrid(); }
  };

  renderGrid();
  root.append(wrap);
  container.replaceChildren(root);
  return {
    dispose() {
      disposed = true;
    },
  };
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
