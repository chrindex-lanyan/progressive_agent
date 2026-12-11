import test from 'node:test';
import assert from 'node:assert/strict';
import {execFileSync} from 'node:child_process';
import {readdirSync} from 'node:fs';
import path from 'node:path';
import {fileURLToPath} from 'node:url';

const root = fileURLToPath(new URL('../../static/', import.meta.url));

function walk(directory) {
  return readdirSync(directory, {withFileTypes: true}).flatMap(entry =>
    entry.isDirectory() ? walk(path.join(directory, entry.name)) : [path.join(directory, entry.name)]);
}

// app.mjs is the browser entry point; no unit test imports it (it binds the
// real document at load), so a stray syntax error there would otherwise ship
// while the rest of the suite stayed green.
test('every static browser module parses as an ES module', () => {
  const files = walk(root).filter(file => file.endsWith('.mjs'));
  assert.ok(files.length >= 40, 'expected the compiled module set');
  for (const file of files) {
    assert.doesNotThrow(() => {
      execFileSync(process.execPath, ['--check', file], {stdio: 'pipe'});
    }, path.relative(root, file));
  }
});
