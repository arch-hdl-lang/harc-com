#!/usr/bin/env python3
"""Run the SV-only #941 contract oracle; this does not validate HARC yet."""
import argparse
import json
from pathlib import Path
import shutil
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[1]
FIXTURES = ROOT / 'tests/fixtures/sv_integer_semantics'


def run(argv):
    result = subprocess.run(argv, text=True, stdout=subprocess.PIPE,
                            stderr=subprocess.STDOUT, timeout=180)
    if result.returncode:
        raise RuntimeError(f'{argv!r} failed ({result.returncode}):\n{result.stdout}')
    return result.stdout


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--simulator', choices=['iverilog', 'verilator'], required=True)
    args = parser.parse_args()
    required = [args.simulator] + (['vvp'] if args.simulator == 'iverilog' else [])
    for name in required:
        if shutil.which(name) is None:
            parser.error(f'required executable not found: {name}')
    expected = json.loads((FIXTURES / 'expected.json').read_text())
    source = str(FIXTURES / 'oracle.sv')
    print(run([args.simulator, '-V' if args.simulator == 'iverilog' else '--version']).splitlines()[0])
    with tempfile.TemporaryDirectory(prefix='harc-sv-oracle-') as directory:
        output = str(Path(directory) / 'oracle')
        if args.simulator == 'iverilog':
            run(['iverilog', '-g2012', '-s', 'sv_integer_semantics', '-o', output, source])
            transcript = run(['vvp', output])
        else:
            run(['verilator', '--binary', '--top-module', 'sv_integer_semantics',
                 '-Wno-fatal', '--Mdir', str(Path(directory) / 'obj'), '-o', output, source])
            transcript = run([output])
    actual = {}
    for line in transcript.splitlines():
        if not line.startswith('CASE '):
            continue
        _, name, width, bits = line.split()
        if name in actual:
            raise RuntimeError(f'duplicate result: {name}')
        width = int(width)
        # Reject X/Z and retain all bits; never mask a simulator result to fit.
        value = int(bits, 16)
        if value >= (1 << width):
            raise RuntimeError(f'out-of-width result: {line}')
        actual[name] = {'width': width, 'hex': format(value, f'0{(width+3)//4}x')}
    if actual != expected:
        differences = {name: {'expected': expected.get(name), 'actual': actual.get(name)}
                       for name in sorted(expected.keys() | actual.keys())
                       if expected.get(name) != actual.get(name)}
        raise RuntimeError(json.dumps(differences, indent=2))
    print(f'PASS: {len(expected)} SV contract cases ({args.simulator}); HARC parity not tested')


if __name__ == '__main__':
    main()
