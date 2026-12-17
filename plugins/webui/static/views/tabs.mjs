// Local navigation only: selecting a panel preserves its draft and never sends RPC.
export function createPanelTabs(nav, entries, {document: doc = globalThis.document, more = null, fallback = null, minPrimary = 1} = {}) {
  if (!nav) return {sync() {}, select() { return false; }};
  const panels = entries.map(entry => {
    const members = (entry.ids ?? [entry.id]).map(id => doc.getElementById(id)).filter(Boolean);
    return {...entry, id: entry.id ?? members[0]?.id, panel: members[0], members};
  }).filter(entry => entry.panel);
  const entryHidden = entry => entry.members.every(panel => panel.hidden);
  const owns = (entry, id) => entry.id === id || entry.members.some(panel => panel.id === id);
  let selected = panels.find(entry => entry.members.some(panel => panel.open && !panel.hidden))?.id;
  const collapsible = panel => panel.dataset.tabCollapsible === 'true';
  const expandedState = new WeakMap();
  nav.setAttribute('role', 'tablist');
  nav.replaceChildren();
  const extras = more && doc.createElement('div');
  let userExpanded = false;
  let unified = false;
  let expanded = false;
  let lastPrimary;
  if (extras) {
    extras.id = more.getAttribute('aria-controls');
    extras.className = 'inspector-extra-tabs';
    extras.setAttribute('role', 'presentation');
    more.onclick = () => {
      userExpanded = !expanded;
      if (!userExpanded && panels.some(entry => entry.id === selected && entry.extra)) selected = lastPrimary;
      sync();
    };
  }
  const visible = entry => !entryHidden(entry) && (!extras || !entry.extra || expanded);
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
    button.addEventListener('keydown', event => {
      const keys = ['ArrowLeft', 'ArrowRight', 'ArrowUp', 'ArrowDown', 'Home', 'End'];
      if (!keys.includes(event.key)) return;
      const available = panels.filter(visible);
      if (!available.length) return;
      event.preventDefault();
      const index = available.indexOf(entry);
      const delta = ['ArrowLeft', 'ArrowUp'].includes(event.key) ? -1 : 1;
      const next = event.key === 'Home' ? 0 : event.key === 'End' ? available.length - 1
        : (index + delta + available.length) % available.length;
      select(available[next].id, {focus: true});
    });
    // Existing views may reveal a detail after an explicit user operation.
    for (const panel of entry.members) {
      panel.addEventListener?.('toggle', () => {
        if (collapsible(panel) && panel.dataset.tabActive === 'true' && !panel.hidden) expandedState.set(panel, panel.open);
        if (panel.open && !panel.hidden && selected !== entry.id) select(entry.id);
        else if (!collapsible(panel) && selected === entry.id && !panel.hidden && !panel.open) sync();
      });
    }
    (extras && entry.extra ? extras : nav).append(button);
  }
  if (extras) nav.append(extras);
  function sync() {
    const focused=doc.activeElement;
    const owner=panels.find(entry=>focused===entry.button||entry.members.some(panel=>panel.contains?.(focused)));
    if (extras) {
      const visibleExtras = panels.filter(entry => entry.extra && !entryHidden(entry));
      const visiblePrimary = panels.filter(entry => !entry.extra && !entryHidden(entry));
      const hasExtras = visibleExtras.length > 0;
      const hasPrimary = visiblePrimary.length > 0;
      unified = hasExtras && visiblePrimary.length < minPrimary;
      if (!hasExtras) userExpanded = false;
      const selectedExtraVisible = visibleExtras.some(entry => entry.id === selected);
      expanded = hasExtras && (unified || userExpanded || selectedExtraVisible);
      if (unified) nav.dataset.unified = 'true';
      else delete nav.dataset.unified;
      more.hidden = !hasExtras || !hasPrimary || unified;
      more.setAttribute('aria-expanded', String(expanded));
      more.setAttribute('aria-label', expanded ? '收起更多工具' : '展开更多工具，共 ' + visibleExtras.length + ' 项');
      more.textContent = expanded ? '收起' : '更多 ' + visibleExtras.length;
      extras.hidden = !expanded;
    }
    const available = panels.filter(visible);
    if (!available.some(entry => entry.id === selected)) selected = available[0]?.id;
    if (available.some(entry => entry.id === selected && !entry.extra)) lastPrimary = selected;
    for (const entry of panels) {
      const active = visible(entry) && entry.id === selected;
      entry.button.hidden = entryHidden(entry);
      entry.button.tabIndex = active ? 0 : -1;
      entry.button.setAttribute('aria-selected', String(active));
      for (const panel of entry.members) {
        const panelActive = active && !panel.hidden;
        panel.dataset.tabActive = String(panelActive);
        panel.setAttribute('aria-hidden', String(!panelActive));
        if (collapsible(panel)) {
          if (!expandedState.has(panel)) expandedState.set(panel, panel.open);
          panel.open = panelActive && expandedState.get(panel);
        } else {
          panel.open = panelActive;
        }
      }
    }
    nav.hidden = available.length === 0;
    const lostOwner=owner&&(!visible(owner)||(owner.panel.contains?.(focused)&&owner.id!==selected));
    if(lostOwner||(more&&focused===more&&more.hidden)) {
      (available.find(entry=>entry.id===selected)?.button??fallback)?.focus({preventScroll:true});
    }
  }
  function select(id, {focus = false} = {}) {
    const entry = panels.find(item => owns(item, id) && !entryHidden(item));
    if (!entry) return false;
    if (extras && entry.extra && !unified) userExpanded = true;
    selected = entry.id;
    sync();
    if (focus) entry.button.focus();
    return true;
  }
  // Capability and scope changes use hidden independently of tab selection.
  const observer = typeof globalThis.MutationObserver === 'function'
    ? new globalThis.MutationObserver(sync) : null;
  for (const entry of panels) for (const panel of entry.members) observer?.observe(panel, {attributes: true, attributeFilter: ['hidden']});
  sync();
  return {sync, select, selected: () => selected};
}
