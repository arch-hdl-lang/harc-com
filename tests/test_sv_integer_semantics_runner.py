"""Check that the #941 comparison fails closed on bad transcripts."""
from pathlib import Path
import sys
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / 'scripts'))
from test_sv_integer_semantics import compare_cases, parse_cases


class SvIntegerSemanticsRunnerTests(unittest.TestCase):
    def test_pair_compares_full_width_and_all_bits(self):
        reference = parse_cases('CASE wide 65 10000000000000000')
        capture = '[cycle:0 INFO] CASE wide 65 10000000000000000'
        compare_cases('pair', reference, parse_cases(capture, harc=True))
        for wrong in (
            capture.replace('10000000000000000', '0'),
            capture.replace(' 65 ', ' 128 '),
            '',
            capture + '\n[cycle:0 INFO] CASE extra 8 0',
        ):
            with self.subTest(wrong=wrong), self.assertRaisesRegex(RuntimeError, 'pair mismatch'):
                compare_cases('pair', reference, parse_cases(wrong, harc=True))

    def test_parser_rejects_malformed_or_out_of_width_results(self):
        for row in ('CASE a 8', 'CASE a 8 0x', 'CASE a 8 ffz', 'CASE a 8 -1',
                    'CASE a 0 0', 'CASE a 8 100', 'CASE a 8 00\nCASE a 8 01'):
            with self.subTest(row=row), self.assertRaises(RuntimeError):
                parse_cases(row)

    def test_diagnostics_cannot_supply_harc_records(self):
        self.assertEqual(parse_cases('CASE a 8 ff\n[cycle:0 WARN] CASE a 8 ff', harc=True), {})


if __name__ == '__main__':
    unittest.main()
