use std::path::Path;
use std::process::Command;

const FIXTURE: &str = "tests/fixtures/sv_integer_constraint_captures_test.harc";

fn harc() -> Command {
    Command::new(env!("CARGO_BIN_EXE_harc"))
}

#[test]
fn capture_preview_uses_sv_types_and_reports_unresolved_dut_samples() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let input = root.join(FIXTURE);
    let check = harc()
        .args(["check", "--integer-semantics", "sv"])
        .arg(&input)
        .output()
        .unwrap();
    let notes = String::from_utf8_lossy(&check.stderr);
    assert!(check.status.success(), "{notes}");
    assert!(notes.contains("SV sizing could not resolve"), "{notes}");
    let dump = harc()
        .args(["dump-ir", "--pass", "sv-integer-sizing"])
        .arg(&input)
        .output()
        .unwrap();
    assert!(
        dump.status.success(),
        "{}",
        String::from_utf8_lossy(&dump.stderr)
    );
    let ir = String::from_utf8(dump.stdout).unwrap();
    for expected in [
        "inferred:UInt(Some(32))",
        "NEEDLE:UInt(Some(8))",
        "input.bias:SInt(Some(8))",
        "_harc_sv_capture_values:UInt(Some(128))",
        "Truncate:u16(Shl:u32(",
        "UNRESOLVED: SV runtime capture type",
    ] {
        assert!(ir.contains(expected), "missing {expected}:\n{ir}");
    }

    let path =
        std::env::temp_dir().join(format!("harc-sv-capture-bad-{}.harc", std::process::id()));
    // An unknown DUT-dependent width must not hide a later unsupported clause.
    let text = std::fs::read_to_string(input).unwrap().replacen(
        "r.observed == sampled",
        "r.observed == sampled\n            r.wide == dut.count_out",
        1,
    );
    std::fs::write(&path, text).unwrap();
    let check = harc()
        .args(["check", "--integer-semantics", "sv"])
        .arg(&path)
        .output()
        .unwrap();
    std::fs::remove_file(path).unwrap();
    assert!(
        !check.status.success(),
        "invalid live DUT access accepted after an unresolved capture"
    );
    assert!(
        String::from_utf8_lossy(&check.stderr).contains("SV randomize constraint"),
        "{}",
        String::from_utf8_lossy(&check.stderr)
    );
}

#[test]
fn live_solver_snapshots_runtime_captures() {
    if Command::new("verilator").arg("--version").output().is_err() {
        assert!(std::env::var_os("HARC_REQUIRE_VERILATOR").is_none());
        return;
    }
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let out = std::env::temp_dir().join(format!("harc-sv-capture-solver-{}", std::process::id()));
    let run = harc()
        .args(["sim", "--integer-semantics", "sv", "--top", "Top", "--sv"])
        .arg(root.join("tests/dut/top_counter.sv"))
        .arg(root.join(FIXTURE))
        .arg("--outdir")
        .arg(&out)
        .output()
        .unwrap();
    let log = format!(
        "{}\n{}",
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    );
    assert!(run.status.success(), "{log}");
    assert!(log.contains("SV_RUNTIME_CAPTURES_PASS"), "{log}");
    std::fs::remove_dir_all(out).unwrap();
}
