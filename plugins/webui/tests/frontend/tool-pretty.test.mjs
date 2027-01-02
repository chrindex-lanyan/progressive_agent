import assert from 'node:assert/strict';
import test from 'node:test';
import {commandOutcome,renderToolPretty} from '../../static/renderers/tool-pretty.mjs';

function makeDoc() {
  function makeNode(tag) {
    const node = {
      tagName: tag.toUpperCase(),
      className: '',
      textContent: '',
      children: [],
      attributes: new Map(),
      dataset: {},
      append(...items) {
        for (const item of items) {
          if (typeof item === 'string') {
            this.children.push({nodeType: 3, textContent: item, children: []});
          } else if (item) {
            this.children.push(item);
          }
        }
      },
      setAttribute(name, value) { this.attributes.set(name, String(value)); },
      getAttribute(name) { return this.attributes.get(name) ?? null; },
    };
    return node;
  }
  return {
    createElement: tag => makeNode(tag),
    createTextNode: text => ({nodeType: 3, textContent: String(text), children: []}),
  };
}

function allText(node) {
  if (!node) return '';
  const self = node.textContent || '';
  const kids = (node.children || []).map(allText).join(' ');
  return (self + ' ' + kids).trim();
}

test('browser forwarding failures show the original destination and actionable error once', () => {
  const root = renderToolPretty(makeDoc(), {
    call:{function:{name:'plugin_browser__browser'}}, args:{action:'navigate',url:'http://127.0.0.1:18080/'}, hasResult:true,
    resultValue:{status:'failed',effect:'none',result:{code:'plugin_tool_failed',message:'browser_forward_unavailable',plugin_id:'browser',tool:'browser'}},
  });
  assert.match(allText(root),/SSH 转发失败.*远端服务.*127\.0\.0\.1:18080/);
  assert.doesNotMatch(allText(root),/plugin_tool_failed/);
});

test('remote service, forwarding policy and workspace failures give distinct actions', () => {
  for(const [code,action] of [
    ['browser_remote_unreachable', /远端服务不可达.*联网授权/],
    ['browser_forward_denied', /拒绝端口转发/],
    ['browser_ssh_disconnected', /重新连接/],
    ['remote_disconnected', /重新连接/],
    ['remote_helper_version_mismatch', /升级 helper/],
  ]){
    const browser=code.startsWith('browser_');
    const root=renderToolPretty(makeDoc(),{
      call:{function:{name:browser?'plugin_browser__browser':'job_start'}},args:{},hasResult:true,
      resultValue:{status:'failed',effect:'none',result:browser
        ?{code:'plugin_tool_failed',message:code}:{code,hint:'model hint'}},
    });
    assert.match(allText(root),action);
    assert.doesNotMatch(allText(root),/model hint|plugin_tool_failed/);
  }
});

test('command failures show the execution location and actual network boundary only when known',()=>{
  const label=(network,execution_boundary)=>allText(renderToolPretty(makeDoc(),{
    call:{function:{name:'command_execute'}},args:{scripts:[{executor:'bash'}]},hasResult:true,
    resultValue:{status:'completed',result:{business_success:false,network,scripts:[{exit_code:1,execution_boundary}]}},
  }));
  assert.match(label({execution:'ssh',isolated:true}),/SSH 沙箱 · 网络隔离/);
  assert.match(label({execution:'ssh',isolated:false},'host_no_os_sandbox'),/SSH 宿主 · 使用宿主网络/);
  assert.match(label({execution:'local',isolated:false},'host_no_os_sandbox'),/本机宿主 · 使用宿主网络/);
  assert.match(label({execution:'local',isolated:true},'bubblewrap_writable_workspace'),/本机沙箱 · 网络隔离/);
  assert.match(label({execution:'local',isolated:false}),/本机 · 使用宿主网络/);
  assert.doesNotMatch(label({execution:'legacy',isolated:false}),/本机|SSH 沙箱/);
  assert.doesNotMatch(label(),/网络隔离|使用宿主网络/);
});

