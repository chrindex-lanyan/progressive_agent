import test from 'node:test';
import assert from 'node:assert/strict';
import {Node} from './fake-dom.mjs';

class TestEl extends Node {
  constructor(tag) {
    super(tag);
    this.style = {};
    this.hidden = false;
    this.disabled = false;
    this._classes = new Set();
    this.classList = {
      add: (...cs) => cs.forEach(c => this._classes.add(c)),
      remove: (...cs) => cs.forEach(c => this._classes.delete(c)),
      toggle: (c, force) => {
        const on = force === undefined ? !this._classes.has(c) : !!force;
        if (on) this._classes.add(c); else this._classes.delete(c);
        return on;
      },
      contains: c => this._classes.has(c),
    };
  }
  removeChild(child) {
    const idx = this.childNodes.indexOf(child);
    if (idx >= 0) this.childNodes.splice(idx, 1);
    return child;
  }
  dispatchEvent(ev) { return this.dispatch(ev.type, ev); }
}

function createFakeDocument() {
  const body = new TestEl('body');
  const findById = (root, id) => {
    if (!root || typeof root !== 'object') return null;
    if (root.id === id) return root;
    for (const child of root.childNodes || []) {
      const hit = findById(child, id);
      if (hit) return hit;
    }
    return null;
  };
  return {
    body,
    createElement: tag => new TestEl(tag),
    createTextNode: value => new Node('#text', String(value)),
    getElementById: id => findById(body, id),
  };
}
import {createInspectorSpaceController, createWorkspaceFilesView} from '../../static/views/workspace-files.mjs';

function buildFixture(caps = ['workspace.files.list', 'workspace.files.read', 'workspace.files.write']) {
  const doc = createFakeDocument();
  const ids = [
    ['button', 'inspector-space-session'],
    ['button', 'inspector-space-files'],
    ['button', 'inspector-more'],
    ['div', 'inspector-session-space'],
    ['section', 'inspector-files-space'],
    ['p', 'wf-unavailable'],
    ['div', 'wf-shell'],
    ['input', 'wf-filter'],
    ['button', 'wf-refresh'],
    ['button', 'wf-new-btn'],
    ['button', 'wf-venv-toggle'],
    ['div', 'wf-new-bar'],
    ['form', 'wf-new-form'],
    ['input', 'wf-new-path'],
    ['button', 'wf-new-cancel'],
    ['section', 'wf-venv-panel'],
    ['p', 'wf-venv-summary'],
    ['div', 'wf-venv-groups'],
    ['pre', 'wf-venv-log'],
    ['button', 'wf-venv-refresh'],
    ['button', 'wf-venv-remove-all'],
    ['p', 'wf-status'],
    ['div', 'wf-tree'],
    ['section', 'wf-viewer'],
    ['p', 'wf-viewer-empty'],
    ['header', 'wf-viewer-head'],
    ['span', 'wf-viewer-path'],
    ['span', 'wf-viewer-meta'],
    ['span', 'wf-viewer-dirty'],
    ['div', 'wf-viewer-actions'],
    ['div', 'wf-conflict-banner'],
    ['span', 'wf-conflict-text'],
    ['button', 'wf-conflict-reload'],
    ['div', 'wf-viewer-body'],
    ['div', 'wf-editor-wrap'],
    ['div', 'wf-editor-gutter'],
    ['pre', 'wf-editor-backdrop'],
    ['code', 'wf-editor-code'],
    ['div', 'wf-editor-footer'],
    ['textarea', 'wf-editor'],
  ];
  for (const [tag, id] of ids) {
    const node = doc.createElement(tag);
    node.id = id;
    if (id === 'inspector-files-space' || id === 'wf-new-bar' || id === 'wf-venv-panel' || id === 'wf-conflict-banner' || id === 'wf-editor-wrap' || id === 'wf-viewer-dirty') {
      node.hidden = true;
    }
    doc.body.append(node);
  }
  const state = {
    authenticated: true,
    workbench: false,
    workspaceId: null,
    capabilities: new Set(caps),
  };
  return {doc, state};
}

function findButtons(root, predicate) {
  const out = [];
  const walk = node => {
    if (!node || typeof node !== 'object') return;
    if (node.tagName === 'BUTTON' && predicate(node)) out.push(node);
    for (const child of node.children || []) walk(child);
  };
  walk(root);
  return out;
}

