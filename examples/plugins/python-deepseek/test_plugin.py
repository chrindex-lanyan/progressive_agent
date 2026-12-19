"""Local fake-endpoint checks for the shipped plugin; no real account calls."""
import base64
from contextlib import contextmanager
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import importlib.util
import json
from pathlib import Path
import subprocess
import socket
import sys
import threading
import unittest

ENTRY = Path(__file__).with_name("run.py")
spec = importlib.util.spec_from_file_location("pa_deepseek", ENTRY)
plugin = importlib.util.module_from_spec(spec)
spec.loader.exec_module(plugin)
SECRET = "local-test-key-not-for-logs"


@contextmanager
def endpoint(handler):
    requests = []

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *_):
            pass

        def do_POST(self):
            body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            requests.append((self.path, body, self.headers.get("Authorization")))
            status, headers, payload = handler(body)
            self.send_response(status)
            for key, value in headers.items():
                self.send_header(key, value)
            self.send_header("Content-Length", str(len(payload)))
            self.end_headers()
            try:
                self.wfile.write(payload)
            except (BrokenPipeError, ConnectionResetError):
                pass

    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    worker = threading.Thread(target=server.serve_forever, daemon=True)
    worker.start()
    try:
        yield f"http://127.0.0.1:{server.server_port}", requests
    finally:
        server.shutdown()
        server.server_close()
        worker.join()


def stdio(method, params):
    frames = [{"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocol_version": 1}},
              {"jsonrpc": "2.0", "id": 2, "method": method, "params": params}]
    result = subprocess.run([sys.executable, "-I", str(ENTRY)], input="".join(json.dumps(frame) + "\n" for frame in frames),
                            capture_output=True, text=True, timeout=6)
    return result, [json.loads(line) for line in result.stdout.splitlines()]


