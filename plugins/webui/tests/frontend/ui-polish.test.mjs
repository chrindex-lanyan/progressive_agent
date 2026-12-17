import assert from 'node:assert/strict';
import test from 'node:test';
import {readFileSync} from 'node:fs';

const read = name => readFileSync(new URL(`../../static/${name}`, import.meta.url), 'utf8');
const styles = read('styles.css');
const theme = read('theme.css');
const html = read('index.html');

function tokens(selector) {
  const start = theme.indexOf(selector);
  assert.ok(start >= 0, 'missing theme block ' + selector);
  const block = theme.slice(start, theme.indexOf('}', start));
  return Object.fromEntries([...block.matchAll(/--([\w-]+):\s*(#[0-9a-fA-F]{6})/g)].map(m => [m[1], m[2]]));
}
function luminance(hex) {
  const channels = hex.slice(1).match(/../g).map(pair => parseInt(pair, 16) / 255)
    .map(value => value <= 0.04045 ? value / 12.92 : ((value + 0.055) / 1.055) ** 2.4);
  return 0.2126 * channels[0] + 0.7152 * channels[1] + 0.0722 * channels[2];
}
function contrast(a, b) {
  const [light, dark] = [luminance(a), luminance(b)].sort((x, y) => y - x);
  return (light + 0.05) / (dark + 0.05);
}

for (const [name, selector] of [['light', ':root {'], ['dark', ':root[data-theme="dark"] {']]) {
  test(`${name} theme keeps text and help copy legible on every surface`, () => {
    const t = tokens(selector);
    for (const surface of ['paper', 'soft', 'tint', 'canvas']) {
      assert.ok(contrast(t.text, t[surface]) >= 4.5, `${name} text on ${surface}`);
      assert.ok(contrast(t.muted, t[surface]) >= 4.5, `${name} muted on ${surface}`);
    }
    assert.ok(contrast(t['muted-strong'], t.paper) >= 4.5, `${name} strong muted on paper`);
    assert.ok(contrast(t['field-line'], t['field-bg']) >= 3, `${name} field boundary`);
    assert.ok(contrast(t['line-strong'], t.paper) >= 1.5, `${name} card boundary`);
    assert.ok(contrast(t.blue, t['on-accent']) >= 4.5, `${name} accent label`);
    for (const fill of ['blue-fill','fill-hover']) assert.ok(contrast(t['on-fill'],t[fill])>=4.5,name+' button label on '+fill);
  });
}

test('dark workspace search has a visible boundary against its actual fill and sidebar', () => {
  const t = tokens(':root[data-theme="dark"] {');
  for (const surface of ['paper', 'soft']) assert.ok(contrast(t['field-line'],t[surface]) >= 3, surface);
});

test('composer attachment sits on the permission control row before the selector', () => {
  const form = html.match(/<form id="composer-form"[\s\S]*?<\/form>/)[0];
  const attachment = form.indexOf('id="composer-attachment-toggle"');
  const permission = form.indexOf('id="composer-permission-mode"');
  assert.ok(attachment >= 0 && permission > attachment, 'attachment must precede the permission selector');
  assert.ok(form.indexOf('class="composer-controls"') < attachment, 'attachment is inside the shared control row');
  assert.match(styles, /#composer-permission\{order:1;flex:0 1 auto/);
  assert.match(styles, /\.composer-controls>\.composer-attachment-bar\{order:0;flex:none\}/);
  assert.match(styles, /\.composer-attachment-bar\{display:flex;align-items:center;margin:0\}/);
  assert.match(styles, /\.composer-footer button\{min-width:72px;min-height:34px;padding:4px 12px;font-size:12px;flex:none;white-space:nowrap\}/);
  assert.match(styles, /\.composer-attachment-bar button[^}]*min-height:34px/);
});

test('provider switches share one grouped, aligned control surface', () => {
  assert.match(styles, /\.settings-toggle-group\{grid-column:1\/-1;[\s\S]*?border:1px solid var\(--line\)/);
  assert.match(styles, /\.settings-toggle-row\{display:flex;align-items:center;justify-content:space-between/);
  assert.match(styles, /\.settings-toggle-input\[type=checkbox\]:checked\{background:var\(--blue\)/);
});

test('provider settings stay compact, measurable in browser and WebKitGTK, and enlarge the dialog', () => {
  assert.match(styles, /\.settings-dialog\[open\]:not\(\.settings-discovery-dialog,\.team-observer\)\{[^}]*grid-template-columns:auto minmax\(0,1fr\)/);
  assert.match(styles, /\.settings-dialog\[open\]:not\(\.settings-discovery-dialog,\.team-observer\)\{[^}]*width:min\(1320px,calc\(100vw - 40px\)\)/);
  assert.match(styles, /\.settings-dialog\[open\]:not\(\.settings-discovery-dialog,\.team-observer\)\{[^}]*height:min\(900px,94dvh\)/);
  assert.match(styles, /\.settings-sidebar\{[^}]*width:208px/);
  assert.match(styles, /\.settings-provider-body\{[^}]*grid-template-columns:minmax\(270px,\.85fr\) minmax\(0,1\.15fr\)/);
  assert.match(styles, /\.settings-provider-rail-item\{[^}]*min-height:30px/);
  assert.match(styles, /\.settings-providers>\.settings-provider:not\(\.is-active\)\{display:none\}/);
  assert.match(styles, /@media\(max-width:700px\)\{[\s\S]*?\.settings-providers>\.settings-provider:not\(\.is-active\)\{display:block\}/);
  assert.match(styles, /\.settings-model-tabs\{[^}]*display:flex/);
  assert.match(styles, /\.settings-model-pane\[hidden\],\.settings-model-tab\[hidden\]\{display:none!important\}/);
  assert.match(styles, /\.settings-dialog select\{height:36px;padding-top:0;padding-bottom:0\}/);
  assert.match(styles, /\.settings-discovery-dialog>\.settings-head\{flex:none\}/);
  assert.match(styles, /\.settings-discovery-dialog>\.settings-body\{flex:0 1 auto;min-height:0\}/);
  assert.match(styles, /\.settings-thinking-mapping\{[^}]*--thinking-label-col:84px[\.\s\S]*?\.settings-thinking-mapping fieldset\{[^}]*display:grid;grid-template-columns:var\(--thinking-label-col\) minmax\(0,1fr\)/);
  assert.match(styles, /\.settings-thinking-row-head\{display:flex;flex-direction:column;align-items:flex-start;justify-content:flex-end/);
  assert.match(styles, /\.settings-thinking-actions\{display:flex;flex-wrap:wrap;justify-content:flex-start;gap:4px;flex:none\}/);
  assert.match(styles, /\.settings-thinking-add-toggle\{[^}]*border-radius:999px/);
  assert.match(styles, /\.settings-thinking-add-panel\{[^}]*border:1px solid var\(--line-soft\)/);
  assert.match(styles, /\.settings-thinking-add-row>select,/);
  assert.match(html, /<div id="settings-sidebar" class="settings-sidebar">[\s\S]*?<nav id="settings-tabs"[\s\S]*?<aside id="settings-provider-rail"/);
});

test('WebKitGTK fallbacks normalize native select heights without overlaying field hints', () => {
  assert.match(styles, /@supports not \(field-sizing:\s*content\)\{\s*select\{height:38px;padding-top:0;padding-bottom:0\}/);
  assert.doesNotMatch(styles, /\.settings-field:focus-within>\.hint\{[^}]*position:absolute/);
  assert.match(styles, /\.settings-field:focus-within>\.hint\{[^}]*position:static|margin:4px 0 0/);
  assert.match(read('composer-sizing.mjs'), /supportsFieldSizing/);
  assert.match(read('index.html'), /<textarea id="composer-input" rows="2"/);
});

test('verbose workspace guidance moves into secondary help', () => {
  for (const [trigger, panel] of [
    ['workspace-archive-help', 'workspace-archive-help'],
    ['workspace-identity-help', 'workspace-identity-help'],
    ['settings-plugin-status-help', 'settings-plugin-status-help'],
  ]) {
    assert.match(html, new RegExp(`aria-controls="${trigger}"[^>]*>说明</button>`));
    const block = html.match(new RegExp(`<span id="${panel}" class="field-help-panel"[^>]*hidden>([\\s\\S]*?)</span>`));
    assert.ok(block, 'missing help panel ' + panel);
    const visibleParagraphs = [...html.matchAll(/<p[^>]*class="[^"]*hint[^"]*"[^>]*>([\s\S]*?)<\/p>/g)]
      .map(m => m[1].replace(/<[^>]+>/g, ''));
    assert.ok(!visibleParagraphs.some(text => text === block[1]), 'long guidance must not duplicate as a visible paragraph');
  }
});

test('both sidebars expose keyboard-operable width separators', () => {
  for (const [id, panel, min, max] of [
    ['sidebar-resizer', 'session-sidebar', '208', '480'],
    ['inspector-resizer', 'inspector', '280', '1280'],
  ]) {
    const tag = html.match(new RegExp(`<div id="${id}"[^>]*>`))?.[0];
    assert.ok(tag, 'missing ' + id);
    assert.match(tag, /role="separator"/);
    assert.match(tag, /aria-orientation="vertical"/);
    assert.match(tag, new RegExp(`aria-controls="${panel}"`));
    assert.match(tag, new RegExp(`aria-valuemin="${min}"`));
    assert.match(tag, new RegExp(`aria-valuemax="${max}"`));
    assert.match(tag, /\btabindex="0"/);
    assert.match(tag, /title="拖动调整宽度；双击恢复默认"/);
  }
  assert.match(styles, /#session-sidebar\{flex:0 0 var\(--sidebar-width,280px\)/);
  assert.match(styles, /#inspector\{flex:0 0 var\(--inspector-width,360px\)/);
  assert.match(styles, /@media\(max-width:700px\)\{[\s\S]*?#sidebar-resizer\{display:none\}/);
  assert.match(styles, /@media\(max-width:1150px\)\{[\s\S]*?#inspector-resizer\{display:none\}/);
});

test('sidebar and inspector toggles share the chat header and ghost style', () => {
  const header = html.match(/<header class="chat-header">[\s\S]*?<\/header>/)?.[0] ?? '';
  assert.match(header, /<button id="sidebar-toggle"[^>]*title="收起工作区导航"[^>]*><svg class="sidebar-toggle-icon"/);
  assert.ok(header.indexOf('id="sidebar-toggle"') < header.indexOf('id="chat-title"'));
  assert.ok(header.indexOf('id="inspector-toggle"') > header.indexOf('id="chat-title"'));
  assert.match(styles, /#sidebar-toggle,#inspector-toggle\{[^}]*width:34px;height:34px;min-height:34px/);
  assert.match(styles, /\.app-menu-root \.app-menu-btn\{width:34px;height:34px;min-height:34px;padding:0;font-size:19px/);
});

test('login copy distinguishes a bad token, an expired session and a first visit', () => {
  const app = read('app.mjs');
  const rpc = read('rpc.mjs');
  assert.match(app, /loginFailureText\(error,\{login,authenticated:wasAuthenticated\}\)/);
  assert.match(app, /onError\(e,'login-message',\{login:true\}\)/);
  assert.match(rpc, /if\(login\)return '登录 token 不正确，请检查后重新输入。'/);
  assert.match(rpc, /return authenticated\?'登录已失效，请重新登录。':''/);
  assert.doesNotMatch(app, /'登录已失效，请重新登录'/);
});

test('the no-model fallback title is wired into workbench and legacy creation', () => {
  const app = read('app.mjs');
  assert.match(app, /defaultTitle:defaultSessionTitle/);
  assert.match(app, /const requested=title\|\|defaultSessionTitle\(\)/);
  assert.match(app, /configuration\?\.configured!==false/);
  assert.match(app, /return '新会话 '/);
});

test('authenticated app view clips outer document scroll and keeps question badge single-line', () => {
  const styles = read('styles.css');
  assert.match(styles, /\.question-summary \.badge\{[^}]*white-space:nowrap/);
  assert.match(styles, /#app-view:not\(\[hidden\]\)\{[^}]*overflow:hidden/);
  assert.match(styles, /\.conversation-scroll\{[^}]*position:relative/);
});

test('code viewer shares one scrollport with sticky gutter and editor adds scrollbar slack', () => {
  const styles = read('styles.css');
  assert.match(styles, /\.wf-viewer-body\.is-code-surface\{[^}]*display:block;[^}]*overflow:auto/);
  assert.match(styles, /\.wf-code-gutter\{[^}]*position:sticky;[^}]*left:0/);
  assert.match(styles, /\.wf-code-view pre\.wf-code-pre\{[^}]*overflow:visible/);
  assert.match(styles, /\.wf-editor-gutter\{[^}]*position:static;[^}]*display:block;[^}]*padding:10px 8px 64px 6px/);
  assert.match(styles, /\.wf-editor-backdrop\{[^}]*overflow:hidden;[^}]*padding:10px 64px 64px 12px/);
});

test('task plan dock aligns to chat measure and major panes use layered seam tokens', () => {
  const styles = read('styles.css');
  const theme = read('theme.css');
  assert.match(styles, /:root\[data-style="material-design"\] \.task-plan-bar\{[^}]*width:min\(var\(--measure-chat\),calc\(100% - var\(--pad-x\) \* 2\)\)/);
  assert.match(styles, /--measure-chat:56rem/);
  assert.match(styles, /:root\[data-style="material-design"\] #task-plan-rows\{[^}]*scrollbar-width:thin/);
  assert.match(styles, /:root\[data-style="material-design"\] \.topbar\{[^}]*background:var\(--topbar-bg\)[^}]*border-bottom:1px solid var\(--seam-line\)/);
  assert.match(styles, /:root\[data-style="material-design"\] #chat-section\.chat\{[^}]*box-shadow:var\(--chat-elevation\)/);
  assert.match(styles, /:root\[data-style="material-design"\] \.pane-resizer\{[^}]*margin-inline:-3px/);
  for (const tok of ['--topbar-bg', '--rail-bg', '--dock-bg', '--tray-bg', '--seam-line', '--chat-elevation', '--card-edge-shadow', '--recess-shadow']) {
    assert.ok(theme.split(tok + ':').length === 3, `expected ${tok} in both light and dark themes`);
  }
});

test('minimal harness WebUI consolidates usage/run inspector tab and removes dead KB styling', () => {
  const app = read('app.mjs');
  const styles = read('styles.css');
  const theme = read('theme.css');
  assert.match(app, /id:'usage-panel',ids:\['usage-panel','activity-details','approvals-panel'\],label:'用量与运行'/);
  assert.match(html, /<details id="usage-panel" open>/);
  assert.doesNotMatch(html, /<details id="model-panel" open>/);
  assert.doesNotMatch(styles, /settings-kb|settings-panel-kb|--kb-/);
  assert.doesNotMatch(theme, /settings-kb|--kb-/);
  assert.match(styles, /\[data-tab-panel="true"\]:not\(\[data-tab-group-member="true"\]\)>summary\{display:none!important\}/);
});

test('composer uses custom chip pickers and a discrete thinking slider', () => {
  const styles = read('styles.css');
  const app = read('app.mjs');
  const pickers = read('composer-pickers.mjs');
  assert.match(styles, /\.composer-native-select\{display:none!important\}/);
  assert.match(styles, /\.composer-picker-trigger\{[^}]*height:30px/);
  assert.match(styles, /\.composer-picker-menu\{[^}]*box-shadow:var\(--shadow-lg\)/);
  assert.match(styles, /\.composer-thinking-thumb\{[^}]*border:2px solid var\(--blue-fill\)/);
  assert.match(styles, /\.composer-thinking-range\{[^}]*opacity:0/);
  assert.match(app, /composerPickers\.sync\(\)/);
  assert.match(app, /o\.value===''&&o\.textContent==='继承模型默认'\?'默认':o\.textContent/);
  assert.match(styles, /\.composer-thinking-popover\[hidden\]\{[^}]*display:none!important/);
  assert.match(styles, /\.composer-thinking-control button\.composer-thinking-trigger\{[^}]*height:30px/);
  assert.match(pickers, /createComposerPickers/);
  assert.match(pickers, /composer-thinking-slider/);
  assert.match(pickers, /composer-thinking-popover/);
});

test('tool cards use a lighter teal rail distinct from reasoning accents', () => {
  const light = tokens(':root {');
  const dark = tokens(':root[data-theme="dark"] {');
  for (const [name, t] of [['light', light], ['dark', dark]]) {
    assert.ok(t['tool-accent'], name + ' tool accent');
    assert.notEqual(t['tool-accent'], t['accent-rail'], name + ' tool and reasoning rails differ');
  }
  assert.match(styles, /\.msg-row\.msg-tool,\.msg-row\.tool-card\{[^}]*box-shadow:inset 3px 0 0 var\(--tool-accent\)/);
  assert.match(styles, /box-shadow:inset 3px 0 0 var\(--tool-accent\),var\(--shadow-sm\)/);
});

test('inspector uses an icon toggle and workspace files precede session tools', () => {
  const toggle = html.match(/<button id="inspector-toggle"[\s\S]*?<\/button>/)?.[0] ?? '';
  assert.match(toggle, /inspector-toggle-icon/);
  assert.doesNotMatch(toggle, />会话工具/);
  assert.ok(html.indexOf('id="inspector-space-files"') < html.indexOf('id="inspector-space-session"'));
  assert.match(styles, /#inspector-toggle\{[^}]*width:34px;height:34px;min-height:34px;/);
  assert.match(styles, /#inspector-toggle #attention-count\{[^}]*position:absolute/);
  assert.match(styles, /workbench-project-name::before\{[^}]*mask:url\("data:image\/svg\+xml/);
  assert.match(styles, /workbench-branch-actions:not\(:has\(> button:not\(\[hidden\]\)\)\)\{display:none\}/);
});

test('file toolbar icons share fixed SVG geometry instead of font glyphs', () => {
  const toolbar = html.match(/<div class="wf-toolbar">[\s\S]*?<\/div>/)[0];
  for (const id of ['wf-copy', 'wf-download', 'wf-refresh', 'wf-new-btn']) {
    const button = toolbar.match(new RegExp('<button id="' + id + '"[\\s\\S]*?<\\/button>'))[0];
    assert.match(button, /<svg class="wf-icon" viewBox="0 0 16 16" aria-hidden="true">/);
    assert.doesNotMatch(button, /[⧉↓↻＋]/);
  }
  assert.match(styles, /\.wf-icon\{[\s\S]*?width:14px;[\s\S]*?height:14px;[\s\S]*?stroke-width:1\.6;/);
});

test('session ID is rendered as selectable text, not an input', () => {
  assert.match(html, /<code id="manage-session-id" class="session-id-value" tabindex="0"/);
  assert.doesNotMatch(html, /<input id="manage-session-id"/);
  assert.ok(html.indexOf('id="manage-session-id"') < html.indexOf('id="copy-session-id-status"'));
});

test('history search has a compact icon action and export groups format with its action', () => {
  assert.match(html, /id="history-search"[^>]*aria-label="搜索正文"[^>]*><svg class="wf-icon"/);
  const exportPanel = html.match(/<details id="export-panel">[\s\S]*?<\/details>/)[0];
  assert.ok(exportPanel.indexOf('id="export-format"') < exportPanel.indexOf('id="audit-export-btn"'));
  assert.match(exportPanel, /会话导出格式/);
  assert.match(exportPanel, /审计日志固定导出 JSON/);
  assert.match(exportPanel, /导出审计日志/);
  assert.match(exportPanel, /导出会话/);
  assert.doesNotMatch(exportPanel, /<div class="actions">/);
});

test('session storage and lifecycle actions use labelled icon buttons', () => {
  for (const [id, label] of [['session-disk-refresh','刷新统计'],['archive-btn','归档会话'],['restore-btn','恢复会话'],['delete-btn','移入回收站']]) {
    const tag = html.match(new RegExp('<button id="' + id + '"[^>]*>'))[0];
    assert.match(tag, new RegExp('aria-label="' + label + '"'));
    assert.match(tag, /class="[^"]*icon-button[^"]*"/);
    assert.match(html, new RegExp('<button id="' + id + '"[\\s\\S]*?<svg class="wf-icon"'));
  }
});

test('every static icon button has a hover title', () => {
  for (const match of html.matchAll(/<button\b[^>]*>/g)) {
    const tag = match[0];
    if (tag.includes('icon-button')) assert.match(tag, /title="[^"]+"/);
  }
});

test('disabled lifecycle icon buttons have CSS tooltips', () => {
  for (const [id, label] of [['archive-btn','归档会话'],['restore-btn','恢复会话'],['delete-btn','移入回收站']]) {
    const tag = html.match(new RegExp('<button id="' + id + '"[^>]*>'))[0];
    assert.match(tag, new RegExp('data-tooltip="' + label + '"'));
    assert.match(tag, new RegExp('title="' + label + '"'));
  }
  assert.match(styles, /session-management-action\[data-tooltip\]:hover::after/);
});


test('settings and session tools share a centered measure and consistent disclosure cards', () => {
  assert.match(styles, /\.settings-dialog\[open\]:not\(\.settings-discovery-dialog,\.team-observer\) \.settings-body > \*\{[^}]*max-width:900px/);
  assert.match(styles, /:root\[data-style="material-design"\] \.settings-dialog details,\s*:root\[data-style="material-design"\] #inspector-session-space details\{[^}]*border-radius:12px/);
  assert.match(styles, /:root\[data-style="material-design"\] \.settings-dialog details > summary,\s*:root\[data-style="material-design"\] #inspector-session-space details > summary\{[^}]*display:flex[^}]*list-style:none/);
  assert.match(styles, /:root\[data-style="material-design"\] \.inspector-nav\{[^}]*display:grid/);
  assert.match(styles, /#inspector-session-space \.actions button:not\(\.field-help-trigger\),\s*:root\[data-style="material-design"\] #inspector-session-space > details button:not\(\.field-help-trigger\)\{[^}]*min-height:32px/);
  assert.match(styles, /:root\[data-style="material-design"\] \.field-help-trigger\{[^}]*width:18px;\s*height:18px;/);
  assert.match(html, /<details id="settings-compaction-fine-tune" class="settings-subadvanced">/);
});
