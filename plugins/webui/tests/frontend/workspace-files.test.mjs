import test from 'node:test';
import assert from 'node:assert/strict';
import {Node, descendants} from './fake-dom.mjs';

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
    ['div', 'inspector-session-space'],
    ['section', 'inspector-files-space'],
    ['p', 'wf-unavailable'],
    ['div', 'wf-shell'],
    ['input', 'wf-filter'],
    ['button', 'wf-copy'],
    ['button', 'wf-download'],
    ['button', 'wf-refresh'],
    ['button', 'wf-new-btn'],
    ['button', 'wf-tree-toggle'],
    ['button', 'wf-viewer-toggle'],
    ['button', 'wf-venv-toggle'],
    ['div', 'wf-new-bar'],
    ['form', 'wf-new-form'],
    ['select', 'wf-new-kind'],
    ['input', 'wf-new-path'],
    ['button', 'wf-new-submit'],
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

test('file preview requests Git history only on an explicit click', async()=>{
  const {doc,state}=buildFixture(['workspace.files.list','workspace.files.read','workspace.git.review']);
  const logs=[];
  const rpc={async call(method,{path}){return {path,encoding:'utf8',content:'hello',bytes:5};}};
  const view=createWorkspaceFilesView(state,{document:doc,rpc,onFileHistory:path=>logs.push(path)});
  await view.openEntry('src/a.rs');
  assert.equal(logs.length,0);
  findButtons(doc.getElementById('wf-viewer-actions'),node=>node.title==='查看文件历史')[0].onclick();
  assert.deepEqual(logs,['src/a.rs']);
});

test('Markdown preview resolves local files relative to the document, deduplicates reads and releases images', async () => {
  const {doc, state} = buildFixture();
  const content = [
    '![架构](../图表/流程%20(1).svg "说明")',
    '**![](<../图表/流程 (1).svg>)**',
    '|图片|文件|', '|---|---|', '|![图](.\\img\\pic.JPG?v=2)|[笔记](notes.md)|',
    '![外部](https://example.org/external.png)',
    '![越界](../../%2e%2e/secret.png) ![绝对](C:\\images\\secret.png) ![共享](//server/icon.png)',
    '![无效](file:///private.png) ![脚本](javascript:evil.png) ![无效](%xx.png)',
    '`![示例](no.png)`', '~~~', '![示例](no.png)', '~~~',
  ].join('\n');
  const reads = [], blobs = [], revoked = [];
  const rpc = {async call(method, {path, encoding, offset}) {
    if (method !== 'workspace.files.read') return {entries: []};
    reads.push(path);
    if (encoding !== 'base64') return {path, content, encoding:'utf8'};
    return {bytes:4, content:offset ? 'Y2Q=' : 'YWI=', next_offset:offset+2, has_more:offset===0};
  }};
  const urlApi = {createObjectURL(blob) {return 'blob:test/'+blobs.push(blob);}, revokeObjectURL(url) {revoked.push(url);}};
  const view = createWorkspaceFilesView(state, {document:doc, rpc, urlApi});
  await view.openEntry('docs/guide/README.md');
  await new Promise(resolve => setImmediate(resolve));
  const body = doc.getElementById('wf-viewer-body');
  const images = descendants(body).filter(n => n.tagName==='IMG');
  assert.deepEqual(images.map(img=>img.alt), ['架构','docs/图表/流程 (1).svg','图']);
  assert.equal(images[0].src, images[1].src);
  assert.equal(descendants(body).find(n=>n.tagName==='A').getAttribute('href'), 'https://example.org/external.png');
  assert.deepEqual(reads.slice(1).sort(), ['docs/图表/流程 (1).svg','docs/guide/img/pic.JPG'].flatMap(p=>[p,p]).sort());
  assert.deepEqual(blobs.map(b=>b.type).sort(), ['image/jpeg','image/svg+xml;charset=utf-8']);
  assert.ok(blobs.every(blob=>blob.size===4));
  findButtons(body,b=>b.textContent==='笔记')[0].click();
  assert.equal(reads.at(-1),'docs/guide/notes.md');
  await new Promise(resolve => setImmediate(resolve));
  assert.deepEqual(revoked.sort(), ['blob:test/1','blob:test/2']);
  view.reset();
});

test('Markdown image reads report session expiry through the file pane', async () => {
  const {doc,state}=buildFixture();
  let expired=0;
  const rpc={async call(method,{path,encoding}){
    if(method!=='workspace.files.read')return {entries:[]};
    if(encoding)throw Object.assign(new Error('expired'),{status:401});
    return {path,encoding:'utf8',content:'![图](image.png)'};
  }};
  const view=createWorkspaceFilesView(state,{document:doc,rpc,onUnauthorized:()=>expired++});
  await view.openEntry('README.md');
  await new Promise(resolve=>setImmediate(resolve));
  assert.equal(expired,1);
});

test('Markdown unavailable images stay local and switching to source cancels remaining chunks', async () => {
  const {doc, state} = buildFixture();
  let finish, calls = 0;
  const rpc = {async call(method, {path, encoding}) {
    if (method !== 'workspace.files.read') return {entries:[]};
    if (!encoding) return {path, encoding:'utf8', content:'![缺失](gone.png) ![超大](large.jpg) ![延迟](late.png)'};
    calls++;
    if (path==='gone.png') throw new Error('failed');
    if (path==='large.jpg') return {bytes:9*1024*1024, next_offset:12, has_more:true};
    return new Promise(resolve=>{finish=resolve;});
  }};
  const view = createWorkspaceFilesView(state, {document:doc, rpc});
  await view.openEntry('README.md');
  await new Promise(resolve=>setImmediate(resolve));
  const body = doc.getElementById('wf-viewer-body');
  assert.match(body.textContent,/图片无法预览 · 缺失/);
  assert.match(body.textContent,/图片无法预览 · 超大/);
  findButtons(doc.getElementById('wf-viewer-actions'),b=>b.textContent==='源码')[0].click();
  finish({bytes:4, next_offset:2, content:'YWI=', has_more:true});
  await new Promise(resolve=>setImmediate(resolve));
  assert.equal(calls,3);
  assert.match(body.textContent,/!\[延迟\]/);
});

