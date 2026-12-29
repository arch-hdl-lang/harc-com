//! Explicit component handles: lowering diagnostics and a real simulation.
use harc::codegen::{cpp_tb, merge, tbir};
use harc::ir::{lower, verify};
use harc::parser::parse_source;
use std::process::Command;

const SOURCE: &str = include_str!("fixtures/component_ref_handles_test.harc");

#[test]
fn connected_event_checks_only_the_fired_receiver() {
    let source = r#"
scoreboard Board
    count : uint<32>
    function increment()
        count = count +% 1
    end function increment
end scoreboard Board
agent Source
    pulse : out event<uint<8>>
end agent Source
agent Sink
    owner : ref Board
    incoming : event<uint<8>>
    on incoming(v)
        owner.increment()
    end on
end agent Sink
env Pipeline
    source : Source
    sink : Sink
    connect
        source.pulse -> sink.incoming
    end connect
end env Pipeline
test Example
    let dut : Top
    let board : Board
    let pipeline : Pipeline
    run
        // BIND
        emit pipeline.source.pulse(1)
    end run
end test Example
"#;
    let err = lower::lower_program(&merged(source))
        .expect_err("connected sink is unbound")
        .to_string();
    assert!(
        err.contains("unbound component ref") && err.contains("pipeline.sink.owner"),
        "{err}"
    );
    let bound = source.replace("// BIND", "pipeline.sink.owner = ref board");
    lower::lower_program(&merged(&bound)).expect("connected sink is bound");
}

fn merged(src: &str) -> harc::ast::SourceFile {
    merge::merge_for_sim(vec![parse_source(src).expect("parse")], None).expect("merge")
}

#[test]
fn handles_lower_and_verify() {
    let file = merged(SOURCE);
    let prog = lower::lower_program(&file).expect("lower");
    verify::verify_program(&prog).expect("verify");
    let cpp = tbir::emit(&prog, &file, &cpp_tb::EmitOpts::default()).expect("emit");
    assert!(cpp.contains("harc_ref("));
    assert!(cpp.contains("Ticker* ticker = nullptr"));
    assert!(cpp.contains("Board* sb = nullptr"));
}

#[test]
fn const_ref_reads_and_const_to_const_binding_work() {
    let file = merged(include_str!("fixtures/const_ref_test.harc"));
    let prog = lower::lower_program(&file).expect("const refs lower");
    verify::verify_program(&prog).expect("const refs verify");
    let cpp = tbir::emit(&prog, &file, &cpp_tb::EmitOpts::default()).expect("const refs emit");
    assert!(cpp.contains("const Board* view = nullptr"), "{cpp}");
    assert!(cpp.contains("const Holder* view = nullptr"), "{cpp}");
    assert!(cpp.contains("harc_ref<const Board>"), "{cpp}");
    assert!(cpp.contains("harc_ref<const Holder>"), "{cpp}");
    assert!(cpp.contains("const Board& self"), "readonly receiver signature missing: {cpp}");
}

#[test]
fn readonly_method_can_inspect_dynamic_list_fields() {
    let source = r#"
transaction Packet
    values : list<uint<8>>
end transaction Packet
scoreboard Board
    packet : Packet
    readonly function list_size() -> uint<32>
        return packet.values.len()
    end function list_size
end scoreboard Board
agent Viewer
    view : const ref Board
end agent Viewer
test Inspect
    let dut : Top
    let board : Board
    let viewer : Viewer
    run
        viewer.view = ref board
        assert viewer.view.list_size() == 0
        assert viewer.view.packet.values.empty()
    end run
end test Inspect
"#;
    let file = merged(source);
    let program = lower::lower_program(&file).unwrap();
    verify::verify_program(&program).unwrap();
    tbir::emit(&program, &file, &cpp_tb::EmitOpts::default()).unwrap();
}

