import test from 'node:test';
import assert from 'node:assert/strict';
import {createHash, randomBytes, webcrypto} from 'node:crypto';
import {sha256} from '../../static/sha256.mjs';
import {collectArchive, createExports} from '../../static/exports.mjs';
import {createState, selectSession} from '../../static/state.mjs';

const encoder = new TextEncoder();
const reference = bytes => createHash('sha256').update(bytes).digest('hex');
const local = bytes => sha256(bytes, {subtle: null});
const vectors = [
  ['empty', '', 'e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855'],
  ['abc', 'abc', 'ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad'],
  ['standard 56-byte', 'abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq', '248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1'],
  ['standard 112-byte', 'abcdefghbcdefghicdefghijdefghijkefghijklfghijklmghijklmnhijklmnoijklmnopjklmnopqklmnopqrlmnopqrsmnopqrstnopqrstu', 'cf5b16a778af8380036ce59e7b0492370b249b11e8f07a51afac45037afee9d1'],
  ['million a', 'a'.repeat(1000000), 'cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0'],
];
for (const [name, text, expected] of vectors) {
  test('fallback standard vector: ' + name, async () => {
    const bytes = encoder.encode(text);
    assert.equal(await local(bytes), expected);
    assert.equal(await sha256(bytes, {subtle: webcrypto.subtle}), expected);
    assert.equal(reference(bytes), expected);
  });
}
for (const length of [55, 56, 63, 64, 65, 127, 128, 129, 4097, 262143, 262144, 262145, 1048577]) {
  test('fallback binary padding/multiblock length ' + length, async () => {
    const bytes = new Uint8Array(randomBytes(length));
    const original = bytes.slice();
    assert.equal(await local(bytes), reference(bytes));
    assert.deepEqual(bytes, original, 'input bytes are not modified');
  });
}
test('fallback preserves UTF-8 whitespace, NUL and non-ASCII bytes', async () => {
  const bytes = encoder.encode('  原文\r\n    café é 🙂\u0000\t  '.repeat(1000));
  assert.equal(await local(bytes), reference(bytes));
});
test('fallback hashes only Uint8Array view range including invalid UTF-8', async () => {
  const storage = new Uint8Array([12, 34, 0xff, 0xfe, 0x80, 0, 0xc0, 0x0a, 99]);
  const bytes = storage.subarray(2, 8), original = storage.slice();
  assert.equal(await local(bytes), reference(bytes));
  assert.equal(await sha256(bytes, {subtle: webcrypto.subtle}), reference(bytes));
  assert.deepEqual(storage, original);
});
test('non-byte inputs fail rather than silently text hashing', async () => {
  for (const value of ['abc', [1, 2], new ArrayBuffer(3), new Uint16Array(3)]) {
    await assert.rejects(local(value), /Uint8Array/);
  }
});
test('native WebCrypto is preferred and injected receiver stays bound', async () => {
  const bytes = encoder.encode('native'); let calls = 0;
  const subtle = {async digest(algorithm, input) {
    assert.equal(this, subtle); assert.equal(algorithm, 'SHA-256'); assert.equal(input, bytes);
    calls++; return webcrypto.subtle.digest(algorithm, input);
  }};
  assert.equal(await sha256(bytes, {subtle}), reference(bytes));
  assert.equal(calls, 1);
});
test('unavailable, rejecting or malformed native digest still requires local hash', async () => {
  const bytes = randomBytes(99);
  for (const subtle of [null, {}, {digest: 1}, {digest() {throw new Error('disabled');}},
    {async digest() {throw new Error('not supported');}}, {async digest() {return new ArrayBuffer(0);}}]) {
    assert.equal(await sha256(bytes, {subtle}), reference(bytes));
  }
});
test('fallback yields to timers and cancels at the next slice boundary', async () => {
  let live = true, checks = 0;
  const bytes = new Uint8Array(4 * 1024 * 1024);
  const timer = setTimeout(() => {live = false;}, 0);
  try {
    assert.equal(await sha256(bytes, {subtle: null, isCurrent: () => {checks++; return live;}}), null);
    assert.equal(checks, 2, 'stop immediately after first yielded slice');
  } finally {clearTimeout(timer);}
});
test('expired guard never invokes native digest', async () => {
  assert.equal(await sha256(new Uint8Array(), {isCurrent: () => false,
    subtle: {digest() {assert.fail('stale hash must not start');}}}), null);
});
test('session invalidation during native digest discards its result', async () => {
  let live = true;
  const bytes = encoder.encode('stale');
  assert.equal(await sha256(bytes, {isCurrent: () => live, subtle: {async digest(...args) {
    live = false; return webcrypto.subtle.digest(...args);
  }}}), null);
});

