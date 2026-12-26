#!/usr/bin/env python3
"""Focused tests for the RC archive verifier and loopback protocol fixtures."""
from __future__ import annotations

import gzip
import hashlib
import http.client
import io
import json
import os
import secrets
import shutil
import signal
import stat
import subprocess
import sys
import tarfile
import tempfile
import threading
import tomllib
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest import mock
from urllib.parse import urlsplit

sys.path.insert(0, str(Path(__file__).resolve().parent))
import release_rc_acceptance as acceptance  # noqa: E402

HEAD = "a" * 40
NORMALIZED = "0.2.0-rc.1+daf03f7"
VERSION = "v" + NORMALIZED
ROOT = f"release-{VERSION}-progressive_agent"
TARGET = "x86_64-unknown-linux-musl"


def _base_files() -> dict[str, tuple[bytes, int]]:
    return {
        "progressive-agent": (b"#!/bin/sh\n", 0o755),
        "README.md": (b"# Progressive Agent RC\n\nSafe packaged documentation.\n", 0o644),
        "LICENSE": (b"MIT License\n", 0o644),
        "THIRD_PARTY_NOTICES.md": (b"Third-party notices.\n", 0o644),
        "config/default.toml": (b"[ingress]\nport = 8787\n", 0o644),
        "config/example.toml": (b"[ingress]\nport = 8787\n", 0o644),
        "Cargo.lock": (b"# lock\n", 0o644),
        "plugins/webui/webui": (b"#!/bin/sh\n", 0o755),
        "plugins/deepseek/pa-provider-deepseek": (b"#!/bin/sh\n", 0o755),
        "plugins/openai-oauth/pa-provider-openai-oauth": (b"#!/bin/sh\n", 0o755),
        "plugins/coding-plans/pa-provider-coding-plans": (b"#!/bin/sh\n", 0o755),
        "plugins/openai-oauth/plugin.json": (b'{"id":"openai-oauth","version":"0.2.0-rc.1+daf03f7"}\n', 0o644),
        "plugins/coding-plans/plugin.json": (b'{"id":"coding-plans","version":"0.2.0-rc.1+daf03f7"}\n', 0o644),
        "plugins/browser/pa-browser": (b"#!/bin/sh\n", 0o755),
        "plugins/browser/plugin.json": (b'{"id":"browser","version":"0.2.0-rc.1+daf03f7"}\n', 0o644),
        "plugins/deepseek/plugin.json": (b'{"id":"deepseek","version":"0.2.0-rc.1+daf03f7"}\n', 0o644),
        "plugins/ssh/pa-workspace-ssh": (b"#!/bin/sh\n", 0o755),
        "plugins/ssh/plugin.json": (b'{"id":"ssh","version":"0.2.0-rc.1+daf03f7"}\n', 0o644),
        "plugins/ssh/helpers/x86_64/pa-helper": (b"\x7fELF-x86_64-helper", 0o644),
        "plugins/ssh/helpers/aarch64/pa-helper": (b"\x7fELF-aarch64-helper", 0o644),
    }


def make_archive(path: Path, *, omit: set[str] | None = None,
                 overrides: dict[str, bytes] | None = None,
                 modes: dict[str, int] | None = None,
                 manifest_overrides: dict[str, object] | None = None,
                 extra: list[tuple[str, str, bytes | None, int]] | None = None,
                 archive_name: str | None = None) -> Path:
    if archive_name is None:
        # The real contract requires the input basename and MANIFEST archive to
        # agree. Most tests therefore materialize the canonical archive name;
        # only explicit mismatch tests opt out through archive_name.
        path = path.parent / (ROOT + "-" + TARGET + ".tar.gz")
    omit = set(omit or set())
    overrides = dict(overrides or {})
    modes = dict(modes or {})
    files = {name: value for name, value in _base_files().items() if name not in omit}
    for name, content in overrides.items():
        if name not in files:
            files[name] = (content, 0o644)
        else:
            files[name] = (content, files[name][1])
    manifest_files = []
    hashes = {}
    for name in sorted(files):
        body = files[name][0]
        digest = hashlib.sha256(body).hexdigest()
        hashes[name] = digest
        manifest_files.append({
            "path": name, "sha256": digest, "size": len(body),
            "mode": f"{modes.get(name, files[name][1]):04o}",
        })
    manifest = {
        "schema_version": 1,
        "debug": False,
        "product": "progressive_agent",
        "release_version": VERSION,
        "normalized_version": NORMALIZED,
        "version_source": "explicit_rc",
        "git_tag": None,
        "tag_commit": None,
        "head_commit": HEAD,
        "head_matches_tag": False,
        "dirty": False,
        "dirty_entry_count": 0,
        "exact_tag_source": False,
        "built_from_working_tree": True,
        "plat": "linux",
        "arch": "x86_64",
        "target": TARGET,
        "target_triple": TARGET,
        "host_triple": TARGET,
        "package_directory": ROOT,
        "archive": archive_name or path.name,
        "files": manifest_files,
        "file_sha256": hashes,
    }
    if manifest_overrides:
        manifest.update(manifest_overrides)
    manifest_bytes = (json.dumps(manifest, sort_keys=True, separators=(",", ":")) + "\n").encode()
    files["MANIFEST.json"] = (manifest_bytes, 0o644)
    sums = {name: hashlib.sha256(value[0]).hexdigest() for name, value in files.items()}
    files["SHA256SUMS"] = (
        ("\n".join(f"{sums[name]}  {name}" for name in sorted(files)) + "\n").encode(), 0o644
    )
    directories = {ROOT}
    for name in files:
        parent = Path(name).parent
        while str(parent) != ".":
            directories.add(ROOT + "/" + parent.as_posix())
            parent = parent.parent
    with tarfile.open(path, "w:gz") as archive:
        root_info = tarfile.TarInfo(ROOT)
        root_info.type = tarfile.DIRTYPE
        root_info.mode = 0o755
        archive.addfile(root_info)
        for directory in sorted(directories - {ROOT}):
            info = tarfile.TarInfo(directory)
            info.type = tarfile.DIRTYPE
            info.mode = 0o755
            archive.addfile(info)
        for name in sorted(files):
            body, default_mode = files[name]
            info = tarfile.TarInfo(ROOT + "/" + name)
            info.size = len(body)
            info.mode = modes.get(name, default_mode)
            archive.addfile(info, io.BytesIO(body))
        for raw_name, kind, body, mode in extra or []:
            info = tarfile.TarInfo(ROOT + "/" + raw_name)
            info.mode = mode
            if kind == "symlink":
                info.type = tarfile.SYMTYPE
                info.linkname = "../escape"
                archive.addfile(info)
            elif kind == "hardlink":
                info.type = tarfile.LNKTYPE
                info.linkname = "README.md"
                archive.addfile(info)
            elif kind == "traversal":
                archive.addfile(tarfile.TarInfo("../escape"))
            else:
                info.size = len(body or b"")
                archive.addfile(info, io.BytesIO(body or b""))
    return path




