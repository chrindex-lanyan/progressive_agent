import test from 'node:test';
import assert from 'node:assert/strict';
import {markdown,MAX_NODES} from '../../static/renderers/safe.mjs';
import {messageNode,renderPreview} from '../../static/renderers/messages.mjs';
import {doc,descendants} from './fake-dom.mjs';

const tags=(node,tag)=>descendants(node).filter(child=>child.tagName===tag);
const reply=[
  '1. 构建变更',
  '   - `CMakeLists.txt` 和 `example/CMakeLists.txt` 已改为弃用提示，只保留指向 xmake 的说明：',
  '',
  '     ```text',
  '     # use xmake',
  '       # <script>literal</script>',
  '     ```',
  '   - 另一项',
  '',
  '```text',
  '# top level',
  '```',
].join('\n');

test('persisted assistant Markdown keeps a text fence in its nested list item',()=>{
  const article=messageNode(doc,{event_id:'reply',message:{role:'assistant',content:reply}});
  const [list,top]=article.childNodes.find(node=>node.className==='markdown').childNodes;
  const [item]=list.childNodes;
  const sublist=item.childNodes.find(node=>node.tagName==='UL');
  const nested=sublist?.childNodes[0].childNodes.find(node=>node.tagName==='PRE');
  assert.equal(list.tagName,'OL');
  assert.ok(nested,'expected a code block inside the nested list item');
  assert.equal(top.tagName,'PRE');
  assert.equal(nested.childNodes[0].textContent,'# use xmake\n  # <script>literal</script>');
  assert.equal(top.childNodes[0].textContent,'# top level');
  assert.equal(tags(article,'SCRIPT').length,0);
  assert.doesNotMatch(article.textContent,/```/);
});

test('a two-space text fence following a sibling with nested bullets stays in its own item',()=>{
  const tree=markdown(doc,[
    '构建变更', '', '- 构建方式', '  - xmake', '  - 旧入口', '  - 示例', '',
    '- `CMakeLists.txt` 和 `example/CMakeLists.txt` 已改为弃用提示，只保留指向 xmake 的说明：',
    '  ```text', '  # use xmake', '  # no CMake', '  ```', '  说明结束。', '',
    '```bash', 'echo done', '```',
  ].join('\n'));
  const [,list,outer]=tree.childNodes;
  const [previous,target]=list.childNodes;
  assert.equal(tags(previous,'LI').length,4);
  assert.equal(tags(previous,'PRE').length,0);
  assert.deepEqual(target.childNodes.slice(-2).map(node=>[node.tagName,node.textContent]),[
    ['PRE','# use xmake\n# no CMake'],['P','说明结束。'],
  ]);
  assert.equal(outer.textContent,'echo done');
  assert.doesNotMatch(tree.textContent,/```/);
});

test('code fence closure requires the same marker, minimum width and whitespace-only suffix',()=>{
  const tree=markdown(doc,[
    '  ````text','  ```','  ~~~~','  `````suffix','  `````',
    '~~~ text','~~~',
    '    ```text','    ordinary indented text','    ```',
  ].join('\r\n'));
  assert.deepEqual(tags(tree,'PRE').map(pre=>pre.textContent),['```\n~~~~\n`````suffix','']);
  assert.match(tree.textContent,/    ```text/);
  assert.match(tree.textContent,/    ordinary indented text/);
});

test('a list fence cannot consume the next sibling or a following outer fence',()=>{
  const tree=markdown(doc,['- first','  ```text','  # unfinished','- sibling','','```text','outer','```'].join('\n'));
  assert.deepEqual(tags(tree,'PRE').map(pre=>pre.textContent),['# unfinished','outer']);
  assert.equal(tags(tree,'LI')[1].textContent,'sibling');
});

test('Tab-indented code and a mixed-indentation closer stay inside the persisted list item',()=>{
  const content=['- item','  ```text','\tplain <sample>\tvalue','\t\tmore',' \t```','  after','- sibling'].join('\n');
  const article=messageNode(doc,{event_id:'tab-fence',message:{role:'assistant',content}});
  const tree=article.childNodes.find(node=>node.className==='markdown');
  assert.deepEqual(tree.children.map(node=>node.tagName),['UL']);
  const [first,second]=tree.children[0].children;
  assert.deepEqual(tags(first,'PRE').map(node=>node.textContent),['  plain <sample>\tvalue\n  \tmore']);
  assert.equal(tags(first,'P')[0].textContent,'after');
  assert.equal(second.textContent,'sibling');
  assert.equal(tags(tree,'SAMPLE').length,0);
});

test('mixed-indentation fence boundaries use the nested item content column',()=>{
  const tree=markdown(doc,['1. outer','   - child','    \t```text','\t\t\tliteral',' \t \t```',
    '     after','   - peer','2. next'].join('\n'));
  const [outer,next]=tree.children[0].children;
  const [child,peer]=tags(outer,'UL')[0].children;
  assert.deepEqual(tags(child,'PRE').map(node=>node.textContent),['\tliteral']);
  assert.equal(tags(child,'P')[0].textContent,'after');
  assert.equal(peer.textContent,'peer');
  assert.equal(next.textContent,'next');
});