function assetRpc(bytes, effect = () => {}) {
  return {async call(method, params) {
    assert.equal(method, 'session.asset');
    const end = Math.min(bytes.length, params.offset + params.limit);
    effect(end === bytes.length);
    return {data_base64: Buffer.from(bytes.subarray(params.offset, end)).toString('base64'),
      next_offset: end, eof: end === bytes.length};
  }};
}
function archiveArgs(bytes) {
  return {rpc: assetRpc(bytes), meta: {archive: {bytes: bytes.length, sha256: reference(bytes)}},
    ctx: {session_id: 'a'}, isCurrent: () => true, digest: null};
}
test('archive fallback returns identical source bytes including empty archive', async () => {
  for (const bytes of [new Uint8Array(), randomBytes(150000)]) {
    const args = archiveArgs(bytes); args.meta.archive.sha256 = args.meta.archive.sha256.toUpperCase();
    assert.deepEqual(await collectArchive(args), new Uint8Array(bytes));
  }
});
test('archive fallback rejects forged hash and both length mismatch directions', async () => {
  const bytes = randomBytes(100);
  const forged = archiveArgs(bytes); forged.meta.archive.sha256 = '0'.repeat(64);
  await assert.rejects(collectArchive(forged), /SHA-256/);
  for (const length of [99, 101]) {
    const args = archiveArgs(bytes); args.meta.archive.bytes = length;
    await assert.rejects(collectArchive(args), /字节数/);
  }
});
test('archive 128 MiB cap and malformed references fail before fetching', async () => {
  for (const length of [128 * 1024 * 1024 + 1, -1, 1.5, Number.NaN]) {
    const args = archiveArgs(new Uint8Array()); args.meta.archive.bytes = length;
    args.rpc = {call() {assert.fail('invalid reference must not fetch');}};
    await assert.rejects(collectArchive(args), /128 MiB/);
  }
});
test('local cancellation during fallback never returns download bytes', async () => {
  const args = archiveArgs(new Uint8Array(600000)); let timer;
  args.rpc = assetRpc(new Uint8Array(600000), eof => {
    if (eof) timer = setTimeout(() => {args.ctx.cancel_requested = true;}, 0);
  });
  try {assert.equal(await collectArchive(args), null);} finally {clearTimeout(timer);}
});

// Run the actual controller without a browser. Only the DOM/download boundary
// is stubbed; hashing, asset assembly and session/epoch guards are production.
function controller(t, {forged = false, switchAt = null, nextId = 'b'} = {}) {
  const bytes = randomBytes(600000);
  const state = createState(); state.authenticated = true;
  selectSession(state, {id: 'a'}); state.capabilities.add('session.export');
  const nodes = new Map(); const errors = []; let downloads = 0, urls = 0, timer;
  const originalCrypto = Object.getOwnPropertyDescriptor(globalThis, 'crypto');
  const originalDocument = Object.getOwnPropertyDescriptor(globalThis, 'document');
  Object.defineProperty(globalThis, 'crypto', {configurable: true, value: {
    // Mimic LAN HTTP: secure random bytes exist, but subtle does not.
    getRandomValues: array => webcrypto.getRandomValues(array),
  }});
  Object.defineProperty(globalThis, 'document', {configurable: true, value: {
    getElementById(id) {if (!nodes.has(id)) nodes.set(id, {value: 'full'}); return nodes.get(id);},
    body: {append() {}},
    createElement() {return {click() {downloads++;}, remove() {}};},
  }});
  t.mock.method(URL, 'createObjectURL', () => {urls++; return 'blob:unit';});
  t.mock.method(URL, 'revokeObjectURL', () => {});
  t.after(() => {
    clearTimeout(timer);
    if (originalCrypto) Object.defineProperty(globalThis, 'crypto', originalCrypto); else delete globalThis.crypto;
    if (originalDocument) Object.defineProperty(globalThis, 'document', originalDocument); else delete globalThis.document;
  });
  const assets = assetRpc(bytes, eof => {
    if (switchAt === 'asset') selectSession(state, {id: nextId});
    if (eof && switchAt === 'hash') timer = setTimeout(() => selectSession(state, {id: nextId}), 0);
  });
  const rpc = {async call(method, params) {
    if (method === 'session.export') return {archive: {bytes: bytes.length,
      sha256: forged ? '0'.repeat(64) : reference(bytes)}, filename: 'original.zip'};
    return assets.call(method, params);
  }};
  const exports = createExports({state, rpc, render() {}, onError(error) {errors.push(error);}});
  return {run: () => exports.load(), result: () => ({downloads, urls, errors, state})};
}
test('LAN HTTP controller downloads only after real fallback verification', async t => {
  const fixture = controller(t); await fixture.run();
  const {downloads, urls, errors} = fixture.result();
  assert.equal(downloads, 1); assert.equal(urls, 1); assert.deepEqual(errors, []);
});
test('LAN HTTP controller forged hash creates no blob URL or download', async t => {
  const fixture = controller(t, {forged: true}); await fixture.run();
  const {downloads, urls, errors} = fixture.result();
  assert.equal(downloads, 0); assert.equal(urls, 0); assert.equal(errors.length, 1);
  assert.match(errors[0].message, /SHA-256/);
});
for (const switchAt of ['asset', 'hash']) {
  for (const nextId of ['a', 'b']) {
    test('LAN HTTP controller discards old epoch at ' + switchAt + ' selecting ' + nextId, async t => {
      const fixture = controller(t, {switchAt, nextId}); await fixture.run();
      const {downloads, urls, errors, state} = fixture.result();
      assert.equal(downloads, 0); assert.equal(urls, 0); assert.deepEqual(errors, []);
      assert.equal(state.session.id, nextId); assert.equal(state.exportContext, null);
    });
  }
}