def refresh_manifest(root: Path) -> None:
    manifest = json.loads((root / "MANIFEST.json").read_text(encoding="utf-8"))
    manifest["package_directory"] = root.name
    manifest["archive"] = root.name + "-" + TARGET + ".tar.gz"
    files = {
        path.relative_to(root).as_posix(): path
        for path in root.rglob("*")
        if path.is_file() and path.name not in ("MANIFEST.json", "SHA256SUMS")
    }
    entries = []
    hashes = {}
    for rel, path in sorted(files.items()):
        digest = hashlib.sha256(path.read_bytes()).hexdigest()
        hashes[rel] = digest
        entries.append({
            "path": rel, "sha256": digest, "size": path.stat().st_size,
            "mode": f"{stat.S_IMODE(path.stat().st_mode):04o}",
        })
    manifest["files"] = entries
    manifest["file_sha256"] = hashes
    (root / "MANIFEST.json").write_text(json.dumps(manifest, sort_keys=True, separators=(",", ":")) + "\n",
                                        encoding="utf-8")
    sums = {**hashes, "MANIFEST.json": hashlib.sha256((root / "MANIFEST.json").read_bytes()).hexdigest()}
    (root / "SHA256SUMS").write_text(
        "\n".join(f"{digest}  {rel}" for rel, digest in sorted(sums.items())) + "\n",
        encoding="utf-8",
    )


