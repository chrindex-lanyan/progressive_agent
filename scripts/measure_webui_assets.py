#!/usr/bin/env python3
"""Offline WebUI asset inventory; optionally join real loopback body receipts.

No application, JS module or HTML is executed. One installed JS parser is needed:
Node (vm.SourceTextModule) or gjs (SpiderMonkey Reflect.parse). No packages/network.
"""
import argparse
from collections import Counter
from hashlib import sha256
from html.parser import HTMLParser
import json
from pathlib import Path
import re
import shutil
import subprocess
import sys
from urllib.parse import urljoin, urlsplit

ROOT = Path(__file__).resolve().parents[1]
APP = "/static/app.mjs"
MARKER = "WEBUI004_HTTP_V1="
GZIP_MARKER = "WEBUI004_HTTP_GZIP_V1="
EMPTY_HASH = sha256(b"").hexdigest()


def require(condition, message):
    if not condition:
        raise ValueError(message)


# Fail if an ASSETS entry isn't a complete, literal StaticAsset. Do not guess
# the embedded set from a directory glob, or accidentally accept half a match.
TABLE = re.compile(r"pub\s+const\s+ASSETS\s*:\s*&\s*\[\s*StaticAsset\s*\]\s*=\s*&\s*\[(.*?)\]\s*;", re.S)
ENTRY = re.compile(r'''\s*StaticAsset\s*\{\s*path\s*:\s*"([^"\\]+)"\s*,\s*
    content_type\s*:\s*"([^"\\]+)"\s*,\s*body\s*:\s*include_str!\s*\(\s*"([^"\\]+)"\s*\)\s*,?\s*\}\s*,''', re.X)


def inventory(root):
    table = root / "plugins/webui/src/assets.rs"
    tables = TABLE.findall(table.read_text(encoding="utf-8"))
    require(len(tables) == 1, "expected exactly one literal ASSETS table")
    static_dir = (table.parent.parent / "static").resolve()
    records, texts = {}, {}
    block, pos = tables[0], 0
    while block[pos:].strip():
        match = ENTRY.match(block, pos)
        require(match, f"unparsed ASSETS entry at table offset {pos}")
        route, mime, include = match.groups()
        require(re.fullmatch(r"/(?:[A-Za-z0-9_.-]+(?:/[A-Za-z0-9_.-]+)*)?", route)
                and not {".", ".."}.intersection(route.split("/")), f"unsupported route {route!r}")
        require(route not in records, f"duplicate route: {route}")
        path = (table.parent / include).resolve()
        require(path.is_relative_to(static_dir), f"include outside static directory: {include}")
        body = path.read_bytes()  # count bytes, not characters; don't translate newlines
        texts[route] = body.decode("utf-8", errors="strict")  # Rust include_str! contract
        records[route] = {"source": path.relative_to(root.resolve()).as_posix(), "content_type": mime,
                          "bytes": len(body), "sha256": sha256(body).hexdigest()}
        pos = match.end()
    require("/" in records and APP in records, "missing shell or application entry in ASSETS")
    return records, texts


NODE = r"""
const vm = require('node:vm'), docs = JSON.parse(require('node:fs').readFileSync(0, 'utf8')), out = {};
for (const [path, text] of Object.entries(docs)) {
  try { const m = new vm.SourceTextModule(text, {identifier:path});
        out[path] = m.moduleRequests ? m.moduleRequests.map(r => r.specifier) : m.dependencySpecifiers;
  } catch (e) { throw new Error(path + ': ' + e.message); }
}
console.log(JSON.stringify(out));
"""
GJS = r"""
const [ok, data] = imports.gi.GLib.file_get_contents('/dev/stdin');
if (!ok) throw new Error('cannot read module sources');
const out = {};
for (const [path, text] of Object.entries(JSON.parse(new TextDecoder().decode(data)))) {
  try { out[path] = Reflect.parse(text, {target:'module'}).body.filter(s =>
          (s.type === 'ImportDeclaration' || s.type === 'ExportDeclaration') && s.moduleRequest
        ).map(s => s.moduleRequest.source.value);
  } catch (e) { throw new Error(path + ': ' + e.message); }
}
print(JSON.stringify(out));
"""


def js_imports(docs):
    if binary := shutil.which("node"):
        command = [binary, "--no-warnings", "--experimental-vm-modules", "-e", NODE]
    elif binary := shutil.which("gjs"):
        command = [binary, "-c", GJS]
    else:
        raise ValueError("install-free measurement needs an existing Node or gjs JS parser")
    result = subprocess.run(command, input=json.dumps(docs), capture_output=True, text=True, timeout=40)
    require(result.returncode == 0, f"module parser failed: {result.stderr.strip()[:1200]}")
    deps = json.loads(result.stdout)
    require(isinstance(deps, dict) and deps.keys() == docs.keys()
            and all(isinstance(v, list) and all(isinstance(s, str) for s in v) for v in deps.values()),
            "module parser did not return exactly one reference list per module")
    version = subprocess.run([binary, "--version"], capture_output=True, text=True, check=True, timeout=5)
    return deps, {"name": Path(binary).name, "version": version.stdout.strip()}


