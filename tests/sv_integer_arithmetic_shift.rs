use std::{path::Path, process::Command};

const FIXTURE: &str = "tests/fixtures/sv_integer_arithmetic_shift_test.harc";

fn harc() -> Command {
    Command::new(env!("CARGO_BIN_EXE_harc"))
}

#[test]
fn parser_separates_shift_tokens_from_three_generic_closes() {
    use harc::ast::{BinaryOp, ExprKind, Item};
    // Closing angles and arithmetic shift share the same spelling.
    let source = "struct Triple\n    value : queue<queue<uint<8>>>\nend struct Triple\n                  const S = 4 + 4 >>> 1 >> 1\n";
    let file = harc::parser::parse_source(source).unwrap();
    let Item::Const(decl) = &file.items[1] else {
        panic!("expected constant")
    };
    let ExprKind::Binary {
        op: BinaryOp::Shr,
        lhs,
        ..
    } = decl.value.kind.as_ref()
    else {
        panic!("expected left-associative right shifts")
    };
    assert!(
        matches!(lhs.kind.as_ref(), ExprKind::Binary { op: BinaryOp::Ashr, lhs, .. }
        if matches!(lhs.kind.as_ref(), ExprKind::Binary { op: BinaryOp::Add, .. }))
    );
}

#[test]
fn sv_arithmetic_shift_inspection_and_legacy_gate() {
    let file = Path::new(env!("CARGO_MANIFEST_DIR")).join(FIXTURE);
    let check = harc()
        .args(["check", "--integer-semantics", "sv"])
        .arg(&file)
        .output()
        .unwrap();
    let notes = String::from_utf8_lossy(&check.stderr);
    assert!(check.status.success(), "{notes}");
    assert!(
        notes
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .contains("result is filled with the sign bit"),
        "{notes}"
    );
    let dump = harc()
        .args(["dump-ir", "--pass", "sv-integer-sizing"])
        .arg(&file)
        .output()
        .unwrap();
    assert!(
        dump.status.success(),
        "{}",
        String::from_utf8_lossy(&dump.stderr)
    );
    let ir = String::from_utf8_lossy(&dump.stdout);
    for expected in [
        "Ashr:s64(SignExtend:s64(",
        "Ashr:s128(",
        "Ashr:u16(ZeroExtend:u16(Reinterpret:u8(",
    ] {
        assert!(ir.contains(expected), "missing {expected}:\n{ir}");
    }

    let path = std::env::temp_dir().join(format!("harc-ashr-legacy-{}.harc", std::process::id()));
    std::fs::write(
        &path,
        "function f(x: sint<8>) -> sint<8>\n    return x >>> 1\nend function f\n",
    )
    .unwrap();
    let legacy = harc().arg("check").arg(&path).output().unwrap();
    std::fs::write(&path, "const SKIP : bool = false && ((1 >>> 1) != 0)\n").unwrap();
    let legacy_constant = harc().arg("check").arg(&path).output().unwrap();
    let constant_error = String::from_utf8_lossy(&legacy_constant.stderr);
    assert!(
        !legacy_constant.status.success()
            && constant_error.contains("`>>>` requires --integer-semantics sv"),
        "{constant_error}"
    );
    std::fs::write(&path, "relation Shift(x) = (x >>> 1) == 0\n").unwrap();
    let legacy_relation = harc().arg("check").arg(&path).output().unwrap();
    let relation_error = String::from_utf8_lossy(&legacy_relation.stderr);
    assert!(
        !legacy_relation.status.success()
            && relation_error.contains("`>>>` requires --integer-semantics sv"),
        "{relation_error}"
    );
    std::fs::remove_file(path).unwrap();
    assert!(!legacy.status.success());
    let error = String::from_utf8_lossy(&legacy.stderr);
    assert!(
        error.contains("`>>>` requires --integer-semantics sv"),
        "{error}"
    );
}

#[test]
fn sv_arithmetic_shift_executes_in_tbir_and_z3() {
    if Command::new("verilator").arg("--version").output().is_err() {
        assert!(std::env::var_os("HARC_REQUIRE_VERILATOR").is_none());
        return;
    }
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let out = std::env::temp_dir().join(format!("harc-sv-ashr-{}", std::process::id()));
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
    assert!(
        run.status.success() && log.contains("SV_ARITHMETIC_SHIFT_PASS"),
        "{log}"
    );
    std::fs::remove_dir_all(out).unwrap();
}