@unittest.skipUnless(
    os.name == "posix",
    "Linux RC acceptance verifier requires POSIX file modes and archive permissions",
)
class ArchiveAcceptanceTests(unittest.TestCase):
    def setUp(self) -> None:
        self.temp = tempfile.TemporaryDirectory(prefix="rc-verify-test-")
        self.root = Path(self.temp.name)

    def tearDown(self) -> None:
        self.temp.cleanup()

    def _archive(self, name: str = "rc.tar.gz", **kwargs: object) -> Path:
        return make_archive(self.root / name, **kwargs)

    def _output(self, name: str = "out") -> Path:
        path = self.root / name
        path.mkdir(mode=0o700)
        return path

    def test_valid_archive_verifies_and_extracts(self) -> None:
        archive = self._archive()
        output = self._output()
        details = acceptance.verify_archive(archive, output, HEAD, NORMALIZED)
        self.assertEqual(details["normalized_version"], NORMALIZED)
        self.assertEqual(details["manifest"]["version_source"], "explicit_rc")
        self.assertGreater(details["archive_member_count"], 0)
        self.assertGreater(details["archive_declared_bytes"], 0)
        self.assertTrue((output / ROOT / "progressive-agent").is_file())
        self.assertEqual(stat.S_IMODE((output / ROOT / "progressive-agent").stat().st_mode), 0o755)
        self.assertEqual(stat.S_IMODE((output / ROOT / "README.md").stat().st_mode), 0o644)
        for expected, error in [
            ("0.2.0-rc.1+other", "release version does not match"),
            ("v0.2.0+build", "non-stable semver RC"),
            ("v0.2.0-rc..1", "non-stable semver RC"),
        ]:
            with self.subTest(expected=expected), self.assertRaisesRegex(acceptance.AcceptanceError, error):
                acceptance.validate_package(output / ROOT, HEAD, expected)

    def test_archive_member_and_declared_size_bounds(self) -> None:
        too_many = [tarfile.TarInfo("x") for _ in range(acceptance.MAX_ARCHIVE_MEMBERS + 1)]
        with self.assertRaisesRegex(acceptance.AcceptanceError, "too many members"):
            acceptance._check_archive_bounds(too_many)
        huge = tarfile.TarInfo("huge")
        huge.size = acceptance.MAX_ARCHIVE_UNPACKED_BYTES + 1
        with self.assertRaisesRegex(acceptance.AcceptanceError, "unpacked size"):
            acceptance._check_archive_bounds([huge])

    def test_declared_size_limit_fails_while_streaming(self) -> None:
        path = self.root / "huge.tar.gz"
        info = tarfile.TarInfo("huge.bin")
        info.size = acceptance.MAX_ARCHIVE_UNPACKED_BYTES + 1
        info.type = tarfile.REGTYPE
        with gzip.open(path, "wb") as handle:
            handle.write(info.tobuf(format=tarfile.USTAR_FORMAT))
            handle.write(bytes(1024))
        with self.assertRaisesRegex(acceptance.AcceptanceError, "unpacked size"):
            acceptance.inspect_archive(path)

    def test_member_limit_fails_while_streaming(self) -> None:
        extras = [(f"junk/{index}.txt", "file", b"", 0o644)
                  for index in range(acceptance.MAX_ARCHIVE_MEMBERS)]
        archive = make_archive(self.root / "many.tar.gz", extra=extras)
        with self.assertRaisesRegex(acceptance.AcceptanceError, "too many members"):
            acceptance.inspect_archive(archive)

    def test_linux_musl_alias_is_accepted_with_exact_target(self) -> None:
        archive = make_archive(self.root / f"{ROOT}-{TARGET}.tar.gz",
                               manifest_overrides={"plat": "linux-musl"})
        details = acceptance.verify_archive(archive, self._output(), HEAD, VERSION)
        self.assertEqual(details["target"], TARGET)
        self.assertEqual(details["manifest"]["plat"], "linux-musl")

    def test_output_must_be_new_and_empty(self) -> None:
        archive = self._archive()
        output = self._output()
        (output / "existing").write_text("x", encoding="utf-8")
        with self.assertRaises(acceptance.AcceptanceError):
            acceptance.verify_archive(archive, output, HEAD, VERSION)

    def test_symlink_is_rejected_before_extraction(self) -> None:
        archive = make_archive(self.root / "link.tar.gz", extra=[("escape", "symlink", None, 0o777)])
        output = self._output()
        with self.assertRaisesRegex(acceptance.AcceptanceError, "link entry"):
            acceptance.verify_archive(archive, output, HEAD, VERSION)
        self.assertFalse(any(output.iterdir()))

    def test_hardlink_is_rejected(self) -> None:
        archive = make_archive(self.root / "hard.tar.gz", extra=[("copy", "hardlink", None, 0o644)])
        with self.assertRaisesRegex(acceptance.AcceptanceError, "link entry"):
            acceptance.verify_archive(archive, self._output(), HEAD, VERSION)

    def test_path_traversal_is_rejected(self) -> None:
        archive = make_archive(self.root / "traversal.tar.gz", extra=[("x", "traversal", None, 0o644)])
        with self.assertRaises(acceptance.AcceptanceError):
            acceptance.verify_archive(archive, self._output(), HEAD, VERSION)

    def test_webui_is_the_only_required_preset_ui(self) -> None:
        self.assertIn("config/default.toml", acceptance.REQUIRED_FILES)
        self.assertIn("plugins/webui/webui", acceptance.REQUIRED_FILES)
        self.assertIn("plugins/webui/webui", acceptance.EXECUTABLE_FILES)
        self.assertNotIn("plugins/debug-ui/debug-ui", acceptance.REQUIRED_FILES)
        self.assertNotIn("plugins/debug-ui/debug-ui", acceptance.EXECUTABLE_FILES)
        archive = self._archive("webui-only.tar.gz")
        details = acceptance.verify_archive(archive, self._output(), HEAD, VERSION)
        self.assertTrue((details["package_root"] / "plugins/webui/webui").is_file())

    def test_missing_required_file_is_rejected(self) -> None:
        for rel in (
            "plugins/webui/webui",
            "config/default.toml",
            "plugins/deepseek/pa-provider-deepseek",
            "plugins/deepseek/plugin.json",
            "plugins/openai-oauth/pa-provider-openai-oauth",
            "plugins/coding-plans/pa-provider-coding-plans",
            "plugins/openai-oauth/plugin.json",
            "plugins/coding-plans/plugin.json",
            "plugins/browser/pa-browser",
            "plugins/browser/plugin.json",
            "plugins/ssh/pa-workspace-ssh",
            "plugins/ssh/plugin.json",
            "plugins/ssh/helpers/x86_64/pa-helper",
            "plugins/ssh/helpers/aarch64/pa-helper",
        ):
            with self.subTest(rel=rel):
                archive = make_archive(self.root / ("missing-" + rel.replace("/", "-") + ".tar.gz"),
                                       omit={rel})
                with self.assertRaisesRegex(acceptance.AcceptanceError, "required package file"):
                    acceptance.verify_archive(archive, self._output(rel.replace("/", "-")), HEAD, VERSION)

    def test_retired_python_plugins_are_not_required(self) -> None:
        for rel in (
            "plugins/python-documents/run.py",
            "plugins/python-documents/requirements.txt",
            "scripts/setup_documents.py",
            "plugins/python-pdf-preview/run.py",
        ):
            self.assertNotIn(rel, acceptance.REQUIRED_FILES)

    def test_wrong_package_root_is_rejected_even_with_matching_manifest(self) -> None:
        archive = self._archive()
        output = self._output()
        details = acceptance.verify_archive(archive, output, HEAD, VERSION)
        package = details["package_root"]
        wrong = package.with_name(ROOT + "-other")
        package.rename(wrong)
        refresh_manifest(wrong)
        with self.assertRaisesRegex(acceptance.AcceptanceError, "package root"):
            acceptance.validate_package(wrong, HEAD, VERSION)

    def test_wrong_executable_mode_is_rejected(self) -> None:
        for rel in (
            "progressive-agent",
            "plugins/webui/webui",
            "plugins/deepseek/pa-provider-deepseek",
            "plugins/openai-oauth/pa-provider-openai-oauth",
            "plugins/coding-plans/pa-provider-coding-plans",
            "plugins/browser/pa-browser",
            "plugins/ssh/pa-workspace-ssh",
        ):
            with self.subTest(rel=rel):
                tag = rel.replace("/", "-")
                archive = make_archive(
                    self.root / f"mode-{tag}.tar.gz",
                    modes={rel: 0o644},
                )
                with self.assertRaisesRegex(acceptance.AcceptanceError, "mode is not 0755"):
                    acceptance.verify_archive(
                        archive, self._output(f"mode-{tag}"), HEAD, VERSION
                    )

    def test_manifest_target_must_be_exact_x86_64_musl(self) -> None:
        archive = make_archive(self.root / "aarch64.tar.gz",
                               manifest_overrides={"target": "aarch64-unknown-linux-musl",
                                                   "target_triple": "aarch64-unknown-linux-musl"})
        with self.assertRaisesRegex(acceptance.AcceptanceError, "exactly"):
            acceptance.verify_archive(archive, self._output(), HEAD, VERSION)

    def test_gnu_archive_requires_explicit_target_and_matching_target_fields(self) -> None:
        target = "x86_64-unknown-linux-gnu"
        basename = ROOT + "-" + target + ".tar.gz"
        fields = {"plat": "linux-gnu", "target": target, "target_triple": target}
        archive = make_archive(self.root / basename, archive_name=basename, manifest_overrides=fields)
        with self.assertRaisesRegex(acceptance.AcceptanceError, "exactly .*musl"):
            acceptance.verify_archive(archive, self._output("default-musl"), HEAD, VERSION)
        details = acceptance.verify_archive(archive, self._output("gnu"), HEAD, VERSION, expected_target=target)
        self.assertEqual(details["target"], target)
        for index, patch in enumerate(({"plat": "linux-musl"}, {"target_triple": TARGET}, {"arch": "aarch64"})):
            with self.subTest(patch=patch):
                archive = make_archive(self.root / basename, archive_name=basename,
                                       manifest_overrides={**fields, **patch})
                with self.assertRaisesRegex(acceptance.AcceptanceError, "target"):
                    acceptance.verify_archive(archive, self._output(f"mismatch-{index}"), HEAD, VERSION,
                                              expected_target=target)
        output = self._output("unsupported")
        with self.assertRaises(acceptance.AcceptanceError):
            acceptance.verify_archive(archive, output, HEAD, VERSION, expected_target="aarch64-unknown-linux-gnu")
        self.assertFalse(any(output.iterdir()))

    def test_archive_basename_must_match_manifest(self) -> None:
        canonical = ROOT + "-" + TARGET + ".tar.gz"
        archive = make_archive(self.root / "renamed.tar.gz", archive_name=canonical)
        with self.assertRaisesRegex(acceptance.AcceptanceError, "basename"):
            acceptance.verify_archive(archive, self._output(), HEAD, VERSION)

    def test_streaming_archive_checks_do_not_call_getmembers(self) -> None:
        archive = self._archive()
        original = tarfile.TarFile.getmembers
        def forbidden(_self: tarfile.TarFile) -> list[tarfile.TarInfo]:
            raise AssertionError("getmembers must not be used")
        tarfile.TarFile.getmembers = forbidden
        try:
            handle, _members, _root, stats = acceptance.inspect_archive(archive)
            handle.close()
        finally:
            tarfile.TarFile.getmembers = original
        self.assertGreater(stats[0], 0)

    def test_binary_secret_is_scanned(self) -> None:
        archive = make_archive(self.root / "binary-secret.tar.gz",
                               overrides={"assets/blob.bin": b"sk-" + b"a" * 40 + bytes([10])})
        with self.assertRaisesRegex(acceptance.AcceptanceError, "secret-like"):
            acceptance.verify_archive(archive, self._output(), HEAD, VERSION)

    def test_openssh_format_constant_is_distinct_from_a_key_header(self) -> None:
        marker = b"-----BEGIN OPENSSH PRIVATE KEY-----"
        acceptance._scan_bytes("parser", marker + b"-----BEGIN PUBLIC KEY-----")
        for separator in (b"\n", b"\r\n", b"\\n", b"\\r\\n", b""):
            with self.subTest(separator=separator), self.assertRaisesRegex(
                acceptance.AcceptanceError, "secret-like",
            ):
                acceptance._scan_bytes("fixture", marker + separator + b"b3BlbnNzaC1rZXktdjE")

    def test_large_secret_is_scanned(self) -> None:
        body = b"x" * (17 * 1024 * 1024) + bytes([10]) + b"PA_PROVIDER_API_KEY=sk-" + b"b" * 40 + bytes([10])
        archive = make_archive(self.root / "large-secret.tar.gz",
                               overrides={"assets/large.bin": body})
        with self.assertRaisesRegex(acceptance.AcceptanceError, "secret-like"):
            acceptance.verify_archive(archive, self._output(), HEAD, VERSION)

    def test_manifest_provenance_mismatch_is_rejected(self) -> None:
        archive = make_archive(self.root / "provenance.tar.gz",
                               manifest_overrides={"version_source": "git_tag"})
        with self.assertRaisesRegex(acceptance.AcceptanceError, "version_source"):
            acceptance.verify_archive(archive, self._output(), HEAD, VERSION)

    def test_checksum_mismatch_is_rejected_after_extraction(self) -> None:
        archive = self._archive()
        output = self._output()
        details = acceptance.verify_archive(archive, output, HEAD, VERSION)
        target = details["package_root"] / "README.md"
        target.write_text("tampered\n", encoding="utf-8")
        with self.assertRaises(acceptance.AcceptanceError):
            acceptance.validate_package(details["package_root"], HEAD, VERSION)

    def test_secret_like_content_is_rejected(self) -> None:
        archive = make_archive(self.root / "secret.tar.gz",
                               overrides={"README.md": b"PA_PROVIDER_API_KEY=sk-live-0123456789abcdef\n"})
        with self.assertRaisesRegex(acceptance.AcceptanceError, "secret-like"):
            acceptance.verify_archive(archive, self._output(), HEAD, VERSION)

    def test_private_key_file_is_rejected_by_path(self) -> None:
        archive = make_archive(self.root / "key.tar.gz", overrides={"id_ed25519": b"not used\n"})
        with self.assertRaises(acceptance.AcceptanceError):
            acceptance.verify_archive(archive, self._output(), HEAD, VERSION)

    def test_failed_acceptance_writes_failure_report(self) -> None:
        archive = make_archive(self.root / "bad.tar.gz", omit={"MANIFEST.json"})
        output = self._output()
        code, report = acceptance.run_acceptance(archive, output, HEAD, VERSION, token="fake-token-for-test")
        self.assertEqual(code, 1)
        self.assertEqual(report["status"], "failed")
        self.assertEqual(report["browser"], "delegated_to_lead")
        saved = json.loads((output / "acceptance-report.json").read_text(encoding="utf-8"))
        self.assertEqual(saved["status"], "failed")
        self.assertIn("failure", saved)
        self.assertNotIn("fake-token-for-test", json.dumps(saved))

    def test_config_is_private_and_does_not_override_ingress(self) -> None:
        runtime = self.root / "runtime"
        runtime.mkdir()
        config, dirs = acceptance.write_acceptance_config(runtime, "fake-token-for-test")
        self.assertEqual(stat.S_IMODE(config.stat().st_mode), 0o600)
        for path in dirs.values():
            self.assertEqual(stat.S_IMODE(path.stat().st_mode), 0o700, path)
        text = config.read_text(encoding="utf-8")
        self.assertNotIn("ai_approval", tomllib.loads(text)["runtime"])
        self.assertNotIn("command =", text)
        self.assertNotIn("fake-token-for-test", text)
        env = acceptance.acceptance_env(dirs, "fake-token-for-test")
        self.assertEqual(env["PA_DEBUG_UI_TOKEN"], "fake-token-for-test")
        self.assertNotIn("PA_PROVIDER_API_KEY", env)
        self.assertNotIn("PA_INGRESS_CONFIG_JSON", env)
        self.assertEqual(stat.S_IMODE((dirs["workspace"] / "doc.txt").stat().st_mode), 0o600)


    def test_read_only_fixture_fails_without_adjudicating_unexpected_approval(self) -> None:
        rpc = mock.Mock()
        rpc.rpc.return_value = {"pending_approval_id": "unexpected"}
        with self.assertRaisesRegex(acceptance.AcceptanceError, "unexpectedly requested tool approval"):
            acceptance.wait_turn(rpc, "fixture-session", "marker")
        rpc.rpc.assert_called_once_with("session.state", {"session_id": "fixture-session"})


