use harc::{component_namespace as ns, component_privacy, parser::parse_source_named, semantic};

const TYPES: &str = r#"
package P
    agent Vault
        private value : uint<8> default 1
        private hookable set(v: uint<8>)
            value = v
        end set
        function read_value() -> uint<8>
            return value
        end function read_value
        function update_other(other: Vault, v: uint<8>)
            other.set(v)
        end function update_other
    end agent Vault
end package P
package Q
    agent Vault
        private value : uint<8> default 2
        function read_value() -> uint<8>
            return value
        end function read_value
    end agent Vault
end package Q
"#;

fn parse(name: &str, text: &str) -> harc::ast::SourceFile {
    parse_source_named(name, text).unwrap_or_else(|e| panic!("{name}: {e}"))
}

#[test]
fn qualified_identity_imports_and_extensions_keep_owner_rights() {
    let extension = r#"
use P.Vault
extend Vault
    function update(v: uint<8>)
        set(v)
    end function update
end extend Vault
"#;
    let uses = r#"
test Example
    let p : P.Vault
    let q : Q.Vault
    run
        p.update(3)
        let x : uint<8> = q.read_value()
    end run
end test Example
"#;
    let mut files = vec![
        parse("types.harc", TYPES),
        parse("ext.harc", extension),
        parse("use.harc", uses),
    ];
    let ds = semantic::check(&files);
    assert!(ds.is_empty(), "{ds:?}");
    ns::normalize(&mut files).unwrap();
    let once = format!("{files:?}");
    ns::normalize(&mut files).unwrap();
    assert_eq!(once, format!("{files:?}"));
    harc::codegen::merge::merge_for_sim(files, None).unwrap();
}

#[test]
fn external_access_and_hook_registration_report_original_qualified_name_and_source() {
    for body in [
        "let x : uint<8> = p.value",
        "p.value = 3",
        "p.set(3)",
        "on p.set pre\n            log(info, \"hook\")\n        end on",
        "log(info, \"value ${p.value}\")",
    ] {
        let uses = format!(
            "test Example\n let p : P.Vault\n run\n        {body}\n end run\nend test Example"
        );
        let files = [parse("types.harc", TYPES), parse("use.harc", &uses)];
        let ds = component_privacy::diagnostics(&files);
        let e = ds
            .iter()
            .find(|d| d.message.contains("P.Vault."))
            .unwrap_or_else(|| panic!("{body}: {ds:?}"));
        assert!(e.render(&files).starts_with("use.harc:"), "{e:?}");
        assert!(!e.message.contains("__harc_pkg_"), "{e:?}");
        assert!(harc::codegen::merge::merge_for_sim(files.to_vec(), None).is_err());
    }
}

#[test]
fn sibling_type_and_aspect_do_not_grant_private_access() {
    let ext = r#"
extend Q.Vault
    function bad(other: P.Vault) -> uint<8>
        return other.value
    end function bad
end extend Q.Vault
"#;
    let files = [parse("types.harc", TYPES), parse("ext.harc", ext)];
    let e = component_privacy::validate(&files).unwrap_err();
    assert!(e.message.contains("P.Vault.value"), "{e:?}");
    assert!(e.render(&files).starts_with("ext.harc:"), "{e:?}");

    let aspect = r#"
package A
    extend P.Vault
        function expose() -> uint<8>
            return value
        end function expose
    end extend P.Vault
end package A
test Example
    apply A
    let p : P.Vault
    run
        let x : uint<8> = p.value
    end run
end test Example
"#;
    let files = [parse("types.harc", TYPES), parse("aspect.harc", aspect)];
    let ds = component_privacy::diagnostics(&files);
    assert!(
        ds.iter().any(|e| e.message.contains("P.Vault.value")),
        "{ds:?}"
    );
}

