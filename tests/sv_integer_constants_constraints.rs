use std::path::Path;
use std::process::Command;

const FIXTURE: &str = "tests/fixtures/sv_integer_constants_constraints_test.harc";

fn harc() -> Command {
    Command::new(env!("CARGO_BIN_EXE_harc"))
}

#[test]
fn sv_constant_and_constraint_inspection() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let file = root.join(FIXTURE);
    let checked = harc()
        .args(["check", "--integer-semantics", "sv"])
        .arg(&file)
        .output()
        .unwrap();
    assert!(
        checked.status.success(),
        "{}",
        String::from_utf8_lossy(&checked.stderr)
    );

    let dumped = harc()
        .args(["dump-ir", "--pass", "sv-integer-sizing"])
        .arg(&file)
        .output()
        .unwrap();
    assert!(
        dumped.status.success(),
        "{}",
        String::from_utf8_lossy(&dumped.stderr)
    );
    let ir = String::from_utf8(dumped.stdout).unwrap();
    for shape in [
        "1099511627776:u64",
        "constraint c0 SizedSample fields=[src, neg, mask, count, result]",
        "BitNot:u64(ZeroExtend:u64(%0:u8))",
        "Shr:s8(%1:s8",
        "Shl:u8(%0:u8, %3:u128)",
        "Gt:u1(Reinterpret:u8(%1:s8), 64:u8)",
    ] {
        assert!(ir.contains(shape), "missing {shape}:\n{ir}");
    }

    let path = std::env::temp_dir().join(format!(
        "harc-sv-unsupported-constraint-{}.harc",
        std::process::id()
    ));
    let input = std::fs::read_to_string(file)
        .unwrap()
        .replace("r.mask == ONES", "r.mask == dut.count_out");
    std::fs::write(&path, input).unwrap();
    let rejected = harc()
        .args(["check", "--integer-semantics", "sv"])
        .arg(&path)
        .output()
        .unwrap();
    std::fs::remove_file(path).unwrap();
    assert!(
        !rejected.status.success(),
        "accepted a live DUT expression as a runtime snapshot"
    );
    assert!(
        String::from_utf8_lossy(&rejected.stderr).contains("SV randomize constraint"),
        "{}",
        String::from_utf8_lossy(&rejected.stderr)
    );
}

#[test]
fn sv_constraints_use_declared_widths_in_live_solver() {
    if Command::new("verilator").arg("--version").output().is_err() {
        assert!(std::env::var_os("HARC_REQUIRE_VERILATOR").is_none());
        return;
    }
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let out = std::env::temp_dir().join(format!("harc-sv-constant-solver-{}", std::process::id()));
    let output = harc()
        .args(["sim", "--integer-semantics", "sv", "--top", "Top", "--sv"])
        .arg(root.join("tests/dut/top_counter.sv"))
        .arg(root.join(FIXTURE))
        .arg("--outdir")
        .arg(&out)
        .output()
        .unwrap();
    let log = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.status.success(), "{log}");
    assert!(
        log.contains("SV_CONSTANTS_CONSTRAINTS_PASS shift=10000000000"),
        "{log}"
    );
    std::fs::remove_dir_all(out).unwrap();
}
