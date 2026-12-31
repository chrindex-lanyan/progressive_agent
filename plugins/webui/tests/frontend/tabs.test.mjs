import test from 'node:test';
import assert from 'node:assert/strict';
import {Node} from './fake-dom.mjs';
import {createPanelTabs} from '../../static/views/tabs.mjs';

function fixture(){
  const panels=new Map(['first','second','third'].map(id=>{const panel=new Node('details');panel.id=id;panel.open=id==='first';panel.hidden=false;return [id,panel];}));
  const nav=new Node('nav');nav.id='tabs';
  const doc={getElementById:id=>panels.get(id),createElement:tag=>new Node(tag)};
  const tabs=createPanelTabs(nav,[...panels.keys()].map(id=>({id,label:id})),{document:doc});
  return {panels,nav,tabs,doc};
}
test('exactly one selected panel, repeat activation keeps it open and preserves draft',()=>{
  const {panels,nav,tabs}=fixture();panels.get('first').draft='keep';
  assert.equal(tabs.selected(),'first');
  nav.children[1].onclick();nav.children[1].onclick();
  assert.equal(tabs.selected(),'second');
  assert.equal(panels.get('first').dataset.tabActive,'false');
  assert.equal(panels.get('first').draft,'keep');
  assert.equal(panels.get('second').open,true);
  assert.equal(nav.children[1].getAttribute('aria-selected'),'true');
  assert.equal(nav.children[0].tabIndex,-1);
});
test('keyboard navigation skips unavailable panels and supports Home and End',()=>{
  const {panels,nav,tabs}=fixture();panels.get('second').hidden=true;tabs.sync();
  let prevented=0;nav.children[0].dispatch('keydown',{key:'ArrowRight',preventDefault(){prevented++;}});
  assert.equal(tabs.selected(),'third');assert.equal(nav.children[2].focused,true);
  nav.children[2].dispatch('keydown',{key:'Home',preventDefault(){prevented++;}});
  assert.equal(tabs.selected(),'first');assert.equal(prevented,2);
  assert.equal(tabs.select('second'),false);
});
test('capability removal selects an available panel and late toggle cannot reopen a closed one',()=>{
  const {panels,nav,tabs,doc}=fixture();doc.activeElement=nav.children[0];panels.get('first').hidden=true;tabs.sync();
  assert.equal(nav.children[1].focused,true);
  assert.equal(tabs.selected(),'second');assert.equal(nav.children[0].hidden,true);
  panels.get('first').dispatch('toggle');assert.equal(tabs.selected(),'second');
  panels.get('third').open=true;panels.get('third').dispatch('toggle');assert.equal(tabs.selected(),'third');
  for(const panel of panels.values())panel.hidden=true;tabs.sync();assert.equal(nav.hidden,true);
});

test('all tabs stay visible without a more toggle and preserve drafts', () => {
  const main = new Node('details'), extra = new Node('details'), nav = new Node('nav');
  main.open = true; extra.draft = 'kept';
  const panels = {main, extra};
  const tabs = createPanelTabs(nav, [{id:'main',label:'Main'},{id:'extra',label:'Extra'}], {
    document:{getElementById:id=>panels[id],createElement:tag=>new Node(tag)},
  });
  assert.equal(nav.children.length, 2);
  assert.ok(nav.children.every(button => button.hidden === false && button.getAttribute('role') === 'tab'));
  assert.equal(nav.children[1].textContent, 'Extra');
  nav.children[0].dispatch('keydown', {key:'End', preventDefault(){}});
  assert.equal(tabs.selected(), 'extra');
  assert.equal(extra.draft, 'kept');
  assert.equal(extra.open, true);
  assert.equal(main.open, false);
});

