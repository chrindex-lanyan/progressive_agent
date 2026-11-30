"""Offline synthetic checks for the WebUI byte inventory and receipt join."""
from contextlib import redirect_stdout
from copy import deepcopy
from gzip import compress
from hashlib import sha256
from io import StringIO
import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

from scripts import measure_webui_assets as m


SHELL = ('<script type="module" src="/static/app.mjs"></script>'
         '<link rel="stylesheet" href="static/main.css"><a href="unregistered.html">navigation</a>')
APP = '''/* import './not-in-comment.mjs' */
const s = "export * from './not-in-string.mjs'";
const t = TEMPLATE;
const r = /import ['"]fake['"]/;
import
 { value }
 from './a.mjs';
import './b.mjs';
export * from './a.mjs';
void import('./dynamic-only.mjs');
throw new Error('a syntax parser must not execute modules');
'''.replace("TEMPLATE", chr(96) + "import './not-in-template.mjs'" + chr(96))
DOCS = {"/": SHELL, m.APP: APP, "/static/a.mjs": 'export {value} from "./b.mjs";',
        "/static/b.mjs": 'import "./app.mjs"; export * from "./a.mjs"; export const value = "π🍵";\r\n',
        "/static/main.css": '/*url(fake)*/ @import /*gap*/ url("nested.css"); p{content:"url(fake)"}',
        "/static/nested.css": '@import "main.css"; a{mask:url(#shape); background:url(data:text/plain,abc)}',
        "/static/dynamic-only.mjs": "export {};"}


def record(route):
    name = "index.html" if route == "/" else route.removeprefix("/static/")
    mime = "text/html" if route == "/" else "text/css" if name.endswith(".css") else "text/javascript"
    return (f'StaticAsset {{path: "{route}", content_type: "{mime}; charset=utf-8", '
            f'body: include_str!("../static/{name}"), }},\n')


def receipt(static):
    # Only for negative/unit tests; real reports require a successful Rust HTTP log.
    rows = []
    for p, asset in static["assets"].items():
        cold = {k: asset[k] for k in ("bytes", "content_type", "sha256")}
        tag = None if p == "/" else '"' + cold["sha256"] + '"'
        cold.update(status=200, etag=tag, cache_control="no-store" if p == "/" else "no-cache", encoding=None)
        hot = cold.copy()
        if tag:
            hot.update(status=304, bytes=0, sha256=m.EMPTY_HASH, content_type=None)
        rows.append({"route": p, "if_none_match": tag, "cold": cold, "hot": hot})
    return rows


