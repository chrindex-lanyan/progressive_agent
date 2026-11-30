import test from 'node:test';
import assert from 'node:assert/strict';
import {adapterCapabilityRows, renderAdapterCapabilities} from '../../static/views/provider-capabilities.mjs';
import {doc, descendants} from './fake-dom.mjs';

function matrix() {
  return {version:1,scope:'adapter_implementation',unsupported_behavior:'reject',profiles:[{
    profile:'anthropic_messages',text_input:true,function_tools:true,multiple_function_calls:true,
    image_input:false,structured_output:false,thinking:{mode:'anthropic_thinking',efforts:['low','high']},
    continuation:{state:'signed_blocks',instructions:'blocked',tools:'blocked',effort:'blocked',compaction:'blocked'},
  }]};
}

test('adapter support renders bounded literal rows without deriving model capabilities', () => {
  const value=matrix(),before=JSON.stringify(value);
  const node=renderAdapterCapabilities(doc,value,'anthropic_messages');
  assert.ok(node.textContent.includes('显式自适应或手动预算'));
  assert.ok(node.textContent.includes('图片输入尚未接通，请求会被拒绝'));
  assert.ok(node.textContent.includes('强制 JSON Schema 回复未启用；普通对话和函数工具不需要此能力'));
  assert.ok(node.textContent.includes('实际使用还取决于模型声明和所选端点的支持'));
  assert.equal(descendants(node).filter(node=>node.tagName==='TR').length,12);
  assert.equal(descendants(node).filter(node=>['INPUT','SELECT','BUTTON'].includes(node.tagName)).length,0);
  assert.equal(JSON.stringify(value),before);
  assert.equal(renderAdapterCapabilities(doc,value,'open_ai'),null);
});

test('unknown missing malformed and duplicate adapter metadata never becomes supported', () => {
  const invalid=[undefined,null,{}, {...matrix(),version:2},{...matrix(),scope:'model'},
    {...matrix(),unsupported_behavior:'drop'}, {...matrix(),profiles:[...matrix().profiles,...matrix().profiles]}];
  for(const change of [row=>{delete row.image_input;},row=>{row.image_input='false';},
    row=>{row.thinking.mode='__proto__';},row=>{row.thinking.efforts=['<img src=x onerror=alert(1)>'];},
    row=>{row.thinking.efforts=['high','high'];},row=>{row.continuation.tools='silently_drop';},
    row=>{row.continuation.compaction='toString';},row=>{row.continuation=null;}]) {
    const value=matrix();change(value.profiles[0]);invalid.push(value);
  }
  for(const value of invalid) assert.equal(adapterCapabilityRows(value,'anthropic_messages'),null);
  assert.equal(adapterCapabilityRows(matrix(),'unknown'),null);
});
