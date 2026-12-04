"""Focused regression cases for the pre-Grant cross-workspace search gate."""
import hashlib
import unittest

import browser_smoke_webui_cross_workspace as cross


class CrossWorkspaceSearchTests(unittest.TestCase):
    def page(self, *, workspace="workspace-b", session="consumer", cutoff="1", matches=None):
        return {"id": 7, "method": "session.search.page", "http": 200, "error": None,
                "params": {"lifecycle": "all", "query": cross.SEARCH_QUERY, "case_mode": "ascii_insensitive",
                           "limit": 20, "snippet_bytes": 512},
                "result": {"workspace_id": workspace, "source_cutoffs": {session: cutoff},
                           "scanned_sessions": 1, "scanned_events": int(cutoff), "matches": matches or [],
                           "has_more": False, "next_cursor": None, "limit_reason": None,
                           "text_version": "visible_text_v1", "historical_evidence": True,
                           "instruction_authority": "none"}}

    def consumer(self, rpc, click=0):
        return cross.require_workspace_page(rpc, click, workspace_id="workspace-b", session_id="consumer",
                                            cutoff="1")[0]

    def test_fresh_empty_page_allows_passive_reads(self):
        proof = self.consumer([{"method": "session.state"}, self.page(), {"method": "grant.list"}, None], 1)
        self.assertEqual(proof, {"workspace_id": "workspace-b", "request_id": 7,
                                 "source_cutoffs": {"consumer": "1"}, "scanned_events": 1,
                                 "matches": 0, "has_more": False})

    def test_rejects_early_old_duplicate_and_missing_search(self):
        page = self.page()
        for rpc, click in (([page, None], 1), ([page, page], 1), ([page, page], 0), ([None], 0)):
            with self.subTest(rpc=rpc, click=click), self.assertRaises(cross.base.Failure):
                self.consumer(rpc, click)

    def test_rejects_other_method_query_filter_or_page_cursor(self):
        page = self.page()
        changes = {"query": "old marker", "lifecycle": "active", "case_mode": "sensitive", "cursor": "next",
                   "session_id": "consumer"}
        for key, value in changes.items():
            with self.subTest(key=key), self.assertRaises(cross.base.Failure):
                self.consumer([{**page, "params": {**page["params"], key: value}}])
        with self.assertRaises(cross.base.Failure):
            self.consumer([{**page, "method": "session.search"}])

    def test_rejects_failed_and_pending_search(self):
        page = self.page()
        for changes in ({"http": 403}, {"error": {"code": -32602}}, {"transportError": "closed"}, {"result": None}):
            with self.subTest(changes=changes), self.assertRaises(cross.base.Failure):
                self.consumer([{**page, **changes}])
        with self.assertRaises(cross.base.Failure):
            self.consumer([{key: page[key] for key in ("id", "method", "params")}])

    def test_rejects_wrong_workspace_cutoffs_partial_page_or_foreign_result(self):
        page = self.page()
        for changes in ({"workspace_id": "workspace-a"}, {"source_cutoffs": {}},
                        {"source_cutoffs": {"consumer": "1", "source": "12"}},
                        {"source_cutoffs": {"consumer": "2"}}, {"scanned_sessions": 0}, {"scanned_events": 0},
                        {"has_more": True, "next_cursor": "next"}, {"limit_reason": "deadline"},
                        {"matches": [{"session_id": "source"}]}, {"instruction_authority": "grant"}):
            with self.subTest(changes=changes), self.assertRaises(cross.base.Failure):
                self.consumer([{**page, "result": {**page["result"], **changes}}])
        for key in ("next_cursor", "limit_reason"):
            with self.subTest(missing=key), self.assertRaises(cross.base.Failure):
                self.consumer([{**page, "result": {k: v for k, v in page["result"].items() if k != key}}])

    def test_rejects_extra_read_even_pending_and_model_probe_or_grant_requests(self):
        for method in ("session.event.get", "session.submit", "session.resume", "session.command",
                       "grant.grant", "grant.revoke", "provider.test", "provider.models.discover"):
            with self.subTest(method=method), self.assertRaises(cross.base.Failure):
                self.consumer([self.page(), {"method": method}])

    def test_empty_workspace_view_cannot_leave_a_reader_or_continuation(self):
        blank = {"result_nodes": 0, "result_text": "", "reader": ["", "", ""], "visible_actions": []}
        cross.require_empty_history(blank)
        for changes in ({"result_nodes": 1}, {"result_text": "stale"}, {"reader": ["old body", "", ""]},
                        {"reader": ["", "old reference", ""]}, {"reader": ["", "", "old status"]},
                        *({"visible_actions": [name]} for name in ("more", "read-start", "read-more"))):
            with self.subTest(changes=changes), self.assertRaises(cross.base.Failure):
                cross.require_empty_history({**blank, **changes})

    def test_source_read_must_match_independently_observed_id_seq_and_bytes(self):
        size = len(cross.SOURCE_INPUT.encode("utf-8"))
        digest = hashlib.sha256(cross.SOURCE_INPUT.encode("utf-8")).hexdigest()
        event = {"session_id": "source", "event_id": "from-journal", "seq": "3"}
        reference = {**event, "role": "user", "text_sha256": digest}
        search = self.page(workspace="workspace-a", session="source", cutoff="12",
                           matches=[{**reference, "session_lifecycle": "active"}])
        read = {"id": 10, "method": "session.event.get", "http": 200,
                "params": {"session_id": "source", "event_id": "from-journal", "offset": 0,
                           "expected_text_sha256": digest},
                "result": {**reference, "start_offset": 0, "next_offset": size, "truncated": False,
                           "text": cross.SOURCE_INPUT, "end_of_event": True}}

        def source(journal, rpc, clicked="from-journal"):
            return cross.require_source_original(rpc, 0, 1, clicked, workspace_id="workspace-a",
                                                 event=journal, cutoff="12")

        proof = source(event, [search, read])
        self.assertEqual(proof["original"], {"event_id": "from-journal", "seq": "3", "text_sha256": digest,
                                             "next_offset": size})
        for journal, rpc, clicked in (
                ({**event, "event_id": "another-event"}, [search, read], "from-journal"),
                ({**event, "seq": "4"}, [search, read], "from-journal"),
                (event, [search, read], "another-event"),
                (event, [search, read, {"method": "session.event.get"}], "from-journal"),
                (event, [search, {**read, "result": {**read["result"], "next_offset": size-1}}], "from-journal")):
            with self.subTest(journal=journal, rpc=rpc, clicked=clicked), self.assertRaises(cross.base.Failure):
                source(journal, rpc, clicked)