class Assets(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.temp = tempfile.TemporaryDirectory()
        cls.addClassCleanup(cls.temp.cleanup)
        cls.root = Path(cls.temp.name)
        cls.table = cls.root / "plugins/webui/src/assets.rs"
        cls.static_dir = cls.root / "plugins/webui/static"
        cls.table.parent.mkdir(parents=True)
        cls.static_dir.mkdir()
        for p, text in DOCS.items():
            (cls.static_dir / ("index.html" if p == "/" else p.removeprefix("/static/"))).write_bytes(text.encode())
        cls.decl = 'pub const ASSETS: &[StaticAsset] = &[\n' + ''.join(map(record, DOCS)) + '];\n'
        cls.table.write_text(cls.decl, encoding="utf-8")
        cls.static = m.static_measurement(cls.root)

    def test_parser_graph_deduplicates_and_excludes_dynamic_and_noncode(self):
        s = self.static
        self.assertEqual(s["assets"][m.APP]["direct_deps"], ["/static/a.mjs", "/static/b.mjs"])
        self.assertEqual(s["assets"]["/static/a.mjs"]["direct_deps"], ["/static/b.mjs"])  # named re-export
        self.assertEqual(s["assets"]["/static/b.mjs"]["direct_deps"], sorted([m.APP, "/static/a.mjs"]))  # star + import
        self.assertEqual(s["app_closure"]["routes"], sorted([m.APP, "/static/a.mjs", "/static/b.mjs"]))
        self.assertEqual(s["outside_shell_closure"]["routes"], ["/static/dynamic-only.mjs"])
        self.assertEqual(s["assets"]["/"]["direct_deps"], sorted([m.APP, "/static/main.css"]))
        self.assertEqual(s["shell_closure"]["count"], len(DOCS) - 1)
        self.assertEqual(s["shell_closure"]["bytes"], sum(len(t.encode()) for p, t in DOCS.items() if p != "/static/dynamic-only.mjs"))

    def test_counts_raw_utf8_and_crlf_not_characters(self):
        p = "/static/b.mjs"
        asset = self.static["assets"][p]
        self.assertNotEqual(len(DOCS[p]), asset["bytes"])
        self.assertEqual((asset["bytes"], asset["sha256"]), (len(DOCS[p].encode()), sha256(DOCS[p].encode()).hexdigest()))
        reordered = dict(reversed(list(self.static["assets"].items())))
        self.assertEqual(self.static["manifest_sha256"], m.fingerprint(reordered))

    def test_does_not_silently_skip_unsupported_manifest_or_escape(self):
        self.addCleanup(self.table.write_text, self.decl, encoding="utf-8")
        for decl, error in ((self.decl.replace("];", record(m.APP) + "];"), "duplicate route"),
                            (self.decl.replace("];", "unparsed!(),\n];"), "unparsed ASSETS"),
                            (self.decl.replace("../static/index.html", "../../outside"), "outside static"),
                            (self.decl.replace(record("/"), ""), "missing shell")):
            with self.subTest(error=error):
                self.table.write_text(decl, encoding="utf-8")
                with self.assertRaisesRegex(ValueError, error):
                    m.inventory(self.root)

    def test_rejects_unresolved_external_ambiguous_or_nonjs_import(self):
        for ref in ("bare", "https://example.invalid/x", "//example.invalid/x", "./a.mjs?v=2", "./a.mjs#other", "./missing", "./main.css"):
            with self.subTest(ref=ref), self.assertRaises(ValueError):
                m.resolve(m.APP, ref, self.static["assets"], module=True)
        self.assertEqual(m.resolve(m.APP, "./a.mjs", self.static["assets"], module=True), "/static/a.mjs")

    def test_rejects_invalid_js_or_absent_parser(self):
        with self.assertRaisesRegex(ValueError, "module parser failed:"):
            m.js_imports({m.APP: "import {"})
        with patch.object(m.shutil, "which", return_value=None), self.assertRaisesRegex(ValueError, "JS parser"):
            m.js_imports({m.APP: "export {};"})

    def test_html_and_css_unsupported_cases_fail_closed(self):
        for html in ('<base href="/dir/">', '<script type="importmap"></script>', '<script>import "a"</script>',
                     '<img srcset="a 2x">', '<script src="a" src="b"></script>', '<link rel="prefetch" href="a">'):
            with self.subTest(html=html), self.assertRaises(ValueError):
                m.Shell().feed(html)
        for css in ('@import var(--file);', 'a{background:image-set("x" 2x)}', 'a{background:url(var(--x))}', '/*unfinished'):
            with self.subTest(css=css), self.assertRaises(ValueError):
                m.css_refs(css)
        self.assertEqual(m.css_refs('@import "a.css"; a{background:url( "a.png" )}'), ["a.css", "a.png"])

    def test_static_only_does_not_invent_an_http_observation(self):
        output = StringIO()
        with patch.object(m.sys, "argv", ["measure", "--root", str(self.root)]), redirect_stdout(output):
            m.main()
        result = json.loads(output.getvalue())
        self.assertIsNone(result["http"])
        self.assertEqual(result["static"]["manifest_sha256"], self.static["manifest_sha256"])

    def test_http_join_uses_same_manifest_counts_html_hot_body_and_304_requests(self):
        s = self.static
        result = m.attach_http(s, list(reversed(receipt(s))))
        self.assertEqual(s["manifest_sha256"], result["manifest_sha256"])
        hot = result["summary"]["shell_closure"]["hot"]
        self.assertEqual(hot, {"body_bytes": len(SHELL.encode()), "requests": 6, "status_counts": {"200": 1, "304": 5}})
        self.assertEqual(result["summary"]["embedded"]["cold"]["body_bytes"], s["embedded"]["bytes"])
        self.assertEqual(result["summary"]["app_closure"]["hot"]["body_bytes"], 0)

    def test_http_join_rejects_stale_partial_duplicate_extra_or_tampered_data(self):
        s = self.static
        rows = receipt(s)
        for changed in (rows[:-1], rows + [rows[0]], rows + [dict(rows[0], route="/extra")]):
            with self.subTest(count=len(changed)), self.assertRaises(ValueError):
                m.attach_http(s, changed)
        for field, value in (("if_none_match", '"stale"'), ("cold.sha256", m.EMPTY_HASH), ("cold.bytes", 0),
                             ("cold.content_type", "text/plain"), ("cold.etag", '"stale"'), ("cold.encoding", "gzip"),
                             ("hot.status", 200), ("hot.etag", None), ("hot.bytes", 1), ("hot.sha256", "old")):
            with self.subTest(field=field), self.assertRaises(ValueError):
                changed = deepcopy(rows)
                target = next(r for r in changed if r["route"] == m.APP)
                for key in field.split(".")[:-1]:
                    target = target[key]
                target[field.split(".")[-1]] = value
                m.attach_http(s, changed)
        root = next(r for r in rows if r["route"] == "/")
        root["hot"]["bytes"] = 0
        with self.assertRaisesRegex(ValueError, "no-store shell"):
            m.attach_http(s, rows)
        with self.assertRaisesRegex(ValueError, "manifest digest mismatch"):
            m.attach_http(dict(s, manifest_sha256="other snapshot"), receipt(s))

    def test_gzip_join_requires_same_asset_bytes_and_variant_validators(self) -> None:
        static = self.static
        identity = m.attach_http(static, receipt(static))
        rows = receipt(static)
        for row in rows:
            p, cold, hot = row["route"], row["cold"], row["hot"]
            encoded = compress(DOCS[p].encode(), mtime=0)
            digest = sha256(encoded).hexdigest()
            tag = None if p == "/" else f'"{digest}"'
            cold.update(vary="Accept-Encoding", encoding="gzip", content_length=len(encoded),
                        bytes=len(encoded), decoded_sha256=cold["sha256"], sha256=digest, etag=tag)
            if tag:
                hot.update(vary="Accept-Encoding", etag=tag)
            else:
                row["hot"] = cold.copy()
            row["if_none_match"] = tag
        result = m.attach_gzip(static, identity, rows)
        self.assertEqual(result["manifest_sha256"], static["manifest_sha256"])
        self.assertEqual(result["summary"]["shell_closure"]["cold"]["body_bytes"],
                         sum(len(compress(DOCS[p].encode(), mtime=0)) for p in static["shell_closure"]["routes"]))
        self.assertEqual(result["summary"]["embedded"]["hot"]["body_bytes"], len(compress(SHELL.encode(), mtime=0)))
        for phase, key, value in (("cold", "encoding", None), ("cold", "decoded_sha256", m.EMPTY_HASH),
                                  ("cold", "vary", "Origin"), ("cold", "content_length", 0), ("hot", "bytes", 1),
                                  ("hot", "etag", identity["rows"][0]["cold"]["etag"])):
            with self.subTest(phase=phase, key=key), self.assertRaises(ValueError):
                tampered = deepcopy(rows)
                next(row for row in tampered if row["route"] == m.APP)[phase][key] = value
                m.attach_gzip(static, identity, tampered)
        with self.assertRaisesRegex(ValueError, "missing embedded routes"):
            m.attach_gzip(static, identity, rows[:-1])
        with self.assertRaisesRegex(ValueError, "identity manifest mismatch"):
            m.attach_gzip(static, dict(identity, manifest_sha256="other snapshot"), rows)

    def test_fixture_log_requires_exactly_one_complete_successful_receipt(self):
        log = self.root / "fixture.log"
        self.addCleanup(log.unlink, missing_ok=True)
        marker = m.MARKER + json.dumps([]) + "\n"
        success = ("test embedded_assets_headers_and_auth_recovery_work_in_a_foreign_directory ... ok\n"
                   "test result: ok. 1 passed; 0 failed; 0 ignored\n")
        for text in (success, marker, marker + marker + success, marker + success.replace("1 passed; 0 failed", "0 passed; 1 failed"),
                     marker + success.replace("... ok", "... FAILED"), m.MARKER + "{\n" + success):
            log.write_text(text, encoding="utf-8")
            with self.subTest(text=text), self.assertRaises(ValueError):
                m.load_receipt(log)
        log.write_text(marker + success, encoding="utf-8")
        self.assertEqual(m.load_receipt(log), [])


if __name__ == "__main__":
    unittest.main()
