#!/usr/bin/env python3
import argparse
import concurrent.futures
import json
import os
from pathlib import Path
import platform
import subprocess
import time


parser = argparse.ArgumentParser()
if not __debug__:
    parser.error("run without Python -O so replay assertions are enabled")
parser.add_argument("--repo", type=Path, required=True)
parser.add_argument("--harc", type=Path, required=True)
parser.add_argument("--baseline-harc", type=Path, required=True)
parser.add_argument("--out", type=Path, required=True)
parser.add_argument("--rounds", type=int, default=15)
parser.add_argument("--jobs", type=int, default=5)
args = parser.parse_args()
root, harc, out = (x.resolve() for x in (args.repo, args.harc, args.out))
out.mkdir(parents=True, exist_ok=True)
if any(out.iterdir()):
    parser.error("--out must be empty")
env = {**os.environ, "HARC_NO_LEARN": "1"}
for name in (
    "HARC_TRACE",
    "HARC_COVERAGE_JSON",
    "HARC_COVERAGE_JSONL",
    "HARC_EXPERIMENTAL_Z3_CONTEXT_POOL",
    "HARC_EXPERIMENTAL_RANGE_FAST_PATH",
):
    env.pop(name, None)
names = [
    "component_method_randomize_test",
    "keep_constraints_test",
    "wrapping_keep_constraint_test",
    "soft_constraint_randomize_test",
    "uint64_unique_randomize_test",
    "relation_inlining_test",
    "axilite_constraint_test",
    "signed_remainder_constraint_test",
    "randomize_range_boundary_test",
    "randomize_rotating_preferences_test",
]
rows = {}
for line in (root / "tests/fixtures.tbl").read_text().splitlines():
    cols = [x.strip() for x in line.split("|")]
    if cols[0] in names:
        rows[cols[0]] = (cols + [""] * 6)[:6]

pinned_revision = subprocess.check_output(
    ["git", "-C", root, "rev-parse", "HEAD"], text=True
).strip()
compiler = subprocess.check_output([harc, "--version"], text=True).strip()
compilers = {"baseline": args.baseline_harc.resolve(), "fast": harc}
if len(rows) != len(names):
    parser.error("fixture suite changed")
if args.rounds < 1 or args.jobs < 1:
    parser.error("--rounds and --jobs must be positive")
stress = "conflict_preferences"
rows[stress] = (stress, "Top", "top_counter.sv", "", "", "")
names.append(stress)


def read(*cmd):
    return subprocess.check_output(cmd, text=True).strip()


def run(cmd, path):
    with path.open("w") as log:
        subprocess.run(
            cmd, cwd=root, env=env, stdout=log, stderr=subprocess.STDOUT, check=True
        )


range_fixture = "randomize_range_boundary_test"


def build_one(name, label):
    name, top, dut, extras, refs, test = rows[name]
    d = out / name
    original = d / label
    original.mkdir(parents=True)
    sv = [root / "tests/dut" / x for x in dut.split()]
    ref = [root / "tests/dut" / x for x in refs.split()]
    sources = [root / "tests/fixtures" / x for x in [name + ".harc", *extras.split()]]
    if name == stress:
        sources = [Path(__file__).with_name("conflict_preferences.harc").resolve()]
    cmd = [
        compilers[label],
        "sim",
        "--seed",
        "7",
        "--emit-only",
        "--top",
        top,
        "--outdir",
        original,
        *[v for p in sv for v in ("--sv", p)],
        *[v for p in ref for v in ("--ref-src", p)],
    ]
    if test:
        cmd += ["--test", test]
    run(cmd + sources, original / "emit.log")
    (cpp,) = original.glob("*.cpp")
    emitted = cpp.read_text()
    if label == "fast":
        expected = 2 if name == range_fixture else 0
        assert emitted.count("harc_z3_assert_preferences(") == expected, (
            name,
            expected,
        )
    else:
        assert "harc_z3_assert_preferences(" not in emitted, name
    lib = read("pkg-config", "--variable=libdir", "z3")
    obj = original / "obj_dir"
    run(
        [
            "verilator",
            "--cc",
            "--exe",
            "--build",
            "-Wno-fatal",
            "-Wno-WIDTH",
            "-Wno-BLKANDNBLK",
            "-Wno-UNOPTFLAT",
            "--no-timing",
            "--top-module",
            top,
            "--Mdir",
            obj,
            "-MAKEFLAGS",
            "CFG_CXXFLAGS_STD=-std=gnu++20 CXX=c++",
            "-CFLAGS",
            "-I" + str(original) + " " + read("pkg-config", "--cflags", "z3"),
            "-LDFLAGS",
            read("pkg-config", "--libs", "z3") + f" -Wl,-rpath,{lib}",
            *sv,
            original / cpp.name,
            *ref,
        ],
        original / "build.log",
    )
    return obj / f"V{top}", test


