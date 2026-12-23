#!/usr/bin/env python3
"""Remeasure existing before/after builds in alternating order to limit host drift."""
import argparse
import json
import os
from pathlib import Path
import statistics
import subprocess
import time

parser = argparse.ArgumentParser()
parser.add_argument('--before', type=Path, required=True)
parser.add_argument('--after', type=Path, required=True)
parser.add_argument('--samples', type=int, default=5)
parser.add_argument('--repetitions', type=int, default=10)
args = parser.parse_args()
assert args.samples > 0 and args.repetitions > 0
paths = {'before': args.before.resolve(), 'after': args.after.resolve()}
reports = {label: json.loads((path / 'result.json').read_text()) for label, path in paths.items()}
assert reports['before']['cases'].keys() == reports['after']['cases'].keys()
assert all(report['seed'] == 7 and report['draws_per_process'] == 500 for report in reports.values())
env = dict(os.environ, HARC_NO_LEARN='1', HARC_SEED='7')
for report in reports.values():
    report.update(draws=500*args.repetitions, repetitions=args.repetitions,
                  measurement='paired samples, alternating before/after order')
for case in reports['before']['cases']:
    times = {label: [] for label in paths}
    for sample in range(args.samples):
        for label in (['before', 'after'] if sample % 2 == 0 else ['after', 'before']):
            start = time.perf_counter()
            for _ in range(args.repetitions):
                p = subprocess.run([str(paths[label] / case / 'obj_dir/VTop')],
                                   env=env, capture_output=True, text=True, check=True)
                assert 'ALL TESTS PASSED' in p.stdout, p.stdout
                checksum = [line for line in p.stdout.splitlines() if 'CHECKSUM ' in line]
                assert checksum == reports[label]['cases'][case]['checksum'], checksum
            times[label].append(time.perf_counter()-start)
    for label, report in reports.items():
        median = statistics.median(times[label])
        report['cases'][case].update(samples_seconds=times[label], median_seconds=median,
                                    median_ms_per_draw=median*1000/report['draws'])
    print(case, {label: report['cases'][case]['median_ms_per_draw'] for label, report in reports.items()}, flush=True)
for label, path in paths.items():
    (path / 'paired-result.json').write_text(json.dumps(reports[label], indent=2)+'\n')
