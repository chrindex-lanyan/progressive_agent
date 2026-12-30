import test from 'node:test';
import assert from 'node:assert/strict';
import {doc, Node, descendants} from './fake-dom.mjs';
import {createChangesView} from '../../static/views/changes.mjs';
import {collectTurnChanges} from '../../static/views/turn-changes.mjs';
import {editSections,parsePatch,renderDiff} from '../../static/renderers/change-diff.mjs';

function fixture(call,isVisible) {
  const fields = new Map();
  const document = {...doc, createElement:tag=>Object.assign(new Node(tag), {style:{}}),
    createDocumentFragment:()=>new Node('fragment'),
    getElementById(id) {
      if (!fields.has(id)) {
        const node = new Node('div');
        node.classList = {toggle:(name,active)=>{node.className=active?name:'';}};
        node.querySelectorAll = () => node.children.filter(child => child.tagName === 'BUTTON');
        fields.set(id,node);
      }
      return fields.get(id);
    }};
  const state = {session:{id:'s1'}, capabilities:new Set(['workspace.git.status','workspace.git.diff'])};
  const view = createChangesView(state,{document,rpc:{call},isVisible});
  view.sync();
  return {document,state,view,get:id=>document.getElementById('changes-'+id)};
}
const tick = () => new Promise(resolve => setImmediate(resolve));

const indexButtons = list => descendants(list).filter(el=>el.className.includes('change-index '));
const stagedFiles = [
  {group:'staged',path:'src/current.rs',status:'M'},
  {group:'staged',path:'docs/新说明.md',old_path:'docs/原说明.md',status:'R'},
  {group:'unstaged',path:'src/current.rs',status:'M'},
];

test('stage and unstage single paths once, then follow the same file across groups',async()=>{
  const writes = [];
  let finish;
  const {state,view,get} = fixture(async (method,params)=>{
    if (method==='workspace.git.status') return {branch:'main',index_token:'t'+writes.length,
      files:[{path:'-a [1]',status:'M',group:writes.length===1?'staged':'unstaged'}]};
    if (method==='workspace.git.diff') return {patch:'@@ -1 +1 @@\n-old\n+'+params.group+'\n'};
    writes.push(params);
    return new Promise(resolve=>{ finish=resolve; });
  });
  state.capabilities.add('workspace.git.write');
  view.select('git');
  await tick();
  descendants(get('list')).find(el=>el.dataset.key).click();
  await tick();
  const button = indexButtons(get('list'))[0];
  assert.equal(button.getAttribute('aria-label'),'暂存 -a [1]');
  button.click();
  button.click();
  assert.deepEqual(writes,[{action:'stage',path:'-a [1]',index_token:'t0'}]);
  finish({});
  await tick();
  assert.match(get('body').textContent,/staged/);
  assert.doesNotMatch(get('body').textContent,/unstaged/);
  const remove = indexButtons(get('list'))[0];
  assert.equal(remove.title,'取消暂存 -a [1]');
  remove.click();
  finish({});
  await tick();
  assert.deepEqual(writes[1],{action:'unstage',path:'-a [1]',index_token:'t1'});
  assert.match(get('body').textContent,/unstaged/);
});

test('commit review includes filtered-out renames, excludes unstaged edits and needs explicit confirmation',async()=>{
  const writes=[];
  const {state,view,get}=fixture(async(method,p)=>{
    if(method==='workspace.git.status')return {branch:'main',index_token:'preview',files:stagedFiles};
    writes.push(p);
    return {commit:'0123456789'};
  });
  state.capabilities.add('workspace.git.write');
  view.select('git');
  await tick();
  get('filter').value='src/';
  get('filter').oninput();
  assert.doesNotMatch(get('list').textContent,/docs/);
  get('commit').click();
  assert.match(get('destination').textContent,/main/);
  assert.match(get('list').textContent,/docs\/原说明.md → docs\/新说明.md/);
  assert.doesNotMatch(get('list').textContent,/未暂存/);
  assert.equal(indexButtons(get('list')).length,0);
  assert.equal(get('confirm').disabled,true);
  get('message').value='  做好记录  ';
  get('message').oninput();
  get('cancel').click();
  assert.doesNotMatch(get('list').textContent,/docs/);
  assert.equal(writes.length,0);
  get('commit').click();
  assert.equal(get('confirm').disabled,false);
  get('confirm').click();
  get('confirm').click();
  await tick();
  assert.deepEqual(writes,[{action:'commit',index_token:'preview',message:'做好记录'}]);
  assert.equal(get('editor').hidden,true);
  assert.equal(get('message').value,'');
  assert.match(get('feedback').textContent,/01234567/);
});

