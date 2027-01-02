import json
import subprocess
import sys
import unittest
from pathlib import Path
from tempfile import TemporaryDirectory
from typing import Any

import tool_stats as stats


def event(kind: str, call: str, **fields: Any) -> stats.Event:
    return {"type": kind, "payload": {"call_id": call, **fields}}


class ToolStatsTests(unittest.TestCase):
    def test_both_formats_match_out_of_order_results_without_exposing_text(self) -> None:
        raw = json.dumps({"result": {"truncated": False, "text": "隐藏正文"}}, ensure_ascii=False)
        scripts = [
            {"exit_code": 7, "stdout_truncated": False, "stderr_truncated": True},
            {"exit_code": 0, "stdout_truncated": False, "stderr_truncated": False},
        ]
        records = [
            event("tool.intent", "c", plan={"name": "command.execute", "arguments": "SECRET"}),
            event("tool.intent", "r", plan={"name": "context.event.get"}),
            event("tool.result", "r", message={"content": raw}, model_content="short", format_error=False),
            event("tool.result", "c", message={"content": json.dumps({"result": {"scripts": scripts}})}),
            event("tool.result", "rejected", format_error=True),
            event("tool.late_evidence", "c", format_error=True),
        ]
        with TemporaryDirectory() as folder:
            export, journal = Path(folder, "copy.json"), Path(folder, "events.jsonl")
            export.write_text(json.dumps({"format": "pa-session-export/1", "events": records}), encoding="utf8")
            journal.write_text("".join(json.dumps(row) + "\n" for row in records), encoding="utf8")
            for path in (export, journal):
                report = subprocess.check_output([sys.executable, "-B", str(stats.__file__), str(path)])
                self.assertNotIn(b"SECRET", report)
                self.assertNotIn("隐藏正文".encode(), report)
                data = json.loads(report)
                self.assertEqual(data["tool_results"], 3)
                self.assertEqual(data["inline_receipts"], 2)
                self.assertEqual(data["format_errors"], {"count": 1, "samples": 2, "unknown": 1})
                self.assertEqual(data["nonzero_script_exits"], {"count": 1, "samples": 2, "unknown": 0})
                self.assertEqual(data["truncated_results"], {"count": 1, "samples": 2, "unknown": 1})
                self.assertEqual(data["recall_calls"], 1)
                self.assertEqual(data["recall_receipts_measured"], 1)
                self.assertEqual(data["recall_receipt_bytes"], len(raw.encode()))

    def test_stream_preview_limit_counts_even_when_capture_is_complete(self) -> None:
        script = {
            "exit_code": 0, "stdout_truncated": False, "stderr_truncated": False,
            "stdout": {"preview_truncated": True}, "stderr": {"preview_truncated": False},
        }
        receipt = json.dumps({"result": {"scripts": [script]}})
        result = stats.summarize([
            event("tool.result", "c", tool="command.execute", message={"content": receipt}),
        ])
        self.assertEqual(result.truncated_results, stats.Count(1, 1, 0))

    def test_missing_assets_and_interrupted_exits_are_not_zeros(self) -> None:
        command = {"scripts": [{"exit_code": 137, "timed_out": True}, {"signal": 9}]}
        result = stats.summarize([
            event("tool.intent", "r", plan={"name": "context.search"}),
            event("tool.result", "r", message_asset={"bytes": 99}, model_content="summary"),
            event("tool.intent", "c", plan={"name": "command.execute"}),
            event("tool.result", "c", message={"content": json.dumps({"result": command})}),
            event("tool.result", "j", message={"content": json.dumps({"result": {"job": {"result": command}}})}),
            {"type": "tool.result", "payload": {"tool": "file.read", "message_asset": {"bytes": 23}}},
            event("tool.result", "f", message={"content": '{"result":{"preview_truncated":true}}'}),
        ])
        self.assertEqual(result.nonzero_script_exits, stats.Count(0, 0, 2))
        self.assertEqual(result.truncated_results, stats.Count(1, 1, 4))
        self.assertEqual(result.recall_calls, 1)
        self.assertEqual(result.recall_receipts_measured, 0)
        self.assertIsNone(result.recall_receipt_bytes)