#[test]
fn scoped_component_aspects_lower_without_granting_private_access() {
    let aspect = r#"
package A
    extend P.Vault
        function expose() -> uint<8>
            return value
        end function expose
    end extend P.Vault
end package A
test Example
    apply A
    let dut : Top
    let p : P.Vault
    run
        let x : uint<8> = p.expose()
    end run
end test Example
"#;
    let merged = harc::codegen::merge::merge_for_sim(
        vec![parse("types.harc", TYPES), parse("aspect.harc", aspect)],
        None,
    )
    .unwrap();
    harc::ir::lower::lower_program(&merged).unwrap();
    harc::codegen::cpp_tb::emit(&merged).unwrap();
}

#[test]
fn reserved_names_cannot_forge_component_identity() {
    assert!(parse_source_named(
        "bad.harc",
        "agent __harc_pkg_502e5661756c74\nend agent __harc_pkg_502e5661756c74"
    )
    .is_err());
}

#[test]
fn package_private_state_runs_on_both_backends() {
    let available = std::process::Command::new("verilator")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success());
    assert!(available || std::env::var_os("HARC_REQUIRE_VERILATOR").is_none());
    if !available {
        return;
    }
    let uses = r#"
domain SysDomain
    freq_mhz: 100
end domain SysDomain
extend P.Vault
    function update(v: uint<8>)
        set(v)
    end function update
end extend P.Vault
test PrivacyTest
    let dut : Top
    let p : P.Vault
    let q : Q.Vault
    clock clk = SysDomain
    run
        dut.rst = 1
        dut.en = 0
        wait 1 cycle
        dut.rst = 0
        p.update(42)
        assert p.read_value() == 42 else fail("wrong private state")
        assert q.read_value() == 2 else fail("wrong package identity")
        log(info, "PACKAGE PRIVACY PASSED")
    end run
