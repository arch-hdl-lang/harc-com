#!/usr/bin/env python3
import argparse
import concurrent.futures
import json
import os
from pathlib import Path
import platform
import re
import shutil
import subprocess
import time

parser = argparse.ArgumentParser()
if not __debug__:
    parser.error("run without Python -O so replay assertions are enabled")
parser.add_argument("--repo", type=Path, required=True)
parser.add_argument("--harc", type=Path, required=True)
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
    "HARC_EXPERIMENTAL_Z3_CONTEXT_POOL",
    "HARC_COVERAGE_JSONL",
    "HARC_COVERAGE_JSON",
):
    env.pop(name, None)
names = ["uint64_unique_randomize_test"]
rows = {}
for line in (root / "tests/fixtures.tbl").read_text().splitlines():
    cols = [x.strip() for x in line.split("|")]
    if cols[0] in names:
        rows[cols[0]] = (cols + [""] * 6)[:6]

assert len(rows) == len(names), "fixture suite changed"


def read(*cmd):
    return subprocess.check_output(cmd, text=True).strip()


def run(cmd, path):
    with path.open("w") as log:
        subprocess.run(
            cmd, cwd=root, env=env, stdout=log, stderr=subprocess.STDOUT, check=True
        )


def build(name):
    name, top, dut, extras, refs, test = rows[name]
    d = out / name
    original, inst = d / "plain", d / "profile"
    original.mkdir(parents=True, exist_ok=True)
    inst.mkdir(exist_ok=True)
    sv = [root / "tests/dut" / x for x in dut.split()]
    ref = [root / "tests/dut" / x for x in refs.split()]
    sources = [root / "tests/fixtures" / x for x in [name + ".harc", *extras.split()]]
    cmd = [
        harc,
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
    run(cmd + sources, d / "emit.log")
    (cpp,) = original.glob("*.cpp")
    text = cpp.read_text()
    assert "harc_z3_rt.h" in text, name
    for h in original.glob("*.h"):
        shutil.copyfile(h, inst / h.name)
    shutil.copyfile(Path(__file__).with_name("counters.h"), inst / "counters.h")
    rt = inst / "harc_z3_rt.h"
    h = rt.read_text().replace(
        "#include <z3++.h>", '#include <z3++.h>\n#include "counters.h"'
    )
    marker = "std::make_unique<z3::context>()"
    assert h.count(marker) == 2
    h = h.replace(
        marker,
        f"([&] {{ if (warm_profile::current) warm_profile::current->cold = true; return {marker}; }})()",
    )
    start = h.index(
        "    bool rejected = false;",
        h.index("inline bool harc_z3_incremental_preferences"),
    )
    h = h[:start] + "    warm_profile::Helper measure_helper;\n" + h[start:]
    old = """        solver.push();
        solver.add(candidate);
        const auto result = solver.check();
        solver.pop();
        if (result == z3::sat) solver.add(candidate);
        else rejected = true; // unknown is never evidence of feasibility"""
    new = """        const auto t0 = warm_profile::Clock::now();
        solver.push();
        const auto t1 = warm_profile::Clock::now();
        solver.add(candidate);
        const auto t2 = warm_profile::Clock::now();
        const auto result = solver.check();
        const auto t3 = warm_profile::Clock::now();
        solver.pop();
        const auto t4 = warm_profile::Clock::now();
        if (result == z3::sat) solver.add(candidate);
        else rejected = true; // unknown is never evidence of feasibility
        const auto t5 = warm_profile::Clock::now();
        if (warm_profile::current) {
            const auto bucket = result == z3::sat ? 0 : result == z3::unsat ? 1 : 2;
            auto& trial = warm_profile::current->stats.trials[bucket];
            using warm_profile::between;
            trial.add({{between(t0,t1),between(t1,t2),between(t2,t3),between(t3,t4),
                        result == z3::sat ? between(t4,t5) : 0},1});
        }"""
    assert h.count(old) == 1
    h = h.replace(old, new)
    rt.write_text(h)
    pattern = r"(int run_\w+\(int argc, char\*\* argv\) \{)"
    text, n = re.subn(pattern, r"\1\n    warm_profile::Sim measure_sim;", text)
    assert n, name
    mark = (
        "auto _harc_rt_generated_solver = [&]() -> harc_rt::random::HarcSolveStatus {"
    )
    assert mark in text, name
    text = text.replace(mark, mark + "\n    warm_profile::Draw measure_draw{__LINE__};")
    (inst / cpp.name).write_text(text)
    binaries = []
    lib = read("pkg-config", "--variable=libdir", "z3")
    for variant in (original, inst):
        obj = variant / "obj_dir"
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
                "-I" + str(variant) + " " + read("pkg-config", "--cflags", "z3"),
                "-LDFLAGS",
                read("pkg-config", "--libs", "z3") + f" -Wl,-rpath,{lib}",
                *sv,
                variant / cpp.name,
                *ref,
            ],
            variant / "build.log",
        )
        binaries.append(obj / f"V{top}")
    return binaries, test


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


