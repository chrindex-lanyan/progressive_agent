'use strict';
// Migrated from the removed debug-ui inline highlighter test. The WebUI now
// owns safe text-only highlighting and typed command routing.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');

function node(tag) {
  return {
    tag, children: [], own: '', className: '', attrs: {},
    nodeType: tag === '#text' ? 3 : 1,
    set textContent(text) { this.own = String(text); this.children = []; },
    get textContent() { return this.own + this.children.map(child => child.textContent).join(''); },
    setAttribute(name, value) { this.attrs[name] = String(value); },
    append(...children) { this.children.push(...children.map(child => typeof child === 'string' ? textNode(child) : child)); },
  };
}
function textNode(value) { const n = node('#text'); n.textContent = value; return n; }
const document = {
  createElement: tag => node(tag),
  createTextNode: text => textNode(text),
};

(async () => {
  const safe = await import('../plugins/webui/static/renderers/safe.mjs');
  const state = await import('../plugins/webui/static/state.mjs');
  for (const lang of ['js', 'python', 'rust', 'json', 'sh', 'html', '__proto__', 'unknown']) {
    const text = '  const x = "<img src=https://invalid.test onerror=alert(1)>";\n// comment\n42\n  ';
    const code = safe.highlight(document, text, lang);
    assert.equal(code.textContent, text);
    assert(code.children.length <= 2 * safe.HIGHLIGHT_MAX_TOKENS + 1);
    for (const child of code.children.filter(n => n.tag === 'span')) assert(/^code-(keyword|string|number|literal|comment)$/.test(child.className) || child.className === 'code-keyword');
    if (lang === 'js') assert(code.children.some(n => n.className === 'code-keyword'));
    assert(!code.children.some(n => /^(img|script|iframe|object|embed)$/.test(n.tag)));
  }
  for (const text of ['let x = 1;\n'.repeat(Math.ceil(safe.MAX_CHARS / 11) + 1), 'x'.repeat(100000), '\u0000"unterminated\\']) {
    const code = safe.highlight(document, text, 'javascript');
    assert.equal(code.textContent, text);
    assert(code.children.length <= 1);
  }
  const markdown = safe.markdown(document, '<img src=x onerror=alert(1)> [x](javascript:alert(1))');
  assert.equal(markdown.textContent.includes('<img src=x onerror=alert(1)>'), true);
  assert.equal(markdown.children.some(child => child.tag === 'img'), false);

  assert.deepEqual(state.submission('  raw message  ').params, {text: '  raw message  '});
  assert.equal(state.submission('/compact keep').method, 'session.command');
  assert.equal(state.submission('/skill project:demo').method, 'session.command');
  assert.equal(state.submission('/skill clear').params.command, '/skill clear');

  const safeSource = fs.readFileSync(path.join(__dirname, '../plugins/webui/static/renderers/safe.mjs'), 'utf8');
  assert(!/innerHTML|outerHTML|insertAdjacentHTML|document\.write|\beval\s*\(|new Function/.test(safeSource));
  console.log('WebUI syntax, bounded text-only highlighting, raw input and command routing: passed');
})().catch(error => { console.error(error); process.exitCode = 1; });
