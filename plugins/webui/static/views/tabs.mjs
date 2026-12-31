// Shared by the inspector spaces and their subviews. Each view owns its content.
export function bindTabStrip(nav, buttons, {document: doc, scrollPrev, scrollNext, fallback}) {
  for (const button of buttons) {
    button.addEventListener('keydown', event => {
      const keys = ['ArrowLeft', 'ArrowRight', 'ArrowUp', 'ArrowDown', 'Home', 'End'];
      if (!keys.includes(event.key)) return;
      const available = buttons.filter(tab => !tab.hidden);
      if (!available.length) return;
      event.preventDefault();
      const index = available.indexOf(button);
      const delta = ['ArrowLeft', 'ArrowUp'].includes(event.key) ? -1 : 1;
      const next = event.key === 'Home' ? 0 : event.key === 'End' ? available.length - 1
        : (index + delta + available.length) % available.length;
      available[next].click();
      available[next].focus();
    });
  }

  function updateScrollButtons() {
    if (!scrollPrev && !scrollNext) return;
    const focused = doc.activeElement;
    const width = Number(nav.clientWidth) || 0;
    const content = Number(nav.scrollWidth) || 0;
    const overflow = width > 0 && content > width + 1;
    const left = Number(nav.scrollLeft) || 0;
    const max = Math.max(0, content - width);
    for (const [button, disabled] of [[scrollPrev, !overflow || left <= 1],
      [scrollNext, !overflow || left >= max - 1]]) {
      if (!button) continue;
      button.hidden = !overflow;
      button.disabled = disabled;
      button.setAttribute('aria-disabled', String(disabled));
    }
    const scrollFocusLost = [scrollPrev, scrollNext].some(
      button => button && focused === button && (button.hidden || button.disabled),
    );
    if (scrollFocusLost) {
      const target = buttons.find(tab => !tab.hidden && tab.tabIndex === 0)
        ?? buttons.find(tab => !tab.hidden) ?? fallback;
      target?.focus?.({preventScroll: true});
    }
  }

  function scrollTabs(direction) {
    const width = Number(nav.clientWidth) || 0;
    const step = Math.max(96, Math.floor(width * 0.7));
    if (typeof nav.scrollBy === 'function') nav.scrollBy({left: direction * step, behavior: 'smooth'});
    else if (typeof nav.scrollLeft === 'number') {
      const max = Math.max(0, (Number(nav.scrollWidth) || 0) - width);
      nav.scrollLeft = Math.max(0, Math.min(max, (Number(nav.scrollLeft) || 0) + direction * step));
    }
    updateScrollButtons();
  }

  function revealSelected(button) {
    if (!button) return;
    const navRect = nav?.getBoundingClientRect?.();
    const buttonRect = button.getBoundingClientRect?.();
    if (!navRect || !buttonRect || !navRect.width || !buttonRect.width) return;
    const padding = 8;
    if (buttonRect.left < navRect.left + padding) {
      nav.scrollLeft = Math.max(0, (Number(nav.scrollLeft) || 0) - (navRect.left + padding - buttonRect.left));
    } else if (buttonRect.right > navRect.right - padding) {
      nav.scrollLeft = (Number(nav.scrollLeft) || 0) + (buttonRect.right - navRect.right + padding);
    }
  }

  if (scrollPrev) scrollPrev.onclick = () => scrollTabs(-1);
  if (scrollNext) scrollNext.onclick = () => scrollTabs(1);
  if (scrollPrev || scrollNext) {
    nav.addEventListener?.('scroll', updateScrollButtons, {passive: true});
    if (typeof globalThis.ResizeObserver === 'function') {
      const observer = new globalThis.ResizeObserver(updateScrollButtons);
      observer.observe(nav);
      for (const button of buttons) observer.observe(button);
    } else globalThis.addEventListener?.('resize', updateScrollButtons);
  }
  return function syncTabs(selected, reveal = false) {
    for (const button of buttons) {
      const active = button === selected;
      button.tabIndex = active ? 0 : -1;
      button.setAttribute('aria-selected', String(active));
    }
    if (reveal) revealSelected(selected);
    updateScrollButtons();
  };
}