test('Tab after the list marker sets the boundary at the next tab stop',()=>{
  const tree=markdown(doc,['   -\t```text','\t\t\tkeep','       outside','- sibling'].join('\n'));
  assert.deepEqual(tree.children.map(node=>node.tagName),['UL','P','UL']);
  assert.deepEqual(tags(tree.children[0],'PRE').map(node=>node.textContent),['\tkeep']);
  assert.equal(tree.children[1].textContent,'       outside');
  assert.equal(tree.children[2].textContent,'sibling');
});

test('at document root a leading Tab does not open or close a fence',()=>{
  const tree=markdown(doc,['```text','\t```','\tliteral','```','','\t```text','\tordinary'].join('\n'));
  assert.deepEqual(tree.children.map(node=>node.tagName),['PRE','P','P']);
  assert.equal(tree.children[0].textContent,'\t```\n\tliteral');
  assert.equal(tree.children[1].textContent,'\t```text');
});

test('live preview still renders the complete source as plain text',()=>{
  const box=doc.createElement('div'), live=doc.createElement('pre'), thoughtBox=doc.createElement('details');
  const thinking=doc.createElement('pre'), meta=doc.createElement('span');
  renderPreview(box,live,thoughtBox,thinking,meta,{preview:{message:{content:reply}}});
  assert.equal(live.textContent,reply);
  assert.equal(tags(live,'CODE').length,0);
});

test('legacy Unicode spacing closes a fence and still separates a list marker',()=>{
  for(const space of ['\u00a0','\u3000']) {
    const tree=markdown(doc,['```text','first','```'+space,'# title','- item','- '+space+'spaced','-'+space+'legacy'].join('\n'));
    assert.deepEqual(tags(tree,'PRE').map(node=>node.textContent),['first']);
    assert.equal(tags(tree,'H4')[0].textContent,'title');
    assert.deepEqual(tags(tree,'LI').map(node=>node.textContent),['item','spaced','legacy']);
  }
});

test('a fence on the list marker line closes before later item markup',()=>{
  const tick='```';
  const tree=markdown(doc,['- '+tick+'text','  # inside','  '+tick,'  [next](https://example.org)','- sibling'].join('\n'));
  const [first,second]=tree.childNodes[0].childNodes;
  assert.deepEqual(tags(first,'PRE').map(node=>node.textContent),['# inside']);
  assert.equal(tags(first,'A')[0].textContent,'next');
  assert.equal(second.textContent,'sibling');
  assert.doesNotMatch(tree.textContent,/```/);
});

test('a blank line preserves an ordered-list restart without breaking a following nested fence',()=>{
  const tick='```';
  const tree=markdown(doc,['3. 发布前检查','','12. 恢复步骤','','    '+tick+'text','    fixture','    '+tick].join('\n'));
  assert.deepEqual(tree.childNodes.map(node=>[node.tagName,node.getAttribute('start')]),[['OL','3'],['OL','12']]);
  assert.equal(tags(tree.childNodes[1],'PRE')[0].textContent,'fixture');
});

test('blank lines continue the displayed numbering in persisted assistant Markdown',()=>{
  const fence='```';
  const content=['3. prepare','17. check','','5. verify','','   '+fence+'text','   fixture','   '+fence,'','6. done'].join('\n');
  const article=messageNode(doc,{event_id:'loose',message:{role:'assistant',content}});
  const tree=article.childNodes.find(node=>node.className==='markdown');
  assert.deepEqual(tree.childNodes.map(node=>[node.tagName,node.getAttribute('start')]),[['OL','3']]);
  const items=tree.childNodes[0].childNodes;
  assert.equal(items.length,4);
  assert.deepEqual(items.map(node=>node.childNodes[0].textContent),['prepare','check','verify','done']);
  assert.deepEqual(items.map(node=>tags(node,'PRE').map(pre=>pre.textContent)),[[],[],['fixture'],[]]);
});

test('nested ordered lists have independent continuation numbering across blank lines',()=>{
  const tree=markdown(doc,['3. outer','','   9. child one','','   10. child two','','4. next'].join('\n'));
  const lists=tags(tree,'OL');
  assert.deepEqual(lists.map(list=>[list.getAttribute('start'),list.children.length]),[['3',2],['9',2]]);
  assert.ok(lists[0].children[0].children.includes(lists[1]));
  assert.equal(lists[0].children[1].textContent,'next');
});

test('a list-marker fence near the node budget falls back with its source intact',()=>{
  const before=Array((MAX_NODES-8)/2).fill('line');
  const source=['- ```text','  fixture','  ```'].join('\n');
  const tree=markdown(doc,[...before,source].join('\n'));
  const realCount=descendants(tree).reduce((n,child)=>n+1+(child.nodeType===1&&child.value!==''?1:0),0);
  assert.ok(realCount<=MAX_NODES);
  assert.equal(tags(tree,'CODE').length,0);
  assert.equal(tags(tree,'PRE')[0].textContent,source);
});
