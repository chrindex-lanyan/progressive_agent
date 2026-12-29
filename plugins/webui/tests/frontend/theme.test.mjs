import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
import test from 'node:test';
import vm from 'node:vm';

const asset = name => readFileSync(new URL(`../../static/${name}`, import.meta.url), 'utf8');
const bootstrap = asset('theme.js');
const key = 'progressive-agent.theme';

function page(saved, blocked = false) {
  const dataset = {};
  const listeners = {};
  const select = {value: '', addEventListener: (name, fn) => { listeners[name] = fn; }};
  const toggle = {textContent: '', title: '', attrs: {}, handlers: {},
    setAttribute(name, value) { this.attrs[name] = value; },
    addEventListener(name, fn) { this.handlers[name] = fn; }};
  const document = {
    documentElement: {dataset},
    getElementById: id => id === 'theme-preference' ? select : id === 'theme-toggle' ? toggle : null,
    addEventListener: (name, fn) => { listeners[name] = fn; },
  };
  const window = {
    get localStorage() {
      if (blocked) throw new Error('storage blocked');
      return {
        getItem: name => { assert.equal(name, key); return saved; },
        setItem: (name, value) => { assert.equal(name, key); saved = value; },
      };
    },
    addEventListener: (name, fn) => { listeners[name] = fn; },
  };
  vm.runInNewContext(bootstrap, {document, window});
  return {dataset, select, toggle, listeners, saved: () => saved};
}

test('same-origin parser-blocking bootstrap and styles precede the app', () => {
  const head = asset('index.html').split('</head>')[0];
  assert.match(head, /<script src="\/static\/theme\.js"><\/script><link rel="stylesheet" href="\/static\/styles\.css"><link rel="stylesheet" href="\/static\/theme\.css"><link rel="stylesheet" href="\/static\/turn-changes\.css"><link rel="stylesheet" href="\/static\/changes\.css"><script type="module" src="\/static\/app\.mjs">/);
});

test('desktop, tray and WebUI use the same PA artwork', () => {
  const desktop = name => readFileSync(new URL('../../../../desktop/src-tauri/icons/' + name, import.meta.url));
  const svg = asset('icon.svg');
  assert.equal(desktop('icon.svg').toString('utf8'), svg);
  assert.match(svg, /<title id="pa-icon-title">PA — Progressive Agent<\/title>/);
  const png = desktop('128x128.png');
  assert.ok(svg.includes('data:image/png;base64,' + png.toString('base64')));
  const ico = desktop('icon.ico');
  assert.ok(ico.includes(png), 'Windows launcher uses the same 128px PNG');
  assert.ok(ico.includes(desktop('32x32.png')), 'Windows and tray share the 32px PNG');
});