#[test]
fn readonly_transactor_and_testbench_methods_lower_and_emit() {
    let source = r#"
transactor Reader
    value : uint<8> default 4
    readonly function read() -> uint<8>
        return value
    end function read
end transactor Reader
agent Observer
    reader : const ref Reader
end agent Observer
testbench Bench
    dut : Top
    sample : uint<8> default 9
    readonly function read_inner() -> uint<8>
        return sample
    end function read_inner
    readonly function read_sample() -> uint<8>
        return _tb.read_inner()
    end function read_sample
end testbench Bench
test RefRead
    let dut : Top
    let reader : Reader
    let observer : Observer
    run
        observer.reader = ref reader
        assert observer.reader.read() == 4
    end run
end test RefRead
impl Example for Bench
    run
        assert read_sample() == 9
    end run
end impl Example
"#;
    let file = merged(source);
    let program = lower::lower_program(&file).expect("lower readonly receivers");
    verify::verify_program(&program).expect("verify readonly receivers");
    let cpp = tbir::emit(&program, &file, &cpp_tb::EmitOpts::default())
        .expect("emit readonly receivers");
    assert!(cpp.contains("const Reader& self"), "{cpp}");
    assert!(cpp.contains("Bench_read_sample = [&](const Bench& _tb)"), "{cpp}");

    let mutable_sibling = source.replace(
        "readonly function read_inner",
        "function read_inner",
    );
    let parsed = parse_source(&mutable_sibling).expect("parse mutable sibling");
    let error = merge::merge_for_sim(vec![parsed], None)
        .expect_err("explicit testbench receiver cannot call a mutable sibling");
    assert!(error.contains("readonly receiver"), "{error}");
}

#[test]
fn const_ref_allows_read_only_handler_triggers() {
    let source = include_str!("fixtures/const_ref_test.harc")
        .replace("    count : uint<32>", "    count : uint<32>\n    flag : bool")
        .replace(
            "end agent Reader",
            r#"    on view.flag
        log(info, "flag")
    end on
    on view.pending.empty()
        log(info, "empty")
    end on
    on view.count cycles
        log(info, "periodic")
    end on
end agent Reader"#,
        );
    let parsed = parse_source(&source).expect("parse const-ref handler conditions");
    harc::component_privacy::validate(&[parsed]).expect("read-only trigger conditions");
    let file = merged(&source);
    let prog = lower::lower_program(&file).expect("lower const-ref handler conditions");
    verify::verify_program(&prog).expect("verify const-ref handler conditions");
    tbir::emit(&prog, &file, &cpp_tb::EmitOpts::default())
        .expect("emit const-ref handler conditions");
}

