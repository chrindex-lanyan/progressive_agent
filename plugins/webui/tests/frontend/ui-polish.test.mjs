import assert from 'node:assert/strict';
import test from 'node:test';
import {readFileSync, readdirSync} from 'node:fs';
import {fileURLToPath} from 'node:url';

const read = name => readFileSync(new URL(`../../static/${name}`, import.meta.url), 'utf8');
const staticFiles = (() => {
  const root = fileURLToPath(new URL('../../static/', import.meta.url));
  const files = [];
  const walk = dir => {
    for (const entry of readdirSync(dir, {withFileTypes: true})) {
      if (entry.isDirectory() && entry.name === 'vendor') continue;
      const path = dir.replace(/[\\/]$/, '') + '/' + entry.name;
      if (entry.isDirectory()) walk(path);
      else if (/\.(?:html|css|m?js)$/.test(entry.name)) files.push([path, readFileSync(path, 'utf8')]);
    }
  };
  walk(root);
  return files;
})();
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

test('every boolean switch uses the shared sliding switch, not a native checkbox', () => {
  const staticCheckboxes = [...html.matchAll(/<input[^>]*type="checkbox"[^>]*>/g)].map(match => match[0]);
  assert.ok(staticCheckboxes.length >= 8);
  for (const tag of staticCheckboxes) {
    assert.match(tag, /class="[^"]*settings-toggle-input[^"]*"/, tag);
    assert.match(tag, /role="switch"/, tag);
  }
  assert.doesNotMatch(styles, /#settings-compaction-l1-enabled[^{]*\{[^}]*appearance:auto/);
  assert.doesNotMatch(styles, /#settings-compaction-l2-enabled[^{]*\{[^}]*appearance:auto/);
  assert.match(styles, /\.settings-toggle-input\[type=checkbox\]\{[^}]*width:32px;height:18px/);
  assert.match(styles, /\.blackboard-head-actions \.check\{[^}]*align-items:center/);
  assert.match(html, /id="history-case"[^>]*aria-pressed="false"[^>]*aria-label="区分英文字母大小写"/);
  assert.match(styles, /#history-form #history-case\[aria-pressed="true"\]\{[^}]*background:var\(--tint\)/);
  const settingsView = read('views/settings.mjs');
  assert.doesNotMatch(settingsView, /confirmation \? '' : 'settings-toggle-input'/);
  assert.match(settingsView, /const input = el\(doc, 'input', 'settings-toggle-input'\);/);
  assert.match(settingsView, /input\.setAttribute\('role','switch'\)/);
  for (const name of ['views/plugin-manager.mjs', 'views/model-thinking.mjs']) {
    const source = read(name);
    if (name.includes('plugin-manager')) {
      assert.match(source, /input\.className = 'settings-toggle-input';/);
      assert.match(source, /toggle\.className = 'settings-toggle-input';/);
    } else {
      assert.match(source, /el\('input','settings-toggle-input'\)/);
      assert.match(source, /setAttribute\('role','switch'\)/);
    }
  }
});

test('provider settings stay compact, measurable in browser and WebKitGTK, and enlarge the dialog', () => {
  assert.match(styles, /\.settings-dialog\[open\]:not\(\.settings-discovery-dialog,\.team-observer\)\{[^}]*grid-template-columns:auto minmax\(0,1fr\)/);
  assert.match(styles, /\.settings-dialog\[open\]:not\(\.settings-discovery-dialog,\.team-observer\)\{[^}]*width:min\(1320px,calc\(100vw - 40px\)\)/);
  assert.match(styles, /\.settings-dialog\[open\]:not\(\.settings-discovery-dialog,\.team-observer\)\{[^}]*height:min\(900px,94dvh\)/);
  assert.match(styles, /\.settings-sidebar\{[^}]*width:208px/);
  assert.match(styles, /\.settings-nav-group\{[^}]*color:var\(--text\);font-size:13px;font-weight:700/);
  assert.match(styles, /\.settings-tab\{[^}]*padding:7px 10px 7px 20px;[^}]*font-size:12\.5px;font-weight:400/);
  assert.match(styles, /:root\[data-style="material-design"\] \.settings-nav-group\{[^}]*font-size:13px;[^}]*font-weight:700/);
  assert.match(theme, /\.settings-nav-group \{ color: var\(--text\); \}/);
  assert.match(styles, /\.settings-provider-body\{[^}]*grid-template-columns:minmax\(270px,\.85fr\) minmax\(0,1\.15fr\)/);
  assert.match(styles, /\.settings-provider-rail-item\{[^}]*min-height:32px/);
  assert.match(styles, /\.settings-providers>\.settings-provider:not\(\.is-active\)\{display:none\}/);
  assert.doesNotMatch(styles, /\.settings-providers>\.settings-provider:not\(\.is-active\)\{display:block\}/);
  assert.match(styles, /\.settings-model-tabs\{[^}]*display:flex/);
  assert.match(styles, /\.settings-model-pane\[hidden\],\.settings-model-tab\[hidden\]\{display:none!important\}/);
  assert.match(styles, /\.settings-dialog select\{height:auto;padding:6px 28px 6px 10px;line-height:1\.35\}/);
  assert.match(styles, /\.settings-discovery-dialog>\.settings-head\{flex:none\}/);
  assert.match(styles, /\.settings-discovery-dialog>\.settings-body\{flex:0 1 auto;min-height:0\}/);
  assert.match(styles, /\.settings-thinking-mapping\{[^}]*--thinking-label-col:84px[\.\s\S]*?\.settings-thinking-mapping fieldset\{[^}]*display:grid;grid-template-columns:var\(--thinking-label-col\) minmax\(0,1fr\)/);
  assert.match(styles, /\.settings-thinking-row-head\{display:flex;flex-direction:column;align-items:flex-start;justify-content:flex-end/);
  assert.match(styles, /\.settings-thinking-actions\{display:flex;flex-wrap:wrap;justify-content:flex-start;gap:4px;flex:none\}/);
  assert.match(styles, /\.settings-thinking-add-toggle\{[^}]*border-radius:999px/);
  assert.match(styles, /\.settings-thinking-add-panel\{[^}]*border:1px solid var\(--line-soft\)/);
  assert.match(styles, /\.settings-thinking-add-row>select,/);
  assert.match(html, /id="settings-panel-provider"[\s\S]*?id="settings-provider-rail"[^>]*><\/div>\s*<div id="settings-providers"/);
});

test('WebKitGTK fallbacks normalize native select heights without overlaying field hints', () => {
  assert.match(styles, /input:not\(\[type=checkbox\]\):not\(\[type=radio\]\)\{line-height:1\.35\}/);
  assert.match(styles, /select\{appearance:none;-webkit-appearance:none;line-height:1\.35;padding-right:28px;/);
  assert.doesNotMatch(styles, /\.settings-field:focus-within>\.hint\{[^}]*position:absolute/);
  assert.match(styles, /\.settings-field:focus-within>\.hint\{[^}]*position:static|margin:4px 0 0/);
  assert.match(read('composer-sizing.mjs'), /supportsFieldSizing/);
  assert.match(read('index.html'), /<textarea id="composer-input" rows="1"/);
});

test('WebKitGTK scrollable grids, flex popovers, and SSH/location rows resist item crushing and height drift', () => {
  assert.match(styles, /\.workbench-ssh-presets\{[^}]*grid-auto-rows:max-content;align-content:start;align-items:start;[^}]*overflow-x:hidden;overflow-y:auto;/);
  assert.match(styles, /@supports not selector\(::-webkit-scrollbar\)\{[\s\S]*?scrollbar-width:thin;/);
  assert.match(styles, /\.workbench-ssh-presets,\.workbench-ssh-dir-list[^)]*\)::-webkit-scrollbar\{/);
  assert.match(styles, /\.workbench-ssh-preset,:root\[data-style="material-design"\] button\.workbench-ssh-preset\{[^}]*width:100%;min-width:0;min-height:max-content;/);
  assert.match(styles, /\.workbench-ssh-preset-alias\{[^}]*display:block;width:100%;flex:none;/);
  assert.match(styles, /\.workbench-ssh-preset-meta\{[^}]*display:block;width:100%;flex:none;/);
  assert.match(styles, /\.workbench-ssh-grid label,\.workbench-ssh-field\{[^}]*margin:0;/);
  assert.match(styles, /\.workbench-ssh-pane input,\.workbench-ssh-pane select:not\(\.workbench-ssh-key-select\)\{[^}]*min-height:36px;font-size:var\(--text-sm\);line-height:1\.35\}/);
  assert.match(styles, /\.workbench-location \.workbench-current,:root\[data-style="material-design"\] \.workbench-location \.workbench-current\{[^}]*margin:0;[^}]*overflow:hidden;text-overflow:ellipsis;white-space:nowrap\}/);
  assert.match(styles, /\.composer-slash-head\{[^}]*flex:none;/);
  assert.match(styles, /\.composer-slash-menu button\.composer-slash-item,[\s\S]*?\{[^}]*flex:none;/);
  assert.match(styles, /:root\[data-style="material-design"\] \.composer-picker-group-label\{[^}]*flex:none;/);
  assert.match(styles, /:root\[data-style="material-design"\] \.composer-picker-option\{[^}]*flex:none;/);
  assert.match(styles, /\.settings-discovery-item\{[^}]*flex:none;/);
  assert.match(styles, /\.wf-pdf-canvas\{[^}]*flex:none;/);
  assert.match(styles, /\.wf-slide-card\{[^}]*flex:none;/);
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

test('settings explanatory copy stays available through hidden help panels', () => {
  const visibleHints = [...html.matchAll(/<p[^>]*class="[^"]*hint[^"]*"[^>]*>([\s\S]*?)<\/p>/g)]
    .map(match => match[1]);
  for (const [id, text] of [
    ['settings-default-help', '仅影响新会话；留空时保存将自动选择首个可用模型。'],
    ['settings-runtime-budget-help', '下一步生效。'],
    ['settings-cumulative-price-help', '每项含 selection、version、currency、input_per_million、output_per_million、cached_input_per_million（无则 null）。缺价格或用量时费用未知。'],
    ['settings-tools-executors-help', '未显式配置时使用自动检测结果；显式配置优先。不读取密钥值。'],
    ['settings-ingress-current-help', '只读快照；不显示参数或环境变量值。'],
    ['settings-archive-help', '恢复后会话保持停止。删除仅清理本机专属 PA 数据，保留项目目录和远端文件。大小按文件统计，≥ 表示只统计了部分文件。'],
  ]) {
    const panel = html.match(new RegExp('<span id="' + id + '" class="field-help-panel"[^>]*hidden>([\\s\\S]*?)<\\/span>'));
    assert.ok(panel, 'missing help panel ' + id);
    assert.equal(panel[1], text);
    if (id === 'settings-runtime-budget-help') {
      const start = html.indexOf('<h3>预算与重试');
      const end = html.indexOf('<div class="settings-grid settings-grid-aligned">', start);
      const budget = html.slice(start, end);
      assert.doesNotMatch(budget, /<p[^>]*class="[^"]*hint[^"]*"[^>]*>\s*下一步生效。\s*<\/p>/);
    } else {
      assert.ok(!visibleHints.some(hint => hint.includes(text)), text + ' should not remain visible');
    }
    const trigger = [...html.matchAll(/<button[^>]*aria-controls="[^"]+"[^>]*>/g)]
      .find(match => match[0].includes('aria-controls="' + id + '"'));
    assert.ok(trigger, 'missing trigger for ' + id);
    assert.match(trigger[0], /class="field-help-trigger"/);
    assert.match(trigger[0], /aria-expanded="false"/);
  }
  assert.doesNotMatch(html, /class="hint authorization-summary"/);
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
  const header = html.match(/<header class="chat-header"[^>]*>[\s\S]*?<\/header>/)?.[0] ?? '';
  assert.match(header, /<button id="sidebar-toggle"[^>]*title="收起工作区导航"[^>]*><svg class="sidebar-toggle-icon"/);
  assert.ok(header.indexOf('id="sidebar-toggle"') < header.indexOf('id="chat-title"'));
  assert.ok(header.indexOf('id="inspector-toggle"') > header.indexOf('id="chat-title"'));
  assert.match(styles, /#sidebar-toggle,#inspector-toggle\{[^}]*width:30px;height:30px;min-height:30px/);
  assert.match(styles, /#inspector-toggle\[aria-expanded="true"\]/);
  assert.match(styles, /\.app-menu-root \.app-menu-btn\{width:30px;height:30px;min-height:30px;padding:0;/);
  assert.match(styles, /\.sidebar-footer #theme-toggle \.ui-icon,\.app-menu-root \.app-menu-btn \.ui-icon\{width:15px;height:15px\}/);
  assert.doesNotMatch(html, /id="sidebar-close"|id="inspector-close"|inspector-head-actions/);
  assert.doesNotMatch(styles + read('views/navigation.mjs') + read('app.mjs') + read('views/dom.mjs'), /sidebar-close|inspector-close|inspector-head-actions/);
});

test('icon-only controls share inline SVG geometry instead of font glyphs', () => {
  const glyphs = /[＋✕×↻⚙☾☀⋯✓]/;
  for (const match of html.matchAll(/<button\b[\s\S]*?<\/button>/g)) {
    assert.doesNotMatch(match[0], glyphs, 'button uses a font glyph: ' + match[0].slice(0, 100));
  }
  for (const name of ['workbench.mjs', 'composer-pickers.mjs', 'theme.js', 'views/settings.mjs', 'views/model-thinking.mjs', 'views/plugin-manager.mjs']) {
    assert.doesNotMatch(read(name), /[＋✕↻⚙☾☀⋯✓]/, name + ' still renders a font glyph');
  }
  for (const id of ['workbench-add', 'app-menu-btn', 'theme-toggle', 'settings-close',
    'settings-discovery-close', 'pm-detail-close-btn', 'wf-new-submit', 'wf-new-cancel', 'copy-session-id']) {
    const button = html.match(new RegExp('<button[^>]*id="' + id + '"[\\s\\S]*?</button>'))?.[0] ?? '';
    assert.match(button, /<svg class="ui-icon\b/, id);
  }
  assert.match(styles, /\.ui-icon\{[^}]*width:14px;height:14px;[^}]*stroke-width:1\.6;/);
  const icons = read('ui-icons.mjs');
  assert.match(icons, /add: \[\['path', \{d: 'M8 3v10M3 8h10'\}\]\]/);
  assert.match(icons, /close: \[\['path', \{d: 'M4 4l8 8M12 4l-8 8'\}\]\]/);
  assert.match(icons, /check: \[\['path', \{d: 'M3\.2 8\.4 6\.5 11\.7 12\.8 4\.8'\}\]\]/);
  assert.match(read('composer-pickers.mjs'), /check\.append\(uiIcon\(doc, 'check'\)\)/);
  assert.match(read('workbench.mjs'), /const menu=iconButton\('more','会话操作'\)/);
  assert.match(read('workbench.mjs'), /const add=iconButton\('add'\),manage=iconButton\('more'\)/);
  assert.match(read('renderers/messages.mjs'), /class:'ui-icon msg-copy-icon'[\s\S]*?M3\.2 8\.4 6\.5 11\.7 12\.8 4\.8/);
  assert.match(html, /<button id="team-observer-close"[\s\S]*?<svg class="ui-icon"[\s\S]*?返回主会话<\/button>/);
  assert.match(html, /<strong id="composer-permission-warning"[\s\S]*?<svg class="ui-icon"[\s\S]*?>未隔离<\/strong>/);
  assert.doesNotMatch(html, /[←⚠]/);
  assert.doesNotMatch(html, /stroke-width="1\.4"/);
});

test('login copy distinguishes a bad token, an expired session and a first visit', () => {
  const app = read('app.mjs');
  const rpc = read('rpc.mjs');
  assert.match(html, /<label for="token-input">登录令牌<\/label>/);
  assert.doesNotMatch(html, /访问\s*Token/);
  assert.doesNotMatch(html, /Token 仅用于本次会话|不写入浏览器存储/);
  assert.doesNotMatch(html, /模型 API 密钥在登录后/);
  assert.match(app, /loginFailureText\(error,\{login,authenticated:wasAuthenticated\}\)/);
  assert.match(app, /onError\(e,'login-message',\{login:true\}\)/);
  assert.match(rpc, /if\(login\)return '登录令牌不正确，请检查后重新输入。'/);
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
  assert.match(app, /id:'usage-panel',ids:\['usage-panel','activity-details','approvals-panel','task-panel','jobs-section','session-team-panel','blackboard-panel'\],label:'概览'/);
  assert.match(html, /<details id="usage-panel" open>/);
  assert.doesNotMatch(html, /<details id="model-panel" open>/);
  assert.doesNotMatch(styles, /settings-kb|settings-panel-kb|--kb-/);
  assert.doesNotMatch(theme, /settings-kb|--kb-/);
  assert.match(styles, /\[data-tab-panel="true"\]:not\(\[data-tab-group-member="true"\]\)>summary\{display:none!important\}/);
});

test('composer run menu trigger is a circular button with a legible triangle icon', () => {
  const toggle = html.match(/<button id="run-actions-toggle"[\s\S]*?<\/button>/)?.[0] ?? '';
  assert.match(toggle, /<svg class="composer-run-toggle-icon" viewBox="0 0 16 16" width="16" height="16" fill="currentColor"/);
  assert.match(toggle, /<path d="M2\.8 5h10\.4L8 11\.8Z"\/>/);
  assert.doesNotMatch(toggle, /▾/);
  assert.match(styles, /\.composer-run-toggle\{[^}]*width:26px;min-width:26px;height:26px;min-height:26px;[^}]*border-radius:999px/);
  assert.match(styles, /\.composer-footer button#run-actions-toggle\{[^}]*min-width:26px;width:26px;min-height:26px;height:26px;padding:0;border:0;border-radius:999px/);
  assert.match(styles, /:root\[data-style="material-design"\] \.composer-footer button#run-actions-toggle\{[^}]*min-width:26px;width:26px;min-height:26px;height:26px;padding:0;border-radius:999px/);
  assert.match(styles, /\.composer-run-toggle svg\{[^}]*width:12px;height:12px/);
  assert.match(styles, /\.composer-run-toggle\[aria-expanded="true"\] svg\{transform:rotate\(180deg\)\}/);
});

test('WebUI draws disclosure triangles instead of embedding triangle characters', () => {
  const triangle = /[▴▾▸▹◂◃◀▶►△▽▲▼▵▿]/u;
  for (const [path, source] of staticFiles) {
    assert.doesNotMatch(source, triangle, `${path} embeds a triangle glyph`);
  }
  for (const selector of [
    /\.system-notice-chevron::before\{content:"";[^}]*clip-path:polygon\(0 0,100% 0,50% 100%\)/,
    /\.tool-card-fold>summary\.fold-icon::before\{content:"";[^}]*clip-path:polygon\(0 0,100% 0,50% 100%\)/,
    /\.reasoning-fold-icon::before\{content:"";[^}]*clip-path:polygon\(0 0,100% 0,50% 100%\)/,
    /\.message-reasoning>summary:not\(\.reasoning-summary\)::before\{content:"";[^}]*clip-path:polygon\(0 0,100% 0,50% 100%\)/,
    /\.turn-work-chevron::before\{content:"";[^}]*clip-path:polygon\(0 0,100% 0,50% 100%\)/,
    /\.pending-approval-dock \.approval-raw>summary::before\{content:"";[^}]*clip-path:polygon\(0 0,100% 0,50% 100%\)/,
    /\.inspector-nav-scroll::before\{content:"";[^}]*clip-path:polygon\(100% 0,0 50%,100% 100%\)/,
    /\.inspector-nav-scroll\.is-next::before\{[^}]*clip-path:polygon\(0 0,100% 50%,0 100%\)/,
    /\.question-summary::before\{[^}]*clip-path:polygon\(0 0,100% 0,50% 100%\)/,
    /\.questions-history-summary::before\{[^}]*clip-path:polygon\(0 0,100% 0,50% 100%\)/,
    /button\.list-fold-toggle::after\{[^}]*clip-path:polygon\(0 0,100% 0,50% 100%\)/,
    /\.wf-tree-icon\[data-state\]::before\{[^}]*clip-path:polygon\(0 0,100% 0,50% 100%\)/,
    /details\[data-fold-kind="call"\]>summary\.fold-icon::before\{[\s\S]*?width:auto;\s*height:auto;\s*background:none;\s*clip-path:none;/,
  ]) assert.match(styles, selector);
});

test('composer uses custom chip pickers and a discrete thinking slider', () => {
  const styles = read('styles.css');
  const app = read('app.mjs');
  const pickers = read('composer-pickers.mjs');
  assert.match(styles, /\.composer-native-select\{display:none!important\}/);
  assert.match(styles, /\.composer-picker-trigger\{[^}]*height:28px[^}]*line-height:1\.45/);
  assert.match(styles, /\.composer-picker-value\{[^}]*line-height:1\.45;[^}]*padding-block:1px/);
  assert.match(styles, /\.composer-picker-menu\{[^}]*box-shadow:var\(--shadow-lg\)/);
  assert.match(styles, /\.composer-thinking-thumb\{[^}]*border:2px solid var\(--blue-fill\)/);
  assert.match(styles, /\.composer-thinking-range\{[^}]*opacity:0/);
  assert.match(app, /composerPickers\.sync\(\)/);
  assert.match(app, /o\.value===''&&o\.textContent==='继承模型默认'\?'默认':o\.textContent/);
  assert.match(styles, /\.composer-thinking-popover\[hidden\]\{[^}]*display:none!important/);
  assert.match(styles, /\.composer-thinking-control button\.composer-thinking-trigger\{[^}]*height:28px[^}]*line-height:1\.45/);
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
  assert.match(styles, /:root\[data-style="material-design"\]\[data-desktop-shell="true"\] #inspector > \.section-heading\{[^}]*padding-right:calc\(var\(--window-controls-w\)/);
  assert.match(html, /id="inspector-space-files"[^>]*aria-label="工作区文件"/);
  assert.match(html, /id="inspector-space-session"[^>]*aria-label="会话工具"/);
  assert.match(styles, /#inspector-toggle\{[^}]*width:30px;height:30px;min-height:30px;/);
  assert.match(styles, /#inspector-toggle #attention-count\{[^}]*position:absolute/);
  assert.match(styles, /workbench-project-name::before\{[^}]*mask:url\("data:image\/svg\+xml/);
  assert.match(styles, /workbench-branch-actions:not\(:has\(> button:not\(\[hidden\]\)\)\)\{display:none\}/);
});

test('file toolbar icons share fixed SVG geometry instead of font glyphs', () => {
  const toolbar = html.match(/<div class="wf-toolbar">[\s\S]*?<\/div>/)[0];
  for (const id of ['wf-tree-toggle', 'wf-copy', 'wf-download', 'wf-refresh', 'wf-new-btn']) {
    const button = toolbar.match(new RegExp('<button id="' + id + '"[\\s\\S]*?<\\/button>'))[0];
    assert.match(button, /<svg class="wf-icon" viewBox="0 0 16 16" aria-hidden="true">/);
    assert.doesNotMatch(button, /[⧉↓↻＋]/);
  }
  assert.match(styles, /\.wf-icon\{[\s\S]*?width:14px;[\s\S]*?height:14px;[\s\S]*?stroke-width:1\.6;/);
});

test('inline file buttons follow the text baseline and truncate long paths', () => {
  const rule = styles.match(/\.markdown button\.file-reference\{([^}]+)\}/)?.[1];
  assert.match(rule, /vertical-align:baseline/);
  assert.match(rule, /line-height:normal/);
  assert.match(rule, /max-width:100%/);
  assert.match(rule, /text-overflow:ellipsis/);
});

test('workspace file panes expose symmetric collapse toggles with matching styles', () => {
  const toolbar = html.match(/<div class="wf-toolbar">[\s\S]*?<\/div>/)[0];
  const treeToggle = toolbar.match(/<button id="wf-tree-toggle"[\s\S]*?<\/button>/)[0];
  assert.match(treeToggle, /class="icon-button wf-pane-toggle"/);
  assert.match(treeToggle, /aria-controls="wf-tree"/);
  assert.match(treeToggle, /aria-expanded="true"/);
  assert.match(treeToggle, /title="折叠文件列表"/);
  assert.match(treeToggle, /<svg class="wf-icon"/);
  const viewerHead = html.match(/<header id="wf-viewer-head"[\s\S]*?<\/header>/)[0];
  const viewerToggle = viewerHead.match(/<button id="wf-viewer-toggle"[\s\S]*?<\/button>/)[0];
  assert.match(viewerToggle, /class="icon-button wf-pane-toggle"/);
  assert.match(viewerToggle, /aria-controls="wf-viewer-body wf-editor-wrap"/);
  assert.match(viewerToggle, /aria-expanded="false"/);
  assert.match(viewerToggle, /title="展开预览与编辑"/);
  assert.match(viewerToggle, /<svg class="wf-icon"/);
  assert.ok(viewerHead.indexOf('id="wf-viewer-toggle"') < viewerHead.indexOf('id="wf-viewer-path"'), 'viewer toggle sits left of the filename');
  assert.match(styles, /#wf-shell\.is-tree-collapsed \.wf-tree\{[^}]*display:none/);
  assert.match(styles, /#wf-shell\.is-tree-collapsed \.wf-toolbar input\[type="search"\]\{[^}]*display:none/);
  assert.match(styles, /#wf-shell\.is-viewer-collapsed \.wf-tree\{[^}]*flex:1 1 0;[^}]*max-height:none/);
  assert.match(styles, /\.wf-viewer\.is-collapsed\{[^}]*flex:0 0 auto;[^}]*min-height:0/);
  assert.match(treeToggle, /<path d="m4 10 4-4 4 4"\/>/);
  assert.match(viewerToggle, /<path d="m4 10 4-4 4 4"\/>/);
  assert.match(styles, /\.wf-pane-toggle\[aria-expanded="false"\] \.wf-icon\{[^}]*transform:rotate\(180deg\)/);
  assert.match(styles, /\.wf-toolbar input\[type="search"\]\{[^}]*height:var\(--wf-control-size\)/);
  assert.match(styles, /\.wf-toolbar \.icon-button\{[^}]*width:var\(--wf-control-size\);[^}]*height:var\(--wf-control-size\)/);
  assert.match(styles, /\.wf-toolbar \.wf-icon\{[^}]*width:12px;[^}]*height:12px/);
  assert.match(styles, /\.wf-viewer-title-row \.wf-pane-toggle\{[^}]*width:24px;[^}]*height:24px;[^}]*border-radius:6px/);
  assert.match(styles, /\.wf-viewer-head\{[^}]*gap:4px;[^}]*padding:0;[^}]*border:0;[^}]*background:transparent/);
  assert.match(styles, /\.wf-viewer-meta\{[^}]*font-size:10\.5px;[^}]*line-height:1/);
  assert.match(styles, /\.wf-viewer-actions button\{[^}]*min-height:26px;[^}]*font-size:10\.5px/);
  assert.match(styles, /\.wf-viewer-actions button\.icon-button\{[^}]*width:24px;[^}]*height:24px/);
  assert.match(styles, /\.wf-pane-toggle\[aria-expanded="false"\]\{[^}]*background:var\(--tint\)/);
});

test('Markdown math uses the locally embedded KaTeX engine and scrollable MathML blocks', () => {
  assert.match(html, /<script src="\/static\/vendor\/katex\.min\.js"><\/script><\/body>/);
  assert.match(styles, /\.markdown \.math-inline\{display:inline-block/);
  assert.match(styles, /\.markdown \.math-block\{[^}]*overflow-x:auto/);
  assert.match(styles, /\.markdown \.math-block math\{display:block math/);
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


test('approvals panel is a clickable grouped disclosure that starts folded', () => {
  const tabs = read('views/tabs.mjs');
  assert.match(html, /<details id="approvals-panel" data-tab-collapsible="true">/);
  assert.doesNotMatch(html, /<details id="approvals-panel"[^>]*\bopen\b/);
  assert.match(styles, /details\[data-tab-group-member="true"\]:not\(\[data-tab-collapsible="true"\]\) > summary\{\s*pointer-events:none;\s*cursor:default;/);
  assert.match(styles, /details\[data-tab-group-member="true"\]:not\(\[data-tab-collapsible="true"\]\) > summary::after\{\s*display:none;/);
  assert.match(styles, /details\[data-tab-collapsible="true"\] > summary\{\s*pointer-events:auto;\s*cursor:pointer;/);
  assert.match(tabs, /const collapsible = panel => panel\.dataset\.tabCollapsible === 'true';/);
});

test('session tool cards keep inner padding and turn-work rows share one flex gap', () => {
  assert.doesNotMatch(styles, /#inspector-session-space > \[data-tab-panel\]\{[^}]*padding:0/);
  assert.match(styles, /#inspector-session-space > details,\s*:root\[data-style="material-design"\] #inspector-session-space > #history-panel\{\s*margin:0;\s*padding:0 12px;/);
  assert.match(styles, /#inspector-session-space > details\[data-tab-panel="true"\]:not\(\[data-tab-group-member="true"\]\),\s*:root\[data-style="material-design"\] #inspector-session-space > #activity-details\[data-tab-group-member="true"\]\{\s*padding-top:12px;/);
  assert.match(styles, /:root\[data-style="material-design"\] \.turn-work \.turn-work-body > :is\(\.msg-row,\.message-reasoning\)\{\s*margin:0;/);
});

test('thinking rows use only the timeline gap even when expanded', () => {
  assert.match(styles, /\.turn-work :is\(\.turn-work-body,\.turn-work-tail\)>\.msg-row\.msg-assistant\.has-reasoning,\s*\.subagent-session-page \.team-observer-run-steps-timeline>\.msg-row\.msg-assistant\.has-reasoning\{margin:0;padding:0\}/);
  const card = ':root[data-style="material-design"] .message-reasoning';
  const open = styles.lastIndexOf(card + '[open]{');
  const last = styles.lastIndexOf(card + ':last-child{');
  assert.ok(open >= 0 && last > open, 'reset the trailing margin after the expanded card rule');
  assert.match(styles.slice(last), /^[^{]+\{\s*margin-bottom:0;/);
});

test('session tool lists align card padding and keep embedded disclosures inline', () => {
  assert.doesNotMatch(styles, /#inspector-session-space \.queue-item,\s*:root\[data-style="material-design"\] #inspector-session-space \.run-item\{/);
  assert.match(styles, /#inspector-session-space \.queue-item\{\s*padding:8px 0;/);
  assert.match(styles, /#runs-list \.run-head\{\s*display:grid/);
  assert.match(styles, /#runs-list > \.is-warning\{--run-color:var\(--warn\)/);
  assert.match(styles, /#runs-list > \.is-failed\{--run-color:var\(--danger\)/);
  assert.match(styles, /#jobs-list > \.job-item\.is-active\{[^}]*padding-left:8px;/);
  assert.match(styles, /#jobs-list > \.job-item\.is-failed\{[^}]*padding-left:8px;/);
  assert.match(styles, /#task-plan-items > \.task-plan-item\.is-active\{[^}]*padding-left:8px;/);
  assert.match(styles, /#task-plan-items > \.task-plan-item\.is-blocked\{[^}]*padding-left:8px;/);
  assert.match(styles, /#settings-team-members > \.settings-team-member\.is-running\{[^}]*padding-left:9px;/);
  for (const selector of ['.queue-ids','.job-output-details','.approval-raw','.team-member-meta','.settings-team-completion-report','.history-results .card > details']) {
    assert.ok(styles.includes(selector), 'embedded disclosure selector missing: ' + selector);
  }
  assert.match(styles, /#inspector-session-space :is\(\.queue-ids,\.job-output-details,\.approval-raw,\.team-member-meta,\.settings-team-completion-report,\.history-results \.card > details\)\{\s*margin:6px 0 0;\s*padding:0;\s*border:0;/);
  assert.match(styles, /#inspector-session-space :is\([^)]*\.history-results \.card > details\) > summary\{\s*display:flex;[\s\S]*?min-height:0;[\s\S]*?margin:0;[\s\S]*?padding:3px 0;/);
  assert.match(styles, /#approvals-panel \.approval-item > \.approval-raw\{\s*margin-top:0;/);
  assert.match(styles, /#approvals-panel \.approval-item > \.approval-raw > summary\{\s*padding-top:0;/);
});

test('About keeps license text and developer instructions behind named disclosures', () => {
  const card = html.match(/<div class="about-license-card">([\s\S]*?)<\/section>/)[1];
  const rows = [...card.matchAll(/<details class="about-license-details">\s*<summary><span>([^<]+)<\/span>[\s\S]*?<\/summary>([\s\S]*?)<\/details>/g)];
  assert.deepEqual(rows.map(row => row[1]), ['Progressive Agent', 'HarmonyOS Sans SC', 'Noto Sans Mono', '第三方组件']);
  for (const row of rows.slice(0, 3)) assert.match(row[2], /<pre class="about-license-text">[\s\S]*Copyright/);
  assert.match(rows[3][2], /scripts\/license_inventory\.py/);
  assert.doesNotMatch(card.replace(/<details[\s\S]*?<\/details>/g, ''), /Copyright|Cargo\.lock|license_inventory/);
});

test('settings and session tools share a centered measure and consistent disclosure cards', () => {
  assert.match(styles, /\.settings-dialog\[open\]:not\(\.settings-discovery-dialog,\.team-observer\) \.settings-body > \*\{[^}]*max-width:900px/);
  assert.match(styles, /:root\[data-style="material-design"\] \.settings-dialog:not\(\.settings-discovery-dialog,\.team-observer\) details:not\(\.about-license-details\):not\(\.pm-logs-details\),\s*:root\[data-style="material-design"\] #inspector-session-space details\{[^}]*border-radius:12px/);
  assert.match(styles, /:root\[data-style="material-design"\] \.settings-dialog:not\(\.settings-discovery-dialog,\.team-observer\) details:not\(\.about-license-details\):not\(\.pm-logs-details\) > summary,\s*:root\[data-style="material-design"\] #inspector-session-space details > summary\{[^}]*display:flex[^}]*list-style:none/);
  assert.match(styles, /:root\[data-style="material-design"\] \.inspector-nav\{[^}]*display:flex;[^}]*flex-wrap:nowrap/);
  assert.match(styles, /#inspector-session-space \.actions button:not\(\.field-help-trigger\):not\(\.icon-button\):not\(\.list-fold-toggle\),\s*:root\[data-style="material-design"\] #inspector-session-space > details button:not\(\.field-help-trigger\):not\(\.icon-button\):not\(\.list-fold-toggle\)\{[^}]*min-height:32px/);
  assert.match(styles, /:root\[data-style="material-design"\] \.field-help-trigger\{[^}]*width:18px;\s*height:18px;/);
  assert.match(styles, /:root\[data-style="material-design"\] \.field-help-trigger::before\{[^}]*transform:translateY\(1px\)/);
  assert.match(styles, /:root\[data-style="material-design"\] :is\(#settings-dialog,#inspector,#workspace-lifecycle\) :is\(h1,h2,h3,h4,h5,h6,dt\):has\(> \.field-help-trigger\)\{[^}]*display:flex;[^}]*align-items:center/);
  assert.doesNotMatch(styles, /backdrop-filter:blur/);
  assert.match(styles, /\.msg-row\{[^}]*contain:layout style/);
  assert.match(styles, /\.settings-foot-feedback\{[^}]*flex:1 1 auto;min-width:0/);
  assert.doesNotMatch(theme, /\bselect\b[^\{]*\{[^}]*\bbackground:/, 'theme.css must use background-color on select to preserve custom chevron SVG');
  assert.match(styles, /\.field-help-heading\{[^}]*display:inline-flex;[^}]*align-items:center/);
  assert.match(html, /<details id="settings-compaction-fine-tune" class="settings-subadvanced">/);
});

test('audit removes redundant status suffixes and moves thinking guidance into help', () => {
  assert.doesNotMatch(html, /(?:检测结果|当前进程信息|当前会话已加载技能|内置提示)（只读）/);
  const thinking = read('views/model-thinking.mjs');
  assert.match(thinking, /el\('span', 'field-help-panel', thinkingHint\(policy\)\)/);
  assert.doesNotMatch(thinking, /推理强度（可选）/);
  assert.doesNotMatch(read('views/settings.mjs'), /输出词元预算（可选）/);
  assert.doesNotMatch(read('views/harness-settings.mjs'), /已锁定（含未保存草稿）/);
  assert.doesNotMatch(read('views/task-plan.mjs'), /'未启用'/);
});


test('inspector tabs show all categories and use scroll arrows only on overflow', () => {
  assert.doesNotMatch(html, /id="inspector-more"|inspector-extra-tabs/);
  assert.match(html, /id="inspector-nav-prev"[^>]*class="inspector-nav-scroll/);
  assert.match(html, /id="inspector-nav-next"[^>]*class="inspector-nav-scroll/);
  assert.match(html, /id="inspector-nav-prev"[^>]*aria-label="向左滚动工具标签"/);
  assert.match(html, /id="inspector-nav-next"[^>]*aria-label="向右滚动工具标签"/);
  const app = read('app.mjs');
  assert.doesNotMatch(app, /inspector-more|minPrimary|extra:true/);
  assert.match(app, /scrollPrev:\$\('inspector-nav-prev'\),scrollNext:\$\('inspector-nav-next'\)/);
  assert.match(styles, /\.inspector-nav\{[^}]*overflow-x:auto;overflow-y:hidden;scrollbar-width:none/);
  assert.match(styles, /\.inspector-nav>button\{[^}]*flex:1 0 auto;min-width:max-content/);
  assert.match(styles, /\.inspector-nav-scroll\[hidden\]\{display:none!important\}/);
});

test('workspace tree uses uniform aligned spacing per row', () => {
  assert.match(styles, /\.workbench-list>li\+li,\.workbench-directory-list>li\+li\{margin-top:4px\}/);
  assert.match(styles, /\.workbench-project-row\{[^}]*gap:2px;[^}]*min-height:32px;[^}]*padding:1px 2px;/);
  assert.match(styles, /\.workbench-project-row button\.workbench-project-toggle\{\s*flex:1 1 auto;[\s\S]*?min-height:30px;[\s\S]*?padding:4px 6px 4px 5px;/);
  assert.match(styles, /\.workbench-project-status:empty\{display:none\}/);
  assert.match(styles, /\[data-workspace-sessions\]\{margin-inline-start:14px;padding-inline-start:9px;[^}]*margin-top:3px;margin-bottom:6px\}/);
  assert.match(styles, /\[data-workspace-sessions\] li button\{[^}]*padding:5px 7px;/);
  assert.match(styles, /\[data-workspace-sessions\] li\.workbench-session-row::before\{[^}]*left:-9px;[^}]*width:7px/);
  assert.match(styles, /\[data-workspace-sessions\] li button\.workbench-session-open\{[^}]*display:flex;[^}]*gap:6px/);
  assert.match(styles, /\.workbench-session-time\{[^}]*font-size:11px;[^}]*white-space:nowrap/);
});

test('composer slash autocomplete popover and compact chrome proportions stay intact', () => {
  assert.match(html, /<div id="composer-slash-menu" class="composer-slash-menu" role="listbox" aria-label="斜杠指令补全" hidden><\/div>/);
  assert.match(styles, /\.composer-slash-menu\{[^}]*position:absolute;[^}]*bottom:calc\(100% \+ 6px\)/);
  assert.match(styles, /--topbar-h:42px/);
  assert.match(styles, /:root\[data-style="material-design"\] \.wf-tree-row\{[^}]*min-height:26px/);
  assert.match(styles, /:root\[data-style="material-design"\] \.composer-card\{[^}]*padding:8px 10px 6px 12px/);
});

test('light theme uses warm porcelain surfaces/ink, translucent glass tokens, and reduced-motion-safe animations', () => {
  const light = tokens(':root {');
  const rgb = hex => hex.slice(1).match(/../g).map(pair => parseInt(pair, 16));
  for (const key of ['canvas', 'paper', 'soft', 'text']) {
    const [r, g, b] = rgb(light[key]);
    assert.ok(r > b, `light --${key} (${light[key]}) should lean warm (R > B), not cold blue`);
  }
  assert.match(theme, /--glass-surface:/);
  assert.match(theme, /--shimmer-highlight:/);
  for (const kf of ['pa-popover-in', 'pa-popover-up', 'pa-dialog-in', 'pa-panel-reveal', 'pa-stream-shimmer', 'pa-approval-beacon']) {
    assert.ok(styles.includes(`@keyframes ${kf}{`), `missing @keyframes ${kf}`);
  }
  assert.match(styles, /\.workbench-branch-note\[data-loading="true"\]::before/);
  assert.match(styles, /@media\(prefers-reduced-motion:reduce\)\{[\s\S]*?\.workbench-approval-dot:not\(\[hidden\]\)[\s\S]*?animation:none/);
});

test('WebUI audit fixes eliminate undefined CSS tokens, pseudo-element collisions, dark contrast bugs, and CSS glyphs', () => {
  assert.doesNotMatch(styles, /var\(--(?:mono|code-fg|warn-text)\b/);
  assert.match(styles, /\.term-viewport\{[^}]*color:var\(--terminal-fg\)/);
  assert.match(styles, /\.term-viewport\{[^}]*font-family:var\(--font-terminal\)/);
  assert.match(html, /id="inspector-space-terminal"[^>]*>终端<\/button>/);
  assert.doesNotMatch(html, /应急终端|账号权限边界|不是工作区沙箱/);
  const rpcSource = readFileSync(new URL('../../static/rpc.mjs', import.meta.url), 'utf8');
  assert.doesNotMatch(rpcSource, /应急终端|账号权限边界|不是工作区沙箱/);
  assert.match(styles, /#inspector:has\([^{]*#inspector-terminal-space:not\(\[hidden\]\)/);
  assert.doesNotMatch(styles, /\.term-viewport \.xterm-screen\{width:100%!important\}/);
  assert.match(styles, /\.blackboard-editor\{[^}]*font-family:var\(--font-mono\)/);
  assert.match(html, /<details id="live-reasoning" class="message-reasoning" hidden><summary><span class="live-reasoning-dot" aria-hidden="true"><\/span><span class="live-reasoning-label">思考中<\/span><span id="preview-reasoning-summary" class="live-reasoning-summary" aria-hidden="true" hidden><\/span><\/summary>/);
  assert.doesNotMatch(styles, /#live-reasoning:not\(\[hidden\]\)\s*>\s*summary::before/);
  assert.match(styles, /@keyframes pa-popover-up\{\s*from\{opacity:0;translate:0 5px;scale:\.985\}/);
  assert.match(styles, /\.window-control-btn\.window-close-btn:hover:not\(:disabled\)[^{]*\{[^}]*color:var\(--on-accent\)/);
  assert.match(styles, /\.settings-team-member button\.team-member-observe\[aria-current="page"\]\{[^}]*color:var\(--on-fill\)/);
  assert.match(styles, /\.pending-approval-dock\{[^}]*background:linear-gradient\(180deg,var\(--card-bg\) 0%,var\(--tray-bg\) 100%\)/);
  assert.doesNotMatch(styles, /[●↳]/);
  assert.match(styles, /\.approval-actions button\[data-submitting=true\]::before,[\s\S]*?\.wf-new-submit\.is-busy \.wf-new-glyph\{\s*animation:none/);
});

test('deep WebUI screening fixes protect field-help triggers, active/hover specificity, and borderless code editor', () => {
  assert.match(styles, /\.settings-thinking-mapping button:not\(\.field-help-trigger\):not\(\.settings-thinking-add-toggle\)/);
  assert.match(styles, /:root\[data-style="material-design"\] button\.field-help-trigger\{[^}]*width:18px;\s*height:18px;[^}]*padding:0;\s*color:transparent;\s*font-size:0;/);
  assert.match(styles, /:root\[data-style="material-design"\] button\.field-help-trigger:hover:not\(:disabled\)[\s\S]*?color:transparent;\s*font-size:0;/);
  assert.match(styles, /\.field-help-panel\{[^}]*font-weight:400;/);
  assert.match(styles, /:root\[data-style="material-design"\] button\.session-attention\{[^}]*min-height:26px;[^}]*background:var\(--warn-bg\);/);
  assert.match(styles, /:root\[data-style="material-design"\] \.tool-raw-toggle\{[^}]*min-height:22px;/);
  assert.match(styles, /:root\[data-style="material-design"\] button\.tool-raw-toggle:hover:not\(:disabled\)/);
  assert.match(styles, /:root\[data-style="material-design"\] \.history-gap-action,[\s\S]*?min-height:26px;/);
  assert.match(styles, /:root\[data-style="material-design"\] button\.wf-tree-row\.is-selected:hover:not\(:disabled\)/);
  assert.match(html, /id="inspector-space-switch" class="inspector-nav" role="tablist"/);
  assert.match(styles, /\.inspector-nav>button\{[^}]*border:1px solid transparent;/);
  assert.ok(styles.includes('.section-heading button:where(:not([role="tab"]))'));
  assert.match(styles, /:root\[data-style="material-design"\] \.settings-head \.icon-button\{[^}]*width:32px;\s*height:32px;/);
  assert.doesNotMatch(styles, /:root\[data-style="material-design"\] :is\(input:not\(\[type=checkbox\]\):not\(\[type=radio\]\),textarea,select\)/);
  assert.doesNotMatch(styles, /:is\(\.cards>li,[^)]*#preview-box\)/);
  assert.match(styles, /:root\[data-style="material-design"\] \.wf-editor-wrap textarea:focus,[\s\S]*?border:0;\s*box-shadow:none;/);
  assert.match(styles, /:root\[data-style="material-design"\] \.composer-footer \.run-actions-menu \.run-action-resume:hover:not\(:disabled\)\{background:var\(--fill-hover\)/);
  assert.match(styles, /:root\[data-style="material-design"\] \.composer-footer \.run-actions-menu \.run-action-danger:hover:not\(:disabled\)/);
  assert.doesNotMatch(styles, /animation:(?:pa-dialog-in|pa-panel-reveal|approval-dock-in)[^;]*\bboth\b/);
  assert.match(styles, /animation:pa-dialog-in \.18s var\(--ease\) backwards;/);
});

test('unified 3-column header reclaims topbar height, About panel ships logo/license, and light theme stays warm-white', () => {
  // 1. #app-topbar sits inside #session-sidebar (no separate full-width topbar above .workspace)
  const sidebarOpen = html.indexOf('<aside id="session-sidebar"');
  const topbarPos = html.indexOf('id="app-topbar"');
  const workspacePos = html.indexOf('<div class="workspace">');
  assert.ok(workspacePos > 0 && sidebarOpen > workspacePos && topbarPos > sidebarOpen,
    '#app-topbar must sit inside #session-sidebar so the chat & inspector columns reach y=0');
  assert.match(styles, /\.workspace\{\s*height:100vh;\s*height:100dvh;/);
  assert.match(styles, /html\[data-desktop-shell="true"\] \.workspace:has\(> #inspector\[hidden\]\) \.chat-header/);
  assert.match(styles, /:root\[data-style="material-design"\] #session-sidebar\{[^}]*overflow-x:hidden;\s*overflow-y:auto;/);
  assert.match(styles, /:root\[data-style="material-design"\] #inspector\{[^}]*overflow-x:hidden;\s*overflow-y:auto;/);

  // 2. Settings About panel has PA SVG logo, MIT License, and moved environment items
  const aboutPanel = html.match(/<section id="settings-panel-about"[\s\S]*?<\/section>/)?.[0] ?? '';
  assert.match(aboutPanel, /<img class="brand-mark about-logo" src="\/static\/icon\.svg"/);
  assert.match(aboutPanel, /MIT License/);
  const repository = aboutPanel.match(/<a class="about-repository"[^>]+>/)?.[0] ?? '';
  assert.ok(repository.includes('href="https://github.com/chrindex-lanyan/progressive_agent"'));
  assert.match(repository, /target="_blank"/);
  assert.match(repository, /rel="noopener noreferrer"/);
  assert.match(aboutPanel, /Permission is hereby granted, free of charge/);
  for (const id of ['settings-about-version', 'settings-about-shell', 'about-copy']) {
    assert.ok(aboutPanel.includes(`id="${id}"`), `about panel should include #${id}`);
  }
  const sysPanel = html.match(/<section id="settings-panel-system"[\s\S]*?<\/section>/)?.[0] ?? '';
  assert.ok(sysPanel.includes('id="settings-system-source"') && sysPanel.includes('id="settings-system-capabilities"'));
  for (const id of ['settings-system-ingress', 'settings-system-max-clients', 'settings-system-version']) {
    assert.ok(sysPanel.includes('id="'+id+'"'));
    assert.ok(!aboutPanel.includes('id="'+id+'"'));
  }

  // 3. Light theme stays crisp warm-white (gentle R > B warmth without yellow cast)
  const light = tokens(':root {');
  const rgb = hex => hex.slice(1).match(/../g).map(pair => parseInt(pair, 16));
  for (const key of ['paper', 'rail-bg', 'soft', 'canvas']) {
    const [r, g, b] = rgb(light[key]);
    assert.ok(r > b && (r - b) <= 6, `--${key} (${light[key]}) should stay crisp warm-white (1 <= R-B <= 6)`);
    assert.ok(r >= 240 && g >= 240 && b >= 238, `--${key} (${light[key]}) should be bright warm-white`);
  }
});

test('cross-engine CSS normalizes search inputs, unified scrollbars, and vertical-only scroll panes across Firefox/Chromium/WebKitGTK', () => {
  assert.match(styles, /input\[type="search"\]\{-webkit-appearance:none;appearance:none\}/);
  assert.match(styles, /input\[type="search"\]::-webkit-search-decoration\{display:none\}/);
  assert.match(styles, /\.conversation-scroll\{[^}]*overflow-x:hidden;overflow-y:auto;/);
  assert.match(styles, /:root\[data-style="material-design"\] \.wf-tree\{[^}]*overflow-x:hidden;\s*overflow-y:auto;/);
  assert.match(styles, /\.composer-slash-menu\{[^}]*overflow-x:hidden;\s*overflow-y:auto;/);
  assert.match(styles, /:root\[data-style="material-design"\] \.composer-picker-menu\{[^}]*overflow-x:hidden;\s*overflow-y:auto;/);
  assert.match(styles, /\.pending-approval-dock\{[^}]*overflow-x:hidden;overflow-y:auto;/);
  for (const sel of ['.wf-tree', '.wf-viewer-body', '.wf-editor-input', '.xterm-viewport', '.pending-approval-dock', '.composer-slash-menu', '.composer-picker-menu', '.about-license-text']) {
    assert.ok(styles.includes(sel) && styles.split('::-webkit-scrollbar').some(chunk => chunk.includes(sel)),
      `${sel} should share WebKitGTK thin scrollbar styling`);
  }
  assert.match(styles, /\.about-license-details summary\{[^}]*-webkit-user-select:none;\s*user-select:none;/);
});

test('WebKitGTK font sharpness, list clipping guards, and bundled font notices stay intact', () => {
  // Bundled HarmonyOS Sans SC & Noto Sans Mono @font-face declarations + license notices in About panel.
  assert.match(styles, /@font-face\{font-family:"PA HarmonyOS Sans SC";src:url\("\/static\/fonts\/HarmonyOS_Sans_SC_Regular\.ttf"\)/);
  assert.match(styles, /@font-face\{font-family:"PA HarmonyOS Sans SC";src:url\("\/static\/fonts\/HarmonyOS_Sans_SC_Medium\.ttf"\)/);
  assert.match(styles, /@font-face\{font-family:"PA HarmonyOS Sans SC";src:url\("\/static\/fonts\/HarmonyOS_Sans_SC_Bold\.ttf"\)/);
  assert.match(styles, /@font-face\{font-family:"PA Noto Sans Mono";src:url\("\/static\/fonts\/NotoSansMono-Regular\.ttf"\)/);
  assert.match(styles, /@font-face\{font-family:"PA Noto Sans Mono";src:url\("\/static\/fonts\/NotoSansMono-Bold\.ttf"\)/);
  assert.match(styles, /--font-sans:"PA HarmonyOS Sans SC",/);
  assert.match(styles, /--font-mono:"PA Noto Sans Mono",/);
  assert.match(html, /HarmonyOS Sans SC/);
  assert.match(html, /HarmonyOS Sans Fonts License Agreement/);
  assert.match(html, /Noto Sans Mono/);
  assert.match(html, /Copyright 2015 Google Inc\. All Rights Reserved\./);
  assert.match(html, /SIL OPEN FONT LICENSE Version 1\.1/);

  // Integer prose metrics and opaque scroll surface so WebKitGTK/Skia keeps crisp strokes.
  assert.match(styles, /\.conversation-scroll\{[^}]*background:var\(--paper\);/);
  assert.match(styles, /\.msg-row\.msg-assistant\{[^}]*background:var\(--paper\);[^}]*font-size:var\(--text-body\);[^}]*line-height:24px;/);
  assert.match(styles, /\.message-text\{[^}]*font-family:inherit;font-size:inherit;line-height:inherit;/);
  assert.match(styles, /\.markdown\{line-height:inherit;color:var\(--text\)\}/);
  assert.match(theme, /option,\s*optgroup\s*\{\s*background-color:\s*var\(--field-bg\);\s*color:\s*var\(--text\);\s*\}/);

  // List items & badges keep descender headroom, disclosure chevrons stay visible, and footer menus stay unpolluted.
  assert.match(styles, /\.wf-tree-name\{[^}]*line-height:1\.45;\s*padding-block:1px;[^}]*text-overflow:ellipsis;/);
  assert.match(styles, /\.wf-viewer-title-row \.badge\{[^}]*flex:none;\s*white-space:nowrap[;}]/);
  assert.match(styles, /\.settings-provider-rail-item\{[^}]*text-overflow:ellipsis/);
  assert.match(styles, /\.settings-compaction-range::-webkit-slider-runnable-track\{[^}]*height:24px;/);
  assert.match(styles, /\.composer-thinking-range::-webkit-slider-thumb\{[^}]*margin-top:4px;/);
  assert.match(styles, /\.composer-footer button:not\(\.composer-picker-option\):not\(\.run-action\)\{/);
  assert.match(styles, /\.tool-artifact-summary::after\{/);
  assert.match(styles, /\.team-observer-drawer > summary::after\{/);
  assert.match(styles, /\.settings-dialog:not\(\.settings-discovery-dialog,\.team-observer\) details:not\(\.about-license-details\):not\(\.pm-logs-details\)[,\s{]/);
  assert.match(styles, /:root\[data-style="material-design"\] \.subagent-session-page \.team-observer-head\{[^}]*height:auto;[^}]*min-height:var\(--topbar-h\);/);
});
