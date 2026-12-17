// Pure-DOM, zero-innerHTML, multiline-aware syntax highlighter for the WebUI file space.
// Supports 25+ common programming, shader, markup, and config languages using Catppuccin
// theme tokens defined in theme.css (zero hardcoded hex in styles.css, strict CSP safe).

export const MAX_HIGHLIGHT_CHARS = 1024 * 1024;
export const MAX_HIGHLIGHT_TOKENS = 32_768;
export const HIGHLIGHT_BACKDROP_MAX_CHARS = 512 * 1024;
export const HIGHLIGHT_BACKDROP_MAX_TOKENS = 32_768;

const LANG_LABELS = {
  rust: 'Rust',
  c: 'C',
  cpp: 'C++',
  zig: 'Zig',
  go: 'Go',
  java: 'Java',
  kotlin: 'Kotlin',
  csharp: 'C#',
  swift: 'Swift',
  glsl: 'GLSL',
  wgsl: 'WGSL',
  javascript: 'JavaScript',
  typescript: 'TypeScript',
  python: 'Python',
  lua: 'Lua',
  ruby: 'Ruby',
  bash: 'Shell',
  powershell: 'PowerShell',
  batch: 'Batch',
  sql: 'SQL',
  json: 'JSON',
  toml: 'TOML',
  yaml: 'YAML',
  ini: 'INI',
  html: 'HTML',
  xml: 'XML',
  css: 'CSS',
  diff: 'Diff',
  makefile: 'Makefile',
  cmake: 'CMake',
  dockerfile: 'Dockerfile',
  markdown: 'Markdown',
  text: '纯文本',
};

const EXT_TO_LANG = new Map([
  ['rs', 'rust'],
  ['c', 'c'], ['h', 'c'],
  ['cc', 'cpp'], ['cpp', 'cpp'], ['cxx', 'cpp'], ['hpp', 'cpp'], ['hh', 'cpp'], ['hxx', 'cpp'], ['inl', 'cpp'],
  ['zig', 'zig'],
  ['go', 'go'],
  ['java', 'java'],
  ['kt', 'kotlin'], ['kts', 'kotlin'],
  ['cs', 'csharp'],
  ['swift', 'swift'],
  ['glsl', 'glsl'], ['vert', 'glsl'], ['frag', 'glsl'], ['comp', 'glsl'], ['geom', 'glsl'], ['tesc', 'glsl'], ['tese', 'glsl'], ['hlsl', 'glsl'],
  ['wgsl', 'wgsl'],
  ['js', 'javascript'], ['mjs', 'javascript'], ['cjs', 'javascript'], ['jsx', 'javascript'],
  ['ts', 'typescript'], ['mts', 'typescript'], ['cts', 'typescript'], ['tsx', 'typescript'],
  ['py', 'python'], ['pyi', 'python'], ['pyw', 'python'],
  ['lua', 'lua'],
  ['rb', 'ruby'],
  ['sh', 'bash'], ['bash', 'bash'], ['zsh', 'bash'], ['fish', 'bash'],
  ['ps1', 'powershell'], ['psm1', 'powershell'],
  ['bat', 'batch'], ['cmd', 'batch'],
  ['sql', 'sql'],
  ['json', 'json'], ['jsonc', 'json'], ['jsonl', 'json'],
  ['toml', 'toml'], ['lock', 'toml'],
  ['yaml', 'yaml'], ['yml', 'yaml'],
  ['ini', 'ini'], ['cfg', 'ini'], ['conf', 'ini'], ['env', 'ini'], ['properties', 'ini'],
  ['html', 'html'], ['htm', 'html'], ['vue', 'html'], ['svelte', 'html'],
  ['xml', 'xml'], ['svg', 'xml'], ['plist', 'xml'], ['xaml', 'xml'],
  ['css', 'css'], ['scss', 'css'], ['sass', 'css'], ['less', 'css'],
  ['diff', 'diff'], ['patch', 'diff'],
  ['mk', 'makefile'], ['mak', 'makefile'],
  ['cmake', 'cmake'],
  ['dockerfile', 'dockerfile'],
  ['md', 'markdown'], ['markdown', 'markdown'], ['mdx', 'markdown'],
]);

