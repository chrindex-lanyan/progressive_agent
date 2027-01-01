#!/usr/bin/env python3
"""Check maintained Markdown links, anchors, tables and fences, offline.

This checks document structure, not implementation or product acceptance.
"""
from __future__ import annotations

import re
import sys
from pathlib import Path
from urllib.parse import unquote, urlsplit

ROOT = Path(__file__).resolve().parents[1]
FENCE = re.compile(r"^ {0,3}(`{3,}|~{3,})(.*)$")
LINK = re.compile(r'\[([^\]\n]*)\]\((?:<([^>\n]+)>|([^\s)]+)(?:\s+"[^"]*")?)\)')
SEPARATOR = re.compile(r"^\|(?:\s*:?-{3,}:?\s*\|)+\s*$")
EXPLICIT_ID = re.compile(r'''\bid=["']([^"']+)["']''')
HEADING = re.compile(r"^ {0,3}#{1,6}\s+(.+?)\s*#*\s*$")


def visible_lines(text: str) -> tuple[list[str], list[str]]:
    """Blank fenced code while keeping line numbers for diagnostics."""
    lines: list[str] = []
    errors: list[str] = []
    opening: tuple[str, int, int] | None = None
    for number, line in enumerate(text.splitlines(), 1):
        match = FENCE.match(line)
        if opening:
            if (match and match[1][0] == opening[0]
                    and len(match[1]) >= opening[1] and not match[2].strip()):
                opening = None
            lines.append("")
        elif match:
            opening = (match[1][0], len(match[1]), number)
            lines.append("")
        else:
            lines.append(line)
    if opening:
        errors.append(f"{opening[2]}: unclosed code fence")
    return lines, errors


def anchors(lines: list[str]) -> tuple[set[str], list[str]]:
    identifiers: set[str] = set()
    explicit: set[str] = set()
    used_slugs: set[str] = set()
    errors: list[str] = []
    for number, line in enumerate(lines, 1):
        for name in EXPLICIT_ID.findall(line):
            if name in explicit:
                errors.append(f"{number}: duplicate explicit anchor: {name}")
            explicit.add(name)
            identifiers.add(name)
        heading = HEADING.match(line)
        if heading:
            title = LINK.sub(lambda m: m[1], heading[1])
            title = re.sub(r"<[^>]*>", "", title)
            slug = re.sub(r"[^\w\s-]", "", title.lower())
            slug = re.sub(r"\s", "-", slug)
            unique, suffix = slug, 0
            while unique in used_slugs:
                suffix += 1
                unique = f"{slug}-{suffix}"
            used_slugs.add(unique)
            identifiers.add(unique)
    return identifiers, errors


def table_errors(lines: list[str]) -> list[str]:
    errors: list[str] = []
    block: list[tuple[int, str]] = []
    for number, line in enumerate([*lines, ""], 1):
        if line.startswith("|") and line.rstrip().endswith("|"):
            block.append((number, line.rstrip()))
        else:
            if block and (len(block) < 2 or not SEPARATOR.fullmatch(block[1][1])):
                errors.append(f"{block[0][0]}: GFM table lacks header separator")
            block.clear()
    return errors


def check(root: Path) -> tuple[int, int, list[str]]:
    root = root.resolve()
    paths = [
        root / "readme.md",
        root / "desktop/README.md",
        root / "desktop/构建与运行机制.md",
        root / "desktop/runtime/README.md",
        root / "examples/plugins/python-deepseek/README.md",
        root / "THIRD_PARTY_NOTICES.md",
        root / "plugins/webui/tests/frontend/README.md",
        *sorted((root / "docs").rglob("*.md")),
    ]
    problems: list[str] = []
    parsed: dict[Path, list[str]] = {}
    index: dict[Path, set[str]] = {}
    checked_links = 0
    for path in paths:
        label = path.relative_to(root)
        if not path.is_file():
            problems.append(f"{label}: required document missing")
            continue
        lines, errors = visible_lines(path.read_text(encoding="utf-8"))
        identifiers, id_errors = anchors(lines)
        parsed[path] = lines
        index[path] = identifiers
        problems.extend(f"{label}:{error}" for error in [*errors, *id_errors, *table_errors(lines)])

    for path, lines in parsed.items():
        for number, line in enumerate(lines, 1):
            # Inline code examples can contain literal Markdown link syntax.
            visible = re.sub(r"(`+).*?\1", "", line)
            for match in LINK.finditer(visible):
                raw = match[2] or match[3]
                url = urlsplit(raw)
                if url.scheme or url.netloc:
                    continue
                checked_links += 1
                target = (path.parent / unquote(url.path)).resolve() if url.path else path
                label = f"{path.relative_to(root)}:{number}"
                if not target.exists():
                    problems.append(f"{label}: missing local target: {raw}")
                    continue
                if url.fragment and target.is_file() and target.suffix.lower() == ".md":
                    if target not in index:
                        target_lines, _ = visible_lines(target.read_text(encoding="utf-8"))
                        index[target], _ = anchors(target_lines)
                    if unquote(url.fragment) not in index[target]:
                        problems.append(f"{label}: missing anchor: {raw}")
    return len(parsed), checked_links, problems


def main() -> int:
    count, links, problems = check(ROOT)
    print(f"checked {count} Markdown files, {links} local links (including fragments)")
    for problem in problems:
        print("FAIL", problem)
    if problems:
        print(f"{len(problems)} problem(s)")
        return 1
    print("document links, anchors, tables and fences: passed")
    return 0


if __name__ == "__main__":
    sys.exit(main())
