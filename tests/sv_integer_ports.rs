use harc::codegen::{emission::EmitOpts, merge, tbir};
use harc::ir::{
    lower,
    passes::dut_access::{DutInterfaceCatalog, DutInterfacePort},
    IrType, PortDirection,
};
const SOURCE: &str = include_str!("fixtures/sv_integer_ports_test.harc");
fn input(source: &str) -> (harc::ir::TbProgram, harc::ast::SourceFile) {
    let file =
        merge::merge_for_sim(vec![harc::parser::parse_source(source).unwrap()], None).unwrap();
    let program = lower::lower_program_sv(&file).unwrap();
    harc::ir::verify::verify_program(&program).unwrap();
    (program, file)
}
fn opts() -> EmitOpts {
    let mut ports = Vec::new();
    for (name, width, signed, direction) in [
        ("wide_in", 64, false, PortDirection::In),
        ("narrow_in", 8, false, PortDirection::In),
        ("signed_in", 8, true, PortDirection::In),
        ("wide_out", 64, false, PortDirection::Out),
        ("narrow_out", 8, false, PortDirection::Out),
        ("signed_out", 8, true, PortDirection::Out),
    ] {
        ports.push(DutInterfacePort::new_typed(
            name,
            direction,
            width,
            if signed {
                IrType::SInt(Some(width))
            } else {
                IrType::UInt(Some(width))
            },
            None,
            None,
        ));
    }
    EmitOpts {
        sv_integer_semantics: true,
        dut_interface: Some(DutInterfaceCatalog::new("SvIntegerPorts", ports).unwrap()),
        ..Default::default()
    }
}
#[test]
fn ports_require_typed_metadata_and_source_provenance() {
    let (program, file) = input(SOURCE);
    let before = format!("{program:?}");
    tbir::emit(&program, &file, &opts()).unwrap();
    assert_eq!(before, format!("{program:?}"));
    let no_catalog = EmitOpts {
        dut_interface: None,
        ..opts()
    };
    assert!(tbir::emit(&program, &file, &no_catalog)
        .unwrap_err()
        .to_string()
        .contains("typed interface"));
    let (bad, bad_file) = input(&SOURCE.replace("dut.wide_in =", "dut.wide_out ="));
    assert!(tbir::emit(&bad, &bad_file, &opts())
        .unwrap_err()
        .to_string()
        .contains("output port"));
    let mut missing = program.clone();
    for function in &mut missing.functions {
        function.write_sources.clear();
    }
    assert!(tbir::emit(&missing, &file, &opts())
        .unwrap_err()
        .to_string()
        .contains("write source provenance"));
}
#[test]
fn width_method_direction_uses_sv_source_type() {
    for (from, to, expected) in [
        (
            "sampled.trunc<4>()",
            "sampled.trunc<8>()",
            "strictly narrower",
        ),
        (
            "dut.signed_out.zext<16>()",
            "dut.signed_out.zext<4>()",
            "direction-invalid",
        ),
    ] {
        let (program, file) = input(&SOURCE.replace(from, to));
        assert!(tbir::emit(&program, &file, &opts())
            .unwrap_err()
            .to_string()
            .contains(expected));
    }
}
#[test]
fn cli_sv_ports_and_conversions_execute() {
    if std::process::Command::new("verilator")
        .arg("--version")
        .output()
        .is_err()
    {
        assert!(std::env::var_os("HARC_REQUIRE_VERILATOR").is_none());
        return;
    }
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let out = std::env::temp_dir().join(format!("harc-sv-ports-{}", std::process::id()));
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_harc"))
        .args([
            "sim",
            "--integer-semantics",
            "sv",
            "--top",
            "SvIntegerPorts",
            "--sv",
        ])
        .arg(root.join("tests/dut/sv_integer_ports.sv"))
        .arg(root.join("tests/fixtures/sv_integer_ports_test.harc"))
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
        text.contains("SV_PORTS_PASS z=80 s=-128 resized=-128 cast_u=ff80 bounded=7f"),
        "{text}"
    );
    std::fs::remove_dir_all(out).unwrap();
}

#[test]
fn incomplete_or_unsupported_dut_metadata_fails_closed() {
    let (program, file) = input(SOURCE);
    let ports = opts().dut_interface.unwrap().ports().to_vec();
    for replacement in [
        None,
        Some(DutInterfacePort::new(
            "narrow_out",
            PortDirection::Out,
            129,
            None,
            None,
        )),
        Some(DutInterfacePort::new(
            "narrow_out",
            PortDirection::Out,
            8,
            None,
            Some(2),
        )),
    ] {
        let mut changed: Vec<_> = ports
            .iter()
            .filter(|p| p.name() != "narrow_out")
            .cloned()
            .collect();
        changed.extend(replacement);
        let options = EmitOpts {
            dut_interface: Some(DutInterfaceCatalog::new("SvIntegerPorts", changed).unwrap()),
            ..opts()
        };
        assert!(tbir::emit(&program, &file, &options).is_err());
    }
    let mut missing = program;
    for function in &mut missing.functions {
        function.assignment_sources.clear();
    }
    let error = tbir::emit(&missing, &file, &opts())
        .unwrap_err()
        .to_string();
    assert!(error.contains("source provenance"), "{error}");
}
