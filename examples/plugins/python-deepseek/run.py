#!/usr/bin/env python3
"""Preset DeepSeek API-key plugin. Bounded JSON-RPC over managed stdio.

One managed process serves initialization and one operation. Core owns retries,
approval, credentials, deadlines and process cancellation. Standard library only.
"""
from __future__ import annotations

import base64
from concurrent.futures import ThreadPoolExecutor
import json
from itertools import zip_longest
from http.client import HTTPConnection, HTTPSConnection
import socket
import sys
from urllib.error import HTTPError, URLError
from urllib.parse import urlsplit
from urllib.request import HTTPHandler, HTTPSHandler, HTTPRedirectHandler, ProxyHandler, Request, build_opener

MAX_FRAME = 24 * 1024 * 1024
MAX_BODY = 16 * 1024 * 1024
MAX_SEARCH_BODY = 2 * 1024 * 1024


class PluginError(Exception):
    def __init__(self, code: str, status: int | None = None):
        self.code, self.status = code, status


class NoRedirect(HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return None


def emit(value: dict) -> None:
    payload = json.dumps(value, ensure_ascii=True, separators=(",", ":"))
    if len(payload) > MAX_FRAME:
        raise PluginError("frame_too_large")
    sys.stdout.write(payload + "\n")
    sys.stdout.flush()


def read_frame() -> dict:
    line = sys.stdin.buffer.readline(MAX_FRAME + 1)
    if not line or len(line) > MAX_FRAME or not line.endswith(b"\n"):
        raise PluginError("invalid_frame")
    try:
        value = json.loads(line)
    except (ValueError, UnicodeError):
        raise PluginError("invalid_frame") from None
    if not isinstance(value, dict) or value.get("jsonrpc") != "2.0" or type(value.get("id")) is not int:
        raise PluginError("invalid_frame")
    return value


def validated_url(value: object) -> str:
    if not isinstance(value, str) or len(value) > 8192 or any(ord(c) < 33 for c in value):
        raise PluginError("invalid_endpoint")
    try:
        parsed = urlsplit(value)
        if parsed.scheme not in ("https", "http") or not parsed.hostname or parsed.username is not None or parsed.password is not None or parsed.query or parsed.fragment:
            raise ValueError()
        _ = parsed.port
    except ValueError:
        raise PluginError("invalid_endpoint") from None
    return value


def open_request(params: dict, endpoint: str, body: dict):
    key = params.get("api_key")
    if not isinstance(key, str) or not key or len(key) > 8185 or any(c.isspace() or ord(c) < 32 for c in key):
        raise PluginError("invalid_credential")
    headers = params.get("headers", {})
    if not isinstance(headers, dict) or len(headers) > 32:
        raise PluginError("invalid_transport")
    headers = dict(headers)
    if any(not isinstance(k, str) or not isinstance(v, str) or "\r" in v or "\n" in v or k.lower() in ("authorization", "host", "content-length", "proxy-authorization") for k, v in headers.items()):
        raise PluginError("invalid_transport")
    headers.update({"Authorization": "Bearer " + key, "Content-Type": "application/json", "Accept": "text/event-stream, application/json"})
    timeout = params.get("idle_timeout_ms", 30000)
    if type(timeout) is not int or not 1 <= timeout <= 86400000:
        raise PluginError("invalid_timeout")
    connect_timeout = params.get("connect_timeout_ms", 10000)
    if type(connect_timeout) is not int or not 1 <= connect_timeout <= 86400000:
        raise PluginError("invalid_timeout")
    proxy = params.get("proxy")
    if proxy is not None and not isinstance(proxy, str):
        raise PluginError("invalid_transport")
    # urllib does not establish TLS to an HTTPS proxy before CONNECT. Reject
    # that route before a socket opens, including before proxy auth is sent.
    if proxy is not None and urlsplit(proxy).scheme.lower() != "http":
        raise PluginError("unsupported_proxy_scheme")
    # Explicit proxy only. Environment proxy settings never affect this route.
    def connection_type(base):
        class Connection(base):
            def connect(self):
                self.timeout = connect_timeout / 1000
                super().connect()
                self.sock.settimeout(timeout / 1000)
        return Connection

    class PlainHandler(HTTPHandler):
        def http_open(self, req):
            return self.do_open(connection_type(HTTPConnection), req)

    class SecureHandler(HTTPSHandler):
        def https_open(self, req):
            return self.do_open(connection_type(HTTPSConnection), req, context=self._context)

    opener = build_opener(ProxyHandler({} if proxy is None else {"http": proxy, "https": proxy}), NoRedirect(), PlainHandler(), SecureHandler())
    encoded = json.dumps(body, ensure_ascii=False, separators=(",", ":")).encode("utf-8")
    if len(encoded) > MAX_BODY:
        raise PluginError("request_too_large")
    return opener.open(Request(validated_url(endpoint), data=encoded, headers=headers, method="POST"), timeout=timeout / 1000)


def complete(params: dict, request_id: int) -> dict:
    body = params.get("body")
    if not isinstance(body, dict) or body.get("stream") is not True:
        raise PluginError("invalid_request")
    with open_request(params, params.get("endpoint"), body) as response:
        if response.status != 200:
            raise PluginError("http_status", response.status)
        total = 0
        while True:
            chunk = response.read1(16384)
            if not chunk:
                break
            total += len(chunk)
            if total > MAX_BODY:
                raise PluginError("response_too_large")
            emit({"jsonrpc": "2.0", "method": "provider.stream", "params": {
                "request_id": request_id, "data": base64.b64encode(chunk).decode("ascii")}})
    return {"stream_end": True}


def clipped(value: object, limit: int) -> tuple[str, bool]:
    if value is None:
        return "", False
    if not isinstance(value, str):
        raise PluginError("invalid_search_response")
    return value[:limit], len(value) > limit


def search(params: dict) -> dict:
    queries, count = params.get("queries"), params.get("count", 5)
    if not isinstance(queries, list) or not 1 <= len(queries) <= 4 or type(count) is not int or not 1 <= count <= 20:
        raise PluginError("invalid_search_request")
    if any(not isinstance(q, str) or not q.strip() or len(q) > 128 for q in queries):
        raise PluginError("invalid_search_request")
    queries = list(dict.fromkeys(queries))

    def one(query: str) -> list:
        with open_request(params, params.get("endpoint"), {"query": query, "count": count, "need_content": False}) as response:
            payload = response.read(MAX_SEARCH_BODY + 1)
            if len(payload) > MAX_SEARCH_BODY:
                raise PluginError("response_too_large")
            try:
                data = json.loads(payload)
            except (ValueError, UnicodeError):
                raise PluginError("invalid_search_response") from None
            if not isinstance(data, dict) or not isinstance(data.get("results"), list):
                raise PluginError("invalid_search_response")
            return data["results"]

    results, seen, truncated = [], set(), False
    with ThreadPoolExecutor(max_workers=2) as pool:
        pages = list(pool.map(one, queries))
    # Interleave queries so one full first page cannot consume the whole
    # result budget and discard every other paid query's distinct sources.
    missing = object()
    for group in zip_longest(*pages, fillvalue=missing):
        for item in group:
            if item is missing:
                continue
            if not isinstance(item, dict):
                raise PluginError("invalid_search_response")
            url = item.get("url")
            # Result URLs may include a query; never follow them or fetch icons.
            try:
                target = urlsplit(url) if isinstance(url, str) else None
                valid = bool(target and target.scheme in ("https", "http") and target.hostname and target.username is None and target.password is None and len(url) <= 8192 and not any(ord(c) < 33 for c in url))
            except ValueError:
                valid = False
            if not valid:
                truncated = True
                continue
            if url in seen:
                continue
            seen.add(url)
            if len(results) >= count:
                truncated = True
                continue
            row = {"url": url}
            for key, limit in (("title", 300), ("snippet", 500), ("summary", 1500)):
                row[key], cut = clipped(item.get(key), limit)
                truncated = truncated or cut
            published, cut = clipped(item.get("date"), 80)
            row["publishedAt"] = published or None
            truncated = truncated or cut
            results.append(row)
    return {"queries": queries, "results": results, "truncated": truncated, "untrusted": True, "provider": "deepseek"}


def main() -> int:
    request_id = None
    try:
        init = read_frame()
        request_id = init["id"]
        if init.get("method") != "initialize" or init.get("params", {}).get("protocol_version") != 1:
            raise PluginError("protocol_version")
        emit({"jsonrpc": "2.0", "id": request_id, "result": {"protocol_version": 1, "name": "deepseek", "capabilities": ["provider.complete", "web.search"]}})
        request = read_frame()
        request_id = request["id"]
        params = request.get("params")
        if not isinstance(params, dict):
            raise PluginError("invalid_request")
        if request.get("method") == "provider.complete":
            result = complete(params, request_id)
        elif request.get("method") == "web.search":
            result = search(params)
        else:
            raise PluginError("unknown_method")
        emit({"jsonrpc": "2.0", "id": request_id, "result": result})
        return 0
    except HTTPError as error:
        problem = PluginError("http_status", error.code)
        error.close()
    except (TimeoutError, socket.timeout):
        problem = PluginError("timeout")
    except URLError as error:
        problem = PluginError("timeout" if isinstance(error.reason, (TimeoutError, socket.timeout)) else "transport")
    except PluginError as error:
        problem = error
    except (OSError, ValueError, TypeError, AttributeError):
        problem = PluginError("plugin_failure")
    try:
        emit({"jsonrpc": "2.0", "id": request_id, "error": {"code": -32000, "message": problem.code, "data": {"code": problem.code, "http_status": problem.status}}})
    except (OSError, PluginError):
        pass
    return 1


if __name__ == "__main__":
    raise SystemExit(main())
