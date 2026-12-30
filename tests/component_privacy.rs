use harc::{component_privacy, parser::parse_source_named};

const TYPES: &str = r#"
agent Vault
    private value : uint<8> default 7
    private hookable change(v: uint<8>)
        value = v
    end change
    hookable set(v: uint<8>)
        change(v)
    end set
    function read_value() -> uint<8>
        return value
    end function read_value
end agent Vault
agent Host
    vault : ref Vault
end agent Host
"#;

fn parse(name: &str, text: &str) -> harc::ast::SourceFile {
    parse_source_named(name, text).unwrap_or_else(|e| panic!("{name}: {e}"))
}

fn test_source(body: &str) -> String {
    format!("test Example\n    let v : Vault\n    let h : Host\n    run\n{body}\n    end run\nend test Example\n")
}

#[test]
fn rejects_external_reads_writes_calls_references_hooks_and_interpolation() {
    for body in [
        "        v.value = 1",
        "        let x : uint<8> = v.value",
        "        v.change(1)",
        "        h.vault.value = 1",
        "        h.vault = ref v\n        h.vault.change(1)",
        "        let alias : Vault = v\n        alias.value = 1",
        "        on v.change pre\n            log(info, \"hook\")\n        end on",
        "        on Vault.change post\n            log(info, \"hook\")\n        end on",
        "        log(info, \"value ${v.value}\")",
    ] {
        let files = [
            parse("types.harc", TYPES),
            parse("use.harc", &test_source(body)),
        ];
        let err = component_privacy::validate(&files).expect_err(body);
        assert!(
            err.message.contains("private component member `Vault."),
            "{body}: {err:?}"
        );
        assert!(err.render(&files).starts_with("use.harc:"), "{err:?}");
        assert!(harc::codegen::merge::merge_for_sim(files.to_vec(), None).is_err());
    }
}

#[test]
fn owner_extensions_and_same_type_instances_have_access() {
    let extension = r#"
extend Vault
    function update_other(other: Vault, v: uint<8>)
        other.value = v
        other.change(v)
    end function update_other
end extend Vault
"#;
    let files = [
        parse("types.harc", TYPES),
        parse("extension.harc", extension),
    ];
    component_privacy::validate(&files).expect("component extension may access owner state");
    let pretty = harc::pretty::print(&files[0]);
    assert!(pretty.contains("private value :"), "{pretty}");
    assert!(pretty.contains("private hookable change"), "{pretty}");
    component_privacy::validate(&[parse("pretty.harc", &pretty), files[1].clone()]).unwrap();
}

#[test]
fn testbench_binding_and_other_component_do_not_grant_access() {
    let tb = r#"
testbench Bench
    private count : uint<8> default 0
    private hookable bump()
        count = count + 1
    end bump
    function get_count() -> uint<8>
        return count
    end function get_count
end testbench Bench
impl Example for Bench
    run
        count = 1
    end run
end impl Example
"#;
    let files = [parse("bench.harc", tb)];
    let err = component_privacy::validate(&files).unwrap_err();
    assert!(err.message.contains("Bench.count"), "{err:?}");

    let aspect = r#"
extend Host
    on vault.change pre
        log(info, "hook")
    end on
end extend Host
"#;
    let files = [parse("types.harc", TYPES), parse("aspect.harc", aspect)];
    let err = component_privacy::validate(&files).unwrap_err();
    assert!(err.message.contains("Vault.change"), "{err:?}");
}

#[test]
fn unrelated_public_names_and_shadowed_locals_are_allowed() {
    let source = r#"
agent Public
    value : uint<8> default 0
    hookable change(v: uint<8>)
        value = v
    end change
end agent Public
agent Shadow
    private value : uint<8> default 1
    function f(value: uint<8>) -> uint<8>
        return value
    end function f
end agent Shadow
test Example
    let p : Public
    run
        p.value = 2
        p.change(3)
    end run
end test Example
"#;
    component_privacy::validate(&[parse("public.harc", source)]).unwrap();
}

