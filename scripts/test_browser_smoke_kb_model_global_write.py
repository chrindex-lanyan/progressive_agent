import json
import threading
import unittest
from types import SimpleNamespace

import browser_smoke as base
from browser_smoke_kb_model_global import GOAL_TOOLS
from browser_smoke_kb_model_global_write import BODY, READ_TOOLS, WRITE_TOOLS, write_reply


class ModelGlobalWriteFixtureTests(unittest.TestCase):
    def fixture(self):
        item = {'id': 'item', 'category_id': 'category', 'revision': 2, 'title': 'existing', 'body': 'old'}
        fixture = SimpleNamespace(global_write_item=item, lock=threading.Lock())
        return fixture, {'tools': [{'function': {'name': n}} for n in READ_TOOLS | WRITE_TOOLS | GOAL_TOOLS], 'messages': []}

    def result(self, body, key, result, effect='none'):
        body['messages'].append({'role': 'tool', 'tool_call_id': key,
                                 'content': json.dumps({'status': 'completed', 'effect': effect, 'result': result})})

    def reads(self, fixture, body):
        self.result(body, 'global-source', {'item': fixture.global_write_item})
        self.result(body, 'global-category', {'categories': [{'id': 'category'}]})

    def proposals(self, body):
        for key, revision in [('global-new', None), ('global-edit', 2)]:
            self.result(body, key, {'status': 'pending_review', 'applied': False, 'requires_review': True,
                                   'base': revision, 'target': key}, 'confirmed')

    def test_global_pending_new_and_edit_then_read_after_write_revoke(self):
        fixture, body = self.fixture()
        self.assertEqual(write_reply(fixture, 1, body)[2], 'tool_calls')
        self.reads(fixture, body)
        reply = write_reply(fixture, 2, body)[1]
        self.assertEqual({c['function']['name'] for c in reply['tool_calls']}, WRITE_TOOLS)
        args = json.loads(reply['tool_calls'][0]['function']['arguments'])
        self.assertEqual(args['candidate']['body'], BODY)
        self.proposals(body)
        self.assertEqual(write_reply(fixture, 3, body)[1]['content'], 'GLOBAL WRITE PENDING')
        body['tools'] = [{'function': {'name': n}} for n in READ_TOOLS | GOAL_TOOLS]
        self.assertEqual(write_reply(fixture, 4, body)[2], 'tool_calls')
        self.result(body, 'global-reviewed', {'item': {'body': BODY}})
        self.assertEqual(write_reply(fixture, 5, body)[2], 'stop')
        self.assertTrue(fixture.global_write_verified)

    def test_global_write_rejects_wrong_scope_autoapply_retry_and_revoked_tools(self):
        for mode in ['retry', 'scope', 'applied', 'unconfirmed', 'review_tool', 'delete_tool', 'revoked_write']:
            fixture, body = self.fixture()
            self.reads(fixture, body)
            self.proposals(body)
            n = 3
            if mode == 'retry':
                n = 6
            elif mode == 'scope':
                value = json.loads(body['messages'][0]['content'])
                value['result']['item']['id'] = 'workspace-item'
                body['messages'][0]['content'] = json.dumps(value)
            elif mode in ['applied', 'unconfirmed']:
                value = json.loads(body['messages'][2]['content'])
                if mode == 'applied':
                    value['result']['applied'] = True
                else:
                    value['effect'] = 'unknown'
                body['messages'][2]['content'] = json.dumps(value)
            elif mode in {'review_tool', 'delete_tool'}:
                name = 'kb_proposal_approve' if mode == 'review_tool' else 'kb_global_item_delete'
                body['tools'].append({'function': {'name': name}})
            else:
                n = 4
            with self.subTest(mode=mode), self.assertRaises(base.Failure):
                write_reply(fixture, n, body)


if __name__ == '__main__':
    unittest.main()
