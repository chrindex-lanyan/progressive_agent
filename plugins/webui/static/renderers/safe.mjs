// Untrusted text is never parsed by an HTML parser. No browser globals at import time.
export const MAX_CHARS=1024*1024;
export function formatBytes(n) {
  if(!Number.isFinite(n)||n<0)return '';
  if(n<1024)return n+' B';
  if(n<1024*1024)return (n/1024).toFixed(1).replace(/\.0$/,'')+' KB';
  return (n/(1024*1024)).toFixed(2).replace(/\.?0+$/,'')+' MB';
}
export const MAX_NODES=65536;
export const HIGHLIGHT_MAX_TOKENS=32768;
// A conservative file-reference shape for inline code. It only opts a token
// into a click callback; callers still decide whether the path is in scope.
const FILE_REFERENCE=/^(?![a-z][a-z0-9+.-]*:\/\/)(?:\.\/)?(?:[^\s/]+\/)*[^\s/]+\.[A-Za-z0-9][A-Za-z0-9._-]{0,15}(?::L?\d+(?:-L?\d+)?)?$/i;
export function fileReferencePath(value){
  if(typeof value!=='string'||value.length>512)return null;
  // Inline code can use Windows separators. The workspace RPC accepts relative slash paths.
  const text=value.trim().replaceAll('\\','/');
  if(!FILE_REFERENCE.test(text)||/^[a-z]:/i.test(text)||text.split('/').includes('..'))return null;
  return text.replace(/:L?\d+(?:-L?\d+)?$/i,'');
}
export function text(value) { return typeof value==='string'?value:JSON.stringify(value,null,2) ?? ''; }
export function clipped(value,max=MAX_CHARS) {
  const source=text(value); return source.length>max?source.slice(0,max)+'\n…（已截断）':source;
}
export function el(doc,tag,cls='',value) {
  const node=doc.createElement(tag); if(cls) node.className=cls;
  if(value!==undefined) node.textContent=String(value); return node;
}
// Leave the retained nodes connected when applying insertions/removals.
export function patchChildren(parent,nodes) {
  if(!parent.insertBefore)return parent.replaceChildren(...nodes);
  const kept=new Set(nodes);
  for(const child of [...parent.children])if(!kept.has(child))child.remove();
  let cursor=parent.firstElementChild;
  for(const child of nodes){
    if(child===cursor)cursor=cursor.nextElementSibling;
    else parent.insertBefore(child,cursor);
  }
}
export function safeUrl(value) {
  if(typeof value!=='string' || value.length>2048 || /[\s\u0000-\u001f\u007f]/.test(value)) return null;
  try {const u=new URL(value); return ['http:','https:','mailto:'].includes(u.protocol)?u.href:null;} catch {return null;}
}

