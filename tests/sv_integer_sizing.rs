//! Actual HARC lowering -> read-only SV sizing, without changing executable IR.
use harc::codegen::merge;
use harc::ir::{lower, passes::sv_integer_sizing, verify};
use harc::parser::parse_source;

const SOURCE: &str = r#"
function complement(x: uint<8>) -> uint<64>
    return ~x
end function complement

function shifted(x: uint<8>, n: uint<8>) -> uint<64>
    return (x << n) >> n
end function shifted

function inferred(x: uint<8>) -> uint<64>
    let y = x
    return ~y
end function inferred

function converted(x: uint<16>) -> uint<64>
    return x.trunc<8>()
end function converted

testbench SizingTb
    dut : Top
end testbench SizingTb

impl SizingTest for SizingTb
    run
        let x : uint<8> = 15
        let n : uint<8> = 1
        let a : uint<64> = complement(x)
        let b : uint<64> = shifted(x, n)
        let c : uint<64> = inferred(x)
        let w : uint<16> = 256
        let d : uint<64> = converted(w)
        wait 1 cycle
    end run
end impl SizingTest
"#;

#[test]
fn real_lowering_exposes_typed_assignments_without_mutation() {
    let parsed = parse_source(SOURCE).expect("parse");
    let merged = merge::merge_for_sim(vec![parsed], None).expect("merge");
    let program = lower::lower_program(&merged).expect("lower");
    verify::verify_program(&program).expect("verify");
    let before = format!("{program}");
    let report = sv_integer_sizing::run(&program);
    let text = report.to_string();
    assert_eq!(
        before,
        format!("{program}"),
        "preview must not mutate executable IR"
    );
    assert!(text.contains("runtime unchanged"));
    assert!(!report.assignments.is_empty());
    assert!(
        report.assignments.iter().any(|row| row.result.is_ok()),
        "{text}"
    );
    // Calls are deliberately outside this stage, not fabricated typed leaves.
    assert!(
        report.assignments.iter().any(|row| row.result.is_err()),
        "{text}"
    );
    let mut helper_rows = 0;
    let mut rejected_returns = 0;
    for row in &report.assignments {
        let function = &program.functions[row.function.index()];
        if function.name.contains("complement") || function.name.contains("shifted") {
            helper_rows += 1;
            let expr = row
                .result
                .as_ref()
                .unwrap_or_else(|e| panic!("{}: {e}", function.name));
            assert_eq!(expr.ty.width, 64);
            assert!(!expr.ty.signed);
        }
        if (function.name.contains("inferred") || function.name.contains("converted"))
            && function.ret == Some(row.destination)
        {
            rejected_returns += 1;
            assert!(
                row.result.is_err(),
                "must not guess missing source provenance"
            );
        }
    }
    assert_eq!(
        helper_rows, 2,
        "must inspect both declared return expressions: {text}"
    );
    assert_eq!(rejected_returns, 2);
}

#[test]
fn cli_registers_preview_pass_and_reports_unresolved_work() {
    let path = std::env::temp_dir().join(format!("harc-sv-sizing-{}.harc", std::process::id()));
    std::fs::write(&path, SOURCE).unwrap();
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_harc"))
        .args(["dump-ir", "--pass", "sv-integer-sizing"])
        .arg(&path)
        .output()
        .expect("run harc");
    std::fs::remove_file(&path).unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text
        .contains("sv-integer-sizing (preview; declared return contexts only; runtime unchanged)"));
    assert!(text.contains("UNRESOLVED:"), "{text}");
}