test('old helpers, read-only workspaces and truncated indexes have no Git write controls',async()=>{
  let data={branch:'main',files:stagedFiles};
  const {state,view,get}=fixture(async()=>data);
  view.select('git');
  for(const [capability,index_token,truncated] of [[false,'t',false],[true,undefined,false],[true,'t',true]]){
    if(capability)state.capabilities.add('workspace.git.write');
    data={...data,index_token,truncated};
    get('refresh').click();
    await tick();
    assert.equal(get('commit').hidden,true);
    assert.equal(indexButtons(get('list')).length,0);
  }
});

test('a changed index closes the review without losing the message or reusing its confirmation',async()=>{
  let token='base', writes=0;
  const {state,view,get}=fixture(async method=>{
    if(method==='workspace.git.status')return {branch:'main',index_token:token,files:stagedFiles};
    writes++;
    throw Object.assign(new Error('git_index_changed'),{data:{code:'git_index_changed'}});
  });
  state.capabilities.add('workspace.git.write');
  view.select('git');
  await tick();
  get('commit').click();
  get('message').value='draft';
  get('message').oninput();
  token='changed';
  get('confirm').click();
  await tick();
  assert.equal(get('editor').hidden,true);
  assert.equal(get('message').value,'draft');
  assert.match(get('feedback').textContent,/重新核对/);
  get('confirm').click();
  assert.equal(writes,1);
});

test('a late SSH write cannot refresh or clear the next workspace',async()=>{
  let finish,reads=0;
  const {state,view,get}=fixture(async method=>{
    if(method==='workspace.git.status')return {branch:'main',index_token:'t'+(++reads),files:stagedFiles};
    return new Promise(resolve=>{ finish=resolve; });
  });
  state.capabilities.add('workspace.git.write');
  view.select('git');
  await tick();
  get('commit').click();
  get('message').value='first';
  get('confirm').click();
  view.reset();
  view.select('git');
  await tick();
  get('commit').click();
  assert.equal(get('message').value,'');
  get('message').value='second';
  finish({commit:'123456789'});
  await tick();
  assert.equal(reads,2);
  assert.equal(get('message').value,'second');
  assert.equal(get('editor').hidden,false);
});

test('a lost SSH reply keeps the uncertainty and draft visible after refreshing the index',async()=>{
  let writes=0;
  const {state,view,get}=fixture(async method=>{
    if(method==='workspace.git.status')return {branch:'main',index_token:'state'+writes,files:writes?[]:stagedFiles};
    writes++;
    throw Object.assign(new Error('lost reply'),{data:{code:'remote_effect_unknown',effect:'unknown'}});
  });
  state.capabilities.add('workspace.git.write');
  view.select('git');
  await tick();
  get('commit').click();
  get('message').value='matched draft';
  get('confirm').click();
  await tick();
  assert.equal(writes,1);
  assert.equal(get('editor').hidden,true);
  assert.equal(get('message').value,'matched draft');
  assert.match(get('feedback').textContent,/无法确认|结果未确认/);
  assert.match(get('list').textContent,/没有改动/);
});

test('a refresh while reviewing never switches the confirmation to a different index',async()=>{
  let token='one', writes=0;
  const {state,view,get}=fixture(async method=>{
    if(method==='workspace.git.status')return {branch:'main',index_token:token,files:stagedFiles};
    writes++;
  });
  state.capabilities.add('workspace.git.write');
  view.select('git');
  await tick();
  get('commit').click();
  get('message').value='keep me';
  token='two';
  get('refresh').click();
  await tick();
  get('confirm').click();
  assert.equal(writes,0);
  assert.equal(get('editor').hidden,true);
  assert.match(get('feedback').textContent,/重新核对/);
  assert.equal(get('message').value,'keep me');
});

