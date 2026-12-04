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
            ["rust all-targets", "webui frontend", "webui rendering", "python scripts", "python deepseek plugin"],
        )
        self.assertEqual(commands["webui rendering"], ["node", str(verify_local.ROOT / "scripts/test_ui_rendering.js")])
        self.assertEqual(
            commands["python deepseek plugin"],
            [sys.executable, "-B", str(verify_local.ROOT / "plugins/python-deepseek/test_plugin.py")],
        )

    def test_optional_keeps_its_rust_and_pdf_steps(self) -> None:
        labels = [label for label, _ in verify_local.profile_commands("optional")]
        self.assertEqual(labels, ["rust include-ignored", "pdf preview worker"])

    def test_opt_in_plugin_profiles_use_current_python(self) -> None:
        for profile, plugin in (("optional-docs", "python-documents"), ("optional-office", "python-office-preview")):
            with self.subTest(profile=profile):
                commands = [command for _, command in verify_local.profile_commands(profile)]
                self.assertEqual(commands, [[sys.executable, "-B", str(verify_local.ROOT / "plugins" / plugin / "test_plugin.py")]])

    def test_browser_profile_is_harness_only_and_not_empty(self):
        commands = verify_local.profile_commands("browser")
        self.assertEqual(len(commands), 1)
        self.assertIn("browser harness unit", commands[0][0])
        self.assertGreater(len(commands[0][1]), 4)
        self.assertTrue(all("test_browser_smoke" in part for part in commands[0][1] if part.startswith("scripts.")))

    def test_all_expands_in_order_without_enabling_opt_in_profiles(self) -> None:
        standard = ["fast", "unit", "browser", "optional"]
        self.assertEqual(verify_local.selected_profiles(["all"]), standard)
        self.assertEqual(
            verify_local.selected_profiles(["optional-office", "all", "unit", "optional-docs", "optional-office"]),
            [*standard, "optional-office", "optional-docs"],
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
        self.assertIn("[optional] pdf preview worker:", plan)
        self.assertNotIn("[optional-office]", plan)
        self.assertIn("dry run: 10 steps in 3 profile(s)", plan)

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
        self.assertIn("1 of 7 steps failed", stderr.getvalue())

    def test_without_unit_retains_browser_and_inclusive_rust(self):
        stdout = StringIO()
        with redirect_stdout(stdout), patch.object(verify_local.subprocess, "run") as run:
            self.assertEqual(verify_local.main(["--profile", "browser", "--profile", "optional", "--dry-run"]), 0)
        run.assert_not_called()
        plan = stdout.getvalue()
        self.assertIn("[browser] browser harness unit:", plan)
        self.assertIn("[optional] rust include-ignored:", plan)
        self.assertIn("-- --include-ignored --test-threads=2", plan)
        self.assertIn("dry run: 3 steps in 2 profile(s)", plan)

    def test_unknown_profile_is_rejected(self):
        with self.assertRaises(ValueError):
            verify_local.profile_commands("nope")
        with self.assertRaises(ValueError):
            verify_local.selected_profiles(["nope"])


if __name__ == "__main__":
    unittest.main()