class FixtureProtocolTests(unittest.TestCase):
    def _request(self, fixture: acceptance.LoopbackProvider, method: str, path: str,
                 body: object | None = None, auth: str | None = None) -> tuple[int, bytes]:
        parsed = urlsplit(fixture.base_url)
        connection = http.client.HTTPConnection(parsed.hostname, parsed.port, timeout=5)
        headers = {"Accept": "application/json"}
        raw = None
        if body is not None:
            raw = json.dumps(body).encode()
            headers["Content-Type"] = "application/json"
        if auth is not None:
            headers["Authorization"] = "Bearer " + auth
        try:
            connection.request(method, path, body=raw, headers=headers)
            response = connection.getresponse()
            return response.status, response.read()
        finally:
            connection.close()

    def _anthropic_request(self, fixture: acceptance.LoopbackProvider, method: str, path: str,
                            body: object | None = None, auth: str | None = None) -> tuple[int, bytes]:
        parsed = urlsplit(fixture.base_url)
        connection = http.client.HTTPConnection(parsed.hostname, parsed.port, timeout=5)
        headers = {"Accept": "application/json", "anthropic-version": acceptance.ANTHROPIC_VERSION}
        raw = None
        if body is not None:
            raw = json.dumps(body).encode()
            headers["Content-Type"] = "application/json"
        if auth is not None:
            headers["x-api-key"] = auth
        try:
            connection.request(method, path, body=raw, headers=headers)
            response = connection.getresponse()
            return response.status, response.read()
        finally:
            connection.close()

    def test_all_profiles_management_get_and_strict_auth(self) -> None:
        for profile in acceptance.PROFILE_TAGS:
            with self.subTest(profile=profile):
                fixture = acceptance.LoopbackProvider(profile).start()
                try:
                    if profile == "anthropic_messages":
                        status, body = self._anthropic_request(fixture, "GET", "/v1/models", auth=fixture.key)
                    else:
                        status, body = self._request(fixture, "GET", "/v1/models", auth=fixture.key)
                    self.assertEqual(status, 200)
                    payload = json.loads(body)
                    self.assertTrue(payload.get("data"))
                    self.assertEqual(fixture.counts()["management_gets"], 1)
                    self.assertEqual(fixture.counts()["inference_posts"], 0)
                    if profile == "anthropic_messages":
                        status, _ = self._anthropic_request(fixture, "GET", "/v1/models", auth="wrong")
                    else:
                        status, _ = self._request(fixture, "GET", "/v1/models", auth="wrong")
                    self.assertEqual(status, 401)
                    self.assertEqual(fixture.counts()["auth_failures"], 1)
                    self.assertEqual(fixture.counts()["management_gets"], 1)
                finally:
                    fixture.stop()

    def test_all_profiles_text_turn_uses_expected_sse_shape(self) -> None:
        paths = {
            "open_ai": "/v1/chat/completions",
            "deep_seek": "/v1/chat/completions",
            "open_ai_responses": "/v1/responses",
            "anthropic_messages": "/v1/messages",
        }
        for profile, path in paths.items():
            with self.subTest(profile=profile):
                fixture = acceptance.LoopbackProvider(profile).start()
                try:
                    body = {"messages": [{"role": "user", "content": "RC_TEXT_" + acceptance.PROFILE_TAGS[profile]}]}
                    if profile == "anthropic_messages":
                        status, raw = self._anthropic_request(fixture, "POST", path, body=body, auth=fixture.key)
                        text = raw.decode()
                        self.assertIn("message_start", text)
                        self.assertIn("message_stop", text)
                    elif profile == "open_ai_responses":
                        status, raw = self._request(fixture, "POST", path, body=body, auth=fixture.key)
                        text = raw.decode()
                        self.assertIn("response.completed", text)
                        self.assertIn("RC_TEXT_OK_OPEN_AI_RESPONSES", text)
                    else:
                        status, raw = self._request(fixture, "POST", path, body=body, auth=fixture.key)
                        text = raw.decode()
                        self.assertIn("data: [DONE]", text)
                        self.assertIn("RC_TEXT_OK_" + acceptance.PROFILE_TAGS[profile], text)
                    self.assertEqual(status, 200)
                    self.assertEqual(fixture.counts()["inference_posts"], 1)
                    self.assertEqual(fixture.counts()["management_gets"], 0)
                    self.assertEqual(fixture.counts()["text_turns"], 1)
                finally:
                    fixture.stop()

    def test_all_profiles_tool_turn_and_result_roundtrip(self) -> None:
        paths = {
            "open_ai": "/v1/chat/completions",
            "deep_seek": "/v1/chat/completions",
            "open_ai_responses": "/v1/responses",
            "anthropic_messages": "/v1/messages",
        }
        for profile, path in paths.items():
            with self.subTest(profile=profile):
                fixture = acceptance.LoopbackProvider(profile).start()
                try:
                    tag = acceptance.PROFILE_TAGS[profile]
                    first = {"messages": [{"role": "user", "content": "RC_TOOL_" + tag}]}
                    if profile == "anthropic_messages":
                        status, raw = self._anthropic_request(fixture, "POST", path, body=first, auth=fixture.key)
                        self.assertIn(b"tool_use", raw)
                        second = {"messages": [
                            {"role": "assistant", "content": [{"type": "tool_use", "id": "toolu_read",
                                                               "name": "file_read", "input": {"path": "doc.txt"}}]},
                            {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "toolu_read",
                                                          "content": "before"}]},
                        ]}
                        status, raw = self._anthropic_request(fixture, "POST", path, body=second, auth=fixture.key)
                    elif profile == "open_ai_responses":
                        status, raw = self._request(fixture, "POST", path, body=first, auth=fixture.key)
                        self.assertIn(b"function_call", raw)
                        second = {"input": [
                            {"type": "function_call", "call_id": "call_read", "name": "file_read",
                             "arguments": "{\"path\":\"doc.txt\"}"},
                            {"type": "function_call_output", "call_id": "call_read", "output": "before"},
                        ]}
                        status, raw = self._request(fixture, "POST", path, body=second, auth=fixture.key)
                    else:
                        status, raw = self._request(fixture, "POST", path, body=first, auth=fixture.key)
                        self.assertIn(b"tool_calls", raw)
                        second = {"messages": [
                            {"role": "user", "content": "RC_TOOL_" + tag},
                            {"role": "assistant", "content": None, "tool_calls": [
                                {"id": "call_read", "type": "function",
                                 "function": {"name": "file_read", "arguments": "{\"path\":\"doc.txt\"}"}}
                            ]},
                            {"role": "tool", "tool_call_id": "call_read", "content": "before"},
                        ]}
                        status, raw = self._request(fixture, "POST", path, body=second, auth=fixture.key)
                    self.assertEqual(status, 200)
                    self.assertIn(b"RC_TOOL_OK_" + tag.encode(), raw)
                    counts = fixture.counts()
                    self.assertEqual(counts["inference_posts"], 2)
                    self.assertEqual(counts["tool_turns"], 1)
                    self.assertEqual(counts["tool_result_posts"], 1)
                    self.assertEqual(counts["management_gets"], 0)
                finally:
                    fixture.stop()

    def test_unexpected_path_is_rejected(self) -> None:
        fixture = acceptance.LoopbackProvider("open_ai").start()
        try:
            status, _ = self._request(fixture, "GET", "/v1/unknown", auth=fixture.key)
            self.assertEqual(status, 404)
            self.assertEqual(fixture.counts()["unexpected"], 1)
            with self.assertRaises(acceptance.AcceptanceError):
                fixture.assert_strict()
        finally:
            fixture.stop()


