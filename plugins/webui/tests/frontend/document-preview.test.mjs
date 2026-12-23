import test from 'node:test';
import assert from 'node:assert/strict';
import {
  colIndexToLetters,
  mountPdfPreview,
  renderOfficePreview,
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