test('favicon, login and topbar share the same SVG brand mark with zero hardcoded hex in styles.css', () => {
  const html = asset('index.html');
  const head = html.split('</head>')[0];
  const styles = asset('styles.css');
  const theme = asset('theme.css');
  assert.match(head, /<\/title><link rel="icon" type="image\/svg\+xml" href="\/static\/icon\.svg"><script src="\/static\/theme\.js"><\/script>/);
  assert.match(html, /<img class="brand-mark" src="\/static\/icon\.svg" alt="" aria-hidden="true" width="42" height="42">/);
  assert.match(html, /<img class="brand-mark small" src="\/static\/icon\.svg" alt="" aria-hidden="true" width="26" height="26">/);
  assert.doesNotMatch(html, /class="brand-mark[^"]*"[^>]*>\s*P/);
  assert.match(styles, /\.brand-mark\{display:block;flex:none;width:42px;height:42px;object-fit:contain\}/);
  assert.match(styles, /\.brand-mark\.small\{width:26px;height:26px\}/);
  assert.doesNotMatch(styles + theme, /--brand-(?:gradient|accent)|\.brand-mark::(?:before|after)/);
  assert.match(styles, /\.inspector-nav\{display:flex;flex:1 1 auto;flex-wrap:nowrap;[\s\S]*?overflow-x:auto/);
  assert.match(styles, /\.inspector-nav>button\{flex:1 0 auto;min-width:max-content;/);
  assert.match(styles, /\.inspector-nav-scroll\{[^}]*width:24px;min-width:24px/);
  assert.match(styles, /@media\(max-width:700px\)\{[\s\S]*?\.inspector-nav button,\.inspector-nav-scroll\{min-height:36px\}/);
  assert.match(styles, /\.settings-panel>h3,\.settings-panel>section:not\(\.settings-default\):not\(\.settings-detected\)>h3\{font-size:16px;/);
  assert.match(styles, /#settings-panel-global>section\{margin-block-start:22px;padding-block-start:16px;border-top:1px solid var\(--line-soft\)\}/);
  assert.doesNotMatch(styles, /\.settings-panel>section:not\(:first-child\)/);
  assert.doesNotMatch(styles, /#[0-9a-fA-F]{3,8}\b/, 'styles.css must rely on theme.css tokens, never hardcoded hex');
  assert.doesNotMatch(theme, /--shadow-xs/, 'theme.css must not define redundant --shadow-xs');
  assert.doesNotMatch(theme + styles, /inspector-extra-tabs|data-unified/, 'removed tab overflow grouping must not remain in selectors');
});

test('workspace files and session tools use the same inspector navigation styles', () => {
  const html = asset('index.html');
  for (const id of ['inspector-nav','changes-switch']) {
    assert.ok(html.includes('<nav id="'+id+'" class="inspector-nav"'));
  }
  assert.doesNotMatch(asset('changes.css'), /#changes-switch\s+button/);
});

test('reads dark before DOM ready, synchronizes the settings control, and persists changes', () => {
  const {dataset, select, listeners, saved} = page('dark');
  assert.equal(dataset.theme, 'dark');
  listeners.DOMContentLoaded();
  assert.equal(select.value, 'dark');
  select.value = 'light';
  listeners.change();
  assert.equal(dataset.theme, 'light');
  assert.equal(saved(), 'light');
  listeners.storage({key, newValue: 'dark'});
  assert.equal(dataset.theme, 'dark');
  assert.equal(select.value, 'dark');
  listeners.storage({key: null, newValue: null});
  assert.equal(dataset.theme, 'light');
});

test('defaults to light for missing, invalid or inaccessible preferences; switching still works without storage', () => {
  for (const [stored, blocked] of [[null, false], ['invalid', false], ['dark', true]]) {
    const {dataset, select, listeners} = page(stored, blocked);
    assert.equal(dataset.theme, 'light');
    listeners.DOMContentLoaded();
    select.value = 'dark';
    listeners.change();
    assert.equal(dataset.theme, 'dark');
  }
});

test('UI boot hint hides login before paint with a 1500ms failsafe and clears through __paAuthBoot', () => {
  const bootKey = 'progressive-agent.ui-boot-hint';
  let storedBoot = '1';
  const dataset = {};
  const timers = new Map();
  let nextId = 1;
  const document = {
    documentElement: {dataset},
    getElementById: () => null,
    addEventListener: () => {},
  };
  const window = {
    localStorage: {getItem: () => null, setItem: () => {}},
    sessionStorage: {
      getItem: name => name === bootKey ? storedBoot : null,
      setItem: (name, value) => { if (name === bootKey) storedBoot = value; },
      removeItem: name => { if (name === bootKey) storedBoot = null; },
    },
    addEventListener: () => {},
  };
  const setTimeout = (fn, ms) => { const id = nextId++; timers.set(id, {fn, ms}); return id; };
  const clearTimeout = id => { timers.delete(id); };
  vm.runInNewContext(bootstrap, {document, window, setTimeout, clearTimeout});
  assert.equal(dataset.authBoot, 'pending');
  assert.equal([...timers.values()][0]?.ms, 1500);
  window.__paAuthBoot.done();
  assert.equal(dataset.authBoot, undefined);
  assert.equal(timers.size, 0);
  assert.equal(storedBoot, '1');
  window.__paAuthBoot.clear();
  assert.equal(storedBoot, null);
  window.__paAuthBoot.mark();
  assert.equal(storedBoot, '1');

  // Re-run to verify the 1500ms failsafe removes data-auth-boot even if app.mjs never loads.
  const fallbackDataset = {};
  timers.clear();
  vm.runInNewContext(bootstrap, {
    document: {documentElement: {dataset: fallbackDataset}, getElementById: () => null, addEventListener: () => {}},
    window, setTimeout, clearTimeout,
  });
  assert.equal(fallbackDataset.authBoot, 'pending');
  [...timers.values()][0].fn();
  assert.equal(fallbackDataset.authBoot, undefined);
});

test('interactive theme switching sets transient data-theme-switching and clears after animation frames', () => {
  const dataset = {};
  const listeners = {};
  const frames = [];
  const timers = new Map();
  let nextId = 1;
  const select = {value: '', addEventListener: (name, fn) => { listeners[name] = fn; }};
  const document = {
    documentElement: {dataset},
    getElementById: id => id === 'theme-preference' ? select : null,
    addEventListener: (name, fn) => { listeners[name] = fn; },
  };
  const window = {
    localStorage: {getItem: () => 'light', setItem: () => {}},
    addEventListener: (name, fn) => { listeners[name] = fn; },
  };
  vm.runInNewContext(bootstrap, {
    document, window,
    requestAnimationFrame: fn => { frames.push(fn); return frames.length; },
    setTimeout: (fn, ms) => { const id = nextId++; timers.set(id, {fn, ms}); return id; },
    clearTimeout: id => { timers.delete(id); },
  });
  assert.equal(dataset.theme, 'light');
  assert.equal(dataset.themeSwitching, undefined);
  listeners.DOMContentLoaded();
  select.value = 'dark';
  listeners.change();
  assert.equal(dataset.theme, 'dark');
  assert.equal(dataset.themeSwitching, '1');
  assert.equal(frames.length, 1);
  frames.shift()();
  assert.equal(dataset.themeSwitching, '1');
  assert.equal(frames.length, 1);
  frames.shift()();
  assert.equal(dataset.themeSwitching, undefined);
  assert.equal(timers.size, 0);
});

test('sidebar footer theme toggle switches directly and stays in sync with settings', () => {
  const html = asset('index.html');
  const menu = html.indexOf('id="app-menu-root"');
  const toggleIndex = html.indexOf('id="theme-toggle"');
  assert.ok(menu > 0 && toggleIndex > menu, 'theme toggle sits to the right of the settings menu button');
  assert.match(html, /<button id="theme-toggle"[\s\S]*?class="ui-icon theme-icon-moon"[\s\S]*?class="ui-icon theme-icon-sun"[\s\S]*?<\/button>/);
  const styles = asset('styles.css');
  assert.match(styles, /\.sidebar-footer #theme-toggle\{[^}]*width:30px;height:30px;min-height:30px;/);
  assert.match(styles, /\.theme-toggle \.theme-icon-sun\{display:none\}/);
  assert.match(styles, /:root\[data-theme="dark"\] \.theme-toggle \.theme-icon-sun\{display:inline-block\}/);
  assert.match(styles, /:root\[data-theme="dark"\] \.theme-toggle \.theme-icon-moon\{display:none\}/);
  assert.match(styles, /\.sidebar-footer \.connection\{[^}]*flex:0 1 auto\}/);
  assert.match(styles, /:root\[data-style="material-design"\] \.sidebar-footer #theme-toggle,/);
  const {dataset, select, toggle, listeners, saved} = page('light');
  listeners.DOMContentLoaded();
  assert.equal(toggle.attrs['aria-pressed'], 'false');
  assert.equal(toggle.attrs['aria-label'], '切换到深色主题');
  toggle.handlers.click();
  assert.equal(dataset.theme, 'dark');
  assert.equal(select.value, 'dark');
  assert.equal(toggle.attrs['aria-pressed'], 'true');
  assert.equal(toggle.attrs['aria-label'], '切换到浅色主题');
  assert.equal(saved(), 'dark');
  toggle.handlers.click();
  assert.equal(dataset.theme, 'light');
  assert.equal(select.value, 'light');
  assert.equal(saved(), 'light');
});
