#!/usr/bin/env python3
"""Unit tests for Windows runtime staging and packaging scripts."""

from __future__ import annotations

import hashlib
import importlib.util
import json
import os
import subprocess
import sys
import tempfile
import unittest
import zipfile
from contextlib import redirect_stderr
from io import StringIO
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


def _assert_sidecar_digest(test: unittest.TestCase, target: Path, digest: str) -> None:
    sidecar = Path(f"{target}.sha256")
    test.assertTrue(sidecar.is_file())
    test.assertEqual(digest, hashlib.sha256(target.read_bytes()).hexdigest())
    parts = sidecar.read_text(encoding="utf-8").strip().split("  ", 1)
    test.assertEqual(parts, [digest, target.name])


class WindowsStagingAndPackagingTests(unittest.TestCase):
    def _fixture_bins(self, root: Path) -> tuple[Path, Path, Path, Path]:
        bin_dir = root / "bins"
        bin_dir.mkdir()
        core = bin_dir / "progressive-agent.exe"
        webui = bin_dir / "webui.exe"
        ssh = bin_dir / "pa-workspace-ssh.exe"
        deepseek = bin_dir / "pa-provider-deepseek.exe"
        core.write_bytes(b"fake-core-exe")
        webui.write_bytes(b"fake-webui-exe")
        ssh.write_bytes(b"fake-ssh-exe")
        deepseek.write_bytes(b"fake-deepseek-exe")
        (bin_dir / "pa-provider-openai-oauth.exe").write_bytes(b"fake-oauth-exe")
        (bin_dir / "pa-provider-coding-plans.exe").write_bytes(b"fake-plans-exe")
        (bin_dir / "pa-browser.exe").write_bytes(b"fake-browser-exe")
        return core, webui, ssh, deepseek

    def _fixture_helpers(self, root: Path) -> tuple[Path, Path]:
        helper_x86 = root / "pa-helper-x86_64"
        helper_aarch64 = root / "pa-helper-aarch64"
        helper_x86.write_bytes(b"fake-helper-x86_64")
        helper_aarch64.write_bytes(b"fake-helper-aarch64")
        return helper_x86, helper_aarch64

    def test_stage_runtime_writes_windows_exe_manifest_and_preserves_readme(self) -> None:
        stage_mod = _load_module("stage_runtime_test", STAGE_SCRIPT)
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            core, webui, ssh, deepseek = self._fixture_bins(root)
            helper_x86, helper_aarch64 = self._fixture_helpers(root)

            dest = root / "staged-runtime"
            dest.mkdir()
            (dest / "README.md").write_text("keep-me\n", encoding="utf-8")
            manifest = stage_mod.stage_runtime(
                REPO_ROOT,
                core,
                webui,
                dest,
                "0.2.5",
                ssh_plugin=ssh,
                deepseek_plugin=deepseek,
                helper_x86_64=helper_x86,
                helper_aarch64=helper_aarch64,
            )
            self.assertEqual(manifest["schema"], 1)
            self.assertEqual(manifest["version"], "0.2.5")
            paths = {entry["path"]: entry["sha256"] for entry in manifest["files"]}
            self.assertIn("progressive-agent.exe", paths)
            self.assertIn("plugins/webui/webui.exe", paths)
            self.assertIn("plugins/ssh/pa-workspace-ssh.exe", paths)
            self.assertIn("plugins/ssh/plugin.json", paths)
            self.assertIn("plugins/ssh/helpers/x86_64/pa-helper", paths)
            self.assertIn("plugins/ssh/helpers/aarch64/pa-helper", paths)
            self.assertIn("plugins/deepseek/pa-provider-deepseek.exe", paths)
            self.assertIn("plugins/deepseek/plugin.json", paths)
            self.assertEqual(
                paths["plugins/openai-oauth/pa-provider-openai-oauth.exe"],
                hashlib.sha256(b"fake-oauth-exe").hexdigest(),
            )
            oauth = json.loads((dest / "plugins/openai-oauth/plugin.json").read_text(encoding="utf-8"))
            self.assertEqual(oauth["version"], "0.2.5")
            self.assertIn("provider.auth", oauth["capabilities"])
            self.assertEqual(
                paths["plugins/coding-plans/pa-provider-coding-plans.exe"],
                hashlib.sha256(b"fake-plans-exe").hexdigest(),
            )
            plans = json.loads((dest / "plugins/coding-plans/plugin.json").read_text(encoding="utf-8"))
            self.assertEqual(plans["version"], "0.2.5")
            self.assertIn("provider.infer", plans["capabilities"])
            self.assertEqual(
                paths["plugins/browser/pa-browser.exe"],
                hashlib.sha256(b"fake-browser-exe").hexdigest(),
            )
            browser = json.loads((dest / "plugins/browser/plugin.json").read_text(encoding="utf-8"))
            self.assertEqual(browser["version"], "0.2.5")
            self.assertIn("browser.control", browser["capabilities"])
            self.assertEqual(
                paths["progressive-agent.exe"],
                hashlib.sha256(b"fake-core-exe").hexdigest(),
            )
            self.assertEqual(
                paths["plugins/deepseek/pa-provider-deepseek.exe"],
                hashlib.sha256(b"fake-deepseek-exe").hexdigest(),
            )
            self.assertEqual(
                (dest / "plugins/ssh/helpers/x86_64/pa-helper").read_bytes(),
                b"fake-helper-x86_64",
            )
            self.assertEqual((dest / "README.md").read_text(encoding="utf-8"), "keep-me\n")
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

    def test_stage_runtime_rejects_symlink_destination(self) -> None:
        stage_mod = _load_module("stage_runtime_symlink_test", STAGE_SCRIPT)
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            core, webui, ssh, deepseek = self._fixture_bins(root)
            real_dest = root / "real"
            real_dest.mkdir()
            link_dest = root / "link"
            try:
                os.symlink(real_dest, link_dest, target_is_directory=True)
            except OSError:
                self.skipTest("directory symlinks unavailable without Developer Mode")
            with self.assertRaisesRegex(ValueError, "not a directory"):
                stage_mod.stage_runtime(
                    REPO_ROOT,
                    core,
                    webui,
                    link_dest,
                    "0.2.5",
                    ssh_plugin=ssh,
                    deepseek_plugin=deepseek,
                )

    def test_pack_windows_builds_webui_and_portable_desktop_zips(self) -> None:
        pack_mod = _load_module("pack_windows_test", PACK_SCRIPT)
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp).resolve()
            bin_dir = tmp_path / "target"
            bin_dir.mkdir()
            (bin_dir / "progressive-agent.exe").write_bytes(b"core-bin")
            (bin_dir / "webui.exe").write_bytes(b"webui-bin")
            (bin_dir / "pa-provider-deepseek.exe").write_bytes(b"deepseek-bin")
            (bin_dir / "pa-provider-openai-oauth.exe").write_bytes(b"oauth-bin")
            (bin_dir / "pa-provider-coding-plans.exe").write_bytes(b"plans-bin")
            (bin_dir / "pa-browser.exe").write_bytes(b"browser-bin")
            (bin_dir / "pa-workspace-ssh.exe").write_bytes(b"ssh-bin")
            helper_x86, helper_aarch64 = self._fixture_helpers(tmp_path)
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
                helper_x86_64=helper_x86,
                helper_aarch64=helper_aarch64,
            )
            self.assertTrue(rel_dir.is_dir())
            self.assertTrue(webui_zip.is_file())
            _assert_sidecar_digest(self, webui_zip, webui_sha)
            with zipfile.ZipFile(webui_zip) as zf:
                names = set(zf.namelist())
                readme = zf.read("release-v0.2.5-progressive_agent/README.md").decode("utf-8")
                self.assertIn("https://github.com/chrindex-lanyan/progressive_agent/releases", readme)
                default_toml = zf.read(
                    "release-v0.2.5-progressive_agent/config/default.toml"
                ).decode("utf-8")
                example_toml = zf.read(
                    "release-v0.2.5-progressive_agent/config/example.toml"
                ).decode("utf-8")
                manifest = json.loads(
                    zf.read("release-v0.2.5-progressive_agent/MANIFEST.json").decode("utf-8")
                )
            self.assertIn("release-v0.2.5-progressive_agent/progressive-agent.exe", names)
            self.assertIn("release-v0.2.5-progressive_agent/plugins/webui/webui.exe", names)
            self.assertIn("release-v0.2.5-progressive_agent/plugins/ssh/pa-workspace-ssh.exe", names)
            self.assertIn(
                "release-v0.2.5-progressive_agent/plugins/ssh/helpers/x86_64/pa-helper",
                names,
            )
            self.assertIn(
                "release-v0.2.5-progressive_agent/plugins/ssh/helpers/aarch64/pa-helper",
                names,
            )
            self.assertIn("release-v0.2.5-progressive_agent/plugins/deepseek/pa-provider-deepseek.exe", names)
            self.assertIn("release-v0.2.5-progressive_agent/plugins/deepseek/plugin.json", names)
            self.assertIn("release-v0.2.5-progressive_agent/plugins/openai-oauth/pa-provider-openai-oauth.exe", names)
            self.assertIn("release-v0.2.5-progressive_agent/plugins/coding-plans/pa-provider-coding-plans.exe", names)
            self.assertIn("release-v0.2.5-progressive_agent/plugins/openai-oauth/plugin.json", names)
            self.assertIn("release-v0.2.5-progressive_agent/plugins/coding-plans/plugin.json", names)
            self.assertIn("release-v0.2.5-progressive_agent/plugins/browser/pa-browser.exe", names)
            self.assertIn("release-v0.2.5-progressive_agent/plugins/browser/plugin.json", names)
            self.assertIn("release-v0.2.5-progressive_agent/MANIFEST.json", names)
            self.assertNotIn('\nprogram = "/bin/sh"', default_toml)
            self.assertNotIn('\nprogram = "/usr/bin/python3"', default_toml)
            self.assertNotIn('\ndata_dir = "../.progressive-agent"', default_toml)
            self.assertIn('# data_dir = "../.progressive-agent"', default_toml)
            self.assertIn('"USERPROFILE"', default_toml)
            self.assertNotIn('\nprogram = "/bin/sh"', example_toml)
            self.assertNotIn('\nprogram = "/usr/bin/python3"', example_toml)
            self.assertIn('"USERPROFILE"', example_toml)
            self.assertIn(manifest["dirty"], (True, False))
            self.assertIsInstance(manifest["dirty_entry_count"], int)
            self.assertNotIn("dirty_status", manifest)
            self.assertIn("git_commit", manifest)
            self.assertEqual(len(manifest["git_commit"]), 40)

            desktop_zip, desktop_sha = pack_mod._stage_desktop_portable(
                REPO_ROOT,
                bin_dir,
                desktop_exe,
                out_dir,
                "release-v0.2.5-progressive_agent",
                "0.2.5",
                helper_x86_64=helper_x86,
                helper_aarch64=helper_aarch64,
            )
            self.assertTrue(desktop_zip.is_file())
            _assert_sidecar_digest(self, desktop_zip, desktop_sha)
            with zipfile.ZipFile(desktop_zip) as zf:
                dnames = set(zf.namelist())
            prefix = "release-v0.2.5-progressive_agent-desktop-windows-x86_64"
            self.assertIn(f"{prefix}/progressive-agent-desktop.exe", dnames)
            self.assertIn(f"{prefix}/runtime/progressive-agent.exe", dnames)
            self.assertIn(f"{prefix}/runtime/plugins/webui/webui.exe", dnames)
            self.assertIn(f"{prefix}/runtime/plugins/deepseek/pa-provider-deepseek.exe", dnames)
            self.assertIn(f"{prefix}/runtime/plugins/deepseek/plugin.json", dnames)
            self.assertIn(f"{prefix}/runtime/plugins/openai-oauth/pa-provider-openai-oauth.exe", dnames)
            self.assertIn(f"{prefix}/runtime/plugins/coding-plans/pa-provider-coding-plans.exe", dnames)
            self.assertIn(f"{prefix}/runtime/plugins/openai-oauth/plugin.json", dnames)
            self.assertIn(f"{prefix}/runtime/plugins/coding-plans/plugin.json", dnames)
            self.assertIn(f"{prefix}/runtime/plugins/browser/pa-browser.exe", dnames)
            self.assertIn(f"{prefix}/runtime/plugins/browser/plugin.json", dnames)
            self.assertIn(f"{prefix}/runtime/plugins/ssh/helpers/x86_64/pa-helper", dnames)
            self.assertIn(f"{prefix}/runtime/plugins/ssh/helpers/aarch64/pa-helper", dnames)
            self.assertIn(f"{prefix}/runtime/runtime-manifest.json", dnames)

    def test_both_ssh_helpers_are_required_for_all_windows_packages(self) -> None:
        pack_mod = _load_module("pack_windows_no_helper_test", PACK_SCRIPT)
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp).resolve()
            bin_dir = tmp_path / "bins"
            bin_dir.mkdir()
            for name in (
                "progressive-agent.exe",
                "webui.exe",
                "pa-provider-deepseek.exe",
                "pa-provider-openai-oauth.exe",
                "pa-provider-coding-plans.exe",
                "pa-browser.exe",
                "pa-workspace-ssh.exe",
            ):
                (bin_dir / name).write_bytes(b"bin")
            helper_x86, helper_aarch64 = self._fixture_helpers(tmp_path)
            desktop_exe = tmp_path / "desktop.exe"
            desktop_exe.write_bytes(b"desktop")
            out_dir = tmp_path / "out"
            out_dir.mkdir()
            no_helper_env = {"PA_HELPER_X86_64": "", "PA_HELPER_AARCH64": ""}
            with mock.patch.dict(os.environ, no_helper_env):
                # Non-RC WebUI build fails when both or either arch helper is missing.
                for hx, ha, expected in (
                    (None, None, "x86_64"),
                    (helper_x86, None, "aarch64"),
                    (None, helper_aarch64, "x86_64"),
                ):
                    with self.assertRaisesRegex(pack_mod.PackError, expected):
                        pack_mod._stage_webui_package(
                            REPO_ROOT,
                            bin_dir,
                            out_dir,
                            "release-v0.2.5-progressive_agent",
                            "x86_64-pc-windows-msvc",
                            "0.2.5",
                            "v0.2.5",
                            "git_tag",
                            False,
                            helper_x86_64=hx,
                            helper_aarch64=ha,
                        )
                    with self.assertRaisesRegex(pack_mod.PackError, expected):
                        pack_mod._stage_desktop_portable(
                            REPO_ROOT,
                            bin_dir,
                            desktop_exe,
                            out_dir,
                            "release-v0.2.5-progressive_agent",
                            "0.2.5",
                            helper_x86_64=hx,
                            helper_aarch64=ha,
                        )

            # Explicitly passed nonexistent helper path always fails.
            missing = tmp_path / "missing-helper"
            with self.assertRaisesRegex(pack_mod.PackError, "is missing"):
                pack_mod._stage_webui_package(
                    REPO_ROOT,
                    bin_dir,
                    out_dir,
                    "release-v0.2.5-progressive_agent",
                    "x86_64-pc-windows-msvc",
                    "0.2.5",
                    "v0.2.5",
                    "git_tag",
                    False,
                    helper_x86_64=missing,
                    helper_aarch64=helper_aarch64,
                )

    def test_helper_env_variables_are_accepted(self) -> None:
        pack_mod = _load_module("pack_windows_helper_env_test", PACK_SCRIPT)
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp).resolve()
            bin_dir = tmp_path / "bins"
            bin_dir.mkdir()
            for name in (
                "progressive-agent.exe",
                "webui.exe",
                "pa-provider-deepseek.exe",
                "pa-provider-openai-oauth.exe",
                "pa-provider-coding-plans.exe",
                "pa-browser.exe",
                "pa-workspace-ssh.exe",
            ):
                (bin_dir / name).write_bytes(b"bin")
            helper_x86, helper_aarch64 = self._fixture_helpers(tmp_path)
            out_dir = tmp_path / "out"
            out_dir.mkdir()
            env = {
                "PA_HELPER_X86_64": str(helper_x86),
                "PA_HELPER_AARCH64": str(helper_aarch64),
            }
            with mock.patch.dict(os.environ, env):
                _rel_dir, webui_zip, _digest = pack_mod._stage_webui_package(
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
            with zipfile.ZipFile(webui_zip) as zf:
                names = set(zf.namelist())
            self.assertIn(
                "release-v0.2.5-progressive_agent/plugins/ssh/helpers/x86_64/pa-helper",
                names,
            )
            self.assertIn(
                "release-v0.2.5-progressive_agent/plugins/ssh/helpers/aarch64/pa-helper",
                names,
            )

    def test_main_fails_before_build_when_ssh_helpers_are_missing(self) -> None:
        pack_mod = _load_module("pack_windows_main_helper_test", PACK_SCRIPT)
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            (root / "plugins" / "ssh").mkdir(parents=True)
            (root / "plugins" / "ssh" / "plugin.json").write_text(
                '{"id": "ssh"}\n', encoding="utf-8"
            )
            source = pack_mod.BuildSource(
                "0.2.5",
                "v0.2.5",
                "git_tag",
                pack_mod.GitState("a" * 40, False, 0),
            )
            for argv in (
                ["--package", "webui"],
                ["--package", "webui", "--rc-version", "0.2.5-rc.1"],
            ):
                stderr = StringIO()
                with mock.patch.dict(
                    os.environ,
                    {"PA_HELPER_X86_64": "", "PA_HELPER_AARCH64": "", "PACK_OUT_DIR": ""},
                ), mock.patch.object(
                    pack_mod, "_resolve_build_source", return_value=source
                ), mock.patch.object(
                    pack_mod, "_cargo_build_workspace"
                ) as build, redirect_stderr(stderr):
                    code = pack_mod.main(argv, root=root)
                self.assertEqual(code, 1)
                build.assert_not_called()
                self.assertIn("error:", stderr.getvalue())
                self.assertIn("pa-helper", stderr.getvalue())

    def test_main_reports_oserror_without_traceback(self) -> None:
        pack_mod = _load_module("pack_windows_main_error_test", PACK_SCRIPT)
        with tempfile.TemporaryDirectory() as tmp:
            not_a_dir = Path(tmp).resolve() / "file"
            not_a_dir.write_text("x", encoding="utf-8")
            stderr = StringIO()
            with mock.patch.dict(os.environ, {"PACK_OUT_DIR": str(not_a_dir)}), \
                 redirect_stderr(stderr):
                code = pack_mod.main(["--package", "webui"], root=Path(tmp).resolve())
            self.assertEqual(code, 1)
            self.assertTrue(stderr.getvalue().startswith("error:"))
            self.assertNotIn("Traceback", stderr.getvalue())

    def test_webui_refuses_to_replace_non_package_directory(self) -> None:
        pack_mod = _load_module("pack_windows_preflight_test", PACK_SCRIPT)
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp).resolve()
            bin_dir = tmp_path / "bins"
            bin_dir.mkdir()
            for name in (
                "progressive-agent.exe",
                "webui.exe",
                "pa-provider-deepseek.exe",
                "pa-provider-openai-oauth.exe",
                "pa-provider-coding-plans.exe",
                "pa-browser.exe",
                "pa-workspace-ssh.exe",
            ):
                (bin_dir / name).write_bytes(b"bin")
            helper_x86, helper_aarch64 = self._fixture_helpers(tmp_path)
            out_dir = tmp_path / "out"
            out_dir.mkdir()
            existing = out_dir / "release-v0.2.5-progressive_agent"
            existing.mkdir()
            marker = existing / "user-file.txt"
            marker.write_text("keep", encoding="utf-8")
            with self.assertRaisesRegex(pack_mod.PackError, "non-package directory"):
                pack_mod._stage_webui_package(
                    REPO_ROOT,
                    bin_dir,
                    out_dir,
                    "release-v0.2.5-progressive_agent",
                    "x86_64-pc-windows-msvc",
                    "0.2.5",
                    "v0.2.5",
                    "git_tag",
                    False,
                    helper_x86_64=helper_x86,
                    helper_aarch64=helper_aarch64,
                )
            self.assertEqual(marker.read_text(encoding="utf-8"), "keep")

    def test_desktop_build_uses_metadata_target_and_tauri_version_config(self) -> None:
        pack_mod = _load_module("pack_windows_desktop_build_test", PACK_SCRIPT)
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            (root / "desktop" / "src-tauri").mkdir(parents=True)
            custom_target = root / "custom-target"
            captured: list[tuple[list[str], Path, dict[str, str]]] = []

            def fake_run_capture(cmd, cwd, desc):
                self.assertIn("metadata", cmd)
                self.assertIn("--no-deps", cmd)
                self.assertIn("--manifest-path", cmd)
                return json.dumps({"target_directory": str(custom_target)})

            def fake_run(cmd, cwd=None, env=None, check=False):
                captured.append((list(cmd), Path(cwd), dict(env or {})))
                exe = (
                    custom_target
                    / "x86_64-pc-windows-msvc"
                    / "release"
                    / "progressive-agent-desktop.exe"
                )
                exe.parent.mkdir(parents=True, exist_ok=True)
                exe.write_bytes(b"fresh-desktop")
                return subprocess.CompletedProcess(cmd, 0)

            with mock.patch.object(pack_mod, "_run_capture", side_effect=fake_run_capture), \
                 mock.patch.object(pack_mod.subprocess, "run", side_effect=fake_run):
                exe = pack_mod._cargo_build_desktop_binary(
                    root, "x86_64-pc-windows-msvc", False, "0.2.5"
                )
            self.assertEqual(
                exe,
                custom_target
                / "x86_64-pc-windows-msvc"
                / "release"
                / "progressive-agent-desktop.exe",
            )
            self.assertEqual(len(captured), 1)
            _cmd, cwd, env = captured[0]
            self.assertEqual(cwd, root / "desktop" / "src-tauri")
            self.assertEqual(env.get("PA_BUILD_VERSION"), "0.2.5")
            self.assertEqual(json.loads(env["TAURI_CONFIG"]), {"version": "0.2.5"})
            self.assertNotIn("CARGO_BUILD_TARGET", env)

    def test_workspace_build_uses_metadata_target_directory(self) -> None:
        pack_mod = _load_module("pack_windows_workspace_build_test", PACK_SCRIPT)
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            custom_target = root / "custom-target"
            captured: list[dict[str, str]] = []

            def fake_run(cmd, cwd=None, env=None, check=False):
                captured.append(dict(env or {}))
                return subprocess.CompletedProcess(cmd, 0)

            with mock.patch.object(
                pack_mod,
                "_run_capture",
                return_value=json.dumps({"target_directory": str(custom_target)}),
            ), mock.patch.object(pack_mod.subprocess, "run", side_effect=fake_run):
                bin_dir = pack_mod._cargo_build_workspace(
                    root, "x86_64-pc-windows-msvc", False, "0.2.5"
                )
            self.assertEqual(
                bin_dir,
                custom_target / "x86_64-pc-windows-msvc" / "release",
            )
            self.assertEqual(captured[0].get("PA_BUILD_VERSION"), "0.2.5")

    def test_nsis_staging_uses_clean_env_and_helper_arguments(self) -> None:
        pack_mod = _load_module("pack_windows_nsis_test", PACK_SCRIPT)
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            (root / "desktop" / "src-tauri").mkdir(parents=True)
            (root / "plugins" / "ssh").mkdir(parents=True)
            (root / "plugins" / "ssh" / "plugin.json").write_text(
                '{"id": "ssh"}\n', encoding="utf-8"
            )
            bin_dir = root / "bins"
            bin_dir.mkdir()
            for name in (
                "progressive-agent.exe",
                "webui.exe",
                "pa-provider-deepseek.exe",
                "pa-provider-openai-oauth.exe",
                "pa-provider-coding-plans.exe",
                "pa-browser.exe",
                "pa-workspace-ssh.exe",
            ):
                (bin_dir / name).write_bytes(b"bin")
            helper_x86, helper_aarch64 = self._fixture_helpers(root)
            out_dir = root / "out"
            out_dir.mkdir()
            custom_target = root / "custom-target"
            runs: list[tuple[list[str], dict[str, str]]] = []

            def fake_run_capture(cmd, cwd, desc):
                if cmd[:2] == ["cargo", "tauri"]:
                    return "tauri-cli 2.0.0"
                if "metadata" in cmd:
                    return json.dumps({"target_directory": str(custom_target)})
                raise AssertionError(cmd)

            def fake_run(cmd, cwd=None, env=None, check=False):
                runs.append((list(cmd), dict(env or {})))
                if cmd[0] == sys.executable:
                    return subprocess.CompletedProcess(cmd, 0)
                bundle_dir = (
                    custom_target
                    / "x86_64-pc-windows-msvc"
                    / "release"
                    / "bundle"
                    / "nsis"
                )
                bundle_dir.mkdir(parents=True, exist_ok=True)
                (bundle_dir / "Progressive Agent_0.2.5_x64-setup.exe").write_bytes(
                    b"installer"
                )
                return subprocess.CompletedProcess(cmd, 0)

            ambient = {
                "PA_SSH_PLUGIN": str(root / "bogus-ssh"),
                "PA_DEEPSEEK_PLUGIN": str(root / "bogus-deepseek"),
                "PA_OPENAI_OAUTH_PLUGIN": str(root / "bogus-oauth"),
                "PA_CODING_PLANS_PLUGIN": str(root / "bogus-plans"),
                "PA_BROWSER_PLUGIN": str(root / "bogus-browser"),
                "PA_HELPER_X86_64": str(root / "bogus-helper"),
                "PA_HELPER_AARCH64": str(root / "bogus-helper-arm"),
            }
            with mock.patch.dict(pack_mod.os.environ, ambient), \
                 mock.patch.object(pack_mod, "_run_capture", side_effect=fake_run_capture), \
                 mock.patch.object(pack_mod.subprocess, "run", side_effect=fake_run):
                installer, digest = pack_mod._build_desktop_nsis(
                    root,
                    bin_dir,
                    out_dir,
                    "release-v0.2.5-progressive_agent",
                    "x86_64-pc-windows-msvc",
                    "0.2.5",
                    False,
                    helper_x86_64=helper_x86,
                    helper_aarch64=helper_aarch64,
                )
            self.assertEqual(installer.read_bytes(), b"installer")
            _assert_sidecar_digest(self, installer, digest)
            stage_cmd, stage_env = runs[0]
            for key in ambient:
                self.assertNotIn(key, stage_env)
            self.assertIn("--ssh-plugin", stage_cmd)
            self.assertIn(str(bin_dir / "pa-workspace-ssh.exe"), stage_cmd)
            self.assertIn("--helper-x86-64", stage_cmd)
            self.assertIn(str(helper_x86), stage_cmd)
            self.assertIn("--helper-aarch64", stage_cmd)
            self.assertIn(str(helper_aarch64), stage_cmd)
            self.assertIn("--deepseek-plugin", stage_cmd)
            self.assertIn(str(bin_dir / "pa-provider-deepseek.exe"), stage_cmd)
            self.assertIn("--openai-oauth-plugin", stage_cmd)
            self.assertIn("--coding-plans-plugin", stage_cmd)
            self.assertIn(str(bin_dir / "pa-provider-openai-oauth.exe"), stage_cmd)
            self.assertIn(str(bin_dir / "pa-provider-coding-plans.exe"), stage_cmd)
            self.assertIn("--browser-plugin", stage_cmd)
            self.assertIn(str(bin_dir / "pa-browser.exe"), stage_cmd)

    def test_rc_version_rejects_leading_v_and_stable(self) -> None:
        pack_mod = _load_module("pack_windows_rc_test", PACK_SCRIPT)
        with self.assertRaises(pack_mod.PackError):
            pack_mod._resolve_version(REPO_ROOT, "v0.3.0-rc.1")
        with self.assertRaises(pack_mod.PackError):
            pack_mod._resolve_version(REPO_ROOT, "0.3.0")

    def test_recheck_head_fails_when_head_changes(self) -> None:
        pack_mod = _load_module("pack_windows_head_test", PACK_SCRIPT)
        with mock.patch.object(pack_mod, "_run_capture", return_value="b" * 40 + "\n"):
            with self.assertRaisesRegex(pack_mod.PackError, "HEAD changed"):
                pack_mod._recheck_head(REPO_ROOT, "a" * 40, "during test")
        with mock.patch.object(pack_mod, "_run_capture", return_value="a" * 40 + "\n"):
            pack_mod._recheck_head(REPO_ROOT, "a" * 40, "during test")

    def test_auto_build_linux_helpers_uses_rust_lld_for_installed_musl_targets(self) -> None:
        pack_mod = _load_module("pack_windows_auto_helper_test", PACK_SCRIPT)
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            (root / "crates" / "pa-remote-helper").mkdir(parents=True)
            (root / "crates" / "pa-remote-helper" / "Cargo.toml").write_text(
                '[package]\nname = "pa-remote-helper"\n', encoding="utf-8"
            )
            fake_lld = root / "rust-lld.exe"
            fake_lld.write_bytes(b"lld")
            target_dir = root / "target"
            calls: list[tuple[list[str], dict[str, str]]] = []

            def fake_run(cmd, cwd=None, env=None, check=False):
                calls.append((list(cmd), dict(env or {})))
                triple = cmd[cmd.index("--target") + 1]
                out = target_dir / triple / "release" / "pa-helper"
                out.parent.mkdir(parents=True, exist_ok=True)
                out.write_bytes(b"\x7fELF-helper")
                return subprocess.CompletedProcess(cmd, 0)

            # Missing aarch64 musl target fails before invoking Cargo.
            with mock.patch.object(pack_mod, "_find_rust_lld", return_value=fake_lld), \
                 mock.patch.object(
                     pack_mod,
                     "_installed_rustup_targets",
                     return_value={"x86_64-unknown-linux-musl"},
                 ), \
                 mock.patch.object(pack_mod, "_cargo_target_directory", return_value=target_dir), \
                 mock.patch.object(pack_mod.subprocess, "run", side_effect=fake_run):
                with self.assertRaisesRegex(pack_mod.PackError, "rustup target add aarch64-unknown-linux-musl"):
                    pack_mod._auto_build_linux_helpers(
                        root, None, None, debug=False, version="0.2.5"
                    )
            self.assertEqual(calls, [])

            # When both musl targets are installed, both helpers are built with rust-lld.
            with mock.patch.object(pack_mod, "_find_rust_lld", return_value=fake_lld), \
                 mock.patch.object(
                     pack_mod,
                     "_installed_rustup_targets",
                     return_value={
                         "x86_64-unknown-linux-musl",
                         "aarch64-unknown-linux-musl",
                     },
                 ), \
                 mock.patch.object(pack_mod, "_cargo_target_directory", return_value=target_dir), \
                 mock.patch.object(pack_mod.subprocess, "run", side_effect=fake_run):
                h_x86, h_arm = pack_mod._auto_build_linux_helpers(
                    root, None, None, debug=False, version="0.2.5"
                )
            self.assertIsNotNone(h_x86)
            self.assertIsNotNone(h_arm)
            self.assertTrue(h_x86.is_file())
            self.assertTrue(h_arm.is_file())
            self.assertEqual(len(calls), 2)
            triples = [cmd[cmd.index("--target") + 1] for cmd, _env in calls]
            self.assertEqual(
                triples,
                ["x86_64-unknown-linux-musl", "aarch64-unknown-linux-musl"],
            )
            cmd, env = calls[0]
            self.assertIn("pa-remote-helper", cmd)
            self.assertEqual(
                env["CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER"], str(fake_lld)
            )
            self.assertIn(
                "linker-flavor=ld.lld",
                env["CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_RUSTFLAGS"],
            )
            self.assertEqual(env["PA_BUILD_VERSION"], "0.2.5")
            self.assertEqual(
                calls[1][1]["CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER"],
                str(fake_lld),
            )

    def test_linux_only_requires_linux_host(self) -> None:
        pack_mod = _load_module("pack_windows_linux_only_test", PACK_SCRIPT)
        stderr = StringIO()
        with mock.patch.dict(os.environ, {"PA_LINUX_BUILD_HOST": ""}), \
             redirect_stderr(stderr):
            code = pack_mod.main(["--linux-only"], root=REPO_ROOT)
        self.assertEqual(code, 1)
        self.assertIn("--linux-host", stderr.getvalue())


if __name__ == "__main__":
    unittest.main()
