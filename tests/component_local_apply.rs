use harc::{
    codegen::merge,
    ir::{lower, verify},
    parser::parse_source_named,
    semantic,
};

const SOURCE: &str = r#"
domain SysDomain
    freq_mhz: 100
end domain SysDomain
agent Leaf
    private value : uint<8> default 1
    hookable tick()
        value = (value + 1).trunc<8>()
    end tick
    function read_value() -> uint<8>
        return value
    end function read_value
end agent Leaf
extend Leaf
    function direct_value() -> uint<8>
        return value
    end function direct_value
end extend Leaf
package First
    extend Leaf
        function added() -> uint<8>
            return secret
        end function added
        bonus : uint<8> default 3
        private secret : uint<8> default 9
        on Leaf.tick post
            value = (value + 2).trunc<8>()
        end on
    end extend Leaf
end package First
package Second
    extend Inner
        function inner_added() -> uint<8>
            return 7
        end function inner_added
    end extend Inner
    extend Leaf
        on Leaf.tick post
            value = (value + 4).trunc<8>()
        end on
    end extend Leaf
end package Second
agent Inner
    apply Second
    leaf : Leaf
    function exercise() -> uint<8>
        assert inner_added() == 7 else fail("own extension")
        leaf.tick()
        return leaf.read_value()
    end function exercise
end agent Inner
agent Active
    apply First
    leaf : Leaf
    inner : Inner
end agent Active
agent Plain
    leaf : Leaf
end agent Plain
test Example
    let dut : Top
    let enabled_env : Active
    let plain : Plain
    clock clk = SysDomain
    run
        assert plain.leaf.direct_value() == 1 else fail("direct extension")
        assert enabled_env.leaf.bonus == 3 else fail("active field")
        assert enabled_env.leaf.added() == 9 else fail("private extension owner")
        enabled_env.leaf.tick()
        assert enabled_env.leaf.read_value() == 4 else fail("first hook")
        assert enabled_env.inner.exercise() == 8 else fail("nested hooks")
        plain.leaf.tick()
        assert plain.leaf.read_value() == 2 else fail("plain sibling")
        log(info, "COMPONENT LOCAL PASSED")
    end run
end test Example
"#;

fn parse(text: &str) -> harc::ast::SourceFile {
    parse_source_named("component-local.harc", text).unwrap()
}

#[test]
fn nested_component_applies_lower_and_emit() {
    let file = parse(SOURCE);
    let diagnostics = semantic::check(std::slice::from_ref(&file));
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    let merged = merge::merge_for_sim(vec![file], None).unwrap();
    let program = lower::lower_program(&merged).unwrap();
    verify::verify_program(&program).unwrap();
    harc::codegen::cpp_tb::emit(&merged).unwrap();
}

#[test]
fn local_private_members_are_rejected_outside_owner() {
    for access in [
        "let x : uint<8> = enabled_env.leaf.secret",
        "enabled_env.leaf.secret = 0",
    ] {
        let source = SOURCE.replace(
            "assert enabled_env.leaf.bonus == 3",
            &format!("{access}\n        assert enabled_env.leaf.bonus == 3"),
        );
        let file = parse(&source);
        let diagnostics = semantic::check(std::slice::from_ref(&file));
        assert!(
            diagnostics
                .iter()
                .any(|d| d.code == "E_PRIVATE" && d.message.contains("Leaf.secret")),
            "{diagnostics:#?}"
        );
        let merged = merge::merge_for_sim(vec![file], None).unwrap();
        assert!(lower::lower_program(&merged).is_err());
        assert!(harc::codegen::cpp_tb::emit(&merged).is_err());
    }
}

#[test]
fn inactive_sibling_has_no_added_member() {
    let source = SOURCE.replace(
        "plain.leaf.tick()",
        "plain.leaf.added()\n        plain.leaf.tick()",
    );
    let file = parse(&source);
    let merged = merge::merge_for_sim(vec![file], None).unwrap();
    assert!(lower::lower_program(&merged).is_err());
    let diagnostics = semantic::check(&[parse(&source)]);
    assert!(
        diagnostics.iter().any(|d| d.code == "E_MEMBER"),
        "{diagnostics:#?}"
    );
}

