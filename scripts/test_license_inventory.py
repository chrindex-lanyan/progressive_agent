#!/usr/bin/env python3
"""Offline regressions; generated fixtures are temporary. The repository graph test
requires the locked Cargo cache (set CARGO_HOME when using the project-local cache).
"""
import contextlib
import copy
import hashlib
import io
import json
import os
from pathlib import Path
import tarfile
import tempfile
import tomllib
import unittest
from unittest import mock

try:
    from . import license_inventory as inv
except ImportError:  # unittest discovery and direct script execution
    import license_inventory as inv


class InventoryTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.home = Path(self.temp.name).resolve()
        self.root = self.home / "repo"
        self.root.mkdir()
        self.previous = Path.cwd()
        os.chdir(self.root)
        self.addCleanup(os.chdir, self.previous)
        (self.root / "Cargo.toml").write_text('[package]\nname="app"\nversion="1.0.0"\n')
        (self.root / "Cargo.lock").write_text("fixture lock\n")
        (self.root / inv.NOTICES_NAME).write_bytes(b"root notice sentinel")
        old = self.root / inv.BASE_REL / "old-license"
        old.parent.mkdir(parents=True)
        old.write_bytes(b"old license sentinel")
        self.crate = self.home / "crate"
        self.crate.mkdir()
        (self.crate / "Cargo.toml").write_text("fixture")
        self.text = b"MIT License\nCopyright (c) Example\r\nFull original fixture text.\n"
        (self.crate / "LICENSE").write_bytes(self.text)
        self.relative = inv.BASE_REL + "/example-1.2.3/LICENSE"
        self.metadata = {
            "workspace_members": [], "resolve": {"nodes": [{"id": "example"}]},
            "packages": [{"id": "example", "name": "example", "version": "1.2.3",
                          "license": "MIT", "repository": "https://github.com/example/project",
                          "manifest_path": str(self.crate / "Cargo.toml"),
                          "source": "registry+https://example.invalid/index"}],
        }
        patcher = mock.patch.object(inv, "run_cargo_metadata", return_value=self.metadata)
        self.cargo = patcher.start()
        self.addCleanup(patcher.stop)
        guard = mock.patch.object(inv.subprocess, "run", side_effect=AssertionError("no subprocesses"))
        guard.start()
        self.addCleanup(guard.stop)
        self.output = self.root / "target/license-inventory"
        self.archive = self.home / "licenses.tar.gz"

    def cli(self, *args):
        stdout, stderr = io.StringIO(), io.StringIO()
        with contextlib.redirect_stdout(stdout), contextlib.redirect_stderr(stderr):
            result = inv.main(list(map(str, args)))
        self.log = stdout.getvalue() + stderr.getvalue()
        return result

    def assert_sentinels(self):
        self.assertEqual((self.root / inv.NOTICES_NAME).read_bytes(), b"root notice sentinel")
        self.assertEqual((self.root / inv.BASE_REL / "old-license").read_bytes(), b"old license sentinel")

    def snapshot(self):
        return {str(path.relative_to(self.home)): (path.stat().st_mtime_ns,
                path.read_bytes() if path.is_file() else None)
                for path in self.home.rglob("*")}

    def test_default_output_leaves_repository_materials_untouched(self):
        self.assertEqual(self.cli(), 0, self.log)
        self.assertEqual((self.output / self.relative).read_bytes(), self.text)
        index = inv.load_index(self.output / inv.INDEX_REL)
        self.assertEqual(index["cargo_lock_sha256"], inv.sha256_file(self.root / "Cargo.lock"))
        self.assertEqual(index["packages"][0]["texts"][0]["relative_path"], self.relative)
        self.cargo.assert_called_once_with(self.root)
        self.assertIn(str(self.output), self.log)
        self.assert_sentinels()

    def test_rendered_notices_omit_dead_tmp_reference_paths(self):
        self.assertEqual(self.cli(), 0, self.log)
        notices = (self.output / inv.NOTICES_NAME).read_text(encoding="utf-8")
        self.assertIn("deepseek-harness", notices)
        self.assertIn("hermes-agent", notices)
        self.assertNotIn("tmp/reference", notices)

    def test_generate_rejects_lock_change_during_metadata(self):
        self._assert_metadata_lock_race_rejected()

    def test_export_rejects_lock_change_during_metadata(self):
        self._assert_metadata_lock_race_rejected("--export", self.archive)

    def _assert_metadata_lock_race_rejected(self, *args):
        def old_graph_after_lock_update(root):
            (root / "Cargo.lock").write_bytes(b"updated fixture lock\n")
            return self.metadata

        self.cargo.side_effect = old_graph_after_lock_update
        self.assertEqual(self.cli(*args), 2, self.log)
        self.assertIn("Cargo.lock", self.log)
        self.cargo.assert_called_once_with(self.root)
        self.assertFalse(self.output.exists())
        self.assertFalse(self.archive.exists())
        self.assert_sentinels()

    def test_check_rejects_old_graph_with_new_lock_digest(self):
        self.assertEqual(self.cli(), 0, self.log)
        new_lock = b"updated fixture lock\n"
        index = inv.load_index(self.output / inv.INDEX_REL)
        index["cargo_lock_sha256"] = inv.sha256_bytes(new_lock)
        (self.output / inv.INDEX_REL).write_text(json.dumps(index), encoding="utf-8")
        (self.output / inv.NOTICES_NAME).write_text(inv.render_notices(index), encoding="utf-8")
        after_update = {}

        def old_graph_after_lock_update(root):
            (root / "Cargo.lock").write_bytes(new_lock)
            after_update.update(self.snapshot())
            return self.metadata

        self.cargo.reset_mock()
        self.cargo.side_effect = old_graph_after_lock_update
        self.assertEqual(self.cli("--check"), 2, self.log)
        self.assertIn("Cargo.lock", self.log)
        self.cargo.assert_called_once_with(self.root)
        self.assertEqual(after_update, self.snapshot())
        self.assertNotIn("检查通过", self.log)

    def test_collection_lock_change_is_rejected_in_all_modes(self):
        self.assertEqual(self.cli(), 0, self.log)
        lock = self.root / "Cargo.lock"
        original_lock = lock.read_bytes()
        collect = inv.collect_all

        def changing_collection(metadata):
            result = collect(metadata)
            lock.write_bytes(b"updated during collection\n")
            return result

        for args in ((), ("--export", self.archive), ("--check",)):
            with self.subTest(args=args):
                lock.write_bytes(original_lock)
                self.cargo.reset_mock()
                with mock.patch.object(inv, "collect_all", side_effect=changing_collection):
                    self.assertEqual(self.cli(*args), 2, self.log)
                self.assertIn("Cargo.lock", self.log)
                self.cargo.assert_called_once_with(self.root)
                self.assertFalse(self.archive.exists())
                index = inv.load_index(self.output / inv.INDEX_REL)
                self.assertEqual(index["cargo_lock_sha256"], inv.sha256_bytes(original_lock))

    def test_generate_rechecks_lock_before_index_write(self):
        self._assert_write_lock_race_rejected(self.relative)

    def test_export_rechecks_lock_after_output_writes(self):
        self._assert_write_lock_race_rejected(inv.NOTICES_NAME)

    def _assert_write_lock_race_rejected(self, changed_at):
        self.assertEqual(self.cli(), 0, self.log)
        frozen_sha = inv.sha256_file(self.root / "Cargo.lock")
        write = inv.write_file_if_changed
        written = []

        def changing_write(path, *args):
            result = write(path, *args)
            relative = path.relative_to(self.output).as_posix()
            written.append(relative)
            if relative == changed_at:
                (self.root / "Cargo.lock").write_bytes(b"updated during output write\n")
            return result

        self.cargo.reset_mock()
        with mock.patch.object(inv, "write_file_if_changed", side_effect=changing_write):
            self.assertEqual(self.cli("--export", self.archive), 2, self.log)
        self.assertIn("Cargo.lock", self.log)
        self.cargo.assert_called_once_with(self.root)
        self.assertFalse(self.archive.exists())
        self.assertNotIn("导出归档:", self.log)
        index = inv.load_index(self.output / inv.INDEX_REL)
        self.assertEqual(index["cargo_lock_sha256"], frozen_sha)
        if changed_at == self.relative:
            self.assertNotIn(inv.INDEX_REL, written)

    def test_check_rechecks_lock_after_text_validation(self):
        self.assertEqual(self.cli(), 0, self.log)
        verify = inv.verify_text_files
        after_update = {}

        def changing_verification(*args):
            result = verify(*args)
            (self.root / "Cargo.lock").write_bytes(b"updated during verification\n")
            after_update.update(self.snapshot())
            return result

        self.cargo.reset_mock()
        with mock.patch.object(inv, "verify_text_files", side_effect=changing_verification):
            self.assertEqual(self.cli("--check"), 2, self.log)
        self.assertIn("Cargo.lock", self.log)
        self.cargo.assert_called_once_with(self.root)
        self.assertEqual(after_update, self.snapshot())
        self.assertNotIn("检查通过", self.log)

    def test_custom_relative_and_external_output(self):
        for value in ("generated/materials", self.home / "external"):
            with self.subTest(output=value):
                self.assertEqual(self.cli("--output", value), 0, self.log)
                self.assertEqual(self.cli("--check", "--output", value), 0, self.log)
                self.assertEqual((self.root / value / self.relative).read_bytes(), self.text)
        self.assertFalse(self.output.exists())
        self.assert_sentinels()

    def test_check_is_read_only_even_when_output_is_missing(self):
        before = self.snapshot()
        self.assertEqual(self.cli("--check"), 2)
        self.assertEqual(before, self.snapshot())
        self.assertEqual(self.cli(), 0, self.log)
        before = self.snapshot()
        self.assertEqual(self.cli("--check"), 0, self.log)
        self.assertEqual(before, self.snapshot())
        (self.output / self.relative).write_bytes(b"tampered")
        before = self.snapshot()
        self.assertEqual(self.cli("--check"), 1)
        self.assertEqual(before, self.snapshot())

    def test_export_layout_hashes_extras_and_directory_retained(self):
        self.assertEqual(self.cli(), 0, self.log)
        extra = self.output / inv.BASE_REL / "old-extra"
        extra.write_bytes(b"not in current inventory")
        (self.output / "other-file").write_bytes(b"also excluded")
        self.assertEqual(self.cli("--export", self.archive), 0, self.log)
        prefix = "third-party-licenses/"
        with tarfile.open(self.archive, "r:gz") as tar:
            self.assertEqual(set(tar.getnames()), {prefix + inv.NOTICES_NAME,
                             prefix + inv.INDEX_REL, prefix + self.relative})
            self.assertTrue(all(member.isfile() for member in tar.getmembers()))
            index = json.load(tar.extractfile(prefix + inv.INDEX_REL))
            for text in index["packages"][0]["texts"]:
                data = tar.extractfile(prefix + text["relative_path"]).read()
                self.assertEqual(inv.sha256_bytes(data), text["sha256"])
                self.assertEqual(data, self.text)
            notices = tar.extractfile(prefix + inv.NOTICES_NAME).read().decode()
            self.assertIn("(<" + self.relative + ">)", notices)
            self.assertNotIn("](tmp/", notices)
            self.assertNotIn("tmp/reference", notices)
        self.assertTrue(extra.is_file())
        self.assertTrue((self.output / self.relative).is_file())
        self.assertIn(str(self.archive), self.log)
        self.assert_sentinels()

    def test_existing_archive_and_dangling_symlink_are_refused(self):
        self.archive.write_bytes(b"existing archive")
        self.assertEqual(self.cli("--export", self.archive), 2)
        self.assertEqual(self.archive.read_bytes(), b"existing archive")
        self.archive.unlink()
        self.archive.symlink_to(self.home / "missing")
        self.assertEqual(self.cli("--export", self.archive), 2)
        self.assertTrue(self.archive.is_symlink())
        self.assertFalse(self.output.exists())
        self.cargo.assert_not_called()

    def test_incomplete_manual_review_does_not_export(self):
        self.metadata["packages"][0]["license"] = None
        self.assertEqual(self.cli("--export", self.archive), 1)
        self.assertFalse(self.archive.exists())
        self.assertTrue((self.output / inv.INDEX_REL).is_file())
        self.assertNotIn("导出归档:", self.log)

    def test_output_root_override_symlink_and_escape_are_refused(self):
        link = self.home / "linked"
        link.symlink_to(self.home / "missing", target_is_directory=True)
        for value in (self.root, "/" + str(self.root), self.home, self.root / "third_party", self.root / inv.OVERRIDE_REL,
                      self.root / inv.OVERRIDE_REL / "nested", "target/../escape", link / "nested"):
            with self.subTest(output=value):
                self.assertEqual(self.cli("--output", value), 2, self.log)
        self.cargo.assert_not_called()
        self.assert_sentinels()

    def test_nested_output_symlinks_are_refused(self):
        self.assertEqual(self.cli(), 0, self.log)
        text = self.output / self.relative
        text.unlink()
        text.parent.rmdir()
        text.parent.symlink_to(self.crate, target_is_directory=True)
        self.assertEqual(self.cli("--check"), 1)
        self.assertEqual(self.cli(), 2)
        self.assertEqual((self.crate / "LICENSE").read_bytes(), self.text)

    def test_export_rechecks_hashes_and_cleans_failed_archive(self):
        self.assertEqual(self.cli(), 0, self.log)
        index = inv.load_index(self.output / inv.INDEX_REL)
        (self.output / self.relative).write_bytes(b"tampered")
        with self.assertRaises(inv.InventoryError):
            inv.export_archive(self.output, index, self.archive)
        self.assertFalse(self.archive.exists())
        with mock.patch.object(inv.tarfile.TarFile, "addfile", side_effect=OSError("fixture")):
            self.assertEqual(self.cli("--export", self.archive), 2)
        self.assertFalse(self.archive.exists())
        self.assertEqual(list(self.home.glob(".license-export-*")), [])
        self.assertNotIn("导出归档:", self.log)

    def test_concurrent_archive_creation_cannot_be_clobbered(self):
        def competing_writer(source, destination):
            Path(destination).write_bytes(b"winner")
            raise FileExistsError("fixture race")
        with mock.patch.object(inv.os, "link", side_effect=competing_writer):
            self.assertEqual(self.cli("--export", self.archive), 2)
        self.assertEqual(self.archive.read_bytes(), b"winner")
        self.assertEqual(list(self.home.glob(".license-export-*")), [])
        self.assertNotIn("导出归档:", self.log)

    def test_check_and_export_are_mutually_exclusive(self):
        with self.assertRaises(SystemExit) as raised:
            self.cli("--check", "--export", self.archive)
        self.assertEqual(raised.exception.code, 2)
        self.cargo.assert_not_called()

    def test_original_text_validation_and_pinned_override_remain_enforced(self):
        license_path = self.crate / "LICENSE"
        for invalid in (b"\xff", b"nul\x00byte", b" "):
            license_path.write_bytes(invalid)
            self.assertIsNotNone(inv.read_license_text(license_path, self.crate)[1])
        license_path.unlink()
        relative = inv.OVERRIDE_REL + "/example-1.2.3/LICENSE"
        path = self.root / relative
        path.parent.mkdir(parents=True)
        path.write_bytes(self.text)
        url = "https://github.com/example/project/blob/" + "a" * 40 + "/LICENSE"
        document = {"schema_version": 1, "packages": [{"name": "example", "version": "1.2.3",
                    "declared_spdx": "MIT", "reason": "fixture reviewed", "evidence_urls": [url],
                    "texts": [{"relative_path": relative, "url": url,
                               "sha256": inv.sha256_bytes(self.text)}]}]}
        override_index = self.root / inv.OVERRIDE_INDEX_REL
        override_index.write_text(json.dumps(document))
        self.assertEqual(self.cli("--output", self.home / "override-output"), 0, self.log)
        self.assertEqual(self.cli("--check", "--output", self.home / "override-output"), 0, self.log)
        for mutation in ("hash", "pin", "spdx", "repository"):
            changed = copy.deepcopy(document)
            if mutation == "hash":
                changed["packages"][0]["texts"][0]["sha256"] = "0" * 64
            elif mutation == "pin":
                changed["packages"][0]["evidence_urls"] = [url.replace("a" * 40, "main")]
            elif mutation == "spdx":
                changed["packages"][0]["declared_spdx"] = "Apache-2.0"
            else:
                self.metadata["packages"][0]["repository"] = "https://github.com/other/repo"
            override_index.write_text(json.dumps(changed))
            self.assertEqual(self.cli(), 2, self.log)
            if mutation == "spdx":
                self.assertIn("SPDX", self.log)

    def test_override_never_replaces_existing_crate_text(self):
        relative = inv.OVERRIDE_REL + "/example-1.2.3/LICENSE"
        replacement = b"replacement must never override the crate text\n"
        path = self.root / relative
        path.parent.mkdir(parents=True)
        path.write_bytes(replacement)
        url = "https://github.com/example/project/blob/" + "a" * 40 + "/LICENSE"
        document = {"schema_version": 1, "packages": [{"name": "example", "version": "1.2.3",
                    "declared_spdx": "MIT", "reason": "fixture reviewed", "evidence_urls": [url],
                    "texts": [{"relative_path": relative, "url": url,
                               "sha256": inv.sha256_bytes(replacement)}]}]}
        (self.root / inv.OVERRIDE_INDEX_REL).write_text(json.dumps(document))
        results, _ = inv.collect_all(self.metadata)
        self.assertEqual(len(results), 1)
        self.assertIsNone(results[0].override_source)
        self.assertEqual([text.data for text in results[0].texts], [self.text])

    def test_standard_mpl_exception_is_exact_and_never_replaces_crate_text(self):
        official = (Path(__file__).resolve().parents[1] /
                    "third_party/license-overrides/selectors-0.41.0/LICENSE-MPL-2.0").read_bytes()
        relative = inv.OVERRIDE_REL + "/example-1.2.3/LICENSE-MPL-2.0"
        target = self.root / relative
        target.parent.mkdir(parents=True)
        target.write_bytes(official)
        url = "https://www.mozilla.org/media/MPL/2.0/index.txt"
        evidence = "https://github.com/example/project/blob/" + "a" * 40 + "/lib.rs"
        document = {"schema_version": 1, "packages": [{
            "name": "example", "version": "1.2.3", "declared_spdx": "MPL-2.0",
            "reason": "exact standard text fixture", "evidence_urls": [evidence],
            "texts": [{"relative_path": relative, "url": url, "sha256": inv.sha256_bytes(official)}],
        }]}
        location = self.root / inv.OVERRIDE_INDEX_REL
        location.write_text(json.dumps(document))
        self.metadata["packages"][0]["license"] = "MPL-2.0"
        (self.crate / "LICENSE").unlink()
        results, _ = inv.collect_all(self.metadata)
        self.assertEqual([text.data for text in results[0].texts], [official])
        self.assertIsNotNone(results[0].override_source)
        (self.crate / "LICENSE").write_bytes(self.text)
        results, _ = inv.collect_all(self.metadata)
        self.assertEqual([text.data for text in results[0].texts], [self.text])
        self.assertIsNone(results[0].override_source)
        for mutation in ("spdx", "url", "hash", "evidence"):
            with self.subTest(mutation=mutation):
                changed = copy.deepcopy(document)
                package = changed["packages"][0]
                if mutation == "spdx":
                    package["declared_spdx"] = "MIT"
                elif mutation == "url":
                    package["texts"][0]["url"] = url + "?download=1"
                elif mutation == "hash":
                    package["texts"][0]["sha256"] = "0" * 64
                else:
                    package["evidence_urls"] = [url]
                location.write_text(json.dumps(changed))
                with self.assertRaises(inv.InventoryError):
                    inv.collect_all(self.metadata)

    def test_repository_overrides_keep_exact_reviewed_texts(self):
        root = Path(__file__).resolve().parents[1]
        expected = {
            ("r-efi", "5.3.0"): {
                "AUTHORS": "ff92bed461f50338dd703a9ba9aee496a425957873df1d91192776e4bdf5dda7"
            },
            ("r-efi", "6.0.0"): {
                "AUTHORS": "d027e91dbc9cdbb2f1190068e498bd6b61cff022b6a032b191021ba658d96111"
            },
            ("winapi-i686-pc-windows-gnu", "0.4.0"): {
                "LICENSE-MIT": "5b19674a1db628a475850a131956ed49521b744e3dda8f5a94141f9aba681219",
                "LICENSE-APACHE": "b40930bbcf80744c86c46a12bc9da056641d722716c378f5659b9e555ef833e1",
            },
            ("winapi-x86_64-pc-windows-gnu", "0.4.0"): {
                "LICENSE-MIT": "5b19674a1db628a475850a131956ed49521b744e3dda8f5a94141f9aba681219",
                "LICENSE-APACHE": "b40930bbcf80744c86c46a12bc9da056641d722716c378f5659b9e555ef833e1",
            },
        }
        expected_urls = {
            ("r-efi", "5.3.0"): [
                "https://github.com/r-efi/r-efi/blob/97b55bed1c2c91dcbf787674849f05337ff80b33/Cargo.toml",
                "https://github.com/r-efi/r-efi/blob/97b55bed1c2c91dcbf787674849f05337ff80b33/README.md",
                "https://raw.githubusercontent.com/r-efi/r-efi/97b55bed1c2c91dcbf787674849f05337ff80b33/AUTHORS",
            ],
            ("r-efi", "6.0.0"): [
                "https://github.com/r-efi/r-efi/blob/7e1b0322d31d625f81a5656096330934f9cd835d/Cargo.toml",
                "https://github.com/r-efi/r-efi/blob/7e1b0322d31d625f81a5656096330934f9cd835d/README.md",
                "https://raw.githubusercontent.com/r-efi/r-efi/7e1b0322d31d625f81a5656096330934f9cd835d/AUTHORS",
            ],
            ("winapi-i686-pc-windows-gnu", "0.4.0"): [
                "https://github.com/retep998/winapi-rs/blob/9497609ef44cc9bcd16cd2411c0ee6ccaf5483aa/i686/Cargo.toml",
                "https://github.com/retep998/winapi-rs/commit/9497609ef44cc9bcd16cd2411c0ee6ccaf5483aa",
                "https://github.com/retep998/winapi-rs/commit/fa4e2c5a6dc495c71e6031bdde2e52870ebf6fdf",
                "https://raw.githubusercontent.com/retep998/winapi-rs/9497609ef44cc9bcd16cd2411c0ee6ccaf5483aa/LICENSE-MIT",
                "https://raw.githubusercontent.com/retep998/winapi-rs/9497609ef44cc9bcd16cd2411c0ee6ccaf5483aa/LICENSE-APACHE",
            ],
            ("winapi-x86_64-pc-windows-gnu", "0.4.0"): [
                "https://github.com/retep998/winapi-rs/blob/9497609ef44cc9bcd16cd2411c0ee6ccaf5483aa/x86_64/Cargo.toml",
                "https://github.com/retep998/winapi-rs/commit/9497609ef44cc9bcd16cd2411c0ee6ccaf5483aa",
                "https://github.com/retep998/winapi-rs/commit/fa4e2c5a6dc495c71e6031bdde2e52870ebf6fdf",
                "https://raw.githubusercontent.com/retep998/winapi-rs/9497609ef44cc9bcd16cd2411c0ee6ccaf5483aa/LICENSE-MIT",
                "https://raw.githubusercontent.com/retep998/winapi-rs/9497609ef44cc9bcd16cd2411c0ee6ccaf5483aa/LICENSE-APACHE",
            ],
        }
        manifest_audits = {
            ("winapi-i686-pc-windows-gnu", "0.4.0"): {
                "local_file": "Cargo.toml.orig",
                "local_sha256": "5257d6f5283ab052b6af51f578a8c74e14c31deb53a7c6cd9e6fa16135d57eb3",
                "historical_asserted_upstream_sha256": "5257d6f5283ab052b6af51f578a8c74e14c31deb53a7c6cd9e6fa16135d57eb3",
                "historical_review_commit": "13e1dd9dd89b0621453830a7125ef1f8a660d129",
                "historical_review_commit_time": "2026-11-01T17:16:08+08:00",
                "live_recheck_attempted_at": "2026-11-05",
                "live_recheck_result": "unavailable_connection_reset; historical evidence retained",
            },
            ("winapi-x86_64-pc-windows-gnu", "0.4.0"): {
                "local_file": "Cargo.toml.orig",
                "local_sha256": "d158846cdb1259d606bfbeb050e386484cb18f14db41478568114eddb76ec43e",
                "historical_asserted_upstream_sha256": "d158846cdb1259d606bfbeb050e386484cb18f14db41478568114eddb76ec43e",
                "historical_review_commit": "13e1dd9dd89b0621453830a7125ef1f8a660d129",
                "historical_review_commit_time": "2026-11-01T17:16:08+08:00",
                "live_recheck_attempted_at": "2026-11-05",
                "live_recheck_result": "unavailable_connection_reset; historical evidence retained",
            },
        }
        expected[("selectors", "0.41.0")] = {
            "LICENSE-MPL-2.0": "3f3d9e0024b1921b067d6f7f88deb4a60cbe7a78e76c64e3f1d7fc3b779b9d04",
            "NOTICE": "766674381e88a468d55e07de3596987391cf0e8beebe51baf4fddf11078785b3",
        }
        expected_urls[("selectors", "0.41.0")] = [
            "https://github.com/servo/stylo/blob/34d25f741765a0bdb894f8271852e633299352d8/selectors/Cargo.toml",
            "https://github.com/servo/stylo/blob/34d25f741765a0bdb894f8271852e633299352d8/selectors/lib.rs",
            "https://www.mozilla.org/media/MPL/2.0/index.txt",
            "https://raw.githubusercontent.com/servo/stylo/34d25f741765a0bdb894f8271852e633299352d8/selectors/lib.rs",
        ]
        expected[('delegate', '0.13.5')] = {'LICENSE-MIT': 'be7ee8aa49dc586023669a0c600a0536fce6a9f61264a53a67cdd842564ed899', 'LICENSE-APACHE': 'b40930bbcf80744c86c46a12bc9da056641d722716c378f5659b9e555ef833e1'}
        expected_urls[('delegate', '0.13.5')] = ['https://github.com/kobzol/rust-delegate/blob/b129d4cbf4cc499eff7743365dcb0fe5d8d2e820/Cargo.toml', 'https://raw.githubusercontent.com/kobzol/rust-delegate/b129d4cbf4cc499eff7743365dcb0fe5d8d2e820/LICENSE-MIT', 'https://raw.githubusercontent.com/kobzol/rust-delegate/b129d4cbf4cc499eff7743365dcb0fe5d8d2e820/LICENSE-APACHE']
        expected[('pageant', '0.2.5')] = {'LICENSE.txt': 'cfc7749b96f63bd31c3c42b5c471bf756814053e847c10f3eb003417bc523d30'}
        expected_urls[('pageant', '0.2.5')] = ['https://github.com/warp-tech/russh/blob/183a22e8f8f490fa09b6eb7bd044ef99d8c4414f/pageant/Cargo.toml', 'https://github.com/warp-tech/russh/blob/183a22e8f8f490fa09b6eb7bd044ef99d8c4414f/Cargo.toml', 'https://raw.githubusercontent.com/warp-tech/russh/183a22e8f8f490fa09b6eb7bd044ef99d8c4414f/LICENSE.txt']
        expected[('russh', '0.66.1')] = {'LICENSE.txt': 'cfc7749b96f63bd31c3c42b5c471bf756814053e847c10f3eb003417bc523d30'}
        expected_urls[('russh', '0.66.1')] = ['https://github.com/warp-tech/russh/blob/047b5ae8b3dfa49fa1d5dd4d01bf32c5aef8c57d/russh/Cargo.toml', 'https://github.com/warp-tech/russh/blob/047b5ae8b3dfa49fa1d5dd4d01bf32c5aef8c57d/Cargo.toml', 'https://raw.githubusercontent.com/warp-tech/russh/047b5ae8b3dfa49fa1d5dd4d01bf32c5aef8c57d/LICENSE.txt']
        expected[('russh-cryptovec', '0.66.0')] = {'LICENSE.txt': 'cfc7749b96f63bd31c3c42b5c471bf756814053e847c10f3eb003417bc523d30'}
        expected_urls[('russh-cryptovec', '0.66.0')] = ['https://github.com/warp-tech/russh/blob/047b5ae8b3dfa49fa1d5dd4d01bf32c5aef8c57d/cryptovec/Cargo.toml', 'https://github.com/warp-tech/russh/blob/047b5ae8b3dfa49fa1d5dd4d01bf32c5aef8c57d/Cargo.toml', 'https://raw.githubusercontent.com/warp-tech/russh/047b5ae8b3dfa49fa1d5dd4d01bf32c5aef8c57d/LICENSE.txt']
        expected[('russh-util', '0.66.0')] = {'LICENSE.txt': 'cfc7749b96f63bd31c3c42b5c471bf756814053e847c10f3eb003417bc523d30'}
        expected_urls[('russh-util', '0.66.0')] = ['https://github.com/warp-tech/russh/blob/407355ec6e961934e35c0da37ba3a14cf3a40068/russh-util/Cargo.toml', 'https://github.com/warp-tech/russh/blob/407355ec6e961934e35c0da37ba3a14cf3a40068/Cargo.toml', 'https://raw.githubusercontent.com/warp-tech/russh/407355ec6e961934e35c0da37ba3a14cf3a40068/LICENSE.txt']
        self.assertEqual(sum(map(len, expected_urls.values())), 35)
        overrides = inv.load_overrides(root)
        self.assertEqual(set(overrides), set(expected))
        for key, (source, texts) in overrides.items():
            with self.subTest(package=key):
                self.assertEqual(
                    {text.original_filename: text.sha256 for text in texts},
                    expected[key],
                )
                self.assertTrue(source["reason"])
                self.assertEqual(
                    source["evidence_urls"] + [item["url"] for item in source["texts"]],
                    expected_urls[key],
                )
                self.assertEqual(
                    source["index_sha256"],
                    "bca9e18a55549d0fcb20fab451bb09bab601b760b0e325d8836bbcb14f8d2d3f",
                )
                if key in manifest_audits:
                    self.assertEqual(source.get("manifest_audit"), manifest_audits[key])


    def test_manifest_dir_supports_sub_workspace_and_rejects_escape(self):
        sub = self.root / "desktop"
        sub.mkdir()
        (sub / "Cargo.toml").write_text("[workspace]\n", encoding="utf-8")
        (sub / "Cargo.lock").write_bytes(b"desktop lockfile v1\n")
        sub_out = sub / "target" / "license-inventory"
        self.assertEqual(self.cli("--manifest-dir", "desktop"), 0)
        index = inv.load_index(sub_out / inv.INDEX_REL)
        self.assertEqual(index["cargo_lock_sha256"], inv.sha256_file(sub / "Cargo.lock"))
        self.assertEqual(self.cli("--manifest-dir", "desktop", "--check"), 0)
        self.assertEqual(self.cli("--manifest-dir", "../escape"), 2)
        self.assertEqual(self.cli("--manifest-dir", "desktop", "--output", "desktop"), 2)