test('overflowing tabs expose left/right scroll buttons and hide them when everything fits', () => {
  const panels = Object.fromEntries(['a','b','c'].map(id => {
    const panel = new Node('details'); panel.id = id; panel.open = id === 'a'; panel.hidden = false; return [id, panel];
  }));
  const nav = new Node('nav'); nav.id = 'inspector-nav';
  const prev = new Node('button'), next = new Node('button');
  nav.clientWidth = 240; nav.scrollWidth = 520; nav.scrollLeft = 0;
  const calls = [];
  nav.scrollBy = opts => {
    calls.push(opts);
    nav.scrollLeft = Math.max(0, Math.min(nav.scrollWidth - nav.clientWidth, nav.scrollLeft + opts.left));
    nav.dispatch('scroll');
  };
  createPanelTabs(nav, ['a','b','c'].map(id => ({id, label:id})), {
    document:{getElementById:id=>panels[id],createElement:tag=>new Node(tag)}, scrollPrev:prev, scrollNext:next,
  });
  assert.equal(prev.hidden, false); assert.equal(next.hidden, false);
  assert.equal(prev.disabled, true); assert.equal(next.disabled, false);
  next.onclick();
  assert.deepEqual(calls, [{left:168, behavior:'smooth'}]);
  assert.equal(nav.scrollLeft, 168);
  assert.equal(prev.disabled, false); assert.equal(next.disabled, false);
  nav.scrollLeft = 280; nav.dispatch('scroll');
  assert.equal(prev.disabled, false); assert.equal(next.disabled, true);
  nav.scrollWidth = 240; nav.scrollLeft = 0; nav.dispatch('scroll');
  assert.equal(prev.hidden, true); assert.equal(next.hidden, true);
});

test('selecting an offscreen tab scrolls it into view inside the strip', () => {
  const panels = Object.fromEntries(['a','b','c'].map(id => {
    const panel = new Node('details'); panel.id = id; panel.open = id === 'a'; panel.hidden = false; return [id, panel];
  }));
  const nav = new Node('nav'); nav.id = 'inspector-nav';
  nav.clientWidth = 200; nav.scrollWidth = 500; nav.scrollLeft = 0;
  nav.getBoundingClientRect = () => ({left:100, right:300, width:200});
  const prev = new Node('button'), next = new Node('button');
  const tabs = createPanelTabs(nav, ['a','b','c'].map(id => ({id, label:id})), {
    document:{getElementById:id=>panels[id],createElement:tag=>new Node(tag)}, scrollPrev:prev, scrollNext:next,
  });
  nav.children[2].getBoundingClientRect = () => ({left:380, right:440, width:60});
  assert.equal(tabs.select('c'), true);
  assert.equal(nav.scrollLeft, 148);
  nav.scrollLeft = 0;
  nav.children[0].getBoundingClientRect = () => ({left:60, right:120, width:60});
  assert.equal(tabs.select('a'), true);
  assert.equal(nav.scrollLeft, 0);
});

test('selecting authorization opens only its outer tab and preserves manual child disclosure',()=>{
  const {panels,nav}=fixture();
  const authorization=panels.get('second');
  const child=new Node('details');child.open=false;authorization.append(child);
  nav.children[1].onclick();
  assert.equal(authorization.open,true);
  assert.equal(child.open,false);
  child.open=true;
  nav.children[0].onclick();
  assert.equal(authorization.open,false);
  nav.children[1].onclick();
  assert.equal(authorization.open,true);
  assert.equal(child.open,true);
});

test('grouped tab ids activate all visible member panels and route select by member id', () => {
  const g1 = new Node('details'), g2 = new Node('details'), solo = new Node('details');
  g1.id = 'goal-panel'; g1.open = false; g1.hidden = false;
  g2.id = 'progress-panel'; g2.open = false; g2.hidden = false;
  solo.id = 'task-panel'; solo.open = true; solo.hidden = false;
  const panels = {'goal-panel': g1, 'progress-panel': g2, 'task-panel': solo};
  const nav = new Node('nav'); nav.id = 'inspector-nav';
  const tabs = createPanelTabs(nav, [
    {id: 'task-panel', label: '任务'},
    {id: 'goal-panel', ids: ['goal-panel', 'progress-panel'], label: '目标'},
  ], {document: {getElementById: id => panels[id], createElement: tag => new Node(tag)}});
  assert.equal(tabs.selected(), 'task-panel');
  assert.equal(g1.dataset.tabActive, 'false');
  assert.equal(g2.dataset.tabActive, 'false');
  assert.equal(nav.children[1].getAttribute('aria-controls'), 'goal-panel progress-panel');
  assert.equal(tabs.select('progress-panel'), true);
  assert.equal(tabs.selected(), 'goal-panel');
  assert.equal(g1.dataset.tabActive, 'true');
  assert.equal(g2.dataset.tabActive, 'true');
  assert.equal(g1.dataset.tabGroupMember, 'true');
  assert.equal(g2.dataset.tabGroupMember, 'true');
  assert.equal(solo.dataset.tabActive, 'false');
  g2.hidden = true;
  tabs.sync();
  assert.equal(g1.dataset.tabActive, 'true');
  assert.equal(g2.dataset.tabActive, 'false');
});

