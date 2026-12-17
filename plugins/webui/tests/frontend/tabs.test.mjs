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

test('more tools are collapsed, keep drafts and restore the last primary tab',()=>{
  const main = new Node('details'), extra = new Node('details'), nav = new Node('nav'), more = new Node('button');
  main.open = true; extra.draft = 'kept';
  more.setAttribute('aria-controls','extra-tabs');
  const panels = {main,extra};
  const tabs = createPanelTabs(nav,[{id:'main',label:'Main'},{id:'extra',label:'Extra',extra:true}],{
    document:{getElementById:id=>panels[id],createElement:tag=>new Node(tag)},more,
  });
  const group = nav.children[1];
  assert.equal(group.hidden,true);
  nav.children[0].dispatch('keydown',{key:'End',preventDefault(){}});
  assert.equal(tabs.selected(),'main');
  assert.equal(tabs.select('extra'),true);
  assert.equal(group.hidden,false);
  assert.equal(more.getAttribute('aria-expanded'),'true');
  more.onclick();
  assert.equal(group.hidden,true);
  assert.equal(tabs.selected(),'main');
  assert.equal(extra.draft,'kept');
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

test('minPrimary: 2 enters unified 3x3 grid when 1 primary + 8 extras are visible, and auto-exits with dynamic count when >=2 primaries appear',()=>{
  const primaryIds=['model-panel','session-team-panel','goal-panel','task-panel','authorization-panel'];
  const extraIds=['approvals-panel','activity-details','usage-panel','history-panel','management-panel','export-panel','automations-panel','progress-panel'];
  const panels=new Map();
  for(const id of primaryIds){
    const panel=new Node('details');panel.id=id;panel.open=id==='model-panel';panel.hidden=id!=='model-panel';panels.set(id,panel);
  }
  for(const id of extraIds){
    const panel=new Node('details');panel.id=id;panel.open=false;panel.hidden=false;panels.set(id,panel);
  }
  const nav=new Node('nav');nav.id='inspector-nav';
  const more=new Node('button');more.setAttribute('aria-controls','inspector-extra-tabs');
  const doc={getElementById:id=>panels.get(id),createElement:tag=>new Node(tag)};
  const entries=[
    ...primaryIds.map(id=>({id,label:id})),
    ...extraIds.map(id=>({id,label:id,extra:true})),
  ];
  const tabs=createPanelTabs(nav,entries,{document:doc,more,minPrimary:2});
  const group=nav.children.at(-1);
  assert.equal(nav.dataset.unified,'true');
  assert.equal(more.hidden,true);
  assert.equal(group.hidden,false);
  assert.equal(tabs.selected(),'model-panel');
  // Keyboard navigation seamlessly crosses from primary into extras while unified.
  nav.children[0].dispatch('keydown',{key:'ArrowRight',preventDefault(){}});
  assert.equal(tabs.selected(),'approvals-panel');
  nav.children[0].onclick();
  assert.equal(tabs.selected(),'model-panel');
  // Session opens: all 5 primaries become visible -> unified auto-exits, extras collapse with count.
  for(const id of primaryIds)panels.get(id).hidden=false;
  tabs.sync();
  assert.equal(nav.dataset.unified,undefined);
  assert.equal(more.hidden,false);
  assert.equal(group.hidden,true);
  assert.equal(more.getAttribute('aria-expanded'),'false');
  assert.equal(more.getAttribute('aria-label'),'展开更多工具，共 8 项');
  assert.equal(more.textContent,'更多 8');
  // Explicit expand/collapse toggles text between 收起 and 更多 N; the arrow is drawn by CSS.
  more.onclick();
  assert.equal(group.hidden,false);
  assert.equal(more.getAttribute('aria-expanded'),'true');
  assert.equal(more.getAttribute('aria-label'),'收起更多工具');
  assert.equal(more.textContent,'收起');
  more.onclick();
  assert.equal(group.hidden,true);
  assert.equal(more.getAttribute('aria-expanded'),'false');
  assert.equal(more.getAttribute('aria-label'),'展开更多工具，共 8 项');
  assert.equal(more.textContent,'更多 8');
  // Dynamic count reflects hidden extras.
  panels.get('progress-panel').hidden=true;
  tabs.sync();
  assert.equal(more.getAttribute('aria-label'),'展开更多工具，共 7 项');
  assert.equal(more.textContent,'更多 7');
});

test('active extra panel stays expanded when exiting unified mode until user collapses it',()=>{
  const p1=new Node('details'),p2=new Node('details'),e1=new Node('details'),e2=new Node('details');
  p1.id='p1';p1.open=true;p1.hidden=false;
  p2.id='p2';p2.open=false;p2.hidden=true;
  e1.id='e1';e1.open=false;e1.hidden=false;
  e2.id='e2';e2.open=false;e2.hidden=false;
  const panels={p1,p2,e1,e2};
  const nav=new Node('nav');nav.id='inspector-nav';
  const more=new Node('button');more.setAttribute('aria-controls','inspector-extra-tabs');
  const tabs=createPanelTabs(nav,[
    {id:'p1',label:'P1'},{id:'p2',label:'P2'},
    {id:'e1',label:'E1',extra:true},{id:'e2',label:'E2',extra:true},
  ],{document:{getElementById:id=>panels[id],createElement:tag=>new Node(tag)},more,minPrimary:2});
  const group=nav.children.at(-1);
  assert.equal(nav.dataset.unified,'true');
  assert.equal(tabs.select('e1'),true);
  p2.hidden=false;
  tabs.sync();
  assert.equal(nav.dataset.unified,undefined);
  assert.equal(more.hidden,false);
  assert.equal(group.hidden,false);
  assert.equal(more.textContent,'收起');
  assert.equal(tabs.selected(),'e1');
  more.onclick();
  assert.equal(group.hidden,true);
  assert.equal(more.textContent,'更多 2');
  assert.equal(tabs.selected(),'p1');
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
});