const NAME_TO_LANG = new Map([
  ['dockerfile', 'dockerfile'],
  ['makefile', 'makefile'],
  ['gnumakefile', 'makefile'],
  ['justfile', 'makefile'],
  ['cmakelists.txt', 'cmake'],
  ['cargo.lock', 'toml'],
  ['.gitignore', 'bash'],
  ['.gitattributes', 'ini'],
  ['.dockerignore', 'bash'],
  ['.editorconfig', 'ini'],
  ['.bashrc', 'bash'],
  ['.zshrc', 'bash'],
  ['.profile', 'bash'],
]);

const FOUR_SPACE_LANGS = new Set([
  'rust', 'python', 'c', 'cpp', 'zig', 'go', 'java', 'kotlin', 'csharp', 'swift', 'glsl', 'wgsl', 'sql', 'powershell',
]);

export function indentUnitFor(langId) {
  return FOUR_SPACE_LANGS.has(langId) ? '    ' : '  ';
}

export function detectLanguage(filePath) {
  const raw = String(filePath || '');
  const base = raw.split('/').pop()?.toLowerCase() || '';
  if (NAME_TO_LANG.has(base)) {
    const id = NAME_TO_LANG.get(base);
    return {id, label: LANG_LABELS[id] || id};
  }
  if (base.startsWith('.env')) return {id: 'ini', label: 'Env'};
  if (base.startsWith('dockerfile.')) return {id: 'dockerfile', label: 'Dockerfile'};
  const match = /\.([a-z0-9]+)$/i.exec(base);
  const ext = match ? match[1].toLowerCase() : '';
  const id = EXT_TO_LANG.get(ext) || 'text';
  return {id, label: LANG_LABELS[id] || '纯文本'};
}

const wordSet = list => new Set(list.split(' ').filter(Boolean));

const KEYWORDS = {
  rust: wordSet('as async await break const continue crate dyn else enum extern false fn for if impl in let loop match mod move mut pub ref return self Self static struct super trait true type unsafe use where while yield macro_rules'),
  c: wordSet('auto break case const continue default do else enum extern for goto if inline register restrict return sizeof static struct switch typedef union volatile while NULL true false _Alignas _Alignof _Atomic _Bool _Static_assert'),
  cpp: wordSet('alignas alignof and auto bool break case catch class co_await co_return co_yield concept const consteval constexpr constinit const_cast continue decltype default delete do dynamic_cast else enum explicit export extern false final float for friend goto if inline mutable namespace new noexcept nullptr operator override private protected public reinterpret_cast requires return sizeof static static_assert static_cast struct switch template this throw true try typedef typeid typename union using virtual void volatile while'),
  zig: wordSet('addrspace align allowzero and anyframe anytype asm async await break callconv catch comptime const continue defer else enum errdefer error export extern false fn for if inline linksection noalias nosuspend null orelse packed pub resume return struct suspend switch test threadlocal true try undefined union unreachable usingnamespace var volatile while'),
  go: wordSet('break case chan const continue default defer else fallthrough false for func go goto if import interface iota map nil package range return select struct switch true type var'),
  java: wordSet('abstract assert break case catch class const continue default do else enum extends false final finally for if implements import instanceof interface native new null package private protected public record return sealed static strictfp super switch synchronized this throw throws transient true try var void volatile while yield'),
  kotlin: wordSet('abstract actual annotation as break by catch class companion const constructor continue crossinline data do else enum expect external false final finally for fun get if import in infix init inline inner interface internal is lateinit noinline null object open operator out override package private protected public reified return sealed set super suspend tailrec this throw true try typealias val var vararg when where while'),
  csharp: wordSet('abstract as async await base break case catch checked class const continue default delegate do else enum event explicit extern false finally fixed for foreach goto if implicit in interface internal is lock namespace new null object operator out override params private protected public readonly record ref return sealed sizeof stackalloc static struct switch this throw true try typeof unchecked unsafe using var virtual void volatile while yield'),
  swift: wordSet('actor as associatedtype async await break case catch class continue default defer deinit do else enum extension fallthrough false fileprivate final for func guard if import in init inout internal is let nil open operator private protocol public repeat rethrows return self Self static struct subscript super switch throw throws true try typealias var where while'),
  glsl: wordSet('attribute break case centroid const continue default discard do else false flat for highp if in inout invariant layout lowp mediump noperspective out patch precision return sample smooth struct subroutine switch true uniform varying void while buffer coherent readonly writeonly shared'),
  wgsl: wordSet('alias bitcast break case const const_assert continue continuing default diagnostic discard else enable false fn for if let loop override return struct switch true var while'),
  javascript: wordSet('as async await break case catch class const continue debugger default delete do else export extends false finally for from function get if import in instanceof let new null of return set static super switch this throw true try typeof undefined var void while with yield'),
  typescript: wordSet('abstract as asserts async await break case catch class const continue debugger declare default delete do else enum export extends false finally for from function get if implements import in infer instanceof interface is keyof let module namespace never new null of override private protected public readonly return satisfies set static super switch this throw true try type typeof undefined unique unknown var void while with yield'),
  python: wordSet('and as assert async await break case class continue def del elif else except False finally for from global if import in is lambda match None nonlocal not or pass raise return True try while with yield'),
  lua: wordSet('and break do else elseif end false for function goto if in local nil not or repeat return then true until while'),
  ruby: wordSet('alias and begin break case class def defined do else elsif end ensure false for if in module next nil not or redo rescue retry return self super then true undef unless until when while yield require require_relative'),
  bash: wordSet('case do done elif else esac export fi for function if in local readonly return select set shift source then trap typeset unset until while true false'),
  powershell: wordSet('begin break catch class continue data do dynamicparam else elseif end enum exit filter finally for foreach from function if in param process return switch throw trap try until using var while'),
  batch: wordSet('call cd cls copy del dir do echo else endlocal errorlevel exist exit for goto if in md mkdir move not off on pause popd pushd rd rem ren rmdir set setlocal shift start title type'),
  sql: wordSet('select from where join inner left right full outer cross on group by having order asc desc limit offset insert into values update set delete create alter drop table index view trigger schema database primary foreign key references unique not null default check constraint as distinct union all exists in between like ilike is and or case when then else end begin commit rollback transaction with recursive returning explain pragma'),
  json: wordSet('true false null'),
  cmake: wordSet('cmake_minimum_required project add_executable add_library target_link_libraries target_include_directories target_compile_options target_compile_definitions find_package set option if elseif else endif foreach endforeach function endfunction macro endmacro message include install add_subdirectory list string file'),
  dockerfile: wordSet('from run cmd label maintainer expose env add copy entrypoint volume user workdir arg onbuild stopsignal healthcheck shell as'),
};