#[test]
fn readonly_fields_are_live_public_views_and_component_type_owners_may_write() {
    let source = r#"
transaction Sample
    value : uint<8>
end transaction Sample
agent Child
    value : uint<8> default 0
    function mutate()
        value = value + 1
    end function mutate
end agent Child
agent Store
    readonly count : uint<8> default 3
    readonly sample : Sample
    readonly samples : queue<Sample>
    readonly child : Child
    readonly children : queue<Child>
    function update(other : Store)
        count = count + 1
        other.count = count
        sample.value = 8
        samples.push(sample)
        child.value = 7
    end function update
end agent Store
test Example
    let store : Store
    let copy_store : Store
    run
        let observed : uint<8> = store.count
        let copied_sample : Sample = store.sample
        let copied_samples : queue<Sample> = store.samples
        let copied_sample_element : Sample = store.samples[0]
        let copied_store : Store = store
        copy_store = copied_store
    end run
end test Example
"#;
    let files = [parse("readonly.harc", source)];
    component_privacy::validate(&files).expect("owner and ordinary value copies remain usable");
    let extension = r#"
extend Store
    function update_other(other : Store)
        other.count = 9
    end function update_other
end extend Store
"#;
    component_privacy::validate(&[files[0].clone(), parse("extension.harc", extension)])
        .expect("the active associated extension shares Store authority");
    let printed = harc::pretty::print(&files[0]);
    assert!(printed.contains("readonly count : uint<8>"), "{printed}");
    component_privacy::validate(&[parse("roundtrip.harc", &printed)]).unwrap();

    for body in [
        "store.count = 1",
        "store.sample.value = 1",
        "store.samples.push(store.sample)",
        "store.samples[0].value = 1",
        "store.child.mutate()",
        "let escaped : Child = store.child",
        "let bound : Child = bind store.child",
        "let escaped : queue<Child> = store.children",
        "let escaped : Child = store.children[0]",
        "let holder : Store = store\n        holder.child.value = 1",
    ] {
        let use_source = format!(
            "test Example\n    let store : Store\n    run\n        {body}\n    end run\nend test Example"
        );
        let bad = [parse("readonly.harc", source), parse("use.harc", &use_source)];
        let err = component_privacy::validate(&bad).expect_err(body);
        assert!(err.message.contains("readonly field"), "{body}: {err:?}");
    }
    let bad = parse(
        "bad.harc",
        &format!(
            "{source}\ntest Example\n    let store : Store\n    run\n        store.sample.value = 1\n    end run\nend test Example"
        ),
    );
    assert!(harc::ir::lower::lower_program(&bad).is_err());
    let merged = harc::codegen::merge::merge_for_sim(vec![bad.clone()], None).unwrap_err();
    assert!(merged.to_string().contains("readonly field"), "{merged}");
    let legacy = harc::codegen::cpp_tb::emit(&bad).unwrap_err();
    assert!(legacy.to_string().contains("readonly field"), "{legacy}");
}

#[test]
fn testbench_bound_body_does_not_acquire_readonly_field_authority() {
    let source = r#"
testbench Bench
    readonly count : uint<8> default 0
end testbench Bench
impl Example for Bench
    run
        count = 1
    end run
end impl Example
"#;
    let err = component_privacy::validate(&[parse("bench.harc", source)]).unwrap_err();
    assert!(err.message.contains("readonly field"), "{err:?}");
}

#[test]
fn testbench_bound_body_cannot_drive_readonly_dut() {
    let source = r#"
testbench Bench
    readonly dut : Top
end testbench Bench
impl Example for Bench
    run
        dut.en = 1
    end run
end impl Example
"#;
    let err = component_privacy::validate(&[parse("bench.harc", source)]).unwrap_err();
    assert!(err.message.contains("readonly field"), "{err:?}");
}

