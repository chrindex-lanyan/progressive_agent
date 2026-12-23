// Executable WebUI boundary tests (static + one transport check).
//
// Scope: the WebUI is an ingress/display client. Business data and
// credentials belong to the Rust Core; the browser may only authenticate
// through the plugin's /api endpoints and make business calls through the
// single /rpc JSON-RPC channel. No browser persistence and no direct file or
// business-data access is allowed in production static modules.
import test from 'node:test';
import assert from 'node:assert/strict';
import {readdirSync, readFileSync} from 'node:fs';
import path from 'node:path';
import {fileURLToPath} from 'node:url';

import {createRpc} from '../../static/rpc.mjs';

const HERE = path.dirname(fileURLToPath(import.meta.url));
const PLUGIN_ROOT = path.resolve(HERE, '../..');
const STATIC = path.join(PLUGIN_ROOT, 'static');

function walk(dir) {
  const result = [];
  for (const entry of readdirSync(dir, {withFileTypes: true})) {
    const full = path.join(dir, entry.name);
    // Third-party vendored libraries live under static/vendor/ and are governed
    // by strict same-origin CSP rather than first-party module rules.
    if (entry.isDirectory()) {
      if (path.relative(STATIC, full) === 'vendor') continue;
      result.push(...walk(full));
    } else if (entry.name.endsWith('.mjs')) {
      result.push(full);
    }
  }
  return result;
}

const MODULES = walk(STATIC).map(file => ({
  file,
  name: path.relative(STATIC, file).split(path.sep).join('/'),
  source: readFileSync(file, 'utf8'),
}));
const BY_NAME = new Map(MODULES.map(module => [module.name, module]));

function module(name) {
  const found = BY_NAME.get(name);
  assert.ok(found, 'missing production module ' + name);
  return found;
}

