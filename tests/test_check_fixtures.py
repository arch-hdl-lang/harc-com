#!/usr/bin/env python3
import unittest
from check_fixtures import ROOT, accepted, cases


class FixtureChecks(unittest.TestCase):
    def test_every_fixture_has_a_case(self):
        planned = cases()
        covered = {name for names, _ in planned for name in names}
        self.assertEqual(covered, {p.name for p in (ROOT / "tests/fixtures").glob("*.harc")})
        self.assertIn((["counter_test.harc", "counter_test_props.harc"], None), planned)
        self.assertTrue(any("async_fifo_test.harc" in names and "async_fifo_domains.harc" in names for names, _ in planned))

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