#[test]
fn const_ref_capability_escapes_are_rejected_before_codegen() {
    let const_source = include_str!("fixtures/const_ref_test.harc");
    let cases = [
        (
            const_source.replace(
                "board.increment()",
                "pair.first.view.count = 4",
            ),
            "write through a `const ref`",
        ),
        (
            const_source.replace(
                "board.increment()",
                "pair.first.view.values[0] = 4",
            ),
            "write through a `const ref`",
        ),
        (
            const_source.replace(
                "board.increment()",
                "pair.first.view.pending.push(4)",
            ),
            "call a method or emit an event through a `const ref`",
        ),
        (
            const_source.replace(
                "board.increment()",
                "let removed = pair.first.view.pending.pop()",
            ),
            "call a method or emit an event through a `const ref`",
        ),
        (
            const_source
                .replace("function size", "function front")
                .replace("board.increment()", "pair.first.view.front()"),
            "call a method or emit an event through a `const ref`",
        ),
        (
            const_source.replace(
                "board.increment()",
                "emit pair.first.view.pulse(4)",
            ),
            "emit an event through a `const ref`",
        ),
        (
            const_source.replace(
                "board.increment()",
                "pair.first.view.increment()",
            ),
            "call a method or emit an event through a `const ref`",
        ),
        (
            const_source.replace("board.increment()", "pair.first.view.size()"),
            "call a method or emit an event through a `const ref`",
        ),
        (
            const_source.replace(
                "board.increment()",
                "on pair.first.view.pulse(v)\n            log(info, \"event\")\n        end on",
            ),
            "register a hook through a `const ref`",
        ),
        (
            const_source.replace(
                "board.increment()",
                "on pair.first.view.pulse\n            log(info, \"event\")\n        end on",
            ),
            "register a hook through a `const ref`",
        ),
        (
            const_source.replace(
                "board.increment()",
                "pair.nested.view.alias.count = 4",
            ),
            "write through a `const ref`",
        ),
        (
            const_source.replace(
                "end agent HolderReader",
                r#"    function predicate(h : Holder) -> bool
        h.alias.count = 100
        return true
    end function predicate
    on predicate(view)
        log(info, "poll")
    end on
end agent HolderReader"#,
            ),
            "pass or copy a component value through a `const ref`",
        ),
        (
            const_source.replace(
                "    second : Reader",
                "    second : Reader\n    mutable : MutableReader",
            )
            .replace("agent Reader\n    view : const ref Board\nend agent Reader", "agent Reader\n    view : const ref Board\nend agent Reader\nagent MutableReader\n    view : ref Board\nend agent MutableReader")
            .replace("pair.second.view = ref pair.first.view", "pair.mutable.view = ref pair.first.view"),
            "bind a mutable ref from a const view",
        ),
        (
            const_source.replace(
                "        board.increment()",
                "        let escape : Board = pair.first.view\n        board.increment()",
            ),
            "copy a component value through a `const ref`",
        ),
    ];
    for (source, expected) in cases {
        let file = parse_source(&source).expect("parse const-ref negative case");
        let diagnostics = harc::component_privacy::diagnostics(std::slice::from_ref(&file));
        assert!(
            diagnostics.iter().any(|d| d.message.contains(expected)),
            "expected `{expected}` in {diagnostics:?}"
        );
        assert!(lower::lower_program(&file).is_err(), "accepted unsafe const-ref use");
    }
}

#[test]
fn invalid_bindings_are_rejected() {
    for (from, to) in [
        ("env.checker.sb = ref sb", "env.checker.sb = sb"),
        ("env.checker.sb = ref sb", "env.checker.sb = ref ticker"),
        ("env.checker.sb = ref sb", "env.checker.sb = ref 123"),
        (
            "copy.checker = env.checker",
            "copy.checker = ref env.checker",
        ),
        ("sb : ref Board", "sb : const ref Board"),
        ("sb : ref Board", "sb : ref uint<32>"),
        ("sb : ref Board", "sb : ref Board default 0"),
    ] {
        assert!(SOURCE.contains(from));
        let file = parse_source(&SOURCE.replace(from, to)).expect("parse invalid binding");
        assert!(lower::lower_program(&file).is_err(), "accepted {to}");
    }
}

fn binding_flow(body: &str) -> String {
    let prefix = SOURCE.split("    run\n").next().unwrap();
    format!("{prefix}    run\n{body}\n    end run\nend impl HandleTest\n")
}

