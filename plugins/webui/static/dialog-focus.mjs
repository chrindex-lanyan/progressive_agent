// Generic keyboard containment for native modal <dialog> surfaces (WDA-005).
//
// showModal() makes the page inert, but pressing Tab on the last control still
// moves focus to the browser/document chrome in some browsers, leaving the
// dialog visible without a focused control. Wrap the two ends of the tab order
// explicitly and, when asked, return focus to the control that opened the
// dialog. The trigger is captured when showModal() runs, so every caller gets
// the same behaviour without threading extra state through open/close paths.
//
// The keydown handler never acts while an IME composition is active
// (isComposing/keyCode 229) and honours defaultPrevented, so typing through a
// candidate window is not interrupted by a synthetic focus move.
const BOUND = new WeakMap();
// Open bound dialogs, oldest first. It lets a document-level listener keep the
// boundary working when focus has slipped to BODY (for example while a modal
// re-renders its async content) and gives nested dialogs a clear owner.
const OPEN = [];
const TABBABLE = 'a[href],area[href],button,details>summary,input,select,textarea,iframe,[contenteditable="true"],[tabindex]';

export function isImeComposition(event) {
  return event?.isComposing === true || event?.keyCode === 229 || event?.which === 229;
}

function attribute(element, name) {
  return typeof element?.getAttribute === 'function' ? element.getAttribute(name) : null;
}

function numericTabIndex(element) {
  const raw = attribute(element, 'tabindex');
  if (raw === null || raw === undefined || raw === '') return 0;
  const value = Number(raw);
  return Number.isFinite(value) ? value : 0;
}

function isTabbable(element, doc) {
  if (!element || element.disabled === true) return false;
  if (element.hidden === true || attribute(element, 'hidden') !== null) return false;
  if (attribute(element, 'aria-hidden') === 'true') return false;
  if (numericTabIndex(element) < 0) return false;
  if (String(element.tagName).toUpperCase() === 'INPUT' && String(element.type ?? '').toLowerCase() === 'hidden') return false;
  if (typeof element.getClientRects === 'function') {
    const rects = element.getClientRects();
    if (rects && typeof rects.length === 'number' && rects.length === 0) return false;
  }
  const view = doc?.defaultView;
  if (view && typeof view.getComputedStyle === 'function') {
    const style = view.getComputedStyle(element);
    if (style?.display === 'none' || style?.visibility === 'hidden' || style?.visibility === 'collapse') return false;
  }
  return true;
}

// Sequential focus order: positive tabindex values first (ascending), then the
// rest in document order. Hidden, disabled and aria-hidden controls are skipped.
export function tabbableControls(dialog, doc = globalThis.document) {
  if (!dialog || typeof dialog.querySelectorAll !== 'function') return [];
  const found = Array.from(dialog.querySelectorAll(TABBABLE)).filter(element => isTabbable(element, doc));
  const positive = found
    .map((element, position) => ({ element, position, index: numericTabIndex(element) }))
    .filter(entry => entry.index > 0)
    .sort((left, right) => left.index - right.index || left.position - right.position)
    .map(entry => entry.element);
  const rest = found.filter(element => numericTabIndex(element) <= 0);
  return positive.concat(rest);
}

function pruneOpen() {
  for (let index = OPEN.length - 1; index >= 0; index -= 1) {
    if (OPEN[index].open !== true) OPEN.splice(index, 1);
  }
}

function ownedDialog(event, doc) {
  pruneOpen();
  if (!OPEN.length) return null;
  const target = event?.target;
  const active = doc?.activeElement;
  for (let index = OPEN.length - 1; index >= 0; index -= 1) {
    const candidate = OPEN[index];
    if ((target && candidate.contains?.(target)) || (active && candidate.contains?.(active))) return candidate;
  }
  return OPEN[OPEN.length - 1];
}

export function bindDialogFocusTrap(dialog, { document: doc = globalThis.document, restoreFocus = false, fallbackFocus = null } = {}) {
  if (!dialog || typeof dialog.addEventListener !== 'function') return null;
  const existing = BOUND.get(dialog);
  if (existing) return existing;
  const originalShowModal = typeof dialog.showModal === 'function' ? dialog.showModal : null;
  const originalClose = typeof dialog.close === 'function' ? dialog.close : null;
  const documentBound = typeof doc?.addEventListener === 'function';
  let trigger = null;
  let triggerPinned = false;
  if (originalShowModal) {
    dialog.showModal = function (...args) {
      if (this.open !== true && restoreFocus && !triggerPinned) {
        const active = doc?.activeElement;
        trigger = active && active !== doc?.body ? active : null;
      }
      const result = originalShowModal.apply(this, args);
      pruneOpen();
      if (this.open === true && !OPEN.includes(this)) OPEN.push(this);
      return result;
    };
  }
  if (originalClose) {
    dialog.close = function (...args) {
      const result = originalClose.apply(this, args);
      const index = OPEN.indexOf(this);
      if (index >= 0) OPEN.splice(index, 1);
      return result;
    };
  }
  function fallback() {
    if (!fallbackFocus) return null;
    const element = doc?.getElementById?.(fallbackFocus);
    if (!element || element.hidden === true || attribute(element, 'hidden') !== null) return null;
    return element;
  }
  function restore() {
    const target = trigger;
    trigger = null;
    triggerPinned = false;
    if (target && target !== doc?.body && target.isConnected !== false && target.hidden !== true) {
      target.focus?.();
      return;
    }
    fallback()?.focus?.();
  }
  function onKeydown(event) {
    if (dialog.open !== true || event?.defaultPrevented || event?.key !== 'Tab' || isImeComposition(event)) return;
    if (documentBound && ownedDialog(event, doc) !== dialog) return;
    const controls = tabbableControls(dialog, doc);
    if (!controls.length) {
      event.preventDefault?.();
      return;
    }
    const index = controls.indexOf(doc?.activeElement);
    let next = null;
    if (index < 0) next = event.shiftKey ? controls[controls.length - 1] : controls[0];
    else if (event.shiftKey && index === 0) next = controls[controls.length - 1];
    else if (!event.shiftKey && index === controls.length - 1) next = controls[0];
    if (!next) return;
    event.preventDefault?.();
    next.focus?.();
  }
  dialog.addEventListener('keydown', onKeydown);
  if (documentBound) doc.addEventListener('keydown', onKeydown);
  if (restoreFocus) dialog.addEventListener('close', restore);
  const handle = {
    // Explicit trigger for flows where the opening control is disabled or
    // re-rendered before showModal() runs (async workspace open).
    captureTrigger(element) {
      trigger = element && element !== doc?.body ? element : null;
      triggerPinned = trigger !== null;
    },
    dispose() {
      dialog.removeEventListener?.('keydown', onKeydown);
      if (documentBound) doc.removeEventListener?.('keydown', onKeydown);
      if (restoreFocus) dialog.removeEventListener?.('close', restore);
      if (originalShowModal) dialog.showModal = originalShowModal;
      if (originalClose) dialog.close = originalClose;
      const index = OPEN.indexOf(dialog);
      if (index >= 0) OPEN.splice(index, 1);
      BOUND.delete(dialog);
    },
  };
  BOUND.set(dialog, handle);
  return handle;
}