test('inspector space controller switches in memory and hides inspector-more on files space', () => {
  const {doc} = buildFixture();
  const seen = [];
  const ctrl = createInspectorSpaceController({
    sessionBtn: doc.getElementById('inspector-space-session'),
    filesBtn: doc.getElementById('inspector-space-files'),
    sessionSpace: doc.getElementById('inspector-session-space'),
    filesSpace: doc.getElementById('inspector-files-space'),
    moreBtn: doc.getElementById('inspector-more'),
    onChange: space => seen.push(space),
  });
  assert.equal(ctrl.current(), 'session');
  assert.equal(doc.getElementById('inspector-session-space').hidden, false);
  assert.equal(doc.getElementById('inspector-files-space').hidden, true);
  assert.equal(doc.getElementById('inspector-more').hidden, false);

  ctrl.select('files');
  assert.equal(ctrl.current(), 'files');
  assert.equal(doc.getElementById('inspector-session-space').hidden, true);
  assert.equal(doc.getElementById('inspector-files-space').hidden, false);
  assert.equal(doc.getElementById('inspector-more').hidden, true);
  assert.deepEqual(seen, ['files']);

  // Keyboard ArrowLeft returns to session space and restores inspector-more.
  let prevented = false;
  doc.getElementById('inspector-space-files').dispatchEvent({
    type: 'keydown',
    key: 'ArrowLeft',
    preventDefault() { prevented = true; },
  });
  assert.equal(prevented, true);
  assert.equal(ctrl.current(), 'session');
  assert.equal(doc.getElementById('inspector-more').hidden, false);
});

test('workspace files lists, filters, edits with SHA-256 CAS, handles conflict, and never probes python for text files', async () => {
  const {doc, state} = buildFixture();
  const calls = [];
  const hostCalls = [];
  let diskSha = 'a'.repeat(64);
  let diskContent = 'fn main() {}\n';
  let triggerConflict = false;

  const rpc = {
    async call(method, params) {
      calls.push([method, params]);
      if (method === 'workspace.files.list') {
        if (!params.path) {
          return {
            path: '',
            entries: [
              {name: 'src', path: 'src', kind: 'dir', bytes: 0, extension: '', media_kind: 'directory', mime: ''},
              {name: 'README.md', path: 'README.md', kind: 'file', bytes: 12, extension: 'md', media_kind: 'text', mime: 'text/markdown'},
            ],
            truncated: false,
            total_seen: 2,
          };
        }
        return {
          path: 'src',
          entries: [
            {name: 'main.rs', path: 'src/main.rs', kind: 'file', bytes: diskContent.length, extension: 'rs', media_kind: 'text', mime: 'text/plain'},
          ],
          truncated: false,
          total_seen: 1,
        };
      }
      if (method === 'workspace.files.read') {
        return {
          path: params.path,
          bytes: diskContent.length,
          offset: 0,
          chunk_bytes: diskContent.length,
          next_offset: diskContent.length,
          has_more: false,
          sha256: diskSha,
          encoding: 'utf8',
          content: diskContent,
          binary: false,
          truncated: false,
          writable: true,
          media: {extension: 'rs', kind: 'text', mime: 'text/plain', display_aware: false},
        };
      }
      if (method === 'workspace.files.write') {
        if (params.create) {
          return {path: params.path, bytes: 0, sha256: 'c'.repeat(64), created: true};
        }
        if (triggerConflict) {
          const err = new Error('file changed');
          err.data = {code: 'workspace_file_conflict', current_sha256: 'd'.repeat(64)};
          throw err;
        }
        assert.equal(params.expected_sha256, diskSha);
        diskContent = params.content;
        diskSha = 'b'.repeat(64);
        return {path: params.path, bytes: diskContent.length, sha256: diskSha, created: false};
      }
      throw new Error('unexpected rpc ' + method);
    },
    async host(method, params) {
      hostCalls.push([method, params]);
      return {};
    },
  };

  const view = createWorkspaceFilesView(state, {document: doc, rpc, confirmDiscard: () => false});
  await view.fetchDirectory('');
  await view.toggleDir('src');
  assert.equal(findButtons(doc.getElementById('wf-tree'), b => b.dataset.path === 'src/main.rs').length, 1);

  // Filter narrows visible tree rows to matching file.
  doc.getElementById('wf-filter').value = 'main';
  doc.getElementById('wf-filter').oninput();
  assert.equal(findButtons(doc.getElementById('wf-tree'), b => b.dataset.path === 'README.md').length, 0);
  assert.equal(findButtons(doc.getElementById('wf-tree'), b => b.dataset.path === 'src/main.rs').length, 1);

  // Open file and enter edit mode.
  await view.openEntry('src/main.rs');
  assert.equal(hostCalls.length, 0, 'opening code files must never probe python venv');
  const editBtn = doc.getElementById('wf-edit-btn');
  assert.ok(editBtn);
  editBtn.onclick();

  // Modify draft -> dirty guard blocks switching files when confirmDiscard returns false.
  doc.getElementById('wf-editor').value = 'fn main() { println!("hi"); }\n';
  doc.getElementById('wf-editor').oninput();
  assert.equal(view.hasDirty(), true);
  assert.equal(await view.openEntry('README.md'), false);

  // Save with matching expected_sha256 succeeds and clears dirty flag.
  assert.equal(await view.saveEntry(), true);
  assert.equal(view.hasDirty(), false);
  assert.equal(view.state().currentFile.sha256, 'b'.repeat(64));

  // CAS conflict keeps user draft intact and reveals conflict banner.
  doc.getElementById('wf-editor').value = 'fn main() { /* local draft */ }\n';
  doc.getElementById('wf-editor').oninput();
  triggerConflict = true;
  assert.equal(await view.saveEntry(), false);
  assert.equal(doc.getElementById('wf-conflict-banner').hidden, false);
  assert.equal(view.state().draftText, 'fn main() { /* local draft */ }\n');
  assert.equal(hostCalls.length, 0, 'normal edit/save must never touch python venv');
});

