use harc::{codegen::merge::merge_for_sim, parser::parse_source_named, semantic};

const TYPES: &str = r#"
package P
    agent Vault
        private value : uint<8> default 1
        function read_value() -> uint<8>
            return value
        end function read_value
    end agent Vault
end package P
package First
    extend P.Vault
        function first()
            value = 11
        end function first
    end extend P.Vault
end package First
package Second
    extend P.Vault
        function second()
            value = 22
        end function second
    end extend P.Vault
end package Second
package Group
    apply First
end package Group
testbench Bench
    dut : Top
    v : P.Vault
end testbench Bench
"#;

fn files() -> Vec<harc::ast::SourceFile> {
    let a = r#"
apply Group
test Alpha
    apply First
    apply Second
    let dut : Top
    let v : P.Vault
    run
        v.first()
        v.second()
        assert v.read_value() == 22 else fail("alpha")
    end run
end test Alpha
test Also
    let dut : Top
    let v : P.Vault
    run
        v.first()
        assert v.read_value() == 11 else fail("also")
    end run
end test Also
impl Bound for Bench
    run
        v.first()
        assert v.read_value() == 11 else fail("bound")
    end run
end impl Bound
"#;
    let b = r#"
test Plain
    let dut : Top
    let v : P.Vault
    run
        assert v.read_value() == 1 else fail("plain")
    end run
end test Plain
impl PlainBound for Bench
    run
        assert v.read_value() == 1 else fail("plain bound")
    end run
end impl PlainBound
"#;
    [("types.harc", TYPES), ("a.harc", a), ("b.harc", b)]
        .into_iter()
        .map(|(name, text)| parse_source_named(name, text).unwrap())
        .collect()
}

#[test]
fn file_and_test_applies_compose_on_both_backends() {
    let files = files();
    let ds = semantic::check(&files);
    assert!(ds.is_empty(), "{ds:?}");
    let merged = merge_for_sim(files, None).unwrap();
    harc::ir::lower::lower_program(&merged).unwrap();
    harc::codegen::cpp_tb::emit(&merged).unwrap();
}

#[test]
fn file_activation_does_not_grant_private_access() {
    let bad = r#"
apply First
test Bad
    let dut : Top
    let v : P.Vault
    run
        let x : uint<8> = v.value
    end run
end test Bad
"#;
    let files = vec![
        parse_source_named("types.harc", TYPES).unwrap(),
        parse_source_named("bad.harc", bad).unwrap(),
    ];
    let error = harc::component_privacy::validate(&files).unwrap_err();
    assert!(error.message.contains("P.Vault.value"), "{error:?}");
    assert!(error.render(&files).starts_with("bad.harc:"), "{error:?}");
}

#[test]
fn unknown_file_apply_without_test_is_diagnosed() {
    let files = [parse_source_named("bad.harc", "apply Missing").unwrap()];
    let ds = semantic::check(&files);
    assert!(ds.iter().any(|d| d.message.contains("Missing")), "{ds:?}");
}

#[test]
fn unsupported_members_are_rejected_at_their_file_or_test_apply() {
    let invalid = r#"
package Invalid
    extend P.Vault
        let unsupported : uint<8> = 3
    end extend P.Vault
end package Invalid
"#;
    let inputs = [
        ("apply Invalid\ntest Example\n", "file-apply.harc", 1),
        ("test Example\n    apply Invalid\n", "test-apply.harc", 2),
    ];
    for (prefix, name, line) in inputs {
        let source = format!("{prefix}    let dut : Top\n    let v : P.Vault\nend test Example\n");
        let files = [
            parse_source_named("types.harc", TYPES).unwrap(),
            parse_source_named("aspect.harc", invalid).unwrap(),
            parse_source_named(name, &source).unwrap(),
        ];
        let merged = merge_for_sim(files.into(), None).unwrap();
        let tbir = harc::ir::lower::lower_program(&merged)
            .unwrap_err()
            .to_string();
        let v1 = harc::codegen::cpp_tb::emit(&merged)
            .unwrap_err()
            .to_string();
        for error in [tbir, v1] {
            assert!(error.contains(&format!("{name}:{line}:")), "{error}");
            assert!(
                error.contains("component aspect `Invalid` contains an unsupported member"),
                "{error}"
            );
        }
    }
}

