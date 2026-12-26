#!/usr/bin/env python3
"""Build once, time five fresh simulation processes (compile time excluded)."""
import argparse
import json
import os
from pathlib import Path
import platform
import statistics
import subprocess
import time

parser = argparse.ArgumentParser()
parser.add_argument('--harc', required=True)
parser.add_argument('--outdir', type=Path, required=True)
parser.add_argument('--label', required=True)
parser.add_argument('--samples', type=int, default=5)
args = parser.parse_args()
root = Path(__file__).resolve().parents[2]
out = args.outdir.resolve()
out.mkdir(parents=True, exist_ok=True)
env = dict(os.environ, HARC_NO_LEARN='1', HARC_SEED='7')
command = [str(Path(args.harc).resolve()), 'sim', '--sv', 'tests/dut/top_counter.sv',
           '--top', 'Top', '--seed', '7', '--outdir', str(out), '--rebuild',
           'benchmarks/solver_context_reuse/benchmark.harc']
build = subprocess.run(command, cwd=root, env=env, capture_output=True, text=True)
(out / 'build-output.log').write_text(build.stdout + build.stderr)
if build.returncode:
    raise SystemExit(build.stdout + build.stderr)
times, checksums = [], []
for _ in range(args.samples):
    start = time.perf_counter()
    result = subprocess.run([str(out / 'obj_dir/VTop')], env=env, capture_output=True, text=True, check=True)
    times.append(time.perf_counter() - start)
    assert 'ALL TESTS PASSED' in result.stdout, result.stdout
    checksums.append([line for line in result.stdout.splitlines() if 'CHECKSUM' in line])
assert all(value == checksums[0] for value in checksums), checksums
report = dict(label=args.label, platform=platform.platform(), machine=platform.machine(),
              seed=7, draws=500, samples_seconds=times,
              median_seconds=statistics.median(times),
              median_ms_per_draw=statistics.median(times)*1000/500,
              checksums=checksums[0],
              compiler=subprocess.check_output([args.harc, '--version'], text=True).strip(),
              z3=subprocess.check_output(['pkg-config', '--modversion', 'z3'], text=True).strip())
(out / 'result.json').write_text(json.dumps(report, indent=2) + '\n')
print(json.dumps(report, indent=2))
