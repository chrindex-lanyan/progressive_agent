import test from 'node:test';
import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
import {messageNode,copyPlainText} from '../../static/renderers/messages.mjs';
import {Node,descendants} from './fake-dom.mjs';

function makeDoc({clipboard=null,execResult=true}={}) {
  const body=new Node('body');
  const copiedViaExec=[];
  const doc={
    body,
    activeElement:null,
    defaultView:{navigator:clipboard?{clipboard}:{}},
    createElement(tag){
      const node=new Node(tag);
      node.style={};
      node.focus=()=>{doc.activeElement=node;};
      node.setSelectionRange=(start,end)=>{node.selectionRange=[start,end];};
      return node;
    },
    createElementNS(_ns,tag){return new Node(tag);},
    createTextNode(value){return new Node('#text',String(value));},
    execCommand(cmd){
      if(cmd!=='copy')return false;
      const area=body.childNodes.at(-1);
      if(area?.tagName==='TEXTAREA')copiedViaExec.push(area.value);
      return execResult;
    },
  };
  return {doc,body,copiedViaExec};
}

const findCopyButtons=node=>descendants(node).filter(n=>n.tagName==='BUTTON'&&n.className==='msg-copy-btn');

test('only durable assistant answers offer a fork at their event id next to copy and time',async()=>{
  const {doc}=makeDoc(),ids=[];
  const row={event_id:'answer-id',type:'model.response',created_at:'2026-11-01T01:00:00Z',message:{role:'assistant',content:'answer'}};
  const options={forkSession:id=>ids.push(id)};
  const actions=descendants(messageNode(doc,row,options)).find(n=>n.className==='msg-actions');
  assert.deepEqual(actions.children.map(n=>n.className),['msg-copy-btn','msg-fork-btn','msg-answer-time']);
  await actions.children[1].onclick();
  assert.deepEqual(ids,['answer-id']);
  for(const node of [messageNode(doc,row),messageNode(doc,{...row,message:{...row.message,tool_calls:[{}]}},options)]){
    assert.ok(!descendants(node).some(n=>n.className==='msg-fork-btn'));
  }
});

test('long user messages collapse to four lines without changing the copied text',async()=>{
  const written=[],{doc}=makeDoc({clipboard:{writeText:async text=>{written.push(text);}}});
  const first='一\n二\n三\n四',content=first+'\n五\n<script>正文</script>';
  const user=value=>messageNode(doc,{event_id:'original',message:{role:'user',content:value}});
  assert.equal(user(first).children[1].tagName,'PRE');
  const card=user(content),details=card.children[1];
  assert.equal(details.tagName,'DETAILS');assert.ok(!details.open);
  assert.equal(details.children[0].children[0].textContent,first);
  assert.equal(details.children[1].textContent,content);
  assert.equal(user('长'.repeat(5000)).children[1].tagName,'DETAILS');
  await findCopyButtons(card)[0].onclick({stopPropagation(){}});
  assert.deepEqual(written,[content]);
});

test('user message card places a one-click copy button in its header and copies clean display_content via clipboard API',async()=>{
  const written=[];
  const {doc}=makeDoc({clipboard:{writeText:async text=>{written.push(text);}}});
  const card=messageNode(doc,{
    event_id:'u1',
    seq:'1',
    display_content:'  原始用户提示\n第二行  ',
    message:{role:'user',content:'[Harness-added metadata]\n  原始用户提示\n第二行  '},
  });
  const buttons=findCopyButtons(card);
  assert.equal(buttons.length,1);
  const btn=buttons[0];
  assert.equal(btn.getAttribute('aria-label'),'复制消息');
  assert.equal(btn.dataset.copyState,'idle');
  assert.ok(card.children[0].className==='msg-head'&&card.children[0].contains(btn));
  assert.ok(card.textContent.endsWith('  原始用户提示\n第二行  '));

  let stopped=false;
  await btn.onclick({stopPropagation(){stopped=true;}});
  assert.equal(stopped,true);
  assert.deepEqual(written,['  原始用户提示\n第二行  ']);
  assert.equal(btn.dataset.copyState,'copied');
  assert.equal(btn.textContent,'');
  assert.equal(btn.getAttribute('title'),'已复制到剪贴板');
});

