import test from 'node:test';
import assert from 'node:assert/strict';
import {readFileSync, readdirSync} from 'node:fs';
import path from 'node:path';
import {fileURLToPath} from 'node:url';
const root = fileURLToPath(new URL('../../static/', import.meta.url));
const assets = readFileSync(new URL('../../src/assets.rs', import.meta.url), 'utf8');
function walk(dir) {
  return readdirSync(dir, {withFileTypes:true}).flatMap(e => e.isDirectory() ? walk(path.join(dir,e.name)) : [path.join(dir,e.name)]);
}
test('every browser import and HTML reference is embedded and explicitly routed', () => {
  for (const file of walk(root)) {
    const relative = path.relative(root,file).split(path.sep).join('/');
    const route = relative === 'index.html' ? '/' : '/static/' + relative;
    assert.ok(assets.includes(`path: "${route}"`), route);
    const source = readFileSync(file,'utf8');
    if (file.endsWith('.mjs')) for (const match of source.matchAll(/(?:from\s*|import\s*)['"](\.{1,2}\/[^'"]+)['"]/g)) {
      const imported = path.relative(root,path.resolve(path.dirname(file),match[1])).split(path.sep).join('/');
      assert.ok(assets.includes(`path: "/static/${imported}"`), imported);
    }
    if (file.endsWith('.html')) for (const match of source.matchAll(/(?:src|href)=["'](\/static\/[^"']+)["']/g)) {
      assert.ok(assets.includes(`path: "${match[1]}"`), match[1]);
    }
  }
});
