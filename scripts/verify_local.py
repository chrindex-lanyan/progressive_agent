#!/usr/bin/env python3
"""Run local verification without installing dependencies or contacting real providers.

All runs the standard profiles only. Select environment-specific plugin tests
by name so that missing dependencies fail only the profile that needs them.
"""

from __future__ import annotations

import argparse
import os
import platform
import subprocess
import sys
import time
from collections.abc import Mapping
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
STANDARD_PROFILES = ("fast", "unit", "browser", "optional")
PROFILES = (*STANDARD_PROFILES, "portable")


def _node_tests() -> list[str]:
    # Let Node expand the glob. Enumerating absolute paths exceeds Windows'
    # process command-line limit in deeper checkouts.
    return ["node", "--test", "plugins/webui/tests/frontend/*.test.mjs"]


def _host_os_and_machine() -> tuple[str, str]:
    if sys.platform == "win32":
        arch = (
            os.environ.get("PROCESSOR_ARCHITEW6432")
            or os.environ.get("PROCESSOR_ARCHITECTURE")
            or "AMD64"
        )
        return "windows", arch
    if sys.platform.startswith("linux") and hasattr(os, "uname"):
        return "linux", os.uname().machine
    return sys.platform, platform.machine()


def default_rust_target(
    *,
    system: str | None = None,
    machine: str | None = None,
    env: Mapping[str, str] | None = None,
) -> str | None:
    """Return the platform-specific Rust target triple for local verification."""
    env_map = os.environ if env is None else env
    override = env_map.get("CARGO_BUILD_TARGET", "").strip()
    if override:
        return override
    host_system, host_machine = _host_os_and_machine()
    sys_name = (host_system if system is None else system).lower()
    arch = (host_machine if machine is None else machine).lower()
    if sys_name == "linux":
        if arch in ("x86_64", "amd64", "x64"):
            return "x86_64-unknown-linux-musl"
        if arch in ("aarch64", "arm64"):
            return "aarch64-unknown-linux-musl"
    elif sys_name == "windows":
        if arch in ("x86_64", "amd64", "x64"):
            return "x86_64-pc-windows-msvc"
        if arch in ("aarch64", "arm64"):
            return "aarch64-pc-windows-msvc"
    return None


def _cargo_target_args(target: str | None) -> list[str]:
    return ["--target", target] if target else []


def profile_commands(
    profile: str,
    *,
    rust_ignored_only: bool = False,
    rust_target: str | None = None,
) -> list[tuple[str, list[str]]]:
    """Return labelled argv lists for one profile without running anything."""
    python = [sys.executable, "-B"]
    target_args = _cargo_target_args(default_rust_target() if rust_target is None else rust_target)
    if profile == "fast":
        return [
            ("fmt", ["cargo", "fmt", "--all", "--", "--check"]),
            (
                "clippy",
                [
                    "cargo",
                    "clippy",
                    "--offline",
                    "--locked",
                    *target_args,
                    "--workspace",
                    "--all-targets",
                    "--",
                    "-D",
                    "warnings",
                ],
            ),
            ("docs", [*python, str(ROOT / "scripts/check_docs.py")]),
        ]
    webui = [("webui frontend", _node_tests()),
             ("webui rendering", ["node", str(ROOT / "scripts/test_ui_rendering.js")])]
    deepseek = ("python deepseek example", [*python, str(ROOT / "examples/plugins/python-deepseek/test_plugin.py")])
    if profile == "portable":
        return [
            ("docs", [*python, str(ROOT / "scripts/check_docs.py")]),
            *webui,
            ("python verification tools", [*python, "-m", "unittest", "scripts.test_verify_local",
                                          "scripts.test_measure_webui_assets", "scripts.test_plugin_boundaries",
                                          "scripts.test_pack_release.PortablePackTests", "scripts.test_pack_windows",
                                          "scripts.test_pack_remote_linux",
                                          "scripts.test_reconcile_baseline_cost", "scripts.test_inspect_office"]),
            deepseek,
        ]
    if profile == "unit":
        return [
            (
                "rust all-targets",
                [
                    "cargo",
                    "test",
                    "--offline",
                    "--locked",
                    *target_args,
                    "--workspace",
                    "--all-targets",
                    "--",
                    "--test-threads=2",
                ],
            ),
            *webui,
            ("python scripts", [*python, "-m", "unittest", "discover", "-s", "scripts", "-p", "test_*.py"]),
            deepseek,
        ]
    if profile == "browser":
        return [
            ("browser harness unit", [*python, "-m", "unittest", "discover", "-s", "scripts", "-p", "test_browser_smoke*.py"]),
        ]
    if profile == "optional":
        return [
            (
                "rust ignored only" if rust_ignored_only else "rust include-ignored",
                [
                    "cargo",
                    "test",
                    "--offline",
                    "--locked",
                    *target_args,
                    "--workspace",
                    "--all-targets",
                    "--",
                    "--ignored" if rust_ignored_only else "--include-ignored",
                    "--test-threads=2",
                ],
            ),
        ]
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