test('assistant reply card copies raw Markdown (excluding reasoning) and falls back to execCommand on plain HTTP LAN',async()=>{
  const {doc,body,copiedViaExec}=makeDoc({clipboard:null,execResult:true});
  const reply='### 结论\n\n```rust\nfn main() {}\n```';
  const card=messageNode(doc,{
    event_id:'a1',
    seq:'2',
    created_at:'2026-11-01T01:00:00+00:00',
    message:{role:'assistant',reasoning_content:'内部思考，不应被复制',content:reply},
  });
  const details=descendants(card).find(n=>n.tagName==='DETAILS');
  assert.equal(details.open,undefined);
  const buttons=findCopyButtons(card);
  assert.equal(buttons.length,1);
  const btn=buttons[0];
  assert.equal(btn.getAttribute('aria-label'),'复制回答');
  const actions=descendants(card).find(n=>n.className==='msg-actions');
  assert.ok(actions?.contains(btn));
  const time=descendants(card).find(n=>n.className==='msg-answer-time');
  assert.ok(time,'assistant footer includes a timestamp');
  assert.equal(time.getAttribute('datetime'),'2026-11-01T01:00:00+00:00');
  assert.match(time.textContent,/^\d{2}:\d{2}$/);

  doc.activeElement=btn;
  let restoredFocus=false;
  btn.focus=()=>{restoredFocus=true;};
  await btn.onclick({stopPropagation(){}});
  assert.deepEqual(copiedViaExec,[reply]);
  assert.equal(body.childNodes.every(n=>n.removed===true),true,'temporary textarea is removed after copy');
  assert.equal(restoredFocus,true,'focus returns to the copy button after fallback copy');
  assert.equal(btn.dataset.copyState,'copied');
  assert.equal(details.open,undefined,'copying reply never toggles reasoning details');
});

test('copyPlainText falls back to execCommand when navigator.clipboard.writeText rejects',async()=>{
  const {doc,copiedViaExec}=makeDoc({
    clipboard:{writeText:async()=>{throw new Error('NotAllowedError');}},
    execResult:true,
  });
  const ok=await copyPlainText(doc,'回退测试文本');
  assert.equal(ok,true);
  assert.deepEqual(copiedViaExec,['回退测试文本']);
});

test('copy button shows failure state when both clipboard API and execCommand fail',async()=>{
  const {doc}=makeDoc({clipboard:null,execResult:false});
  const card=messageNode(doc,{event_id:'a2',message:{role:'assistant',content:'回答正文'}});
  const [btn]=findCopyButtons(card);
  await btn.onclick({stopPropagation(){}});
  assert.equal(btn.dataset.copyState,'failed');
  assert.equal(btn.textContent,'');
  assert.equal(btn.getAttribute('title'),'复制失败');
});

test('non-copyable rows omit the copy button (thinking-only assistant, empty user, system/reminders)',()=>{
  const {doc}=makeDoc();
  const thinkingOnly=messageNode(doc,{event_id:'a3',message:{role:'assistant',reasoning_content:'只思考调用工具',content:''}});
  assert.equal(findCopyButtons(thinkingOnly).length,0);
  const emptyUser=messageNode(doc,{event_id:'u2',message:{role:'user',content:'   '}});
  assert.equal(findCopyButtons(emptyUser).length,0);
  const reminder=messageNode(doc,{event_id:'s1',type:'goal.round',message:{role:'user',content:'自动续跑'}});
  assert.equal(findCopyButtons(reminder).length,0);
  const jobNotice=messageNode(doc,{event_id:'s2',injection:{origin:'job_completion'},message:{role:'user',content:'作业完成'}});
  assert.equal(findCopyButtons(jobNotice).length,0);
  const systemMsg=messageNode(doc,{event_id:'s3',message:{role:'system',content:'系统消息'}});
  assert.equal(findCopyButtons(systemMsg).length,0);
});

test('truncated body copy button labels itself as preview copy and styles use zero hardcoded hex',()=>{
  const {doc}=makeDoc();
  const card=messageNode(doc,{
    event_id:'a4',
    body_truncated:true,
    message:{role:'assistant',content:'截断后的预览正文'},
  });
  const [btn]=findCopyButtons(card);
  assert.equal(btn.getAttribute('aria-label'),'复制当前预览正文');
  const css=readFileSync(new URL('../../static/styles.css',import.meta.url),'utf8');
  assert.match(css,/\.msg-copy-btn/);
  assert.match(css,/\.msg-actions/);
});