test('opening the commit review replaces current disk contents with the staged diff',async()=>{
  const {state,view,get}=fixture(async(method,p)=>{
    if(method==='workspace.git.status')return {branch:'main',index_token:'base',files:stagedFiles};
    if(method==='workspace.files.read')return {encoding:'utf8',content:'unstaged only'};
    assert.equal(p.group,'staged');
    return {patch:'@@ -1 +1 @@\n-old\n+reviewed version\n'};
  });
  state.capabilities.add('workspace.git.write');
  view.select('git');
  await tick();
  descendants(get('list')).find(n=>n.dataset.key==='staged:src/current.rs').click();
  await tick();
  get('source').click();
  await tick();
  assert.match(get('body').textContent,/unstaged only/);
  get('commit').click();
  await tick();
  assert.match(get('body').textContent,/reviewed version/);
  assert.doesNotMatch(get('body').textContent,/unstaged only/);
});

test('an SSH write failure survives a visit to the file tree, but not a workspace reset',async()=>{
  let fail;
  const {state,view,get}=fixture(async method=>{
    if(method==='workspace.git.status')return {branch:'main',index_token:'base',files:stagedFiles};
    return new Promise((resolve,reject)=>{fail=reject;});
  });
  state.capabilities.add('workspace.git.write');
  view.select('git');
  await tick();
  get('commit').click();
  get('message').value='reviewed';
  get('confirm').click();
  view.select('tree');
  fail(Object.assign(new Error('lost'),{data:{code:'remote_effect_unknown'}}));
  await tick();
  view.select('git');
  await tick();
  assert.equal(get('feedback').hidden,false);
  assert.match(get('feedback').textContent,/提交结果未确认/);
  assert.equal(get('message').value,'reviewed');
  view.reset();
  view.select('git');
  await tick();
  assert.equal(get('feedback').hidden,true);
  assert.equal(get('message').value,'');
});

test('a file beyond the commit list cap still opens through the exact historical path',async()=>{
  const {view,state,get}=fixture(async(method,p)=>{
    if(p.action==='history') return {commits:[{id:'tip',subject:'import',date:'today',author:'a'}]};
    if(p.file) {
      assert.deepEqual([p.file.path,p.file.range],['z.rs','base..tip']);
      return {patch:'@@ -0,0 +1 @@\n+found\n'};
    }
    return {range:'base..tip',files:[{path:'a.rs',group:'committed',status:'M'}],truncated:true};
  });
  state.capabilities.add('workspace.git.review');
  view.openHistory('z.rs');
  await tick();
  assert.match(get('body').textContent,/found/);
});

test('the next page stays on the original history while a new commit lands',async()=>{
  const requests=[];
  const {view,state,get}=fixture(async(method,p)=>{
    if(p.action!=='history') return {range:'a..b',files:[]};
    requests.push(p);
    return {head:'abc',commits:[{id:p.skip?'older':'abc',subject:'test',date:'today',author:'a'}],more:!p.skip};
  });
  state.capabilities.add('workspace.git.review');
  view.openHistory('a');
  await tick();
  get('older').click();
  await tick();
  assert.equal(requests[1].head,'abc');
  get('refresh').click();
  await tick();
  assert.equal(requests[2].head,undefined);
  assert.equal(requests[2].skip,0);
});

test('a run staging the selected file keeps the preview on that path',async()=>{
  let staged=false;
  const {view,state,get}=fixture(async(method,p)=>{
    if(method==='workspace.git.status') return {files:[{path:'a',group:staged?'staged':'unstaged',status:'M'}]};
    return {patch:'@@ -1 +1 @@\n-a\n+'+p.group+'\n'};
  });
  state.data={active_run_id:'r'};
  view.sync();
  view.select('git');
  await tick();
  get('list').querySelectorAll('button')[0].click();
  await tick();
  staged=true;
  state.data.active_run_id=null;
  view.sync();
  await tick();
  assert.match(get('body').textContent,/\+?staged/);
  assert.doesNotMatch(get('body').textContent,/unstaged/);
});

