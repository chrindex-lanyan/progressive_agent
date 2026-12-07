import test from 'node:test';
import assert from 'node:assert/strict';
import {capabilityControls} from '../../static/views/dom.mjs';

function button(cap) {
  let title, disabled = false;
  return {
    dataset: {cap}, writes: [],
    get disabled() { return disabled; },
    set disabled(value) { disabled = value; this.writes.push(['disabled', value]); },
    get title() { return title ?? ''; },
    set title(value) { title = value; this.writes.push(['title', value]); },
    hasAttribute(name) { assert.equal(name, 'title'); return title !== undefined; },
  };
}

test('each paint reads each capability once and reconciles current nodes', t => {
  const reads = [];
  class CountedSet extends Set {
    has(cap) { reads.push(cap); return super.has(cap); }
  }
  const capabilities = new CountedSet(['a']);
  const nodes = ['a', 'a', 'b', 'b'].map(button);
  const previous = globalThis.document;
  t.after(() => { if (previous === undefined) delete globalThis.document; else globalThis.document = previous; });
  globalThis.document = {querySelectorAll(selector) { assert.equal(selector, '[data-cap]'); return nodes; }};
  const paint = () => {
    capabilityControls({capabilities});
    assert.deepEqual(reads.splice(0), ['a', 'b']);
    return nodes.map(n => n.writes.splice(0));
  };
  const emptyTitle = [['title', '']];
  const blocked = cap => [['disabled', true], ['title', '服务端未声明 '+cap+' 能力']];
  assert.deepEqual(paint(), [emptyTitle, emptyTitle, blocked('b'), blocked('b')]);
  assert.deepEqual(paint(), [[], [], [], []]);

  capabilities.delete('a');
  capabilities.add('b');
  nodes[1].dataset.cap = 'b';
  nodes.push(button('a'));
  const enabled = [['disabled', false], ['title', '']];
  assert.deepEqual(paint(), [blocked('a'), [], enabled, enabled, blocked('a')]);

  nodes[2].disabled = true;
  nodes[2].title = '视图提示';
  nodes[2].writes.length = 0;
  assert.deepEqual(paint(), [[], [], enabled, [], []]);

  nodes[2].dataset.cap = 'a';
  assert.deepEqual(paint(), [[], [], blocked('a'), [], []]);
});
