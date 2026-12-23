import test from 'node:test';
import assert from 'node:assert/strict';
import {
  calculateDocxFit,
  colIndexToLetters,
  fixDocxSymbolBullets,
  installDocumentLinkSafety,
  mountDocxPreview,
  mountPdfPreview,
  mountPptxPreview,
  renderOfficePreview,
  sanitizeDocxCssText,
  sanitizeDocumentHref,
  validateDocxZipBounds,
} from '../../static/views/document-preview.mjs';
import {doc, descendants} from './fake-dom.mjs';

test('colIndexToLetters converts 0-based spreadsheet indices accurately', () => {
  assert.equal(colIndexToLetters(0), 'A');
  assert.equal(colIndexToLetters(25), 'Z');
  assert.equal(colIndexToLetters(26), 'AA');
  assert.equal(colIndexToLetters(27), 'AB');
  assert.equal(colIndexToLetters(701), 'ZZ');
});

test('spreadsheet preview renders sheet tabs, formula bar, and prevents XSS injection', () => {
  const host = doc.createElement('div');
  const selectedSheets = [];
  const inspected = {
    format: 'xlsx',
    kind: 'spreadsheet',
    sheets: ['Summary', 'RawData'],
    active_sheet: 'Summary',
    start_row: 0,
    start_col: 0,
    rows: [
      [{v: '<script>alert(1)</script>'}, {v: 'Total'}],
      [{v: '10'}, {v: '20', f: '=A2*2'}],
    ],
    warnings: ['preview notice'],
  };
  const handle = renderOfficePreview(doc, host, inspected, {
    onSelectSheet: name => selectedSheets.push(name),
  });
  const nodes = descendants(host);
  assert.equal(nodes.some(n => n.tagName === 'SCRIPT'), false, 'no raw HTML/script execution');
  assert.ok(nodes.some(n => n.textContent === '<script>alert(1)</script>'));

  const formulaCell = nodes.find(n => n.className?.includes('has-formula'));
  assert.ok(formulaCell, 'formula cell carries indicator');
  formulaCell.onclick();
  assert.equal(nodes.find(n => n.className === 'wf-formula-ref').textContent, 'B2');
  assert.match(nodes.find(n => n.className === 'wf-formula-expr').textContent, /=A2\*2.*20/);

  const rawTab = nodes.find(n => n.tagName === 'BUTTON' && n.textContent === 'RawData');
  rawTab.onclick();
  assert.deepEqual(selectedSheets, ['RawData']);
  handle.dispose();
});

test('spreadsheet preview renders merged cells, styles, frozen panes, column widths, and zoom', () => {
  const styledDoc = {
    createElement(tag) {
      const node = doc.createElement(tag);
      node.style = {};
      return node;
    },
  };
  const host = styledDoc.createElement('div');
  const inspected = {
    format: 'xlsx',
    kind: 'spreadsheet',
    sheets: ['Report'],
    active_sheet: 'Report',
    start_row: 0,
    start_col: 0,
    merges: [[0, 0, 0, 2], [1, 0, 2, 0]],
    col_widths: [180, 120, 120],
    row_heights: [[0, 40]],
    freeze_rows: 1,
    freeze_cols: 1,
    styles: [
      {b: true, bg: '#1F4E79', h: 'center', v: 'middle', w: true, bd: '2111'},
      {bg: '#FFF2CC'},
    ],
    rows: [
      [{v: 'Quarterly Summary', s: 0}],
      [{v: 'Group\nAlpha', s: 1}, {v: '12.5%', t: 'n'}, {v: '¥1,200.00', t: 'n'}],
      [{v: ''}, {v: '2025-01-21'}, {v: '99', t: 'n'}],
    ],
    warnings: [],
  };
  const handle = renderOfficePreview(styledDoc, host, inspected);
  const nodes = descendants(host);
  const cells = nodes.filter(n => n.tagName === 'TD');
  // 3x3 = 9 cells minus 2 covered in A1:C1 minus 1 covered in A2:A3 = 6 rendered TDs
  assert.equal(cells.length, 6);
  const banner = cells[0];
  assert.equal(banner.colSpan, 3);
  assert.equal(banner.style.backgroundColor, '#1F4E79');
  assert.equal(banner.style.color, '#f8fafc', 'dark fill without explicit fg auto-picks light contrast text');
  assert.equal(banner.style.fontWeight, '600');
  assert.equal(banner.style.textAlign, 'center');
  assert.ok(banner.className.includes('is-wrap'));
  assert.ok(banner.className.includes('is-frozen-row'));
  assert.ok(!banner.className.includes('is-frozen-col'), 'wide banner crossing freeze_cols must not stick horizontally');
  banner.onclick();
  assert.equal(nodes.find(n => n.className === 'wf-formula-ref').textContent, 'A1:C1');

  const groupCell = cells[1];
  assert.equal(groupCell.rowSpan, 2);
  assert.equal(groupCell.style.color, '#1a1d24', 'light fill without explicit fg auto-picks dark contrast text');
  assert.ok(groupCell.className.includes('is-frozen-col'));

  const numCell = cells[2];
  assert.equal(numCell.style.textAlign, 'right', 'numeric cells default to right alignment');

  const zoomIn = nodes.find(n => n.tagName === 'BUTTON' && n.textContent === '+');
  zoomIn.onclick();
  assert.equal(descendants(host).find(n => n.className === 'wf-doc-zoom').textContent, '115%');
  handle.dispose();
});

