#!/usr/bin/env python3
"""Run the #941 SV oracle and optionally compare a HARC simulation against it."""
import argparse
import json
from pathlib import Path
import re
import shutil
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[1]
FIXTURES = ROOT / 'tests/fixtures/sv_integer_semantics'

# Intentional subset of the larger SV oracle, implemented in paired.harc.
# Keeping the inventory here makes missing records on either side errors.
PAIRED_CASES = (
    'issue_shift', 'issue_not', 'issue_nested',
    'narrow_shift', 'narrow_not', 'narrow_nested',
    'signed_logical', 'signed_arithmetic', 'unsigned_arithmetic',
    'signed_negative_count', 'arithmetic_overshift', 'arithmetic_negative_count',
    'arithmetic_widen', 'arithmetic_wide',
    'count64', 'count65', 'count128', 'edge64', 'edge65', 'edge128',
)


def run(argv):
    result = subprocess.run(argv, text=True, stdout=subprocess.PIPE,
                            stderr=subprocess.STDOUT, timeout=180)
    if result.returncode:
        raise RuntimeError(f'{argv!r} failed ({result.returncode}):\n{result.stdout}')
    return result.stdout


def parse_cases(transcript, *, harc=False):
    source = 'HARC' if harc else 'SV'
    actual = {}
    for line in transcript.splitlines():
        if harc:
            entry = re.fullmatch(r'\[cycle:\d+ INFO\] (.*)', line)
            if not entry:
                continue
            line = entry[1]
        fields = line.split()
        if not fields or fields[0] != 'CASE':
            continue
        if len(fields) != 4:
            raise RuntimeError(f'{source}: malformed result: {line}')
        _, name, raw_width, bits = fields
        if name in actual:
            raise RuntimeError(f'{source}: duplicate result: {name}')
        if not re.fullmatch(r'[1-9][0-9]{0,3}', raw_width):
            raise RuntimeError(f'{source}: invalid width: {line}')
        width = int(raw_width)
        # In particular reject X/Z, negative text, and Python integer syntax.
        if not re.fullmatch(r'[0-9a-fA-F]+', bits):
            raise RuntimeError(f'{source}: invalid hexadecimal result: {line}')
        value = int(bits, 16)
        if value.bit_length() > width:
            raise RuntimeError(f'{source}: out-of-width result: {line}')
        actual[name] = {'width': width, 'hex': format(value, f'0{(width+3)//4}x')}
    return actual


def compare_cases(label, expected, actual):
    if actual != expected:
        differences = {name: {'expected': expected.get(name), 'actual': actual.get(name)}
                       for name in sorted(expected.keys() | actual.keys())
                       if expected.get(name) != actual.get(name)}
        raise RuntimeError(f'{label} mismatch:\n{json.dumps(differences, indent=2)}')


def run_sv(simulator, directory):
    source = str(FIXTURES / 'oracle.sv')
    output = str(directory / 'oracle')
    if simulator == 'iverilog':
        run(['iverilog', '-g2012', '-s', 'sv_integer_semantics', '-o', output, source])
        return parse_cases(run(['vvp', output]))
    run(['verilator', '--binary', '--top-module', 'sv_integer_semantics', '-Wno-fatal',
         '--Mdir', str(directory / 'obj'), '-o', output, source])
    return parse_cases(run([output]))


def run_harc(harc, directory):
    output = directory / 'harc'
    run([harc, 'sim', '--integer-semantics', 'sv', '--codegen', 'tbir',
         '--seed', '1', '--verbosity', 'FULL',
         '--top', 'Top', '--test', 'SvIntegerPairedTest',
         '--sv', str(ROOT / 'tests/dut/top_counter.sv'),
         str(FIXTURES / 'paired.harc'), '--outdir', str(output)])
    # Use the runtime log, so build diagnostics cannot impersonate a result.
    return parse_cases((output / 'sim.log').read_text(), harc=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--simulator', choices=['iverilog', 'verilator'], required=True)
    parser.add_argument('--harc', metavar='EXECUTABLE', help='also run HARC and compare the paired cases')
    args = parser.parse_args()
    required = [args.simulator]
    if args.simulator == 'iverilog':
        required.append('vvp')
    if args.harc:
        required.extend((args.harc, 'verilator'))
    for name in dict.fromkeys(required):
        if shutil.which(name) is None:
            parser.error(f'required executable not found: {name}')

    expected = json.loads((FIXTURES / 'expected.json').read_text())
    print(run([args.simulator, '-V' if args.simulator == 'iverilog' else '--version']).splitlines()[0],
          flush=True)
    if args.harc:
        print(run([args.harc, '--version']).strip(), flush=True)
        if args.simulator != 'verilator':
            print(run(['verilator', '--version']).strip(), flush=True)
    with tempfile.TemporaryDirectory(prefix='harc-sv-oracle-') as directory:
        directory = Path(directory)
        sv = run_sv(args.simulator, directory)
        compare_cases(f'SV oracle ({args.simulator})', expected, sv)
        if args.harc:
            missing = set(PAIRED_CASES) - sv.keys()
            if missing:
                raise RuntimeError(f'paired cases missing from the SV oracle: {", ".join(sorted(missing))}')
            paired_sv = {name: sv[name] for name in PAIRED_CASES}
            compare_cases(f'HARC vs SV ({args.simulator})', paired_sv, run_harc(args.harc, directory))
            print(f'PASS: {len(expected)} SV contract cases and {len(paired_sv)} paired HARC/SV cases ({args.simulator})')
        else:
            print(f'PASS: {len(expected)} SV contract cases ({args.simulator}); HARC parity not tested')


if __name__ == '__main__':
    try:
        main()
    except (RuntimeError, OSError, subprocess.TimeoutExpired) as error:
        raise SystemExit(str(error)) from None