const FORBIDDEN_STATIC_PATTERNS = [
  [/\blocalStorage\b/, 'localStorage'],
  [/\bsessionStorage\b/, 'sessionStorage'],
  [/\bindexedDB\b/, 'indexedDB'],
  [/\bdocument\s*\.\s*cookie\b/, 'document.cookie'],
  [/\bwindow\s*\.\s*name\b/, 'window.name'],
  [/\bnavigator\s*\.\s*(?:storage|serviceWorker)\b/, 'navigator storage/serviceWorker'],
  [/\bcaches\s*\./, 'CacheStorage'],
  [/\bnode:fs\b/, 'node:fs'],
  [/require\s*\(\s*['"](?:node:)?fs['"]\s*\)/, 'require("fs")'],
  [/from\s+['"](?:node:)?fs['"]/, 'import fs'],
  [/\b(?:writeFile|writeFileSync|appendFile|appendFileSync|createWriteStream|openSync|readFile|readFileSync|createReadStream|truncateSync|rmSync|unlinkSync|renameSync|mkdirSync)\b/, 'filesystem API'],
  [/fetch\s*\(\s*['"`](?:file:|[^'"`]*(?:provider-catalog\.json|harness-settings\.json|ingress-settings\.json|events\.jsonl|provider-keys|\.sqlite))/, 'direct data URL'],
];

test('static modules cannot access local data except the bounded workbench tab draft adapter', () => {
  for (const {name, source} of MODULES) {
    for (const [pattern, label] of FORBIDDEN_STATIC_PATTERNS) {
      const checked=name==='workbench.mjs'&&label==='sessionStorage'
        ?source.replace(/sessionStorage\.(?:getItem\(key\)|setItem\(key,value\)|removeItem\(key\))/g,'<tab-draft-adapter>')
        :source;
      assert.doesNotMatch(checked, pattern, name + ' must not use ' + label);
    }
  }
});

test('the static scanner detects synthetic storage and file access', () => {
  const samples = [
    'localStorage.setItem("k", "v")',
    'window.sessionStorage.getItem("k")',
    'indexedDB.open("db")',
    'document.cookie = "k=v"',
    'window.name = "state"',
    'navigator.serviceWorker.register("/sw.js")',
    'caches.open("v1")',
    "import fs from 'node:fs';",
    'fs.writeFileSync("/tmp/x", "y")',
  ];
  for (const sample of samples) {
    assert.ok(FORBIDDEN_STATIC_PATTERNS.some(([pattern]) => pattern.test(sample)),
      'scanner must reject: ' + sample);
  }
});

test('only rpc.mjs may touch fetch/WebSocket; auth uses /api and business uses /rpc', () => {
  const rpc = module('rpc.mjs');
  const requestTargets = [...rpc.source.matchAll(/request\(\s*['"]([^'"]+)['"]/g)]
    .map(match => match[1]);
  assert.deepEqual(
    [...new Set(requestTargets)].sort(),
    ['/api/login', '/api/logout', '/rpc'],
    'rpc.mjs must wrap authentication and worker/host RPC',
  );

  assert.match(rpc.source,/fetcher\('\/version'/,'version capability is a single read-only endpoint');
  for (const {name, source} of MODULES) {
    if (name === 'rpc.mjs') continue;
    assert.doesNotMatch(source, /\b(?:fetch|XMLHttpRequest|sendBeacon|EventSource|importScripts)\s*\(/,
      name + ' must not call a network primitive directly');
    assert.doesNotMatch(source, /\b(?:globalThis|window)\s*\.\s*fetch\b/,
      name + ' must not reference a raw fetch implementation');
    if (name !== 'events.mjs') {
      assert.doesNotMatch(source, /\bWebSocket\b/, name + ' must not open an unmanaged socket');
    }
  }

  const events = module('events.mjs');
  assert.match(events.source, /\/ws\b/, 'the only socket must be the plugin /ws channel');
  assert.match(events.source, /WebSocketClass/, 'the socket must be injected, not hard-coded');
});

test('runtime transport sends auth to /api and every business call to /rpc', async () => {
  const seen = [];
  const transport = async (url, init) => {
    seen.push(url);
    if (url === '/rpc') {
      const body = JSON.parse(init.body);
      return {ok: true, json: async () => ({jsonrpc: '2.0', id: body.id, result: {ok: true}})};
    }
    return {ok: true, json: async () => ({ok: true})};
  };
  const rpc = createRpc(transport);
  await rpc.login('one-time-token');
  await rpc.logout();
  await rpc.call('session.list', {});
  assert.deepEqual(seen, ['/api/login', '/api/logout', '/rpc']);
});

test('logout accepts a real empty 204; login and business RPC still require JSON', async () => {
  const rpc = createRpc(async () => new Response(null, {status: 204}));
  assert.equal(await rpc.logout(), null);
  await assert.rejects(rpc.login('test-token'), SyntaxError);
  await assert.rejects(rpc.call('session.list'), SyntaxError);
  const denied = createRpc(async () => new Response(null, {status: 401}));
  await assert.rejects(denied.logout(), error => error.status === 401);
});

// Ingress is covered at the RPC boundary in ingress.test.mjs (both mutations,
// exact revision tokens and no write without a revision), not by its call syntax.
test('provider and harness save/reset assign expected_revision before dispatch', () => {
  const families = [
    ['views/settings.mjs', ['provider.settings.save', 'provider.settings.reset']],
    ['views/harness-settings.mjs', ['harness.settings.save', 'harness.settings.reset']],
  ];
  for (const [name, methods] of families) {
    const source = module(name).source;
    assert.ok(source.includes('expected_revision'), name + ' must send expected_revision');
    for (const method of methods) {
      const callPattern = new RegExp("(?:rpc\\.call|callGlobalOrScoped)\\(\\s*['\"]" + method.replace(/\./g, '\\.') + "['\"]", 'g');
      let call;
      let count = 0;
      while ((call = callPattern.exec(source)) !== null) {
        count += 1;
        const context = source.slice(Math.max(0, call.index - 2400), call.index);
        assert.match(context, /expected_revision\s*=/, name + ' ' + method + ' must assign expected_revision before the call');
      }
      assert.ok(count >= 1, name + ' must call ' + method);
    }
  }
});

test('settings CAS conflict never retries or re-saves automatically', () => {
  for (const name of ['views/settings.mjs', 'views/harness-settings.mjs']) {
    const source = module(name).source;
    const conflictUses = [...source.matchAll(/isRevisionConflict\s*\([^)]*\)/g)];
    assert.ok(conflictUses.length >= 1, name + ' must classify revision conflicts');
    for (const use of conflictUses) {
      const after = source.slice(use.index, use.index + 600);
      assert.doesNotMatch(after, /settings\.(?:save|reset)/,
        name + ' conflict handler must not re-save');
      assert.doesNotMatch(after, /\b(?:retry|setTimeout|setInterval)\b/,
        name + ' conflict handler must not retry automatically');
    }
    const catchBlocks = [...source.matchAll(/catch\s*\([^)]*\)\s*\{([\s\S]*?)\n\s{0,8}\}/g)];
    for (const match of catchBlocks) {
      assert.doesNotMatch(match[1], /(?:provider|harness|ingress)\.settings\.(?:save|reset)/,
        name + ' catch block must not re-issue a settings mutation');
    }
    assert.doesNotMatch(source, /(?:setTimeout|setInterval)\s*\([^)]*settings\.(?:save|reset)/s,
      name + ' must not schedule an automatic settings retry');
    assert.doesNotMatch(source, /(?:for|while)\s*\([^)]*\)\s*\{[^}]*settings\.(?:save|reset)/s,
      name + ' must not loop over a settings mutation');
  }
});