test('word and presentation previews render structured content safely and revoke image blobs on dispose', () => {
  const created = [];
  const revoked = [];
  const urlApi = {
    createObjectURL(blob) {
      created.push(blob);
      return `blob:doc-${created.length}`;
    },
    revokeObjectURL(u) {
      revoked.push(u);
    },
  };

  const wordHost = doc.createElement('div');
  const wordHandle = renderOfficePreview(doc, wordHost, {
    format: 'docx',
    kind: 'word',
    blocks: [
      {type: 'heading', level: 1, text: 'Spec <img src=x onerror=alert(1)>'},
      {type: 'paragraph', text: 'Bullet item', list: true},
      {type: 'table', rows: [['ColA', 'ColB'], ['1', '2']]},
      {type: 'image', media_type: 'image/png', width: 2, height: 2, data_base64: 'AAAA'},
    ],
    warnings: [],
  }, {urlApi});
  const wordNodes = descendants(wordHost);
  assert.ok(wordNodes.some(n => n.textContent.includes('Spec <img src=x onerror=alert(1)>')));
  assert.ok(wordNodes.some(n => n.tagName === 'IMG' && n.src === 'blob:doc-1'));
  wordHandle.dispose();
  assert.deepEqual(revoked, ['blob:doc-1']);

  const pptxHost = doc.createElement('div');
  const pptxHandle = renderOfficePreview(doc, pptxHost, {
    format: 'pptx',
    kind: 'presentation',
    slide_count: 2,
    slides: [
      {index: 1, title: 'Cover', paragraphs: ['Intro'], tables: [], images: [], notes: 'Say hello'},
      {index: 2, title: 'Details', paragraphs: ['Point A'], tables: [[['K', 'V'], ['x', '1']]], images: [{media_type: 'image/png', data_base64: 'BBBB'}], notes: null},
    ],
    warnings: [],
  }, {urlApi});
  assert.match(pptxHost.textContent, /第 1 \/ 2 页/);
  assert.match(pptxHost.textContent, /Cover/);
  assert.match(pptxHost.textContent, /Say hello/);
  const nextBtn = descendants(pptxHost).find(n => n.tagName === 'BUTTON' && n.textContent === '下一页');
  nextBtn.onclick();
  assert.match(pptxHost.textContent, /第 2 \/ 2 页/);
  assert.match(pptxHost.textContent, /Details/);
  assert.ok(descendants(pptxHost).some(n => n.tagName === 'IMG' && n.src === 'blob:doc-2'));
  pptxHandle.dispose();
  assert.deepEqual(revoked, ['blob:doc-1', 'blob:doc-2']);
});