class FakeWaitProcess:
    def __init__(self, error: Exception | None = None) -> None:
        self.error = error
        self.waited = False
        self.stdout = None

    def wait(self, timeout: float | None = None) -> int:
        self.waited = True
        if self.error is not None:
            raise self.error
        return 0


class FakeReader:
    def __init__(self, alive: bool = False, error: Exception | None = None) -> None:
        self.alive = alive
        self.error = error
        self.joined = 0

    def join(self, timeout: float | None = None) -> None:
        self.joined += 1

    def is_alive(self) -> bool:
        return self.alive


class FakePipe:
    def __init__(self) -> None:
        self.closed = False

    def close(self) -> None:
        self.closed = True


def fake_core(*, members: dict[int, str] | None = None,
              wait_error: Exception | None = None,
              reader_alive: bool = False,
              reader_error: Exception | None = None,
              signal_error: Exception | None = None,
              group_error: Exception | None = None) -> acceptance.CoreProcess:
    core = object.__new__(acceptance.CoreProcess)
    core.pid = 4242
    core._stopped = False
    core.reader_error = reader_error
    core.term_timeout = 0
    core.kill_timeout = 0
    core.poll_interval = 0
    core.reader_timeout = 0
    core.process = FakeWaitProcess(wait_error)
    core.reader = FakeReader(reader_alive)
    state = {"members": members or {}, "group_calls": 0}
    core.signals = []
    def group(_pgid: int) -> dict[int, str]:
        state["group_calls"] += 1
        if group_error is not None and state["group_calls"] == 1:
            raise group_error
        return dict(state["members"])
    core._group_members = group
    def signal(_sig: int) -> None:
        core.signals.append(_sig)
        if signal_error is not None:
            raise signal_error
    core._signal_group = signal
    return core


