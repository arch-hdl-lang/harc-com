use harc::{component_copies, parser::parse_source_named};

fn parse(name: &str, source: &str) -> harc::ast::SourceFile {
    parse_source_named(name, source).unwrap_or_else(|e| panic!("{name}: {e}"))
}

#[test]
fn detects_owned_state_at_value_sites_and_respects_scopes_and_refs() {
    let types = parse(
        "types.harc",
        r#"
scoreboard Board
    count : uint<8> default 0
end scoreboard Board
agent Wrapper
    board : Board
end agent Wrapper
agent Handle
    board : ref Board
end agent Handle
agent Plain
    value : uint<8> default 0
end agent Plain
agent Checked
    hookable check_it()
        if true
            assert true
        end if
    end check_it
end agent Checked
covergroup Cov
    cp : cover 1
end covergroup Cov
agent Covered
    cov : Cov
end agent Covered
"#,
    );
    let uses = parse(
        "uses.harc",
        r#"
agent Owner
    a : Wrapper
    b : Wrapper
    board : Board
    handle : Handle
    plain : Plain
    checked : Checked
    covered : Covered
    hookable consume(first: uint<8>, second: Wrapper)
        a = second
    end consume
    hookable work(board: uint<8>)
        a = b
        a = copy(b)
        consume(second = b, first = board)
        consume(second = copy(b), first = board)
        let local : Wrapper = b
        let acknowledged : Wrapper = copy(b)
        let scalar : uint<8> = board
        plain = plain
        handle = handle
        checked = checked
        covered = covered
    end work
end agent Owner
"#,
    );
    let warnings = component_copies::warnings(&[types, uses.clone()]);
    let source = &uses.sources[0].text;
    let lines: Vec<_> = warnings
        .iter()
        .map(|w| {
            assert_eq!(w.source, uses.item_source(0));
            let pos = w.span.start_usize();
            let line = source[..pos].bytes().filter(|b| *b == b'\n').count() + 1;
            (line, w.component.as_str(), w.reason.as_str())
        })
        .collect();
    assert_eq!(
        lines.iter().map(|x| x.1).collect::<Vec<_>>(),
        ["Wrapper", "Wrapper", "Wrapper", "Wrapper", "Checked", "Covered"]
    );
    assert!(lines[0].2.contains("Wrapper.board -> Board: scoreboard"));
    assert!(lines[4].2.contains("assertion"));
    assert!(lines[5].2.contains("covergroup"));
    assert!(lines.windows(2).all(|w| w[0].0 < w[1].0));
}

#[test]
fn user_defined_copy_does_not_acknowledge_a_value_transfer() {
    let source = parse(
        "shadow.harc",
        r#"
scoreboard Board
end scoreboard Board
function copy(b: Board) -> Board
    return b
end function copy
agent Owner
    a : Board
    b : Board
    hookable work()
        a = copy(b)
    end work
end agent Owner
"#,
    );
    let warnings = component_copies::warnings(&[source]);
    // The function's argument, return and assignment are all value sites.
    assert_eq!(warnings.len(), 3, "{warnings:?}");
}

#[test]
fn intrinsic_round_trips_and_normalizes_only_at_value_sites() {
    let source = parse(
        "copy.harc",
        r#"
scoreboard Board
end scoreboard Board
agent Owner
    a : Board
    b : Board
    hookable work()
        a = copy(b)
    end work
end agent Owner
"#,
    );
    let pretty = harc::pretty::print(&source);
    assert!(pretty.contains("copy(b)"), "{pretty}");
    let reparsed = parse("pretty.harc", &pretty);
    assert!(component_copies::warnings(&[reparsed]).is_empty());
    let mut files = [source];
    assert!(component_copies::analyze(&mut files, true).is_empty());
    let normalized = harc::pretty::print(&files[0]);
    assert!(!normalized.contains("copy(b)"), "{normalized}");
    assert!(normalized.contains("a = b"), "{normalized}");
}

