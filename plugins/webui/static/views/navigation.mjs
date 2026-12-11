import {$} from './dom.mjs';

const PANELS = {
  create: {toggle: 'create-session-toggle', panel: 'create-session-form', input: 'session-title'},
  search: {toggle: 'session-search-toggle', panel: 'session-search-panel', input: 'session-search'},
};

/** Compact sidebar disclosure only. It never calls RPC or clears user input. */
export function createSessionNavigation() {
  let open = null, returnPosition = null;
  function sync() {
    for (const [name, ids] of Object.entries(PANELS)) {
      const expanded = open === name;
      $(ids.panel).hidden = !expanded;
      $(ids.toggle).setAttribute('aria-expanded', String(expanded));
    }
    const filtered = $('session-search').value.length > 0 || $('session-lifecycle-filter').value !== 'active';
    const search = $('session-search-toggle');
    search.classList.toggle('has-filter', filtered);
    search.title = filtered ? '搜索会话（有筛选；展开查看详情）' : '搜索会话';
    search.setAttribute('aria-label', filtered ? '搜索会话，有筛选' : '搜索会话');
  }
  function show(name) {
    if (!Object.hasOwn(PANELS, name)) return;
    if(open===name){close(true);return;}
    if(!open) returnPosition={top:$('session-sidebar')?.scrollTop,query:$('session-search').value,filter:$('session-lifecycle-filter').value};
    open=name;
    sync();
    if (open) {
      const sidebar = $('session-sidebar');
      if (sidebar) sidebar.scrollTop = 0;
      $(PANELS[open].input).focus();
    }
  }
  function close(restoreFocus = false) {
    const previous = open;
    open = null;
    sync();
    if (restoreFocus && previous) {
      $(PANELS[previous].toggle).focus();
      const sidebar=$('session-sidebar');
      if(sidebar&&returnPosition&&returnPosition.query===$('session-search').value&&returnPosition.filter===$('session-lifecycle-filter').value)sidebar.scrollTop=returnPosition.top;
    }
    returnPosition=null;
    return previous !== null;
  }
  function bind() {
    $('create-session-toggle').onclick = () => show('create');
    $('session-search-toggle').onclick = () => show('search');
    $('session-search').addEventListener('input', sync);
    $('session-lifecycle-filter').addEventListener('change', sync);
    sync();
  }
  return {show, close, sync, bind, escape: () => close(true)};
}

/** Own sidebar visibility and preserve the existing narrow-window collapse. */
export function createSessionSidebar({onToggle} = {}) {
  const viewport = matchMedia('(max-width:700px)');
  const sidebar = $('session-sidebar'), toggle = $('sidebar-toggle');
  const close = $('sidebar-close'), resizer = $('sidebar-resizer');
  const isOpen = () => !sidebar.classList.contains('collapsed');
  function setOpen(open) {
    const restoreFocus = !open && sidebar.contains(document.activeElement);
    sidebar.classList.toggle('collapsed', !open);
    if (resizer) resizer.hidden = !open;
    toggle.setAttribute('aria-expanded', String(open));
    toggle.setAttribute('aria-label', open ? '收起工作区导航' : '展开工作区导航');
    toggle.title = open ? '收起工作区导航' : '展开工作区导航';
    onToggle?.(open);
    if (restoreFocus) toggle.focus();
  }
  function reset() { setOpen(!viewport.matches); }
  function bind() {
    toggle.onclick = () => setOpen(!isOpen());
    close.onclick = () => { setOpen(false); toggle.focus(); };
    viewport.addEventListener('change', reset);
    reset();
  }
  function afterSelection() { if (viewport.matches && isOpen()) setOpen(false); }
  function escape() {
    if (!isOpen() || (!viewport.matches && !sidebar.contains(document.activeElement))) return false;
    setOpen(false);
    return true;
  }
  return {bind, reset, afterSelection, escape, isOpen};
}
