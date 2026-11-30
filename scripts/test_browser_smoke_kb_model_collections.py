import copy
from types import SimpleNamespace
import unittest

import browser_smoke as base
from browser_smoke_kb_model_collections import candidate, NOTE


class ModelCollectionsFixtureTests(unittest.TestCase):
    def inputs(self):
        rows = [dict(id='relation' + str(i), from_item_id='target', to_item_id='endpoint',
            relation_type='association', direction='forward' if i == 0 else 'reverse',
            process_note='old', structure_note='structure', confidence=0.5, evidence_ids=['evidence0'])
            for i in range(2)]
        source = dict(truncated=True, item=dict(id='target', relations=rows,
            evidence=[dict(id='evidence0'), dict(id='evidence1')]))
        fixture = SimpleNamespace(model_collections=dict(endpoint='endpoint', outgoing=copy.deepcopy(rows)))
        return fixture, source, dict(item=dict(id='endpoint', revision=7))

    def test_candidate_uses_actual_source_and_endpoint_reads(self):
        fixture, source, endpoint = self.inputs()
        patch = candidate(fixture, source, endpoint)
        self.assertEqual(patch['relations']['endpoint_revisions'], [dict(item_id='endpoint', revision=7)])
        self.assertEqual(patch['relations']['upsert'][0]['process_note'], NOTE)
        self.assertEqual(patch['relations']['upsert'][0]['evidence_ids'], ['evidence0'])
        self.assertEqual(patch['evidence']['remove'], ['evidence1'])
        self.assertNotIn('id', patch['relations']['upsert'][1])

    def test_candidate_rejects_missing_actual_reads(self):
        for mode in ['complete', 'wrong_endpoint', 'missing_endpoint', 'missing_relation']:
            fixture, source, endpoint = self.inputs()
            if mode == 'complete':
                source['truncated'] = False
            elif mode == 'wrong_endpoint':
                endpoint['item']['id'] = 'unread'
            elif mode == 'missing_endpoint':
                endpoint['item'] = {}
            else:
                source['item']['relations'] = []
            with self.subTest(mode=mode), self.assertRaises((base.Failure, StopIteration)):
                candidate(fixture, source, endpoint)


if __name__ == '__main__':
    unittest.main()
