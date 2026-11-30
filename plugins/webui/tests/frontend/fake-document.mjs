import {Node} from './fake-dom.mjs';

// Install the tiny fake DOM for one test and return its node accessor.
// Node.js lets the whole global `document` be replaced; browsers do not
// (window.document is non-configurable), so there we shadow the handful of
// methods the fake DOM needs on the real document instead. Both paths restore
// everything through t.after.
export function installFakeDocument(t) {
  const nodes = new Map();
  const node = id => {
    if (!nodes.has(id)) {
      const created = new Node('div');
      Object.assign(created, {value: '', disabled: false, hidden: false, checked: false});
      nodes.set(id, created);
    }
    return nodes.get(id);
  };
  const methods = {
    createElement: tag => new Node(tag),
    createTextNode: value => new Node('#text', String(value)),
    getElementById: node,
    querySelector: () => null,
    querySelectorAll: () => [],
  };
  const original = Object.getOwnPropertyDescriptor(globalThis, 'document');
  let restore;
  if (original && original.configurable === false && globalThis.document) {
    const document = globalThis.document;
    const saved = {};
    for (const [key, method] of Object.entries(methods)) {
      saved[key] = document[key];
      document[key] = method;
    }
    restore = () => Object.assign(document, saved);
  } else {
    Object.defineProperty(globalThis, 'document', {configurable: true, value: methods});
    restore = () => {
      if (original) Object.defineProperty(globalThis, 'document', original);
      else delete globalThis.document;
    };
  }
  t.after(restore);
  return node;
}