// Math is converted to native MathML by the locally served KaTeX engine. The
// virtual tree is materialized element by element: no raw HTML parser or DOM HTML string injection,
// or inline style attributes are involved, so the strict CSP stays intact.
const MATH_NS='http://www.w3.org/1998/Math/MathML';
const MATH_MAX_CHARS=8192;
const MATH_MAX_NODES=4096;
function mathEngine() {
  const engine=globalThis.katex;
  return engine&&typeof engine.__renderToDomTree==='function'?engine:null;
}
const inlineMathStrict=code=>code==='unicodeTextInMathMode'?'error':'ignore';
function mathParses(tex,display=false,{strictUnicode=false}={}) {
  const engine=mathEngine();
  if(!engine || typeof engine.__parse!=='function' || typeof tex!=='string'
    || !tex.trim() || tex.length>MATH_MAX_CHARS) return false;
  try {
    engine.__parse(tex,{throwOnError:true,strict:strictUnicode?inlineMathStrict:'ignore',displayMode:display});
    return true;
  } catch { return false; }
}
function materializeMath(doc,vnode,budget) {
  if(!vnode) return null;
  if(vnode.text!==undefined) {
    if(++budget.count>budget.limit) return null;
    return doc.createTextNode(String(vnode.text));
  }
  if(++budget.count>budget.limit) return null;
  const tag=vnode.type||'span';
  const node=vnode.type && typeof doc.createElementNS==='function'
    ? doc.createElementNS(MATH_NS,tag)
    : doc.createElement(tag);
  if(vnode.classes?.length) node.className=vnode.classes.join(' ');
  for(const [name,value] of Object.entries(vnode.attributes||{})) {
    // MathML output carries no style attributes; ignore any from other output modes.
    if(name==='style' || /^on/i.test(name)) continue;
    node.setAttribute(name,String(value));
  }
  for(const child of vnode.children||[]) {
    const materialized=materializeMath(doc,child,budget);
    if(!materialized) return null;
    node.append(materialized);
  }
  return node;
}
function renderMath(doc,tex,display,remaining) {
  const engine=mathEngine();
  if(!engine || typeof tex!=='string' || !tex.trim() || tex.length>MATH_MAX_CHARS || remaining<8) return null;
  let virtual;
  try {
    virtual=engine.__renderToDomTree(tex,{output:'mathml',displayMode:display,throwOnError:true,strict:'ignore'});
  } catch { return null; }
  const budget={count:0,limit:Math.min(remaining-1,MATH_MAX_NODES)};
  const body=materializeMath(doc,virtual,budget);
  if(!body) return null;
  const wrap=el(doc,display?'div':'span',display?'math-block':'math-inline');
  wrap.append(body);
  return {node:wrap,count:budget.count+1};
}
function overlapsRange(ranges,start,end) {
  for(const [a,b] of ranges) {
    if(b<=start) continue;
    if(a>=end) break;
    return true;
  }
  return false;
}
function dollarMathAt(source,start,len,codeRanges=[]) {
  if(start>0 && source[start-1]==='$') return null;
  if(source[start+len]==='$') return null;
  if(overlapsRange(codeRanges,start,start+len)) return null;
  const before=start>0?source[start-1]:'';
  if(len===1 && before && /[A-Za-z0-9`\\]/.test(before)) return null;
  if(len===2 && before && /[A-Za-z0-9/_`\\]/.test(before)) return null;
  const first=source[start+len];
  if(first===undefined || (len===1 && /\s/.test(first))) return null;
  let p=start+len;
  while(p<source.length) {
    const ch=source[p];
    if(ch==='\\') { p+=2; continue; }
    if(ch==='$') {
      let q=p;
      while(source[q]==='$') q++;
      const run=q-p;
      if(run>len) return null;
      if(run===len) {
        if(overlapsRange(codeRanges,start,q)) return null;
        const tex=source.slice(start+len,p);
        const last=tex[tex.length-1];
        if(!tex.trim()) return null;
        if(len===1 && /\s/.test(last)) return null;
        const after=source[q]??'';
        if(len===1 && after && /[A-Za-z0-9`\\{(]/.test(after)) return null;
        if(len===2) {
          // Allow symmetric `$$ a + b $$` or tight `$$a+b$$`, but reject
          // shell PID prose like `PID is $$ (check /proc/$$)`.
          if(after && /[A-Za-z0-9/_`\\{(]/.test(after)) return null;
          if(/\s/.test(first) !== /\s/.test(last)) return null;
        }
        return mathParses(tex,false,{strictUnicode:true})?{end:q,tex}:null;
      }
      p=q;
      continue;
    }
    p++;
  }
  return null;
}
function parenMathAt(source,start,codeRanges=[]) {
  if(overlapsRange(codeRanges,start,start+2)) return null;
  let p=start+2;
  while(p<source.length) {
    const ch=source[p];
    if(ch==='\\') {
      const next=source[p+1];
      if(next===')') {
        if(overlapsRange(codeRanges,start,p+2)) return null;
        const tex=source.slice(start+2,p);
        return tex.trim() && mathParses(tex,false)?{end:p+2,tex}:null;
      }
      if(next==='(') return null;
      p+=2;
      continue;
    }
    p++;
  }
  return null;
}
function displayMathOpen(block) {
  if(block.startsWith('$$') && block[2]!=='$') return {kind:'dollar',rest:block.slice(2)};
  if(block.startsWith('\\[')) return {kind:'bracket',rest:block.slice(2)};
  return null;
}
function findDisplayMath(lines,index,block,base) {
  const open=displayMathOpen(block);
  if(!open) return null;
  const parts=[];
  let total=open.rest.length;
  for(let li=index;li<lines.length;li++) {
    let lineContent;
    if(li===index) lineContent=open.rest;
    else {
      const next=lines[li], prefix=indentPrefix(next), indent=indentPosition(prefix).column;
      if(indent<base && next.trim()) return null;
      lineContent=stripIndent(next,prefix,base);
      total+=lineContent.length+1;
    }
    if(total>MATH_MAX_CHARS) return null;
    if(open.kind==='dollar') {
      for(let p=0;p<lineContent.length;) {
        const ch=lineContent[p];
        if(ch==='\\') { p+=2; continue; }
        if(ch==='$') {
          let q=p;
          while(lineContent[q]==='$') q++;
          const run=q-p;
          if(run>2) return null;
          if(run===2) {
            if(lineContent.slice(q).trim()) return null;
            parts.push(lineContent.slice(0,p));
            const tex=parts.join('\n').trim();
            return mathParses(tex,true)?{tex,next:li+1}:null;
          }
          p=q;
          continue;
        }
        p++;
      }
    } else {
      for(let p=0;p<lineContent.length;) {
        const ch=lineContent[p];
        if(ch==='\\') {
          const next=lineContent[p+1];
          if(next===']') {
            if(lineContent.slice(p+2).trim()) return null;
            parts.push(lineContent.slice(0,p));
            const tex=parts.join('\n').trim();
            return mathParses(tex,true)?{tex,next:li+1}:null;
          }
          if(next==='[') return null;
          p+=2;
          continue;
        }
        p++;
      }
    }
    parts.push(lineContent);
  }
  return null;
}

const aliases=new Map(Object.entries({md:'markdown',markdown:'markdown',py:'python',python:'python',json:'json',
  sh:'bash',bash:'bash',shell:'bash',bat:'batch',cmd:'batch',batch:'batch',ps1:'powershell',pwsh:'powershell',powershell:'powershell',
  js:'javascript',javascript:'javascript',ts:'javascript',typescript:'javascript',rs:'rust',rust:'rust'}));
const fileLanguages=new Set(['md','markdown','json','sh','bash','bat','cmd','ps1','py']);
const words=Object.fromEntries(Object.entries({
  python:'and as assert async await break class continue def del elif else except False finally for from global if import in is lambda None nonlocal not or pass print raise return True try while with yield',
  bash:'case do done elif else esac export fi for function if in local readonly return select then until while',
  batch:'call do echo else endlocal exit for goto if in not pause set setlocal shift',
  powershell:'begin break catch class continue do else elseif end enum exit filter finally for foreach function if in param process return switch throw trap try until while',
  javascript:'async await break case catch class const continue default else export false for from function if import let new null return true try var while',
  rust:'async await const else enum false fn for if impl let match mod mut pub return self struct true use while',
  json:'true false null',
}).map(([name,list])=>[name,new Set(list.split(' '))]));
// Line-oriented visual hints only. Never interpret, validate, or execute the source.
const comments={python:String.raw`#[^\r\n]*`,bash:String.raw`(?<![^\s;|&()])#[^\r\n]*`,
  powershell:String.raw`#[^\r\n]*`,batch:String.raw`^[ \t]*@?(?:rem(?=[ \t\r\n]|$)|::)[^\r\n]*`,
  javascript:String.raw`//[^\r\n]*`,rust:String.raw`//[^\r\n]*`};
const doubleQuoted=String.raw`"(?:\\[^\r\n]|[^"\\\r\n])*"`;
const quoted=doubleQuoted+String.raw`|'(?:\\[^\r\n]|[^'\\\r\n])*'`;
const lexers=Object.fromEntries(Object.keys(words).map(name=>[name,new RegExp([
  ...(comments[name]?[`(?<comment>${comments[name]})`]:[]),
  `(?<string>${name==='json'?doubleQuoted:name==='powershell'?String.raw`"(?:\x60[^\r\n]|[^"\x60\r\n])*"|'(?:''|[^'\r\n])*'`:quoted})`,
  String.raw`\b(?<word>[A-Za-z_][A-Za-z_0-9]*)\b`,
].join('|'),name==='batch'?'gim':'gm')]));