test('file history opens the matching path, handles renames and clears the path on exit', async()=>{
  const requests=[];
  const {view,state,get}=fixture(async(method,p)=>{
    requests.push(p);
    if (p.action==='history')return {commits:[{id:'abc',subject:'move file',author:'a',date:'2026-01-01'}]};
    if (p.file)return {patch:'@@ -1 +1 @@\n-old\n+renamed\n'};
    return {range:'a..abc',files:[
      {path:'other',group:'committed',status:'M'},
      {path:'new.txt',old_path:'old.txt',group:'committed',status:'R'},
    ]};
  });
  state.capabilities.add('workspace.git.review');
  view.openHistory('old.txt');
  await tick();
  assert.equal(requests[0].path,'old.txt');
  assert.equal(requests[2].file.path,'new.txt');
  assert.equal(requests[2].file.old_path,'old.txt');
  assert.match(get('body').textContent,/renamed/);
  assert.equal(get('list').hidden,true);
  assert.equal(get('summary').hidden,true);
  assert.equal(get('list').querySelectorAll('button').length,1);
  get('all').click();
  await tick();
  assert.equal(requests[3].path,undefined);
  assert.equal(get('list').hidden,false);
  assert.equal(get('list').querySelectorAll('button').length,2);
  get('list').querySelectorAll('button')[0].click();
  get('log').click();
  await tick();
  assert.equal(get('path').textContent,'other');
  view.reset();
  assert.equal(get('path').textContent,'');
});

test('completed runs refresh a visible Git view once and defer hidden SSH reads',async()=>{
  let count=0,visible=true;
  const {view,state,get}=fixture(async method=>{
    if(method==='workspace.git.status'){
      count++;
      return {files:[{group:'unstaged',path:'a',status:'M'}]};
    }
    return {patch:'@@ -1 +1 @@\n-old\n+revision '+count+'\n'};
  },()=>visible);
  state.data={active_run_id:'r1',runs:[{id:'r1'}]};
  view.sync();
  view.select('git');
  await tick();
  get('list').querySelectorAll('button')[0].click();
  state.data.active_run_id=null;
  view.sync();view.sync();
  await tick();
  assert.equal(count,2);
  assert.match(get('body').textContent,/revision 2/);
  visible=false;
  state.data.runs.push({id:'r2'});
  view.sync();view.sync();
  assert.equal(count,2);
  visible=true;
  view.sync();view.sync();
  await tick();
  assert.equal(count,3);
  view.select('turn');
  state.data.runs.push({id:'r3'});
  view.sync();
  assert.equal(count,3);
});

test('file navigation follows filtered paths and preserves hunk navigation',async()=>{
  const reads=[];
  const {view,get}=fixture(async(method,p)=>{
    if(method==='workspace.git.status')return {files:[
      {path:'src/a',group:'unstaged',status:'M'},
      {path:'other',group:'unstaged',status:'M'},
      {path:'new',old_path:'src/b',group:'staged',status:'R'},
    ]};
    reads.push(p.path);
    return {patch:'@@ -1 +1 @@\n-x\n+y\n@@ -8 +8 @@\n-a\n+b\n'};
  });
  view.select('git');
  await tick();
  const filter=get('filter');
  filter.value='SRC\\';
  filter.oninput();
  assert.match(get('summary').textContent,/2 \/ 3 个文件/);
  assert.equal(get('list').querySelectorAll('button').length,2);
  get('file-prev').click();
  get('file-next').click();
  await tick();
  assert.deepEqual(reads,['new','src/a']);
  assert.equal(get('prev').hidden,false);
  filter.value='absent';
  filter.oninput();
  assert.equal(get('preview').hidden,true);
  assert.equal(get('file-next').disabled,true);
  view.updateTurns([{key:'t',label:'turn',files:['a','b'].map(path=>({key:path,path,parts:[{old:'x',next:path}]}))}]);
  view.select('turn');
  assert.equal(filter.value,'');
  get('file-next').click();
  assert.match(get('body').textContent,/a/);
});

test('workspace totals count distinct paths and mark uncounted files without loading their contents',async()=>{
  const {view,get}=fixture(async method=>{
    assert.equal(method,'workspace.git.status');
    return {files:[
      {path:'a',group:'staged',status:'M',lines:{added:4,removed:3}},
      {path:'a',group:'unstaged',status:'M',lines:{added:1,removed:0}},
      {path:'file',group:'untracked',status:'?'},
    ]};
  });
  view.select('git');
  await tick();
  assert.equal(get('scope').hidden,true);
  assert.match(get('summary').textContent,/2 个文件1 个未跟踪\+5−3/);
  view.select('turn');
  assert.equal(get('summary').hidden,true);
});

test('preview counts reflect the fetched patch, not a stale working tree or a partial patch',async()=>{
  let truncated=false;
  const {view,get}=fixture(async method=>method==='workspace.git.status'
    ? {files:[{path:'a',group:'unstaged',status:'M',lines:{added:4,removed:3}}]}
    : {patch:'@@ -1 +1 @@\n-before\n+after\n',truncated});
  view.select('git');
  await tick();
  get('list').querySelectorAll('button')[0].click();
  await tick();
  assert.equal(get('stat').textContent,'+1−1');
  truncated=true;
  get('diff').click();
  await tick();
  assert.equal(get('stat').textContent,'');
});

