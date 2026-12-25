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
fn wider_elements_and_declared_ranges_execute() {
    if std::process::Command::new("verilator")
        .arg("--version")
        .output()
        .is_err()
    {
        assert!(std::env::var_os("HARC_REQUIRE_VERILATOR").is_none());
        return;
    }
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let out = std::env::temp_dir().join(format!("harc-sv-ranges-{}", std::process::id()));
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_harc"))
        .args([
            "sim",
            "--integer-semantics",
            "sv",
            "--top",
            "SvIntegerRanges",
            "--sv",
        ])
        .arg(root.join("tests/dut/sv_integer_ranges.sv"))
        .arg(root.join("tests/fixtures/sv_integer_ranges_test.harc"))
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
    assert!(text.contains("RANGES_PASS wide=80000000000000000000000000000005 signed=1ffffffffffffffff guard=00000000000000000"), "{text}");
    // The backend's unpacked storage uses ascending numeric indices even
    // when the source declaration reverses direction.
    let reversed = out.join("reversed.sv");
    std::fs::write(
        &reversed,
        include_str!("dut/sv_integer_ranges.sv")
            .replace("[5:2]", "[2:5]")
            .replace("[-2:1]", "[1:-2]"),
    )
    .unwrap();
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_harc"))
        .args([
            "sim",
            "--integer-semantics",
            "sv",
            "--top",
            "SvIntegerRanges",
            "--sv",
        ])
        .arg(&reversed)
        .arg(root.join("tests/fixtures/sv_integer_ranges_test.harc"))
        .arg("--outdir")
        .arg(out.join("reversed-build"))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let failure = out.join("failure.harc");
    std::fs::write(&failure, include_str!("fixtures/sv_integer_ranges_test.harc")
        .replace("        log(info, \"RANGES_PASS", "        assert 0 else fail(\"RANGE_FAILURE signed=${dut.signed_out[low]:x} guard=${dut.signed_out[huge]:x}\")\n        log(info, \"RANGES_PASS")).unwrap();
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_harc"))
        .args([
            "sim",
            "--integer-semantics",
            "sv",
            "--top",
            "SvIntegerRanges",
            "--sv",
        ])
        .arg(&reversed)
        .arg(&failure)
        .arg("--outdir")
        .arg(out.join("failure-build"))
        .output()
        .unwrap();
    let text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!output.status.success(), "{text}");
    assert!(
        text.contains("RANGE_FAILURE signed=1ffffffffffffffff guard=00000000000000000"),
        "{text}"
    );
    std::fs::remove_dir_all(out).unwrap();
}

#[test]
fn unsupported_unpacked_shapes_fail_closed() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let out =
        std::env::temp_dir().join(format!("harc-sv-unsupported-ranges-{}", std::process::id()));
    std::fs::create_dir_all(&out).unwrap();
    for replacement in ["[5:2][0:1]", "[UNKNOWN:2]"] {
        let path = out.join("dut.sv");
        std::fs::write(
            &path,
            include_str!("dut/sv_integer_ranges.sv").replace("[5:2]", replacement),
        )
        .unwrap();
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_harc"))
            .args([
                "sim",
                "--emit-only",
                "--integer-semantics",
                "sv",
                "--top",
                "SvIntegerRanges",
                "--sv",
            ])
            .arg(&path)
            .arg(root.join("tests/fixtures/sv_integer_ranges_test.harc"))
            .arg("--outdir")
            .arg(out.join("build"))
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&output.stderr);
        assert!(
            !output.status.success(),
            "unsupported range accepted: {replacement}"
        );
        assert!(text.contains("interface catalog"), "{text}");
    }
    let path = out.join("wide.sv");
    std::fs::write(
        &path,
        include_str!("dut/sv_integer_ranges.sv").replace("[127:0]", "[128:0]"),
    )
    .unwrap();
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_harc"))
        .args([
            "sim",
            "--emit-only",
            "--integer-semantics",
            "sv",
            "--top",
            "SvIntegerRanges",
            "--sv",
        ])
        .arg(&path)
        .arg(root.join("tests/fixtures/sv_integer_ranges_test.harc"))
        .arg("--outdir")
        .arg(out.join("wide-build"))
        .output()
        .unwrap();
    assert!(
        !output.status.success(),
        "129-bit unpacked elements accepted"
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("width 1..=128"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    std::fs::remove_dir_all(out).unwrap();
}