test('mountPdfPreview loads via injected pdfjs loader with isEvalSupported:false, paginates, and destroys on dispose', async () => {
  const host = doc.createElement('div');
  host.clientWidth = 600;
  let capturedOpts = null;
  let destroyed = false;
  const renderedPages = [];
  const fakeDoc = {
    numPages: 3,
    async getPage(num) {
      renderedPages.push(num);
      return {
        getViewport: ({scale}) => ({width: 500 * scale, height: 700 * scale}),
        render: () => ({promise: Promise.resolve(), cancel() {}}),
      };
    },
    destroy() {
      destroyed = true;
    },
  };
  const fakeDocDom = {
    createElement(tag) {
      const node = doc.createElement(tag);
      if (tag === 'canvas') {
        node.style = {};
        node.getContext = () => ({});
      }
      return node;
    },
  };
  const handle = mountPdfPreview(fakeDocDom, host, {
    bytes: new Uint8Array([0x25, 0x50, 0x44, 0x46]),
    pdfLoader: async () => ({
      getDocument(opts) {
        capturedOpts = opts;
        return {promise: Promise.resolve(fakeDoc)};
      },
    }),
    win: {devicePixelRatio: 1},
  });
  await handle.ready;
  assert.equal(capturedOpts.isEvalSupported, false, 'PDF.js must disable eval under strict CSP');
  assert.equal(capturedOpts.cMapPacked, true);
  assert.equal(capturedOpts.cMapUrl, '/static/vendor/pdfjs/cmaps/');
  assert.deepEqual(renderedPages, [1]);

  const nextBtn = descendants(host).find(n => n.tagName === 'BUTTON' && n.textContent === '下一页');
  nextBtn.onclick();
  await new Promise(r => setTimeout(r, 10));
  assert.deepEqual(renderedPages, [1, 2]);
  handle.dispose();
  assert.equal(destroyed, true);
});

test('document link sanitizer blocks unsafe schemes and strips dangerous href attributes', () => {
  assert.equal(sanitizeDocumentHref('https://example.org/docs?a=1'), 'https://example.org/docs?a=1');
  assert.equal(sanitizeDocumentHref('#section-2'), '#section-2');
  for (const bad of ['javascript:alert(1)', 'java\nscript:alert(1)', 'data:text/html,<script>', 'file:///etc/passwd', '#bad href', '']) {
    assert.equal(sanitizeDocumentHref(bad), null, bad);
  }

  const root = doc.createElement('div');
  const badLink = doc.createElement('a');
  badLink.setAttribute('href', 'javascript:alert(1)');
  badLink.removeAttribute = key => { delete badLink.attributes[key]; };
  const okLink = doc.createElement('a');
  okLink.setAttribute('href', 'https://example.org');
  okLink.setAttribute('target', '_blank');
  okLink.removeAttribute = key => { delete okLink.attributes[key]; };
  const hashLink = doc.createElement('a');
  hashLink.setAttribute('href', '#section-2');
  hashLink.removeAttribute = key => { delete hashLink.attributes[key]; };
  root.querySelectorAll = () => [badLink, okLink, hashLink];
  const jumped = [];
  const dispose = installDocumentLinkSafety(root, {onAnchor: id => jumped.push(id)});
  assert.equal(badLink.getAttribute('href'), null);
  assert.equal(badLink.getAttribute('aria-disabled'), 'true');
  assert.equal(badLink.getAttribute('title'), null);
  assert.equal(okLink.getAttribute('href'), null, 'external href is removed so auxclick/context-menu cannot navigate');
  assert.equal(okLink.getAttribute('target'), null);
  assert.equal(okLink.getAttribute('aria-disabled'), 'true');
  assert.equal(okLink.getAttribute('title'), 'https://example.org/');
  assert.equal(hashLink.getAttribute('href'), '#section-2');

  let prevented = false;
  root.dispatch('click', {
    target: {closest: () => hashLink},
    preventDefault() { prevented = true; },
  });
  assert.equal(prevented, true);
  assert.deepEqual(jumped, ['section-2']);
  let auxPrevented = false;
  root.dispatch('auxclick', {
    target: {closest: () => okLink},
    preventDefault() { auxPrevented = true; },
  });
  assert.equal(auxPrevented, true);
  dispose();
});