#[test]
fn imported_file_applies_do_not_leak_into_a_test_extension() {
    let dir = std::env::temp_dir().join(format!("harc-file-aspects-import-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let library = dir.join("Library.harc");
    let base = dir.join("base.harc");
    let extension = dir.join("extension.harc");
    std::fs::write(&library, format!("{TYPES}\napply Second\n")).unwrap();
    let base_source = r#"
use Library
apply First
test Example
    let dut : Top
    let v : P.Vault
end test Example
"#;
    std::fs::write(&base, base_source).unwrap();
    let extension_source = r#"
apply Second
extend Example
    let unused : uint<8> = 0
    v.first()
    v.second()
end extend Example
"#;
    std::fs::write(&extension, extension_source).unwrap();
    let inputs = [(&base, base_source), (&extension, extension_source)]
        .map(|(path, source)| parse_source_named(path.display().to_string(), source).unwrap());
    let imported = harc::imports::resolve(&inputs).unwrap();
    assert_eq!(imported.len(), 1);
    let mut files = inputs.to_vec();
    files.extend(imported);
    let merged = harc::codegen::merge::merge_for_check(files).unwrap();
    let diagnostics = semantic::check(std::slice::from_ref(&merged));
    assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
    assert!(diagnostics[0].message.contains("second"), "{diagnostics:?}");
    assert_eq!(
        merged
            .source_for_id(diagnostics[0].site.source_id)
            .unwrap()
            .name
            .as_ref(),
        extension.display().to_string(),
    );

    // An explicit test-local apply in the extension contributes to its base
    // test and allows the same call.
    let fixed_source = extension_source.replace(
        "extend Example\n    let",
        "extend Example\n    apply Second\n    let",
    );
    let mut files = vec![
        inputs[0].clone(),
        parse_source_named(extension.display().to_string(), &fixed_source).unwrap(),
    ];
    files.extend(harc::imports::resolve(&files).unwrap());
    let merged = merge_for_sim(files, None).unwrap();
    let diagnostics = semantic::check(std::slice::from_ref(&merged));
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
    harc::ir::lower::lower_program(&merged).unwrap();
    harc::codegen::cpp_tb::emit(&merged).unwrap();
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn private_aspect_members_are_checked_even_without_private_base_members() {
    let source = r#"
package P
    agent Vault
        unused : uint<8>
    end agent Vault
end package P
package A
    extend P.Vault
        private hidden : uint<8> default 0
    end extend P.Vault
end package A
apply A
test Bad
    let dut : Top
    let v : P.Vault
    run
        let x : uint<8> = v.hidden
    end run
end test Bad
"#;
    let files = [parse_source_named("bad.harc", source).unwrap()];
    let ds = harc::component_privacy::diagnostics(&files);
    assert!(
        ds.iter().any(|d| d.message.contains("P.Vault.hidden")),
        "{ds:?}"
    );
}

#[test]
fn file_scopes_run_on_both_backends_and_layouts() {
    if !std::process::Command::new("verilator")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
    {
        assert!(std::env::var_os("HARC_REQUIRE_VERILATOR").is_none());
        return;
    }
    let dir = std::env::temp_dir().join(format!("harc-file-aspects-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let a = r#"
apply Group
test Alpha
    apply First
    apply Second
    let dut : Top
    let v : P.Vault
    run
        v.first()
        v.second()
        assert v.read_value() == 22 else fail("alpha")
    end run
end test Alpha
test Also
    let dut : Top
    let v : P.Vault
    run
        v.first()
        assert v.read_value() == 11 else fail("also")
    end run
end test Also
impl Bound for Bench
    run
        v.first()
        assert v.read_value() == 11 else fail("bound")
    end run
end impl Bound
"#;
    let b = r#"
test Plain
    let dut : Top
    let v : P.Vault
    run
        assert v.read_value() == 1 else fail("plain")
    end run
end test Plain
impl PlainBound for Bench
    run
        assert v.read_value() == 1 else fail("plain bound")
    end run
end impl PlainBound
"#;
    let paths: Vec<_> = [("types.harc", TYPES), ("a.harc", a), ("b.harc", b)]
        .into_iter()
        .map(|(name, source)| {
            let path = dir.join(name);
            std::fs::write(&path, source).unwrap();
            path
        })
        .collect();
    for (backend, layout) in [
        ("v1", "self-contained"),
        ("v1", "common"),
        ("tbir", "self-contained"),
        ("tbir", "common"),
    ] {
        for test in ["Alpha", "Also", "Plain", "Bound", "PlainBound"] {
            let out = std::process::Command::new(env!("CARGO_BIN_EXE_harc"))
                .args([
                    "sim",
                    "--codegen",
                    backend,
                    "--cpp-split",
                    "tests",
                    "--cpp-split-layout",
                    layout,
                    "--sv",
                ])
                .arg(
                    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                        .join("tests/dut/top_counter.sv"),
                )
                .args(["--top", "Top", "--outdir"])
                .arg(dir.join(format!("{backend}-{layout}")))
                .args(["--test", test])
                .args(&paths)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{backend} {layout} {test}: {}\n{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }
    std::fs::remove_dir_all(dir).unwrap();
}