class FakeFixture:
    instances: list["FakeFixture"] = []
    fail_stop = False
    key_value = "fixture-" + "e" * 32

    def __init__(self, profile: str) -> None:
        self.state = SimpleNamespace(profile=profile)
        self.key = self.key_value
        self.stop_calls = 0
        self.started = False
        FakeFixture.instances.append(self)

    def start(self) -> "FakeFixture":
        self.started = True
        return self

    def stop(self) -> None:
        self.stop_calls += 1
        if self.fail_stop:
            raise acceptance.AcceptanceError("fixture cleanup failed " + self.key)

    def counts(self) -> dict[str, int]:
        return {}

    def assert_strict(self) -> None:
        return


class FakeCore:
    instances: list["FakeCore"] = []
    stop_error: Exception | None = None
    startup_error: Exception | None = acceptance.AcceptanceError("startup failure")

    def __init__(self, *_args: object, **_kwargs: object) -> None:
        self.pid = 999
        self.endpoint = None
        self.lines: list[str] = []
        self.lock = threading.Lock()
        self.stop_calls = 0
        FakeCore.instances.append(self)

    def wait_ready(self, _timeout: float) -> object:
        if self.startup_error is not None:
            raise self.startup_error
        return object()

    def stop(self) -> None:
        self.stop_calls += 1
        if self.stop_error is not None:
            raise self.stop_error


