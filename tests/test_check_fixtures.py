#!/usr/bin/env python3
import unittest
import tempfile
from pathlib import Path
from subprocess import CompletedProcess
from unittest.mock import patch
from check_fixtures import ROOT, accepted, cases, format_fixtures


class FixtureChecks(unittest.TestCase):
    def test_every_fixture_has_a_case(self):
        planned = cases()
        covered = {name for names, _ in planned for name in names}
        self.assertEqual(covered, {p.name for p in (ROOT / "tests/fixtures").glob("*.harc")})
        self.assertIn((["counter_test.harc", "counter_test_props.harc"], None), planned)
        self.assertTrue(any("async_fifo_test.harc" in names and "async_fifo_domains.harc" in names for names, _ in planned))

    def test_round_trip_checks_both_formatter_results_and_preserves_paths(self):
        for first_status, second_status, second_text, expected in [
            (0, 0, "formatted", 0),
            (1, 0, "formatted", 1),
            (0, 1, "formatted", 1),
            (0, 0, "different", 1),
        ]:
            with tempfile.TemporaryDirectory() as directory:
                root = Path(directory)
                source = root / "source"
                source.mkdir()
                (source / "entry.harc").write_text("original")
                (source / "nested").mkdir()
                (source / "nested/Library.harc").write_text("library")
                outputs = [CompletedProcess([], first_status, "formatted", ""), CompletedProcess([], second_status, second_text, "")]
                with patch("check_fixtures.subprocess.run", side_effect=outputs), patch("builtins.print"):
                    self.assertEqual(format_fixtures("harc", source, root / "formatted"), expected)
                self.assertEqual((root / "formatted/nested/Library.harc").read_text(), "library")

    def test_negative_cases_require_the_expected_diagnostic(self):
        diagnostic = "E_NAME: unknown identifier `sb`"
        self.assertFalse(accepted(0, diagnostic, diagnostic))
        self.assertFalse(accepted(1, "parse error", diagnostic))
        self.assertFalse(accepted(-11, diagnostic, diagnostic))
        self.assertFalse(accepted(101, diagnostic, diagnostic))
        self.assertTrue(accepted(1, "E_NAME: unknown identifier\n│ `sb`", diagnostic))
        self.assertFalse(accepted(1, diagnostic, None))
        self.assertTrue(accepted(0, "ok", None))


if __name__ == "__main__":
    unittest.main()