test('staged renames count only actual edits and work with older SSH helpers',async()=>{
  let legacy=false;
  const {view,get}=fixture(async method=>{
    if(method==='workspace.git.status')return {files:[stagedFiles[1]]};
    return legacy ? {patch:'@@ -0,0 +1,2 @@\n+unchanged\n+after\n'}
      : {old_path:'docs/原说明.md',patch:'@@ -1 +1 @@\n-before\n+after\n'};
  });
  view.select('git');
  await tick();
  get('list').querySelectorAll('button')[0].click();
  await tick();
  assert.equal(get('stat').textContent,'+1−1');
  assert.match(get('body').textContent,/重命名自 docs\/原说明.md/);
  assert.doesNotMatch(get('body').textContent,/目标文件内容/);
  legacy=true;
  get('diff').click();
  await tick();
  assert.equal(get('stat').textContent,'');
  assert.match(get('body').textContent,/以下显示目标文件内容/);
});

test('history of a staged rename opens the source path still in HEAD',async()=>{
  let requested;
  const {state,view,get}=fixture(async(method,p)=>{
    if(method==='workspace.git.status')return {files:[stagedFiles[1]]};
    if(p.action==='history'){requested=p.path;return {commits:[]};}
    return {old_path:'docs/原说明.md',patch:'rename from docs/原说明.md\nrename to docs/新说明.md\n'};
  });
  state.capabilities.add('workspace.git.review');
  view.select('git');
  await tick();
  get('list').querySelectorAll('button')[0].click();
  await tick();
  get('log').click();
  await tick();
  assert.equal(requested,'docs/原说明.md');
});

test('review pages select a commit or a cached base and request the matching historical patch',async()=>{
  const calls=[];
  const {state,view,get}=fixture(async(method,p)=>{
    if(method==='workspace.git.status')return {files:[]};
    assert.equal(method,'workspace.git.review');
    calls.push(p);
    if(p.action==='history')return {commits:[{id:p.skip?'first':'latest',subject:'<img>',author:'user',date:'2026-01-01'}],more:!p.skip};
    if(p.action==='branches')return {branches:['refs/heads/dev','refs/heads/main','refs/remotes/origin/next']};
    if(p.file)return {patch:'@@ -1 +1 @@\n-before\n+after\n'};
    return {range:'a..b',files:[{path:'a',status:'M',group:'committed',lines:{added:1,removed:1}}]};
  });
  state.capabilities.add('workspace.git.review');
  view.select('git');
  await tick();
  const change=async(id,value)=>{get(id).value=value;get(id).onchange();await tick();};
  await change('scope','history');
  assert.deepEqual(calls.at(-1).target,{commit:'latest'});
  get('older').click();
  await tick();
  assert.equal(calls.at(-2).skip,1);
  assert.equal(get('older').disabled,true);
  get('list').querySelectorAll('button')[0].click();
  await tick();
  assert.equal(calls.at(-1).file.range,'a..b');
  assert.equal(calls.at(-1).target.commit,'first');
  assert.match(get('body').textContent,/after/);
  get('newer').click();
  await tick();
  assert.equal(get('target').value,'latest');
  await change('scope','branches');
  assert.equal(get('preview').hidden,true);
  assert.equal(get('older').hidden,true);
  assert.deepEqual(calls.at(-1).target,{branch:'refs/heads/main'});
  await change('target','refs/remotes/origin/next');
  assert.deepEqual(calls.at(-1).target,{branch:'refs/remotes/origin/next'});
  view.reset();
  assert.equal(get('scope').value,'worktree');
  assert.equal(get('target').children.length,0);
});

test('a late SSH history page cannot replace the branch comparison',async()=>{
  let finish;
  const {view,state,get}=fixture(async(method,p)=>{
    if(method==='workspace.git.status') return {files:[]};
    if(p.action==='history')return new Promise(resolve=>{finish=resolve;});
    if(p.action==='branches')return {branches:['refs/heads/base']};
    return {files:[{group:'committed',status:'D',path:'gone'}],range:'a..b'};
  });
  state.capabilities.add('workspace.git.review');
  view.select('git');
  await tick();
  get('scope').value='history';
  get('scope').onchange();
  get('scope').value='branches';
  get('scope').onchange();
  await tick();
  finish({commits:[]});
  await tick();
  assert.equal(get('target').value,'refs/heads/base');
  assert.match(get('list').textContent,/gone/);
});