# Only same-origin, dependency-bearing references enter the graph. External or
# ambiguous syntax aborts rather than being silently counted as zero bytes.
CSS_STRING = re.compile(r'''"(?:\\.|[^"\\])*"|'(?:\\.|[^'\\])*' ''', re.X | re.S)
CSS_TOKEN = re.compile(r'''/\*|['"\\]|@import\b|\burl\s*\(|\b(?:-webkit-)?(?:image-set|image|src)\s*\(''', re.I)
CSS_GAP = re.compile(r"(?:\s+|/\*.*?\*/)*", re.S)


def css_refs(text):
    refs, pos = [], 0
    while match := CSS_TOKEN.search(text, pos):
        token, pos = match.group().lower(), match.end()
        if token == "/*":
            end = text.find("*/", pos)
            require(end >= 0, "unterminated CSS comment")
            pos = end + 2
        elif token in ("'", '"'):
            string = CSS_STRING.match(text, match.start())
            require(string, "unterminated CSS string")
            pos = string.end()
        elif token == "@import":
            pos = CSS_GAP.match(text, pos).end()
            if re.match(r"url\s*\(", text[pos:], re.I):
                continue  # consume this URL in the next iteration
            string = CSS_STRING.match(text, pos)
            require(string, "unsupported CSS @import source")
            refs.append(string.group()[1:-1])
            pos = string.end()
        elif token.startswith("url"):
            pos = CSS_GAP.match(text, pos).end()
            if string := CSS_STRING.match(text, pos):
                ref, pos = string.group()[1:-1], string.end()
            else:
                unquoted = re.match(r'''[^()\s"'\\]+''', text[pos:])
                require(unquoted, "unsupported CSS URL")
                ref, pos = unquoted.group(), pos + unquoted.end()
            pos = CSS_GAP.match(text, pos).end()
            require(text[pos:pos + 1] == ")", "unsupported CSS URL terminator")
            refs.append(ref)
            pos += 1
        else:
            raise ValueError(f"unsupported CSS resource syntax: {token!r}")
    return refs


class Shell(HTMLParser):
    def __init__(self):
        super().__init__()
        self.refs = []
        self.inline = None

    def handle_starttag(self, tag, pairs):
        attrs = dict(pairs)
        names = [k for k, _ in pairs if k in {"src", "href", "rel", "type", "style", "srcset", "imagesrcset", "srcdoc", "poster", "background", "data"}]
        require(len(names) == len(set(names)), "ambiguous duplicate HTML resource attribute")
        require(not (attrs.get("srcset") or attrs.get("imagesrcset") or attrs.get("srcdoc")
                     or tag == "base" and "href" in attrs), "unsupported HTML base/responsive/inline document")
        if tag == "link" and (href := attrs.get("href")):
            rel = set((attrs.get("rel") or "").lower().split())
            if rel.intersection({"stylesheet", "modulepreload", "preload", "icon"}):
                self.refs.append(href)
            else:
                require(rel == {"canonical"}, f"unsupported HTML link relation: {sorted(rel)}")
        if src := attrs.get("src"):
            self.refs.append(src)
        for name in ("poster", "background", "data" if tag == "object" else ""):
            if ref := attrs.get(name):
                self.refs.append(ref)
        if style := attrs.get("style"):
            self.refs.extend(css_refs(style))
        if tag in {"style", "script"}:
            require(tag != "script" or (attrs.get("type") or "").lower() != "importmap", "unsupported import map")
            self.inline = tag

    def handle_data(self, text):
        if self.inline == "style":
            self.refs.extend(css_refs(text))
        if self.inline == "script":
            require(not text.strip(), "inline JS outside static measurement scope")

    def handle_endtag(self, tag):
        if tag == self.inline:
            self.inline = None


def resolve(source, ref, records, module=False):
    if not module and (ref.lower().startswith("data:") or ref.startswith("#")):
        return None  # inline data / same document, not another HTTP response
    parsed = urlsplit(ref)
    require(ref and ref == ref.strip() and not (parsed.netloc or parsed.scheme or parsed.query
            or ref.startswith("//") or "\\" in ref or "%" in ref or "?" in ref),
            f"unsupported resource {ref!r} in {source}")
    require(not module or (ref.startswith(("./", "../", "/")) and "#" not in ref),
            f"unsupported module specifier {ref!r} in {source}")
    route = urlsplit(urljoin(source, ref)).path
    require(route in records, f"unregistered dependency {ref!r} in {source} -> {route}")
    require(not module or records[route]["content_type"].partition(";")[0].strip().lower()
            in {"text/javascript", "application/javascript"}, f"unsupported non-JS module import: {route}")
    return route


