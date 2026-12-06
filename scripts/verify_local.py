#!/usr/bin/env python3
"""Run local verification without installing dependencies or contacting real providers.

All runs the standard profiles only. Select environment-specific plugin tests
by name so that missing dependencies fail only the profile that needs them.
"""

from __future__ import annotations

import argparse
import subprocess
import sys
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
STANDARD_PROFILES = ("fast", "unit", "browser", "optional")
PROFILES = (*STANDARD_PROFILES, "portable", "optional-docs", "optional-office")


def _cargo() -> list[str]:
    return ["cargo"]


def _python() -> list[str]:
    return [sys.executable, "-B"]


def _node_tests() -> list[str]:
    # Let Node expand the glob. Enumerating absolute paths exceeds Windows'
    # process command-line limit in deeper checkouts.
    return ["node", "--test", "plugins/webui/tests/frontend/*.test.mjs"]


def _browser_modules() -> list[str]:
    return [
        "scripts." + path.stem
        for path in sorted((ROOT / "scripts").glob("test_browser_smoke*.py"))
    ]


def profile_commands(profile: str, *, rust_ignored_only: bool = False) -> list[tuple[str, list[str]]]:
    """Return labelled argv lists for one profile without running anything."""
    cargo = _cargo()
    python = _python()
    if profile == "fast":
        return [
            ("fmt", [*cargo, "fmt", "--all", "--", "--check"]),
            (
                "clippy",
                [*cargo, "clippy", "--offline", "--locked", "--workspace", "--all-targets", "--", "-D", "warnings"],
            ),
            ("docs", [*python, str(ROOT / "scripts/check_docs.py")]),
        ]
    webui = [("webui frontend", _node_tests()),
             ("webui rendering", ["node", str(ROOT / "scripts/test_ui_rendering.js")])]
    deepseek = ("python deepseek plugin", [*python, str(ROOT / "plugins/python-deepseek/test_plugin.py")])
    if profile == "portable":
        return [
            ("docs", [*python, str(ROOT / "scripts/check_docs.py")]),
            *webui,
            ("python verification tools", [*python, "-m", "unittest", "scripts.test_verify_local",
                                          "scripts.test_measure_webui_assets", "scripts.test_plugin_boundaries"]),
            deepseek,
        ]
    if profile == "unit":
        return [
            (
                "rust all-targets",
                [*cargo, "test", "--offline", "--locked", "--workspace", "--all-targets", "--", "--test-threads=2"],
            ),
            *webui,
            ("python scripts", [*python, "-m", "unittest", "discover", "-s", "scripts", "-p", "test_*.py"]),
            deepseek,
        ]
    if profile == "browser":
        return [
            ("browser harness unit", [*python, "-m", "unittest", *_browser_modules()]),
        ]
    if profile == "optional":
        return [
            (
                "rust ignored only" if rust_ignored_only else "rust include-ignored",
                [
                    *cargo,
                    "test",
                    "--offline",
                    "--locked",
                    "--workspace",
                    "--all-targets",
                    "--",
                    "--ignored" if rust_ignored_only else "--include-ignored",
                    "--test-threads=2",
                ],
            ),
            ("pdf preview worker", [*python, str(ROOT / "plugins/python-pdf-preview/test_plugin.py")]),
        ]
    if profile == "optional-docs":
        return [("document plugin", [*python, str(ROOT / "plugins/python-documents/test_plugin.py")])]
    if profile == "optional-office":
        return [("office preview worker", [*python, str(ROOT / "plugins/python-office-preview/test_plugin.py")])]
    raise ValueError(f"unknown profile: {profile}")


def selected_profiles(requested: list[str]) -> list[str]:
    result = list(STANDARD_PROFILES) if "all" in requested else []
    for profile in requested:
        if profile == "all":
            continue
        if profile not in PROFILES:
            raise ValueError(f"unknown profile: {profile}")
        if profile not in result:
            result.append(profile)
    return result


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--profile",
        action="append",
        choices=(*PROFILES, "all"),
        default=None,
        help="profile to run; repeatable; portable runs on Linux and Windows; default fast",
    )
    parser.add_argument("--dry-run", action="store_true", help="print commands without running them")
    args = parser.parse_args(argv)
    try:
        profiles = selected_profiles(args.profile or ["fast"])
        unit_selected = "unit" in profiles
        if unit_selected and "browser" in profiles:
            # Unit's script discovery already includes the browser harness tests.
            profiles.remove("browser")
            print("[browser] covered by unit (Python script discovery); not run separately", flush=True)
        steps = [
            (profile, label, command)
            for profile in profiles
            for label, command in profile_commands(profile, rust_ignored_only=unit_selected)
        ]
    except ValueError as error:
        parser.error(str(error))

    failures = 0
    started = time.monotonic()
    for profile, label, command in steps:
        print(f"[{profile}] {label}: {' '.join(command)}", flush=True)
        if args.dry_run:
            continue
        try:
            exit_code = subprocess.run(command, cwd=ROOT, check=False).returncode
        except OSError as error:
            failures += 1
            print(f"[{profile}] {label}: FAILED to start ({error})", file=sys.stderr, flush=True)
            continue
        if exit_code:
            failures += 1
            print(f"[{profile}] {label}: FAILED ({exit_code})", file=sys.stderr, flush=True)
    elapsed = time.monotonic() - started
    if args.dry_run:
        print(f"dry run: {len(steps)} steps in {len(profiles)} profile(s); no command executed")
        return 0
    if failures:
        print(f"verification failed: {failures} of {len(steps)} steps failed in {elapsed:.1f}s", file=sys.stderr)
        return 1
    print(f"verification passed: {len(steps)} steps in {len(profiles)} profile(s) in {elapsed:.1f}s")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
