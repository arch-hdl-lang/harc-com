//! Shared component identity across the MT actor phase.
use std::path::Path;
use std::process::Command;

const SOURCE: &str = include_str!("fixtures/component_ref_mt_test.harc");

#[test]
fn shared_handles_in_two_actor_schedulers() {
    let present = Command::new("verilator")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success());
    assert!(
        present || std::env::var_os("HARC_REQUIRE_VERILATOR").is_none(),
        "Verilator required"
    );
    if !present {
        return;
    }
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let dir = std::env::temp_dir().join(format!("harc_component_refs_mt_{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp directory");
    for (name, common, inject_failure) in [
        ("standalone", false, false),
        ("common", true, false),
        ("failure", false, true),
        ("unbound", false, false),
    ] {
        let src = if inject_failure {
            SOURCE.replace("            board.record(v)", "            if v == 20\n                fail(\"actor scoreboard failure\")\n            end if\n            board.record(v)")
        } else if name == "unbound" {
            SOURCE.replace(
                "first.board = ref board",
                "// first board deliberately unbound",
            )
        } else {
            SOURCE.to_owned()
        };
        let source = dir.join(format!("{name}.harc"));
        std::fs::write(&source, src).expect("write source");
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_harc"));
        cmd.args(["sim", "--codegen", "tbir", "--mt", "--sv"])
            .arg(root.join("tests/dut/top_counter.sv"))
            .arg(&source)
            .args(["--top", "Top", "--outdir"])
            .arg(dir.join(name));
        if common {
            cmd.args(["--cpp-split", "tests", "--cpp-split-layout", "common"]);
        }
        let output = cmd.output().expect("run simulation");
        let log = format!(
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        if name == "unbound" {
            assert!(!output.status.success(), "unexpected success: {log}");
            assert!(log.contains("unbound component ref"), "{log}");
        } else if inject_failure {
            assert!(!output.status.success(), "unexpected success: {log}");
            assert!(log.contains("actor scoreboard failure"), "{log}");
        } else {
            assert!(output.status.success(), "{log}");
            if common {
                let runtime = std::fs::read_dir(dir.join(name))
                    .expect("common output")
                    .filter_map(Result::ok)
                    .find(|entry| {
                        entry
                            .file_name()
                            .to_string_lossy()
                            .ends_with("__runtime.cpp")
                    })
                    .expect("common runtime emitted");
                let cpp = std::fs::read_to_string(runtime.path()).expect("common runtime");
                assert!(cpp.contains("actor_worker = std::thread"));
                assert!(
                    cpp.contains("for (auto& scheduler : ctx.actor_schedulers) scheduler->tick()")
                );
            }
            if !common {
                let cpp = std::fs::read_to_string(dir.join(name).join(format!("{name}.cpp")))
                    .expect("generated C++");
                assert!(cpp.contains("_first_req_drv_sched.tick()"));
                assert!(cpp.contains("_second_req_drv_sched.tick()"));
                assert!(cpp.contains("std::thread _actor_worker"));
                // Reuse the built executable to check ordering on repeated runs.
                for _ in 0..3 {
                    let run = Command::new(dir.join(name).join("obj_dir/VTop"))
                        .output()
                        .expect("run built simulator");
                    assert!(
                        run.status.success(),
                        "{}",
                        String::from_utf8_lossy(&run.stdout)
                    );
                }
            }
        }
    }
    let _ = std::fs::remove_dir_all(dir);
}


// The queued driver observes bindings at dispatch, while the cooperative
// driver observes them at emit. A mode-independent check cannot diagnose
// from only one of those states when the binding changes between them.
#[test]
fn queued_binding_analysis_preserves_valid_timing() {
    use harc::codegen::merge::merge_for_sim;
    use harc::ir::lower::lower_program;
    use harc::parser::parse_source;

    let prefix = SOURCE.split("    run\n").next().unwrap();
    for body in [
        "        first.ticker = ref ticker\n        emit first.req(10)\n        wait 0 cycles\n        first.board = ref board\n        wait 2 cycles",
        "        first.ticker = ref ticker\n        emit first.req(10)\n        wait until true\n        first.board = ref board\n        wait 2 cycles",
        "        first.ticker = ref ticker\n        first.board = ref board\n        emit first.req(10)\n        first = second\n        wait 2 cycles",
    ] {
        let source = format!("{prefix}    run\n{body}\n    end run\nend test SharedHandles\n");
        let file = merge_for_sim(vec![parse_source(&source).unwrap()], None).unwrap();
        lower_program(&file).expect(body);
    }
}


#[test]
fn queued_handler_binding_checks_propagate_constant_payload() {
    use harc::codegen::merge::merge_for_sim;
    use harc::ir::lower::lower_program;
    use harc::parser::parse_source;

    let prefix = SOURCE.split("    run\n").next().unwrap().replace(
        "            board.record(v)",
        "            if v != 0\n                board.record(v)\n            end if",
    );
    for (payload, bound_needed) in [(0, false), (1, true)] {
        let source = format!("{prefix}    run\n        first.ticker = ref ticker\n        emit first.req({payload})\n        wait 2 cycles\n    end run\nend test SharedHandles\n");
        let file = merge_for_sim(vec![parse_source(&source).unwrap()], None).unwrap();
        let result = lower_program(&file);
        if bound_needed {
            assert!(result.expect_err("unbound board").to_string().contains("first.board"));
        } else {
            result.expect("disabled callback");
        }
    }
}