#[test]
fn readonly_dut_cannot_supply_mutable_bus_binding() {
    for declaration in [
        "    let axil : BusAxiLite = bind dut\n    run",
        "    run\n        let axil : BusAxiLite = bind dut",
    ] {
        let source = format!(r#"
use BusAxiLite
testbench Bench
    readonly dut : AxiLiteRegs
end testbench Bench
impl Example for Bench
{declaration}
        axil.aw.valid = 1
    end run
end impl Example
"#);
        let error = component_privacy::validate(&[parse("bench.harc", &source)]).unwrap_err();
        assert!(error.message.contains("bind a mutable capability"), "{error:?}");
    }
}

#[test]
fn scoped_extension_may_introduce_readonly_fields() {
    let source = r#"
agent Store
    other : uint<8>
end agent Store
package Extra
    extend Store
        readonly count : uint<8> default 1
        function update()
            count = 2
        end function update
    end extend Store
end package Extra
env WithExtra
    apply Extra
    store : Store
end env WithExtra
test Example
    let dut : Top
    let env : WithExtra
    run
        env.store.update()
        assert env.store.count == 2
    end run
end test Example
"#;
    let file = parse("scoped.harc", source);
    let merged = harc::codegen::merge::merge_for_sim(vec![file], None).unwrap();
    harc::ir::lower::lower_program(&merged).unwrap();

    let bad = source.replace("env.store.update()", "env.store.count = 2");
    let file = parse("scoped.harc", &bad);
    let errors = harc::semantic::check(std::slice::from_ref(&file));
    assert!(errors.iter().any(|e| e.message.contains("readonly field")), "{errors:?}");
    let merged = harc::codegen::merge::merge_for_sim(vec![file], None).unwrap();
    let error = harc::ir::lower::lower_program(&merged).unwrap_err();
    assert!(error.to_string().contains("readonly field"), "{error}");
}

#[test]
fn readonly_is_contextual_and_external_ref_rebinding_is_rejected() {
    let source = r#"
agent Target
    readonly : uint<8> default 1
    readonly state : uint<8> default 2
    private readonly hidden : uint<8> default 3
    value : uint<8> default 2
end agent Target
agent Holder
    readonly target : const ref Target
end agent Holder
test Example
    let h : Holder
    let t : Target
    run
        h.target = ref t
    end run
end test Example
"#;
    let files = [parse("contextual.harc", source)];
    let printed = harc::pretty::print(&files[0]);
    assert!(printed.contains("readonly : uint<8>"), "{printed}");
    assert!(printed.contains("readonly state : uint<8>"), "{printed}");
    assert!(printed.contains("private readonly hidden : uint<8>"), "{printed}");
    let err = component_privacy::validate(&files).unwrap_err();
    assert!(err.message.contains("readonly field"), "{err:?}");
}

#[test]
fn cli_and_library_entry_points_reject_before_codegen() {
    let text = format!("{TYPES}\n{}", test_source("        v.value = 1"));
    let file = parse("bad.harc", &text);
    let err = harc::ir::lower::lower_program(&file).unwrap_err();
    assert!(format!("{err:?}").contains("Vault.value"));
    let err = harc::codegen::cpp_tb::emit(&file).unwrap_err();
    assert!(err.to_string().contains("Vault.value"));
    let dir = std::env::temp_dir().join(format!("harc-privacy-check-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("bad.harc");
    std::fs::write(&path, text).unwrap();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_harc"))
        .arg("check")
        .arg(&path)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{stderr}");
    assert!(
        stderr.contains("bad.harc:") && stderr.contains("Vault.value"),
        "{stderr}"
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn private_state_is_observable_through_public_api_on_both_backends() {
    let available = std::process::Command::new("verilator")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success());
    assert!(
        available || std::env::var_os("HARC_REQUIRE_VERILATOR").is_none(),
        "HARC_REQUIRE_VERILATOR requires verilator"
    );
    if !available {
        return;
    }
    // v1 does not support component refs; the runtime case exercises
    // visibility with owned fields on both backends.
    let runtime_types = TYPES
        .split("agent Host")
        .next()
        .unwrap()
        .replace("    private value", "    readonly observed : uint<8> default 7\n    private value")
        .replace("        value = v", "        value = v\n        observed = v");
    let source = format!(
        r#"
domain SysDomain
    freq_mhz: 100
end domain SysDomain
{runtime_types}
test PrivacyTest
    let dut : Top
    let vault : Vault
    clock clk = SysDomain
    run
        dut.rst = 1
        dut.en = 0
        wait 1 cycle
        dut.rst = 0
        assert vault.observed == 7 else fail("wrong readonly default")
        vault.set(42)
        assert vault.observed == 42 else fail("readonly field did not reflect owner write")
        assert vault.read_value() == 42 else fail("wrong private state")
        log(info, "PRIVACY RUNTIME PASSED")
    end run
end test PrivacyTest
"#
    );
    let dir = std::env::temp_dir().join(format!("harc-privacy-runtime-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("privacy.harc");
    std::fs::write(&path, source).unwrap();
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
            .arg(&path)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{backend}: {stdout}\n{stderr}");
        assert!(
            stdout.contains("PRIVACY RUNTIME PASSED") || stderr.contains("PRIVACY RUNTIME PASSED"),
            "{backend}: {stdout}\n{stderr}"
        );
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn private_members_in_component_extensions_keep_the_same_owner() {
    let extension = r#"
extend Vault
    private hookable clear()
        value = 0
    end clear
    function reset()
        clear()
    end function reset
end extend Vault
"#;
    let files = [
        parse("types.harc", TYPES),
        parse("extension.harc", extension),
    ];
    component_privacy::validate(&files).unwrap();
    let bad = parse("bad.harc", &test_source("        v.clear()"));
    let err = component_privacy::validate(&[files[0].clone(), files[1].clone(), bad]).unwrap_err();
    assert!(err.message.contains("Vault.clear"), "{err:?}");
}

#[test]
fn hook_extension_is_checked_with_the_extension_owner() {
    let good = r#"
extend Vault
    on Vault.change pre
        value = 0
    end on
end extend Vault
"#;
    let files = [parse("types.harc", TYPES), parse("hook.harc", good)];
    component_privacy::validate(&files).unwrap();
    let merged = harc::codegen::merge::merge_for_sim(files.to_vec(), None).unwrap_err();
    // There is no test in this small source; reaching that check means the
    // component extension was resolved instead of treated as a test extension.
    assert!(merged.contains("no `test`"), "{merged}");
    let bad = good.replace("extend Vault", "extend Host");
    let err =
        component_privacy::validate(&[files[0].clone(), parse("bad-hook.harc", &bad)]).unwrap_err();
    assert!(err.message.contains("Vault.change"), "{err:?}");
}

#[test]
fn readonly_receiver_methods_are_callable_and_checked_transitively() {
    let types = r#"
scoreboard Leaf
    private value : uint<8> default 3
    readonly function read() -> uint<8>
        return value
    end function read
    readonly function read_local() -> uint<8>
        let local : uint<8> = value
        local = local + 1
        return local
    end function read_local
    function mutate()
        value = value + 1
    end function mutate
end scoreboard Leaf
scoreboard Root
    leaf : Leaf
    readonly function read_leaf() -> uint<8>
        return leaf.read()
    end function read_leaf
end scoreboard Root
agent Reader
    view : const ref Root
end agent Reader
"#;
    let types_file = parse("types.harc", types);
    let use_file = parse("use.harc", r#"
test Example
    let r : Reader
    run
        assert r.view.read_leaf() == 3
    end run
end test Example
"#);
    component_privacy::validate(&[types_file.clone(), use_file])
        .expect("readonly receiver calls are allowed through const refs");

    for (member, body) in [
        ("bad_write", "leaf.value = 1"),
        ("bad_call", "leaf.mutate()"),
    ] {
        let invalid = format!(
            "scoreboard Bad\n    leaf : Leaf\n    readonly function bad()\n        {}\n    end function bad\nend scoreboard Bad",
            body
        );
        let bad_files = [parse("types.harc", &format!("{}\n{}", types, invalid))];
        let err = component_privacy::validate(&bad_files).expect_err(member);
        assert!(err.message.contains("readonly receiver"), "{err:?}");
    }

    let invalid_param = format!(
        "scoreboard Bad\n    readonly function bad(other : Leaf)\n    end function bad\nend scoreboard Bad"
    );
    let bad_files = [parse("types.harc", &format!("{}\n{}", types, invalid_param))];
    let err = component_privacy::validate(&bad_files).expect_err("handle parameter");
    assert!(err.message.contains("mutable-capability parameter"), "{err:?}");
}

#[test]
fn readonly_methods_reject_implicit_dut_mutation() {
    for body in ["dut.en = 1", "release dut.inject", "bus.request.valid = 1"] {
        let source = format!(
            "agent Driver\n    readonly function touch()\n        {body}\n    end function touch\nend agent Driver"
        );
        let err = component_privacy::validate(&[parse("driver.harc", &source)]).unwrap_err();
        assert!(err.message.contains("readonly receiver"), "{body}: {err:?}");
    }
}

#[test]
fn readonly_methods_reject_randomizing_receiver_fields_in_expressions() {
    let source = r#"
transaction Packet
    value : uint<8>
end transaction Packet
agent Driver
    packet : Packet
    readonly function trial() -> bool
        return randomize(packet)
    end function trial
end agent Driver
"#;
    let err = component_privacy::validate(&[parse("driver.harc", source)]).unwrap_err();
    assert!(
        err.message.contains("cannot randomize through a readonly receiver"),
        "{err:?}"
    );
}

#[test]
fn readonly_extension_keeps_its_receiver_contract() {
    let extension = r#"
extend Target
    readonly function read() -> uint<8>
        return value
    end function read
end extend Target
"#;
    let component = "agent Target\n    value : uint<8>\nend agent Target";
    let files = [
        parse("component.harc", component),
        parse("extension.harc", extension),
    ];
    component_privacy::validate(&files).unwrap();
    let pretty = harc::pretty::print(&files[1]);
    assert!(pretty.contains("readonly function read"), "{pretty}");
    parse("pretty.harc", &pretty);

    let transactor = r#"transactor Target
    value : uint<8>
    readonly function read() -> uint<8>
        return value
    end function read
end transactor Target"#;
    component_privacy::validate(&[parse("transactor.harc", transactor), files[1].clone()])
        .expect("readonly receiver methods are supported on transactors");
}

#[test]
fn readonly_receiver_contract_applies_to_transactors_and_testbenches() {
    for (kind, declaration) in [
        (
            "transactor",
            "transactor Driver\n    dut : Top\n    readonly function read()\n        dut.en = 1\n    end function read\nend transactor Driver",
        ),
        (
            "testbench",
            "testbench Bench\n    dut : Top\n    readonly function read()\n        dut.en = 1\n    end function read\nend testbench Bench",
        ),
    ] {
        let err = component_privacy::validate(&[parse(kind, declaration)]).unwrap_err();
        assert!(err.message.contains("readonly receiver"), "{kind}: {err:?}");
    }

    for declaration in [
        r#"transactor Driver
    readonly function bad(other : Leaf)
    end function bad
end transactor Driver"#,
        r#"testbench Bench
    readonly function bad(other : Leaf)
    end function bad
end testbench Bench"#,
    ] {
        let err = component_privacy::validate(&[parse("mutable-param", declaration)]).unwrap_err();
        assert!(err.message.contains("mutable-capability parameter"), "{err:?}");
    }

    let transactor = r#"
transactor Leaf
    value : uint<8> default 3
    readonly function read() -> uint<8>
        return value
    end function read
    function mutate()
        value = value + 1
    end function mutate
end transactor Leaf
agent Reader
    view : const ref Leaf
end agent Reader
test Example
    let reader : Reader
    run
        assert reader.view.read() == 3
        reader.view.mutate()
    end run
end test Example
"#;
    let err = component_privacy::validate(&[parse("transactor-call", transactor)])
        .expect_err("unannotated calls through a const transactor view must fail");
    assert!(err.message.contains("call a method"), "{err:?}");
}
