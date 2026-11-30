import unittest

from scripts import verify_local


class VerifyLocalPlanTests(unittest.TestCase):
    def test_fast_covers_format_lint_and_docs(self):
        labels = [label for label, _ in verify_local.profile_commands("fast")]
        self.assertEqual(labels, ["fmt", "clippy", "docs"])

    def test_unit_covers_rust_webui_and_python(self):
        labels = [label for label, _ in verify_local.profile_commands("unit")]
        self.assertEqual(labels, ["rust all-targets", "webui frontend", "python scripts"])

    def test_browser_profile_is_harness_only_and_not_empty(self):
        commands = verify_local.profile_commands("browser")
        self.assertEqual(len(commands), 1)
        self.assertIn("browser harness unit", commands[0][0])
        self.assertGreater(len(commands[0][1]), 4)
        self.assertTrue(all("test_browser_smoke" in part for part in commands[0][1] if part.startswith("scripts.")))

    def test_all_expands_in_order_without_duplicates(self):
        self.assertEqual(verify_local.selected_profiles(["all"]), list(verify_local.PROFILES))
        self.assertEqual(
            verify_local.selected_profiles(["unit", "fast", "unit"]),
            ["unit", "fast"],
        )

    def test_unknown_profile_is_rejected(self):
        with self.assertRaises(ValueError):
            verify_local.profile_commands("nope")
        with self.assertRaises(ValueError):
            verify_local.selected_profiles(["nope"])


if __name__ == "__main__":
    unittest.main()
