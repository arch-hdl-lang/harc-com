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
parser.add_argument("--repo", type=Path, required=True)
parser.add_argument("--harc", type=Path, required=True)
parser.add_argument("--repeats", type=int, default=8)
parser.add_argument("--out", type=Path, required=True)
parser.add_argument("--rounds", type=int, default=7)
parser.add_argument("--jobs", type=int, default=5)
args = parser.parse_args()
root, harc, out = (x.resolve() for x in (args.repo, args.harc, args.out))
out.mkdir(parents=True, exist_ok=True)
if any(out.iterdir()):
    parser.error("--out must be empty")
env = {**os.environ, "HARC_NO_LEARN": "1"}
for name in ("HARC_TRACE", "HARC_EXPERIMENTAL_Z3_CONTEXT_POOL",
             "HARC_PROFILE_TRACE_PREFIX", "HARC_PROFILE_REPEATS"):
    env.pop(name, None)
names = [
    "component_method_randomize_test", "keep_constraints_test", "wrapping_keep_constraint_test",
    "soft_constraint_randomize_test", "uint64_unique_randomize_test", "relation_inlining_test",
    "axilite_constraint_test", "signed_remainder_constraint_test",
    "randomize_range_boundary_test", "randomize_rotating_preferences_test",
]
rows = {}
for line in (root / "tests/fixtures.tbl").read_text().splitlines():
    cols = [x.strip() for x in line.split("|")]
    if cols[0] in names:
        rows[cols[0]] = (cols+[""]*6)[:6]
missing = [name for name in names if name not in rows]
if missing:
    parser.error(f"fixtures missing from {root / 'tests/fixtures.tbl'}: {', '.join(missing)}")

def read(*cmd):
    return subprocess.check_output(cmd,text=True).strip()

def run(cmd, path):
    with path.open("w") as log:
        subprocess.run(cmd, cwd=root, env=env, stdout=log, stderr=subprocess.STDOUT, check=True)

def replace_once(text, old, new):
    assert text.count(old) == 1, old
    return text.replace(old, new)

def overlay(directory):
    """Enable the experimental pool only in this generated simulator."""
    header = directory / "harc_z3_rt.h"
    shutil.copyfile(Path(__file__).with_name("context_pool.h"), directory / "context_pool.h")
    text = header.read_text()
    text = replace_once(text, '#include <mutex>', '#include <mutex>\n#include "context_pool.h"')
    text = replace_once(text, "    bool busy_ = false;\n};", """    bool busy_ = false;
    std::shared_ptr<harc_z3_detail::ContextPool> pool_;

    void acquire_context() {
        pool_ = harc_z3_detail::context_pool();
        context_ = pool_ ? pool_->acquire() : std::make_unique<z3::context>();
    }

public:
    ~HarcZ3ContextCache() {
        if (pool_ && context_) {
            guarded_.reset();
            solver_.reset();
            pool_->release(std::move(context_));
        }
    }
};""")
    text = replace_once(text, "if (!cache_.context_) cache_.context_ = std::make_unique<z3::context>();",
                        "if (!cache_.context_) cache_.acquire_context();")
    header.write_text(text)

def repeatable_refs(ref, directory):
    # This fixture's helper intentionally treats a process as a test run.
    # Reset only its harness copy at the same boundary in both benchmark arms.
    if not any(p.name == "uint64_unique_randomize_ref.cpp" for p in ref):
        return ref, "", ""
    assert len(ref) == 1
    text = ref[0].read_text()
    assert text.count("    static std::unordered_set<uint64_t> seen;") == 2
    for name, var in (("ref_unique_u8", "single"), ("ref_unique_multi_u8", "multi")):
        old = (f'extern "C" uint64_t {name}(uint64_t value) {{\n'
               '    static std::unordered_set<uint64_t> seen;\n'
               '    return seen.insert(value).second ? 1 : 0;')
        text = replace_once(text, old,
                            f'static std::unordered_set<uint64_t> {var};\n'
                            f'extern "C" uint64_t {name}(uint64_t value) {{\n'
                            f'    return {var}.insert(value).second ? 1 : 0;')
    ref_out = directory / ref[0].name
    ref_out.write_text(text + '\nextern "C" void bench_reset_ref() { single.clear(); multi.clear(); }\n')
    return [ref_out], 'extern "C" void bench_reset_ref();', 'bench_reset_ref();'

