#!/usr/bin/env python3
"""Unit tests for Windows runtime staging and packaging scripts."""

from __future__ import annotations

import hashlib
import importlib.util
import json
import sys
import tempfile
import unittest
import zipfile
from pathlib import Path
from unittest import mock

REPO_ROOT = Path(__file__).resolve().parent.parent
STAGE_SCRIPT = REPO_ROOT / "desktop" / "scripts" / "stage-runtime.py"
PACK_SCRIPT = REPO_ROOT / "scripts" / "pack_windows.py"


def _load_module(name: str, path: Path):
    spec = importlib.util.spec_from_file_location(name, path)
    assert spec is not None and spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


class WindowsStagingAndPackagingTests(unittest.TestCase):
    def test_stage_runtime_writes_windows_exe_manifest(self) -> None:
        stage_mod = _load_module("stage_runtime_test", STAGE_SCRIPT)
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            bins = root / "bins"
            bins.mkdir()
            core = bins / "progressive-agent.exe"
            webui = bins / "webui.exe"
            ssh = bins / "pa-workspace-ssh.exe"
            deepseek = bins / "pa-provider-deepseek.exe"
            core.write_bytes(b"fake-core-exe")
            webui.write_bytes(b"fake-webui-exe")
            ssh.write_bytes(b"fake-ssh-exe")
            deepseek.write_bytes(b"fake-deepseek-exe")

            dest = root / "staged-runtime"
            manifest = stage_mod.stage_runtime(
                REPO_ROOT, core, webui, dest, "0.2.5"
            )
            self.assertEqual(manifest["schema"], 1)
            self.assertEqual(manifest["version"], "0.2.5")
            paths = {entry["path"]: entry["sha256"] for entry in manifest["files"]}
            self.assertIn("progressive-agent.exe", paths)
            self.assertIn("plugins/webui/webui.exe", paths)
            self.assertIn("plugins/ssh/pa-workspace-ssh.exe", paths)
            self.assertIn("plugins/ssh/plugin.json", paths)
            self.assertIn("plugins/deepseek/pa-provider-deepseek.exe", paths)
            self.assertIn("plugins/deepseek/plugin.json", paths)
            self.assertEqual(
                paths["progressive-agent.exe"],
                hashlib.sha256(b"fake-core-exe").hexdigest(),
            )
            self.assertEqual(
                paths["plugins/deepseek/pa-provider-deepseek.exe"],
                hashlib.sha256(b"fake-deepseek-exe").hexdigest(),
            )
            ssh_manifest = json.loads(
                (dest / "plugins/ssh/plugin.json").read_text(encoding="utf-8")
            )
            self.assertEqual(ssh_manifest["version"], "0.2.5")
            self.assertIn("windows", ssh_manifest["platform"])
            ds_manifest = json.loads(
                (dest / "plugins/deepseek/plugin.json").read_text(encoding="utf-8")
            )
            self.assertEqual(ds_manifest["id"], "deepseek")
            self.assertEqual(ds_manifest["version"], "0.2.5")
            self.assertIn("windows", ds_manifest["platform"])
            self.assertTrue((dest / "runtime-manifest.json").is_file())
            self.assertTrue((dest / "LICENSE").is_file())

    def test_pack_windows_builds_webui_and_portable_desktop_zips(self) -> None:
        pack_mod = _load_module("pack_windows_test", PACK_SCRIPT)
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            bin_dir = tmp_path / "target"
            bin_dir.mkdir()
            (bin_dir / "progressive-agent.exe").write_bytes(b"core-bin")
            (bin_dir / "webui.exe").write_bytes(b"webui-bin")
            (bin_dir / "pa-provider-deepseek.exe").write_bytes(b"deepseek-bin")
            (bin_dir / "pa-workspace-ssh.exe").write_bytes(b"ssh-bin")
            desktop_exe = tmp_path / "progressive-agent-desktop.exe"
            desktop_exe.write_bytes(b"desktop-bin")
            out_dir = tmp_path / "out"
            out_dir.mkdir()

            rel_dir, webui_zip, webui_sha = pack_mod._stage_webui_package(
                REPO_ROOT,
                bin_dir,
                out_dir,
                "release-v0.2.5-progressive_agent",
                "x86_64-pc-windows-msvc",
                "0.2.5",
                "v0.2.5",
                "git_tag",
                False,
            )
            self.assertTrue(rel_dir.is_dir())
            self.assertTrue(webui_zip.is_file())
            self.assertTrue(Path(f"{webui_zip}.sha256").is_file())
            self.assertEqual(len(webui_sha), 64)
            with zipfile.ZipFile(webui_zip) as zf:
                names = set(zf.namelist())
                default_toml = zf.read(
                    "release-v0.2.5-progressive_agent/config/default.toml"
                ).decode("utf-8")
            self.assertIn("release-v0.2.5-progressive_agent/progressive-agent.exe", names)
            self.assertIn("release-v0.2.5-progressive_agent/plugins/webui/webui.exe", names)
            self.assertIn("release-v0.2.5-progressive_agent/plugins/ssh/pa-workspace-ssh.exe", names)
            self.assertIn("release-v0.2.5-progressive_agent/plugins/deepseek/pa-provider-deepseek.exe", names)
            self.assertIn("release-v0.2.5-progressive_agent/plugins/deepseek/plugin.json", names)
            self.assertIn("release-v0.2.5-progressive_agent/MANIFEST.json", names)
            self.assertNotIn('\nprogram = "/bin/sh"', default_toml)
            self.assertNotIn('\nprogram = "/usr/bin/python3"', default_toml)
            self.assertIn('"USERPROFILE"', default_toml)

            desktop_zip, desktop_sha = pack_mod._stage_desktop_portable(
                REPO_ROOT,
                bin_dir,
                desktop_exe,
                out_dir,
                "release-v0.2.5-progressive_agent",
                "0.2.5",
            )
            self.assertTrue(desktop_zip.is_file())
            self.assertTrue(Path(f"{desktop_zip}.sha256").is_file())
            self.assertEqual(len(desktop_sha), 64)
            with zipfile.ZipFile(desktop_zip) as zf:
                dnames = set(zf.namelist())
            prefix = "release-v0.2.5-progressive_agent-desktop-windows-x86_64"
            self.assertIn(f"{prefix}/progressive-agent-desktop.exe", dnames)
            self.assertIn(f"{prefix}/runtime/progressive-agent.exe", dnames)
            self.assertIn(f"{prefix}/runtime/plugins/webui/webui.exe", dnames)
            self.assertIn(f"{prefix}/runtime/plugins/deepseek/pa-provider-deepseek.exe", dnames)
            self.assertIn(f"{prefix}/runtime/plugins/deepseek/plugin.json", dnames)
            self.assertIn(f"{prefix}/runtime/runtime-manifest.json", dnames)

    def test_rc_version_rejects_leading_v_and_stable(self) -> None:
        pack_mod = _load_module("pack_windows_rc_test", PACK_SCRIPT)
        with self.assertRaises(pack_mod.PackError):
            pack_mod._resolve_version(REPO_ROOT, "v0.3.0-rc.1")
        with self.assertRaises(pack_mod.PackError):
            pack_mod._resolve_version(REPO_ROOT, "0.3.0")


if __name__ == "__main__":
    unittest.main()