test('file tabs share keyboard navigation, keep one focus stop and skip unavailable Git',async()=>{
  let loads=0;
  const {view,state,get,document}=fixture(async()=>{loads++;return {files:[]};});
  const press=(id,key)=>get(id).dispatch('keydown',{key,preventDefault(){}});
  assert.equal(get('tree').tabIndex,0);
  press('tree','ArrowRight');
  assert.equal(get('turn').getAttribute('aria-selected'),'true');
  assert.equal(get('turn').focused,true);
  assert.equal(get('tree-pane').hidden,true);
  press('turn','End');
  get('git').click();
  await tick();
  assert.equal(loads,1);
  assert.deepEqual(['tree','turn','git'].map(id=>get(id).tabIndex),[-1,-1,0]);
  assert.equal(get('pane').getAttribute('aria-labelledby'),'changes-git');
  document.activeElement=get('git');
  state.capabilities.clear();
  view.sync();
  assert.equal(get('git').hidden,true);
  assert.equal(get('tree').focused,true);
  assert.equal(get('tree-pane').hidden,false);
  press('tree','ArrowLeft');
  assert.equal(get('turn').tabIndex,0);
  press('turn','Home');
  assert.equal(get('tree').tabIndex,0);
  assert.equal(loads,1);
});

test('returning to a file tab restores its own selection only within the same scope',async()=>{
  const {view,state,get}=fixture(async method=>{
    if(method==='workspace.git.status')return {files:[{path:'a.rs',group:'staged',status:'M'}]};
    if(method==='workspace.files.read')return {encoding:'utf8',content:'current disk'};
    return {patch:'@@ -1 +1 @@\n-old\n+git diff\n'};
  });
  const turn={key:'t',label:'第一轮',files:[{key:'a.rs',path:'a.rs',parts:[{old:'a',next:'turn diff'}]}]};
  view.updateTurns([turn]);
  get('turn').click();
  get('list').children[0].click();
  get('source').click();
  get('git').click();
  await tick();
  get('list').querySelectorAll('button')[0].click();
  await tick();
  get('turn').click();
  await tick();
  assert.match(get('body').textContent,/current disk/);
  get('tree').click();
  get('git').click();
  await tick();
  assert.match(get('body').textContent,/git diff/);
  state.session={id:'another'};
  view.updateTurns([turn]);
  get('turn').click();
  assert.equal(get('preview').hidden,true);
  view.reset();
  get('git').click();
  await tick();
  assert.equal(get('preview').hidden,true);
});

test('unified diff reads hunk line numbers, including literal +++ and --- content, without parsing HTML', () => {
  const parts = parsePatch('diff --git a/f b/f\n--- a/f\n+++ b/f\n@@ -12,2 +8,2 @@ fn\n keep\n---old\n+++<img>\n\\ No newline at end of file\n@@ -41 +37 @@\n-a\n+b\n');
  assert.equal(parts.length,2);
  assert.deepEqual(parts[0].rows.slice(0,3),[
    {op:' ',left:12,right:8,text:'keep'}, {op:'-',left:13,right:null,text:'--old'},
    {op:'+',left:null,right:9,text:'++<img>'},
  ]);
  assert.equal(parts[1].rows[1].right,37);
  const {document,get} = fixture();
  const stats = renderDiff(document,'file.rs',parts,get('body'));
  assert.deepEqual([stats.added,stats.removed],[2,2]);
  assert.equal(descendants(get('body')).some(n=>n.tagName==='IMG'),false);
});

test('model edits show changed lines and distinguish missing prior content from a new file', () => {
  const [edit,write,create] = editSections({parts:[
    {old:'a\nb\nc\nd\ne',next:'a\nB\nc\nD\ne',seq:'123'},
    {old:null,next:'a\nb\n'},
    {old:'',next:'a\nb\n'},
  ]});
  assert.match(edit.title,/相对行号/);
  assert.deepEqual(edit.rows.map(row=>row.op),[' ','-','+',' ','-','+',' ']);
  assert.equal(write.rows.some(r=>r.op==='+'),false);
  assert.deepEqual(create.rows.map(r=>r.right),[1,2]);
  assert.deepEqual(create.rows.map(r=>r.op),['+','+']);
  const [large] = editSections({parts:[{old:'x\n'.repeat(5000),next:'y\n'.repeat(5000)}]});
  assert.equal(large.rows.length,10000);
});