class PluginTests(unittest.TestCase):
    def test_https_proxy_is_rejected_before_connect_or_proxy_auth(self):
        with socket.socket() as proxy:
            proxy.bind(("127.0.0.1", 0))
            proxy.listen()
            proxy.settimeout(0.1)
            for method, args in (("web.search", {"queries": ["evidence"]}), ("provider.complete", {"body": {"stream": True}})):
                result, frames = stdio(method, {"endpoint": "https://example.invalid/v1/tools/search", "api_key": SECRET,
                    "proxy": f"https://fake-user:fake-password@127.0.0.1:{proxy.getsockname()[1]}",
                    "connect_timeout_ms": 100, "idle_timeout_ms": 100, **args})
                self.assertEqual(result.returncode, 1)
                self.assertEqual(frames[-1]["error"]["message"], "unsupported_proxy_scheme")
                with self.assertRaises(TimeoutError):
                    proxy.accept()

    def test_search_normalizes_sources_and_deduplicates_queries_and_urls(self):
        def response(body):
            return 200, {}, json.dumps({"results": [
                {"url": "https://example.org/article?q=1", "title": "资料", "summary": "结论", "snippet": "", "date": None},
                {"url": "javascript:alert(1)", "title": "unsafe"},
                {"url": "https://example.org/article?q=1", "title": "duplicate"},
            ]}).encode()
        with endpoint(response) as (url, requests):
            result, frames = stdio("web.search", {"endpoint": url + "/v1/tools/search", "api_key": SECRET, "queries": ["问题", "问题", "related"], "count": 3})
        self.assertEqual(result.returncode, 0, result.stdout)
        self.assertEqual(len(requests), 2)
        self.assertTrue(all(item[2] == "Bearer " + SECRET for item in requests))
        self.assertTrue(all(item[1]["need_content"] is False for item in requests))
        report = frames[-1]["result"]
        self.assertEqual(len(report["results"]), 1)
        self.assertEqual(report["results"][0]["title"], "资料")
        self.assertTrue(report["untrusted"])
        self.assertTrue(report["truncated"])
        self.assertEqual(report["queries"], ["问题", "related"])
        self.assertNotIn(SECRET, result.stdout + result.stderr)

    def test_search_result_limit_and_unicode_truncation(self):
        body = {"results": [{"url": f"https://example.org/{i}", "title": "长" * 400, "summary": "字" * 2000} for i in range(4)]}
        with endpoint(lambda _: (200, {}, json.dumps(body).encode())) as (url, _):
            result, frames = stdio("web.search", {"endpoint": url, "api_key": SECRET, "queries": ["query"], "count": 2})
        report = frames[-1]["result"]
        self.assertEqual(result.returncode, 0)
        self.assertEqual(len(report["results"]), 2)
        self.assertEqual(len(report["results"][0]["summary"]), 1500)
        self.assertEqual(len(report["results"][0]["title"]), 300)
        self.assertTrue(report["truncated"])

    def test_multi_query_limit_preserves_sources_from_different_queries(self):
        def response(body):
            return 200, {}, json.dumps({"results": [{"url": f"https://example.org/{body['query']}/{i}"} for i in range(3)]}).encode()
        with endpoint(response) as (url, requests):
            result, frames = stdio("web.search", {"endpoint": url, "api_key": SECRET, "queries": ["first", "second"], "count": 2})
        self.assertEqual(result.returncode, 0)
        self.assertEqual(len(requests), 2)
        self.assertEqual([row["url"] for row in frames[-1]["result"]["results"]], ["https://example.org/first/0", "https://example.org/second/0"])
        self.assertTrue(frames[-1]["result"]["truncated"])

    def test_empty_search_is_success_and_malformed_response_is_failure(self):
        for payload, success in [(b'{"results":[]}', True), (b'{"results":{}}', False), (b'broken', False)]:
            with self.subTest(payload=payload), endpoint(lambda _: (200, {}, payload)) as (url, _):
                result, frames = stdio("web.search", {"endpoint": url, "api_key": SECRET, "queries": ["query"]})
            self.assertEqual(result.returncode == 0, success)
            if success:
                self.assertEqual(frames[-1]["result"]["results"], [])
            else:
                self.assertEqual(frames[-1]["error"]["data"]["code"], "invalid_search_response")

    def test_redirect_and_http_error_are_not_followed_or_echoed(self):
        for status in [302, 401, 402, 429, 500]:
            with self.subTest(status=status), endpoint(lambda _: (status, {"Location": "http://127.0.0.1:1/leak"}, SECRET.encode())) as (url, requests):
                result, frames = stdio("web.search", {"endpoint": url, "api_key": SECRET, "queries": ["query"]})
            self.assertEqual(result.returncode, 1)
            self.assertEqual(len(requests), 1)
            self.assertEqual(frames[-1]["error"]["data"]["http_status"], status)
            self.assertNotIn(SECRET, result.stdout + result.stderr)

    def test_model_stream_is_forwarded_exactly_for_core_protocol_validation(self):
        data = b'data: {"choices":[{"index":0,"delta":{"content":"hello"},"finish_reason":"stop"}]}\n\ndata: [DONE]\n\n'
        with endpoint(lambda _: (200, {"Content-Type": "text/event-stream"}, data)) as (url, requests):
            result, frames = stdio("provider.complete", {"endpoint": url + "/chat/completions", "api_key": SECRET, "body": {"model": "test", "stream": True, "messages": []}})
        self.assertEqual(result.returncode, 0, result.stdout)
        chunks = [base64.b64decode(frame["params"]["data"]) for frame in frames if frame.get("method") == "provider.stream"]
        self.assertEqual(b"".join(chunks), data)
        self.assertTrue(frames[-1]["result"]["stream_end"])
        self.assertEqual(requests[0][0], "/chat/completions")

    def test_invalid_queries_and_credential_fail_before_network(self):
        cases = [{"queries": []}, {"queries": [" " ]}, {"queries": ["x" * 129]}, {"queries": ["x"], "count": True}, {"queries": ["x"], "api_key": "bad\nkey"}]
        with endpoint(lambda _: (200, {}, b'{"results":[]}')) as (url, requests):
            for case in cases:
                with self.subTest(case=case):
                    result, frames = stdio("web.search", {"endpoint": url, "api_key": SECRET, **case})
                    self.assertEqual(result.returncode, 1)
                    self.assertIn("error", frames[-1])
        self.assertEqual(requests, [])

    def test_invalid_initialization_and_unknown_method_return_fixed_codes(self):
        result = subprocess.run([sys.executable, "-I", str(ENTRY)], input='{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version":9}}\n', capture_output=True, text=True, timeout=3)
        self.assertEqual(json.loads(result.stdout)["error"]["message"], "protocol_version")
        result, frames = stdio("unsupported", {})
        self.assertEqual(result.returncode, 1)
        self.assertEqual(frames[-1]["error"]["message"], "unknown_method")


if __name__ == "__main__":
    unittest.main()