#[test]
fn component_local_aspects_run_in_both_backends_and_layouts() {
    let available = std::process::Command::new("verilator")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success());
    assert!(available || std::env::var_os("HARC_REQUIRE_VERILATOR").is_none());
    if !available {
        return;
    }
    let dir = std::env::temp_dir().join(format!("harc-component-local-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let source = dir.join("local.harc");
    std::fs::write(&source, SOURCE).unwrap();
    let bin = env!("CARGO_BIN_EXE_harc");
    let check = std::process::Command::new(bin)
        .arg("check")
        .arg(&source)
        .output()
        .unwrap();
    assert!(
        check.status.success(),
        "check: {} {}",
        String::from_utf8_lossy(&check.stdout),
        String::from_utf8_lossy(&check.stderr)
    );
    for (backend, layout) in [
        ("v1", "self-contained"),
        ("v1", "common"),
        ("tbir", "self-contained"),
        ("tbir", "common"),
    ] {
        let out = std::process::Command::new(bin)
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
            .arg(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/dut/top_counter.sv"))
            .args(["--top", "Top", "--outdir"])
            .arg(dir.join(format!("{backend}-{layout}")))
            .arg(&source)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success(),
            "{backend} {layout}: {stdout}\n{stderr}"
        );
        assert!(
            stdout.contains("COMPONENT LOCAL PASSED") || stderr.contains("COMPONENT LOCAL PASSED"),
            "{backend} {layout}: {stdout}\n{stderr}"
        );
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn crossing_differently_specialized_component_values_is_rejected() {
    let source = SOURCE
        .replace("    function read_value()", "    function copy_from(other: Leaf)\n        value = other.read_value()\n    end function copy_from\n    function read_value()")
        .replace("        plain.leaf.tick()", "        enabled_env.leaf.copy_from(plain.leaf)\n        plain.leaf.tick()");
    let file = parse(&source);
    let diagnostics = semantic::check(std::slice::from_ref(&file));
    assert!(
        diagnostics.iter().any(|d| d.code == "E_VARIANT"),
        "{diagnostics:#?}"
    );
    let merged = merge::merge_for_sim(vec![file], None).unwrap();
    assert!(lower::lower_program(&merged).is_err());
    assert!(harc::codegen::cpp_tb::emit(&merged).is_err());
}

#[test]
fn unrelated_errors_and_components_without_tests_are_checked() {
    let source = SOURCE.to_owned()
        + r#"
function broken()
    missing_name()
end function broken
"#;
    let diagnostics = semantic::check(&[parse(&source)]);
    assert!(
        diagnostics
            .iter()
            .any(|d| d.code == "E_NAME" && d.message.contains("missing_name")),
        "{diagnostics:#?}"
    );
    let no_test = SOURCE.split("test Example").next().unwrap().to_owned();
    let diagnostics = semantic::check(&[parse(&no_test)]);
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    let invalid = no_test.replace("assert inner_added() == 7", "assert absent_method() == 7");
    let diagnostics = semantic::check(&[parse(&invalid)]);
    assert!(
        diagnostics
            .iter()
            .any(|d| d.code == "E_NAME" && d.message.contains("absent_method")),
        "{diagnostics:#?}"
    );
}

#[test]
fn private_access_in_an_applied_extension_reports_its_source() {
    let source = SOURCE.replace("return 7", "return leaf.secret");
    let (first, second) = source.split_once("package Second").unwrap();
    let first = parse_source_named("base.harc", first).unwrap();
    let second = parse_source_named("second.harc", &format!("package Second{second}")).unwrap();
    let second_id = second.item_source(0);
    let diagnostics = semantic::check(&[first, second]);
    assert!(
        diagnostics.iter().any(|d| d.code == "E_PRIVATE"
            && d.site.source_id == second_id
            && d.message.contains("Leaf.secret")),
        "{diagnostics:#?}"
    );
}
