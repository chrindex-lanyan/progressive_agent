import copy
from types import SimpleNamespace
import unittest

import browser_smoke as base
from browser_smoke_kb_read_summaries import PROCESS, STRUCTURE, verify_model


class ReadSummaryFixtureTests(unittest.TestCase):
    def values(self):
        fixture = SimpleNamespace(global_item={'revision': 6}, read_summaries={'endpoint': 'endpoint'})
        prefix = PROCESS.encode()[:128].decode(errors='ignore')
        search = {'hits': [{'revision': 6, 'three_elements': {
            'process': {'text': prefix, 'bytes': len(PROCESS.encode()), 'truncated': True},
            'structure': {'text': STRUCTURE, 'bytes': len(STRUCTURE.encode()), 'truncated': False}},
            'relations': {'active_endpoints_only': True, 'total': 4, 'omitted': 1,
                          'items': [{'to_item_id': 'endpoint'} for _ in range(3)]}}]}
        return fixture, search

    def test_accepts_actual_bounded_model_projection(self):
        fixture, search = self.values()
        verify_model(fixture, search)

    def test_rejects_old_versions_fabricated_counts_and_draft_endpoint(self):
        fixture, search = self.values()
        for mode in ['revision', 'text', 'bytes', 'count', 'omitted', 'draft']:
            changed = copy.deepcopy(search)
            hit = changed['hits'][0]
            if mode == 'revision':
                hit['revision'] = 1
            elif mode == 'text':
                hit['three_elements']['process']['text'] = 'invented'
            elif mode == 'bytes':
                hit['three_elements']['process']['bytes'] = 0
            elif mode == 'count':
                hit['relations']['total'] = 5
            elif mode == 'omitted':
                hit['relations']['omitted'] = 0
            else:
                hit['relations']['items'][0]['to_item_id'] = 'draft'
            with self.subTest(mode=mode), self.assertRaises(base.Failure):
                verify_model(fixture, changed)


if __name__ == '__main__':
    unittest.main()