def simulate(binary, test, seed, **extra):
    start = time.perf_counter_ns()
    p = subprocess.run(
        [binary] + (["--test", test] if test else []),
        cwd=binary.parent,
        env={**env, "HARC_SEED": str(seed), **extra},
        capture_output=True,
        text=True,
        check=True,
        timeout=90,
    )
    ns = time.perf_counter_ns() - start
    assert "ALL TESTS PASSED" in p.stdout, p.stdout[-3000:]
    return ns, p


def build(name):
    baseline, test = build_one(name, "baseline")
    fast, _ = build_one(name, "fast")
    return {"baseline": baseline, "fast": fast}, test


binaries = {}
excluded = {}
with concurrent.futures.ThreadPoolExecutor(max_workers=args.jobs) as pool:
    tasks = {pool.submit(build, name): name for name in rows}
    for f in concurrent.futures.as_completed(tasks):
        name = tasks[f]
        try:
            binaries[name] = f.result()
        except (AssertionError, ValueError, subprocess.CalledProcessError) as e:
            excluded[name] = str(e)
        print(
            "Build", name, "ready" if name in binaries else excluded[name], flush=True
        )
if excluded:
    raise SystemExit(f"Build failures: {excluded}. See logs under {out}.")
trace = {}
for name in names:
    pair_binaries, test = binaries[name]
    trace[name] = {}
    for seed in (7, 19, 73):
        traces = {}
        for label, mode in (("baseline", "0"), ("fast", "1"), ("repeat", "1")):
            path = out / name / f"{label}.{seed}.jsonl"
            simulate(
                pair_binaries["fast" if label == "repeat" else label],
                test,
                seed,
                HARC_TRACE=str(path),
                HARC_EXPERIMENTAL_RANGE_FAST_PATH=mode,
            )
            traces[label] = path.read_bytes()
        assert traces["fast"] == traces["repeat"], (name, seed, "candidate repeat")
        assert traces["baseline"] == traces["fast"], (name, seed, "baseline replay")
        n = sum(
            json.loads(line)["type"] == "randomize"
            for line in traces["baseline"].splitlines()
        )
        assert n, (name, seed, "no randomize events")
        trace[name][seed] = {"matches": True, "randomize_events": n}
    print("Replay", name, trace[name], flush=True)

# Coverage decisions must agree as well as randomized values. Run these
# checks separately so writing the report cannot affect timed samples.
pair_binaries, test = binaries[range_fixture]
for seed in (7, 19, 73):
    reports = []
    for label, mode in (("baseline", "0"), ("fast", "1")):
        path = out / range_fixture / f"{label}.{seed}.coverage.jsonl"
        simulate(
            pair_binaries[label],
            test,
            seed,
            HARC_COVERAGE_JSONL=str(path),
            HARC_EXPERIMENTAL_RANGE_FAST_PATH=mode,
        )
        reports.append(path.read_bytes())
    assert reports[0] and reports[0] == reports[1], (
        range_fixture,
        seed,
        "coverage replay",
    )
    trace[range_fixture][seed]["coverage_match"] = True

samples = []
for i in range(args.rounds):
    seed = (7, 19, 73)[i % 3]
    fixtures = {}
    for name in names:
        pair_binaries, test = binaries[name]
        pair = (("baseline", "0"), ("fast", "1"))
        fixtures[name] = {}
        for label, mode in pair if i % 2 == 0 else reversed(pair):
            ns, _ = simulate(pair_binaries[label], test, seed)
            fixtures[name][label] = ns
    samples.append({"seed": seed, "fixtures": fixtures})
    print("Round", i + 1, "fixtures", len(fixtures), flush=True)
data = {
    "revision": pinned_revision,
    "compiler": compiler,
    "platform": platform.platform(),
    "z3": read("pkg-config", "--modversion", "z3"),
    "verilator": read("verilator", "--version"),
    "trace": trace,
    "samples": samples,
}
(out / "results.json").write_text(json.dumps(data, indent=2) + "\n")
