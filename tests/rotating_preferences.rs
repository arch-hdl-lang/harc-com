//! Executed regression for issue #946.
use std::{fs, process::Command};

#[test]
fn rotating_preferences_diversify_and_replay() {
    let present = Command::new("verilator")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success());
    assert!(
        present || std::env::var_os("HARC_REQUIRE_VERILATOR").is_none(),
        "Verilator required"
    );
    if !present {
        eprintln!("skipping range simulation: Verilator absent");
        return;
    }
    let dir = std::env::temp_dir().join(format!("harc_rotating_sim_{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    for backend in ["tbir"] {
        let mut traces = Vec::new();
        for seed in [1, 2, 424242, 1] {
            let trace = dir.join(format!("{backend}-{seed}.jsonl"));
            let out = Command::new(env!("CARGO_BIN_EXE_harc"))
                .env("HARC_NO_LEARN", "1")
                .args([
                    "sim",
                    "--sv",
                    "tests/dut/top_counter.sv",
                    "--top",
                    "Top",
                    "--codegen",
                    backend,
                    "--seed",
                    &seed.to_string(),
                    "tests/fixtures/randomize_rotating_preferences_test.harc",
                    "--outdir",
                ])
                .arg(dir.join(backend))
                .arg("--record-trace")
                .arg(&trace)
                .output()
                .unwrap();
            let log = format!(
                "{}\n{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(
                out.status.success() && log.contains("ALL TESTS PASSED"),
                "{backend}/{seed}: {log}"
            );
            assert!(!log.contains("*BLOCKED*"), "false unreachable goal: {log}");
            let values: std::collections::HashSet<_> = log
                .lines()
                .filter_map(|line| line.split("DRAW a=").nth(1))
                .filter_map(|line| line.split_whitespace().next())
                .collect();
            assert!(
                values.len() >= 8,
                "collapsed stimulus: {backend}/{seed}: {log}"
            );
            let samples: Vec<String> = fs::read_to_string(trace)
                .unwrap()
                .lines()
                .filter(|line| line.contains("\"type\":\"randomize\""))
                .map(str::to_owned)
                .collect();
            assert_eq!(samples.len(), 20);
            traces.push(samples);
        }
        assert_eq!(traces[0], traces[3], "same seed must replay");
        assert_ne!(traces[0], traces[1], "different seeds must vary");
        assert_ne!(traces[0], traces[2], "different seeds must vary");
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn incremental_preferences_rotate_preserve_hard_constraints_and_balance_scopes() {
    let dir = std::env::temp_dir().join(format!("harc_rotating_unit_{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let source = dir.join("test.cpp");
    let binary = dir.join("test");
    fs::write(
        &source,
        r#"
#include "harc_random_rt.h"
#include "harc_z3_rt.h"
#include <cassert>
int main() {
    z3::context ctx;
    z3::solver solver(ctx);
    auto a = ctx.int_const("a"), b = ctx.int_const("b"), c = ctx.int_const("c");
    solver.add(a >= 0 && b >= 0 && c >= 0 && a+b+c == 15);
    z3::expr_vector prefs(ctx);
    prefs.push_back(a == 15); prefs.push_back(b == 15); prefs.push_back(c == 15);
    for (unsigned i = 0; i < 9; ++i) {
        solver.push();
        assert(harc_z3_incremental_preferences(solver, prefs, i));
        assert(solver.check() == z3::sat);
        assert(solver.get_model().eval(prefs[i % 3]).is_true());
        solver.pop();
    }
    // Rejected trials and accepted preferences must not leak out of the frame.
    solver.add(a == 5 && b == 5 && c == 5);
    assert(solver.check() == z3::sat);
    assert(harc_z3_incremental_preferences(solver, prefs, 0));
    assert(solver.check() == z3::sat);
    solver.add(a == 6);
    harc_z3_incremental_preferences(solver, prefs, 0);
    assert(solver.check() == z3::unsat);
    z3::expr_vector empty(ctx);
    assert(!harc_z3_incremental_preferences(solver, empty, 0));
    using namespace harc_rt::random;
    HarcRuntimeProblemTable table{};
    HarcRuntimeCallSite sites[] = {{7, 42, 0}, {8, 43, 0}};
    for (unsigned i = 0; i < 6; ++i) {
        auto call = harc_prepare_randomize_call(table, sites, 2, 42, 1, 0);
        assert(call.iteration == i);
        assert(call.seed == harc_seed_from(1, 7, i));
    }
    assert(harc_prepare_randomize_call(table, sites, 2, 43, 1, 0).iteration == 0);
}
"#,
    )
    .unwrap();
    let flags = Command::new("pkg-config")
        .args(["--cflags", "--libs", "z3"])
        .output()
        .unwrap();
    assert!(flags.status.success(), "Z3 development files required");
    let result = Command::new("c++")
        .args(["-std=c++20", "-Iruntime"])
        .arg(&source)
        .arg("-o")
        .arg(&binary)
        .args(String::from_utf8(flags.stdout).unwrap().split_whitespace())
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let result = Command::new(&binary).output().unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn renderer_rotates_unless_solve_order_is_explicit() {
    use harc::codegen::{cpp_tb, tbir};
    for (clause, rotation) in [
        ("", "_harc_rt_iteration"),
        (
            " with\n            solve_order(t.a, t.b)\n        end randomize",
            "0",
        ),
    ] {
        let source = format!(
            r#"
transaction Split
    a : uint<8> with [range(0, 15)]
    b : uint<8> with [range(0, 15)]
    keep a + b == 15
end transaction Split
test RotationTest
    let dut : Top
    run
        let t : Split
        randomize(t){clause}
    end run
end test RotationTest
"#
        );
        let parsed = harc::parser::parse_source(&source).unwrap();
        let program = harc::ir::lower::lower_program(&parsed).unwrap();
        for cpp in [tbir::emit(&program, &parsed, &cpp_tb::EmitOpts::default()).unwrap()] {
            assert!(cpp.contains("auto _harc_rt_iteration = _harc_rt_call.iteration;"));
            assert!(cpp.contains(&format!(
                "harc_z3_incremental_preferences(_s, _harc_preferences, {rotation})"
            )));
        }
    }
}
