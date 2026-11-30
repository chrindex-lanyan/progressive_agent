#!/usr/bin/env python3
"""Opt-in real Core cache-report contract (Linux, existing debug binaries).

Run with: python3 scripts/test_cache_baseline_core.py
"""
import argparse
import base64
import json
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from uuid import uuid4

from cache_baseline import require
from harness_baseline import (INGRESS_TOKEN_ENV, MODEL_ID, PROVIDER_ID, PROVIDER_KEY_ENV,
                              LoopbackProvider, ProviderProtocolError, ROOT, _read_events, write_core_config)
from release_rc_acceptance import CoreProcess

PROMPTS = ('synthetic cache baseline first turn', 'synthetic cache baseline follow-up')


class CacheProvider(LoopbackProvider):
    def __init__(self):
        super().__init__({})

    def next_response(self, body):
        with self.lock:
            index = self.requests
            self.requests += 1
        if (index >= len(PROMPTS) or body.get('model') != MODEL_ID or
                not [m['content'] for m in body['messages'] if m['role'] == 'user'][-1].endswith(PROMPTS[index])):
            raise ProviderProtocolError('unexpected synthetic cache request')
        usage = {'prompt_tokens': 100, 'completion_tokens': 5, 'total_tokens': 105,
                 'prompt_tokens_details': {'cached_tokens': (0, 80)[index]}}
        return [self._chunk({'role': 'assistant', 'content': f'synthetic reply {index}'}, 'stop', usage)]


def eventually(check, label):
    deadline = time.monotonic() + 15
    while time.monotonic() < deadline:
        if result := check():
            return result
        time.sleep(0.1)
    require(False, f'timed out waiting for {label}')


def export(client, session, mode, path):
    params = {**session, 'operation_id': str(uuid4())}
    result = client.rpc('session.export', {**params, 'redaction': mode})
    if 'archive' not in result:
        result = eventually(lambda: ready_export(client, params), 'session export')
    asset = {**session, 'export_id': result['export_id'], 'reference': result['archive']}
    offset = 0
    with path.open('wb') as output:
        while offset < 1024 * 1024:
            chunk = client.rpc('session.asset', {**asset, 'offset': offset, 'limit': 65536})
            data = base64.b64decode(chunk['data_base64'], validate=True)
            require(bool(data) and chunk['next_offset'] == offset + len(data), 'bad export chunk')
            output.write(data)
            offset += len(data)
            if chunk['eof']:
                return
    require(False, 'synthetic export exceeded fixture bound')


def ready_export(client, params):
    result = client.rpc('session.export.status', params)
    return result if 'archive' in result else None


def exercise(core, webui, root, provider):
    config, _, env = write_core_config(root, webui, provider_port=provider.port)
    # The full debug tool registry does not fit the baseline's declared 32k window.
    config.write_text(config.read_text().replace('context_window = 32768', 'context_window = 131072')
                      .replace('profile = "deep_seek"', 'profile = "open_ai"'))
    env.update({INGRESS_TOKEN_ENV: uuid4().hex, PROVIDER_KEY_ENV: provider.key})
    process = CoreProcess(core, config, root, env)
    try:
        client = process.wait_ready(20)
        created = client.rpc('session.create', {'title': 'synthetic cache test', 'interactive': False,
                             'operation_id': str(uuid4()),
                             'selection': {'provider_id': PROVIDER_ID, 'model_id': MODEL_ID}})
        session = {'session_id': created.get('session', created)['id']}
        for number, text in enumerate(PROMPTS, 1):
            client.rpc('session.submit', {**session, 'operation_id': str(uuid4()), 'text': text})

            def completed():
                state = client.rpc('session.state', session)
                if state.get('active_run_id'):
                    return False
                finished = [e['payload'] for e in _read_events(client, session['session_id'])
                            if e['type'] == 'run.finished']
                if len(finished) >= number:
                    require(provider.requests == number and finished[-1]['status'] != 'failed',
                            f"unexpected turn result: {finished[-1]['reason']}")
                    return True
                return False

            eventually(completed, f'synthetic turn {number}')
        for mode in ('full', 'metadata_only'):
            export(client, session, mode, root / f'{mode}.zip')
    finally:
        process.stop()
    require(provider.requests == 2, 'expected exactly two loopback requests')

    def report(mode):
        return subprocess.run([sys.executable, str(ROOT / 'scripts/cache_baseline.py'), '--binary',
                               str(core), '--source', 'synthetic', str(root / f'{mode}.zip')],
                              cwd=root, env=env, text=True, capture_output=True, timeout=20)

    full = report('full')
    require(full.returncode == 0, f'full export report failed: {full.stderr.strip()}')
    result = json.loads(full.stdout)
    total = result['total']
    require(result['provider_called'] is False and total['attempts'] == total['measured'] == 2
            and total['confirmed_hit_requests'] == total['confirmed_full_miss_requests'] == 1
            and (total['prompt_tokens'], total['hit_tokens'], total['miss_tokens'], total['hit_rate'])
            == (200, 80, 120, 0.4), 'unexpected cache totals')
    cold, warm = result['attempts']
    require(cold['group'] == 'cold_start' and warm['group'] == 'stable'
            and cold['hit_tokens'] == 0 and warm['hit_tokens'] == 80
            and warm['cold_common_messages'] == cold['message_count']
            and warm['prefix_sha256'] == cold['prefix_sha256'], 'cold request prefix did not survive follow-up')
    require(all(text not in full.stdout for text in (*PROMPTS, 'synthetic reply', provider.base_url, provider.key)),
            'report leaked synthetic source content')
    redacted = report('metadata_only')
    require(redacted.returncode == 2 and not redacted.stdout and
            'a full, replayable session export is required' in redacted.stderr,
            'redacted export did not fail closed')
    with provider.lock:
        require(provider.requests == 2, 'offline analysis sent an unexpected model request')
    print('PASS: real Core full export exit 0 (80 hit / 120 miss tokens); metadata-only export exit 2')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--core', type=Path, default=ROOT / 'target/debug/progressive-agent')
    parser.add_argument('--webui', type=Path, default=ROOT / 'target/debug/webui')
    args = parser.parse_args()
    core, webui = args.core.resolve(strict=True), args.webui.resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix='pa-cache-core-') as directory:
        provider = CacheProvider().start()
        try:
            exercise(core, webui, Path(directory), provider)
        finally:
            provider.stop()


if __name__ == '__main__':
    main()
