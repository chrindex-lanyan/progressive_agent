// Composer run-action popover (stop / stop immediately / reset budget / resume).
// Extracted so keyboard/Escape/outside-click behavior stays testable without app.mjs.
export function createRunActionsMenu(doc = document, {onChange = () => {}} = {}) {
  const control = doc?.getElementById?.('run-actions-control');
  const toggle = doc?.getElementById?.('run-actions-toggle');
  const menu = doc?.getElementById?.('run-actions-menu');
  if (!control || !toggle || !menu) {
    const noop = () => {};
    return {open: noop, close: noop, toggle: noop, sync: noop, isOpen: () => false};
  }
  const isOpen = () => menu.hidden === false;
  const focusableItems = () => {
    const nodes = [...(menu.querySelectorAll?.('button:not([disabled]):not([hidden]),input:not([disabled])') ?? [])];
    return nodes.length ? nodes : [...(menu.querySelectorAll?.('button,input') ?? [])];
  };
  function open() {
    if (control.hidden || menu.hidden === false) return;
    menu.hidden = false;
    toggle.setAttribute?.('aria-expanded', 'true');
    focusableItems()[0]?.focus?.({preventScroll: true});
  }
  function close({restoreFocus = false} = {}) {
    if (menu.hidden !== false) return;
    menu.hidden = true;
    toggle.setAttribute?.('aria-expanded', 'false');
    if (restoreFocus) toggle.focus?.({preventScroll: true});
  }
  function toggleOpen() { isOpen() ? close() : open(); }
  function sync() {
    if (control.hidden && isOpen()) close();
    if (control.hidden) toggle.setAttribute?.('aria-expanded', 'false');
  }
  function handleDocumentClick(event) {
    if (!isOpen()) return;
    const target = event?.target;
    if (target === toggle || control.contains?.(target) || menu.contains?.(target)) return;
    close();
  }
  function handleKeydown(event) {
    if (event?.key !== 'Escape' || !isOpen()) return;
    event.preventDefault?.();
    event.stopImmediatePropagation?.();
    close({restoreFocus: true});
  }
  function handleMenuClick(event) {
    if (event?.target?.closest?.('button')) close({restoreFocus: true});
  }
  toggle.addEventListener?.('click', event => {
    event?.stopPropagation?.();
    toggleOpen();
  });
  menu.addEventListener?.('click', handleMenuClick);
  const resetBudget = doc?.getElementById?.('reset-budget');
  resetBudget?.addEventListener?.('change', () => {
    try { onChange(!!resetBudget.checked); } catch { /* Keep menu usable. */ }
  });
  doc.addEventListener?.('click', handleDocumentClick);
  doc.addEventListener?.('keydown', handleKeydown);
  const api = {open, close, toggle: toggleOpen, sync, isOpen};
  return api;
}
