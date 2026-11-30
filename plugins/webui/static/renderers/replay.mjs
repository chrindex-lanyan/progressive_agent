import {el,boundedPre} from './safe.mjs';
export function replayNodes(doc,result) {
  const summary=el(doc,'div','replay-summary');
  const yesNo=value=>value===true?'是':value===false?'否':'未知';
  for(const [key,label] of [['replayable','可回放'],['network_called','已访问网络'],['tools_called','已调用工具']])summary.append(el(doc,'span','badge',label+'：'+yesNo(result[key])));
  summary.append(el(doc,'p','','投影版本：'+JSON.stringify(result.projection_versions??[])));
  const nodes=[summary];
  for(const request of result.requests??[]){
    const item=el(doc,'div','replay-item');item.append(el(doc,'span','badge','匹配：'+yesNo(request.matches)),el(doc,'p','','快照事件 ID：'+String(request.snapshot_event_id??'—')),el(doc,'p','replay-sha','重建 SHA-256：'+String(request.rebuilt_sha256??'—')));nodes.push(item);
  }
  if(!result.requests?.length)nodes.push(el(doc,'p','hint','没有请求快照，未进行逐请求比对'));
  const details=el(doc,'details');details.append(el(doc,'summary','','完整回放结果'),boundedPre(doc,result));nodes.push(details);
  return nodes;
}