class RepositoryInventoryTests(unittest.TestCase):
    def test_locked_repository_graph_is_complete(self):
        """Exercise the real offline resolve graph, never a target/ cache index."""
        root = Path(__file__).resolve().parents[1]
        metadata = inv.run_cargo_metadata(root)
        previous = Path.cwd()
        try:
            os.chdir(root)
            results, _ = inv.collect_all(metadata)
        finally:
            os.chdir(previous)
        index = inv.build_index(results, inv.sha256_file(root / "Cargo.lock"))
        resolved = {node["id"] for node in metadata["resolve"]["nodes"]}
        registry = [
            (package["name"], package["version"], package["source"])
            for package in metadata["packages"]
            if package["id"] in resolved
            and isinstance(package.get("source"), str)
            and package["source"].startswith(("registry+", "sparse+"))
        ]
        actual = [(result.record.name, result.record.version, result.record.source)
                  for result in results]
        self.assertTrue(registry)
        self.assertEqual(len(registry), len(set(registry)))
        self.assertEqual(len(actual), len(set(actual)))
        self.assertEqual(set(actual), set(registry))
        with (root / "Cargo.lock").open("rb") as handle:
            locked = tomllib.load(handle)
        lock_registry = [
            (package["name"], package["version"], package["source"])
            for package in locked["package"]
            if isinstance(package.get("source"), str)
            and package["source"].startswith(("registry+", "sparse+"))
        ]
        self.assertEqual(len(lock_registry), len(set(lock_registry)))
        self.assertTrue(set(registry) <= set(lock_registry))
        for result in results:
            with self.subTest(package=(result.record.name, result.record.version)):
                self.assertTrue(result.texts)
                for text in result.texts:
                    self.assertTrue(text.data)
                    self.assertEqual(hashlib.sha256(text.data).hexdigest(), text.sha256)
        self.assertEqual(index["missing_manual_review"], [])
        self.assertEqual(
            {(result.record.name, result.record.version)
             for result in results if result.override_source is not None},
            {
                ("delegate", "0.13.5"),
                ("pageant", "0.2.5"),
                ("r-efi", "5.3.0"),
                ("r-efi", "6.0.0"),
                ("russh", "0.66.1"),
                ("russh-cryptovec", "0.66.0"),
                ("russh-util", "0.66.0"),
                ("selectors", "0.41.0"),
                ("winapi-i686-pc-windows-gnu", "0.4.0"),
                ("winapi-x86_64-pc-windows-gnu", "0.4.0"),
            },
        )


if __name__ == "__main__":
    unittest.main()