test('preflight rejection names the affected step and shows its guidance once',()=>{
  const root=renderToolPretty(makeDoc(),{
    call:{function:{name:'command_execute'}},args:{scripts:[{executor:'one'},{executor:'two'}]},hasResult:true,
    resultValue:{status:'failed',effect:'none',result:{code:'workspace_sandbox_protected_workspace_overlap',
      preflight:{ordinal:1,hint:'No command ran.'}}},
  });
  const text=allText(root);
  assert.match(text,/步骤 #2 预检未通过/);
  assert.equal(text.split('No command ran.').length,2);
  assert.match(text,/步骤 #1.*one.*步骤 #2.*two/);
});

test('job reads show known failure diagnostics without hiding the log or guessing a network boundary',()=>{
  const render=(result,hint)=>allText(renderToolPretty(makeDoc(),{
    call:{function:{name:'job_read'}},args:{job_id:'j'},hasResult:true,
    resultValue:{status:'completed',result:{hint,job:{id:'j',status:'completed',result},
      output:{chunks:[{stream:'stdout',text:'still visible'}]}}},
  }));
  const local={business_success:false,scripts:[{exit_code:7,execution_boundary:'bubblewrap_writable_workspace'}]};
  assert.match(render({...local,network:{execution:'local',isolated:true}}),/本机沙箱 · 网络隔离.*still visible/);
  assert.match(render({...local,network:{execution:'ssh',isolated:false}}),/SSH 沙箱 · 使用宿主网络.*still visible/);
  assert.doesNotMatch(render(local),/网络隔离|使用宿主网络/);
  assert.match(render({scripts:[{exit_code:127}]},'Use command.'),/Use command\..*still visible/);
  assert.match(render({code:'bwrap_spawn_failed',business_success:false,hint:'Check Bubblewrap.'}),/Check Bubblewrap\..*still visible/);
});

test('command deadlines distinguish total, shorter steps, old requests and job waits',()=>{
  const card=(name,args,result)=>allText(renderToolPretty(makeDoc(),{
    call:{function:{name}},args,hasResult:true,resultValue:{status:'completed',result},
  }));
  const args={scripts:[{executor:'bash',timeout_ms:180000}]};
  const row={ordinal:0,batch_timeout_ms:180000,timeout_ms:180000};
  const current=card('command_execute',args,{scripts:[row]});
  assert.match(current,/总限时 180s/);
  assert.doesNotMatch(current,/步骤限时|请求限时/);
  const old=card('command_execute',args,{scripts:[{ordinal:0}]});
  assert.match(old,/步骤请求限时 180s/);
  assert.doesNotMatch(old,/总限时/);
  const batch=card('command_execute',{scripts:[{},{}]},{scripts:[row,{...row,ordinal:1,timeout_ms:250}]});
  assert.match(batch,/步骤限时 250ms/);
  const wait=card('job_read',{timeout_ms:60000},{timed_out:true,effective:{timeout_ms:30000}});
  assert.match(wait,/读取等待上限 30s/);
  assert.doesNotMatch(wait,/已超时|限时/);
  const ended=card('job_read',{timeout_ms:5000},{job:{status:'completed',result:{scripts:[{...row,timeout_ms:120000}]}}});
  assert.match(ended,/作业限时 120s/);
  assert.match(ended,/读取等待上限 5s/);
  assert.doesNotMatch(ended,/总限时|请求限时/);
});

test('batch shows script labels, continuation policy and skipped items',()=>{
  const text=allText(renderToolPretty(makeDoc(),{
    call:{function:{name:'command_execute'}},hasResult:true,
    args:{scripts:[{executor:'sh',id:'inspect',continue_on_error:true},{executor:'sh',id:'test'},{executor:'sh',id:'finish'}]},
    resultValue:{status:'completed',result:{business_success:false,scripts:[
      {ordinal:0,id:'inspect',exit_code:7},{ordinal:1,id:'test',exit_code:1}
    ],not_started:[{ordinal:2,id:'finish'}]}},
  }));
  assert.match(text,/步骤 #1 · inspect.*非零退出时继续.*exit 7.*步骤 #2 · test.*exit 1.*步骤 #3 · finish.*未执行/s);
});

test('job read does not present an earlier successful exit as the result of a failed batch',()=>{
  const call={function:{name:'job_read'}};
  const resultValue={status:'completed',result:{job:{id:'j',status:'failed',reason:'spawn_failed',result:{
    business_success:false,scripts:[{exit_code:0,business_success:true}],not_started:[{ordinal:1}]
  }}}};
  const text=allText(renderToolPretty(makeDoc(),{
    call,args:{job_id:'j'},hasResult:true,resultValue,callLazy:false,resultLazy:false,
  }));
  assert.equal(commandOutcome(call,resultValue,'confirmed')?.label,'执行失败');
  assert.doesNotMatch(text,/exit 0/);
});

test('SSH timeout distinguishes a terminated script from an expired batch', () => {
  const render=(status,scripts)=>allText(renderToolPretty(makeDoc(),{
    call:{function:{name:'command_execute'}},args:{scripts:[{executor:'first'},{executor:'second'}]},hasResult:true,
    resultValue:{status,result:{code:'timeout',business_success:false,scripts}},
  }));
  const expired=render('failed',[{timed_out:true,stdout:'partial',stdout_truncated:true}]);
  assert.match(expired,/已超时.*输出已截断.*partial/);
  const partial=render('completed',[{exit_code:0,stdout:'done'}]);
  assert.match(partial,/失败.*timeout.*exit 0.*done/);
  assert.doesNotMatch(partial,/已超时/);
});

test('SSH disconnect preserves output of previously completed commands', () => {
  const root=renderToolPretty(makeDoc(),{
    call:{function:{name:'command_execute'}},args:{scripts:[{executor:'bash',args:['-c','echo ok']}]},hasResult:true,
    resultValue:{status:'failed',effect:'unknown',result:{code:'remote_disconnected',scripts:[
      {ordinal:0,exit_code:0,stdout:{preview:'previous output',bytes:15,preview_truncated:false}},
    ]}},
  });
  assert.match(allText(root),/previous output/);
  assert.match(allText(root),/重新连接/);
});

test('extracted content is inert text with its source and truncation visible', () => {
  const root = renderToolPretty(makeDoc(), {
    call:{function:{name:'web_extract'}}, args:{url:'https://example.org/doc'}, hasResult:true,
    resultValue:{status:'completed',result:{title:'文档',content:'<script>external</script>',provider:'deepseek',untrusted:true,truncated:true}},
  });
  assert.match(allText(root),/example.org\/doc.*deepseek.*文档.*未经验证.*已截断.*<script>external<\/script>/);
});

test('single command keeps its argv and cwd alongside the normalized process receipt', () => {
  const root=renderToolPretty(makeDoc(), {
    call:{function:{name:'command_execute'}},
    args:{executor:'bash',args:['-lc','echo hi'],cwd:'sub',timeout_ms:60000},
    hasResult:true,
    resultValue:{status:'completed',effect:'confirmed',result:{
      scripts:[{ordinal:0,exit_code:0,stdout:{preview:'hi\n'}}],
    }},
  });
  const text=allText(root);
  assert.match(text,/bash -lc 'echo hi'/);
  assert.match(text,/cwd: sub/);
  assert.match(text,/限时 60s/);
  assert.match(text,/exit 0/);
});

test('renderToolPretty renders Core command.execute scripts and stream preview objects', () => {
  const doc = makeDoc();
  const root = renderToolPretty(doc, {
    call: {function: {name: 'command.execute'}},
    args: {
      description: 'Run tests',
      scripts: [{executor: 'bash', args: ['-c', 'echo hi'], cwd: 'sub'}],
      timeout_ms: 30000,
    },
    hasResult: true,
    resultValue: {
      status: 'completed',
      effect: 'confirmed',
      result: {
        business_success: true,
        output_complete: true,
        scripts: [{
          ordinal: 0,
          exit_code: 0,
          stdout: {preview: 'hi\n', bytes: 3, preview_truncated: false},
          stderr: {preview: '', bytes: 0, preview_truncated: false},
        }],
      },
    },
  });
  const text = allText(root);
  assert.match(text, /bash -c 'echo hi'/);
  assert.match(text, /cwd: sub/);
  assert.match(text, /exit 0/);
  assert.match(text, /stdout/);
  assert.match(text, /hi/);
});

test('renderToolPretty renders Core file.read preview, line_count, size, and preview_truncated', () => {
  const doc = makeDoc();
  const root = renderToolPretty(doc, {
    call: {function: {name: 'file.read'}},
    args: {path: 'src/main.rs', start_line: 1, end_line: 10},
    hasResult: true,
    resultValue: {
      status: 'completed',
      result: {
        size: 128,
        line_count: 42,
        start_line: 1,
        end_line: 10,
        preview: 'fn main() {}',
        preview_truncated: true,
      },
    },
  });
  const text = allText(root);
  assert.match(text, /src\/main\.rs/);
  assert.match(text, /共 42 行/);
  assert.match(text, /128 B/);
  assert.match(text, /已截断/);
  assert.match(text, /fn main\(\) \{\}/);
});

test('file.read distinguishes partial long lines, byte offsets and legacy ranges', () => {
  const read = (args, result) => allText(renderToolPretty(makeDoc(), {
    call: {function: {name: 'file.read'}}, args, hasResult: true, callLazy: false, resultLazy: false,
    resultValue: {status: 'completed', result},
  }));
  const range = {start_line: 3, end_line: 900};
  const partial = read(range, {start_line: 3, end_line: null, lines: 912, truncated: true, content: 'x'});
  assert.match(partial, /L3（部分）.*共 912 行/);
  assert.doesNotMatch(partial, /900/);
  const next = read({offset: 131072, limit: 1024}, {offset: 131072, content: 'y'});
  assert.match(next, /字节偏移 131072/);
  assert.doesNotMatch(next, /L131072/);
  assert.match(read(range, {preview: 'legacy'}), /L3–L900/);
  assert.doesNotMatch(read(range, {preview: 'clipped', preview_truncated: true}), /L3|900/);
  const empty = read({start_line: 1}, {start_line: 1, end_line: 0, lines: 0, content: ''});
  assert.match(empty, /共 0 行.*空文件/);
  assert.doesNotMatch(empty, /L1/);
  for (const page of [
    {offset: 1, bytes: 1, lines: 1, next_offset: 1, truncated: false, content: ''},
    {offset: 1, size: 1, end: 1, preview_truncated: false, preview: ''},
  ]) {
    const eof = read({offset: 1}, page);
    assert.match(eof, /字节偏移 1.*本页无内容/);
    assert.doesNotMatch(eof, /空文件/);
  }
});

test('file.read does not present the request as a returned range without a readable result', () => {
  for (const resultValue of [undefined, '{"result":{"content":"clipped', {status:'failed',result:{code:'invalid_range'}}]) {
    const text = allText(renderToolPretty(makeDoc(), {
      call: {function: {name: 'file_read'}}, args: {path:'f.txt',start_line:2,end_line:99},
      hasResult: resultValue!==undefined, resultValue, callLazy: false, resultLazy: false,
    }));
    assert.match(text, /f\.txt/);
    assert.doesNotMatch(text, /L2|L99/);
  }
});

test('git_diff distinguishes workspace groups, rename stats and partial patch pages', () => {
  const view=(args,result)=>allText(renderToolPretty(makeDoc(),{
    call:{function:{name:'git_diff'}},args,hasResult:true,resultValue:{status:'completed',result},
  }));
  const list=view({}, {files:[
    {group:'staged',status:'R',path:'new.rs',old_path:'old.rs',lines:{added:5,removed:3}},
    {group:'unstaged',status:'M',path:'new.rs'},
  ],next_offset:2});
  assert.match(list,/已暂存 +重命名 +old\.rs → new\.rs +\+5 −3/);
  assert.match(list,/未暂存 +修改 +new\.rs/);
  assert.match(list,/还有下一页/);
  const page=view({base:'v1',path:'new.rs',offset:120},{head:'123abc',patch:'+<div>kept</div>\n-last\n'});
  assert.match(page,/v1 → 123abc/);
  assert.match(page,/\+<div>kept<\/div>\n-last/);
  assert.doesNotMatch(page,/还有下一页/);
  assert.match(view({path:'asset.png'},{binary:true,patch:''}),/二进制文件/);
});

test('renderToolPretty renders Core file.edit old/new diffs, change_count, and directory/search count listings', () => {
  const doc = makeDoc();
  const editRoot = renderToolPretty(doc, {
    call: {function: {name: 'file.edit'}},
    args: {path: 'a.txt', edits: [{old: 'before', new: 'after'}]},
    hasResult: true,
    resultValue: {status: 'completed', result: {change_count: 1}},
  });
  const editFailure = effect => allText(renderToolPretty(doc, {
    call: {function: {name: 'file_edit'}},
    args: {path: 'a.txt', edits: [{old: 'before', new: 'after'}]},
    hasResult: true, resultValue: {status:'failed', effect, result:{code:'conflict'}},
  }));
  assert.match(editFailure('none'),/本次修改未应用/);
  assert.doesNotMatch(editFailure('unknown'),/未应用/);
  const editText = allText(editRoot);
  assert.match(editText, /修改 1 处/);
  assert.match(editText, /before/);
  assert.match(editText, /after/);

  const listRoot = renderToolPretty(doc, {
    call: {function: {name: 'file.list'}},
    args: {path: 'src'},
    hasResult: true,
    resultValue: {status: 'completed', result: {entries: [{name: 'tools', kind: 'directory'}, {name: 'lib.rs', kind: 'file', size: 64}]}},
  });
  const listText = allText(listRoot);
  assert.match(listText, /tools\//);
  assert.match(listText, /lib\.rs/);

  const searchRoot = renderToolPretty(doc, {
    call: {function: {name: 'file.search'}},
    args: {query: 'needle', output: 'count'},
    hasResult: true,
    resultValue: {status: 'completed', result: {files: [{path: 'src/lib.rs', count: 3}]}},
  });
  assert.match(allText(searchRoot), /src\/lib\.rs\s+\(3 处\)/);
  const failed=renderToolPretty(doc,{
    call:{function:{name:'file.search'}},args:{query:'q',offset:12000},hasResult:true,
    resultValue:{status:'failed',result:{code:'invalid_range',hint:'Use offset <= 10000'}},
  });
  assert.match(allText(failed),/offset=12000/);
  assert.match(allText(failed),/Use offset <= 10000/);
  for(const name of ['command_execute','job_start']){
    const shell=renderToolPretty(doc,{call:{function:{name}},args:{executor:'bash',command:'pwd && date'},hasResult:false});
    assert.match(allText(shell),/bash -c .*pwd && date/);
  }
});
