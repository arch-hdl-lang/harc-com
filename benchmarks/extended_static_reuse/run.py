#!/usr/bin/env python3
"""Measure 500-draw workloads, excluding compilation."""
import argparse
import json
import os
from pathlib import Path
import platform
import statistics
import subprocess
import time

parser = argparse.ArgumentParser()
parser.add_argument('--harc', type=Path, required=True)
parser.add_argument('--outdir', type=Path, required=True)
parser.add_argument('--label', required=True)
parser.add_argument('--native-emitter', type=Path)
parser.add_argument('--runtime', type=Path)
parser.add_argument('--measure-only', action='store_true', help='reuse binaries already built in outdir')
parser.add_argument('--repetitions', type=int, default=10)
parser.add_argument('--samples', type=int, default=5)
args = parser.parse_args()
assert args.samples > 0 and args.repetitions > 0
root = Path(__file__).resolve().parents[2]
harc = args.harc.resolve()
out = args.outdir.resolve()
out.mkdir(parents=True, exist_ok=True)
env = dict(os.environ, HARC_NO_LEARN='1', HARC_SEED='7')
report = dict(label=args.label, platform=platform.platform(), seed=7, draws=500*args.repetitions, draws_per_process=500,
              repetitions=args.repetitions,
              compiler=subprocess.check_output([str(harc), '--version'], text=True).strip(),
              z3=subprocess.check_output(['pkg-config', '--modversion', 'z3'], text=True).strip(), cases={})
cases = ['lists', 'pinned', 'guarded']
if args.native_emitter:
    assert args.runtime, '--runtime is required with --native-emitter'
    cases.append('guarded_fields')
for case in cases:
    build = out / case
    if not args.measure_only:
        if case == 'guarded_fields':
            build.mkdir(parents=True, exist_ok=True)
            source = build / 'guarded.cpp'
            source.write_text(subprocess.check_output(
                [str(args.native_emitter.resolve()), str(root / 'benchmarks/extended_static_reuse/guarded_fields.harc')], text=True))
            flags = lambda option: subprocess.check_output(['pkg-config', option, 'z3'], text=True).strip()
            p = subprocess.run(['verilator', '--cc', '--exe', '--build', '-Wno-fatal', '-Wno-WIDTH',
                                '--top-module', 'Top', '--Mdir', str(build / 'obj_dir'),
                                '-MAKEFLAGS', 'CFG_CXXFLAGS_STD=-std=gnu++20 CXX=clang++',
                                '-CFLAGS', f'-I{args.runtime.resolve()} {flags("--cflags")}',
                                '-LDFLAGS', flags('--libs'), str(root / 'tests/dut/top_counter.sv'), str(source)],
                               cwd=root, env=env, capture_output=True, text=True)
        else:
            p = subprocess.run([str(harc), 'sim', '--sv', 'tests/dut/top_counter.sv', '--top', 'Top',
                                '--seed', '7', '--outdir', str(build), '--rebuild',
                                f'benchmarks/extended_static_reuse/{case}.harc'],
                               cwd=root, env=env, capture_output=True, text=True)
        (out / f'{case}-build.log').write_text(p.stdout+p.stderr)
        assert p.returncode == 0, p.stdout+p.stderr
    times, checksums = [], []
    for _ in range(args.samples):
        start = time.perf_counter()
        for _ in range(args.repetitions):
            p = subprocess.run([str(build / 'obj_dir/VTop')], env=env, capture_output=True, text=True, check=True)
            assert 'ALL TESTS PASSED' in p.stdout, p.stdout
            checksums.append([line for line in p.stdout.splitlines() if 'CHECKSUM ' in line])
        times.append(time.perf_counter()-start)
    assert checksums[0] and all(c == checksums[0] for c in checksums), checksums
    report['cases'][case] = dict(samples_seconds=times, median_seconds=statistics.median(times),
                                median_ms_per_draw=statistics.median(times)*1000/report['draws'], checksum=checksums[0])
(out/'result.json').write_text(json.dumps(report, indent=2)+'\n')
print(json.dumps(report, indent=2))
