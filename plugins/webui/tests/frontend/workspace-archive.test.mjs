import test from 'node:test';
import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
import {doc,descendants} from './fake-dom.mjs';
import {createWorkspaceArchive} from '../../static/views/workspace-lifecycle.mjs';
import {createSettingsView} from '../../static/views/settings.mjs';
import {createState} from '../../static/state.mjs';

const rows=[{id:'abc-one',name:'示例 A',path:'/PROJECTS/Alpha',manageable:true},
  {id:'xyz-two',name:'示例 B',path:'/projects/beta',manageable:false}];

test('archive confirms each action, keeps shared stores, and removes successful rows only',async t=>{
  const nodes=new Map(), calls=[], prompts=[];
  const get=id=>{
    if(!nodes.has(id)){
      const node=doc.createElement('div');
      node.querySelectorAll=selector=>descendants(node).filter(child=>child.tagName===selector.toUpperCase());
      nodes.set(id,node);
    }
    return nodes.get(id);
  };
  const previous=globalThis.confirm;
  t.after(()=>{globalThis.confirm=previous;});
  globalThis.document={...doc,getElementById:get};
  let accept=false,fail=false;
  globalThis.confirm=message=>{prompts.push(message);return accept;};
  const archive=createWorkspaceArchive({available:()=>true,active:()=>true,scope:()=>1,
    list:async()=>rows.map((row,i)=>({...row,direct:true,revision:2,default:i===1,usage:{bytes:2048,partial:true}})),
    changeArchive:async(row,action)=>{if(fail)throw fail;calls.push([row.id,action]);}});
  await archive.load();
  const output=get('settings-archive-list'),buttons=()=>output.querySelectorAll('button');
  assert.match(output.textContent,/≥ 2.0 KB/);
  assert.deepEqual(buttons().map(node=>node.textContent),['恢复','删除 PA 数据','恢复']);
  await buttons()[0].onclick();await buttons()[1].onclick();
  assert.match(prompts[0],/恢复工作区.*\n\/PROJECTS\/Alpha/);
  assert.match(prompts[1],/无法撤销.*项目目录/);
  assert.deepEqual(calls,[]);
  accept=true;fail=Error('归档状态已变化');
  await buttons()[1].onclick();
  assert.equal(output.children.length,2);
  assert.match(get('settings-archive-status').textContent,/归档状态已变化/);
  fail=Object.assign(Error('workspace cleanup pending'),{data:{code:'workspace_cleanup_pending'}});
  await buttons()[1].onclick();
  assert.deepEqual(buttons().map(node=>node.textContent),['重试清理','恢复']);
  assert.match(get('settings-archive-status').textContent,/未清理完/);
  fail=false;await buttons()[0].onclick();
  assert.match(prompts.at(-1),/继续清理/);
  assert.equal(output.children.length,1);
  await buttons()[0].onclick();
  assert.deepEqual(calls,[[rows[0].id,'delete'],[rows[1].id,'restore']]);
  assert.equal(output.children.length,0);
});

test('archive page searches name, path and UUID; renders loading, no-match, error and empty states',async()=>{
  const nodes=new Map(), opened=[];
  globalThis.document={...doc,getElementById:id=>{
    if(!nodes.has(id)){
      const node=doc.createElement('div');
      node.querySelectorAll=selector=>descendants(node).filter(child=>child.tagName===selector.toUpperCase());
      nodes.set(id,node);
    }
    return nodes.get(id);
  }};
  const get=id=>document.getElementById('settings-archive-'+id);
  let complete, scope=1, response=new Promise(resolve=>{complete=resolve;});
  const archive=createWorkspaceArchive({available:()=>true,active:()=>true,scope:()=>scope,list:()=>response,
    openManagement:async row=>{opened.push(row.id);throw Error('请先保存设置草稿');}});
  const initial=archive.load();
  assert.match(get('status').textContent,/正在加载/);
  assert.equal(get('list').getAttribute('aria-busy'),'true');
  complete(rows);await initial;
  assert.equal(get('list').getAttribute('aria-busy'),'false');
  assert.equal(get('list').children.length,2);
  for(const query of [' 示例 A ','ALPHA','ABC-ONE']){
    get('search').value=query;get('search').oninput();
    assert.equal(get('list').children.length,1);
    assert.match(get('list').textContent,/Alpha/);
  }
  const [button]=get('list').querySelectorAll('button');
  assert.match(button.getAttribute('aria-label'),/示例 A/);
  await button.onclick();
  assert.deepEqual(opened,['abc-one']);
  assert.match(get('status').textContent,/请先保存设置草稿/);
  assert.equal(button.focused,true);
  get('search').value='beta';get('search').oninput();
  assert.equal(get('list').querySelectorAll('button').length,0);
  get('search').value='unmatched';get('search').oninput();
  assert.match(get('status').textContent,/没有匹配/);
  response=Promise.resolve().then(()=>{throw Error('offline');});
  assert.equal(await archive.load(),false);
  // Unknown transport failures are humanized, not echoed as English internals
  // (WDA-004/WDA-008); the archive page adds its own explicit reload action.
  assert.match(get('status').textContent,/无法读取已归档工作区：.+；请重新加载。$/);
  assert.doesNotMatch(get('status').textContent,/offline/);
  response=Promise.resolve([]);scope++;
  archive.sync();await new Promise(resolve=>setImmediate(resolve));
  assert.match(get('status').textContent,/没有已归档/);
  assert.equal(get('search').value,'unmatched');
  archive.clear();assert.equal(get('search').value,'');
});

test('archive settings tab, tab panel, labeled search and status are wired in the static layout',()=>{
  const html=readFileSync(new URL('../../static/index.html',import.meta.url),'utf8');
  assert.match(html,/id="settings-tab-archive"[^>]+role="tab"[^>]+aria-controls="settings-panel-archive"/);
  assert.match(html,/id="settings-panel-archive"[^>]+role="tabpanel"[^>]+aria-labelledby="settings-tab-archive"/);
  assert.match(html,/<label for="settings-archive-search"/);
  assert.match(html,/id="settings-archive-status"[^>]+role="status"/);
});

test('settings can open archive without an active worker; read-only actions never dispatch settings mutations',async t=>{
  const nodes=new Map(), previous=globalThis.document;
  const get=id=>{
    if(!nodes.has(id)){
      const node=doc.createElement('div');
      node.showModal=()=>{node.open=true;};node.close=()=>{node.open=false;};
      nodes.set(id,node);
    }
    return nodes.get(id);
  };
  globalThis.document={...doc,getElementById:get};
  t.after(()=>{globalThis.document=previous;});
  const state=createState();state.authenticated=true;state.workbench=true;
  let reads=0;
  const settings=createSettingsView(state,{rpc:{call(){assert.fail('archive must not require a worker session');}},
    listWorkbenchArchives:async()=>{reads++;return rows;}});
  settings.sync();settings.open();await new Promise(resolve=>setImmediate(resolve));
  assert.equal(settings.activeTab(),'archive');
  assert.equal(get('settings-btn').hidden,false);
  assert.equal(get('settings-panel-archive').hidden,false);
  assert.equal(get('settings-tab-archive').getAttribute('aria-selected'),'true');
  assert.equal(get('settings-save').hidden,true);
  assert.equal(await settings.save(),false);
  assert.equal(await settings.reset(),false);
  assert.equal(reads,1);
  await settings.load();assert.equal(reads,2);
  assert.match(get('settings-archive-list').textContent,/Alpha/);
});