test('inspector space controller switches in memory without touching detached controls', () => {
  const {doc} = buildFixture();
  const seen = [];
  const ctrl = createInspectorSpaceController({
    sessionBtn: doc.getElementById('inspector-space-session'),
    filesBtn: doc.getElementById('inspector-space-files'),
    sessionSpace: doc.getElementById('inspector-session-space'),
    filesSpace: doc.getElementById('inspector-files-space'),
    onChange: space => seen.push(space),
  });
  assert.equal(ctrl.current(), 'files');
  assert.equal(doc.getElementById('inspector-session-space').hidden, true);
  assert.equal(doc.getElementById('inspector-files-space').hidden, false);

  ctrl.select('session');
  assert.equal(ctrl.current(), 'session');
  assert.equal(doc.getElementById('inspector-session-space').hidden, false);
  assert.equal(doc.getElementById('inspector-files-space').hidden, true);

  ctrl.select('files');
  assert.equal(ctrl.current(), 'files');
  assert.deepEqual(seen, ['session', 'files']);

  // Keyboard ArrowLeft returns to session space.
  let prevented = false;
  doc.getElementById('inspector-space-files').dispatchEvent({
    type: 'keydown',
    key: 'ArrowLeft',
    preventDefault() { prevented = true; },
  });
  assert.equal(prevented, true);
  assert.equal(ctrl.current(), 'session');
});

