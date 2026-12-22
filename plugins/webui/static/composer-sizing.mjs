// WebKitGTK lacks CSS `field-sizing: content`. Without a fallback the composer
// textarea stays at its `rows` height (hiding multi-line drafts) and model
// selects size to their widest option instead of the selected label, squeezing
// sibling controls. Only touch the DOM when field sizing is unavailable.
export function supportsFieldSizing(win = globalThis) {
  try { return win?.CSS?.supports?.('field-sizing', 'content') === true; }
  catch { return false; }
}

export function fitComposerTextarea(input, win = globalThis, {force = false} = {}) {
  if (!input?.style || supportsFieldSizing(win)) return false;
  const value = typeof input.value === 'string' ? input.value : '';
  const clientWidth = Number(input.clientWidth) || 0;
  if (!force && clientWidth > 0 && input.style.height
      && input.dataset?.fitComposerVal === value
      && input.dataset?.fitComposerW === String(clientWidth)) return true;
  const styleOf = win?.getComputedStyle?.bind?.(win);
  const rect = input.getBoundingClientRect?.();
  if (!styleOf || !rect || !(rect.width > 0)) return false;
  const computed = styleOf(input);
  if (!computed || computed.display === 'none' || computed.visibility === 'hidden') return false;
  const key = [
    value,
    Math.round(rect.width * 100) / 100,
    computed.minHeight,
    computed.maxHeight,
    computed.fontSize,
    computed.lineHeight,
    computed.paddingTop,
    computed.paddingBottom,
    computed.borderTopWidth,
    computed.borderBottomWidth,
  ].join('\0');
  if (!force && input.dataset?.fitComposerKey === key && input.style.height) {
    if (clientWidth > 0 && input.dataset) {
      input.dataset.fitComposerVal = value;
      input.dataset.fitComposerW = String(clientWidth);
    }
    return true;
  }
  const border = (parseFloat(computed.borderTopWidth) || 0) + (parseFloat(computed.borderBottomWidth) || 0);
  const scrollTop = input.scrollTop || 0;
  input.style.height = '0px';
  const content = Number(input.scrollHeight) || 0;
  if (!(content > 0)) {
    input.style.height = '';
    return false;
  }
  input.style.height = Math.ceil(content + border) + 'px';
  input.scrollTop = scrollTop;
  if (input.dataset) {
    input.dataset.fitComposerKey = key;
    if (clientWidth > 0) {
      input.dataset.fitComposerVal = value;
      input.dataset.fitComposerW = String(clientWidth);
    }
  }
  return true;
}