const TYPES = {
  rust: wordSet('bool char str i8 i16 i32 i64 i128 isize u8 u16 u32 u64 u128 usize f32 f64 String Vec Option Result Box Arc Rc Cell RefCell Mutex RwLock HashMap HashSet BTreeMap BTreeSet Path PathBuf Pin Future'),
  c: wordSet('void char short int long float double signed unsigned size_t ssize_t ptrdiff_t int8_t int16_t int32_t int64_t uint8_t uint16_t uint32_t uint64_t uintptr_t intptr_t bool FILE'),
  cpp: wordSet('void char wchar_t char8_t char16_t char32_t short int long float double signed unsigned size_t ptrdiff_t int8_t int16_t int32_t int64_t uint8_t uint16_t uint32_t uint64_t string string_view vector array map unordered_map set optional variant tuple unique_ptr shared_ptr weak_ptr span'),
  zig: wordSet('bool void noreturn type anyerror comptime_int comptime_float usize isize u8 u16 u32 u64 u128 i8 i16 i32 i64 i128 f16 f32 f64 f80 f128 c_int c_uint c_char'),
  go: wordSet('any bool byte comparable complex64 complex128 error float32 float64 int int8 int16 int32 int64 rune string uint uint8 uint16 uint32 uint64 uintptr'),
  java: wordSet('boolean byte char double float int long short String Object Integer Long Double Boolean List Map Set Optional'),
  kotlin: wordSet('Any Boolean Byte Char Double Float Int Long Nothing Short String Unit List MutableList Map Set'),
  csharp: wordSet('bool byte char decimal double float int long nint nuint sbyte short string uint ulong ushort Task List Dictionary'),
  swift: wordSet('Any Bool Character Double Float Int Int32 Int64 String UInt UInt8 Void Array Dictionary Set Optional'),
  glsl: wordSet('bool int uint float double vec2 vec3 vec4 dvec2 dvec3 dvec4 bvec2 bvec3 bvec4 ivec2 ivec3 ivec4 uvec2 uvec3 uvec4 mat2 mat3 mat4 mat2x3 mat2x4 mat3x2 mat3x4 mat4x2 mat4x3 sampler2D sampler3D samplerCube sampler2DShadow image2D'),
  wgsl: wordSet('bool f16 f32 i32 u32 vec2 vec3 vec4 mat2x2 mat3x3 mat4x4 array ptr sampler texture_2d atomic'),
  typescript: wordSet('string number boolean symbol bigint object any void unknown never Promise Array Record Map Set Partial Required Readonly Pick Omit'),
  python: wordSet('int float str bytes bool list dict set tuple object type range slice Exception ValueError TypeError RuntimeError KeyError Path Any Optional Union Sequence Mapping Callable'),
};