def build(name):
    name, top, dut, extras, refs, test = rows[name]
    d = out / name
    original, inst = d / "plain", d / "profile"
    original.mkdir(parents=True,exist_ok=True)
    inst.mkdir(exist_ok=True)
    sv = [root / "tests/dut" / x for x in dut.split()]
    ref = [root / "tests/dut" / x for x in refs.split()]
    sources = [root / "tests/fixtures" / x for x in [name+".harc",*extras.split()]]
    cmd = [harc,"sim","--seed","7","--emit-only","--top",top,"--outdir",original,
           *[v for p in sv for v in ("--sv",p)],*[v for p in ref for v in ("--ref-src",p)]]
    if test:
        cmd += ["--test",test]
    run(cmd+sources,d/"emit.log")
    cpp, = original.glob("*.cpp")
    text = cpp.read_text()
    assert 'harc_z3_rt.h' in text, name
    for h in original.glob("*.h"):
        shutil.copyfile(h,inst/h.name)
    for variant in (original, inst):
        overlay(variant)
    ref, reset_decl, reset_call = repeatable_refs(ref, d)
    shutil.copyfile(Path(__file__).with_name("counters.h"),inst/"counters.h")
    rt = inst/"harc_z3_rt.h"
    h = rt.read_text().replace("#include <z3++.h>",'#include "counters.h"\n#include <z3++.h>')
    for expr,part in [("std::make_unique<z3::context>()","Context"),("std::make_unique<z3::solver>(context())","Solver")]:
        assert expr in h
        h = h.replace(expr, f"([&] {{ cold_profile::Init measure{{cold_profile::{part}}}; return {expr}; }})()")
    rt.write_text(h)
    ph = inst / "context_pool.h"
    ph.write_text(replace_once(ph.read_text(), "return std::make_unique<z3::context>();",
                               "cold_profile::Init measure{cold_profile::Context}; "
                               "return std::make_unique<z3::context>();"))
    assert text.count("int main(") == 1, name
    driver = reset_decl + r"""
int main(int argc, char** argv) {
    const char* option = std::getenv("HARC_PROFILE_REPEATS");
    const int n = option ? std::atoi(option) : 1;
    const char* prefix = std::getenv("HARC_PROFILE_TRACE_PREFIX");
    for (int i = 0; i < n; ++i) {
        if (prefix) {
            const unsigned seeds[] = {7, 7, 7, 19, 7, 73, 7};
            const auto path = std::string(prefix) + "." + std::to_string(i) + ".jsonl";
            setenv("HARC_TRACE", path.c_str(), 1);
            setenv("HARC_SEED", std::to_string(seeds[i % 7]).c_str(), 1);
        }
        RESET_REFERENCE
        const int status = run_original_fixture_main(argc, argv);
        if (status) return status;
    }
    return 0;
}
"""
    text = text.replace("int main(", "static int run_original_fixture_main(") + driver.replace("RESET_REFERENCE", reset_call)
    cpp.write_text(text)
    pattern=r'(int run_\w+\(int argc, char\*\* argv\) \{)'
    text,n = re.subn(pattern,r'\1\n    cold_profile::Sim measure_sim;',text)
    assert n,name
    mark="auto _harc_rt_generated_solver = [&]() -> harc_rt::random::HarcSolveStatus {"
    assert mark in text,name
    text=text.replace(mark,mark+"\n    cold_profile::Draw measure_draw{__LINE__};")
    (inst/cpp.name).write_text(text)
    binaries=[]
    lib=read("pkg-config","--variable=libdir","z3")
    for variant in (original,inst):
        obj=variant/"obj_dir"
        run(["verilator","--cc","--exe","--build","-Wno-fatal","-Wno-WIDTH","-Wno-BLKANDNBLK","-Wno-UNOPTFLAT",
             "--no-timing","--top-module",top,"--Mdir",obj,"-MAKEFLAGS","CFG_CXXFLAGS_STD=-std=gnu++20 CXX=c++",
             "-CFLAGS","-I"+str(variant)+" "+read("pkg-config","--cflags","z3"),
             "-LDFLAGS",read("pkg-config","--libs","z3")+f" -Wl,-rpath,{lib}",
             *sv,variant/cpp.name,*ref], variant/"build.log")
        binaries.append(obj/f"V{top}")
    return binaries,test

def simulate(binary,test,seed,**extra):
    start=time.perf_counter_ns()
    p=subprocess.run([binary]+(["--test",test] if test else []), cwd=binary.parent,
                     env={**env,"HARC_SEED":str(seed),**extra}, capture_output=True,text=True,check=True,timeout=90)
    ns=time.perf_counter_ns()-start
    assert p.stdout.count("ALL TESTS PASSED") >= int(extra.get("HARC_PROFILE_REPEATS", "1")), p.stdout[-3000:]
    return ns,p

