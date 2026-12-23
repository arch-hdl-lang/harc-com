use harc::codegen::{emission::EmitOpts, merge, tbir};
use harc::ir::{lower, verify};
use harc::parser::parse_source;

const SOURCE: &str = include_str!("fixtures/sv_integer_codegen_test.harc");
fn input(source: &str) -> (harc::ir::TbProgram, harc::ast::SourceFile) {
    let file = merge::merge_for_sim(vec![parse_source(source).unwrap()], None).unwrap();
    let program = lower::lower_program(&file).unwrap();
    verify::verify_program(&program).unwrap();
    (program, file)
}
fn sv_opts() -> EmitOpts {
    EmitOpts {
        sv_integer_semantics: true,
        ..Default::default()
    }
}

#[test]
fn mode_is_opt_in_and_does_not_mutate_legacy_ir() {
    let (program, file) = input(SOURCE);
    let before = format!("{program:?}");
    let legacy = tbir::emit(&program, &file, &EmitOpts::default()).unwrap();
    let sv = tbir::emit(&program, &file, &sv_opts()).unwrap();
    assert!(sv.starts_with("// HARC integer semantics: sv-scalar-v1"));
    assert!(!legacy.contains("integer semantics: sv-scalar-v1"));
    assert_ne!(sv, legacy);
    assert_eq!(before, format!("{program:?}"));
    assert_eq!(
        legacy,
        tbir::emit(&program, &file, &EmitOpts::default()).unwrap()
    );
}

#[test]
fn unsupported_paths_fail_instead_of_falling_back() {
    for (source, expected) in [
        (
            SOURCE.replace("one << 40", "one / one"),
            "division/remainder",
        ),
        (
            SOURCE.replace(
                "wait 1 cycle",
                "assert one == 1 else fail(\"bad\")\n        wait 1 cycle",
            ),
            "statement is outside",
        ),
        (
            SOURCE.replace("uint<64> = one << 40", "uint<65> = one << 40"),
            "widths 1..=64",
        ),
    ] {
        let (program, file) = input(&source);
        let error = tbir::emit(&program, &file, &sv_opts())
            .unwrap_err()
            .to_string();
        assert!(error.contains(expected), "{error}");
    }
    let (program, file) = input(SOURCE);
    assert!(tbir::plan_split_tests(&program, &file, &sv_opts(), "sv", 1).is_err());
    assert!(tbir::common::plan_common_tests(&program, &sv_opts(), "sv").is_err());
    assert!(harc::codegen::cpp_tb::emit_with_opts(&file, sv_opts()).is_err());
    assert!(harc::codegen::cpp_tb::emit_split_tests(&file, sv_opts()).is_err());
    assert!(harc::codegen::cpp_tb::emit_common_split(&file, sv_opts(), "sv", &[]).is_err());
}

#[test]
fn cli_sv_mode_executes_issue_values() {
    if std::process::Command::new("verilator")
        .arg("--version")
        .output()
        .is_err()
    {
        assert!(
            std::env::var_os("HARC_REQUIRE_VERILATOR").is_none(),
            "Verilator required in CI"
        );
        eprintln!("Verilator unavailable: runtime test skipped (set HARC_REQUIRE_VERILATOR to require it)");
        return;
    }
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let outdir = std::env::temp_dir().join(format!("harc-sv-codegen-{}", std::process::id()));
    std::fs::create_dir_all(&outdir).unwrap();
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_harc"))
        .args(["sim", "--integer-semantics", "sv", "--top", "Top", "--sv"])
        .arg(root.join("tests/dut/top_counter.sv"))
        .arg(root.join("tests/fixtures/sv_integer_codegen_test.harc"))
        .arg("--outdir")
        .arg(&outdir)
        .output()
        .unwrap();
    let text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.status.success(), "{text}");
    assert!(
        text.contains("a=10000000000 inv64=fffffffffffffff0 sh=80 narrow=0 logical=40 over=0"),
        "{text}"
    );
    // Reuse the same output directory in legacy mode: cached SV binaries must
    // not leak into the default mode after a semantics switch.
    let legacy = std::process::Command::new(env!("CARGO_BIN_EXE_harc"))
        .args([
            "sim",
            "--integer-semantics",
            "legacy",
            "--top",
            "Top",
            "--sv",
        ])
        .arg(root.join("tests/dut/top_counter.sv"))
        .arg(root.join("tests/fixtures/sv_integer_codegen_test.harc"))
        .arg("--outdir")
        .arg(&outdir)
        .output()
        .unwrap();
    let legacy_text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&legacy.stdout),
        String::from_utf8_lossy(&legacy.stderr)
    );
    assert!(legacy.status.success(), "{legacy_text}");
    assert!(legacy_text.contains("inv64=f0"), "{legacy_text}");
    std::fs::remove_dir_all(outdir).unwrap();
}
