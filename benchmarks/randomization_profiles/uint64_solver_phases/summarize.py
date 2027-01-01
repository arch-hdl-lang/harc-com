import json
from pathlib import Path
from statistics import median
import sys

root = Path(sys.argv[1])
raw = json.loads((root / "results.json").read_text())
(name,) = raw["trace"]
site_map = root / "sites.json"
if site_map.is_file():
    (source_line,) = (
        int(line)
        for line, site in json.loads(site_map.read_text()).items()
        if site == "Uint64UniqueStim"
    )
else:
    (cpp,) = (root / name / "profile").glob("*.cpp")
    lines = cpp.read_text().splitlines()
    label = '= {"Uint64UniqueStim",'
    (plan,) = [i for i, line in enumerate(lines) if label in line]
    source_line = max(
        i + 1
        for i, line in enumerate(lines[:plan])
        if "warm_profile::Draw measure_draw" in line
    )

samples = [r["fixtures"][name] for r in raw["samples"]]
assert len(samples) == 45
warm = [
    next(s["warm"] for s in r["sites"] if s["line"] == source_line) for r in samples
]
assert all(
    x["draws"] == 33 and x["sat"]["count"] == 66 and x["unsat"]["count"] == 0
    for x in warm
)
assert all(x["exclusions"] == 561 for x in warm)
assert all(x["phases"]["final_first"][0] == 33 for x in warm)
assert all(x["phases"]["model_get"][0] == 33 for x in warm)


def stats(values):
    return {"median": median(values), "min": min(values), "max": max(values)}


groups = {
    "history": ("history_scope", "history_assertions"),
    "final_and_recovery": (
        "final_first",
        "final_repeat",
        "preference_recovery",
        "history_recovery",
    ),
    "model": ("model_get", "model_eval", "model_extract"),
    "scope_cleanup": ("scope_cleanup",),
}
components = {
    "wall_plain_ns": stats([s["plain_process_ns"] for s in samples]),
    "wall_instrumented_ns": stats([s["profile_process_ns"] for s in samples]),
    "simulation_ns": stats([s["simulation_ns"] for s in samples]),
    "instrumentation_overhead_pct": stats(
        [100 * (s["profile_process_ns"] / s["plain_process_ns"] - 1) for s in samples]
    ),
    "site": {
        k: stats([s[k] for s in warm])
        for k in (
            "draws",
            "solver_ns",
            "helper_ns",
            "exclusions",
            "preference_retries",
            "history_retries",
        )
    },
    "outside_preference_ns": stats([s["solver_ns"] - s["helper_ns"] for s in warm]),
    "unattributed_ns": stats(
        [
            s["solver_ns"] - s["helper_ns"] - sum(v[1] for v in s["phases"].values())
            for s in warm
        ]
    ),
    "phases": {
        k: {
            "count": stats([s["phases"][k][0] for s in warm]),
            "ns": stats([s["phases"][k][1] for s in warm]),
        }
        for k in warm[0]["phases"]
    },
    "groups": {},
}
for name, keys in groups.items():
    ns = [sum(s["phases"][k][1] for k in keys) for s in warm]
    components["groups"][name] = {
        "ns": stats(ns),
        "outside_pct": stats(
            [100 * t / (s["solver_ns"] - s["helper_ns"]) for t, s in zip(ns, warm)]
        ),
        "simulation_pct": stats(
            [100 * t / s["simulation_ns"] for t, s in zip(ns, samples)]
        ),
    }
print(json.dumps(components, indent=2))