test('validateDocxZipBounds rejects oversized uncompressed ZIP entries and spreadsheet dark theme drops dark fg without bg', () => {
  // Craft a minimal ZIP central directory + EOCD declaring one 100 MiB uncompressed entry.
  const buf = new Uint8Array(46 + 22);
  const view = new DataView(buf.buffer);
  buf[0] = 0x50; buf[1] = 0x4b; // PK
  // Central directory header at offset 0 (minimal synthetic test)
  view.setUint32(0, 0x02014b50, true);
  view.setUint32(24, 100 * 1024 * 1024, true); // uncompressed size = 100 MiB
  // EOCD at offset 46
  view.setUint32(46, 0x06054b50, true);
  view.setUint16(46 + 10, 1, true); // total entries = 1
  view.setUint32(46 + 12, 46, true); // CD size
  view.setUint32(46 + 16, 0, true); // CD offset
  assert.throws(() => validateDocxZipBounds(buf), /uncompressed size limit/);

  // Non-PK preamble before a ZIP EOCD must fail fast instead of bypassing bounds checks.
  const preamble = new Uint8Array(buf.length + 1);
  preamble[0] = 0x00;
  preamble.set(buf, 1);
  assert.throws(() => validateDocxZipBounds(preamble), /Invalid ZIP archive/);

  // Partial ZIP64 EOCD sentinels (diskNumber / cdDisk / diskEntries === 0xffff) must be rejected.
  const zip64 = new Uint8Array(22);
  const z64View = new DataView(zip64.buffer);
  zip64[0] = 0x50; zip64[1] = 0x4b;
  z64View.setUint32(0, 0x06054b50, true);
  z64View.setUint16(4, 0xffff, true);
  assert.throws(() => validateDocxZipBounds(zip64), /ZIP64/);

  // CSS sanitizer strips quoted URLs containing opposite quotes/parens, image-set, and CSS escapes.
  assert.equal(sanitizeDocxCssText(`background:url("https://evil.invalid/a'b")`), 'background:none');
  assert.equal(sanitizeDocxCssText(`background:url('/static/icon.svg?x=)')`), 'background:none');
  assert.equal(sanitizeDocxCssText(`background:image-set("https://evil.invalid/x.png" 1x)`), 'background:none');
  assert.equal(sanitizeDocxCssText(`@\\69 mport "https://evil.invalid/a.css";color:red`), 'color:red');
  assert.equal(sanitizeDocxCssText(`background:\\75 rl(https://evil.invalid/x.png)`), 'background:none');
  const safeData = `background:url("data:image/png;base64,iVBORw0KGgo=")`;
  assert.equal(sanitizeDocxCssText(safeData), safeData);

  const darkDoc = {
    documentElement: {dataset: {theme: 'dark'}},
    createElement(tag) {
      const node = doc.createElement(tag);
      node.style = {};
      return node;
    },
  };
  const host = darkDoc.createElement('div');
  const handle = renderOfficePreview(darkDoc, host, {
    format: 'xlsx',
    kind: 'spreadsheet',
    sheets: ['Dark'],
    active_sheet: 'Dark',
    start_row: 0,
    start_col: 0,
    styles: [{fg: '#1F4E79'}, {fg: '#93C5FD'}],
    rows: [[{v: 'DarkText', s: 0}, {v: 'LightText', s: 1}]],
    warnings: [],
  });
  const tds = descendants(host).filter(n => n.tagName === 'TD');
  assert.equal(tds[0].style.color, undefined, 'dark fg without bg must fall back to theme text in dark mode');
  assert.equal(tds[1].style.color, '#93C5FD', 'light fg without bg stays visible in dark mode');
  handle.dispose();
});

test('fixDocxSymbolBullets maps private-use Symbol glyphs and calculateDocxFit shrinks without upscaling', () => {
  const styleContainer = doc.createElement('div');
  const styleEl = doc.createElement('style');
  styleEl.textContent = '.list::before{content:"\uf0b7";}.sq::before{content:"\uf0a7";}';
  styleContainer.querySelectorAll = () => [styleEl];
  fixDocxSymbolBullets(styleContainer);
  assert.equal(styleEl.textContent, '.list::before{content:"\u2022";}.sq::before{content:"\u25aa";}');

  assert.deepEqual(calculateDocxFit({availableWidth: 400, naturalWidth: 800, naturalHeight: 1000}), {
    scale: 0.5,
    width: 400,
    height: 500,
  });
  assert.deepEqual(calculateDocxFit({availableWidth: 1200, naturalWidth: 800, naturalHeight: 1000}), {
    scale: 1,
    width: 800,
    height: 1000,
  });
});

