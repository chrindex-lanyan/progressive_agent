"""Summarize one PA session JSON export or events.jsonl. No assets are opened.

For each counter use count / samples. Unknown entries are excluded.
Nonzero exits count command.execute script rows, never job_read polls.
Truncation includes top-level preview limits and captured stream flags.
Recall counts admitted intents and measures the original receipt's UTF-8
content, not the shorter model projection. Missing fields are not zeros.
"""

import argparse
import json
import sys
from collections.abc import Iterable, Iterator
from dataclasses import asdict, dataclass, field
from pathlib import Path
from typing import Any, TypedDict

RECALL = ("context.search", "context.event.get")


class Event(TypedDict):
    type: str
    payload: dict[str, Any]


@dataclass
class Count:
    count: int = 0
    samples: int = 0
    unknown: int = 0

    def record(self, flag: object) -> None:
        if isinstance(flag, bool):
            self.samples += 1
            self.count += int(flag)
        else:
            self.unknown += 1


@dataclass
class Stats:
    tool_results: int = 0
    inline_receipts: int = 0
    format_errors: Count = field(default_factory=Count)
    nonzero_script_exits: Count = field(default_factory=Count)
    truncated_results: Count = field(default_factory=Count)
    recall_calls: int = 0
    recall_receipts_measured: int = 0
    recall_receipt_bytes: int | None = None


def events(path: Path) -> Iterator[Event]:
    with path.open(encoding="utf-8-sig") as source:
        if path.suffix.lower() == ".jsonl":
            for line in source:
                yield json.loads(line)
        else:
            export = json.load(source)
            if not isinstance(export, dict) or export.get("format") != "pa-session-export/1":
                raise ValueError("unsupported session format")
            yield from export["events"]


def summarize(records: Iterable[Event]) -> Stats:
    stats = Stats()
    pending: dict[str, str] = {}
    for event in records:
        kind, data = event["type"], event["payload"]
        if kind == "tool.intent":
            name = data["plan"]["name"]
            if name in RECALL or name == "command.execute":
                pending[data["call_id"]] = name
            stats.recall_calls += int(name in RECALL)
        if kind != "tool.result":
            continue
        stats.tool_results += 1
        stats.format_errors.record(data.get("format_error"))
        name = pending.pop(data.get("call_id", ""), "")
        message = data.get("message")
        text = message.get("content") if isinstance(message, dict) else None
        receipt = None
        if isinstance(text, str):
            stats.inline_receipts += 1
            if name in RECALL:
                stats.recall_receipts_measured += 1
                stats.recall_receipt_bytes = (stats.recall_receipt_bytes or 0) + len(text.encode())
            try:
                receipt = json.loads(text)
            except json.JSONDecodeError:
                pass  # Plain-text receipts have no structured output flags.
        result = receipt.get("result") if isinstance(receipt, dict) else None
        if not isinstance(result, dict):
            stats.truncated_results.record(None)
            continue
        flags = [
            result[k] for k in ("truncated", "preview_truncated", "output_truncated") if k in result
        ]
        if (name or data.get("tool")) == "command.execute":
            for script in result.get("scripts", []):
                code = script.get("exit_code")
                interrupted = script.get("timed_out") or script.get("cancelled") or script.get("code")
                stats.nonzero_script_exits.record(
                    code != 0 if type(code) is int and not interrupted else None
                )
                for name_of_stream in ("stdout", "stderr"):
                    flags.append(script.get(f"{name_of_stream}_truncated"))
                    stream = script.get(name_of_stream)
                    if isinstance(stream, dict) and "preview_truncated" in stream:
                        flags.append(stream["preview_truncated"])
        if any(v is True for v in flags):
            stats.truncated_results.record(True)
        elif flags and all(v is False for v in flags):
            stats.truncated_results.record(False)
        else:
            stats.truncated_results.record(None)
    return stats


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("path", type=Path, help="PA session export (.json) or journal (.jsonl)")
    args = parser.parse_args()
    try:
        stats = summarize(events(args.path))
    except (OSError, ValueError, KeyError, TypeError):
        parser.error("Cannot read PA session JSON or events.jsonl. Check the file and format.")
    sys.stdout.write(json.dumps(asdict(stats), indent=2) + "\n")


if __name__ == "__main__":
    main()