test('the persistent list separates staged and unstaged edits and ignores a stale SSH response', async () => {
  let finish;
  const {get,view} = fixture(async (method,params)=>{
    if (method==='workspace.git.status') return {branch:'feature',files:[
      {group:'staged',path:'src/a.rs',status:'M'},
      {group:'unstaged',path:'src/a.rs',status:'M'},
    ]};
    if (method==='workspace.files.read') return {encoding:'utf8',content:'current'};
    assert.equal(method,'workspace.git.diff');
    if (params.group==='unstaged') return new Promise(resolve=>{finish=resolve;});
    return {patch:'@@ -1 +1 @@\n-old\n+staged\n'};
  });
  view.select('git');
  await tick();
  const rows = get('list').querySelectorAll('button');
  assert.equal(rows.length,2);
  rows[0].click();
  rows[1].click();
  await tick();
  finish({patch:'@@ -1 +1 @@\n-old\n+late\n'});
  await tick();
  assert.match(get('body').textContent,/staged/);
  assert.doesNotMatch(get('body').textContent,/late/);
  get('source').click();
  await tick();
  assert.match(get('body').textContent,/current/);
  assert.equal(get('list').querySelectorAll('button')[1],rows[1]);
  assert.equal(rows[1].getAttribute('aria-pressed'),'true');
  get('refresh').click();
  await tick();
  assert.match(get('body').textContent,/current/);
  view.reset();
  assert.equal(get('body').textContent,'');
  assert.equal(get('list').children.length,0);
});

test('the change badge and unselected list follow the latest edited turn together',()=>{
  const {view,get}=fixture(()=>assert.fail('counting changes must not make a request'));
  const turn=(key,...paths)=>({key,label:key,files:paths.map(path=>({path,key:path,status:'M'}))});
  const first=turn('first','a.rs','b.rs','c.rs'), next=turn('next','d.rs');
  view.updateTurns([first]);
  view.select('turn');
  assert.equal(get('count').textContent,'3');
  view.updateTurns([next,first]);
  assert.equal(get('count').textContent,'1');
  assert.equal(get('round').value,'next');
  assert.equal(get('list').children.length,1);
  view.updateTurns([turn('next','d.rs','e.rs'),first]);
  assert.equal(get('count').textContent,'2');
  assert.equal(get('list').children.length,2);
  get('round').value='first';
  get('round').onchange();
  assert.equal(get('count').textContent,'3');
  assert.match(get('count').title,/first/);
  view.updateTurns([turn('third','f.rs'),next,first]);
  assert.equal(get('round').value,'first');
  assert.equal(get('count').textContent,'3');
  assert.equal(get('list').children.length,3);
  view.reset();
  assert.equal(get('count').hidden,true);
  assert.equal(get('count').title,'');
});

test('opening a transcript file counts the reviewed turn, even while it is pinned across paging',()=>{
  const {view,get}=fixture();
  const file=path=>({path,key:path,status:'M',parts:[{old:'old',next:path}]});
  const previous={key:'prev',label:'earlier',files:[file('a.rs'),file('b.rs')]};
  const latest={key:'new',label:'new',files:[file('new.rs')]};
  view.updateTurns([latest,previous]);
  assert.equal(get('count').textContent,'1');
  view.open(previous,previous.files[0]);
  assert.equal(get('count').textContent,'2');
  view.updateTurns([latest]);
  assert.equal(get('count').textContent,'2');
  assert.equal(get('round').value,'prev');
  view.updateTurns([]);
  assert.equal(get('count').hidden,false);
  assert.equal(get('count').textContent,'2');
  view.open(latest,latest.files[0]);
  assert.equal(get('count').textContent,'1');
});

