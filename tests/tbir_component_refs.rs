//! Explicit component handles: lowering diagnostics and a real simulation.
use harc::codegen::{cpp_tb, merge, tbir};
use harc::ir::{lower, verify};
use harc::parser::parse_source;
use std::process::Command;

const SOURCE: &str = include_str!("fixtures/component_ref_handles_test.harc");

fn merged(src: &str) -> harc::ast::SourceFile {
    merge::merge_for_sim(vec![parse_source(src).expect("parse")], None).expect("merge")
}

#[test]
fn handles_lower_and_verify() {
    let file = merged(SOURCE);
    let prog = lower::lower_program(&file).expect("lower");
    verify::verify_program(&prog).expect("verify");
    let cpp = tbir::emit(&prog, &file, &cpp_tb::EmitOpts::default()).expect("emit");
    assert!(cpp.contains("harc_ref("));
    assert!(cpp.contains("Ticker* ticker = nullptr"));
    assert!(cpp.contains("Board* sb = nullptr"));
}

#[test]
fn invalid_bindings_are_rejected() {
    for (from, to) in [
        ("env.checker.sb = ref sb", "env.checker.sb = sb"),
        ("env.checker.sb = ref sb", "env.checker.sb = ref ticker"),
        ("env.checker.sb = ref sb", "env.checker.sb = ref 123"),
        (
            "copy.checker = env.checker",
            "copy.checker = ref env.checker",
        ),
        ("sb : ref Board", "sb : const ref Board"),
        ("sb : ref Board", "sb : ref uint<32>"),
        ("sb : ref Board", "sb : ref Board default 0"),
    ] {
        assert!(SOURCE.contains(from));
        let file = merged(&SOURCE.replace(from, to));
        assert!(lower::lower_program(&file).is_err(), "accepted {to}");
    }
}

#[test]
fn handles_simulate_and_fail_closed() {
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
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let dir = std::env::temp_dir().join(format!("harc_component_refs_{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp directory");
    for (name, src, expected) in [
        ("alias", SOURCE.to_owned(), None),
        ("split", SOURCE.to_owned(), None),
        (
            "unbound",
            SOURCE.replace("env.checker.sb = ref sb", "// intentionally unbound"),
            Some("unbound component ref"),
        ),
        (
            "failure",
            SOURCE.replace("assert sb.count == 2", "assert sb.count == 0"),
            Some("method alias lost"),
        ),
    ] {
        let source = dir.join(format!("{name}.harc"));
        std::fs::write(&source, src).expect("write source");
        let output = Command::new(env!("CARGO_BIN_EXE_harc"))
            .args(["sim", "--codegen", "tbir"])
            .args(if name == "split" {
                vec!["--cpp-split", "tests", "--cpp-split-layout", "common"]
            } else {
                vec![]
            })
            .arg("--sv")
            .arg(root.join("tests/dut/top_counter.sv"))
            .arg(&source)
            .args(["--top", "Top", "--outdir"])
            .arg(dir.join(name))
            .output()
            .expect("run harc");
        let log = format!(
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        match expected {
            None => assert!(output.status.success(), "{log}"),
            Some(message) => {
                assert!(!output.status.success(), "unexpected success: {log}");
                assert!(log.contains(message), "missing {message}: {log}");
            }
        }
    }
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn method_cannot_overwrite_handle_with_value() {
    let file = merged(&SOURCE.replace("emit ticker.incoming(1)", "sb = sb"));
    let prog = lower::lower_program(&file).expect("method value assignment lowers");
    let error = tbir::emit(&prog, &file, &cpp_tb::EmitOpts::default()).unwrap_err();
    assert!(
        error.to_string().contains("assignment to a ref field"),
        "{error}"
    );
}

#[test]
fn testbench_ref_qualifiers_are_never_silently_discarded() {
    for qualifier in [
        "ref Board",
        "const ref Board",
        "ref Board default 0",
        "const ref Board default 0",
    ] {
        let source = SOURCE.replace("    sb : Board\n", &format!("    sb : {qualifier}\n"));
        let file = merged(&source);
        let error = lower::lower_program(&file)
            .expect_err("testbench refs must be rejected before desugaring");
        assert!(
            error
                .to_string()
                .contains("testbench ref field `sb` is not supported"),
            "{error}"
        );
    }
}

#[test]
fn data_scoreboard_ref_qualifiers_are_not_discarded() {
    for qualifier in [
        "ref uint<32>",
        "const ref uint<32>",
        "ref uint<32> default 0",
        "const ref uint<32> default 0",
    ] {
        let source = SOURCE.replace(
            "scoreboard DataBoard\n    count : uint<32>",
            &format!("scoreboard DataBoard\n    count : {qualifier}"),
        );
        let error = lower::lower_program(&merged(&source)).expect_err("unsupported scoreboard ref");
        assert!(
            error
                .to_string()
                .contains("not supported in a data-only scoreboard"),
            "{error}"
        );
    }
}
