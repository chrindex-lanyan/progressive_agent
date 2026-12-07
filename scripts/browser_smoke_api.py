"""Independent authenticated HTTP client for isolated smoke fixtures."""

import json
from http.cookiejar import CookieJar
from urllib.error import HTTPError
from urllib.request import HTTPCookieProcessor, ProxyHandler, Request, build_opener
from uuid import uuid4

import browser_smoke as base


class Api:
    def __init__(self, endpoint, token):
        self.endpoint = endpoint
        self.client = build_opener(ProxyHandler({}), HTTPCookieProcessor(CookieJar()))
        status, _ = self.post('/api/login', {'token': token})
        base.require(status == 200, 'fresh authenticated test client')

    def post(self, path, value, workspace=None):
        headers = {'Content-Type': 'application/json', 'Origin': self.endpoint}
        if workspace is not None:
            headers['X-PA-Workspace'] = workspace
        req = Request(self.endpoint + path, data=json.dumps(value).encode(), headers=headers)
        try:
            with self.client.open(req, timeout=18) as response:
                raw = response.read()
                return response.status, json.loads(raw) if raw else None
        except HTTPError as exc:
            return exc.code, None

    def rpc(self, method, params=None, workspace=None, *, denied=False):
        uid = uuid4().hex
        status, reply = self.post('/rpc', {'jsonrpc': '2.0', 'id': uid, 'method': method,
                                          'params': params or {}}, workspace)
        if denied:
            base.require(status in (400, 403, 404, 409) or status == 200 and reply and 'error' in reply,
                         f'{method} with invalid scope was not denied')
            return
        base.require(status == 200 and reply and reply.get('id') == uid and 'result' in reply,
                     f'{method} rejected (HTTP {status}, RPC {(reply or {}).get("error", {}).get("code")})')
        return reply['result']

    def sessions(self, workspace):
        return self.rpc('session.list', workspace=workspace)['sessions']