def reachable(edges, first):
    seen, todo = set(), [first]
    while todo:
        route = todo.pop()
        if route not in seen:
            seen.add(route)
            todo.extend(edges[route])
    return sorted(seen)


def describe(routes, records):
    return {"routes": sorted(routes), "count": len(routes), "bytes": sum(records[p]["bytes"] for p in routes)}


def fingerprint(records):
    rows = [[p, r["content_type"], r["bytes"], r["sha256"]] for p, r in sorted(records.items())]
    return sha256(json.dumps(rows, ensure_ascii=True, separators=(",", ":")).encode("ascii")).hexdigest()


def static_measurement(root):
    records, texts = inventory(root)
    mime = {p: r["content_type"].partition(";")[0].strip().lower() for p, r in records.items()}
    require(mime["/"] == "text/html" and mime[APP] in {"text/javascript", "application/javascript"},
            "unexpected shell or application media type")
    modules = {p: texts[p] for p in records if mime[p] in {"text/javascript", "application/javascript"}}
    imports, parser = js_imports(modules)
    edges = {}
    for route, text in texts.items():
        if route in modules:
            refs = imports[route]
        elif mime[route] == "text/html":
            shell = Shell()
            shell.feed(text)
            shell.close()
            refs = shell.refs
        elif mime[route] == "text/css":
            refs = css_refs(text)
        else:
            raise ValueError(f"unclassified ASSETS media type {mime[route]!r}: {route}")
        targets = (resolve(route, ref, records, route in modules) for ref in refs)
        edges[route] = sorted({target for target in targets if target is not None})
        records[route]["direct_deps"] = edges[route]
    require(APP in edges["/"], "shell no longer declares the measured application entry")
    page, app = reachable(edges, "/"), reachable(edges, APP)
    groups = {t: describe([p for p in records if mime[p] == t], records) for t in sorted(set(mime.values()))}
    return {"manifest_sha256": fingerprint(records), "js_parser": parser, "assets": records,
            "embedded": describe(records, records), "by_media_type": groups,
            "shell_closure": describe(page, records), "app_closure": describe(app, records),
            "outside_shell_closure": describe(set(records) - set(page), records)}


def load_receipt(log: Path, marker: str = MARKER) -> list:
    lines = log.read_text(encoding="utf-8").splitlines()
    positions = [i for i, line in enumerate(lines) if line.startswith(marker)]
    require(len(positions) == 1, f"expected one {marker} line, found {len(positions)}")
    i = positions[0]
    passed = "test embedded_assets_headers_and_auth_recovery_work_in_a_foreign_directory ... ok"
    summaries = [j for j, line in enumerate(lines) if line.startswith("test result:")]
    require(len(summaries) == 1 and passed in lines[i + 1:summaries[0]]
            and lines[summaries[0]].startswith("test result: ok. 1 passed; 0 failed;"),
            "incomplete or unsuccessful isolated HTTP fixture log")
    return json.loads(lines[i][len(marker):])


def attach_http(static, rows):
    assets, observed, by_route = static["assets"], {}, {}
    require(isinstance(rows, list), "HTTP receipt isn't an array")
    for row in rows:
        require(isinstance(row, dict) and set(row) == {"route", "cold", "if_none_match", "hot"}, "invalid HTTP row")
        p, cold, hot = row["route"], row["cold"], row["hot"]
        require(isinstance(p, str) and p in assets and p not in by_route, f"unexpected or duplicate HTTP route: {p}")
        for response in (cold, hot):
            require(isinstance(response, dict) and set(response) == {
                "status", "content_type", "encoding", "cache_control", "etag", "bytes", "sha256"
            }, f"incomplete HTTP observation: {p}")
            require(type(response["status"]) is int and type(response["bytes"]) is int
                    and response["encoding"] in (None, "identity"), f"invalid status/length/encoding: {p}")
        expected = {k: assets[p][k] for k in ("content_type", "bytes", "sha256")}
        observed[p] = {k: cold[k] for k in expected}
        require(cold["status"] == 200 and expected == observed[p], f"HTTP/source cold mismatch: {p}")
        etag = cold["etag"]
        require(row["if_none_match"] == etag, f"hot validator not from same cold response: {p}")
        if p == "/":
            require(etag is None and cold["cache_control"] == "no-store" and hot == cold, "no-store shell mismatch")
        else:
            require(etag == '"' + cold["sha256"] + '"' and cold["cache_control"] == hot["cache_control"] == "no-cache"
                    and etag == hot["etag"] and hot["status"] == 304 and hot["bytes"] == 0
                    and hot["sha256"] == EMPTY_HASH, f"conditional response mismatch: {p}")
        by_route[p] = row
    require(by_route.keys() == assets.keys(), "HTTP receipt is missing embedded routes")
    digest = fingerprint(observed)
    require(digest == static["manifest_sha256"], "HTTP and static manifest digest mismatch")

    return summarize_http(static, by_route, digest)


