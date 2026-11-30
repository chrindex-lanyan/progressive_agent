"""The browser loopback fixture rejects retries and requests outside its frozen plan."""
import json
import threading
import unittest
from types import SimpleNamespace

import browser_smoke as base
from browser_smoke_kb_organization import BODY, INSTRUCTIONS, organization_capability_count, organization_reply


class OrganizationFixtureTests(unittest.TestCase):
    def fixture(self):
        expected = {'parent_job_id': 'parent', 'parent_plan_digest': 'digest', 'source_id': 'source', 'body': 'original'}
        frozen = {'parent_job_id': 'parent', 'parent_plan_digest': 'digest',
                  'targets': [{'primary_source_item_id': 'source', 'source_item_ids': ['source']}],
                  'original_sources': [{'source_ref': 'source', 'fields': {'body': 'original'}}]}
        body = {'model': 'browser-fixture', 'stream': True, 'messages': [
            {'role': 'system', 'content': 'system'}, {'role': 'user', 'content':
             "User's organization request:\n" + INSTRUCTIONS + '\n\nFrozen reference data (JSON):\n' + json.dumps(frozen)}]}
        return SimpleNamespace(organization_expected=expected, lock=threading.Lock()), body

    def test_one_request_returns_all_fields_for_the_explicit_primary(self):
        fixture, body = self.fixture()
        n, message, finish = organization_reply(fixture, 1, body)
        result = json.loads(message['content'])
        self.assertEqual((n, finish, result['version']), (1, 'stop', 1))
        self.assertTrue(fixture.organization_input_verified)
        self.assertEqual(result['edits'][0]['source_item_id'], 'source')
        self.assertEqual(result['edits'][0]['fields']['body'], BODY)
        self.assertEqual(len(result['edits'][0]['fields']), 5)

    def test_retries_tools_changed_sources_and_unknown_requests_are_rejected(self):
        for change in ['retry', 'tools', 'history', 'source', 'instructions', 'unknown']:
            fixture, body = self.fixture()
            if change == 'tools':
                body['tools'] = []
            if change == 'history':
                body['messages'].append({'role': 'assistant', 'content': 'earlier'})
            if change == 'source':
                fixture.organization_expected['source_id'] = 'different'
            if change == 'instructions':
                body['messages'][1]['content'] = 'injected instructions'
            if change == 'unknown':
                fixture.organization_expected = None
            with self.subTest(change=change), self.assertRaises(base.Failure):
                organization_reply(fixture, 2 if change == 'retry' else 1, body)


class OrganizationCapabilityTests(unittest.TestCase):
    def setUp(self) -> None:
        self.caps = ['kb.merge.candidate.organize' + suffix for suffix in ('', '.get', '.cancel', '.list')]

    def test_reports_observed_count_with_and_without_additions(self) -> None:
        for caps in (self.caps, [*self.caps, 'session.create', 'new.operator.capability']):
            with self.subTest(caps=caps):
                self.assertEqual(organization_capability_count(caps), len(caps))

    def test_rejects_each_missing_organization_capability(self) -> None:
        for cap in self.caps:
            with self.subTest(cap=cap), self.assertRaisesRegex(base.Failure, 'missing.*' + cap):
                organization_capability_count([item for item in self.caps if item != cap])

    def test_rejects_duplicate_even_if_unrelated_to_organization(self) -> None:
        with self.assertRaisesRegex(base.Failure, 'duplicate'):
            organization_capability_count([*self.caps, 'session.create', 'session.create'])


if __name__ == '__main__':
    unittest.main()