test('a selected turn survives history paging and keeps the source tab across another edit', async () => {
  const {get,view}=fixture(async()=>({encoding:'utf8',content:'current disk'}));
  const turn = (key,rev)=>({key,label:key,files:[{
    path:'x.rs',key:'x.rs',revision:rev,parts:[{old:'a',next:key}],
  }]});
  view.updateTurns([turn('first',1)]);
  view.select('turn');
  get('list').children[0].click();
  get('source').click();
  view.updateTurns([turn('first',2)]);
  await tick();
  assert.match(get('body').textContent,/current disk/);
  get('diff').click();
  view.updateTurns([turn('other',3)]);
  assert.equal(get('round').value,'first');
  assert.match(get('body').textContent,/first/);
  assert.doesNotMatch(get('body').textContent,/other/);
});

test('conflicts and changes to newline endings are explicit', async () => {
  const {get,view}=fixture(async()=>({files:[{status:'U',group:'unstaged',path:'x'}]}));
  view.select('git');
  await tick();
  get('list').querySelectorAll('button')[0].click();
  assert.match(get('body').textContent,/合并冲突/);
  const [change] = editSections({parts:[{old:'line',next:'line\n'}]});
  assert.match(change.title,/无换行 → LF/);
});

test('only mixed line endings need labels inside a diff block',()=>{
  const [git]=parsePatch('@@ -1,2 +1,2 @@\n-a\r\n+a\n b\r\n');
  const [edit]=editSections({parts:[{old:'a\r\nb\n',next:'a\nb\n'}]});
  for(const section of [git,edit]){
    assert.deepEqual(section.rows.map(r=>r.ending),['CRLF','LF',undefined]);
    assert.deepEqual(section.rows.map(r=>r.text),['a','a','b']);
  }
  const [normal]=parsePatch('@@ -1 +1 @@\n-a\r\n+b\r\n');
  assert.ok(normal.rows.every(r=>!r.ending));
  const {document,get}=fixture();
  renderDiff(document,'a.txt',[git],get('body'));
  assert.match(get('body').textContent,/CRLF.*LF/);
});

test('backfilling a partial turn preserves selection without pinning a duplicate',()=>{
  const {view,get}=fixture();
  const user={key:'u',segmentIndex:0,row:{item:{event_id:'u'}},turnMeta:{userTurn:true,turnIndex:3}};
  const write=(id,path)=>({key:id,segmentIndex:0,turnMeta:{},row:{
    source:{event_id:'c'+id,seq:id,message:{role:'assistant'}},
    call:{function:{name:'file.write',arguments:JSON.stringify({path,content:'version '+id})}},
    result:{event_id:'r'+id,seq:id,message:{content:JSON.stringify({status:'completed',effect:'confirmed'})}},
  }});
  const op=write(2,'two.rs');
  view.updateTurns(collectTurnChanges([op]));
  assert.equal(get('count').textContent,'1+');
  assert.match(get('count').title,/已加载/);
  view.select('turn');
  get('list').children[0].click();
  view.updateTurns(collectTurnChanges([user,write(1,'one.rs'),op,write(3,'two.rs')]));
  assert.equal(get('count').textContent,'2');
  assert.doesNotMatch(get('count').title,/已加载/);
  assert.equal(get('round').children.length,1);
  assert.equal(get('round').value,'u');
  assert.equal(get('list').children.length,2);
  assert.equal(get('list').children[1].getAttribute('aria-pressed'),'true');
  assert.match(get('body').textContent,/version 3/);
});

test('no Git invocation during startup or session review, and stale tool previews cannot cross sessions', async () => {
  let finish;
  const {get,view,state}=fixture(()=>assert.fail('unexpected RPC'));
  state.capabilities.clear();
  view.sync();
  assert.equal(get('git').hidden,true);
  const file={path:'file',key:'file',status:'M',load:()=>new Promise(resolve=>{finish=resolve;})};
  view.updateTurns([{key:'t1',label:'第一轮',files:[file]}]);
  view.select('turn');
  get('list').children[0].click();
  state.session={id:'s2'};
  view.sync();
  finish({parts:[{old:'a',next:'stale'}]});
  await tick();
  assert.equal(get('preview').hidden,true);
  assert.doesNotMatch(get('body').textContent,/stale/);
  assert.equal(get('list').querySelectorAll('button').length,0);
});

test('switching to the tree while status is pending does not repopulate a reset workspace', async () => {
  let finish;
  const {get,view}=fixture(()=>new Promise(resolve=>{finish=resolve;}));
  view.select('git');
  view.reset();
  finish({branch:'old',files:[{group:'untracked',path:'old.txt',status:'?'}]});
  await tick();
  assert.equal(get('list').children.length,0);
  assert.equal(get('pane').hidden,true);
});