test('collapsible grouped panels keep their folded state across tab switches', () => {
  const usage = new Node('details'), activity = new Node('details'),
    approvals = new Node('details'), model = new Node('details');
  usage.id = 'usage-panel'; usage.open = true; usage.hidden = false;
  activity.id = 'activity-details'; activity.open = false; activity.hidden = false;
  approvals.id = 'approvals-panel'; approvals.open = false; approvals.hidden = false;
  approvals.dataset.tabCollapsible = 'true';
  model.id = 'model-panel'; model.open = true; model.hidden = false;
  const panels = {'usage-panel': usage, 'activity-details': activity, 'approvals-panel': approvals, 'model-panel': model};
  const nav = new Node('nav'); nav.id = 'inspector-nav';
  const tabs = createPanelTabs(nav, [
    {id: 'usage-panel', ids: ['usage-panel', 'activity-details', 'approvals-panel'], label: '用量与运行'},
    {id: 'model-panel', label: '模型'},
  ], {document: {getElementById: id => panels[id], createElement: tag => new Node(tag)}});
  assert.equal(tabs.selected(), 'usage-panel');
  assert.equal(usage.open, true);
  assert.equal(activity.open, true, 'non-collapsible grouped members still open with their tab');
  assert.equal(approvals.open, false, 'collapsible group member keeps its default folded state');
  assert.equal(approvals.dataset.tabActive, 'true');

  approvals.open = true; approvals.dispatch('toggle');
  tabs.sync();
  assert.equal(approvals.open, true, 'opening a grouped disclosure survives sync');
  tabs.select('model-panel');
  assert.equal(approvals.open, false, 'inactive grouped disclosure closes with its tab');
  assert.equal(activity.open, false);
  assert.equal(model.open, true);
  assert.equal(tabs.select('approvals-panel'), true);
  assert.equal(tabs.selected(), 'usage-panel');
  assert.equal(approvals.open, true, 'the expanded state is restored when returning');
  assert.equal(activity.open, true);

  approvals.open = false; approvals.dispatch('toggle');
  tabs.sync();
  assert.equal(approvals.open, false, 'closing a grouped disclosure is not undone by sync');
  tabs.select('model-panel');
  assert.equal(tabs.select('usage-panel'), true);
  assert.equal(approvals.open, false, 'a folded state is preserved across tab switches');
  tabs.select('approvals-panel');
  assert.equal(approvals.open,true,'direct navigation reveals a folded panel');
  tabs.select('model-panel');
  const remembered=tabs.expanded();
  assert.deepEqual(remembered,['approvals-panel']);
  tabs.restoreExpanded();
  tabs.select('usage-panel');
  assert.equal(approvals.open,false,'a new session starts folded');
  tabs.restoreExpanded(remembered);
  assert.equal(approvals.open,true,'the original session retains its disclosures');
  // Native details dispatches toggle in a later task. Switching tabs can win the race.
  approvals.open=false;
  tabs.select('model-panel');
  approvals.dispatch('toggle');
  tabs.select('usage-panel');
  assert.equal(approvals.open,false,'a quick tab switch must not undo a click');
  approvals.open=true;
  tabs.sync();
  assert.equal(approvals.open,true,'a capability refresh must not undo a click');
});

test('switching tabs moves focus out of secondary grouped panel members', () => {
  const usage = new Node('details'), approvals = new Node('details'), model = new Node('details');
  usage.id = 'usage-panel'; usage.open = true; usage.hidden = false;
  approvals.id = 'approvals-panel'; approvals.open = true; approvals.hidden = false;
  model.id = 'model-panel'; model.open = false; model.hidden = false;
  const childBtn = new Node('button');
  approvals.append(childBtn);
  approvals.contains = target => target === approvals || target === childBtn;
  const panels = {'usage-panel': usage, 'approvals-panel': approvals, 'model-panel': model};
  const nav = new Node('nav'); nav.id = 'inspector-nav';
  const doc = {
    activeElement: childBtn,
    getElementById: id => panels[id],
    createElement: tag => {
      const n = new Node(tag);
      n.focus = () => { doc.activeElement = n; };
      return n;
    },
  };
  const tabs = createPanelTabs(nav, [
    {id: 'usage-panel', ids: ['usage-panel', 'approvals-panel'], label: '用量与运行'},
    {id: 'model-panel', label: '模型'},
  ], {document: doc});
  tabs.select('model-panel');
  assert.equal(doc.activeElement, nav.children[1], 'focus inside secondary member panel must move to the newly active tab');
});
