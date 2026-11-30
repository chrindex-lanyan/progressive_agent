import json
import threading
import unittest
from types import SimpleNamespace

import browser_smoke as base
from browser_smoke_kb_model_global import BODY, GOAL_TOOLS, TOOLS, global_reply, matches_implicit_read


class ModelGlobalFixtureTests(unittest.TestCase):
    def fixture(self):
        fixture = SimpleNamespace(global_item={'id': 'global-item', 'category_id': 'global-category'}, lock=threading.Lock())
        body = {'tools': [{'function': {'name': name}} for name in TOOLS | GOAL_TOOLS], 'messages': []}
        return fixture, body

    def results(self, body):
        values = {'global-search': {'total': 1, 'hits': [{'id': 'global-item'}]},
                  'global-item': {'item': {'id': 'global-item', 'body': BODY}},
                  'global-categories': {'categories': [{'id': 'global-category'}]}}
        body['messages'] = [{'role': 'tool', 'tool_call_id': key,
            'content': json.dumps({'status': 'completed', 'effect': 'none', 'result': value})} for key, value in values.items()]

    def test_implicit_reads(self):
        fixture, body = self.fixture()
        reply = global_reply(fixture, 1, body)
        self.assertEqual({x['function']['name'] for x in reply[1]['tool_calls']}, TOOLS)
        self.results(body)
        self.assertEqual(global_reply(fixture, 2, body)[1]['content'], 'GLOBAL READ COMPLETE')
        self.assertEqual(fixture.global_verified, 2)

    def test_implicit_audit_uses_global_scope_instead_of_a_read_grant(self):
        source = {'global_scope_id': 'scope'}
        self.assertTrue(matches_implicit_read({'grant_ids': ['scope'], 'source_permissions': [source]}, 'scope'))
        self.assertFalse(matches_implicit_read({'grant_ids': ['legacy-grant'], 'source_permissions': [source]}, 'scope'))

    def test_unexpected_request_scope_or_authority_is_rejected(self):
        for mode in ['extra', 'missing_read', 'missing_goal', 'global_write', 'wrong_scope', 'stale_body', 'failed_read']:
            fixture, body = self.fixture()
            self.results(body)
            n = 2
            if mode == 'extra':
                n = 3
            elif mode == 'missing_read':
                body['tools'] = []
            elif mode == 'missing_goal':
                body['tools'] = [row for row in body['tools'] if row['function']['name'] != 'goal_get']
            elif mode == 'global_write':
                body['tools'].append({'function': {'name': 'kb_global_item_delete'}})
            else:
                key = 0 if mode == 'wrong_scope' else 1
                row = json.loads(body['messages'][key]['content'])
                if mode == 'wrong_scope':
                    row['result']['hits'][0]['id'] = 'workspace-item'
                elif mode == 'stale_body':
                    row['result']['item']['body'] = 'old body'
                else:
                    row['status'] = 'failed'
                body['messages'][key]['content'] = json.dumps(row)
            with self.subTest(mode=mode), self.assertRaises(base.Failure):
                global_reply(fixture, n, body)


if __name__ == '__main__':
    unittest.main()