binaries = {}
excluded = {}
with concurrent.futures.ThreadPoolExecutor(max_workers=args.jobs) as pool:
    tasks = {pool.submit(build, name): name for name in rows}
    for f in concurrent.futures.as_completed(tasks):
        name = tasks[f]
        try:
            binaries[name] = f.result()
        except (AssertionError, subprocess.CalledProcessError) as e:
            excluded[name] = str(e)
        print(
            "Build", name, "ready" if name in binaries else excluded[name], flush=True
        )
assert len(binaries) == len(names), excluded
trace = {}
for name in names:
    bins, test = binaries[name]
    trace[name] = {}
    for seed in (7, 19, 73):
        traced = []
        coverage = []
        for label, binary in zip(
            ("plain", "profile", "plain_repeat"), (*bins, bins[0])
        ):
            path = out / name / f"{label}.{seed}.jsonl"
            cov = path.with_suffix(".coverage.jsonl")
            simulate(
                binary, test, seed, HARC_TRACE=str(path), HARC_COVERAGE_JSONL=str(cov)
            )
            coverage.append(cov.read_bytes())
            traced.append(path.read_bytes())
        n = sum(
            1
            for line in traced[0].splitlines()
            if json.loads(line)["type"] == "randomize"
        )
        assert n and traced[0] == traced[1] == traced[2], (name, seed)
        assert coverage[0] and coverage[0] == coverage[1] == coverage[2], (
            name,
            seed,
            "coverage",
        )
        trace[name][seed] = {
            "exact_match": True,
            "randomize_events": n,
            "coverage_match": True,
            "coverage_records": len(coverage[0].splitlines()),
        }
    print("Replay", name, trace[name], flush=True)

samples = []
for i in range(args.rounds):
    seed = (7, 19, 73)[i % 3]
    fixtures = {}
    for name in names:
        bins, test = binaries[name]
        row = {}
        for j in (0, 1) if i % 2 == 0 else (1, 0):
            ns, p = simulate(bins[j], test, seed)
            row[("plain", "profile")[j] + "_process_ns"] = ns
            if j == 1:
                row.update(
                    json.loads(
                        next(
                            x[8:]
                            for x in p.stderr.splitlines()
                            if x.startswith("PROFILE ")
                        )
                    )
                )
        fixtures[name] = row
    samples.append({"seed": seed, "fixtures": fixtures})
    print("Round", i + 1, "fixtures", len(fixtures), flush=True)
(out / "results.json").write_text(
    json.dumps(
        {
            "revision": read("git", "-C", str(root), "rev-parse", "HEAD"),
            "compiler": read(str(harc), "--version"),
            "platform": platform.platform(),
            "z3": read("pkg-config", "--modversion", "z3"),
            "verilator": read("verilator", "--version"),
            "trace": trace,
            "samples": samples,
        },
        indent=2,
    )
    + "\n"
)
