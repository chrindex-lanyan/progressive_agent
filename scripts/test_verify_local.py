import sys
import unittest
from contextlib import redirect_stderr, redirect_stdout
from io import StringIO
from unittest.mock import patch

from scripts import verify_local


class VerifyLocalPlanTests(unittest.TestCase):
    def test_fast_covers_format_lint_and_docs(self):
        labels = [label for label, _ in verify_local.profile_commands("fast")]
        self.assertEqual(labels, ["fmt", "clippy", "docs"])

    def test_unit_covers_rust_webui_and_python(self) -> None:
        commands = dict(verify_local.profile_commands("unit"))
        self.assertEqual(
            list(commands),
            ["rust all-targets", "webui frontend", "webui rendering", "python scripts", "python deepseek example"],
        )
        self.assertEqual(commands["webui rendering"], ["node", str(verify_local.ROOT / "scripts/test_ui_rendering.js")])
        self.assertEqual(
            commands["python deepseek example"],
            [sys.executable, "-B", str(verify_local.ROOT / "examples/plugins/python-deepseek/test_plugin.py")],
        )

    def test_optional_keeps_its_rust_steps(self) -> None:
        labels = [label for label, _ in verify_local.profile_commands("optional")]
        self.assertEqual(labels, ["rust include-ignored"])

    def test_retired_plugin_profiles_are_rejected(self) -> None:
        for profile in ("optional-docs", "optional-office"):
            with self.subTest(profile=profile):
                self.assertNotIn(profile, verify_local.PROFILES)
                with self.assertRaises(ValueError):
                    verify_local.profile_commands(profile)

    def test_browser_profile_is_harness_only_and_not_empty(self):
        commands = verify_local.profile_commands("browser")
        self.assertEqual(len(commands), 1)
        self.assertIn("browser harness unit", commands[0][0])
        self.assertEqual(commands[0][1][-5:], ["discover", "-s", "scripts", "-p", "test_browser_smoke*.py"])

    def test_all_expands_in_order_without_enabling_opt_in_profiles(self) -> None:
        standard = ["fast", "unit", "browser", "optional"]
        self.assertEqual(verify_local.selected_profiles(["all"]), standard)
        self.assertEqual(
            verify_local.selected_profiles(["portable", "all", "unit", "portable"]),
            [*standard, "portable"],
        )
        self.assertEqual(
            verify_local.selected_profiles(["unit", "fast", "unit"]),
            ["unit", "fast"],
        )

    def test_all_dry_run_keeps_coverage_without_duplicate_steps(self):
        stdout = StringIO()
        with redirect_stdout(stdout), patch.object(verify_local.subprocess, "run") as run:
            self.assertEqual(verify_local.main(["--profile", "all", "--dry-run"]), 0)
        run.assert_not_called()
        plan = stdout.getvalue()
        self.assertIn("[browser] covered by unit", plan)
        self.assertNotIn("[browser] browser harness unit:", plan)
        self.assertIn("[unit] python scripts:", plan)
        self.assertIn("[optional] rust ignored only:", plan)
        self.assertIn("-- --ignored --test-threads=2", plan)
        self.assertNotIn("--include-ignored", plan)
        self.assertIn("dry run: 9 steps in 3 profile(s)", plan)

    def test_mixed_run_filters_overlap_even_when_unit_is_last_and_reports_failure(self):
        def launch(command, **_kwargs):
            return verify_local.subprocess.CompletedProcess(command, 7 if "--ignored" in command else 0)

        stdout, stderr = StringIO(), StringIO()
        with (redirect_stdout(stdout), redirect_stderr(stderr),
              patch.object(verify_local.subprocess, "run", side_effect=launch) as run):
            status = verify_local.main(["--profile", "browser", "--profile", "optional",
                                        "--profile", "unit", "--profile", "browser"])
        expected = [command for _, command in verify_local.profile_commands("optional")]
        expected[0] = ["--ignored" if arg == "--include-ignored" else arg for arg in expected[0]]
        expected.extend(command for _, command in verify_local.profile_commands("unit"))
        self.assertEqual([call.args[0] for call in run.call_args_list], expected)
        self.assertEqual(status, 1)
        self.assertIn("rust ignored only: FAILED (7)", stderr.getvalue())
        self.assertIn("1 of 6 steps failed", stderr.getvalue())

    def test_without_unit_retains_browser_and_inclusive_rust(self):
        stdout = StringIO()
        with redirect_stdout(stdout), patch.object(verify_local.subprocess, "run") as run:
            self.assertEqual(verify_local.main(["--profile", "browser", "--profile", "optional", "--dry-run"]), 0)
        run.assert_not_called()
        plan = stdout.getvalue()
        self.assertIn("[browser] browser harness unit:", plan)
        self.assertIn("[optional] rust include-ignored:", plan)
        self.assertIn("-- --include-ignored --test-threads=2", plan)
        self.assertIn("dry run: 2 steps in 2 profile(s)", plan)

    def test_unknown_profile_is_rejected(self):
        with self.assertRaises(ValueError):
            verify_local.profile_commands("nope")
        with self.assertRaises(ValueError):
            verify_local.selected_profiles(["nope"])

    def test_default_rust_target_selects_platform_triple_and_respects_override(self):
        self.assertEqual(
            verify_local.default_rust_target(system="Linux", machine="x86_64", env={}),
            "x86_64-unknown-linux-musl",
        )
        self.assertEqual(
            verify_local.default_rust_target(system="Linux", machine="aarch64", env={}),
            "aarch64-unknown-linux-musl",
        )
        self.assertEqual(
            verify_local.default_rust_target(system="Windows", machine="AMD64", env={}),
            "x86_64-pc-windows-msvc",
        )
        self.assertEqual(
            verify_local.default_rust_target(
                system="Linux",
                machine="x86_64",
                env={"CARGO_BUILD_TARGET": "x86_64-unknown-linux-gnu"},
            ),
            "x86_64-unknown-linux-gnu",
        )
        self.assertIsNone(verify_local.default_rust_target(system="Darwin", machine="arm64", env={}))

        fast_win = dict(verify_local.profile_commands("fast", rust_target="x86_64-pc-windows-msvc"))
        self.assertIn("--target", fast_win["clippy"])
        self.assertEqual(
            fast_win["clippy"][fast_win["clippy"].index("--target") + 1],
            "x86_64-pc-windows-msvc",
        )
        unit_linux = dict(verify_local.profile_commands("unit", rust_target="x86_64-unknown-linux-musl"))
        self.assertEqual(
            unit_linux["rust all-targets"][unit_linux["rust all-targets"].index("--target") + 1],
            "x86_64-unknown-linux-musl",
        )


if __name__ == "__main__":
    unittest.main()