const C_LIKE = new Set([
  'rust', 'c', 'cpp', 'zig', 'go', 'java', 'kotlin', 'csharp', 'swift', 'glsl', 'wgsl', 'javascript', 'typescript',
]);
const HASH_COMMENT = new Set(['python', 'ruby', 'bash', 'powershell', 'toml', 'yaml', 'ini', 'makefile', 'cmake', 'dockerfile']);
const NUMBER_RE = /^(?:0[xX][0-9a-fA-F_]+|0[bB][01_]+|0[oO][0-7_]+|\d[\d_]*(?:\.[\d_]+)?(?:[eE][+-]?[\d_]+)?(?:[a-zA-Z]\w*)?)/;
const IDENT_RE = /^[A-Za-z_$][A-Za-z0-9_$]*/;
const PASCAL_TYPE_RE = /^[A-Z][A-Za-z0-9]*[a-z][A-Za-z0-9]*$/;

function span(doc, cls, text) {
  const node = doc.createElement('span');
  node.className = cls;
  node.textContent = text;
  return node;
}

function pushToken(doc, out, state, cls, text) {
  if (!text) return;
  if (!cls || state.tokens >= state.maxTokens) {
    if (cls && state.tokens >= state.maxTokens) state.capped = true;
    out.push(doc.createTextNode(text));
    return;
  }
  state.tokens++;
  out.push(span(doc, cls, text));
}

function scanQuoted(line, start, quote, allowEscape = true, doubleEscape = false) {
  let i = start + 1;
  while (i < line.length) {
    const ch = line[i];
    if (allowEscape && ch === '\\' && i + 1 < line.length) {
      i += 2;
      continue;
    }
    if (doubleEscape && ch === quote && line[i + 1] === quote) {
      i += 2;
      continue;
    }
    if (ch === quote) return i + 1;
    i++;
  }
  return line.length;
}

function tokenizeDiffLine(doc, line, state) {
  const out = [];
  if (line.startsWith('+++') || line.startsWith('---') || line.startsWith('diff ') || line.startsWith('index ')) {
    pushToken(doc, out, state, 'code-meta', line);
  } else if (line.startsWith('@@')) {
    pushToken(doc, out, state, 'code-prop', line);
  } else if (line.startsWith('+')) {
    pushToken(doc, out, state, 'code-diff-add', line);
  } else if (line.startsWith('-')) {
    pushToken(doc, out, state, 'code-diff-del', line);
  } else {
    out.push(doc.createTextNode(line));
  }
  return out;
}

function tokenizeMarkupLine(doc, line, state) {
  const out = [];
  let i = 0;
  let plain = '';
  const flush = () => {
    if (plain) {
      out.push(doc.createTextNode(plain));
      plain = '';
    }
  };
  while (i < line.length) {
    if (state.block === 'html-comment') {
      const end = line.indexOf('-->', i);
      if (end < 0) {
        flush();
        pushToken(doc, out, state, 'code-comment', line.slice(i));
        return out;
      }
      flush();
      pushToken(doc, out, state, 'code-comment', line.slice(i, end + 3));
      state.block = null;
      i = end + 3;
      continue;
    }
    if (line.startsWith('<!--', i)) {
      flush();
      state.block = 'html-comment';
      continue;
    }
    if (line[i] === '<' && (line[i + 1] === '/' || line[i + 1] === '!' || line[i + 1] === '?' || /[A-Za-z]/.test(line[i + 1] || ''))) {
      flush();
      const close = line.indexOf('>', i);
      const segEnd = close >= 0 ? close + 1 : line.length;
      const tag = line.slice(i, segEnd);
      const m = /^(<\/?[!?]?[A-Za-z0-9:_-]+)([\s\S]*?)(\/?>|\?>)?$/.exec(tag);
      if (!m) {
        pushToken(doc, out, state, 'code-tag', tag);
      } else {
        pushToken(doc, out, state, 'code-tag', m[1]);
        const rest = m[2] || '';
        let k = 0;
        while (k < rest.length) {
          if (rest[k] === '"' || rest[k] === "'") {
            const end = scanQuoted(rest, k, rest[k], false);
            pushToken(doc, out, state, 'code-string', rest.slice(k, end));
            k = end;
          } else if (/[A-Za-z_:@-]/.test(rest[k])) {
            let e = k + 1;
            while (e < rest.length && /[A-Za-z0-9_.:@-]/.test(rest[e])) e++;
            pushToken(doc, out, state, 'code-prop', rest.slice(k, e));
            k = e;
          } else {
            out.push(doc.createTextNode(rest[k]));
            k++;
          }
        }
        if (m[3]) pushToken(doc, out, state, 'code-tag', m[3]);
      }
      i = segEnd;
      continue;
    }
    plain += line[i++];
  }
  flush();
  return out;
}

