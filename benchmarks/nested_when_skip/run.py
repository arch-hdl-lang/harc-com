#!/usr/bin/env python3
"""Pair baseline and optimized TB-IR benchmarks on macOS."""
import argparse
import concurrent.futures
import hashlib
import json
import os
from pathlib import Path
import platform
import random
import re
import shutil
import statistics
import subprocess
import time

parser = argparse.ArgumentParser()
parser.add_argument("--repo", type=Path, required=True)
parser.add_argument("--before", type=Path, required=True)
parser.add_argument("--after", type=Path, required=True)
parser.add_argument("--out", type=Path, required=True)
parser.add_argument("--draws", type=int, default=3500)
parser.add_argument("--samples", type=int, default=7)
parser.add_argument("--jobs", type=int, default=4)
args = parser.parse_args()
root, out = args.repo.resolve(), args.out.resolve()
compilers = {"before": args.before.resolve(), "after": args.after.resolve()}
out.mkdir(parents=True, exist_ok=True)
env = {**os.environ, "HARC_NO_LEARN": "1", "HARC_VERBOSITY": "MEDIUM"}
env.pop("DYLD_INSERT_LIBRARIES", None)
env.pop("HARC_VERBOSITY_OF", None)
seeds = (7, 19, 73)
cases = [(depth, mode) for depth in (1, 2, 3) for mode in (1, 0)] + [(3, "mixed")]

def command(*args):
    return subprocess.check_output(args, text=True).strip()

def source(depth, mode):
    fields = """transaction Packet
    !mode : uint<1>
    token : uint<6>
    keep token <= 55
    when mode == 1
        a : uint<1>
        b : uint<1>
        keep a == 1
"""
    indent = "        "
    if depth >= 2:
        fields += f"{indent}when a == 1\n"
        indent += "    "
    fields += f"{indent}keep b == 1\n"
    if depth == 3:
        fields += f"{indent}when b == 1\n"
        indent += "    "
    fields += f"{indent}payload : uint<8> default 99\n{indent}keep payload == token\n"
    for _ in range(depth):
        indent = indent[:-4]
        fields += f"{indent}end when\n"
    expected = "(i % 2).trunc<1>()" if mode == "mixed" else str(mode)
    return fields + f"""end transaction Packet
test Bench
    let dut : Top
    run
        for i in 0 ..< {args.draws}
            let p : Packet
            let expected : uint<1> = {expected}
            p.mode = expected
            randomize(p)
            assert p.mode == expected
            assert p.token <= 55
            assert (p.mode == 1 && p.a == 1 && p.b == 1 && p.payload == p.token) || (p.mode == 0 && p.a == 0 && p.b == 0 && p.payload == 99)
            log(debug, "DRAW ${{p.mode}} ${{p.a}} ${{p.b}} ${{p.payload}} ${{p.token}}")
        end for
        wait 1 cycle
    end run
end test Bench
"""

def case_name(case):
    depth, mode = case
    label = "mixed" if mode == "mixed" else "active" if mode else "inactive"
    return f"{depth}-{label}"

def build(case):
    case_dir = out / case_name(case)
    case_dir.mkdir(exist_ok=True)
    path = case_dir / "bench.harc"
    original = source(*case)
    binaries = {}
    for variant, harc in compilers.items():
        directory = case_dir / variant
        directory.mkdir(exist_ok=True)
        runs = {}
        for edit in (("original",) if variant == "before" else ("original", "edited")):
            text = original if edit == "original" else (
                "// Unrelated edit for seed replay.\n"
                "transaction Unrelated\n    value : uint<8>\nend transaction Unrelated\n" + original
            )
            target = directory / edit
            binary = target / "obj_dir/VTop"
            (directory / f"{edit}.harc").write_text(text)
            path.write_text(text)
            subprocess.run([harc, "check", path], cwd=directory, env=env, check=True, stdout=subprocess.DEVNULL)
            with (directory / f"{edit}-build.log").open("w") as log:
                p = subprocess.run([harc, "sim", "--sv", root / "tests/dut/top_counter.sv",
                                    "--top", "Top", "--seed", "7", "--outdir", target, path],
                                   cwd=directory, env=env, stdout=log, stderr=subprocess.STDOUT)
            if p.returncode:
                raise RuntimeError(f"See {directory / (edit + '-build.log')}")
            runs[edit] = binary
        cpp = (directory / "original/bench.cpp").read_text()
        assert cpp.count("dependent when discriminator stage") == case[0] - 1
        assert cpp.count("discriminator-first when-subtype solve") == 1
        runs["counted"] = build_counter(root, directory, cpp)
        binaries[variant] = runs
    return case, binaries

