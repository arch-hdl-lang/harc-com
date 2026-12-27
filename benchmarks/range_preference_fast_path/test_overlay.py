import unittest
from unittest.mock import patch

from overlay import BODY, PREFERENCE, REPLACEMENT, fingerprint, specialize


def solver(name, fields, extra=""):
    candidates = "_harc_preferences.push_back(candidate);\n" * fields
    return (
        "auto _harc_rt_generated_solver = [&]() -> harc_rt::random::HarcSolveStatus {\n"
        "HarcZ3ContextLease lease(_solver_site_123_z3_context);\n"
        f'const auto plan = {{"{name}", 456ULL, 1}};\n'
        f"{extra}\n{candidates}{PREFERENCE}\n"
        "};\nauto _harc_rt_solve_status = solve();\n"
    )


class RangeOverlayTests(unittest.TestCase):
    def setUp(self):
        self.wide = solver("WideRanges", 2)
        self.extreme = solver("ExtremeRanges", 3)
        self.unselected = solver(
            "UniqueRange", 1, "harc_unique_values(history);"
        ) + solver("ConflictRange", 2, "_s.add(a == b);")

        audited = {}
        for name, count, text in (
            ("WideRanges", 2, self.wide),
            ("ExtremeRanges", 3, self.extreme),
        ):
            body = BODY.search(text)[0]
            audited[name] = (count, fingerprint(body, name))
        override = patch("overlay.SITES", audited)
        override.start()
        self.addCleanup(override.stop)

    def test_unreviewed_hard_assertion_fails(self):
        suspect = solver("WideRanges", 2, "_s.add(a == b);")
        with self.assertRaisesRegex(ValueError, "generated solver changed"):
            specialize(suspect + self.extreme)

    def test_only_audited_sites_are_changed(self):
        result = specialize(self.wide + self.extreme + self.unselected)
        self.assertTrue(result.endswith(self.unselected))
        self.assertEqual(result.count(REPLACEMENT), 2)

    def test_relocation_identifiers_do_not_change_eligibility(self):
        moved = self.wide.replace("_site_123", "_site_999").replace("456ULL", "654ULL")
        self.assertEqual(specialize(moved + self.extreme).count(REPLACEMENT), 2)

    def test_requires_both_sites_once(self):
        for source in (self.wide, self.wide + self.extreme + self.extreme):
            with self.subTest(source=source), self.assertRaises(ValueError):
                specialize(source)

    def test_unexpected_preference_count_and_uniqueness_fail(self):
        for suspect in (
            solver("WideRanges", 1),
            solver("WideRanges", 2, "harc_unique_values(history);"),
        ):
            with self.subTest(suspect=suspect), self.assertRaises(ValueError):
                specialize(suspect + self.extreme)


if __name__ == "__main__":
    unittest.main()