test('terminal and browser use a single keyboard focus stop and fall back when unavailable',()=>{
  const {doc}=buildFixture();
  const files=doc.getElementById('inspector-space-files');
  const session=doc.getElementById('inspector-space-session');
  const terminal=doc.createElement('button'),browser=doc.createElement('button');
  const view=createInspectorSpaceController({filesBtn:files,sessionBtn:session,terminalBtn:terminal,browserBtn:browser});
  const press=(button,key)=>button.dispatchEvent({type:'keydown',key,preventDefault(){}});
  const indices=()=>[files,session,terminal,browser].map(b=>b.tabIndex);
  assert.deepEqual(indices(),[0,-1,-1,-1]);
  press(files,'End');
  assert.equal(view.current(),'browser');
  assert.deepEqual(indices(),[-1,-1,-1,0]);
  press(browser,'ArrowUp');
  assert.equal(view.current(),'terminal');
  assert.deepEqual(indices(),[-1,-1,0,-1]);
  terminal.hidden=true;
  view.sync();
  assert.equal(view.current(),'files');
  press(files,'ArrowLeft');
  assert.equal(view.current(),'browser');
  press(browser,'ArrowLeft');
  assert.equal(view.current(),'session');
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

  let allowDiscard = false;
  const prompts = [];
  const view = createWorkspaceFilesView(state, {document: doc, rpc,
    confirmDiscard: message => { prompts.push(message); return allowDiscard; }});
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
  const viewerActions = doc.getElementById('wf-viewer-actions').children;
  const autoWrap = viewerActions.find(node => node.getAttribute?.('aria-label') === '自动换行');
  assert.ok(autoWrap);
  assert.equal(autoWrap.title, '自动换行（开启时隐藏行号）');
  assert.match(autoWrap.className, /(^|\s)icon-button(\s|$)/);
  assert.equal(autoWrap.children[0].tagName, 'SVG');
  const editBtn = doc.getElementById('wf-edit-btn');
  assert.ok(editBtn);
  assert.equal(editBtn.title, '编辑文件');
  assert.match(editBtn.className, /(^|\s)icon-button(\s|$)/);
  const reload = viewerActions.find(node => node.getAttribute?.('aria-label') === '重读');
  assert.equal(reload.title, '重新读取磁盘文件');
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
  diskContent = 'fn main() { /* external */ }\n';
  diskSha = 'd'.repeat(64);
  assert.equal(await view.saveEntry(), false);
  assert.equal(doc.getElementById('wf-conflict-banner').hidden, false);
  assert.equal(view.state().draftText, 'fn main() { /* local draft */ }\n');
  const reloadConflict = doc.getElementById('wf-conflict-reload');
  const reads = () => calls.filter(([method]) => method === 'workspace.files.read').length;
  const before = reads();
  prompts.length = 0;
  await reloadConflict.onclick();
  assert.equal(reads(), before);
  assert.match(prompts[0], /放弃并重读磁盘版本/);
  assert.equal(view.state().conflictActive, true);
  assert.equal(view.hasDirty(), true);
  assert.equal(doc.getElementById('wf-editor').value, 'fn main() { /* local draft */ }\n');
  allowDiscard = true;
  await reloadConflict.onclick();
  assert.equal(prompts.length, 2);
  assert.equal(reads(), before + 1);
  assert.equal(view.state().currentFile.content, diskContent);
  assert.equal(view.state().currentFile.sha256, diskSha);
  assert.equal(view.hasDirty(), false);
  assert.equal(doc.getElementById('wf-conflict-banner').hidden, true);
  assert.equal(hostCalls.length, 0, 'normal edit/save must never touch python venv');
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
        assert.equal(params.omit_sha256, true);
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
        assert.equal(params.omit_sha256, undefined);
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

test('a binary preview never launches the default application without an explicit click', async () => {
  const {doc, state} = buildFixture(['workspace.files.list', 'workspace.files.read', 'workspace.files.open_external']);
  const calls = [];
  const rpc = {
    async call(method, params) {
      calls.push([method, params]);
      if (method === 'workspace.files.read') {
        return {
          path: params.path, bytes: 9, offset: 0, chunk_bytes: 0, next_offset: 0,
          has_more: true, sha256: 'a'.repeat(64), encoding: 'omitted', content: null,
          binary: true, truncated: false, writable: false,
          media: {extension: 'exe', kind: 'binary', mime: 'application/octet-stream', display_aware: false},
        };
      }
      if (method === 'workspace.files.open_external') return {opened: true, path: params.path};
      throw new Error('unexpected rpc ' + method);
    },
    async host() { return {}; },
  };
  const view = createWorkspaceFilesView(state, {document: doc, rpc, confirmDiscard: () => true});
  assert.equal(await view.openEntry('build/parse_http.exe'), true);
  assert.deepEqual(calls, [['workspace.files.read', {path:'build/parse_http.exe'}]]);
  assert.equal(doc.getElementById('wf-viewer-path').textContent, 'build/parse_http.exe');
  assert.match(doc.getElementById('wf-viewer-body').textContent, /二进制文件.*不支持预览/);
  assert.equal(doc.getElementById('wf-viewer-body').hidden, false);
  assert.equal(doc.getElementById('wf-copy').disabled, true);
  assert.equal(doc.getElementById('wf-download').disabled, false);
  assert.match(doc.getElementById('wf-viewer-meta').textContent, /^EXE · /);
  findButtons(doc.getElementById('wf-viewer-actions'), b=>b.textContent==='外部打开')[0].onclick();
  assert.deepEqual(calls.map(call => call[0]), ['workspace.files.read', 'workspace.files.open_external']);
});

test('read failures explain the selected file in the viewer and leave an active draft alone', async () => {
  const {doc,state}=buildFixture();
  const rpc={async call(method,{path}){
    if(path==='note.txt')return {path,encoding:'utf8',content:'hello',writable:true,bytes:5};
    throw new Error('path not found in workspace');
  }};
  const view=createWorkspaceFilesView(state,{document:doc,rpc,confirmDiscard:()=>true});
  const node=id=>doc.getElementById('wf-'+id);
  assert.equal(await view.openEntry('missing.exe'),false);
  assert.equal(view.state().viewerCollapsed,false);
  assert.equal(node('viewer-path').textContent,'missing.exe');
  assert.equal(node('viewer-empty').hidden,true);
  assert.equal(node('viewer-body').hidden,false);
  assert.match(node('viewer-body').textContent,/未找到/);
  assert.equal(node('download').disabled,true);
  assert.equal(node('status').textContent,'');
  assert.equal(await view.openEntry('note.txt',{startEdit:true}),true);
  node('editor').value='draft';node('editor').oninput();
  assert.equal(await view.openEntry('missing.exe'),false);
  assert.equal(node('viewer-path').textContent,'note.txt');
  assert.equal(node('editor').value,'draft');
  assert.equal(node('editor-wrap').hidden,false);
  assert.match(node('status').textContent,/未找到/);
});

test('office documents render high-fidelity docx/pptx preview in-page and fall back to inspect_document on error', async () => {
  const {doc, state} = buildFixture([
    'workspace.files.list',
    'workspace.files.read',
    'workspace.files.open_external',
    'workspace.files.inspect_document',
  ]);
  const calls = [];
  const sampleBase64 = Buffer.from('PK\x03\x04mock-zip-bytes').toString('base64');
  const rpc = {
    async call(method, params) {
      calls.push([method, params]);
      if (method === 'workspace.files.read') {
        if (params.encoding === 'base64') {
          return {
            path: params.path, bytes: 18, offset: 0, chunk_bytes: 18, next_offset: 18,
            has_more: false, sha256: 'b'.repeat(64), encoding: 'base64', content: sampleBase64,
            binary: true, truncated: false, writable: false,
          };
        }
        const isPptx = params.path.endsWith('.pptx');
        return {
          path: params.path, bytes: 18, offset: 0, chunk_bytes: 0, next_offset: 0,
          has_more: true, sha256: 'b'.repeat(64), encoding: 'omitted', content: null,
          binary: true, truncated: false, writable: false,
          media: {
            extension: isPptx ? 'pptx' : 'docx',
            kind: 'document',
            mime: isPptx
              ? 'application/vnd.openxmlformats-officedocument.presentationml.presentation'
              : 'application/vnd.openxmlformats-officedocument.wordprocessingml.document',
            display_aware: false,
          },
        };
      }
      if (method === 'workspace.files.inspect_document') {
        return {
          path: params.path,
          bytes: 18,
          document: {
            format: 'docx',
            kind: 'word',
            blocks: [{type: 'heading', level: 1, text: 'Release Checklist'}],
            truncated: false,
            warnings: [],
          },
        };
      }
      throw new Error('unexpected rpc ' + method);
    },
    async host() { return {}; },
  };

  let failDocx = false;
  let pptxMounted = false;
  const view = createWorkspaceFilesView(state, {
    document: doc,
    rpc,
    confirmDiscard: () => true,
    docxLoader: async () => ({
      async renderAsync(_buf, bodyContainer) {
        if (failDocx) throw new Error('corrupt docx');
        const section = doc.createElement('section');
        section.className = 'docx';
        section.textContent = 'Rich Word Body';
        bodyContainer.append(section);
      },
    }),
    pptxLoader: async () => ({
      RECOMMENDED_ZIP_LIMITS: {maxEntries: 500},
      async parseZipLazyMedia() {
        return new Map();
      },
      buildPresentation() {
        return {width: 960, height: 540, slides: [{index: 0}]};
      },
      materializeSlideNodes() {},
      renderSlide() {
        pptxMounted = true;
        const slideEl = doc.createElement('div');
        slideEl.textContent = 'Rich Slide Deck';
        return {element: slideEl, ready: Promise.resolve(), dispose() {}};
      },
    }),
  });

  // 1) High-fidelity DOCX renders without calling inspect_document or open_external.
  assert.equal(await view.openEntry('plan.docx'), true);
  await new Promise(r => setTimeout(r, 10));
  assert.deepEqual(calls.map(call => call[0]), ['workspace.files.read', 'workspace.files.read']);
  assert.match(doc.getElementById('wf-viewer-body').textContent, /Rich Word Body/);

  // 2) High-fidelity PPTX renders without calling inspect_document or open_external.
  calls.length = 0;
  assert.equal(await view.openEntry('deck.pptx'), true);
  await new Promise(r => setTimeout(r, 10));
  assert.equal(pptxMounted, true);
  assert.deepEqual(calls.map(call => call[0]), ['workspace.files.read', 'workspace.files.read']);
  assert.match(doc.getElementById('wf-viewer-body').textContent, /Rich Slide Deck/);

  // 3) When high-fidelity DOCX rendering fails, falls back to inspect_document automatically.
  calls.length = 0;
  failDocx = true;
  assert.equal(await view.openEntry('broken.docx'), true);
  await new Promise(r => setTimeout(r, 15));
  assert.deepEqual(
    calls.map(call => call[0]),
    ['workspace.files.read', 'workspace.files.read', 'workspace.files.inspect_document'],
  );
  assert.match(doc.getElementById('wf-viewer-body').textContent, /Release Checklist/);
});

test('rapid spreadsheet sheet switching ignores stale out-of-order inspect_document replies', async () => {
  const {doc, state} = buildFixture([
    'workspace.files.list',
    'workspace.files.read',
    'workspace.files.inspect_document',
  ]);
  const deferred = [];
  const rpc = {
    async call(method, params) {
      if (method === 'workspace.files.read') {
        return {
          path: params.path, bytes: 120, offset: 0, chunk_bytes: 0, next_offset: 0,
          has_more: true, sha256: 'c'.repeat(64), encoding: 'omitted', content: null,
          binary: true, truncated: false, writable: false,
          media: {extension: 'xlsx', kind: 'document', mime: 'application/vnd.openxmlformats-officedocument.spreadsheetml.sheet', display_aware: false},
        };
      }
      if (method === 'workspace.files.inspect_document') {
        if (!params.sheet) {
          return {
            path: params.path,
            bytes: 120,
            document: {
              format: 'xlsx',
              kind: 'spreadsheet',
              sheets: ['Sheet1', 'Sheet2', 'Sheet3'],
              active_sheet: 'Sheet1',
              total_rows: 1,
              total_cols: 1,
              rows: [[{v: 'First'}]],
              warnings: [],
            },
          };
        }
        return new Promise(resolve => {
          deferred.push({sheet: params.sheet, resolve});
        });
      }
      throw new Error('unexpected rpc ' + method);
    },
    async host() { return {}; },
  };
  const view = createWorkspaceFilesView(state, {document: doc, rpc, confirmDiscard: () => true});
  await view.openEntry('book.xlsx');
  const body = doc.getElementById('wf-viewer-body');
  const tab2 = findButtons(body, b => b.textContent === 'Sheet2')[0];
  const tab3 = findButtons(body, b => b.textContent === 'Sheet3')[0];
  assert.ok(tab2 && tab3);
  tab2.onclick();
  tab3.onclick();
  assert.equal(deferred.length, 2);
  // Resolve Sheet3 first, then late Sheet2 out of order.
  deferred[1].resolve({
    path: 'book.xlsx',
    bytes: 120,
    document: {
      format: 'xlsx',
      kind: 'spreadsheet',
      sheets: ['Sheet1', 'Sheet2', 'Sheet3'],
      active_sheet: 'Sheet3',
      total_rows: 1,
      total_cols: 1,
      rows: [[{v: 'WinnerThird'}]],
      warnings: [],
    },
  });
  await new Promise(r => setTimeout(r, 0));
  deferred[0].resolve({
    path: 'book.xlsx',
    bytes: 120,
    document: {
      format: 'xlsx',
      kind: 'spreadsheet',
      sheets: ['Sheet1', 'Sheet2', 'Sheet3'],
      active_sheet: 'Sheet2',
      total_rows: 1,
      total_cols: 1,
      rows: [[{v: 'StaleSecond'}]],
      warnings: [],
    },
  });
  await new Promise(r => setTimeout(r, 0));
  assert.match(body.textContent, /WinnerThird/);
  assert.doesNotMatch(body.textContent, /StaleSecond/);
});
test('workspace files creates folders through the icon form', async () => {
  const {doc, state} = buildFixture(['workspace.files.list', 'workspace.files.read', 'workspace.files.write', 'workspace.files.mkdir']);
  const calls = [];
  const rpc = {
    async call(method, params) {
      calls.push([method, params]);
      if (method === 'workspace.files.list') return {path: '', entries: [], truncated: false, total_seen: 0};
      if (method === 'workspace.files.mkdir') return {path: params.path, kind: 'directory', created: true};
      throw new Error('unexpected rpc ' + method);
    },
    async host() { return {}; },
  };
  const view = createWorkspaceFilesView(state, {document: doc, rpc, confirmDiscard: () => true});
  await view.fetchDirectory('');
  assert.equal(doc.getElementById('wf-new-bar').hidden, true);
  assert.equal(doc.getElementById('wf-copy').disabled, true);
  assert.equal(doc.getElementById('wf-download').disabled, true);
  doc.getElementById('wf-new-kind').value = 'folder';
  assert.equal(await view.createEntry('notes/archive', 'folder'), true);
  assert.deepEqual(calls.find(([method]) => method === 'workspace.files.mkdir'), ['workspace.files.mkdir', {path: 'notes/archive'}]);
  assert.equal(doc.getElementById('wf-new-bar').hidden, true);
  assert.equal(doc.getElementById('wf-new-kind').value, 'file');
});
test('workspace files downloads through base64 chunks and creates one object URL', async () => {
  const {doc, state} = buildFixture(['workspace.files.list', 'workspace.files.read', 'workspace.files.write']);
  const calls = [];
  const blobs = [];
  const rpc = {
    async call(method, params) {
      calls.push([method, params]);
      if (method === 'workspace.files.list') {
        return {path: '', entries: [{name: 'a.txt', path: 'a.txt', kind: 'file', bytes: 5, extension: 'txt', media_kind: 'text', mime: 'text/plain'}], truncated: false, total_seen: 1};
      }
      if (method === 'workspace.files.read') {
        if (params.encoding === 'base64') return {content: 'aGVsbG8=', has_more: false, next_offset: 5};
        return {path: 'a.txt', bytes: 5, offset: 0, chunk_bytes: 5, next_offset: 5, has_more: false, sha256: 'a'.repeat(64), encoding: 'utf8', content: 'hello', binary: false, truncated: false, writable: true, media: {extension: 'txt', kind: 'text', mime: 'text/plain'}};
      }
      throw new Error('unexpected rpc ' + method);
    },
    async host() { return {}; },
  };
  const urlApi = {
    createObjectURL(blob) { blobs.push({size: blob.size, type: blob.type}); return 'blob:test/download'; },
    revokeObjectURL() {},
  };
  const view = createWorkspaceFilesView(state, {document: doc, rpc, urlApi});
  await view.fetchDirectory('');
  await view.openEntry('a.txt');
  assert.equal(doc.getElementById('wf-download').disabled, false);
  assert.equal(await view.downloadCurrentFile(), true);
  assert.deepEqual(blobs, [{size: 5, type: 'text/plain'}]);
  assert.ok(calls.some(([method, params]) => method === 'workspace.files.read' && params.encoding === 'base64'));
  assert.equal(doc.getElementById('wf-download').disabled, false);
});


test('workspace file panes collapse symmetrically and preserve drafts', async () => {
  const {doc, state} = buildFixture();
  const files = {'a.txt': 'alpha\n', 'b.txt': 'beta\n'};
  const rpc = {
    async call(method, params) {
      if (method === 'workspace.files.list') {
        return {
          path: '',
          entries: [
            {name: 'a.txt', path: 'a.txt', kind: 'file', bytes: 6, extension: 'txt', media_kind: 'text', mime: 'text/plain'},
            {name: 'b.txt', path: 'b.txt', kind: 'file', bytes: 5, extension: 'txt', media_kind: 'text', mime: 'text/plain'},
          ],
          truncated: false,
          total_seen: 2,
        };
      }
      if (method === 'workspace.files.read') {
        const content = files[params.path] ?? 'x';
        return {
          path: params.path, bytes: content.length, offset: 0, chunk_bytes: content.length,
          next_offset: content.length, has_more: false, sha256: 'a'.repeat(64), encoding: 'utf8',
          content, binary: false, truncated: false, writable: true,
          media: {extension: 'txt', kind: 'text', mime: 'text/plain', display_aware: false},
        };
      }
      throw new Error('unexpected rpc ' + method);
    },
    async host() { return {}; },
  };
  const view = createWorkspaceFilesView(state, {document: doc, rpc, confirmDiscard: () => true});
  await view.fetchDirectory('');
  const shell = doc.getElementById('wf-shell');
  const viewer = doc.getElementById('wf-viewer');
  const treeToggle = doc.getElementById('wf-tree-toggle');
  const viewerToggle = doc.getElementById('wf-viewer-toggle');

  assert.equal(view.state().treeCollapsed, false);
  assert.equal(view.state().viewerCollapsed, true);
  assert.equal(shell.classList.contains('is-viewer-collapsed'), true);
  assert.equal(viewer.classList.contains('is-collapsed'), true);
  assert.equal(doc.getElementById('wf-viewer-head').hidden, false);
  assert.equal(treeToggle.getAttribute('aria-expanded'), 'true');
  assert.equal(viewerToggle.getAttribute('aria-expanded'), 'false');
  assert.equal(treeToggle.title, '折叠文件列表');
  assert.equal(viewerToggle.title, '展开预览与编辑');

  // Even with no selected file, the viewer pane can be expanded and collapsed freely.
  viewerToggle.onclick();
  assert.equal(view.state().viewerCollapsed, false);
  assert.equal(shell.classList.contains('is-viewer-collapsed'), false);
  assert.equal(viewerToggle.getAttribute('aria-expanded'), 'true');
  viewerToggle.onclick();
  assert.equal(view.state().viewerCollapsed, true);
  assert.equal(shell.classList.contains('is-viewer-collapsed'), true);
  assert.equal(viewerToggle.getAttribute('aria-expanded'), 'false');

  await view.openEntry('a.txt');
  assert.equal(view.state().viewerCollapsed, false);
  treeToggle.onclick();
  assert.equal(view.state().treeCollapsed, true);
  assert.equal(view.state().viewerCollapsed, false);
  assert.equal(shell.classList.contains('is-tree-collapsed'), true);
  assert.equal(treeToggle.getAttribute('aria-expanded'), 'false');
  assert.equal(treeToggle.title, '展开文件列表');
  assert.equal(treeToggle.getAttribute('aria-label'), '展开文件列表');
  assert.ok(doc.getElementById('wf-tree').childNodes.length > 0, 'tree content stays rendered while folded');

  treeToggle.onclick();
  assert.equal(view.state().treeCollapsed, false);
  assert.equal(treeToggle.getAttribute('aria-expanded'), 'true');

  viewerToggle.onclick();
  assert.equal(view.state().viewerCollapsed, true);
  assert.equal(shell.classList.contains('is-viewer-collapsed'), true);
  assert.equal(viewer.classList.contains('is-collapsed'), true);
  assert.equal(viewerToggle.getAttribute('aria-expanded'), 'false');
  assert.equal(viewerToggle.title, '展开预览与编辑');
  viewerToggle.onclick();
  assert.equal(view.state().viewerCollapsed, false);
  assert.equal(viewer.classList.contains('is-collapsed'), false);

  // Both panes can be folded independently and stay folded together.
  treeToggle.onclick();
  viewerToggle.onclick();
  assert.equal(view.state().treeCollapsed, true);
  assert.equal(view.state().viewerCollapsed, true);
  assert.equal(shell.classList.contains('is-tree-collapsed'), true);
  assert.equal(shell.classList.contains('is-viewer-collapsed'), true);
  assert.equal(viewer.classList.contains('is-collapsed'), true);
  treeToggle.onclick();
  assert.equal(view.state().treeCollapsed, false);
  assert.equal(view.state().viewerCollapsed, true);
  assert.equal(shell.classList.contains('is-tree-collapsed'), false);
  assert.equal(shell.classList.contains('is-viewer-collapsed'), true);
  viewerToggle.onclick();
  assert.equal(view.state().treeCollapsed, false);
  assert.equal(view.state().viewerCollapsed, false);

  // Opening another file reveals the collapsed viewer.
  treeToggle.onclick();
  viewerToggle.onclick();
  assert.equal(view.state().treeCollapsed, true);
  assert.equal(view.state().viewerCollapsed, true);
  assert.equal(await view.openEntry('b.txt'), true);
  assert.equal(view.state().treeCollapsed, true);
  assert.equal(view.state().viewerCollapsed, false);
  assert.equal(viewer.classList.contains('is-collapsed'), false);
  assert.equal(view.state().currentFile.path, 'b.txt');

  // A dirty draft survives folding and restoring the editor.
  doc.getElementById('wf-edit-btn').onclick();
  doc.getElementById('wf-editor').value = 'beta changed\n';
  doc.getElementById('wf-editor').oninput();
  assert.equal(view.hasDirty(), true);
  viewerToggle.onclick();
  assert.equal(view.state().viewerCollapsed, true);
  assert.equal(view.hasDirty(), true);
  assert.equal(view.state().draftText, 'beta changed\n');
  viewerToggle.onclick();
  assert.equal(view.state().viewerCollapsed, false);
  assert.equal(view.state().editing, true);
  assert.equal(doc.getElementById('wf-editor').value, 'beta changed\n');

  // Workspace reset restores the default full-height tree layout (empty viewer collapsed).
  viewerToggle.onclick();
  assert.equal(view.state().viewerCollapsed, true);
  view.reset();
  assert.equal(view.state().treeCollapsed, false);
  assert.equal(view.state().viewerCollapsed, true);
  assert.equal(shell.classList.contains('is-tree-collapsed'), false);
  assert.equal(shell.classList.contains('is-viewer-collapsed'), true);
  assert.equal(viewer.classList.contains('is-collapsed'), true);
  assert.equal(treeToggle.getAttribute('aria-expanded'), 'true');
  assert.equal(viewerToggle.getAttribute('aria-expanded'), 'false');
});
test('switching to another file while saveEntry is in flight does not corrupt the newly opened file', async () => {
  const {doc, state} = buildFixture();
  let resolveWrite;
  const rpc = {
    async call(method, params) {
      if (method === 'workspace.files.list') {
        return {
          path: '',
          entries: [
            {name: 'a.txt', path: 'a.txt', kind: 'file', bytes: 5, extension: 'txt', media_kind: 'text', mime: 'text/plain'},
            {name: 'b.txt', path: 'b.txt', kind: 'file', bytes: 4, extension: 'txt', media_kind: 'text', mime: 'text/plain'},
          ],
          truncated: false,
          total_seen: 2,
        };
      }
      if (method === 'workspace.files.read') {
        const isA = params.path === 'a.txt';
        const content = isA ? 'alpha' : 'beta';
        return {
          path: params.path, bytes: content.length, offset: 0, chunk_bytes: content.length,
          next_offset: content.length, has_more: false,
          sha256: (isA ? 'a' : 'b').repeat(64), encoding: 'utf8',
          content, binary: false, truncated: false, writable: true,
          media: {extension: 'txt', kind: 'text', mime: 'text/plain', display_aware: false},
        };
      }
      if (method === 'workspace.files.write') {
        return new Promise(resolve => { resolveWrite = resolve; });
      }
      throw new Error('unexpected rpc ' + method);
    },
    async host() { return {}; },
  };
  const view = createWorkspaceFilesView(state, {document: doc, rpc, confirmDiscard: () => true});
  await view.fetchDirectory('');
  await view.openEntry('a.txt');
  doc.getElementById('wf-edit-btn').onclick();
  doc.getElementById('wf-editor').value = 'alpha-edited';
  doc.getElementById('wf-editor').oninput();

  const savePromise = view.saveEntry();
  await view.openEntry('b.txt');
  resolveWrite({path: 'a.txt', bytes: 12, sha256: 'c'.repeat(64)});
  await savePromise;

  assert.equal(view.state().currentFile.path, 'b.txt');
  assert.equal(view.state().currentFile.content, 'beta');
  assert.equal(view.state().currentFile.sha256, 'b'.repeat(64));
  assert.equal(view.state().conflictActive, false);
});

for (const lost of [false, true]) {
  test('draft survives a delayed file write ' + (lost ? 'with a lost receipt' : 'until the next save'), async () => {
    const {doc, state} = buildFixture();
    state.session = {id:'original'};
    const disk = {content:'before', sha256:'a'.repeat(64)};
    let release;
    const ack = new Promise(resolve => { release = resolve; });
    const rpc = {async call(method, params) {
      if (method === 'workspace.files.read') {
        return {...disk, path:params.path, encoding:'utf8', writable:true};
      }
      assert.equal(method, 'workspace.files.write');
      if (params.expected_sha256 !== disk.sha256) {
        throw Object.assign(Error('file changed'), {data:{code:'workspace_file_conflict'}});
      }
      disk.content = params.content;
      disk.sha256 = (disk.content === 'saved' ? 'b' : 'c').repeat(64);
      await ack;
      if (lost) throw Error('connection closed');
      return {bytes:disk.content.length, sha256:disk.sha256};
    }};
    const view = createWorkspaceFilesView(state, {document:doc, rpc, confirmDiscard:() => false});
    await view.openEntry('note.txt', {startEdit:true});
    const editor = doc.getElementById('wf-editor');
    editor.value = 'saved';
    editor.oninput();
    const first = view.saveEntry();
    editor.value = 'newer';
    editor.oninput();
    state.session = {id:'other'};
    view.syncCapabilities({visible:false});
    release();
    assert.equal(await first, !lost);
    state.session = {id:'original'};
    view.syncCapabilities();
    assert.equal(disk.content, 'saved');
    assert.equal(editor.value, 'newer');
    assert.equal(view.hasDirty(), true);
    assert.equal(doc.getElementById('wf-viewer-dirty').hidden, false);
    assert.equal(await view.saveEntry(), !lost);
    assert.equal(view.state().conflictActive, lost);
    assert.equal(view.hasDirty(), lost);
    assert.equal(view.state().draftText, 'newer');
    assert.equal(disk.content, lost ? 'saved' : 'newer');
    if (lost) {
      await doc.getElementById('wf-conflict-reload').onclick();
      assert.equal(view.state().draftText, 'newer');
      assert.equal(view.hasDirty(), true);
    }
  });
}

test('a pending file read checks only edits made since the last discard confirmation', async () => {
  const {doc, state} = buildFixture();
  const reads = new Map();
  let confirmations = 0, allow = false;
  const rpc = {async call(method, {path}) {
    assert.equal(method, 'workspace.files.read');
    const file = {path, encoding: 'utf8', content: path, writable: true, sha256: 'a'.repeat(64)};
    if (path === 'a.txt') return file;
    return new Promise(resolve => reads.set(path, () => resolve(file)));
  }};
  const view = createWorkspaceFilesView(state, {document: doc, rpc,
    confirmDiscard: () => { confirmations++; return allow; }});
  await view.openEntry('a.txt', {startEdit: true});
  const editor = doc.getElementById('wf-editor');
  const b = view.openEntry('b.txt');
  const c = view.openEntry('c.txt');
  editor.value = 'new edits'; editor.oninput();
  reads.get('b.txt')();
  assert.equal(await b, false);
  assert.equal(confirmations, 0, 'superseded read cannot ask to discard edits');
  reads.get('c.txt')();
  assert.equal(await c, false);
  assert.equal(confirmations, 1);
  assert.equal(view.state().currentFile.path, 'a.txt');
  assert.equal(view.state().draftText, 'new edits');
  assert.equal(view.hasDirty(), true);
  allow = true;
  const retry = view.openEntry('b.txt');
  reads.get('b.txt')();
  assert.equal(await retry, true);
  assert.equal(confirmations, 2, 'unchanged draft was already confirmed before reading');
  assert.equal(view.state().currentFile.path, 'b.txt');
  await view.openEntry('a.txt', {startEdit: true});
  const next = view.openEntry('c.txt');
  editor.value = 'more edits'; editor.oninput();
  reads.get('c.txt')();
  assert.equal(await next, true);
  assert.equal(confirmations, 3);
  assert.equal(view.state().currentFile.path, 'c.txt');
});

for (const eol of ['\r\n', '\n']) test('editor preserves uniform ' + JSON.stringify(eol) + ' and tracks undo', async () => {
  const {doc, state} = buildFixture();
  const original = ['first', 'second', ''].join(eol);
  const writes = [];
  const rpc = {async call(method, params) {
    if (method === 'workspace.files.read') return {
      path: params.path, encoding: 'utf8', content: original, writable: true, sha256: 'a'.repeat(64),
    };
    assert.equal(method, 'workspace.files.write');
    writes.push(params.content);
    return {bytes: params.content.length, sha256: 'b'.repeat(64)};
  }};
  const view = createWorkspaceFilesView(state, {document: doc, rpc});
  await view.openEntry('file.txt');
  doc.getElementById('wf-edit-btn').onclick();
  const editor = doc.getElementById('wf-editor');
  assert.equal(editor.value, 'first\nsecond\n');
  editor.value += 'x'; editor.oninput();
  assert.equal(view.hasDirty(), true);
  editor.value = 'first\nsecond\n'; editor.oninput();
  assert.equal(view.hasDirty(), false);
  editor.value = 'first\nchanged\n'; editor.oninput();
  assert.equal(await view.saveEntry(), true);
  assert.equal(view.hasDirty(), false);
  assert.equal(view.state().currentFile.content, original.replace('second', 'changed'));
  editor.value = 'first\nchanged'; editor.oninput();
  assert.equal(await view.saveEntry(), true);
  assert.deepEqual(writes, [original.replace('second', 'changed'), 'first' + eol + 'changed']);
});

test('opening files pane before workspace capabilities arrive auto-loads once ready without infinite error retry', async () => {
  const {doc, state} = buildFixture([]);
  state.workbench = true;
  state.workspaceId = null;
  let listCalls = 0;
  let shouldFail = false;
  const rpc = {
    async call(method) {
      if (method === 'workspace.files.list') {
        listCalls += 1;
        if (shouldFail) throw new Error('temporary read failure');
        return {
          path: '',
          entries: [
            {name: 'src', path: 'src', kind: 'dir', bytes: 0, extension: '', media_kind: 'directory', mime: ''},
            {name: 'Cargo.toml', path: 'Cargo.toml', kind: 'file', bytes: 42, extension: 'toml', media_kind: 'text', mime: 'text/plain'},
          ],
          truncated: false,
          total_seen: 2,
        };
      }
      throw new Error('unexpected rpc ' + method);
    },
    async host() { return {}; },
  };

  const view = createWorkspaceFilesView(state, {document: doc, rpc});
  // User expands inspector while workbench.open / system.info is still in flight.
  view.ensureLoaded();
  assert.equal(listCalls, 0);
  assert.equal(doc.getElementById('wf-shell').hidden, true);

  // Capabilities and workspaceId arrive; syncCapabilities while pane is hidden stays lazy.
  state.workspaceId = 'f715701d-302a-4356-9f30-f64fe33c1bef';
  state.capabilities = new Set(['workspace.files.list', 'workspace.files.read']);
  assert.equal(view.syncCapabilities({visible: false}), true);
  assert.equal(listCalls, 0, 'hidden files pane must not fetch in the background');

  // When files pane is visible, syncCapabilities automatically fetches root directory.
  assert.equal(view.syncCapabilities({visible: true}), true);
  await new Promise(r => setTimeout(r, 0));
  assert.equal(listCalls, 1);
  assert.equal(view.state().rootLoaded, true);
  assert.equal(findButtons(doc.getElementById('wf-tree'), b => b.dataset.path === 'Cargo.toml').length, 1);

  // After reset (e.g. re-login with inspector left open), visible sync auto-loads once,
  // and a failure does not trigger an infinite retry storm on repeated renders.
  view.reset();
  shouldFail = true;
  view.syncCapabilities({visible: true});
  await new Promise(r => setTimeout(r, 0));
  assert.equal(listCalls, 2);
  assert.equal(view.state().rootLoaded, false);
  view.syncCapabilities({visible: true});
  view.syncCapabilities({visible: true});
  await new Promise(r => setTimeout(r, 0));
  assert.equal(listCalls, 2, 'repeated renders must not retry a failed auto-load');

  // Explicit ensureLoaded (e.g. connection recovery or reopening pane) retries cleanly.
  shouldFail = false;
  view.ensureLoaded();
  await new Promise(r => setTimeout(r, 0));
  assert.equal(listCalls, 3);
  assert.equal(view.state().rootLoaded, true);
  assert.equal(findButtons(doc.getElementById('wf-tree'), b => b.dataset.path === 'src').length, 1);
});

test('failed subdirectory expansion collapses cleanly and refresh failure resets rootLoaded', async () => {
  const {doc, state} = buildFixture();
  let failSubdir = true;
  let failRefreshRoot = false;
  let listCalls = 0;
  const rpc = {
    async call(method, params) {
      if (method === 'workspace.files.list') {
        listCalls += 1;
        if (params.path === 'src') {
          if (failSubdir) throw new Error('transient subdir failure');
          return {
            path: 'src',
            entries: [{name: 'lib.rs', path: 'src/lib.rs', kind: 'file', bytes: 10, extension: 'rs', media_kind: 'text', mime: 'text/plain'}],
            truncated: false,
            total_seen: 1,
          };
        }
        if (failRefreshRoot) throw new Error('transient root refresh failure');
        return {
          path: '',
          entries: [{name: 'src', path: 'src', kind: 'dir', bytes: 0, extension: '', media_kind: 'directory', mime: ''}],
          truncated: false,
          total_seen: 1,
        };
      }
      throw new Error('unexpected rpc ' + method);
    },
    async host() { return {}; },
  };

  const view = createWorkspaceFilesView(state, {document: doc, rpc});
  assert.equal(await view.fetchDirectory(''), true);
  assert.equal(view.state().rootLoaded, true);

  // Expanding a subdir that fails must not remain visually expanded with empty children.
  await view.toggleDir('src');
  let srcBtn = findButtons(doc.getElementById('wf-tree'), b => b.dataset.path === 'src')[0];
  assert.equal(srcBtn.children[0].dataset.state, 'closed', 'failed subdir expansion must collapse back');

  // Next click retries expansion immediately and populates children.
  failSubdir = false;
  await view.toggleDir('src');
  srcBtn = findButtons(doc.getElementById('wf-tree'), b => b.dataset.path === 'src')[0];
  assert.equal(srcBtn.children[0].dataset.state, 'open');
  assert.equal(findButtons(doc.getElementById('wf-tree'), b => b.dataset.path === 'src/lib.rs').length, 1);

  // Clicking refresh when root fetch fails must clear rootLoaded so ensureLoaded can recover.
  failRefreshRoot = true;
  await doc.getElementById('wf-refresh').onclick();
  assert.equal(view.state().rootLoaded, false);
  failRefreshRoot = false;
  const before = listCalls;
  view.ensureLoaded();
  await new Promise(r => setTimeout(r, 0));
  assert.equal(listCalls, before + 1);
  assert.equal(view.state().rootLoaded, true);
});
