import json
import threading
import unittest
from types import SimpleNamespace

import browser_smoke as base
from browser_smoke_kb_model_new import BODY, new_reply


class ModelNewFixtureTests(unittest.TestCase):
    def fixture(self):
        fixture = SimpleNamespace(new_category='category', lock=threading.Lock())
        body = {'tools': [{'function': {'name': name}} for name in
                         ['kb_category_list', 'kb_proposal_create_new', 'kb_search', 'kb_item_get', 'kb_proposal_create']],
                'messages': []}
        return fixture, body

    def result(self, body, call_id, value):
        body['messages'].append({'role': 'tool', 'tool_call_id': call_id,
                                 'content': json.dumps({'status': 'completed', 'result': value})})

    def category(self, body, category='category'):
        self.result(body, 'new-category', {'categories': [{'id': category, 'parent_id': None,
                    'name': 'Model new category', 'depth': 1, 'revision': 1}]})

    def proposal(self, body, status='pending_review'):
        self.result(body, 'new-proposal', {'status': status, 'applied': False,
                                         'requires_review': True, 'base': None, 'target': 'target'})

    def test_four_requests_discover_create_check_invisibility_and_finish(self):
        fixture, body = self.fixture()
        self.assertEqual(new_reply(fixture, 1, body)[2], 'tool_calls')
        self.category(body)
        message = new_reply(fixture, 2, body)[1]
        args = json.loads(message['tool_calls'][0]['function']['arguments'])
        self.assertEqual(args['candidate']['body'], BODY)
        self.assertLessEqual(len(BODY.encode('utf-8')), 8192)
        self.assertGreater(len(BODY), 4000)
        self.proposal(body)
        self.assertEqual(new_reply(fixture, 3, body)[2], 'tool_calls')
        self.result(body, 'new-search', {'hits': []})
        self.assertEqual(new_reply(fixture, 4, body)[2], 'stop')
        self.assertTrue(fixture.new_verified)

    def test_retries_foreign_categories_and_active_results_are_rejected(self):
        for mode in ['retry', 'category', 'active', 'approval']:
            fixture, body = self.fixture()
            n = 2
            self.category(body, 'foreign' if mode == 'category' else 'category')
            if mode == 'retry':
                n = 5
            elif mode == 'active':
                n = 3
                self.proposal(body, 'approved')
            elif mode == 'approval':
                body['tools'].append({'function': {'name': 'kb_proposal_approve'}})
            with self.subTest(mode=mode), self.assertRaises(base.Failure):
                new_reply(fixture, n, body)


if __name__ == '__main__':
    unittest.main()