end test PrivacyTest
"#;
    let dir = std::env::temp_dir().join(format!("harc-package-privacy-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let t = dir.join("types.harc");
    let u = dir.join("use.harc");
    std::fs::write(&t, TYPES).unwrap();
    std::fs::write(&u, uses).unwrap();
    for backend in ["v1", "tbir"] {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_harc"))
            .arg("sim")
            .arg("--codegen")
            .arg(backend)
            .arg("--sv")
            .arg(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/dut/top_counter.sv"))
            .arg("--top")
            .arg("Top")
            .arg("--outdir")
            .arg(dir.join(backend))
            .arg(&t)
            .arg(&u)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{backend}: {stdout}\n{stderr}");
        assert!(
            stdout.contains("PACKAGE PRIVACY PASSED") || stderr.contains("PACKAGE PRIVACY PASSED"),
            "{backend}: {stdout}\n{stderr}"
        );
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn nested_packages_local_names_and_imports_remain_distinct() {
    let source = r#"
package Outer
    package Inner
        use Q.Vault
        agent Vault
            private value : uint<8> default 3
            function read_value() -> uint<8>
                return value
            end function read_value
            function read_other(v: Vault) -> uint<8>
                return v.value
            end function read_other
        end agent Vault
    end package Inner
end package Outer
use Outer.Inner.Vault
extend Outer.Inner.Vault
    function update(v: Vault) -> uint<8>
        return v.value
    end function update
end extend Outer.Inner.Vault
test Example
    let v : Vault
    let q : Q.Vault
    run
        let a : uint<8> = v.update(v)
        let b : uint<8> = q.read_value()
    end run
end test Example
"#;
    let files = [parse("types.harc", TYPES), parse("nested.harc", source)];
    let ds = semantic::check(&files);
    assert!(ds.is_empty(), "{ds:?}");
    let mut bad = source.replace("return v.value", "return q.value");
    bad.push_str("\n");
    // A sibling component with the same leaf name cannot read P.Vault.
    bad = bad.replace(
        "function update(v: Vault)",
        "function update(v: Vault, q: Q.Vault)",
    );
    let ds = component_privacy::diagnostics(&[files[0].clone(), parse("bad.harc", &bad)]);
    assert!(
        ds.iter().any(|d| d.message.contains("Q.Vault.value")),
        "{ds:?}"
    );
}

#[test]
fn packaged_testbench_and_reference_do_not_grant_privacy() {
    let source = r#"
package BenchPkg
    testbench Bench
        private count : uint<8> default 0
        function get_count() -> uint<8>
            return count
        end function get_count
    end testbench Bench
end package BenchPkg
agent Holder
    vault : ref P.Vault
end agent Holder
impl Example for BenchPkg.Bench
    run
        let p : P.Vault
        let h : Holder
        h.vault = ref p
        let x : uint<8> = h.vault.value
        let y : uint<8> = _tb.count
    end run
end impl Example
"#;
    let files = [parse("types.harc", TYPES), parse("test.harc", source)];
    let ds = component_privacy::diagnostics(&files);
    assert!(
        ds.iter().any(|d| d.message.contains("P.Vault.value")),
        "{ds:?}"
    );
    assert!(
        ds.iter()
            .any(|d| d.message.contains("BenchPkg.Bench.count")),
        "{ds:?}"
    );
}

#[test]
fn qualified_extension_hook_registration_uses_lexical_owner() {
    let good = r#"
extend P.Vault
    on P.Vault.set pre
        value = 4
    end on
end extend P.Vault
"#;
    let files = [parse("types.harc", TYPES), parse("hook.harc", good)];
    component_privacy::validate(&files).unwrap();
    let bad = good
        .replace("extend P.Vault", "extend Q.Vault")
        .replace("end extend P.Vault", "end extend Q.Vault");
    let ds = component_privacy::diagnostics(&[files[0].clone(), parse("bad-hook.harc", &bad)]);
    assert!(
        ds.iter().any(|d| d.message.contains("P.Vault.set")),
        "{ds:?}"
    );
}

#[test]
fn reopened_aspects_keep_source_and_do_not_grant_test_rights() {
    let first = r#"
package Outer
    package Aspect
        extend P.Vault
            function inspect() -> uint<8>
                return value
            end function inspect
        end extend P.Vault
    end package Aspect
end package Outer
"#;
    let second = r#"
package Outer
    package Aspect
        extend P.Vault
            function inspect_again() -> uint<8>
                return value
            end function inspect_again
        end extend P.Vault
    end package Aspect
end package Outer
test Example
    apply Outer.Aspect
    let p : P.Vault
    run
        let a : uint<8> = p.inspect()
        let b : uint<8> = p.inspect_again()
        let c : uint<8> = p.value
    end run
end test Example
"#;
    let files = [
        parse("types.harc", TYPES),
        parse("first.harc", first),
        parse("second.harc", second),
    ];
    let ds = semantic::check(&files);
    let privacy: Vec<_> = ds.iter().filter(|d| d.code == "E_PRIVATE").collect();
    assert_eq!(privacy.len(), 1, "{ds:?}");
    assert_eq!(privacy[0].site.source_id, files[2].item_source(1));
    assert!(!ds.iter().any(|d| d.code == "E_NAME"), "{ds:?}");
}

#[test]
fn unknown_qualified_component_cannot_fall_back_to_a_same_named_type() {
    let files = [
        parse("types.harc", TYPES),
        parse("bad.harc", "test T\n let p : Missing.Vault\nend test T"),
    ];
    let ds = semantic::check(&files);
    assert!(
        ds.iter()
            .any(|d| d.code == "E_NAMESPACE" && d.message.contains("Missing.Vault")),
        "{ds:?}"
    );
    assert!(harc::codegen::merge::merge_for_sim(files.to_vec(), None).is_err());
}

#[test]
fn packaged_reference_and_bound_testbench_run_on_tbir() {
    let available = std::process::Command::new("verilator")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success());
    assert!(available || std::env::var_os("HARC_REQUIRE_VERILATOR").is_none());
    if !available {
        return;
    }
    let source = r#"
domain SysDomain
    freq_mhz: 100
end domain SysDomain
package BenchPkg
    testbench Bench
        dut : Top
        p : P.Vault
        h : Holder
        private count : uint<8> default 0
        function advance()
            count = 1
        end function advance
        function get_count() -> uint<8>
            return count
        end function get_count
    end testbench Bench
end package BenchPkg
agent Holder
    vault : ref P.Vault
end agent Holder
impl Example for BenchPkg.Bench
    run
        h.vault = ref p
        advance()
        assert get_count() == 1 else fail("wrong bench state")
        assert h.vault.read_value() == 1 else fail("wrong ref state")
        dut.rst = 1
        dut.en = 0
        wait 1 cycle
        dut.rst = 0
        log(info, "PACKAGE REF PASSED")
    end run
end impl Example
"#;
    let dir = std::env::temp_dir().join(format!("harc-package-ref-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let t = dir.join("types.harc");
    let u = dir.join("use.harc");
    std::fs::write(&t, TYPES).unwrap();
    std::fs::write(&u, source).unwrap();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_harc"))
        .arg("sim")
        .arg("--codegen")
        .arg("tbir")
        .arg("--sv")
        .arg(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/dut/top_counter.sv"))
        .arg("--top")
        .arg("Top")
        .arg("--outdir")
        .arg(dir.join("sim"))
        .arg(&t)
        .arg(&u)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stdout}\n{stderr}");
    assert!(
        stdout.contains("PACKAGE REF PASSED") || stderr.contains("PACKAGE REF PASSED"),
        "{stdout}\n{stderr}"
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn scoped_aspects_are_isolated_in_shared_testbench_runtimes() {
    let available = std::process::Command::new("verilator")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success());
    assert!(available || std::env::var_os("HARC_REQUIRE_VERILATOR").is_none());
    if !available {
        return;
    }
    let source = r#"
domain SysDomain
    freq_mhz: 100
end domain SysDomain
agent Counter
    unused : uint<8>
end agent Counter
agent Pulse
    unused : uint<8>
end agent Pulse
agent Expected
    unused : uint<8>
end agent Expected
const Expected : uint<8> = 11
package First
    extend P.Vault
        function change()
            set(11)
        end function change
        on inbox(v)
            value = v
        end on
    end extend P.Vault
end package First
package Second
    extend P.Vault
        function change()
            set(22)
        end function change
    end extend P.Vault
end package Second
package Group
    apply First
end package Group
package Group
    apply First
end package Group
package BenchPkg
    testbench Bench
        dut : Top
        Counter : P.Vault
    end testbench Bench
end package BenchPkg
impl Alpha for BenchPkg.Bench
    apply Group
    apply First
    run
        on Counter.fire post
            assert Pulse == 7 else fail("hook payload shadow")
        end on
        Counter.fire(7)
        Counter.change()
        assert Counter.read_value() == Expected else fail("alpha")
        emit Counter.inbox(13)
        wait 1 cycle
        assert Counter.read_value() == 13 else fail("alpha event")
        log(info, "ALPHA PASSED")
    end run
end impl Alpha
impl Beta for BenchPkg.Bench
    apply Second
    run
        Counter.change()
        assert Counter.read_value() == 22 else fail("beta")
        log(info, "BETA PASSED")
    end run
end impl Beta
impl Plain for BenchPkg.Bench
    run
        assert Counter.read_value() == 1 else fail("plain")
        log(info, "PLAIN PASSED")
    end run
end impl Plain
"#;
    let dir = std::env::temp_dir().join(format!("harc-scoped-aspects-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let t = dir.join("types.harc");
    let u = dir.join("use.harc");
    let types = TYPES.replace(
        "private value : uint<8> default 1",
        "inbox : event<uint<8>>\n        private value : uint<8> default 1\n        hookable fire(Pulse: uint<8>)\n        end fire",
    );
    std::fs::write(&t, types).unwrap();
    std::fs::write(&u, source).unwrap();
    for (backend, layout) in [
        ("v1", "self-contained"),
        ("v1", "common"),
        ("tbir", "self-contained"),
        ("tbir", "common"),
    ] {
        for (test, expected) in [
            ("Alpha", "ALPHA PASSED"),
            ("Beta", "BETA PASSED"),
            ("Plain", "PLAIN PASSED"),
        ] {
            let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_harc"));
            command
                .arg("sim")
                .arg("--codegen")
                .arg(backend)
                .arg("--cpp-split")
                .arg("tests")
                .arg("--cpp-split-layout")
                .arg(layout)
                .arg("--sv")
                .arg(
                    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                        .join("tests/dut/top_counter.sv"),
                )
                .arg("--top")
                .arg("Top")
                .arg("--outdir")
                .arg(dir.join(format!("{backend}-{layout}")))
                .arg("--test")
                .arg(test)
                .arg(&t)
                .arg(&u);
            let out = command.output().unwrap();
            let stdout = String::from_utf8_lossy(&out.stdout);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(out.status.success(), "{backend} {test}: {stdout}\n{stderr}");
            assert!(
                stdout.contains(expected) || stderr.contains(expected),
                "{backend} {test}: {stdout}\n{stderr}"
            );
        }
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn scoped_type_hook_registration_lowers() {
    let source = r#"
package Aspect
    extend P.Vault
        on P.Vault.set post
            value = 4
        end on
    end extend P.Vault
end package Aspect
test Example
    apply Aspect
    let dut : Top
    let p : P.Vault
    run
        assert p.read_value() == 1
    end run
end test Example
"#;
    let merged = harc::codegen::merge::merge_for_sim(
        vec![parse("types.harc", TYPES), parse("aspect.harc", source)],
        None,
    )
    .unwrap();
    harc::ir::lower::lower_program(&merged).unwrap();
    harc::codegen::cpp_tb::emit(&merged).unwrap();
}

#[test]
fn invalid_scoped_hook_targets_report_the_aspect_source() {
    for (target, expected) in [
        ("P.Vault.read_value", "names no hookable method"),
        ("Q.Vault.read_value", "on its own component type"),
    ] {
        let aspect = format!(
            r#"
package Aspect
    extend P.Vault
        on {target} pre
        end on
    end extend P.Vault
end package Aspect
"#,
        );
        let uses = r#"
test Example
    apply Aspect
    let dut : Top
    let p : P.Vault
end test Example
"#;
        let merged = harc::codegen::merge::merge_for_sim(
            vec![
                parse("types.harc", TYPES),
                parse("invalid-hook.harc", &aspect),
                parse("use.harc", uses),
            ],
            None,
        )
        .unwrap();
        let err = harc::ir::lower::lower_program(&merged).unwrap_err().to_string();
        assert!(err.contains("invalid-hook.harc") && err.contains(expected), "{err}");
    }
}

#[test]
fn scoped_type_hooks_are_isolated_across_instances_and_tests() {
    let available = std::process::Command::new("verilator")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success());
    assert!(available || std::env::var_os("HARC_REQUIRE_VERILATOR").is_none());
    if !available {
        return;
    }
    let types = r#"
domain SysDomain
    freq_mhz: 100
end domain SysDomain
transaction Payload
    n : uint<8>
end transaction Payload
package P
    agent Vault
        private value : uint<32> default 1
        hookable set(v: uint<8>)
            if v == 0
                return
            end if
            v = (v + 1).trunc<8>()
            value = (value * 10 + v).trunc<32>()
        end set
        hookable put(payload: Payload)
            value = payload.n.resize<32>()
        end put
        hookable result(v: uint<8>) -> uint<8>
            return v
        end result
        hookable read_value() -> uint<32>
            return value
        end read_value
    end agent Vault
    transactor Driver
        private hits : uint<8> default 0
        when active
            hookable go()
                hits = (hits + 1).trunc<8>()
            end go
        end when
        function count() -> uint<8>
            return hits
        end function count
    end transactor Driver
end package P
package Q
    agent Vault
        private value : uint<32> default 2
        hookable set(v: uint<8>)
            value = v.resize<32>()
        end set
        function read_value() -> uint<32>
            return value
        end function read_value
    end agent Vault
end package Q
"#;
    let uses = r#"
package Aspect
    extend P.Vault
        on P.Vault.set pre
            assert value > 0 else fail("before ${read_value()}")
            value = (value * 10 + 3).trunc<32>()
        end on
        on P.Vault.result pre
            value = (value + 1).trunc<32>()
        end on
        on P.Vault.result post
            value = (value + 100).trunc<32>()
        end on
        on P.Vault.put post
            value = (value + payload.n).trunc<32>()
        end on
    end extend P.Vault
    extend P.Driver
        on P.Driver.go post
            hits = (hits + 2).trunc<8>()
        end on
    end extend P.Driver
end package Aspect
package Later
    extend P.Vault
        on P.Vault.read_value pre
            log(info, "read value")
        end on
        on P.Vault.set pre
            assert value % 10 == 3 else fail("pre hook activation order")
        end on
        on P.Vault.set post
            value = (value * 10 + v).trunc<32>()
        end on
    end extend P.Vault
end package Later
package Combined
    apply Aspect
    apply Later
end package Combined
testbench Bench
    dut : Top
    a : P.Vault
    b : P.Vault
    q : Q.Vault
    driver : P.Driver active
end testbench Bench
impl Active for Bench
    apply Combined
    apply Aspect
    apply Later
    clock clk = SysDomain
    run
        on a.set pre
            if v == 2
                assert a.read_value() == 1 else fail("ordinary pre hook timing")
            end if
        end on
        on a.set post
            if v == 3
                assert a.read_value() == 1333 else fail("ordinary post hook timing")
            end if
        end on
        a.set(2)
        b.set(4)
        q.set(6)
        assert a.read_value() == 1333 else fail("a hook")
        assert b.read_value() == 1355 else fail("b hook")
        assert q.read_value() == 6 else fail("other type")
        a.set(0)
        assert a.read_value() == 13333 else fail("early return")
        assert a.result(7) == 7 else fail("return value")
        assert a.read_value() == 13334 else fail("return skips post")
        let request : Payload
        request.n = 7
        a.put(request)
        assert a.read_value() == 14 else fail("record payload")
        driver.go()
        assert driver.count() == 3 else fail("when-active hook")
        log(info, "ACTIVE PASSED")
    end run
end impl Active
impl Plain for Bench
    clock clk = SysDomain
    run
        a.set(2)
        b.set(4)
        assert a.read_value() == 13 else fail("plain a")
        assert b.read_value() == 15 else fail("plain b")
        driver.go()
        assert driver.count() == 1 else fail("plain when-active method")
        log(info, "PLAIN PASSED")
    end run
end impl Plain
"#;
    let dir = std::env::temp_dir().join(format!("harc-scoped-type-hooks-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let t = dir.join("types.harc");
    let u = dir.join("use.harc");
    std::fs::write(&t, types).unwrap();
    std::fs::write(&u, uses).unwrap();
    let checked = std::process::Command::new(env!("CARGO_BIN_EXE_harc"))
        .arg("check")
        .arg(&t)
        .arg(&u)
        .output()
        .unwrap();
    assert!(
        checked.status.success(),
        "{}",
        String::from_utf8_lossy(&checked.stderr)
    );
    for (backend, layout) in [
        ("v1", "self-contained"),
        ("v1", "common"),
        ("tbir", "self-contained"),
        ("tbir", "common"),
    ] {
        for (test, expected) in [("Active", "ACTIVE PASSED"), ("Plain", "PLAIN PASSED")] {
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
                .arg(&t)
                .arg(&u)
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&out.stdout);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(
                out.status.success() && (stdout.contains(expected) || stderr.contains(expected)),
                "{backend} {layout} {test}: {stdout}\n{stderr}"
            );
        }
    }
    std::fs::remove_dir_all(dir).unwrap();
}