export function highlight(doc,source,language) {
  const code=el(doc,'code');
  const name=aliases.get(language?.toLowerCase());
  if(source.length>MAX_CHARS || !name || !Object.hasOwn(lexers,name)) {
    code.textContent=source; return code;
  }
  let offset=0,count=0;
  for(const match of source.matchAll(lexers[name])) {
    const {comment,string,word}=match.groups;
    const kind=comment!==undefined?'comment':string!==undefined?'string':
      words[name].has(name==='batch'||name==='powershell'?word.toLowerCase():word)?'keyword':null;
    if(!kind)continue;
    if(++count>HIGHLIGHT_MAX_TOKENS) break;
    if(match.index>offset)code.append(doc.createTextNode(source.slice(offset,match.index)));
    code.append(el(doc,'span','code-'+kind,match[0]));
    offset=match.index+match[0].length;
  }
  if(offset<source.length)code.append(doc.createTextNode(source.slice(offset)));
  return code;
}

// A destination may include balanced parentheses, a quoted title or an
// angle-bracketed path. Keep the same bound as safeUrl for unmatched openers.
function linkDestination(source, from) {
  let depth=0;
  for(let i=from;i<source.length&&i<=from+2048;i++) {
    if(source[i]==='\\'&&/[()]/.test(source[i+1])) { i++; continue; }
    if(source[i]==='(')depth++;
    if(source[i]!==')')continue;
    if(depth>0){depth--;continue;}
    let path=source.slice(from,i).trim();
    const title=/\s+("[^"]*"|'[^']*')$/.exec(path);
    if(title)path=path.slice(0,title.index);
    if(path.startsWith('<')&&path.endsWith('>'))path=path.slice(1,-1);
    return {end:i+1,url:path.replace(/\\([()])/g,'$1'),title:title?.[1].slice(1,-1)};
  }
  return null;
}