// Local navigation only: selecting a panel preserves its draft and never sends RPC.
export function createPanelTabs(nav, entries, {document: doc = globalThis.document, fallback = null, scrollPrev = null, scrollNext = null} = {}) {
  if (!nav) return {sync() {}, select() { return false; }};
  const panels = entries.map(entry => {
    const members = (entry.ids ?? [entry.id]).map(id => doc.getElementById(id)).filter(Boolean);
    return {...entry, id: entry.id ?? members[0]?.id, panel: members[0], members};
  }).filter(entry => entry.panel);
  const entryHidden = entry => entry.members.every(panel => panel.hidden);
  const owns = (entry, id) => entry.id === id || entry.members.some(panel => panel.id === id);
  let selected = panels.find(entry => entry.members.some(panel => panel.open && !panel.hidden))?.id;
  const collapsible = panel => panel.dataset.tabCollapsible === 'true';
  const folds = panels.flatMap(entry => entry.members.filter(collapsible));
  let remembered = folds.filter(panel => panel.open).map(panel => panel.id);
  // A native toggle event may still be queued when we switch tabs. Read the
  // visible disclosures directly before hiding them; keep inactive ones by id.
  function expanded() {
    return folds.filter(panel => panel.dataset.tabActive === 'true' ? panel.open : remembered.includes(panel.id)).map(panel => panel.id);
  }
  function restoreExpanded(ids) {
    sync(false, Array.isArray(ids) ? ids : []);
  }
  nav.setAttribute('role', 'tablist');
  nav.replaceChildren();
  const visible = entry => !entryHidden(entry);
  for (const entry of panels) {
    const button = doc.createElement('button');
    button.type = 'button';
    button.id = nav.id + '-' + entry.id;
    button.textContent = entry.label;
    button.dataset.panelTarget = entry.id;
    if (nav.id === 'inspector-nav') button.dataset.inspectorTarget = entry.id;
    button.setAttribute('role', 'tab');
    button.setAttribute('aria-controls', entry.members.map(panel => panel.id).join(' '));
    entry.button = button;
    const grouped = entry.members.length > 1;
    for (const panel of entry.members) {
      panel.setAttribute('role', 'tabpanel');
      panel.setAttribute('aria-labelledby', button.id);
      panel.dataset.tabPanel = 'true';
      if (grouped) panel.dataset.tabGroupMember = 'true';
      const summary = panel.querySelector?.(':scope > summary');
      if (summary && !grouped) summary.hidden = true;
    }
    button.onclick = () => select(entry.id);
    // Existing views may reveal a detail after an explicit user operation.
    for (const panel of entry.members) {
      panel.addEventListener?.('toggle', () => {
        if (panel.open && !panel.hidden && selected !== entry.id) select(panel.id);
        else if (!collapsible(panel) && selected === entry.id && !panel.hidden && !panel.open) sync();
      });
    }
    nav.append(button);
  }

  const syncTabs = bindTabStrip(nav, panels.map(entry => entry.button), {
    document: doc, scrollPrev, scrollNext, fallback,
  });

  function sync(reveal = false, openIds = expanded()) {
    remembered = openIds;
    const focused=doc.activeElement;
    const owner=panels.find(entry=>focused===entry.button||entry.members.some(panel=>panel.contains?.(focused)));
    const previous = selected;
    const available = panels.filter(visible);
    if (!available.some(entry => entry.id === selected)) selected = available[0]?.id;
    for (const entry of panels) {
      const active = visible(entry) && entry.id === selected;
      entry.button.hidden = entryHidden(entry);
      for (const panel of entry.members) {
        const panelActive = active && !panel.hidden;
        panel.dataset.tabActive = String(panelActive);
        panel.setAttribute('aria-hidden', String(!panelActive));
        if (collapsible(panel)) {
          panel.open = panelActive && remembered.includes(panel.id);
        } else {
          panel.open = panelActive;
        }
      }
    }
    nav.hidden = available.length === 0;
    syncTabs(available.find(entry => entry.id === selected)?.button, reveal || selected !== previous);
    const lostOwner=owner&&(!visible(owner)||(owner.members.some(panel=>panel.contains?.(focused))&&owner.id!==selected));
    if(lostOwner) {
      (available.find(entry=>entry.id===selected)?.button??fallback)?.focus({preventScroll:true});
    }
  }
  function select(id, {focus = false} = {}) {
    const entry = panels.find(item => owns(item, id) && !entryHidden(item));
    if (!entry) return false;
    selected = entry.id;
    const openIds = expanded();
    if (id !== entry.id && folds.some(panel => panel.id === id)) openIds.push(id);
    sync(true, openIds);
    if (focus) entry.button.focus();
    return true;
  }
  // Capability and scope changes use hidden independently of tab selection.
  const observer = typeof globalThis.MutationObserver === 'function'
    ? new globalThis.MutationObserver(() => sync()) : null;
  for (const entry of panels) for (const panel of entry.members) observer?.observe(panel, {attributes: true, attributeFilter: ['hidden']});
  sync();
  return {sync, select, expanded, restoreExpanded, selected: () => selected};
}
