// Render only the bounded summaries returned with an existing authorized read.
// This component owns no cache, requests, navigation or write controls.
import {el} from '../renderers/safe.mjs';

const fields=[['process','过程'],['structure','结构'],['relation_summary','关系说明']];
const plain=v=>v!==null&&typeof v==='object'&&!Array.isArray(v);
const count=v=>Number.isSafeInteger(v)&&v>=0;
const bytes=v=>new TextEncoder().encode(v).length;
const id=v=>typeof v==='string'&&/^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i.test(v);
function validText(value) {
  if(!plain(value)||typeof value.text!=='string'||!count(value.bytes)||typeof value.truncated!=='boolean')return false;
  const size=bytes(value.text);
  return size<=128&&value.bytes>=size&&value.truncated===(value.bytes>size);
}
function validRelations(value,itemId) {
  return plain(value)&&value.active_endpoints_only===true&&count(value.total)&&count(value.limit)&&value.limit<=3
    &&count(value.omitted)&&Array.isArray(value.items)&&value.items.length<=value.limit
    &&value.total===value.items.length+value.omitted
    &&new Set(value.items.map(row=>row?.id)).size===value.items.length
    &&value.items.every(row=>plain(row)&&id(row.id)&&id(row.from_item_id)&&id(row.to_item_id)
      &&row.from_item_id!==row.to_item_id&&[row.from_item_id,row.to_item_id].includes(itemId)
      &&['causal','composition','dependency','association','evolution'].includes(row.relation_type)
      &&['forward','reverse','bidirectional'].includes(row.direction)
      &&typeof row.confidence==='number'&&Number.isFinite(row.confidence)&&row.confidence>=0&&row.confidence<=1);
}

export function appendReadSummary(document,host,item,{relations=false}={}) {
  const section=el(document,'div','settings-kb-read-summary');
  const summary=item?.three_elements;
  if(plain(summary)&&fields.every(([key])=>validText(summary[key]))) {
    for(const [key,label]of fields) {
      const value=summary[key];
      const line=el(document,'p','',label+'：'+(value.text||(value.truncated?'（摘要未显示）':'（未提供）')));
      line.dataset.kbSummaryField=key;
      if(value.truncated)line.append(el(document,'span','hint','（摘要有省略，原文 '+value.bytes+' 字节）'));
      section.append(line);
    }
  } else section.append(el(document,'p','hint','三要素摘要不可用，请打开条目查看。'));
  if(relations) {
    const value=item?.relations;
    if(validRelations(value,item.id)) {
      section.append(el(document,'p','hint','已生效端点关系：'+value.total+' 条 · 显示 '+value.items.length
        +' 条'+(value.omitted?' · 省略 '+value.omitted+' 条':'')+'；完整关系请打开条目。'));
      for(const row of value.items) {
        const from=row.direction==='reverse'?row.to_item_id:row.from_item_id;
        const to=row.direction==='reverse'?row.from_item_id:row.to_item_id;
        section.append(el(document,'p','hint',row.relation_type+' · '+from+(row.direction==='bidirectional'?' ↔ ':' → ')+to));
      }
    } else section.append(el(document,'p','hint','关系摘要不可用，请打开条目查看。'));
  }
  host.append(section);
}