// Index runs once so repeated unmatched delimiters never rescan the rest of the line.
function inlineSpans(source) {
  const runs=new Map(), allTicks=[];
  for(const m of source.matchAll(/`+/g)) {
    const width=m[0].length;
    if(!runs.has(width))runs.set(width,{starts:[],cursor:0});
    runs.get(width).starts.push(m.index);
    allTicks.push([m.index,width]);
  }
  // Pre-compute code-span ranges so inline `$` / `\(` scanning never starts
  // inside or crosses through backtick code spans (e.g. `$100, use `${VAR}``).
  const codeRanges=[];
  for(let i=0;i<allTicks.length;i++) {
    const [tickStart,width]=allTicks[i];
    if(codeRanges.length && tickStart<codeRanges[codeRanges.length-1][1]) continue;
    let close=-1;
    for(let j=i+1;j<allTicks.length;j++) {
      if(allTicks[j][1]===width) { close=allTicks[j][0]+width; break; }
    }
    if(close>tickStart) codeRanges.push([tickStart,close]);
  }
  const markers=/\\([\\`!*\[\]$])|\\\(|\$\$|\$|(!?)\[([^\]\n]{0,500})\]\(|(`+)|\*\*/g;
  const spans=[]; let strongStart=-1,strongIndex=0;
  for(let m;(m=markers.exec(source))!==null;) {
    const start=m.index, end=markers.lastIndex;
    if(m[1]!==undefined)spans.push({start,end,text:m[1]});
    else if(m[0]==='\\(') {
      const math=parenMathAt(source,start,codeRanges);
      if(math){spans.push({start,end:math.end,math:true,tex:math.tex,display:false});markers.lastIndex=math.end;}
    } else if(m[0][0]==='$') {
      const math=dollarMathAt(source,start,m[0].length,codeRanges);
      if(math){spans.push({start,end:math.end,math:true,tex:math.tex,display:false});markers.lastIndex=math.end;}
    } else if(m[2]!==undefined) {
      const dest=linkDestination(source,end);
      if(dest) {
        spans.push({start,...dest,text:m[3],image:m[2]==='!'});
        markers.lastIndex=dest.end;
      }
    } else if(m[4]!==undefined) {
      const run=runs.get(m[4].length);
      while(run?.starts[run.cursor]<end)run.cursor++;
      const close=run?.starts[run.cursor];
      if(close===undefined)continue;
      // Backslashes and other Markdown markers are literal inside a code span.
      const raw=source.slice(end,close);
      const text=raw.startsWith(' ')&&raw.endsWith(' ')&&/[^ ]/.test(raw)?raw.slice(1,-1):raw;
      markers.lastIndex=close+m[4].length;
      spans.push({start,end:markers.lastIndex,text,code:true});
    } else if(strongStart>=0&&start>strongStart+2&&!/\s/.test(source[start-1])) {
      // Only a single strong level is supported; its children cannot contain strong spans.
      const children=spans.splice(strongIndex);
      spans.push({start:strongStart,end,children}); strongStart=-1;
    } else if(end<source.length&&!/\s/.test(source[end])) {
      strongStart=start; strongIndex=spans.length;
    }
  }
  return spans;
}
// Reserve an element and text node each for the remainder and its notice.
const formatLimit=MAX_NODES-4;
const highlightReserve=3*HIGHLIGHT_MAX_TOKENS+3;
function appendInline(doc,node,source,spans,budget,reserve,offset,end,options) {
  for(const span of spans) {
    if(budget.count+4+reserve>formatLimit)break;
    if(span.start>offset){node.append(doc.createTextNode(source.slice(offset,span.start))); budget.count++;}
    if(span.math) {
      const rendered=renderMath(doc,span.tex,span.display,formatLimit-budget.count-reserve);
      if(rendered){node.append(rendered.node);budget.count+=rendered.count;}
      else{node.append(doc.createTextNode(source.slice(span.start,span.end)));budget.count++;}
      offset=span.end;
      continue;
    }
    if(span.children) {
      const strong=el(doc,'strong'); node.append(strong); budget.count++;
      // Retain enough room for the outer line's unformatted remainder too.
      appendInline(doc,strong,source,span.children,budget,reserve+1,span.start+2,span.end-2,options);
    } else if(span.url!==undefined) {
      const url=safeUrl(span.url);
      const local=!url&&options.localLink?.(span);
      if(local)node.append(local);
      else if(url) {
        const a=el(doc,'a','',span.image?'↗ '+(span.text||'外部图片'):span.text);
        a.setAttribute('href',url); a.setAttribute('rel','noopener noreferrer'); a.setAttribute('target','_blank');
        if(span.title||span.image)a.title=span.title||url;
        node.append(a);
      }
      else node.append(doc.createTextNode(source.slice(span.start,span.end)));
      budget.count+=2;
    } else if(span.code&&options.fileLink&&fileReferencePath(span.text)) {
      const path=fileReferencePath(span.text);
      const button=el(doc,'button','file-reference',span.text);
      button.type='button';button.title='在文件面板打开 '+path;button.onclick=()=>options.fileLink(path);
      node.append(button);budget.count+=2;
    } else {
      node.append(span.code?el(doc,'code','',span.text):doc.createTextNode(span.text));
      budget.count+=span.code?2:1;
    }
    offset=span.end;
  }
  if(offset<end){node.append(doc.createTextNode(source.slice(offset,end))); budget.count++;}
}
function inline(doc,node,source,budget,reserve,options) {
  appendInline(doc,node,source,inlineSpans(source),budget,reserve,0,source.length,options);
}
function cells(line) {
  if(!line?.includes('|'))return null;
  const value=line.trim().replace(/^\||\|$/g,'');
  return value.split('|').map(cell=>cell.trim());
}
const listItem=/^([-+*]|(\d{1,9})[.)])(\s+)(.+)$/;
function isThematicBreak(line) {
  const trimmed=line.trim();
  if(trimmed.length<3)return false;
  const ch=trimmed[0];
  if(ch!=='-'&&ch!=='*'&&ch!=='_')return false;
  let count=0;
  for(let k=0;k<trimmed.length;k++){
    const c=trimmed[k];
    if(c===ch)count++;
    else if(c!==' '&&c!=='\t')return false;
  }
  return count>=3;
}
const openingFence=/^(`{3,}|~{3,})(.*)$/;
const closingFence=/^(`{3,}|~{3,})\s*$/;
function fenceAt(line) {
  const match=openingFence.exec(line);
  return match&&(match[1][0]!=='`'||!match[2].includes('`'))?match:null;
}
const indentPrefix=line=>/^[ \t]*/.exec(line)[0];
function indentPosition(whitespace,column=0,limit=Infinity) {
  let index=0;
  while(index<whitespace.length&&column<limit)column+=whitespace[index++]==='\t'?4-column%4:1;
  return {index,column};
}
const leadingColumns=line=>indentPosition(indentPrefix(line)).column;
function stripIndent(line,prefix,columns) {
  if(!columns)return line;
  const {index,column}=indentPosition(prefix,0,columns);
  // Keep the unconsumed part of a Tab without expanding any later Tabs.
  return ' '.repeat(Math.max(0,column-columns))+line.slice(index);
}
export function markdown(doc,value,options={}) {
  const {codeHighlight=true}=options;
  const root=el(doc,'div','markdown'); const source=clipped(value);
  const lines=source.split(/\r?\n/); const budget={count:1};
  const lists=[];
  function appendRemainder(i) {
    root.append(el(doc,'pre','',lines.slice(i).join('\n')),el(doc,'p','hint','格式节点达到上限；余下内容按纯文本显示'));
  }
  function appendFence(parent,i,[,marker,info],base,openingIndent=base) {
    const body=[]; i++;
    for(;i<lines.length;i++) {
      const next=lines[i], prefix=indentPrefix(next), indent=indentPosition(prefix).column;
      if(indent<base&&next.trim())break; // End of the containing list item.
      const close=indent-base<=3?closingFence.exec(next.slice(prefix.length))?.[1]:undefined;
      if(close?.[0]===marker[0]&&close.length>=marker.length){i++;break;}
      body.push(stripIndent(next,prefix,openingIndent));
    }
    const pre=el(doc,'pre'), content=body.join('\n');
    const language=info.trim().split(/\s+/,1)[0];
    if(String(language).toLowerCase()==='math') {
      const rendered=renderMath(doc,content.trim(),true,formatLimit-budget.count);
      if(rendered){parent.append(rendered.node);budget.count+=rendered.count;return i;}
    }
    const code=codeHighlight&&budget.count+highlightReserve<=formatLimit?highlight(doc,content,language):el(doc,'code','',content);
    pre.append(code); parent.append(pre);
    budget.count+=2+(code.childNodes.length?[...code.childNodes].reduce((n,child)=>n+(child.nodeType===1?2:1),0):1);
    return i;
  }
  let separated=false;
  for(let i=0;i<lines.length;) {
    if(budget.count+3>formatLimit){appendRemainder(i);break;}
    const raw=lines[i];
    if(!raw.trim()){separated=true;i++;continue;}
    const afterBlank=separated; separated=false;
    const prefix=indentPrefix(raw), indent=indentPosition(prefix).column;
    // Keep a list container open only while the line reaches its item content column.
    let depth=lists.length;
    while(depth&&indent<lists[depth-1].contentIndent)depth--;
    const container=lists[depth-1];
    const base=container?.contentIndent??0, parent=container?.item??root;
    const block=indent-base<=3?raw.slice(prefix.length):'';
    const fence=fenceAt(block);
    if(fence) {
      lists.length=depth;
      i=appendFence(parent,i,fence,base,indent);
      continue;
    }
    if(isThematicBreak(block)) {
      lists.length=depth;
      parent.append(el(doc,'hr'));
      budget.count++;
      i++;
      continue;
    }
    const display=findDisplayMath(lines,i,block,base);
    if(display) {
      const rendered=renderMath(doc,display.tex,true,formatLimit-budget.count);
      if(rendered) {
        lists.length=depth;
        parent.append(rendered.node);
        budget.count+=rendered.count;
        i=display.next;
        continue;
      }
    }
    const line=stripIndent(raw,prefix,base);
    const item=listItem.exec(block), itemFence=item&&fenceAt(item[4]);
    const headers=!itemFence&&cells(line), separator=headers&&cells(lines[i+1]);
    if(headers&&separator?.length===headers.length&&leadingColumns(lines[i+1])>=base&&separator.every(cell=>/^:?-{3,}:?$/.test(cell))
      &&budget.count+5+2*headers.length<=formatLimit) {
      const wrap=el(doc,'div','markdown-table'), table=el(doc,'table'), head=el(doc,'thead'), body=el(doc,'tbody');
      lists.length=depth;
      table.append(head,body);wrap.append(table);parent.append(wrap);budget.count+=4;
      function row(parent,values,tag){
        const tr=el(doc,'tr');parent.append(tr);budget.count++;
        values.forEach((value,index)=>{
          const cell=el(doc,tag);tr.append(cell);budget.count++;
          inline(doc,cell,value,budget,2*(values.length-index-1),options);
        });
      }
      row(head,headers,'th');i+=2;
      for(;i<lines.length; i++){
        const values=cells(lines[i]);
        if(values?.length!==headers.length || leadingColumns(lines[i])<base || budget.count+1+2*values.length>formatLimit)break;
        row(body,values,'td');
      }
      continue;
    }
    if(item) {
      const [,marker,start,spacing,label]=item;
      const kind=marker.at(-1);
      const contentIndent=indentPosition(spacing,indent+marker.length).column;
      const previous=lists[depth], number=start===undefined?undefined:Number(start);
      // A blank line only restarts numbering if the marker differs from the next displayed number.
      const orderedRestart=afterBlank&&number!==undefined&&number!==previous?.nextNumber;
      let list=!orderedRestart&&previous?.kind===kind?previous.list:null;
      const renderedNumber=list?previous.nextNumber:number;
      if(itemFence&&budget.count+(list?1:2)+3>formatLimit){appendRemainder(i);break;}
      if(!list) {
        list=el(doc,number===undefined?'ul':'ol');
        if(number!==undefined)list.setAttribute('start',String(number));
        parent.append(list);budget.count++;
      }
      const li=el(doc,'li');list.append(li);budget.count++;
      lists.length=depth+1;
      lists[depth]={kind,list,item:li,contentIndent,nextNumber:renderedNumber===undefined?undefined:renderedNumber+1};
      if(itemFence)i=appendFence(li,i,itemFence,contentIndent);
      else {inline(doc,li,label,budget,0,options);i++;}
      continue;
    }
    lists.length=depth;
    i++;
    const heading=/^(#{1,6}) (.*)$/.exec(line);
    const p=el(doc,heading?'h'+Math.min(heading[1].length+3,6):'p');
    budget.count++; inline(doc,p,heading?heading[2]:line,budget,0,options); parent.append(p);
  }
  return root;
}
export function boundedPre(doc,value,cls='') {return el(doc,'pre',cls,clipped(value));}
export function filePreview(doc,value,sourcePath) {
  const ext=typeof sourcePath==='string'?/\.([a-z0-9]+)$/i.exec(sourcePath)?.[1].toLowerCase():null;
  if(!fileLanguages.has(ext))return boundedPre(doc,value,'artifact-text');
  if(aliases.get(ext)==='markdown')return markdown(doc,value);
  return codePreview(doc,value,ext);
}
export function codePreview(doc,value,language) {
  const pre=el(doc,'pre','artifact-text syntax-preview');
  pre.append(highlight(doc,clipped(value),language));return pre;
}
