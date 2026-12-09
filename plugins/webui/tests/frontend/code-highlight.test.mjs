import test from 'node:test';
import assert from 'node:assert/strict';
import {Node, descendants} from './fake-dom.mjs';
import {buildCodeViewer, detectLanguage, highlightLines, indentUnitFor, renderHighlightBackdrop} from '../../static/renderers/code-highlight.mjs';

class TestEl extends Node {
  constructor(tag) {
    super(tag);
    this.style = {};
  }
}

const doc = {
  createElement: tag => new TestEl(tag),
  createTextNode: value => new Node('#text', String(value)),
};

test('detectLanguage resolves extensions and special filenames', () => {
  assert.equal(detectLanguage('src/main.rs').id, 'rust');
  assert.equal(detectLanguage('shaders/ui.frag').id, 'glsl');
  assert.equal(detectLanguage('Cargo.toml').id, 'toml');
  assert.equal(detectLanguage('CMakeLists.txt').id, 'cmake');
  assert.equal(detectLanguage('Dockerfile.dev').id, 'dockerfile');
  assert.equal(detectLanguage('web/app.tsx').id, 'typescript');
  assert.equal(detectLanguage('notes.unknown').id, 'text');
  assert.equal(indentUnitFor('rust'), '    ');
  assert.equal(indentUnitFor('json'), '  ');
});

test('highlightLines preserves exact source text across multiline comments, strings, and lifetimes', () => {
  const samples = [
    ['rust', `//! doc comment\n#[derive(Debug)]\npub struct Foo<'a> {\n    /* multi\n       line */\n    name: &'a str,\n    count: usize,\n}\nfn run() { println!("hi {}", 42); }`],
    ['python', `@dataclass\ndef f(x: int) -> str:\n    """triple\n    string"""\n    return "ok"\n`],
    ['javascript', 'const s = `line1\nline2`;\nexport async function go(n) { return n + 0xff; }\n'],
    ['toml', '[package]\nname = "demo"\nedition = "2024" # comment\n'],
    ['json', '{"enabled": true, "limit": 100, "tag": "v1"}\n'],
    ['html', '<!-- multi\ncomment -->\n<div class="box" data-id="1">hi</div>'],
    ['css', '@media (min-width: 700px) {\n  .a { color: #5158cc; padding: 8px; --x: 1; }\n}'],
    ['diff', '--- a/x\n+++ b/x\n@@ -1,2 +1,2 @@\n-old\n+new\n'],
  ];
  for (const [lang, src] of samples) {
    const res = highlightLines(doc, src, lang);
    const rebuilt = res.lines.map(nodes => nodes.map(n => n.textContent).join('')).join('\n');
    assert.equal(rebuilt, src, `textContent mismatch for ${lang}`);
    assert.ok(res.tokenCount > 0, `expected tokens for ${lang}`);
  }
});

test('buildCodeViewer highlights Rust files larger than 12 KB with line numbers and macro/type tokens', () => {
  const unit = '//! header\n#[inline]\npub fn compute(x: usize) -> Option<String> { let s = "ok"; println!("{}", x); Some(s.into()) }\n';
  const big = unit.repeat(180); // ~20 KB (> old 12 KB safe.mjs cutoff)
  assert.ok(big.length > 15_000);
  const {node, language, lineCount} = buildCodeViewer(doc, big, 'src/main.rs');
  assert.equal(language.id, 'rust');
  assert.equal(lineCount, big.split('\n').length);
  const all = descendants(node);
  assert.ok(all.some(n => n.className === 'code-keyword' && n.textContent === 'pub'));
  assert.ok(all.some(n => n.className === 'code-type' && n.textContent === 'Option'));
  assert.ok(all.some(n => n.className === 'code-meta' && n.textContent === 'println!'));
  assert.ok(all.some(n => n.className === 'code-comment'));
  // Code element contains strictly source text without line numbers.
  const codeEl = all.find(n => n.tagName === 'CODE');
  assert.equal(codeEl.textContent, big);
  const rows = all.filter(n => n.className === 'wf-code-line');
  assert.equal(rows.length, lineCount);
  assert.ok(rows.every(r => !r.textContent.includes('\n')), 'newlines must stay outside .wf-code-line rows');
});

test('renderHighlightBackdrop populates flat highlighted code preserving line count', () => {
  const el = doc.createElement('code');
  const {lineCount} = renderHighlightBackdrop(doc, el, 'let a = 1;\n', 'rust');
  assert.equal(lineCount, 2);
  assert.equal(el.textContent, 'let a = 1;\n ');
});