test('mountDocxPreview passes ZCode safe layout options, scales fit-frame, and triggers fallback on error', async () => {
  const styledDoc = {
    createElement(tag) {
      const node = doc.createElement(tag);
      node.style = {};
      return node;
    },
  };
  const host = styledDoc.createElement('div');
  host.clientWidth = 500;
  let capturedOpts = null;
  const handle = mountDocxPreview(styledDoc, host, {
    bytes: new Uint8Array([0x50, 0x4b, 0x03, 0x04]),
    docxLoader: async () => ({
      async renderAsync(_buf, bodyEl, styleEl, opts) {
        capturedOpts = opts;
        const wrapper = styledDoc.createElement('div');
        wrapper.className = `${opts.className}-wrapper`;
        const sec1 = styledDoc.createElement('section');
        sec1.className = opts.className;
        const sec2 = styledDoc.createElement('section');
        sec2.className = opts.className;
        wrapper.append(sec1, sec2);
        bodyEl.append(wrapper);
        bodyEl.querySelector = sel => (sel === `.${opts.className}-wrapper` ? wrapper : null);
        bodyEl.querySelectorAll = sel => (sel === `section.${opts.className}` ? [sec1, sec2] : []);
        const st = styledDoc.createElement('style');
        st.textContent = 'li::before{content:"\uf0b7"}';
        styleEl.append(st);
        styleEl.querySelectorAll = sel => (sel === 'style' ? [st] : []);
      },
    }),
    win: {},
  });
  await handle.ready;
  assert.equal(capturedOpts.ignoreLastRenderedPageBreak, true);
  assert.equal(capturedOpts.experimental, false);
  assert.equal(capturedOpts.renderAltChunks, false);
  assert.equal(capturedOpts.ignoreFonts, true);
  assert.equal(capturedOpts.breakPages, true);
  assert.match(host.textContent, /共 2 页/);
  handle.dispose();

  let fallbackErr = null;
  const errHandle = mountDocxPreview(styledDoc, host, {
    bytes: new Uint8Array([1, 2, 3]),
    docxLoader: async () => ({
      async renderAsync() { throw new Error('corrupt docx'); },
    }),
    onFallback: err => { fallbackErr = err; },
    win: {},
  });
  await errHandle.ready;
  assert.match(String(fallbackErr?.message), /corrupt docx/);
  errHandle.dispose();
});

test('mountPptxPreview renders lazy slides with pdfjs:false, paginates, zooms, and revokes media cache on dispose', async () => {
  const styledDoc = {
    createElement(tag) {
      const node = doc.createElement(tag);
      node.style = {};
      return node;
    },
  };
  const host = styledDoc.createElement('div');
  host.clientWidth = 524;
  const renderedSlides = [];
  let capturedRenderOpts = null;
  let slideDisposed = 0;
  const revoked = [];
  const handle = mountPptxPreview(styledDoc, host, {
    bytes: new Uint8Array([0x50, 0x4b, 0x03, 0x04]),
    urlApi: {revokeObjectURL(u) { revoked.push(u); }},
    pptxLoader: async () => ({
      RECOMMENDED_ZIP_LIMITS: {maxEntries: 500},
      async parseZipLazyMedia() { return {mock: true}; },
      buildPresentation() {
        return {
          width: 960,
          height: 540,
          slides: [{id: 's1'}, {id: 's2'}],
        };
      },
      materializeSlideNodes() {},
      renderSlide(_pres, slide, opts) {
        renderedSlides.push(slide.id);
        capturedRenderOpts = opts;
        opts.mediaUrlCache.set(`media-${slide.id}`, `blob:pptx-${slide.id}`);
        const elNode = styledDoc.createElement('div');
        elNode.textContent = `Slide ${slide.id}`;
        return {
          element: elNode,
          ready: Promise.resolve(),
          dispose() { slideDisposed++; },
        };
      },
    }),
    win: {},
  });
  await handle.ready;
  assert.deepEqual(renderedSlides, ['s1']);
  assert.equal(capturedRenderOpts.pdfjs, false);
  assert.match(host.textContent, /\/ 2/);
  assert.match(host.textContent, /Slide s1/);

  const nextBtn = descendants(host).find(n => n.tagName === 'BUTTON' && n.textContent === '下一页');
  nextBtn.onclick();
  assert.deepEqual(renderedSlides, ['s1', 's2']);
  assert.equal(slideDisposed, 1);

  const zoomInBtn = descendants(host).find(n => n.tagName === 'BUTTON' && n.textContent === '+');
  zoomInBtn.onclick();
  assert.notEqual(descendants(host).find(n => n.className === 'wf-doc-zoom').textContent, '适应');

  handle.dispose();
  assert.equal(slideDisposed, 2);
  assert.deepEqual(revoked, ['blob:pptx-s1', 'blob:pptx-s2']);
});