function tokenizeConfigLine(doc, line, lang, state) {
  const out = [];
  const trimmed = line.trimStart();
  const lead = line.length - trimmed.length;
  if (trimmed.startsWith('#') || (lang === 'ini' && trimmed.startsWith(';'))) {
    if (lead) out.push(doc.createTextNode(line.slice(0, lead)));
    pushToken(doc, out, state, 'code-comment', trimmed);
    return out;
  }
  if ((lang === 'toml' || lang === 'ini') && trimmed.startsWith('[')) {
    const end = line.lastIndexOf(']');
    if (end > lead) {
      if (lead) out.push(doc.createTextNode(line.slice(0, lead)));
      pushToken(doc, out, state, 'code-meta', line.slice(lead, end + 1));
      if (end + 1 < line.length) out.push(...tokenizeGeneralLine(doc, line.slice(end + 1), lang, state));
      return out;
    }
  }
  const sepMatch = lang === 'yaml'
    ? /^(\s*(?:-\s+)?)([A-Za-z0-9_."'-]+)(\s*:)(.*)$/.exec(line)
    : /^(\s*)([A-Za-z0-9_."'-]+)(\s*=)(.*)$/.exec(line);
  if (sepMatch) {
    if (sepMatch[1]) out.push(doc.createTextNode(sepMatch[1]));
    pushToken(doc, out, state, 'code-prop', sepMatch[2]);
    out.push(doc.createTextNode(sepMatch[3]));
    if (sepMatch[4]) out.push(...tokenizeGeneralLine(doc, sepMatch[4], lang, state));
    return out;
  }
  return tokenizeGeneralLine(doc, line, lang, state);
}

function tokenizeCssLine(doc, line, state) {
  const out = [];
  let i = 0;
  let plain = '';
  const flush = () => {
    if (plain) {
      out.push(doc.createTextNode(plain));
      plain = '';
    }
  };
  while (i < line.length) {
    if (state.block === 'c-comment') {
      const end = line.indexOf('*/', i);
      if (end < 0) {
        flush();
        pushToken(doc, out, state, 'code-comment', line.slice(i));
        return out;
      }
      flush();
      pushToken(doc, out, state, 'code-comment', line.slice(i, end + 2));
      state.block = null;
      i = end + 2;
      continue;
    }
    if (line.startsWith('/*', i)) {
      flush();
      state.block = 'c-comment';
      continue;
    }
    if (line.startsWith('//', i)) {
      flush();
      pushToken(doc, out, state, 'code-comment', line.slice(i));
      return out;
    }
    if (line[i] === '"' || line[i] === "'") {
      flush();
      const end = scanQuoted(line, i, line[i]);
      pushToken(doc, out, state, 'code-string', line.slice(i, end));
      i = end;
      continue;
    }
    if (line[i] === '@') {
      const m = /^@[a-zA-Z-]+/.exec(line.slice(i));
      if (m) {
        flush();
        pushToken(doc, out, state, 'code-meta', m[0]);
        i += m[0].length;
        continue;
      }
    }
    if (line[i] === '-' && line[i + 1] === '-') {
      const m = /^--[a-zA-Z0-9_-]+/.exec(line.slice(i));
      if (m) {
        flush();
        pushToken(doc, out, state, 'code-prop', m[0]);
        i += m[0].length;
        continue;
      }
    }
    if (line[i] === '#' && /^#[0-9a-fA-F]{3,8}\b/.test(line.slice(i))) {
      const m = /^#[0-9a-fA-F]{3,8}/.exec(line.slice(i));
      flush();
      pushToken(doc, out, state, 'code-number', m[0]);
      i += m[0].length;
      continue;
    }
    if (/[a-zA-Z-]/.test(line[i])) {
      const m = /^[a-zA-Z-]+(?=\s*:)/.exec(line.slice(i));
      if (m && (i === 0 || /[\s{;]/.test(line[i - 1]))) {
        flush();
        pushToken(doc, out, state, 'code-prop', m[0]);
        i += m[0].length;
        continue;
      }
    }
    if (/\d/.test(line[i]) && (i === 0 || !/[A-Za-z0-9_-]/.test(line[i - 1]))) {
      const m = /^\d+(?:\.\d+)?(?:px|rem|em|dvh|vh|vw|%|ms|s|deg|fr|lh|ch)?/.exec(line.slice(i));
      if (m) {
        flush();
        pushToken(doc, out, state, 'code-number', m[0]);
        i += m[0].length;
        continue;
      }
    }
    plain += line[i++];
  }
  flush();
  return out;
}

function tokenizeGeneralLine(doc, line, lang, state) {
  const out = [];
  const kw = KEYWORDS[lang];
  const ty = TYPES[lang];
  const isCLike = C_LIKE.has(lang);
  const hasHash = HASH_COMMENT.has(lang);
  const caseInsensitive = lang === 'sql' || lang === 'batch' || lang === 'powershell' || lang === 'cmake' || lang === 'dockerfile';
  let i = 0;
  let plain = '';
  const flush = () => {
    if (plain) {
      out.push(doc.createTextNode(plain));
      plain = '';
    }
  };

  while (i < line.length) {
    if (state.block === 'c-comment') {
      const end = line.indexOf('*/', i);
      if (end < 0) {
        flush();
        pushToken(doc, out, state, 'code-comment', line.slice(i));
        return out;
      }
      flush();
      pushToken(doc, out, state, 'code-comment', line.slice(i, end + 2));
      state.block = null;
      i = end + 2;
      continue;
    }
    if (state.block === 'py-triple-dq' || state.block === 'py-triple-sq') {
      const delim = state.block === 'py-triple-dq' ? '"'.repeat(3) : "'".repeat(3);
      const end = line.indexOf(delim, i);
      if (end < 0) {
        flush();
        pushToken(doc, out, state, 'code-string', line.slice(i));
        return out;
      }
      flush();
      pushToken(doc, out, state, 'code-string', line.slice(i, end + 3));
      state.block = null;
      i = end + 3;
      continue;
    }
    if (state.block === 'backtick') {
      let k = i;
      while (k < line.length) {
        if (line[k] === '\\' && lang !== 'go' && k + 1 < line.length) { k += 2; continue; }
        if (line[k] === '`') {
          flush();
          pushToken(doc, out, state, 'code-string', line.slice(i, k + 1));
          state.block = null;
          i = k + 1;
          break;
        }
        k++;
      }
      if (state.block === 'backtick') {
        flush();
        pushToken(doc, out, state, 'code-string', line.slice(i));
        return out;
      }
      continue;
    }

    const ch = line[i];

    // Comments
    if ((isCLike || lang === 'json') && ch === '/' && line[i + 1] === '/') {
      flush();
      pushToken(doc, out, state, 'code-comment', line.slice(i));
      return out;
    }
    if ((isCLike || lang === 'sql' || lang === 'json') && ch === '/' && line[i + 1] === '*') {
      flush();
      const end = line.indexOf('*/', i + 2);
      if (end < 0) {
        pushToken(doc, out, state, 'code-comment', line.slice(i));
        state.block = 'c-comment';
        return out;
      }
      pushToken(doc, out, state, 'code-comment', line.slice(i, end + 2));
      i = end + 2;
      continue;
    }
    if ((lang === 'sql' || lang === 'lua') && ch === '-' && line[i + 1] === '-') {
      flush();
      pushToken(doc, out, state, 'code-comment', line.slice(i));
      return out;
    }
    if (hasHash && ch === '#' && (lang !== 'bash' || i === 0 || /[\s;|&()]/.test(line[i - 1]))) {
      flush();
      pushToken(doc, out, state, 'code-comment', line.slice(i));
      return out;
    }
    if (lang === 'batch' && i === line.length - line.trimStart().length && /^@?(?:rem(?:\s|$)|::)/i.test(line.slice(i))) {
      flush();
      pushToken(doc, out, state, 'code-comment', line.slice(i));
      return out;
    }

    // Rust attributes #[...] / #![...], C/C++/GLSL preprocessor #include/#define
    if (lang === 'rust' && ch === '#' && (line[i + 1] === '[' || (line[i + 1] === '!' && line[i + 2] === '['))) {
      const end = line.indexOf(']', i);
      if (end > i) {
        flush();
        pushToken(doc, out, state, 'code-meta', line.slice(i, end + 1));
        i = end + 1;
        continue;
      }
    }
    if ((lang === 'c' || lang === 'cpp' || lang === 'glsl') && ch === '#' && i === line.length - line.trimStart().length) {
      const m = /^#\s*[a-zA-Z_]+/.exec(line.slice(i));
      if (m) {
        flush();
        pushToken(doc, out, state, 'code-meta', m[0]);
        i += m[0].length;
        continue;
      }
    }
    // Python / Java / TS / Kotlin / Swift decorators & Zig builtins (@import)
    if (ch === '@' && (lang === 'python' || lang === 'java' || lang === 'kotlin' || lang === 'typescript' || lang === 'javascript' || lang === 'swift' || lang === 'zig' || lang === 'wgsl')) {
      const m = /^@[A-Za-z_][A-Za-z0-9_.]*/.exec(line.slice(i));
      if (m) {
        flush();
        pushToken(doc, out, state, 'code-meta', m[0]);
        i += m[0].length;
        continue;
      }
    }

    // Python triple-quoted strings
    if (lang === 'python' && (line.startsWith('"'.repeat(3), i) || line.startsWith("'".repeat(3), i))) {
      const delim = line.slice(i, i + 3);
      flush();
      const end = line.indexOf(delim, i + 3);
      if (end < 0) {
        pushToken(doc, out, state, 'code-string', line.slice(i));
        state.block = delim === '"'.repeat(3) ? 'py-triple-dq' : 'py-triple-sq';
        return out;
      }
      pushToken(doc, out, state, 'code-string', line.slice(i, end + 3));
      i = end + 3;
      continue;
    }

    // Backtick template/raw strings (JS/TS/Go/Bash)
    if (ch === '`' && (lang === 'javascript' || lang === 'typescript' || lang === 'go' || lang === 'bash')) {
      flush();
      let k = i + 1;
      let closed = false;
      while (k < line.length) {
        if (line[k] === '\\' && lang !== 'go' && k + 1 < line.length) { k += 2; continue; }
        if (line[k] === '`') {
          pushToken(doc, out, state, 'code-string', line.slice(i, k + 1));
          i = k + 1;
          closed = true;
          break;
        }
        k++;
      }
      if (!closed) {
        pushToken(doc, out, state, 'code-string', line.slice(i));
        state.block = 'backtick';
        return out;
      }
      continue;
    }

    // Quoted strings (avoid mis-highlighting Rust lifetimes like `'a` or `'static`)
    if (ch === '"' || (ch === "'" && lang !== 'json')) {
      if (lang === 'rust' && ch === "'") {
        const lt = /^'[a-zA-Z_][a-zA-Z0-9_]*(?!')/.exec(line.slice(i));
        if (lt) {
          flush();
          pushToken(doc, out, state, 'code-meta', lt[0]);
          i += lt[0].length;
          continue;
        }
      }
      flush();
      const end = scanQuoted(line, i, ch, lang !== 'sql' && lang !== 'powershell', lang === 'sql' || lang === 'powershell');
      const tokenText = line.slice(i, end);
      const isJsonKey = lang === 'json' && ch === '"' && /^\s*:/.test(line.slice(end));
      pushToken(doc, out, state, isJsonKey ? 'code-prop' : 'code-string', tokenText);
      i = end;
      continue;
    }

    // Numbers
    if (/\d/.test(ch) && (i === 0 || !/[A-Za-z0-9_$]/.test(line[i - 1]))) {
      const m = NUMBER_RE.exec(line.slice(i));
      if (m) {
        flush();
        pushToken(doc, out, state, 'code-number', m[0]);
        i += m[0].length;
        continue;
      }
    }

    // Identifiers, keywords, types, Rust macros, function calls
    if (/[A-Za-z_$]/.test(ch)) {
      const m = IDENT_RE.exec(line.slice(i));
      if (m) {
        const word = m[0];
        const nextCh = line[i + word.length];
        const lookup = caseInsensitive ? word.toLowerCase() : word;
        let cls = null;
        if (lang === 'rust' && nextCh === '!') {
          flush();
          pushToken(doc, out, state, 'code-meta', word + '!');
          i += word.length + 1;
          continue;
        }
        if (kw?.has(lookup)) cls = 'code-keyword';
        else if (ty?.has(word)) cls = 'code-type';
        else if ((lang === 'yaml' || lang === 'toml' || lang === 'ini') && (lookup === 'true' || lookup === 'false' || lookup === 'null')) cls = 'code-keyword';
        else if (nextCh === '(' && lang !== 'json') cls = 'code-fn';
        else if (isCLike && PASCAL_TYPE_RE.test(word)) cls = 'code-type';
        if (cls) {
          flush();
          pushToken(doc, out, state, cls, word);
        } else {
          plain += word;
        }
        i += word.length;
        continue;
      }
    }

    plain += line[i++];
  }
  flush();
  return out;
}

function tokenizeLine(doc, line, lang, state) {
  if (!line || lang === 'text' || state.capped) {
    return line ? [doc.createTextNode(line)] : [];
  }
  if (lang === 'diff') return tokenizeDiffLine(doc, line, state);
  if (lang === 'html' || lang === 'xml') return tokenizeMarkupLine(doc, line, state);
  if (lang === 'css') return tokenizeCssLine(doc, line, state);
  if (lang === 'toml' || lang === 'yaml' || lang === 'ini') return tokenizeConfigLine(doc, line, lang, state);
  return tokenizeGeneralLine(doc, line, lang, state);
}

/**
 * Split source into lines and highlight each line into pure DOM nodes.
 * Preserves exact source text invariant across all tokens and languages.
 */
export function highlightLines(doc, source, langId, {maxChars = MAX_HIGHLIGHT_CHARS, maxTokens = MAX_HIGHLIGHT_TOKENS} = {}) {
  const text = String(source ?? '');
  const rawLines = text.split('\n');
  const allow = langId && langId !== 'text' && text.length <= maxChars;
  const state = {block: null, tokens: 0, maxTokens, capped: !allow};
  const lines = rawLines.map(line => tokenizeLine(doc, line, langId, state));
  return {
    lines,
    lineCount: rawLines.length,
    tokenCount: state.tokens,
    capped: state.capped && langId !== 'text',
  };
}

/**
 * Build a single-surface code viewer with non-selectable line numbers and highlighted code.
 * Copying from the code column copies strictly source text (no line numbers).
 */
export function buildCodeViewer(doc, source, filePath, {wrap = false, langId} = {}) {
  const detected = langId ? {id: langId, label: LANG_LABELS[langId] || langId} : detectLanguage(filePath);
  const {lines, lineCount, capped} = highlightLines(doc, source, detected.id);

  const root = doc.createElement('div');
  root.className = wrap ? 'wf-code-view is-wrap' : 'wf-code-view';
  root.dataset.language = detected.id;

  const digits = String(lineCount).length;
  const gutter = doc.createElement('div');
  gutter.className = 'wf-code-gutter';
  gutter.setAttribute('aria-hidden', 'true');
  gutter.style.minWidth = `${Math.max(2, digits) + 1.5}ch`;

  const pre = doc.createElement('pre');
  pre.className = 'wf-code-pre syntax-preview';
  const code = doc.createElement('code');
  code.className = 'wf-code-body';

  for (let idx = 0; idx < lines.length; idx++) {
    const ln = doc.createElement('span');
    ln.className = 'wf-line-no';
    ln.textContent = String(idx + 1);
    gutter.append(ln);

    const row = doc.createElement('span');
    row.className = 'wf-code-line';
    const nodes = lines[idx];
    if (nodes.length) row.append(...nodes);
    code.append(row);
    if (idx + 1 < lines.length) code.append(doc.createTextNode('\n'));
  }

  pre.append(code);
  root.append(gutter, pre);
  return {node: root, language: detected, lineCount, capped};
}

/**
 * Populate a flat `<code>` backdrop element aligned to a monospace `<textarea>`.
 */
export function renderHighlightBackdrop(doc, codeEl, source, langId, {maxChars = HIGHLIGHT_BACKDROP_MAX_CHARS, maxTokens = HIGHLIGHT_BACKDROP_MAX_TOKENS} = {}) {
  const text = String(source ?? '');
  const {lines, lineCount, capped} = highlightLines(doc, text, langId, {maxChars, maxTokens});
  const nodes = [];
  for (let idx = 0; idx < lines.length; idx++) {
    if (lines[idx].length) nodes.push(...lines[idx]);
    if (idx + 1 < lines.length) nodes.push(doc.createTextNode('\n'));
  }
  // Keep trailing empty line height matched to textarea scrolling.
  if (text.endsWith('\n')) nodes.push(doc.createTextNode(' '));
  codeEl.replaceChildren(...nodes);
  return {lineCount, capped};
}
