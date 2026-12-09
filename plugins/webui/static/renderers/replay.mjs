import {el,boundedPre} from './safe.mjs';
export function replayNodes(doc,result) {
  const summary=el(doc,'div','replay-summary');
  const rep=result.replayable;
  summary.append(el(doc,'span','badge '+(rep===true?'is-ok':rep===false?'is-error':''),rep===true?'可回放':rep===false?'不可回放':'可回放：—'));
  if(result.network_called===true)summary.append(el(doc,'span','badge is-warn','已访问网络'));
  if(result.tools_called===true)summary.append(el(doc,'span','badge is-warn','已调用工具'));
  summary.append(el(doc,'p','hint','投影版本 '+JSON.stringify(result.projection_versions??[])));
  const nodes=[summary];
  for(const request of result.requests??[]){
    const m=request.matches;
    const item=el(doc,'div','replay-item');
    item.append(
      el(doc,'span','badge '+(m===true?'is-ok':m===false?'is-error':''),m===true?'一致':m===false?'不一致':'—'),
      el(doc,'p','','快照 '+String(request.snapshot_event_id??'—')),
      el(doc,'p','replay-sha','SHA-256 '+String(request.rebuilt_sha256??'—')),
    );
    nodes.push(item);
  }
  if(!result.requests?.length)nodes.push(el(doc,'p','hint','[空]'));
  const details=el(doc,'details');details.append(el(doc,'summary','','原始 JSON'),boundedPre(doc,result));nodes.push(details);
  return nodes;
}
