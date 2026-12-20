use harc::{component_namespace, parser::parse_source_named, semantic};
fn parse(source: &str) -> harc::ast::SourceFile {
    parse_source_named("namespace-verifier.harc", source).unwrap()
}
#[test]
fn test_extension_preserves_base_local_shadow_of_package_root() {
    let source = "package P\n agent Vault\n private value : uint<8>\n end agent Vault\nend package P\nagent Holder\n Vault : uint<8>\nend agent Holder\ntest T\n let P : Holder\nend test T\nextend T\n let n : uint<8> = P.Vault\nend extend T";
    let mut files = vec![parse(source)];
    component_namespace::normalize(&mut files).unwrap();
    if let harc::ast::Item::Extend(e) = files[0].items.last().unwrap() {
        if let harc::ast::ExtendBody::Test(items) = &e.body {
            if let harc::ast::TestItem::Let(l) = &items[0] {
                let mut text = String::new();
                harc::pretty::print_expr(&mut text, l.value.as_ref().unwrap());
                assert_eq!(text, "P.Vault");
            } else {
                panic!("expected let");
            }
        } else {
            panic!("expected test extension");
        }
    } else {
        panic!("expected extension");
    }
    let errors = semantic::check(&files);
    assert!(errors.is_empty(), "{errors:?}");
}
#[test]
fn associated_extension_preserves_its_own_field_shadow_of_package_root() {
    let source = "package P\n agent Vault\n private value : uint<8>\n end agent Vault\nend package P\nagent Holder\n Vault : uint<8>\nend agent Holder\nextend P.Vault\n function read() -> uint<8>\n return P.Vault\n end function read\n P : Holder\nend extend P.Vault";
    let errors = semantic::check(&[parse(source)]);
    assert!(errors.is_empty(), "{errors:?}");
}

#[test]
fn test_extension_imports_keep_private_component_identity() {
    let types =
        "package P\n agent Vault\n private value : uint<8>\n end agent Vault\nend package P";
    for (base, extension) in [
        ("use P.Vault", "let v : Vault\n let n = v.value"),
        ("", "use P.Vault\n let v : Vault\n let n = v.value"),
    ] {
        let source =
            format!("{types}\ntest T\n {base}\nend test T\nextend T\n {extension}\nend extend T");
        let errors = harc::component_privacy::diagnostics(&[parse(&source)]);
        assert!(
            errors.iter().any(|e| e.message.contains("P.Vault.value")),
            "{errors:?}"
        );
    }
}

#[test]
fn coverage_payload_binding_shadows_package_root() {
    let source = "package P\n agent Vault\n private value : uint<8>\n end agent Vault\nend package P\ntransaction Payload\n Vault : uint<8>\nend transaction Payload\nagent Source\n hookable receive(p: Payload)\n end receive\nend agent Source\ncovergroup Cov @(src.receive(P) post)\n cp : cover P.Vault\nend covergroup Cov\ntest T\n let src : Source\n let cov : Cov\nend test T";
    let mut files = vec![parse(source)];
    component_namespace::normalize(&mut files).unwrap();
    let group = files[0]
        .items
        .iter()
        .find_map(|item| {
            if let harc::ast::Item::Covergroup(c) = item {
                Some(c)
            } else {
                None
            }
        })
        .unwrap();
    let point = group
        .items
        .iter()
        .find_map(|item| {
            if let harc::ast::CoverItem::Point(p) = item {
                Some(p)
            } else {
                None
            }
        })
        .unwrap();
    let mut text = String::new();
    harc::pretty::print_expr(&mut text, &point.target);
    assert_eq!(text, "P.Vault");
}