def summarize_http(static: dict, by_route: dict, digest: str) -> dict:
    def summary(routes: list[str], phase: str) -> dict:
        responses = [by_route[p][phase] for p in routes]
        return {"requests": len(responses), "status_counts": dict(Counter(str(r["status"]) for r in responses)),
                "body_bytes": sum(r["bytes"] for r in responses)}

    scopes = {name: {phase: summary(static[name]["routes"], phase) for phase in ("cold", "hot")}
              for name in ("embedded", "shell_closure", "app_closure")}
    return {"manifest_sha256": digest, "summary": scopes, "rows": [by_route[p] for p in sorted(by_route)]}


def attach_gzip(static: dict, identity: dict, rows: list) -> dict:
    require(isinstance(rows, list), "gzip HTTP receipt isn't an array")
    require(identity["manifest_sha256"] == static["manifest_sha256"], "gzip identity manifest mismatch")
    identity_by_route = {row["route"]: row["cold"] for row in identity["rows"]}
    by_route = {}
    for row in rows:
        require(isinstance(row, dict) and set(row) == {"route", "cold", "if_none_match", "hot"}, "invalid gzip HTTP row")
        p, cold, hot = row["route"], row["cold"], row["hot"]
        require(isinstance(p, str) and p in identity_by_route and p not in by_route,
                f"unexpected or duplicate gzip HTTP route: {p}")
        expected = identity_by_route[p]
        require(isinstance(cold, dict) and isinstance(hot, dict), f"invalid gzip observation: {p}")
        for response in (cold, hot):
            require(type(response.get("bytes")) is int and type(response.get("status")) is int
                    and response.get("cache_control") == expected["cache_control"]
                    and response.get("vary") == "Accept-Encoding", f"invalid gzip metadata: {p}")
        require(cold["status"] == 200 and cold["bytes"] > 0 and cold.get("content_length") == cold["bytes"]
                and cold.get("content_type") == expected["content_type"] and cold.get("encoding") == "gzip"
                and cold.get("decoded_sha256") == expected["sha256"]
                and isinstance(cold.get("sha256"), str) and re.fullmatch(r"[a-f0-9]{64}", cold["sha256"]),
                f"gzip HTTP/source cold mismatch: {p}")
        tag = cold.get("etag")
        require(tag == row["if_none_match"], f"gzip hot validator not from same cold response: {p}")
        if p == "/":
            require(tag is None and hot == cold, "gzip no-store shell mismatch")
        else:
            require(tag == '"' + cold["sha256"] + '"' and tag != expected["etag"]
                    and hot.get("etag") == tag and hot["status"] == 304 and hot["bytes"] == 0
                    and hot.get("sha256") == EMPTY_HASH, f"gzip conditional response mismatch: {p}")
        by_route[p] = row
    require(by_route.keys() == identity_by_route.keys(), "gzip HTTP receipt is missing embedded routes")
    return summarize_http(static, by_route, identity["manifest_sha256"])


def main() -> None:
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("--root", type=Path, default=ROOT)
    cli.add_argument("--http-log", type=Path, help="--nocapture output of PA_MEASURE_WEBUI_ASSETS=1 synthetic HTTP test")
    cli.add_argument("--gzip", action="store_true", help="require the gzip pass in the same HTTP fixture log")
    args = cli.parse_args()
    if args.gzip and not args.http_log:
        cli.error("--gzip requires --http-log")
    static = static_measurement(args.root.resolve())
    observed = attach_http(static, load_receipt(args.http_log)) if args.http_log else None
    scope = ("Shell + declared HTML resources, CSS URLs/imports and static ES imports/re-exports, deduplicated by route. "
             "Not a browser trace. No JS execution/dynamic imports, API, header bytes, transport overhead, latency or first-paint measurement.")
    report = {"schema": "webui-004/v1", "static": static, "http": observed, "scope": "Identity response bodies only. " + scope}
    if args.gzip:
        assert observed is not None
        report["http_gzip"] = attach_gzip(static, observed, load_receipt(args.http_log, GZIP_MARKER))
        report["scope"] = "Identity and gzip HTTP response body bytes before client decoding. " + scope
    json.dump(report, sys.stdout, ensure_ascii=False, indent=2, sort_keys=True)
    print()


if __name__ == "__main__":
    try:
        main()
    except (ValueError, OSError, subprocess.SubprocessError) as exc:
        sys.exit(f"measure_webui_assets: {exc}")