binaries={}
excluded={}
with concurrent.futures.ThreadPoolExecutor(max_workers=args.jobs) as pool:
    tasks={pool.submit(build,name):name for name in names}
    for f in concurrent.futures.as_completed(tasks):
        name=tasks[f]
        try: binaries[name]=f.result()
        except (AssertionError,subprocess.CalledProcessError) as e:
            excluded[name]=str(e)
        print("Build",name,"ready" if name in binaries else excluded[name],flush=True)
if excluded:
    raise SystemExit(f"Failed to build {', '.join(excluded)}. See fixture logs under {out}.")

def verify_isolation(first_fixture):
    source = Path(__file__).with_name("isolation.cpp")
    headers = out / first_fixture / "plain"
    probe = out / "isolation"
    libdir = read("pkg-config", "--variable=libdir", "z3")
    run(["c++", "-std=c++20", "-I" + str(headers), source,
         *read("pkg-config", "--cflags", "--libs", "z3").split(),
         f"-Wl,-rpath,{libdir}", "-o", probe], out / "isolation-build.log")
    subprocess.run([probe], env={**env, "HARC_EXPERIMENTAL_Z3_CONTEXT_POOL": "1"}, check=True)

verify_isolation(next(iter(binaries)))
trace = {}
repeated = {}
profile = {}
for name, (bins, test) in binaries.items():
    plain, instrumented = bins
    files = [out / name / label for label in ("fresh", "pooled")]
    for prefix, use_pool in zip(files, ("0", "1")):
        simulate(plain, test, 7, HARC_PROFILE_REPEATS="7",
                 HARC_PROFILE_TRACE_PREFIX=str(prefix), HARC_EXPERIMENTAL_Z3_CONTEXT_POOL=use_pool)
    def draws(prefix, i):
        return [event["fields"] for line in Path(f"{prefix}.{i}.jsonl").read_text().splitlines()
                if (event := json.loads(line))["type"] == "randomize"]

    seed7 = (0, 1, 2, 4, 6)
    assert draws(files[0], 0)
    repeated[name] = {
        label: {i: draws(prefix, i) == draws(prefix, 0) for i in seed7[1:]}
        for label, prefix in zip(("fresh", "pooled"), files)
    }
    assert all(repeated[name]["fresh"].values()), name
    trace[name] = [draws(files[0], i) == draws(files[1], i) for i in range(7)]
    profile[name] = {}
    for label, use_pool in (("fresh", "0"), ("pooled", "1")):
        _, p = simulate(instrumented, test, 7, HARC_PROFILE_REPEATS=str(args.repeats),
                        HARC_EXPERIMENTAL_Z3_CONTEXT_POOL=use_pool)
        profile[name][label] = json.loads(next(x[8:] for x in p.stderr.splitlines() if x.startswith("PROFILE ")))
    print("Replay", name, trace[name], flush=True)
samples = []
for i in range(args.rounds):
    seed = (7, 19, 73)[i % 3]
    row = {}
    for name in names:
        (plain, _), test = binaries[name]
        values = {}
        order = ("fresh", "pooled") if i % 2 == 0 else ("pooled", "fresh")
        for label in order:
            values[label], _ = simulate(plain, test, seed, HARC_PROFILE_REPEATS=str(args.repeats),
                                       HARC_EXPERIMENTAL_Z3_CONTEXT_POOL="1" if label == "pooled" else "0")
        row[name] = values
    samples.append({"seed": seed, "fixtures": row})
    print("Round", i + 1, "fixtures", len(row), flush=True)
assert samples[-1]["fixtures"]
(out/"results.json").write_text(json.dumps({
    "fixture_revision": read("git", "-C", str(root), "rev-parse", "HEAD"),
    "compiler": read(str(harc), "--version"), "platform": platform.platform(),
    "z3": read("pkg-config", "--modversion", "z3"), "verilator": read("verilator", "--version"),
    "repeats_per_process": args.repeats, "trace_seeds": [7, 7, 7, 19, 7, 73, 7],
    "replay_matches_fresh": trace, "seed7_repeat_matches_first": repeated,
    "isolation_probe_passed": True, "excluded": excluded, "profile": profile,
    "samples": samples}, indent=2)+"\n")
