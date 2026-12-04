"""Capability and fixture boundaries of the shared KB journey."""

import unittest
from pathlib import Path
from unittest.mock import Mock, call, patch

import browser_smoke_kb_history_audit as audit
import browser_smoke_kb_journey as journey


class ProposalFixtureGateTests(unittest.TestCase):
    def test_proposal_only_steps_follow_their_own_capabilities_and_keep_base_coverage(self):
        for read, review, evidence, relations in (
            (False, False, True, True), (False, True, True, True), (True, False, True, True),
            (True, True, False, True), (True, True, True, False), (True, True, True, True),
        ):
            with self.subTest(read=read, review=review, evidence=evidence, relations=relations):
                ui, report, observe = Mock(), {}, Mock()
                ui.js.side_effect = [True, 1]  # open review and read the base update count
                caps = [cap for cap, present in (('kb.proposals', read), ('kb.review', review)) if present]
                enabled = read and review
                output, endpoint = Path('tmp'), 'loopback fixture'
                steps = Mock()
                workspace = ('basics', 'first_approval', 'saved_revision', 'rejection', 'stale_approval',
                             'reject_stale_proposal', 'first_evidence_approval', 'evidence_modification',
                             'evidence_omission', 'evidence_clear', 'restore_title_after_evidence_clear',
                             'reselect_rejected_proposal', 'review_layout', 'empty_evidence_layout',
                             'tagged_editor_layout', 'tagged_list_layout', 'filtered_list_and_search', 'graph')
                named = [f'exercise_kb_workspace_{part}' for part in workspace] + [
                    'exercise_kb_candidate_relations', 'exercise_kb_incident_snapshot',
                    'exercise_kb_incident_pagination', 'exercise_kb_history_audit', '_workspace_candidate_field',
                ]
                replacements = {name: getattr(steps, name) for name in named}
                steps.exercise_kb_workspace_basics.return_value = ('category', 'tag')
                steps.exercise_kb_workspace_first_approval.return_value = 'kb-fixture-id'
                steps.exercise_kb_incident_snapshot.return_value = ('root', 'grand')
                steps.exercise_kb_incident_pagination.return_value = 'pager'
                steps._workspace_candidate_field.side_effect = lambda _, field: {'evidence': evidence, 'relations': relations}[field]
                with patch.multiple(journey, **replacements), patch.object(journey.time, 'sleep'):
                    grand, select_item = journey.exercise_kb_workspace_journey(ui, output, endpoint, caps, report, observe)

                self.assertEqual(grand, 'grand')
                self.assertIs(select_item, steps.exercise_kb_workspace_graph.call_args.args[-1])
                steps.exercise_kb_workspace_filtered_list_and_search.assert_called_once_with(ui, 'tag', 'category')
                steps.exercise_kb_history_audit.assert_called_once_with(ui, output, 'pager', caps, report, proposal_fixture=enabled)
                labels = [entry.args[0] for entry in ui.check.call_args_list]
                self.assertEqual('kb_proposal_review' in report, not enabled)
                self.assertEqual('kb proposal queue stays readable without approval controls' in labels, read and not review)
                self.assertEqual('old Core hides KB review without disabling base KB' in labels, not read)
                self.assertEqual('unavailable proposal round-trip sends no proposal writes' in labels, not enabled)
                self.assertEqual(steps._workspace_candidate_field.call_args_list,
                                 ([call(ui, 'evidence')] if enabled else []) + ([call(ui, 'relations')] if read else []))
                self.assertEqual(steps.exercise_kb_workspace_first_approval.call_count, int(enabled))
                self.assertEqual(steps.exercise_kb_workspace_review_layout.call_count, int(enabled))
                self.assertEqual(steps.exercise_kb_workspace_first_evidence_approval.call_count, int(enabled and evidence))
                self.assertEqual(steps.exercise_kb_candidate_relations.call_count, int(enabled and relations))
                if enabled:
                    steps.exercise_kb_workspace_empty_evidence_layout.assert_called_once_with(ui, output, evidence)
                    order = [name for name, *_ in steps.mock_calls]
                    self.assertLess(order.index('exercise_kb_workspace_reject_stale_proposal'),
                                    order.index('exercise_kb_workspace_reselect_rejected_proposal'))
                    self.assertLess(order.index('exercise_kb_workspace_reselect_rejected_proposal'),
                                    order.index('exercise_kb_workspace_review_layout'))
                    if evidence:
                        self.assertLess(order.index('exercise_kb_workspace_reject_stale_proposal'),
                                        order.index('exercise_kb_workspace_first_evidence_approval'))
                    if relations:
                        self.assertEqual(steps.exercise_kb_candidate_relations.call_args.args[2], 'kb-fixture-id')
                else:
                    steps.exercise_kb_workspace_reject_stale_proposal.assert_not_called()
                    steps.exercise_kb_workspace_reselect_rejected_proposal.assert_not_called()
                    steps.exercise_kb_workspace_empty_evidence_layout.assert_not_called()

    def test_independent_audit_pages_do_not_require_proposals(self):
        for has_proposal in (False, True):
            ui, report = Mock(), {}
            ui.js.side_effect = [True, 0]
            output = Path('tmp')
            caps = ['kb.audit.list', 'kb.audit.actor_filter', 'kb.audit.get']
            with (self.subTest(has_proposal=has_proposal), patch.multiple(audit,
                  _exercise_retained_history=Mock(), _exercise_audit_pagination=Mock(),
                  _exercise_audit_actor_filter=Mock(), _exercise_audit_detail=Mock())):
                audit.exercise_kb_history_audit(ui, output, 'pager-root', caps, report, proposal_fixture=has_proposal)
                audit._exercise_retained_history.assert_called_once_with(ui, output)
                audit._exercise_audit_pagination.assert_called_once_with(ui, output, 'pager-root', 0)
                self.assertEqual(audit._exercise_audit_actor_filter.call_count, int(has_proposal))
                self.assertEqual(audit._exercise_audit_detail.call_count, int(has_proposal))
            self.assertIn('kb_audit', report)
            self.assertEqual('kb_proposal_audit' in report, not has_proposal)