#[test]
fn binding_flow_checks_paths_copies_and_control_flow() {
    for (body, expected) in [
        ("        env.checker.record_error()\n        env.checker.sb = ref sb", Some("env.checker.sb")),
        ("        if sb.count == 0\n            env.checker.sb = ref sb\n        end if\n        env.checker.record_error()", Some("env.checker.sb")),
        ("        if sb.count == 0\n            env.checker.sb = ref sb\n        else\n            env.checker.sb = ref sb\n        end if\n        env.checker.record_error()", None),
        ("        while sb.count == 0\n            env.checker.sb = ref sb\n            break\n        end while\n        env.checker.record_error()", Some("env.checker.sb")),
        ("        for i in 0 ..< 2\n            env.checker.sb = ref sb\n        end for\n        env.checker.record_error()", None),
        ("        for i in 0 ..< 0\n            env.checker.sb = ref sb\n        end for\n        env.checker.record_error()", Some("env.checker.sb")),
        ("        assert true or env.checker.sb.count == 0 else fail(\"unused ref\")", None),
        ("        wait until any of true, env.checker.sb.count == 0", None),
        ("        wait until any of false, env.checker.sb.count == 0", Some("env.checker.sb")),
        ("        wait until all of false, env.checker.sb.count == 0", None),
        ("        let never = false\n        env.checker.sb = ref sb\n        if never\n            other.checker.record_error()\n        end if", None),
        ("        wait until true timeout 1 cycles fail(\"unexpected count=${env.checker.sb.count}\")", None),
        ("        wait until false timeout 1 cycles fail(\"unexpected count=${env.checker.sb.count}\")", Some("env.checker.sb")),
        ("        assert true else fail(\"unexpected count=${env.checker.sb.count}\")", None),
        ("        assert false else fail(\"unexpected count=${env.checker.sb.count}\")", Some("env.checker.sb")),
        ("        env.checker.sb = ref sb\n        copy.checker = env.checker\n        copy.checker.record_error()", None),
        ("        env.checker.sb = ref sb\n        env.checker = other.checker\n        env.checker.record_error()", Some("env.checker.sb")),
        ("        other.checker.sb = ref env.checker.sb\n        env.checker.sb = ref sb", Some("env.checker.sb")),
        ("        env.checker.sb = ref sb\n        other.checker.sb = ref env.checker.sb\n        env.checker.sb = ref sb\n        other.checker.record_error()", None),
    ] {
        let file = merged(&binding_flow(body));
        let result = lower::lower_program(&file);
        if let Some(path) = expected {
            let error = result.expect_err(body).to_string();
            assert!(error.contains("unbound component ref") && error.contains(path), "{body}: {error}");
        } else {
            result.expect(body);
        }
    }
}

#[test]
fn binding_checks_propagate_scalar_callback_arguments() {
    for (body, bound_needed) in [
        ("        env.checker.record_error(false)", false),
        ("        env.checker.record_error(true)", true),
        ("        emit other.checker.request(0)", false),
        ("        emit other.checker.request(1)", true),
    ] {
        let source = binding_flow(body).replace(
            "    function record_error()\n        sb.increment()\n    end function record_error",
            "    request : event<uint<8>>\n    on request(v)\n        record_error(v != 0)\n    end on\n    function record_error(enabled: bool)\n        if enabled\n            sb.increment()\n        end if\n    end function record_error",
        );
        let result = lower::lower_program(&merged(&source));
        if bound_needed {
            let path = if body.contains("emit") { "other.checker.sb" } else { "env.checker.sb" };
            assert!(result.expect_err(body).to_string().contains(path));
        } else {
            result.expect(body);
        }
    }
}

