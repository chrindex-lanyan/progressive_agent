import test from 'node:test';
import assert from 'node:assert/strict';
import {markdown,MAX_NODES} from '../../static/renderers/safe.mjs';
import {doc,descendants} from './fake-dom.mjs';

function renderLines(...lines){return markdown(doc,lines.join('\n'));}
function ofTag(node,tag){return descendants(node).filter(child=>child.tagName===tag);}

test('ordered-list titles render inline code inside strong, just as paragraphs render code',()=>{
  const tree=renderLines(
    '见 `capability.rs:106-109`',
    '1. **`ht_capab` 写法与 hostapd 官方格式不一致**',
    '2. **`apply_config` 入口**',
    '3. **调用 `stop()`**',
  );
  const [paragraph,list]=tree.childNodes;
  assert.equal(paragraph.tagName,'P');
  assert.equal(ofTag(paragraph,'CODE')[0].textContent,'capability.rs:106-109');
  assert.equal(list.tagName,'OL');
  assert.deepEqual(list.childNodes.map(item=>{
    assert.equal(item.tagName,'LI');
    const [strong]=item.childNodes;
    assert.equal(strong.tagName,'STRONG');
    return [ofTag(strong,'CODE').map(code=>code.textContent),item.textContent];
  }),[
    [['ht_capab'],'ht_capab 写法与 hostapd 官方格式不一致'],
    [['apply_config'],'apply_config 入口'],
    [['stop()'],'调用 stop()'],
  ]);
});

test('unmatched delimiters remain literal without disabling valid adjacent formatting',()=>{
  const tree=renderLines(
    '1. **`ht_capab 写法**','2. **`stop()`','3. **`apply_config`` 入口**','4. **不配对 **`stop()`**',
  );
  const [unclosedCode,unclosedStrong,wrongCodeWidth,laterPair]=tree.childNodes[0].childNodes;
  assert.equal(ofTag(unclosedCode,'STRONG')[0].textContent,'`ht_capab 写法');
  assert.equal(ofTag(unclosedCode,'CODE').length,0);
  assert.equal(ofTag(unclosedStrong,'STRONG').length,0);
  assert.equal(ofTag(unclosedStrong,'CODE')[0].textContent,'stop()');
  assert.equal(unclosedStrong.textContent,'**stop()');
  assert.equal(ofTag(wrongCodeWidth,'STRONG')[0].textContent,'`apply_config`` 入口');
  assert.equal(ofTag(wrongCodeWidth,'CODE').length,0);
  assert.equal(laterPair.textContent,'**不配对 stop()');
  assert.equal(ofTag(laterPair,'STRONG')[0].textContent,'stop()');
});

test('escaped Markdown delimiters stay text and code spans keep their contents literal',()=>{
  const tree=renderLines(
    '1. **\\`ht_capab\\` 写法**',
    '2. **\\\\`stop()`**',
    '3. **``a`b ** [x](https://example.org) \\* <script>`` 写法**',
  );
  const [escaped,evenEscape,opaqueCode]=tree.childNodes[0].childNodes;
  assert.equal(ofTag(escaped,'STRONG')[0].textContent,'`ht_capab` 写法');
  assert.equal(ofTag(escaped,'CODE').length,0);
  assert.equal(evenEscape.textContent,'\\stop()');
  assert.equal(ofTag(evenEscape,'CODE')[0].textContent,'stop()');
  assert.equal(ofTag(opaqueCode,'STRONG')[0].textContent,'a`b ** [x](https://example.org) \\* <script> 写法');
  assert.equal(ofTag(opaqueCode,'CODE')[0].textContent,'a`b ** [x](https://example.org) \\* <script>');
  assert.equal(ofTag(opaqueCode,'A').length,0);
  assert.equal(ofTag(opaqueCode,'SCRIPT').length,0);
});

test('strong spans still use literal HTML and allowlisted link URLs only',()=>{
  const tree=renderLines('1. **<script>evil()</script> [bad](javascript:evil) [ok](https://example.org)**');
  const strong=ofTag(tree,'STRONG')[0];
  assert.equal(strong.textContent,'<script>evil()</script> [bad](javascript:evil) ok');
  assert.equal(ofTag(strong,'SCRIPT').length,0);
  const [link]=ofTag(strong,'A');
  assert.equal(ofTag(strong,'A').length,1);
  assert.equal(link.getAttribute('href'),'https://example.org/');
  assert.equal(link.getAttribute('rel'),'noopener noreferrer');
});

test('many different unpaired backtick runs remain literal in a long strong span',()=>{
  const text=Array.from({length:240},(_,width)=>'`'.repeat(width+1)+'x').join(' ');
  const strong=ofTag(renderLines('1. **'+text+'**'),'STRONG')[0];
  assert.equal(strong.textContent,text);
  assert.equal(ofTag(strong,'CODE').length,0);
});

test('a crowded strong span honors the shared node budget and retains the text remainder',()=>{
  const spans=Math.ceil(MAX_NODES/3)+200;
  const tree=renderLines('1. **'+'`x` '.repeat(spans)+'tail** end','2. next');
  const codes=ofTag(tree,'CODE');
  const realCount=descendants(tree).reduce((n,child)=>n+1+(child.nodeType===1&&child.value!==''?1:0),0);
  assert.ok(realCount<=MAX_NODES);
  assert.ok(codes.length>0&&codes.length<spans);
  assert.ok(codes.every(code=>code.textContent==='x'));
  assert.match(tree.textContent,/`x` tail end/);
  assert.match(tree.textContent,/next/);
});
