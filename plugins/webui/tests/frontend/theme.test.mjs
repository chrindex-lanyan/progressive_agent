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

test('same-origin parser-blocking bootstrap and both styles precede the app', () => {
  const head = asset('index.html').split('</head>')[0];
  assert.match(head, /<script src="\/static\/theme\.js"><\/script><link rel="stylesheet" href="\/static\/styles\.css"><link rel="stylesheet" href="\/static\/theme\.css"><script type="module" src="\/static\/app\.mjs">/);
});

test('brand mark uses PA monogram, shared SVG favicon and zero hardcoded hex in styles.css', () => {
  const html = asset('index.html');
  const head = html.split('</head>')[0];
  const styles = asset('styles.css');
  const theme = asset('theme.css');
  const icon = asset('icon.svg');
  assert.match(head, /<\/title><link rel="icon" type="image\/svg\+xml" href="\/static\/icon\.svg"><script src="\/static\/theme\.js"><\/script>/);
  assert.match(icon, /<title id="pa-icon-title">PA — Progressive Agent<\/title>/);
  assert.match(icon, /<path d="M94 418 C176 464 330 466 414 410"/);
  assert.match(icon, /<path d="M104 365 V147 H188 C238 147 270 180 270 222 C270 264 238 296 188 296 H104"/);
  assert.equal(readFileSync(new URL('../../../../desktop/src-tauri/icons/icon.svg', import.meta.url), 'utf8'), icon);
  assert.match(html, /<div class="brand-mark" aria-hidden="true">PA<\/div>/);
  assert.match(html, /<span class="brand-mark small" aria-hidden="true">PA<\/span>/);
  assert.doesNotMatch(html, /class="brand-mark[^"]*"[^>]*>P</);
  assert.match(styles, /\.brand-mark\{[^}]*width:42px;height:42px;[^}]*font-size:16px;/);
  assert.match(styles, /\.brand-mark\.small\{width:26px;height:26px;border-radius:7px;font-size:11\.5px;box-shadow:none\}/);
  assert.match(styles, /:root\[data-style="material-design"\] \.brand-mark::after\{[^}]*background:var\(--brand-accent\)/);
  assert.match(styles, /\.inspector-nav\[data-unified="true"\]\{display:grid;grid-template-columns:repeat\(auto-fit,minmax\(86px,1fr\)\)/);
  assert.match(styles, /\.inspector-nav\[data-unified="true"\] button\{min-width:0;min-height:30px;padding:6px 4px;font-size:12px;white-space:nowrap;/);
  assert.match(styles, /\.inspector-nav\[data-unified="true"\] \.inspector-extra-tabs\{display:contents\}/);
  assert.match(styles, /\.inspector-extra-tabs button\{min-width:0;min-height:28px;padding:4px;font-size:var\(--text-xs\);white-space:nowrap;/);
  assert.match(styles, /@media\(max-width:700px\)\{[\s\S]*?\.inspector-nav button,\.inspector-nav\[data-unified="true"\] button\{min-height:36px\}/);
  assert.match(styles, /\.settings-panel>h3,\.settings-panel>section:not\(\.settings-default\):not\(\.settings-detected\)>h3\{font-size:16px;/);
  assert.match(styles, /#settings-panel-global>section\{margin-block-start:22px;padding-block-start:16px;border-top:1px solid var\(--line-soft\)\}/);
  assert.doesNotMatch(styles, /\.settings-panel>section:not\(:first-child\)/);
  assert.doesNotMatch(styles, /#[0-9a-fA-F]{3,8}\b/, 'styles.css must rely on theme.css tokens, never hardcoded hex');
  assert.doesNotMatch(theme, /--shadow-xs/, 'theme.css must not define redundant --shadow-xs');
  assert.doesNotMatch(theme, /\.inspector-nav\[data-unified="true"\]\s+button\[aria-selected="true"\]/, 'unified active rule must not duplicate .inspector-nav active rule');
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
  assert.match(asset('styles.css'), /\.sidebar-footer #theme-toggle\{[^}]*width:34px;height:34px;min-height:34px;[^}]*font-size:19px;/);
  assert.match(asset('styles.css'), /:root\[data-style="material-design"\] \.sidebar-footer #theme-toggle,/);
  const {dataset, select, toggle, listeners, saved} = page('light');
  listeners.DOMContentLoaded();
  assert.equal(toggle.textContent, '☾');
  assert.equal(toggle.attrs['aria-label'], '切换到深色主题');
  toggle.handlers.click();
  assert.equal(dataset.theme, 'dark');
  assert.equal(select.value, 'dark');
  assert.equal(toggle.textContent, '☀');
  assert.equal(toggle.attrs['aria-label'], '切换到浅色主题');
  assert.equal(saved(), 'dark');
  toggle.handlers.click();
  assert.equal(dataset.theme, 'light');
  assert.equal(select.value, 'light');
  assert.equal(saved(), 'light');
});