#[test]
fn check_and_sim_reject_before_emission() {
    let dir = std::env::temp_dir().join(format!("harc_ref_check_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let source = dir.join("unbound.harc");
    std::fs::write(
        &source,
        binding_flow("        env.checker.record_error()\n        env.checker.sb = ref sb"),
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_harc"))
        .arg("check")
        .arg(&source)
        .output()
        .unwrap();
    let log = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success()
            && log.contains("unbound component ref")
            && log.contains("env.checker.sb"),
        "{log}"
    );
    let const_bad = dir.join("const_write.harc");
    std::fs::write(
        &const_bad,
        include_str!("fixtures/const_ref_test.harc").replace(
            "board.increment()",
            "pair.first.view.count = 4",
        ),
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_harc"))
        .arg("check")
        .arg(&const_bad)
        .output()
        .unwrap();
    let log = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success() && log.contains("cannot write through a `const ref`"),
        "{log}"
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn handles_simulate_and_fail_closed() {
    let present = Command::new("verilator")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success());
    assert!(
        present || std::env::var_os("HARC_REQUIRE_VERILATOR").is_none(),
        "Verilator required"
    );
    if !present {
        return;
    }
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let dir = std::env::temp_dir().join(format!("harc_component_refs_{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp directory");
    for (name, src, expected) in [
        ("alias", SOURCE.to_owned(), None),
        ("split", SOURCE.to_owned(), None),
        ("const_ref", include_str!("fixtures/const_ref_test.harc").to_owned(), None),
        ("const_ref_split", include_str!("fixtures/const_ref_test.harc").to_owned(), None),
        (
            "unbound",
            SOURCE.replace("env.checker.sb = ref sb", "// intentionally unbound"),
            Some("unbound component ref"),
        ),
        (
            "runtime_guard",
            binding_flow("        on 1 cycles\n            env.checker.record_error()\n        end on\n        wait 2 cycles"),
            Some("HARC: unbound component ref:"),
        ),
        (
            "failure",
            SOURCE.replace("assert sb.count == 2", "assert sb.count == 0"),
            Some("method alias lost"),
        ),
    ] {
        let source = dir.join(format!("{name}.harc"));
        std::fs::write(&source, src).expect("write source");
        let output = Command::new(env!("CARGO_BIN_EXE_harc"))
            .args(["sim", "--codegen", "tbir"])
            .args(if name == "split" || name == "const_ref_split" {
                vec!["--cpp-split", "tests", "--cpp-split-layout", "common"]
            } else {
                vec![]
            })
            .arg("--sv")
            .arg(root.join("tests/dut/top_counter.sv"))
            .arg(&source)
            .args(["--top", "Top", "--outdir"])
            .arg(dir.join(name))
            .output()
            .expect("run harc");
        let log = format!(
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        match expected {
            None => assert!(output.status.success(), "{log}"),
            Some(message) => {
                assert!(!output.status.success(), "unexpected success: {log}");
                assert!(log.contains(message), "missing {message}: {log}");
            }
        }
    }
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn method_cannot_overwrite_handle_with_value() {
    let source = SOURCE.replace("emit ticker.incoming(1)", "sb = sb")
        .replace("other.checker.notify()", "env.checker.sb = ref sb\n        other.checker.sb = ref sb\n        other.checker.notify()");
    let file = merged(&source);
    let prog = lower::lower_program(&file).expect("method value assignment lowers");
    let error = tbir::emit(&prog, &file, &cpp_tb::EmitOpts::default()).unwrap_err();
    assert!(
        error.to_string().contains("assignment to a ref field"),
        "{error}"
    );
}

#[test]
fn testbench_ref_qualifiers_are_never_silently_discarded() {
    for qualifier in [
        "ref Board",
        "const ref Board",
        "ref Board default 0",
        "const ref Board default 0",
    ] {
        let source = format!(
            "scoreboard Board\n    count : uint<32>\nend scoreboard Board\ntestbench Tb\n    sb : {qualifier}\nend testbench Tb\nimpl Example for Tb\n    run\n    end run\nend impl Example\n"
        );
        let file = parse_source(&source).expect("parse testbench ref field");
        let error = lower::lower_program(&file)
            .expect_err("testbench refs must be rejected before desugaring");
        assert!(
            error
                .to_string()
                .contains("testbench ref field `sb` is not supported"),
            "{error}"
        );
    }
}

#[test]
fn data_scoreboard_ref_qualifiers_are_not_discarded() {
    for qualifier in [
        "ref uint<32>",
        "const ref uint<32>",
        "ref uint<32> default 0",
        "const ref uint<32> default 0",
    ] {
        let source = SOURCE.replace(
            "scoreboard DataBoard\n    count : uint<32>",
            &format!("scoreboard DataBoard\n    count : {qualifier}"),
        );
        let parsed = parse_source(&source).expect("parse scoreboard ref");
        let error = lower::lower_program(&parsed).expect_err("unsupported scoreboard ref");
        assert!(
            error
                .to_string()
                .contains("not supported in a data-only scoreboard"),
            "{error}"
        );
    }
}
