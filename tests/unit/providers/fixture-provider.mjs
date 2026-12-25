// Local stdio fixture. No HTTP server or provider account is required.
import assert from 'node:assert/strict';
import {createInterface} from 'node:readline';
const send = frame => console.log(JSON.stringify({jsonrpc:'2.0', ...frame}));
const emit = event => send({method:'provider.event',params:{request_id:2,event}});
for await (const line of createInterface({input:process.stdin})) {
  const {id,method,params} = JSON.parse(line);
  if (method === 'initialize') {
    assert.equal(params.api_key, undefined);
    send({id,result:{name:'fixture',protocol_version:1,provider_version:1,
      capabilities:['provider.infer','web.search','web.extract']}});
    continue;
  }
  assert.equal(params.api_key,'test-only');
  if (method === 'provider.infer') {
    const {model,reasoning_effort,messages,tools} = params.request;
    assert.equal(model,'alpha');
    assert.equal(reasoning_effort,'medium');
    assert.equal(tools[0].function.name,'read');
    if (messages.length === 1) {
      emit({type:'delta',delta:{role:'assistant',tool_calls:[{
        index:0,id:'call1',type:'function',function:{name:'read',arguments:'{}'},
      }]}});
      emit({type:'finish',reason:'tool_calls'});
    } else {
      assert.equal(messages.length,3);
      assert.equal(messages[2].tool_call_id,'call1');
      assert.equal(messages[2].content,'file data');
      emit({type:'delta',delta:{role:'assistant',content:'received'}});
      emit({type:'finish',reason:'stop'});
    }
    send({id,result:{stream_end:true}});
  } else {
    assert.equal(params.base_url,'https://example.org/api');
    assert.equal(params.endpoint,undefined);
    const result = {provider:'fixture',untrusted:true,truncated:false};
    if (method === 'web.search') send({id,result:{...result,queries:params.queries,results:[]}});
    else {
      assert.equal(method,'web.extract');
      send({id,result:{...result,url:params.url,title:'Fixture',content:'example'}});
    }
  }
  break;
}