class CleanupFailureTests(unittest.TestCase):
    def test_process_group_ignores_name_encoding_and_departed_processes(self) -> None:
        with mock.patch.object(os, "listdir", return_value=["41", "42"]), mock.patch.object(
            Path, "read_bytes", side_effect=[ProcessLookupError(), b"42 (task)\xff) S 1 42 42 0"]
        ):
            self.assertEqual(acceptance.CoreProcess._group_members(42), {42: "S"})

    def setUp(self) -> None:
        self.root = Path(tempfile.mkdtemp(prefix="cleanup-root-"))
        self.addCleanup(lambda: shutil.rmtree(self.root, ignore_errors=True))

    def _runtime_temp(self) -> tuple[Path, Path]:
        output = Path(tempfile.mkdtemp(prefix="runtime-out-"))
        package = Path(tempfile.mkdtemp(prefix="runtime-pkg-"))
        os.chmod(output, 0o700)
        self.addCleanup(lambda: shutil.rmtree(output, ignore_errors=True))
        self.addCleanup(lambda: shutil.rmtree(package, ignore_errors=True))
        return output, package

    def test_run_runtime_startup_failure_stops_all_fixtures(self) -> None:
        output, package = self._runtime_temp()
        FakeFixture.instances.clear(); FakeFixture.fail_stop = False
        FakeCore.instances.clear(); FakeCore.stop_error = None
        FakeCore.startup_error = acceptance.AcceptanceError("startup failure")
        with mock.patch.object(acceptance, "LoopbackProvider", FakeFixture), \
             mock.patch.object(acceptance, "CoreProcess", FakeCore):
            with self.assertRaisesRegex(acceptance.AcceptanceError, "startup failure"):
                acceptance._run_runtime(package, output, {}, "rc-fake-test-token-abc")
        self.assertEqual(len(FakeFixture.instances), 4)
        self.assertTrue(all(item.stop_calls == 1 for item in FakeFixture.instances))
        self.assertEqual(FakeCore.instances[0].stop_calls, 1)

    def test_run_runtime_cleanup_failure_is_failed_and_redacted(self) -> None:
        output, package = self._runtime_temp()
        FakeFixture.instances.clear(); FakeFixture.fail_stop = True
        FakeCore.instances.clear()
        FakeCore.startup_error = acceptance.AcceptanceError("startup failure")
        FakeCore.stop_error = acceptance.AcceptanceError("core cleanup failed " + FakeFixture.key_value)
        try:
            with mock.patch.object(acceptance, "LoopbackProvider", FakeFixture), \
                 mock.patch.object(acceptance, "CoreProcess", FakeCore):
                with self.assertRaises(acceptance.AcceptanceError) as caught:
                    acceptance._run_runtime(package, output, {}, "rc-fake-test-token-abc")
        finally:
            FakeCore.stop_error = None
        message = str(caught.exception)
        self.assertIn("cleanup", message)
        self.assertNotIn(FakeFixture.key_value, message)
        self.assertEqual(len(FakeFixture.instances), 4)
        self.assertTrue(all(item.stop_calls == 1 for item in FakeFixture.instances))
        self.assertEqual(FakeCore.instances[0].stop_calls, 1)

    @unittest.skipUnless(os.name == "posix", "requires POSIX 0700 output permissions")
    def test_run_acceptance_failure_redacts_fixture_key(self) -> None:
        output = Path(tempfile.mkdtemp(prefix="accept-fail-"))
        self.addCleanup(lambda: shutil.rmtree(output, ignore_errors=True))
        details = {
            "archive_sha256": "0" * 64,
            "package_root": self.root / "pkg",
            "release_version": VERSION,
            "normalized_version": NORMALIZED,
            "target": TARGET,
            "files": [],
            "directories": [],
            "archive_member_count": 0,
            "archive_declared_bytes": 0,
            "secret_scanned_files": 0,
            "manifest": {"version_source": "explicit_rc", "head_commit": HEAD, "dirty": False},
        }
        key = "fixture-" + "f" * 32
        with mock.patch.object(acceptance, "verify_archive", return_value=details), \
             mock.patch.object(acceptance, "_run_runtime",
                               side_effect=acceptance.AcceptanceError("cleanup failed " + key)):
            code, report = acceptance.run_acceptance(
                self.root / "unused.tar.gz", output, HEAD, VERSION, token="test-token")
        self.assertEqual(code, 1)
        self.assertEqual(report["status"], "failed")
        self.assertNotIn(key, json.dumps(report))
        saved = json.loads((output / "acceptance-report.json").read_text(encoding="utf-8"))
        self.assertNotIn(key, json.dumps(saved))
        self.assertEqual(saved["status"], "failed")

    @unittest.skipUnless(os.name == "posix", "requires POSIX 0700 output permissions")
    def test_run_acceptance_rejects_runtime_cleanup_failed_report(self) -> None:
        output = Path(tempfile.mkdtemp(prefix="accept-cleanup-"))
        self.addCleanup(lambda: shutil.rmtree(output, ignore_errors=True))
        details = {
            "archive_sha256": "0" * 64,
            "package_root": self.root / "pkg",
            "release_version": VERSION,
            "normalized_version": NORMALIZED,
            "target": TARGET,
            "files": [],
            "directories": [],
            "archive_member_count": 0,
            "archive_declared_bytes": 0,
            "secret_scanned_files": 0,
            "manifest": {"version_source": "explicit_rc", "head_commit": HEAD, "dirty": False},
        }
        runtime = {"status": "failed", "cleanup_errors": ["fixture cleanup failed fixture-" + "a" * 32]}
        with mock.patch.object(acceptance, "verify_archive", return_value=details), \
             mock.patch.object(acceptance, "_run_runtime", return_value=runtime):
            code, report = acceptance.run_acceptance(
                self.root / "unused.tar.gz", output, HEAD, VERSION, token="test-token")
        self.assertEqual(code, 1)
        self.assertEqual(report["status"], "failed")
        self.assertEqual(report["runtime"]["status"], "failed")

    def test_core_stop_requires_group_wide_disappearance(self) -> None:
        core = fake_core(members={4242: "S"})
        with self.assertRaisesRegex(acceptance.AcceptanceError, "still alive"):
            core.stop()

    def test_core_stop_permission_failure_is_not_suppressed(self) -> None:
        core = fake_core(members={4242: "S"},
                         signal_error=acceptance.AcceptanceError("permission denied"))
        with self.assertRaisesRegex(acceptance.AcceptanceError, "permission"):
            core.stop()

    def test_core_stop_requires_reader_exit(self) -> None:
        core = fake_core(reader_alive=True)
        with self.assertRaisesRegex(acceptance.AcceptanceError, "reader"):
            core.stop()

    def test_core_stop_reports_reader_error(self) -> None:
        core = fake_core(reader_error=OSError("broken"))
        with self.assertRaisesRegex(acceptance.AcceptanceError, "reader"):
            core.stop()

    @unittest.skipUnless(hasattr(signal, "SIGKILL"), "requires POSIX SIGKILL")
    def test_reader_error_still_signals_waits_joins_and_closes(self) -> None:
        core = fake_core(members={4242: "S"}, reader_error=OSError("broken"))
        pipe = FakePipe()
        core.process.stdout = pipe
        with self.assertRaisesRegex(acceptance.AcceptanceError, "reader"):
            core.stop()
        self.assertEqual(core.signals, [signal.SIGTERM, signal.SIGKILL])
        self.assertTrue(core.process.waited)
        self.assertEqual(core.reader.joined, 1)
        self.assertTrue(pipe.closed)

    @unittest.skipUnless(hasattr(signal, "SIGKILL"), "requires POSIX SIGKILL")
    def test_group_precheck_error_still_attempts_both_signals_and_cleanup(self) -> None:
        core = fake_core(group_error=OSError("proc unavailable"))
        pipe = FakePipe()
        core.process.stdout = pipe
        with self.assertRaisesRegex(acceptance.AcceptanceError, "proc unavailable"):
            core.stop()
        self.assertEqual(core.signals, [signal.SIGTERM, signal.SIGKILL])
        self.assertTrue(core.process.waited)
        self.assertEqual(core.reader.joined, 1)
        self.assertTrue(pipe.closed)

    def test_core_stop_reports_wait_failure(self) -> None:
        core = fake_core(wait_error=subprocess.TimeoutExpired("core", 0))
        with self.assertRaisesRegex(acceptance.AcceptanceError, "leader"):
            core.stop()

    def test_core_stop_success_marks_stopped(self) -> None:
        core = fake_core()
        core.stop()
        self.assertTrue(core._stopped)
        self.assertTrue(core.process.waited)

    def test_fixture_stop_rejects_live_thread(self) -> None:
        fixture = object.__new__(acceptance.LoopbackProvider)
        fixture.state = SimpleNamespace(profile="open_ai")
        fixture._started = True
        fixture._stopped = False
        calls = []
        class Server:
            def shutdown(self): calls.append("shutdown")
            def server_close(self): calls.append("close")
        fixture.server = Server()
        fixture.thread = FakeReader(alive=True)
        with self.assertRaisesRegex(acceptance.AcceptanceError, "thread"):
            fixture.stop()
        self.assertEqual(calls, ["shutdown", "close"])

    def test_fixture_stop_aggregates_shutdown_error_and_still_closes(self) -> None:
        fixture = object.__new__(acceptance.LoopbackProvider)
        fixture.state = SimpleNamespace(profile="open_ai")
        fixture._started = True
        fixture._stopped = False
        calls = []
        class Server:
            def shutdown(self): raise OSError("shutdown")
            def server_close(self): calls.append("close")
        fixture.server = Server()
        fixture.thread = FakeReader(alive=False)
        with self.assertRaisesRegex(acceptance.AcceptanceError, "shutdown"):
            fixture.stop()
        self.assertEqual(calls, ["close"])

    def test_run_turn_propagates_business_failure(self) -> None:
        class FailingRpc:
            def rpc(self, method: str, params: object = None) -> object:
                raise acceptance.RpcFailure(method, -32020, {"code": "busy"})
        with self.assertRaises(acceptance.RpcFailure):
            acceptance.run_turn(FailingRpc(), "session", "text", "marker")

    def test_snapshot_detects_catalog_default_and_key_changes(self) -> None:
        data = self._data()
        get = {"revision": "r1", "catalog": {"default": {"provider_id": "p", "model_id": "m"},
                                             "providers": {"p": {"models": {"m": {}}}}}}
        before = acceptance.snapshot_provider_state(data, get)
        acceptance.require_snapshot_unchanged(before, acceptance.snapshot_provider_state(data, get), "stable")
        get["catalog"]["providers"]["p"]["extra"] = True
        with self.assertRaisesRegex(acceptance.AcceptanceError, "catalog"):
            acceptance.require_snapshot_unchanged(before, acceptance.snapshot_provider_state(data, get), "changed")
        get["catalog"].pop("extra", None)
        get["catalog"]["default"] = {"provider_id": "other", "model_id": "m"}
        with self.assertRaisesRegex(acceptance.AcceptanceError, "default"):
            acceptance.require_snapshot_unchanged(before, acceptance.snapshot_provider_state(data, get), "changed")
        get["catalog"]["default"] = before and {"provider_id": "p", "model_id": "m"}
        (data / "provider-keys" / "key.key").write_text("changed", encoding="utf-8")
        with self.assertRaisesRegex(acceptance.AcceptanceError, "key"):
            acceptance.require_snapshot_unchanged(before, acceptance.snapshot_provider_state(data, get), "changed")

    def _data(self) -> Path:
        data = Path(tempfile.mkdtemp(prefix="snapshot-"))
        self.addCleanup(lambda: __import__("shutil").rmtree(data, ignore_errors=True))
        (data / "provider-catalog.json").write_text("{}", encoding="utf-8")
        keys = data / "provider-keys"; keys.mkdir()
        (keys / "key.key").write_text("one", encoding="utf-8")
        return data


if __name__ == "__main__":
    unittest.main(verbosity=2)