#[test]
fn implicit_hook_payload_binding_shadows_package_root() {
    let source = "package P\n agent Vault\n private value : uint<8>\n end agent Vault\nend package P\ntransaction Payload\n Vault : uint<8>\nend transaction Payload\nagent Source\n hookable receive(P: Payload)\n end receive\nend agent Source\ntest T\n let src : Source\n run\n on src.receive post\n log(info, \"${P.Vault}\")\n end on\n end run\nend test T";
    for receiver in ["src", "holder.src", "holder.get()"] {
        let source = source.replace("test T\n", "agent Holder\n src : Source\n function get() -> Source\n return src\n end function get\nend agent Holder\ntest T\n let holder : Holder\n").replace("on src.receive", &format!("on {receiver}.receive"));
        let mut files = vec![parse(&source)];
        component_namespace::normalize(&mut files).unwrap();
        let text = harc::pretty::print(&files[0]);
        assert!(
            text.contains("${P.Vault}"),
            "payload reference must retain its spelling: {text}"
        );
        let errors = semantic::check(&files);
        assert!(!errors.iter().any(|e| e.code == "E_NAME"), "{errors:?}");
        let private = source.replace("hookable receive", "private hookable receive");
        let errors = harc::component_privacy::diagnostics(&[parse(&private)]);
        assert!(
            errors.iter().any(|e| e.message.contains("Source.receive")),
            "{receiver}: {errors:?}"
        );
    }
}

#[test]
fn package_shadow_bindings_run_on_both_backends() {
    let available = std::process::Command::new("verilator")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success());
    assert!(available || std::env::var_os("HARC_REQUIRE_VERILATOR").is_none());
    if !available {
        return;
    }
    let source = r#"
package P
 agent Vault
  private value : uint<8> default 1
 end agent Vault
end package P
agent Holder
 Vault : uint<8> default 9
end agent Holder
transaction Payload
 Vault : uint<8> default 7
end transaction Payload
agent Source
 hookable receive(P: Payload)
 end receive
end agent Source
extend P.Vault
 function read_shadow() -> uint<8>
  return P.Vault
 end function read_shadow
 P : Holder
end extend P.Vault
domain SysDomain
 freq_mhz: 100
end domain SysDomain
test T
 let dut : Top
 let src : Source
 let p : P.Vault
 clock clk = SysDomain
end test T
extend T
 let payload : Payload
  dut.rst = 1
  dut.en = 0
  wait 1 cycle
  dut.rst = 0
  on src.receive post
   assert P.Vault == 7 else fail("wrong callback payload")
   log(info, "PAYLOAD SHADOW PASSED")
  end on
  src.receive(payload)
  assert p.read_shadow() == 9 else fail("wrong extension member")
end extend T
"#;
    let dir = std::env::temp_dir().join(format!(
        "harc-package-shadow-verifier-{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("test.harc");
    std::fs::write(&path, source).unwrap();
    for backend in ["v1", "tbir"] {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_harc"))
            .args(["sim", "--codegen", backend, "--sv"])
            .arg(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/dut/top_counter.sv"))
            .args(["--top", "Top", "--outdir"])
            .arg(dir.join(backend))
            .arg(&path)
            .output()
            .unwrap();
        let text = format!(
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(output.status.success(), "{backend}: {text}");
        assert!(text.contains("PAYLOAD SHADOW PASSED"), "{backend}: {text}");
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn empty_inputs_are_safe_in_every_position() {
    let types =
        "package P\n agent Vault\n private value : uint<8>\n end agent Vault\nend package P\n";
    let empty = "// no declarations\n";
    for texts in [[empty, types, ""], [types, "", empty], ["", empty, types]] {
        let files: Vec<_> = texts.iter().map(|s| parse(s)).collect();
        assert!(semantic::check(&files).is_empty());
        assert!(harc::component_privacy::diagnostics(&files).is_empty());
        harc::codegen::merge::merge_for_check(files.clone()).unwrap();
        let mut normalized = files;
        component_namespace::normalize(&mut normalized).unwrap();
        component_namespace::normalize(&mut normalized).unwrap();
        assert_eq!(normalized.iter().filter(|f| f.items.is_empty()).count(), 2);
    }
    let dir = std::env::temp_dir().join(format!("harc-empty-package-input-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let types_path = dir.join("types.harc");
    let empty_path = dir.join("empty.harc");
    std::fs::write(&types_path, types).unwrap();
    std::fs::write(&empty_path, empty).unwrap();
    for paths in [[&types_path, &empty_path], [&empty_path, &types_path]] {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_harc"))
            .arg("check")
            .args(paths)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    std::fs::remove_dir_all(dir).unwrap();
}
