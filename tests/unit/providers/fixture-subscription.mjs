// Independent one-shot adapter for a fictional subscription. Each turn starts
// a fresh process. The only way to continue is to replay the private cursor.
import assert from 'node:assert/strict';
import {createInterface} from 'node:readline';
import {setTimeout as wait} from 'node:timers/promises';

const send = frame => console.log(JSON.stringify({jsonrpc:'2.0', ...frame}));
const emit = event => send({method:'provider.event', params:{request_id:2, event}});
const cursor = {channel:'private-channel', sequence:37, state:[2,7,9]};
const stream = [
  ['say', 'Reading '],
  ['invoke', 'call1', 'read', {path:'sample'}],
  ['resume', cursor],
  ['say', 'now.'],
  ['summary', 'Checked the file name.'],
];

/** @param {readonly (string | object)[]} packet Only invoke carries a tool name and arguments. */
function block([op, value, name, args]) {
  switch (op) {
    case 'summary': return {type:'reasoning', text:value};
    case 'say': return {type:'text', text:value};
    case 'invoke': return {type:'tool_call', id:value, name, arguments:JSON.stringify(args)};
    case 'resume': return {type:'continuation', data:value};
    default: throw new Error('unexpected private event');
  }
}

for await (const line of createInterface({input:process.stdin})) {
  const {id, method, params} = JSON.parse(line);
  if (method === 'initialize') {
    assert.deepEqual(params, {protocol_version:1, provider_versions:[2]});
    send({id, result:{name:'fixture', protocol_version:1,
      provider_version:process.argv[2] === 'old' ? 1 : 2, capabilities:['provider.infer']}});
    continue;
  }
  assert.equal(method, 'provider.infer');
  assert.equal(params.api_key, undefined);
  assert.equal(params.body, undefined);
  assert.equal(params.request.scope_sha256, undefined);
  assert.equal(params.request.account_ref, undefined);
  const {model, messages, tools} = params.request;
  assert.equal(model, 'alpha');
  if (params.account_ref === 'compact') {
    if (!tools.length) {
      assert.ok(line.includes('old details'));
      assert.ok(!line.includes(cursor.channel));
      // The preceding main response observed the outcome, without verifying it.
      assert.ok(line.includes('outcome_unknown'));
      const summary = {goal:'saved progress',constraints:[],completed:[],open:[],risks:[],next:[]};
      emit({type:'block',block:block(['say',JSON.stringify(summary)])});
      emit({type:'finish',reason:'stop'});
    } else if (!line.includes('saved progress')) {
      assert.ok(line.includes('old details'));
      assert.ok(messages.some(m => m.role === 'tool' && JSON.stringify(m).includes('outcome_unknown')));
      const args = {path:'source.txt'};
      for (const packet of [['summary','checking'],['resume',cursor],['invoke','read-current','file_read',args]])
        emit({type:'block',block:block(packet)});
      emit({type:'usage',usage:{prompt_tokens:60000,completion_tokens:20,total_tokens:60020}});
      emit({type:'finish',reason:'tool_calls'});
    } else {
      assert.ok(!line.includes('old details'));
      assert.equal(messages.filter(m => m.role === 'tool' && m.blocks[0].id === 'read-current').length,1);
      const active = messages.find(m => m.blocks.some(b => b.type === 'tool_call' && b.id === 'read-current'));
      assert.deepEqual(active.blocks[1],block(['resume',cursor]));
      emit({type:'block',block:block(['say','resumed'])});
      emit({type:'finish',reason:'stop'});
    }
    send({id,result:{stream_end:true}});
    break;
  }
  if (params.account_ref === 'runtime') {
    const results = messages.filter(m => m.role === 'tool');
    if (!results.length) {
      assert.ok(tools.some(tool => tool.name === 'file_write'));
      const args = {path:'note.txt', content:'saved', create_new:true};
      for (const packet of [['say','writing'], ['invoke','write-1','file_write',args],
        ['resume',cursor], ['say',' file']]) emit({type:'block',block:block(packet)});
      emit({type:'finish',reason:'tool_calls'});
    } else {
      assert.equal(results.length, 1);
      assert.equal(results[0].blocks[0].id, 'write-1');
      const previous = messages.find(m => m.role === 'assistant' && m.blocks.some(b => b.type === 'tool_call'));
      assert.deepEqual(previous.blocks[2], block(['resume',cursor]));
      assert.equal(previous.blocks[3].text, ' file');
      emit({type:'block',block:block(['say','done'])});
      emit({type:'finish',reason:'stop'});
    }
    send({id,result:{stream_end:true}});
    break;
  }
  if (messages[0].role === 'system') {
    assert.deepEqual(messages.map(m => m.role), ['system', 'assistant', 'user']);
    assert.match(messages[1].blocks[0].text, /summary of read/);
    assert.ok(!line.includes(cursor.channel));
    emit({type:'block', block:block(['say', 'resumed'])});
    emit({type:'finish', reason:'stop'});
    send({id, result:{stream_end:true}});
    break;
  }
  const prompt = messages[0].blocks[0].text;
  assert.deepEqual(messages[0], {role:'user', blocks:[{type:'text', text:prompt}]});
  if (prompt === 'wait') {
    emit({type:'block', block:block(['say', 'partial'])});
    await wait(10000); // the test cancels after seeing this preview
    break;
  }
  assert.equal(tools[0].name, 'read');
  assert.deepEqual(tools[0].parameters, {type:'object'});
  if (messages.length === 1) {
    assert.equal(params.account_ref, 'demo');
    for (const packet of stream) emit({type:'block', block:block(packet)});
    emit({type:'finish', reason:'tool_calls'});
  } else {
    assert.equal(messages.length, 3);
    assert.deepEqual(messages[2], {role:'tool', blocks:[
      {type:'tool_result', id:'call1', content:'file data'},
    ]});
    if (params.account_ref === 'replacement') {
      assert.ok(!line.includes(cursor.channel));
      assert.ok(!line.includes('Checked the file name.'));
      assert.deepEqual(messages[1].blocks.filter(b => b.type === 'tool_call'), [block(stream[1])]);
    } else {
      assert.equal(params.account_ref, 'demo');
      assert.deepEqual(messages[1], {role:'assistant', blocks:stream.map(block)});
      if (prompt === 'expired') {
        emit({type:'session_expired'});
        break;
      }
    }
    emit({type:'block', block:block(['say', 'received'])});
    emit({type:'finish', reason:'stop'});
  }
  emit({type:'usage', usage:{prompt_tokens:13, completion_tokens:4, total_tokens:17}});
  send({id, result:{stream_end:true}});
  break;
}
