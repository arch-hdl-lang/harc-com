use std::{path::Path, process::Command};

const FIXTURE: &str = "tests/fixtures/sv_integer_relation_constraints_test.harc";

fn harc() -> Command {
    Command::new(env!("CARGO_BIN_EXE_harc"))
}

#[test]
fn sv_relation_inspection_and_invalid_calls() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let fixture = root.join(FIXTURE);
    let output = harc()
        .args(["dump-ir", "--pass", "sv-integer-sizing"])
        .arg(&fixture)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let ir = String::from_utf8(output.stdout).unwrap();
    for expected in [
        "relation value",
        "Shl:u64(",
        "Truncate:u8(",
        "source.value:UInt(Some(128))",
        "inferred:UInt(Some(32))",
    ] {
        assert!(ir.contains(expected), "missing {expected}:\n{ir}");
    }

    let path = std::env::temp_dir().join(format!(
        "harc-sv-relation-check-{}.harc",
        std::process::id()
    ));
    let source = std::fs::read_to_string(fixture).unwrap();
    for (from, to, reason) in [
        (
            "Wrap(sample, 16'h0100 + inferred)",
            "Wrap(sample)",
            "argument count",
        ),
        (
            "Wrap(sample, 16'h0100 + inferred)",
            "Wrap(narrow = inferred, r = sample)",
            "parameter position",
        ),
        (
            "Wrap(sample, 16'h0100 + inferred)",
            "Wrap(source, inferred)",
            "record argument type",
        ),
        (
            "= r.wrapped == narrow",
            "= Wrap(r, narrow)",
            "recursive relation",
        ),
        (
            "= r.wrapped == narrow",
            "= r.wrapped == inferred",
            "no captured integral",
        ),
        (
            "= r.wrapped == narrow",
            "= r.wrapped == narrow / 2",
            "unsupported SV constraint arithmetic",
        ),
    ] {
        std::fs::write(&path, source.replacen(from, to, 1)).unwrap();
        let output = harc()
            .args(["check", "--integer-semantics", "sv"])
            .arg(&path)
            .output()
            .unwrap();
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(
            !output.status.success() && error.contains(reason),
            "{to}: {error}"
        );
    }
    // A missing interface in the first clause must not hide an
    // unsupported operation in a later relation body.
    let unresolved_then_invalid = source
        .replace(
            "        while count < 3",
            "        let from_dut = dut.count_out\n        while count < 3",
        )
        .replace("amount = (one << 40) + inferred", "amount = from_dut")
        .replace("= r.wrapped == narrow", "= r.wrapped == narrow / 2");
    std::fs::write(&path, unresolved_then_invalid).unwrap();
    let output = harc()
        .args(["check", "--integer-semantics", "sv"])
        .arg(&path)
        .output()
        .unwrap();
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success() && error.contains("unsupported SV constraint arithmetic"),
        "{error}"
    );

    // Acyclic relation expansion is bounded even when each body calls
    // the previous relation twice.
    let mut deep = String::from("relation Twice0(x) = x == 7\n");
    for index in 1..14 {
        use std::fmt::Write;
        let child = index - 1;
        writeln!(
            deep,
            "relation Twice{index}(x) = Twice{child}(x) && Twice{child}(x)"
        )
        .unwrap();
    }
    deep.push_str(&source.replace("Expected(fixed)", "Twice13(fixed)"));
    std::fs::write(&path, deep).unwrap();
    let output = harc()
        .args(["check", "--integer-semantics", "sv"])
        .arg(&path)
        .output()
        .unwrap();
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success() && error.contains("exceeds the node budget"),
        "{error}"
    );

    std::fs::remove_file(path).unwrap();
}

#[test]
fn sv_relation_captures_execute_in_live_solver() {
    if Command::new("verilator").arg("--version").output().is_err() {
        assert!(std::env::var_os("HARC_REQUIRE_VERILATOR").is_none());
        return;
    }
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let dir = std::env::temp_dir().join(format!("harc-sv-relation-sim-{}", std::process::id()));
    let output = harc()
        .args(["sim", "--integer-semantics", "sv", "--top", "Top", "--sv"])
        .arg(root.join("tests/dut/top_counter.sv"))
        .arg(root.join(FIXTURE))
        .arg("--outdir")
        .arg(&dir)
        .output()
        .unwrap();
    let log = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.status.success() && log.contains("SV_RELATIONS_PASS"),
        "{log}"
    );
    std::fs::remove_dir_all(dir).unwrap();
}
