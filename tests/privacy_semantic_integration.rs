use harc::{component_privacy, parser::parse_source_named, semantic};

#[test]
fn privacy_and_other_semantic_errors_accumulate_with_original_sources() {
    let types = parse_source_named("types.harc", "agent Vault\n private count : uint<8>\nend agent Vault\nfunction f(x: uint<8>)\nend function f\n").unwrap();
    let uses = parse_source_named(
        "uses.harc",
        "test T\n let v : Vault\n run\n v.count = 1\n f()\n end run\nend test T\n",
    )
    .unwrap();
    let ds = semantic::check(&[types.clone(), uses.clone()]);
    assert!(
        ds.iter()
            .any(|d| d.code == "E_PRIVATE" && d.site.source_id == uses.item_source(0)),
        "{ds:?}"
    );
    assert!(ds.iter().any(|d| d.code == "E_ARITY"), "{ds:?}");

    let dir = std::env::temp_dir().join(format!("harc-private-semantic-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let t = dir.join("types.harc");
    let u = dir.join("uses.harc");
    std::fs::write(&t, &*types.sources[0].text).unwrap();
    std::fs::write(&u, &*uses.sources[0].text).unwrap();
    for command in ["check", "dump-ir", "sim"] {
        let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_harc"));
        cmd.arg(command);
        if command == "sim" {
            cmd.arg("--sv")
                .arg(
                    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                        .join("tests/dut/top_counter.sv"),
                )
                .arg("--top")
                .arg("Top")
                .arg("--emit-only");
        }
        let out = cmd.arg(&t).arg(&u).output().unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{command}: {stderr}");
        assert!(
            stderr.contains("E_PRIVATE")
                && stderr.contains("E_ARITY")
                && stderr.contains("uses.harc"),
            "{command}: {stderr}"
        );
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn aspect_activation_is_scoped_without_granting_test_access() {
    let source = r#"
agent Vault
    private count : uint<8>
end agent Vault
agent Host
    v : Vault
end agent Host
package P
    extend Vault
        function read_count() -> uint<8>
            return count
        end function read_count
    end extend Vault
    extend Host
        function expose() -> Vault
            return v
        end function expose
    end extend Host
end package P
test Active
    apply P
    let h : Host
    run
        let n = h.expose().count
        let ok = h.v.read_count()
    end run
end test Active
test Inactive
    let h : Host
    run
        let n = h.expose().count
    end run
end test Inactive
"#;
    let file = parse_source_named("aspects.harc", source).unwrap();
    let errors = component_privacy::diagnostics(&[file]);
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(errors[0].message.contains("Vault.count"), "{errors:?}");
}

#[test]
fn active_aspect_checks_lexical_owner_and_test_captures() {
    let source = r#"
agent Vault
    private count : uint<8>
end agent Vault
agent Host
end agent Host
package P
    extend Host
        function bad() -> uint<8>
            return captured.count
        end function bad
    end extend Host
end package P
test Active
    apply P
    let captured : Vault
    let h : Host
end test Active
test Inactive
    let captured : Vault
    let h : Host
end test Inactive
"#;
    let file = parse_source_named("capture.harc", source).unwrap();
    let errors = component_privacy::diagnostics(&[file]);
    assert!(
        errors.iter().any(|e| e.message.contains("Vault.count")),
        "{errors:?}"
    );
}

#[test]
fn test_extension_inherits_base_aspects_for_private_return_paths() {
    let source = r#"
agent Vault
    private count : uint<8>
end agent Vault
agent Host
    v : Vault
end agent Host
package P
    extend Host
        function expose() -> Vault
            return v
        end function expose
    end extend Host
end package P
test Active
    apply P
    let h : Host
end test Active
extend Active
    let bad = h.expose().count
end extend Active
"#;
    for source in [
        source.to_owned(),
        source
            .replace("    apply P\n", "")
            .replace("\nextend Active\n", "\nextend Active\n    apply P\n"),
    ] {
        let file = parse_source_named("aspect-extension.harc", &source).unwrap();
        let errors = component_privacy::diagnostics(&[file.clone()]);
        assert!(
            errors.iter().any(|e| e.message.contains("Vault.count")),
            "{errors:?}"
        );
        let errors = semantic::check(&[file.clone()]);
        assert!(errors.iter().any(|e| e.code == "E_PRIVATE"), "{errors:?}");
        let error = harc::ir::lower::lower_program(&file).unwrap_err();
        assert!(format!("{error:?}").contains("Vault.count"), "{error:?}");
        let error = harc::codegen::cpp_tb::emit(&file).unwrap_err();
        assert!(error.to_string().contains("Vault.count"), "{error:?}");
    }
}