test('pdf preview degrades cleanly without python3 and requires explicit two-step confirm when installing', async () => {
  const {doc, state} = buildFixture();
  const hostCalls = [];
  let venvState = {
    venv_dir: '/tmp/webui-venv',
    exists: false,
    python3_available: false,
    python3_version: null,
    venv_module_available: false,
    busy: false,
    groups: [
      {id: 'pdf', label: 'PDF 预览', description: 'PDF', packages: ['pypdf'], extensions: ['pdf'], installed: false},
    ],
  };

  const rpc = {
    async call(method, params) {
      if (method === 'workspace.files.read') {
        return {
          path: params.path,
          bytes: 1024,
          offset: 0,
          chunk_bytes: 0,
          next_offset: 0,
          has_more: true,
          sha256: 'f'.repeat(64),
          encoding: 'omitted',
          content: null,
          binary: true,
          truncated: false,
          writable: false,
          media: {extension: 'pdf', kind: 'document', mime: 'application/pdf', display_aware: false},
        };
      }
      if (method === 'webui.venv.extract_preview') {
        return {
          kind: 'pdf',
          title: 'Spec',
          total_sections: 1,
          truncated: false,
          sections: [{label: '第 1 页', text: 'Hello PDF'}],
        };
      }
      return {path: '', entries: [], truncated: false, total_seen: 0};
    },
    async host(method, params) {
      hostCalls.push([method, params]);
      if (method === 'webui.venv.status') return venvState;
      if (method === 'webui.venv.install') {
        assert.equal(params.confirm, true);
        assert.equal(params.group, 'pdf');
        venvState = {
          ...venvState,
          exists: true,
          groups: [{...venvState.groups[0], installed: true}],
        };
        return {installed_group: 'pdf', ok: true, output: 'Successfully installed pypdf', status: venvState};
      }
      throw new Error('unexpected host rpc ' + method);
    },
  };

  const view = createWorkspaceFilesView(state, {document: doc, rpc});
  await view.openEntry('report.pdf');
  await new Promise(r => setImmediate(r));
  assert.equal(hostCalls.length, 1);
  assert.equal(hostCalls[0][0], 'webui.venv.status');
  // Without python3, NO install button is shown.
  assert.equal(findButtons(doc.getElementById('wf-viewer-body'), b => b.textContent.includes('启用')).length, 0);

  // Now simulate python3 + venv available (still not installed by default).
  venvState = {...venvState, python3_available: true, python3_version: 'Python 3.13.5', venv_module_available: true};
  await view.refreshVenvStatus();
  const enableBtn = findButtons(doc.getElementById('wf-viewer-body'), b => b.textContent.includes('启用'))[0];
  assert.ok(enableBtn);
  enableBtn.onclick();
  // First click only opens inline confirmation, never installs immediately.
  assert.equal(hostCalls.some(([m]) => m === 'webui.venv.install'), false);

  const confirmBtn = findButtons(doc.getElementById('wf-viewer-body'), b => b.textContent.includes('确认安装'))[0];
  assert.ok(confirmBtn);
  confirmBtn.onclick();
  await new Promise(r => setImmediate(r));
  await new Promise(r => setImmediate(r));
  assert.equal(hostCalls.some(([m, p]) => m === 'webui.venv.install' && p.confirm === true && p.group === 'pdf'), true);
  assert.equal(view.state().docPreview?.data?.sections?.[0]?.text, 'Hello PDF');
});
test('raster images stream in chunks into blob URLs and SVG toggles safe img preview vs highlighted source', async () => {
  const {doc, state} = buildFixture();
  const createdBlobs = [];
  const revokedUrls = [];
  const fakeUrl = {
    createObjectURL(blob) {
      const u = `blob:test/${createdBlobs.length + 1}`;
      createdBlobs.push({u, type: blob.type, size: blob.size});
      return u;
    },
    revokeObjectURL(u) { revokedUrls.push(u); },
  };
  const rpc = {
    async call(method, params) {
      if (method === 'workspace.files.read' && params.path === 'shot.png') {
        if (params.encoding === 'base64') {
          return {
            path: 'shot.png', bytes: 6, offset: 0, chunk_bytes: 6, next_offset: 6,
            has_more: false, sha256: '1'.repeat(64), encoding: 'base64',
            content: Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a]).toString('base64'),
            binary: true, truncated: false, writable: false,
            media: {extension: 'png', kind: 'image', mime: 'image/png', display_aware: false},
          };
        }
        return {
          path: 'shot.png', bytes: 6, offset: 0, chunk_bytes: 0, next_offset: 0,
          has_more: true, sha256: '1'.repeat(64), encoding: 'omitted', content: null,
          binary: true, truncated: false, writable: false,
          media: {extension: 'png', kind: 'image', mime: 'image/png', display_aware: false},
        };
      }
      if (method === 'workspace.files.read' && params.path === 'icon.svg') {
        return {
          path: 'icon.svg', bytes: 28, offset: 0, chunk_bytes: 28, next_offset: 28,
          has_more: false, sha256: '2'.repeat(64), encoding: 'utf8',
          content: '<svg viewBox="0 0 1 1"></svg>',
          binary: false, truncated: false, writable: true,
          media: {extension: 'svg', kind: 'image', mime: 'image/svg+xml', display_aware: false},
        };
      }
      return {path: '', entries: [], truncated: false, total_seen: 0};
    },
    async host() { throw new Error('must never probe python for images'); },
  };

  const view = createWorkspaceFilesView(state, {document: doc, rpc, urlApi: fakeUrl});
  await view.openEntry('shot.png');
  assert.equal(createdBlobs.length, 1);
  assert.equal(createdBlobs[0].type, 'image/png');
  assert.equal(createdBlobs[0].size, 6);
  assert.equal(view.state().currentFile._imageUrl, 'blob:test/1');

  // Switching to SVG revokes the previous PNG blob URL and builds a safe image/svg+xml blob URL.
  await view.openEntry('icon.svg');
  assert.deepEqual(revokedUrls, ['blob:test/1']);
  assert.equal(createdBlobs.length, 2);
  assert.match(createdBlobs[1].type, /^image\/svg\+xml/);
  assert.equal(view.state().currentFile._imageUrl, 'blob:test/2');

  // Clicking 源码 toggles to highlighted XML source.
  const srcBtn = findButtons(doc.getElementById('wf-viewer-actions'), b => b.textContent === '源码')[0];
  assert.ok(srcBtn);
  srcBtn.onclick();
  assert.ok(doc.getElementById('wf-viewer-body').textContent.includes('<svg'));
});