#[test]
fn cli_check_warns_without_failing_and_preserves_file_location() {
    let dir = std::env::temp_dir().join(format!("harc-copy-check-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let types = dir.join("types.harc");
    let uses = dir.join("uses.harc");
    std::fs::write(&types, "scoreboard Board\nend scoreboard Board\n").unwrap();
    std::fs::write(&uses, "agent Owner\n    a : Board\n    b : Board\n    hookable work()\n        a = b\n        b = copy(a)\n    end work\nend agent Owner\n").unwrap();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_harc"))
        .arg("check")
        .arg(&types)
        .arg(&uses)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert_eq!(
        stderr.matches("warning: implicit value copy").count(),
        1,
        "{stderr}"
    );
    assert!(stderr.contains("uses.harc:5:"), "{stderr}");
    assert!(
        stderr.contains("copy(...)") && stderr.contains("ref"),
        "{stderr}"
    );
    std::fs::remove_dir_all(dir).unwrap();
}

const COPY_RUNTIME: &str = r#"
domain SysDomain
  freq_mhz: 100
end domain SysDomain

agent CopyCell
    value : uint<8> default 7

    hookable set(v: uint<8>)
        value = v
        assert value == v else fail("bad")
    end set
end agent CopyCell

agent CopyOwner
    primary : CopyCell
    snapshot : CopyCell

    hookable observe(cell: CopyCell) -> uint<8>
        return cell.value
    end observe

    hookable load(input_state: CopyCell)
        snapshot = copy(input_state)
    end load

    hookable clone()
        snapshot = copy(primary)
    end clone

    hookable shadow(primary: CopyCell, input_state: CopyCell)
        primary = copy(input_state)
    end shadow

    hookable capture_primary()
        load(copy(primary))
    end capture_primary

end agent CopyOwner

test ComponentSubcopyValueTest
    let dut : Top
    let source : CopyCell
    let owner : CopyOwner
    clock clk = SysDomain

    run
        dut.rst = 1
        dut.en = 0
        wait 1 cycle

        source.set(41)
        owner.primary = copy(source)
        source.set(99)
        assert owner.primary.value == 41
            else fail("test-scope copy aliased source: ${owner.primary.value}")

        owner.capture_primary()
        owner.primary.set(55)
        assert owner.snapshot.value == 41
            else fail("parameter copy aliased source: ${owner.snapshot.value}")

        owner.clone()
        owner.primary.set(12)
        assert owner.snapshot.value == 55
            else fail("self copy aliased source: ${owner.snapshot.value}")

        log(info, "observed=${owner.observe(copy(owner.primary)):02x}")
        for i in 0 .. owner.observe(copy(owner.primary))
            assert i <= 12 else fail("bad range bound")
        end for
        log(info, "ALL TESTS PASSED - component subcopy values are independent")
    end run
end test ComponentSubcopyValueTest

"#;

#[test]
fn explicit_copy_preserves_independent_values_on_both_backends() {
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
    let dir = std::env::temp_dir().join(format!("harc-copy-runtime-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let source = dir.join("copy.harc");
    std::fs::write(&source, COPY_RUNTIME).unwrap();
    assert!(component_copies::warnings(&[parse("copy.harc", COPY_RUNTIME)]).is_empty());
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
            .arg(&source)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{backend}: {stdout}\n{stderr}");
        assert!(
            stdout.contains("ALL TESTS PASSED") || stderr.contains("ALL TESTS PASSED"),
            "{backend}: {stdout}\n{stderr}"
        );
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn extension_warnings_resolve_base_test_scope_across_files() {
    let base = parse(
        "base.harc",
        r#"
scoreboard Board
    count : uint<8>
end scoreboard Board
test Base
    let a : Board
    let b : Board
end test Base
"#,
    );
    let extension = parse(
        "extension.harc",
        r#"
extend Base
    let sentinel : uint<8>
    a = b
    a = copy(b)
end extend Base
"#,
    );
    let warnings = component_copies::warnings(&[base, extension.clone()]);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert_eq!(warnings[0].source, extension.item_source(0));
    assert_eq!(warnings[0].component, "Board");
}

#[test]
fn component_field_named_copy_is_not_erased_as_intrinsic() {
    let mut file = parse(
        "field.harc",
        r#"
scoreboard Board
end scoreboard Board
agent Owner
    copy : uint<8>
    a : Board
    b : Board
    function run_it()
        a = copy(b)
    end function run_it
end agent Owner
"#,
    );
    let before = format!("{file:?}");
    component_copies::analyze(std::slice::from_mut(&mut file), true);
    assert_eq!(
        format!("{file:?}"),
        before,
        "must retain invalid field call for semantic checking"
    );
}

#[test]
fn handler_payload_shadows_component_fields() {
    let source = parse(
        "handler.harc",
        r#"
scoreboard Board
end scoreboard Board
agent Owner
    payload : Board
    snapshot : Board
    incoming : event<uint<8>>
    on incoming(payload)
        snapshot = payload
    end on
end agent Owner
"#,
    );
    assert!(component_copies::warnings(&[source]).is_empty());
}

#[test]
fn interpolation_and_range_copies_warn_at_original_arguments() {
    let decorated = COPY_RUNTIME.replace("observed=${", "λ\\n observed=${");
    let implicit = decorated.replace(
        "owner.observe(copy(owner.primary))",
        "owner.observe(owner.primary)",
    );
    let file = parse("captures.harc", &implicit);
    let warnings = component_copies::warnings(&[file]);
    assert_eq!(warnings.len(), 2, "{warnings:?}");
    for warning in warnings {
        assert_eq!(
            &implicit[warning.span.start_usize()..warning.span.end_usize()],
            "owner.primary"
        );
    }
    let mut file = parse("captures.harc", &decorated);
    assert!(component_copies::analyze(std::slice::from_mut(&mut file), true).is_empty());
    let rendered = harc::pretty::print(&file);
    assert!(
        rendered.contains("λ\\n observed="),
        "literal text must be preserved: {rendered}"
    );
    assert!(
        rendered.contains("${owner.observe(owner.primary):02x}"),
        "{rendered}"
    );
}
