#!/usr/bin/env python3
import json
from pathlib import Path
import re
from statistics import median
import sys

output = Path(sys.argv[1])
run = json.loads((output / "results.json").read_text())
(name,) = run["trace"]
samples = [row["fixtures"][name] for row in run["samples"]]
site_map = output / "sites.json"
if site_map.is_file():
    site_names = {
        int(line): site for line, site in json.loads(site_map.read_text()).items()
    }
else:
    (source,) = (output / name / "profile").glob("*.cpp")
    site_names = {}
    for match in re.finditer(
        r"warm_profile::Draw measure_draw\{__LINE__\};(.*?)(?=auto _harc_rt_solve_status =)",
        source.read_text(),
        re.S,
    ):
        plan = re.search(r'HarcAutoCovPlan [^=]+ = \{"([^"]+)"', match[1])
        line = source.read_text().count("\n", 0, match.start()) + 1
        site_names[line] = plan[1] if plan else str(line)

outcomes = ("sat", "unsat", "unknown")
steps = ("push", "assert", "check", "pop", "retain")
site_lines = sorted(site_names)
for sample in samples:
    assert sorted(s["line"] for s in sample["sites"]) == site_lines


def summarize(lines):
    per_sample = []
    for sample in samples:
        sites = [s["warm"] for s in sample["sites"] if s["line"] in lines]
        row = {
            k: sum(site[k] for site in sites)
            for k in ("draws", "solver_ns", "helper_ns")
        }
        row["phase_shares"] = {}
        for outcome in outcomes:
            costs = [
                sum(site[outcome]["ns"][i] for site in sites) for i in range(len(steps))
            ]
            count = sum(site[outcome]["count"] for site in sites)
            row[outcome] = {
                "count": count,
                "total": sum(costs),
                **dict(zip(steps, costs)),
            }
            row["phase_shares"][outcome] = {
                "process_pct": 100 * sum(costs) / sample["plain_process_ns"],
                "simulation_pct": 100 * sum(costs) / sample["simulation_ns"],
            }
        per_sample.append(row)
    result = {
        k: median(r[k] for r in per_sample) for k in ("draws", "solver_ns", "helper_ns")
    }
    for outcome in outcomes:
        result[outcome] = {
            k: median(r[outcome][k] for r in per_sample)
            for k in ("count", "total", *steps)
        }
        result[outcome].update(
            {
                k: median(r["phase_shares"][outcome][k] for r in per_sample)
                for k in ("process_pct", "simulation_pct")
            }
        )
    return result


summary = {
    "revision": run["revision"],
    "trace": run["trace"],
    "rounds": len(samples),
    "wall_clock": {
        key: median(s[key] for s in samples)
        for key in ("plain_process_ns", "profile_process_ns", "simulation_ns")
    },
    "paired_overhead_pct": 100
    * median(s["profile_process_ns"] / s["plain_process_ns"] - 1 for s in samples),
    "sites": {site_names[line]: summarize([line]) for line in site_lines},
    "warm_total": summarize(site_lines),
}
print(json.dumps(summary, indent=2))
