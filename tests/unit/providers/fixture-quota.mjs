// A real one-shot v2 child, with no HTTP calls or saved accounts.
import assert from 'node:assert/strict';
import {appendFileSync, existsSync} from 'node:fs';
import {createInterface} from 'node:readline';

for await (const line of createInterface({input:process.stdin})) {
  const {id, method, params} = JSON.parse(line);
  const send = body => console.log(JSON.stringify({jsonrpc:'2.0', id, ...body}));
  if (method === 'initialize') {
    assert.deepEqual(params.provider_versions, [2]);
    send({result:{name:'openai-oauth',protocol_version:1,provider_version:2,
      capabilities:['provider.quota','provider.auth']}});
  } else if (method === 'provider.auth') {
    assert.equal(params.action, 'logout');
    send({result:{state:'disconnected'}});
  } else {
    assert.equal(method, 'provider.quota');
    assert.deepEqual(params.models, ['model','other']);
    assert.equal(params.account_ref, 'oa-' + 'a'.repeat(32));
    assert.equal(params.proxy, 'http://127.0.0.1:10101');
    assert.ok(!('api_key' in params || 'request' in params));
    appendFileSync('queries', 'q');
    if (existsSync('limit')) {
      send({error:{code:-32000,message:'private',data:{http_status:429,retry_after_ms:137000}}});
    } else {
      send({result:{windows:[
        {period:'week',remaining_percent:76},
        {period:'week',remaining_percent:24,model_specific:true,models:['other']},
      ], account_ref:'private'}});
    }
  }
}
