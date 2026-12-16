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
  const styleOf = win?.getComputedStyle?.bind?.(win);
  const rect = input.getBoundingClientRect?.();
  if (!styleOf || !rect || !(rect.width > 0)) return false;
  const computed = styleOf(input);
  if (!computed || computed.display === 'none' || computed.visibility === 'hidden') return false;
  const key = [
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
  if (!force && input.dataset?.fitComposerKey === key && input.style.height) return true;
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
  if (input.dataset) input.dataset.fitComposerKey = key;
  return true;
}

export function fitComposerSelect(select, {win = globalThis} = {}) {
  if (!select?.style || supportsFieldSizing(win)) return false;
  const doc = select.ownerDocument ?? win?.document;
  const styleOf = win?.getComputedStyle?.bind?.(win);
  const rect = select.getBoundingClientRect?.();
  if (!doc?.createElement || !styleOf || !rect || !(rect.width > 0)) return false;
  const computed = styleOf(select);
  if (!computed || computed.display === 'none' || computed.visibility === 'hidden') return false;
  const options = select.options ?? [];
  const label = options[select.selectedIndex ?? -1]?.textContent ?? '';
  if (!label) {
    if (select.style.width) select.style.width = '';
    if (select.dataset) delete select.dataset.fitComposerSelectKey;
    return false;
  }
  const key = [label, computed.fontFamily, computed.fontSize, computed.fontWeight,
    computed.paddingLeft, computed.paddingRight].join('\0');
  if (select.dataset?.fitComposerSelectKey === key && select.style.width) return true;
  const probe = doc.createElement('select');
  probe.tabIndex = -1;
  probe.setAttribute?.('aria-hidden', 'true');
  if (probe.style) {
    Object.assign(probe.style, {
      position: 'fixed', left: '-10000px', top: '0', visibility: 'hidden',
      pointerEvents: 'none', width: 'auto', minWidth: '0', maxWidth: 'none', boxSizing: 'border-box',
    });
    const copied = {
      fontFamily: computed.fontFamily, fontSize: computed.fontSize,
      fontWeight: computed.fontWeight, fontStyle: computed.fontStyle,
      letterSpacing: computed.letterSpacing,
      paddingTop: computed.paddingTop, paddingRight: computed.paddingRight,
      paddingBottom: computed.paddingBottom, paddingLeft: computed.paddingLeft,
      borderTopWidth: computed.borderTopWidth, borderRightWidth: computed.borderRightWidth,
      borderBottomWidth: computed.borderBottomWidth, borderLeftWidth: computed.borderLeftWidth,
      borderStyle: computed.borderStyle,
    };
    for (const [name, value] of Object.entries(copied)) if (value) probe.style[name] = value;
  }
  const option = doc.createElement('option');
  option.value = '';
  option.textContent = label;
  if (probe.append) probe.append(option);
  const host = doc.body?.append ? doc.body : select.parentElement?.append ? select.parentElement : null;
  if (!host) return false;
  host.append(probe);
  const width = Number(probe.getBoundingClientRect?.().width) || 0;
  probe.remove?.();
  if (!(width > 0)) return false;
  select.style.width = Math.ceil(width) + 'px';
  if (select.dataset) select.dataset.fitComposerSelectKey = key;
  return true;
}