def build_counter(root, directory, cpp):
    counted = directory / "counted"
    counted.mkdir(exist_ok=True)
    for header in (directory / "original").glob("*.h"):
        shutil.copyfile(header, counted / header.name)
    shutil.copyfile(Path(__file__).with_name("count.h"), counted / "count.h")
    marker = '#include "harc_z3_rt.h"'
    assert cpp.count(marker) == 1
    (counted / "bench.cpp").write_text(cpp.replace(marker, '#include "count.h"\n' + marker))
    libs = command("pkg-config", "--libs", "z3")
    libdir = command("pkg-config", "--variable=libdir", "z3")
    with (directory / "counted-build.log").open("w") as log:
        p = subprocess.run(["verilator", "--cc", "--exe", "--build", "-Wno-fatal", "-Wno-WIDTH",
                            "--no-timing", "--top-module", "Top", "--Mdir", counted / "obj_dir",
                            "-MAKEFLAGS", "CFG_CXXFLAGS_STD=-std=gnu++20 CXX=c++",
                            "-CFLAGS", "-I" + str(counted) + " " + command("pkg-config", "--cflags", "z3"),
                            "-LDFLAGS", f"{libs} -Wl,-rpath,{libdir}", root / "tests/dut/top_counter.sv",
                            counted / "bench.cpp"], cwd=directory, stdout=log, stderr=subprocess.STDOUT)
    if p.returncode:
        raise RuntimeError(f"See {directory / 'counted-build.log'}")
    return counted / "obj_dir/VTop"

def simulate(binary, seed, **extra_env):
    start = time.perf_counter_ns()
    p = subprocess.run([binary], cwd=binary.parent, env={**env, "HARC_SEED": str(seed), **extra_env},
                       stdout=subprocess.PIPE, stderr=subprocess.PIPE, check=True, timeout=120)
    elapsed = time.perf_counter_ns() - start
    assert b"ALL TESTS PASSED" in p.stdout, (binary, p.stdout[-2000:], p.stderr)
    assert re.search(rb"seed=" + str(seed).encode() + rb"\b", p.stdout)
    return elapsed, p

def trace(process):
    draws = [line.split(b" DRAW ", 1)[1] for line in process.stdout.splitlines() if b" DRAW " in line]
    assert len(draws) == args.draws
    return draws

def checks(process):
    counts = re.search(rb"BENCH_CHECKS (\d+) (\d+)", process.stderr)
    assert counts, process.stderr
    plain, assumptions = map(int, counts.groups())
    assert plain >= args.draws
    return {"check": plain, "check_assumptions": assumptions,
            "total_per_draw": (plain + assumptions) / args.draws}

if __name__ == "__main__":
    with concurrent.futures.ThreadPoolExecutor(max_workers=args.jobs) as pool:
        binaries = dict(pool.map(build, cases))
    print("Built all cases. Starting paired measurements.", flush=True)
    result = {case_name(case): {"samples": [], "counts": {}, "replay": {}} for case in cases}
    for case in cases:
        for variant in compilers:
            simulate(binaries[case][variant]["original"], seeds[0])
    rng = random.Random(946)
    for sample in range(args.samples):
        order = cases.copy()
        rng.shuffle(order)
        for case in order:
            seed = seeds[sample % len(seeds)]
            pair = {"seed": seed}
            variants = ("before", "after") if sample % 2 == 0 else ("after", "before")
            for variant in variants:
                elapsed, _ = simulate(binaries[case][variant]["original"], seed)
                pair[variant] = elapsed / args.draws / 1000
            result[case_name(case)]["samples"].append(pair)
        print(f"Timing block {sample + 1}/{args.samples}", flush=True)
    (out / "timing-checkpoint.json").write_text(json.dumps(result, indent=2) + "\n")
    for case in cases:
        row = result[case_name(case)]
        before, after = (binaries[case][v] for v in compilers)
        for seed in seeds:
            _, baseline = simulate(before["counted"], seed, HARC_VERBOSITY="HIGH")
            _, original = simulate(after["original"], seed, HARC_VERBOSITY="HIGH")
            _, repeat = simulate(after["original"], seed, HARC_VERBOSITY="HIGH")
            _, edited = simulate(after["edited"], seed, HARC_VERBOSITY="HIGH")
            _, counted = simulate(after["counted"], seed, HARC_VERBOSITY="HIGH")
            draws = trace(original)
            assert draws == trace(repeat) == trace(edited) == trace(counted), (case, seed)
            row["counts"][seed] = {"before": checks(baseline), "after": checks(counted)}
            row["replay"][seed] = {"sha256": hashlib.sha256(b"\n".join(draws)).hexdigest(),
                                   "draws": len(draws), "matches_baseline": draws == trace(baseline)}
        row["median_us_per_draw"] = {
            variant: statistics.median(sample[variant] for sample in row["samples"])
            for variant in compilers
        }
        print(case_name(case), row["median_us_per_draw"], row["counts"], flush=True)
    meta = {"compiler": {v: command(str(harc), "--version") for v, harc in compilers.items()},
            "platform": platform.platform(), "z3": command("pkg-config", "--modversion", "z3"),
            "verilator": command("verilator", "--version"), "draws_per_process": args.draws,
            "seeds": seeds, "cases": result}
    (out / "results.json").write_text(json.dumps(meta, indent=2) + "\n")
