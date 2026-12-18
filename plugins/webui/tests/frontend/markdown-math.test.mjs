import test from 'node:test';
import assert from 'node:assert/strict';
import {createRequire} from 'node:module';
import {markdown} from '../../static/renderers/safe.mjs';
import {messageNode} from '../../static/renderers/messages.mjs';
import {doc,descendants} from './fake-dom.mjs';

const require = createRequire(import.meta.url);
const katex = require('../../static/vendor/katex.min.js');

function withKatex(fn) {
  const previous = globalThis.katex;
  globalThis.katex = katex;
  try { return fn(); }
  finally {
    if (previous === undefined) delete globalThis.katex;
    else globalThis.katex = previous;
  }
}
const ofTag = (node, tag) => descendants(node).filter(child => child.tagName === tag);
const annotations = node => ofTag(node, 'ANNOTATION').map(annotation => annotation.textContent);

test('inline dollar, double-dollar and parenthesis math render as native MathML', () => {
  withKatex(() => {
    const tree = markdown(doc, [
      'inline $x^2 + \\frac{a}{b}$ end',
      'double $$ a + b $$ inline',
      'paren \\(\\alpha + \\beta\\) end',
    ].join('\n'));
    const maths = ofTag(tree, 'MATH');
    assert.equal(maths.length, 3);
    assert.equal(ofTag(tree, 'SPAN').filter(node => node.className === 'math-inline').length, 3);
    assert.deepEqual(annotations(tree), ['x^2 + \\frac{a}{b}', ' a + b ', '\\alpha + \\beta']);
    assert.ok(ofTag(tree, 'MFRAC').length >= 1);
    assert.equal(ofTag(tree, 'SCRIPT').length, 0);
    assert.equal(descendants(tree).some(node => node.attributes?.style !== undefined), false);
  });
});

test('display math renders block MathML for dollar, bracket and fenced forms', () => {
  withKatex(() => {
    const tree = markdown(doc, [
      '$$',
      '\\sum_{i=1}^n i = \\frac{n(n+1)}{2}',
      '$$',
      '',
      '\\[',
      '\\int_0^1 x^2 dx',
      '\\]',
      '',
      '$$E=mc^2$$',
      '',
      '```math',
      'y = mx + b',
      '```',
    ].join('\n'));
    const blocks = descendants(tree).filter(node => node.tagName === 'DIV' && node.className === 'math-block');
    assert.equal(blocks.length, 4);
    for (const block of blocks) {
      const math = ofTag(block, 'MATH')[0];
      assert.ok(math);
      assert.equal(math.getAttribute('display'), 'block');
    }
    assert.deepEqual(annotations(tree), [
      '\\sum_{i=1}^n i = \\frac{n(n+1)}{2}',
      '\\int_0^1 x^2 dx',
      'E=mc^2',
      'y = mx + b',
    ]);
    assert.equal(ofTag(tree, 'PRE').length, 0);
  });
});

test('formulas inside emphasis and tables keep TeX markers instead of Markdown formatting', () => {
  withKatex(() => {
    const tree = markdown(doc, [
      '**$x$** and $a*b*c$ and **after**',
      '',
      '| 公式 | 值 |',
      '| --- | --- |',
      '| $a^2+b^2$ | $c^2$ |',
    ].join('\n'));
    assert.equal(ofTag(tree, 'MATH').length, 4);
    assert.equal(ofTag(tree, 'STRONG').length, 2);
    assert.ok(ofTag(tree, 'STRONG')[0].childNodes.some(node => node.tagName === 'SPAN' && node.className === 'math-inline'));
    assert.deepEqual(annotations(tree), ['x', 'a*b*c', 'a^2+b^2', 'c^2']);
    assert.equal(ofTag(tree, 'STRONG').some(node => node.textContent.includes('a*b*c')), false);
  });
});

test('currency, escaped dollars, code spans, fenced code and invalid TeX stay literal', () => {
  withKatex(() => {
    const source = [
      'price $5 and $10; shell $HOME;',
      'escaped \\$6$;',
      '`$x$` and',
      '```text',
      '$y$',
      '```',
      'invalid $\\frac{$ and unmatched $z',
      '$$',
      '\\frac{',
      '$$',
    ].join('\n');
    const tree = markdown(doc, source);
    assert.equal(ofTag(tree, 'MATH').length, 0);
    assert.match(tree.textContent, /\$5 and \$10/);
    assert.match(tree.textContent, /\$6\$/);
    assert.match(tree.textContent, /`?\$x\$/);
    assert.match(tree.textContent, /\$y\$/);
    assert.match(tree.textContent, /invalid \$\\frac\{\$ and unmatched \$z/);
    assert.equal(ofTag(tree, 'PRE').length, 1);
  });
});

test('Markdown escapes for literal brackets remain intact while unparseable math falls back', () => {
  withKatex(() => {
    const tree = markdown(doc, 'a \\[b\\] c and \\(not closed');
    assert.equal(ofTag(tree, 'MATH').length, 0);
    assert.match(tree.textContent, /a \[b\] c/);
    assert.match(tree.textContent, /\\\(not closed/);
  });
});

test('assistant message markdown renders formulas through the persisted message path', () => {
  withKatex(() => {
    const article = messageNode(doc, {
      event_id: 'm-math',
      message: {role: 'assistant', content: '结论：$E = mc^2$。'},
    });
    assert.equal(ofTag(article, 'MATH').length, 1);
    assert.deepEqual(annotations(article), ['E = mc^2']);
    assert.equal(ofTag(article, 'SCRIPT').length, 0);
  });
});

test('without the local math engine delimiters remain readable literal text', () => {
  const previous = globalThis.katex;
  delete globalThis.katex;
  try {
    const tree = markdown(doc, '公式 $x^2$ 与 \\(y\\)');
    assert.equal(ofTag(tree, 'MATH').length, 0);
    assert.match(tree.textContent, /\$x\^2\$/);
    assert.match(tree.textContent, /\\\(y\\\)/);
  } finally {
    if (previous !== undefined) globalThis.katex = previous;
  }
});

test('shell variables, code spans with $, shell PID $$, and Chinese currency + formula stay intact', () => {
  withKatex(() => {
    const shellTree = markdown(doc, [
      'Use ${HOST}:${PORT} or ${DIR}/${FILE}',
      'Run $HOME/$(whoami) and $(a)|$(b)',
      'PID is $$ (check /proc/$$)',
    ].join('\n'));
    assert.equal(ofTag(shellTree, 'MATH').length, 0);
    assert.match(shellTree.textContent, /\$\{HOST\}:\$\{PORT\}/);
    assert.match(shellTree.textContent, /\$HOME\/\$\(whoami\)/);
    assert.match(shellTree.textContent, /PID is \$\$ \(check \/proc\/\$\$\)/);

    const codeTree = markdown(doc, 'Price is $100, use `${VAR}` and `$(date)`');
    assert.equal(ofTag(codeTree, 'MATH').length, 0);
    assert.deepEqual(ofTag(codeTree, 'CODE').map(n => n.textContent), ['${VAR}', '$(date)']);

    const cjkTree = markdown(doc, '价格为$100，公式为$(a+b)^2$。预算$50，差值$-x$。中文标签 $\\text{长度} \\le 10$。');
    assert.deepEqual(annotations(cjkTree), ['(a+b)^2', '-x', '\\text{长度} \\le 10']);
    assert.match(cjkTree.textContent, /价格为\$100，公式为/);
    assert.match(cjkTree.textContent, /预算\$50，差值/);
  });
});
