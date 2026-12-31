#!/usr/bin/env python3
"""Unit tests for scripts/pack_remote_linux.py."""

from __future__ import annotations

import hashlib
import importlib.util
import io
import os
import shutil
from pathlib import Path
import subprocess
import sys
import tarfile
import tempfile
import unittest
from unittest import mock

REPO_ROOT = Path(__file__).resolve().parent.parent
REMOTE_PACK_SCRIPT = REPO_ROOT / "scripts" / "pack_remote_linux.py"


def _load_module():
    spec = importlib.util.spec_from_file_location("pack_remote_linux_test", REMOTE_PACK_SCRIPT)
    assert spec is not None and spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    sys.modules["pack_remote_linux_test"] = mod
    spec.loader.exec_module(mod)
    return mod


def _make_tar(files: dict[str, bytes]) -> bytes:
    buf = io.BytesIO()
    with tarfile.open(fileobj=buf, mode="w") as tf:
        for name, data in files.items():
            info = tarfile.TarInfo(name=name)
            info.size = len(data)
            tf.addfile(info, io.BytesIO(data))
    return buf.getvalue()


class RemoteLinuxPackTests(unittest.TestCase):
    def test_validate_ssh_host_rejects_option_injection_and_whitespace(self) -> None:
        mod = _load_module()
        self.assertEqual(mod._validate_ssh_host("debian_um790p_vm"), "debian_um790p_vm")
        self.assertEqual(mod._validate_ssh_host("lanyan@192.168.3.32"), "lanyan@192.168.3.32")
        for bad in ("", "   ", "-oProxyCommand=evil", "host with space", "host\nname"):
            with self.assertRaises(mod.RemotePackError):
                mod._validate_ssh_host(bad)

    @unittest.skipUnless(shutil.which("sh"), "requires POSIX sh")
    def test_probe_recognizes_migrated_checkout_and_prefers_github_directory(self) -> None:
        mod = _load_module()
        with tempfile.TemporaryDirectory() as tmp:
            home = Path(tmp).resolve()

            def capture(host: str, command: str, desc: str) -> str:
                return subprocess.check_output(
                    ["sh", "-c", command], env={**os.environ, "HOME": str(home)}, text=True
                )

            def checkout(parent: str, origin: str) -> Path:
                repo = home / parent / "progressive_agent"
                subprocess.run(["git", "init", "-q", str(repo)], check=True)
                subprocess.run(["git", "-C", str(repo), "remote", "add", "origin", origin], check=True)
                return repo

            with mock.patch.object(mod, "_ssh_capture", side_effect=capture):
                other = checkout("another", "https://github.com/other/progressive_agent.git")
                self.assertEqual(mod._probe_remote_repo("box", None), (None, []))
                old = checkout("old projects", "git@github.com:chrindex-lanyan/progressive_agent.git")
                self.assertEqual(mod._probe_remote_repo("box", None), (str(old), []))
                new = checkout("github", "https://github.com/chrindex-lanyan/progressive_agent")
                self.assertEqual(mod._probe_remote_repo("box", None), (str(new), []))
                self.assertEqual(mod._probe_remote_repo("box", str(other)), (str(other), []))

    def test_build_remote_pack_args_forwards_options(self) -> None:
        mod = _load_module()
        opts = mod.RemoteLinuxOptions(
            host="box",
            package="desktop",
            platform="linux-musl",
            arch="aarch64",
            debug=True,
            rc_version="0.3.0-rc.1",
        )
        self.assertEqual(
            mod._build_remote_pack_args(opts),
            [
                "--package",
                "desktop",
                "--debug",
                "--rc-version",
                "0.3.0-rc.1",
                "linux-musl",
                "aarch64",
            ],
        )

    def test_extract_and_verify_downloads_publishes_and_rejects_tampering(self) -> None:
        mod = _load_module()
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            stage = root / "stage"
            out = root / "out"
            stage.mkdir()

            archive_bytes = b"fake-linux-tar-gz"
            archive_sha = hashlib.sha256(archive_bytes).hexdigest()
            appimage_bytes = b"fake-appimage"
            appimage_sha = hashlib.sha256(appimage_bytes).hexdigest()
            tar_bytes = _make_tar(
                {
                    "release-v0.2.5-progressive_agent-x86_64-unknown-linux-musl.tar.gz": archive_bytes,
                    "release-v0.2.5-progressive_agent-x86_64-unknown-linux-musl.tar.gz.sha256": (
                        f"{archive_sha}  release-v0.2.5-progressive_agent-x86_64-unknown-linux-musl.tar.gz\n"
                    ).encode("utf-8"),
                    "Progressive_Agent-0.2.5-x86_64.AppImage": appimage_bytes,
                    "Progressive_Agent-0.2.5-x86_64.AppImage.sha256": (
                        f"{appimage_sha}  Progressive_Agent-0.2.5-x86_64.AppImage\n"
                    ).encode("utf-8"),
                }
            )
            mod._extract_remote_artifacts_tar(tar_bytes, stage)
            published = mod._verify_and_publish_downloads(stage, out)
            self.assertEqual(len(published), 2)
            by_name = {item.path.name: item.sha256 for item in published}
            self.assertEqual(
                by_name["release-v0.2.5-progressive_agent-x86_64-unknown-linux-musl.tar.gz"],
                archive_sha,
            )
            self.assertEqual(
                by_name["Progressive_Agent-0.2.5-x86_64.AppImage"],
                appimage_sha,
            )
            self.assertTrue((out / "Progressive_Agent-0.2.5-x86_64.AppImage.sha256").is_file())

            # Traversal and unexpected file types are rejected.
            for bad_name in ("../escape.tar.gz", "subdir/a.tar.gz", "script.sh"):
                bad_stage = root / "bad_stage"
                bad_stage.mkdir(exist_ok=True)
                with self.assertRaises(mod.RemotePackError):
                    mod._extract_remote_artifacts_tar(_make_tar({bad_name: b"x"}), bad_stage)

            # Tampered checksum fails verification before publishing.
            tampered_stage = root / "tampered"
            tampered_stage.mkdir()
            tampered_tar = _make_tar(
                {
                    "release-v0.2.5-progressive_agent-x86_64-unknown-linux-musl.tar.gz": b"corrupted",
                    "release-v0.2.5-progressive_agent-x86_64-unknown-linux-musl.tar.gz.sha256": (
                        f"{archive_sha}  release-v0.2.5-progressive_agent-x86_64-unknown-linux-musl.tar.gz\n"
                    ).encode("utf-8"),
                }
            )
            mod._extract_remote_artifacts_tar(tampered_tar, tampered_stage)
            with self.assertRaisesRegex(mod.RemotePackError, "SHA-256"):
                mod._verify_and_publish_downloads(tampered_stage, root / "out_tampered")

    def test_build_remote_linux_rejects_dirty_rc_and_always_cleans_up_remote_tmp(self) -> None:
        mod = _load_module()
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            out = root / "out"

            # Dirty worktree + rc_version fails before probing SSH.
            def dirty_git(_root, args, _desc):
                if args[0] == "rev-parse":
                    return "a" * 40 + "\n"
                if args[0] == "status":
                    return " M src/main.rs\n"
                return ""

            with mock.patch.object(mod, "_git_capture", side_effect=dirty_git), \
                 mock.patch.object(mod, "_probe_remote_repo") as probe:
                with self.assertRaisesRegex(mod.RemotePackError, "clean Git worktree"):
                    mod.build_remote_linux(
                        root,
                        out,
                        mod.RemoteLinuxOptions(host="vm", rc_version="0.3.0-rc.1"),
                    )
                probe.assert_not_called()

            # Remote failure still cleans up /tmp/pa-remote-pack.* via finally.
            ssh_calls: list[list[str]] = []
            build_scripts: list[str] = []

            def clean_git(_root, args, _desc):
                if args[0] == "rev-parse":
                    return "b" * 40 + "\n"
                return ""

            def fake_run(cmd, **kwargs):
                ssh_calls.append(list(cmd))
                if cmd[-1] == "-s":
                    build_scripts.append(kwargs.get("input", b"").decode("utf-8"))
                    return subprocess.CompletedProcess(cmd, 2)
                return subprocess.CompletedProcess(cmd, 0, stdout=b"", stderr=b"")

            with mock.patch.object(mod, "_git_capture", side_effect=clean_git), \
                 mock.patch.object(mod, "_probe_remote_repo", return_value=("/repo", ["b" * 40])), \
                 mock.patch.object(
                     mod, "_ssh_capture", return_value="/tmp/pa-remote-pack.abc123\n"
                 ), \
                 mock.patch.object(mod.subprocess, "run", side_effect=fake_run):
                with self.assertRaisesRegex(mod.RemotePackError, "pack.sh"):
                    mod.build_remote_linux(root, out, mod.RemoteLinuxOptions(host="vm"))

            self.assertEqual(len(build_scripts), 1)
            self.assertIn("$WORK/.git/info/exclude", build_scripts[0])
            self.assertTrue(
                any("rm -rf -- /tmp/pa-remote-pack.abc123" in " ".join(c) for c in ssh_calls)
            )


if __name__ == "__main__":
    unittest.main()
