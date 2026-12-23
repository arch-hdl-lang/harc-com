use std::fmt::Write;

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
    let inherited = r#"
apply FileHooks
package FileHooks
    extend Leaf
        on Leaf.tick post
            value = (value * 3).trunc<8>()
        end on
    end extend Leaf
end package FileHooks
package TestHooks
    extend Leaf
        on Leaf.tick post
            value = (value + 2).trunc<8>()
        end on
    end extend Leaf
end package TestHooks
"#;
    let text = SOURCE
        .replace("test Example\n", "test Example\n    apply TestHooks\n    apply TestHooks\n")
        .replacen("value = (value + 2).trunc<8>()", "value = (value * 2).trunc<8>()", 1)
        .replace("enabled_env.leaf.read_value() == 4", "enabled_env.leaf.read_value() == 16")
        .replace("enabled_env.inner.exercise() == 8", "enabled_env.inner.exercise() == 20")
        .replace("plain.leaf.read_value() == 2", "plain.leaf.read_value() == 8");
    std::fs::write(&source, format!("{inherited}{text}")).unwrap();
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
agent Unused
    function broken()
        missing_member()
    end function broken
end agent Unused
"#;
    let diagnostics = semantic::check(&[parse(&source)]);
    assert!(
        diagnostics
            .iter()
            .any(|d| d.code == "E_NAME" && d.message.contains("missing_name")),
        "{diagnostics:#?}"
    );
    assert!(
        diagnostics
            .iter()
            .any(|d| d.code == "E_NAME" && d.message.contains("missing_member")),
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

#[test]
fn independent_sibling_applies_generate_only_reachable_variants() {
    const SIBLINGS: usize = 5;
    let mut source = String::from("agent Leaf\nend agent Leaf\n");
    for i in 0..SIBLINGS {
        writeln!(
            source,
            "package Aspect{i}\n    extend Leaf\n        extra : uint<8> default {i}\n    end extend Leaf\nend package Aspect{i}\nagent Branch{i}\n    apply Aspect{i}\n    leaf : Leaf\nend agent Branch{i}"
        )
        .unwrap();
    }
    source.push_str("test Example\n    let dut : Top\n");
    for i in 0..SIBLINGS {
        writeln!(source, "    let child{i} : Branch{i}").unwrap();
    }
    source.push_str("end test Example\n");

    let mut merged = merge::merge_for_sim(vec![parse(&source)], None).unwrap();
    harc::component_namespace::specialize_component_aspects(&mut merged, false).unwrap();
    let declarations = merged
        .items
        .iter()
        .filter(|i| matches!(i, harc::ast::Item::Agent(_)))
        .count();
    assert_eq!(declarations, 2 * SIBLINGS, "one branch and leaf per sibling");
}

#[test]
fn reaching_same_effective_applies_through_different_paths_shares_the_type() {
    let source = SOURCE
        .replace("    function exercise()", "    function accept(other: Inner) -> uint<8>\n        return other.leaf.read_value()\n    end function accept\n    function exercise()")
        .replace("agent Plain\n    leaf", "agent Both\n    apply First\n    apply Second\n    inner : Inner\nend agent Both\nagent Plain\n    leaf")
        .replace("    let plain : Plain", "    let plain : Plain\n    let both : Both")
        .replace("        plain.leaf.tick()", "        assert enabled_env.inner.accept(both.inner) == 1 else fail(\"variant mismatch\")\n        plain.leaf.tick()");
    let file = parse(&source);
    let diagnostics = semantic::check(std::slice::from_ref(&file));
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    let merged = merge::merge_for_sim(vec![file], None).unwrap();
    let program = lower::lower_program(&merged).unwrap();
    verify::verify_program(&program).unwrap();
    harc::codegen::cpp_tb::emit(&merged).unwrap();
}

#[test]
fn binding_a_ref_does_not_activate_an_aspect_on_an_external_instance() {
    let source = SOURCE
        .replace("agent Active\n    apply First", "agent Active\n    apply First\n    borrowed : ref Leaf")
        .replace("        plain.leaf.tick()", "        enabled_env.borrowed = ref plain.leaf\n        plain.leaf.tick()");
    let file = parse(&source);
    let diagnostics = semantic::check(std::slice::from_ref(&file));
    assert!(
        diagnostics.iter().any(|d| d.code == "E_VARIANT"),
        "{diagnostics:#?}"
    );
    let merged = merge::merge_for_sim(vec![file], None).unwrap();
    let error = lower::lower_program(&merged).unwrap_err();
    assert!(format!("{error:?}").contains("different active aspects"));

    let own = source.replace("ref plain.leaf", "ref enabled_env.leaf");
    let file = parse(&own);
    let diagnostics = semantic::check(std::slice::from_ref(&file));
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    let merged = merge::merge_for_sim(vec![file], None).unwrap();
    let program = lower::lower_program(&merged).unwrap();
    verify::verify_program(&program).unwrap();
}

#[test]
fn standalone_helper_keeps_transitive_component_dependencies_unactivated() {
    let source = SOURCE.replacen(
        "test Example",
        r#"function read_plain() -> uint<8>
    let local : Plain
    return local.leaf.direct_value()
end function read_plain
test Example"#,
        1,
    ).replace("    let enabled_env", "    apply First\n    let enabled_env")
        .replace("        assert plain.leaf.direct_value()", "        assert read_plain() == 1 else fail(\"helper\")\n        assert plain.leaf.direct_value()")
        .replace("plain.leaf.read_value() == 2", "plain.leaf.read_value() == 4");
    let file = parse(&source);
    let diagnostics = semantic::check(std::slice::from_ref(&file));
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    let merged = merge::merge_for_sim(vec![file], None).unwrap();
    let program = lower::lower_program(&merged).unwrap();
    verify::verify_program(&program).unwrap();
    harc::codegen::cpp_tb::emit(&merged).unwrap();

    // The helper can construct a component that introduces its own scope.
    let own_apply = source
        .replace("let local : Plain", "let local : Active")
        .replace("return local.leaf.direct_value()", "return local.leaf.added()");
    let diagnostics = semantic::check(&[parse(&own_apply)]);
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");

    let inactive_access = source.replace("return local.leaf.direct_value()", "return local.leaf.added()");
    let diagnostics = semantic::check(&[parse(&inactive_access)]);
    assert!(diagnostics.iter().any(|d| d.code == "E_MEMBER" && d.message.contains("added")),
        "{diagnostics:#?}");
}

#[test]
fn private_members_use_the_source_owner_across_variants() {
    let source = r#"agent Leaf
    private secret : uint<8> default 3
    branch : ref Branch
    function read_other() -> uint<8>
        return branch.leaf.secret
    end function read_other
end agent Leaf
package Expand
    extend Leaf
        extra : uint<8> default 4
    end extend Leaf
end package Expand
agent Branch
    apply Expand
    leaf : Leaf
end agent Branch
test Example
    let dut : Top
    let original : Leaf
    let choice : Branch
    run
        assert choice.leaf.extra == 4 else fail("field-only extension")
        original.branch = ref choice
        assert original.read_other() == 3 else fail("same type")
    end run
end test Example
"#;
    let file = parse(source);
    let diagnostics = semantic::check(std::slice::from_ref(&file));
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    let merged = merge::merge_for_sim(vec![file], None).unwrap();
    let program = lower::lower_program(&merged).unwrap();
    verify::verify_program(&program).unwrap();

    let foreign = source.replacen(
        "package Expand",
        r#"package Foreign
    agent Leaf
        private secret : uint<8> default 5
    end agent Leaf
end package Foreign
package Expand"#,
        1,
    ).replace("    leaf : Leaf", "    leaf : Foreign.Leaf");
    let diagnostics = semantic::check(&[parse(&foreign)]);
    assert!(
        diagnostics.iter().any(|d| d.code == "E_PRIVATE" && d.message.contains("Foreign.Leaf.secret")),
        "{diagnostics:#?}"
    );
}

#[test]
fn invalid_local_apply_is_reported_without_a_test_or_instance() {
    let extensions = parse_source_named("transform.harc", r#"transaction Txn
    value : uint<8>
end transaction Txn
package Transform
    extend Txn
        keep value > 0
    end extend Txn
end package Transform
package Indirect
    apply Transform
end package Indirect
package Empty
end package Empty
"#).unwrap();
    for (apply, expected_source) in [
        ("Transform", "component-local.harc"),
        ("Indirect", "transform.harc"),
    ] {
        let owner = parse(&format!("agent Unused\n    apply {apply}\nend agent Unused\n"));
        let files = [extensions.clone(), owner];
        let diagnostics = semantic::check(&files);
        let error = diagnostics.iter().find(|d| d.code == "E_ASPECT")
            .unwrap_or_else(|| panic!("{diagnostics:#?}"));
        assert!(error.message.contains("must name a package of component extensions"));
        assert!(files.iter().any(|file| file.source_for_id(error.site.source_id)
            .is_some_and(|source| source.name.as_ref() == expected_source)));
    }
    let valid = parse("agent Unused\n    apply Empty\nend agent Unused\n");
    let diagnostics = semantic::check(&[extensions, valid]);
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
}

#[test]
fn plain_extension_fields_shadow_imports_in_owner_methods() {
    let file = parse(r#"package P
    agent Leaf
    end agent Leaf
end package P
use P.Leaf
agent Owner
    function get() -> uint<8>
        return Leaf
    end function get
end agent Owner
extend Owner
    Leaf : uint<8> default 9
end extend Owner
package Expand
    extend P.Leaf
        extra : uint<8> default 4
    end extend P.Leaf
end package Expand
agent Branch
    apply Expand
    child : Leaf
end agent Branch
test Example
    let dut : Top
    let holder : Owner
    let choice : Branch
    run
        assert holder.get() == 9 else fail("field shadow")
    end run
end test Example
"#);
    let diagnostics = semantic::check(std::slice::from_ref(&file));
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    let merged = merge::merge_for_sim(vec![file], None).unwrap();
    let program = lower::lower_program(&merged).unwrap();
    verify::verify_program(&program).unwrap();
    harc::codegen::cpp_tb::emit(&merged).unwrap();
}

#[test]
fn checker_resolves_owned_aspects_in_unused_components() {
    let declarations = r#"agent Leaf
end agent Leaf
package Add
    extend Leaf
        function exposed() -> uint<8>
            return 3
        end function exposed
    end extend Leaf
end package Add
agent Branch
    apply Add
    leaf : Leaf
end agent Branch
agent Wrapper
    branch : Branch
    function get() -> uint<8>
        return branch.leaf.exposed()
    end function get
end agent Wrapper
"#;
    for tests in ["", "test Unrelated\n    let dut : Top\nend test Unrelated\n"] {
        let source = format!("{declarations}{tests}");
        let diagnostics = semantic::check(&[parse(&source)]);
        assert!(diagnostics.is_empty(), "{diagnostics:#?}");

        let inactive = source
            .replace("    branch : Branch", "    leaf : Leaf")
            .replace("branch.leaf.exposed()", "leaf.exposed()");
        let diagnostics = semantic::check(&[parse(&inactive)]);
        assert!(diagnostics.iter().any(|d| d.code == "E_MEMBER" && d.message.contains("exposed")),
            "{diagnostics:#?}");
    }

    let source = format!("{declarations}test Unrelated\n    let dut : Top\nend test Unrelated\n");
    let mut merged = merge::merge_for_sim(vec![parse(&source)], None).unwrap();
    harc::component_namespace::specialize_component_aspects(&mut merged, false).unwrap();
    assert!(!merged.items.iter().any(|item| matches!(item, harc::ast::Item::Agent(_))));
}
