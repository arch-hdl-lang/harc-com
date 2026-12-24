#[test]
fn cli_indexed_and_wide_ports_execute() {
    if std::process::Command::new("verilator")
        .arg("--version")
        .output()
        .is_err()
    {
        assert!(std::env::var_os("HARC_REQUIRE_VERILATOR").is_none());
        return;
    }
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let out = std::env::temp_dir().join(format!("harc-sv-indexed-{}", std::process::id()));
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_harc"))
        .args([
            "sim",
            "--integer-semantics",
            "sv",
            "--top",
            "SvIntegerIndexed",
            "--sv",
        ])
        .arg(root.join("tests/dut/sv_integer_indexed.sv"))
        .arg(root.join("tests/fixtures/sv_integer_indexed_test.harc"))
        .arg("--outdir")
        .arg(&out)
        .output()
        .unwrap();
    let text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.status.success(), "{text}");
    assert!(
        text.contains("SIGNED_WIDE a=ffffffffffffffffffffffffffffffff b=1ffffffffffffffff"),
        "{text}"
    );
    assert!(text.contains("INDEX_GUARD packed=0 array=0"), "{text}");
    assert!(
        text.contains("SV_INDEXED_WIDE_PASS narrow=16 lane=128"),
        "{text}"
    );
    let failing_source = include_str!("fixtures/sv_integer_indexed_test.harc").replace(
        "        log(info, \"SV_INDEXED_WIDE_PASS", "        assert 0 else fail(\"FAIL_INDEX=${dut.array_out[huge]}\")\n        log(info, \"SV_INDEXED_WIDE_PASS");
    let failing_path = out.join("failure.harc");
    std::fs::write(&failing_path, failing_source).unwrap();
    let failed = std::process::Command::new(env!("CARGO_BIN_EXE_harc"))
        .args([
            "sim",
            "--integer-semantics",
            "sv",
            "--top",
            "SvIntegerIndexed",
            "--sv",
        ])
        .arg(root.join("tests/dut/sv_integer_indexed.sv"))
        .arg(&failing_path)
        .arg("--outdir")
        .arg(out.join("failure-build"))
        .output()
        .unwrap();
    let failed_text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&failed.stdout),
        String::from_utf8_lossy(&failed.stderr)
    );
    assert!(!failed.status.success(), "{failed_text}");
    assert!(failed_text.contains("FAIL_INDEX=0"), "{failed_text}");
    std::fs::remove_dir_all(out).unwrap();
}

#[test]
fn noncanonical_index_ranges_fail_closed() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let out = std::env::temp_dir().join(format!("harc-sv-index-ranges-{}", std::process::id()));
    std::fs::create_dir_all(&out).unwrap();
    let source = include_str!("dut/sv_integer_indexed.sv");
    for (from, to) in [
        ("[3:0][7:0]", "[0:3][7:0]"),
        ("[3:0][7:0]", "[7:4][7:0]"),
        ("[0:3]", "[2:5]"),
    ] {
        let path = out.join("dut.sv");
        std::fs::write(&path, source.replace(from, to)).unwrap();
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_harc"))
            .args([
                "sim",
                "--emit-only",
                "--integer-semantics",
                "sv",
                "--top",
                "SvIntegerIndexed",
                "--sv",
            ])
            .arg(&path)
            .arg(root.join("tests/fixtures/sv_integer_indexed_test.harc"))
            .arg("--outdir")
            .arg(out.join("build"))
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&output.stderr);
        assert!(
            !output.status.success(),
            "noncanonical range accepted: {from} -> {to}"
        );
        assert!(text.contains("zero-based"), "{text}");
    }
    std::fs::remove_dir_all(out).unwrap();
}
