//! Owned components can refer back to their owner without owning it.
use harc::codegen::{cpp_tb, merge, tbir};
use harc::ir::{lower, verify};
use harc::parser::parse_source;
use std::process::Command;

const SOURCE: &str = r#"
agent Leaf
    private secret : uint<8> default 3
    owner : ref Branch
    incoming : event<uint<8>>
    seen : uint<8>
    on incoming(v)
        seen = seen +% 1
        if v > 0
            emit owner.leaf.incoming(0)
        end if
    end on
    function read_other() -> uint<8>
        return owner.leaf.secret
    end function read_other
    function set_secret(v: uint<8>)
        secret = v
    end function set_secret
end agent Leaf
agent Branch
    leaf : Leaf
end agent Branch
test Example
    let dut : Top
    let original : Leaf
    let choice : Branch
    on 1 cycles
        emit choice.leaf.incoming(1)
    end on
    run
        let nested : Branch
        nested.leaf.set_secret(7)
        choice.leaf.owner = ref choice
        original.owner = ref choice
        choice.leaf.set_secret(9)
        assert original.read_other() == 9 else fail("alias lost")
        assert choice.leaf.read_other() == 9 else fail("back reference lost")
        wait until choice.leaf.seen != 0 timeout 4 cycles
        assert choice.leaf.seen == 2 else fail("duplicate or missing owned handler")
    end run
end test Example
"#;

fn merged(src: &str) -> harc::ast::SourceFile {
    merge::merge_for_sim(vec![parse_source(src).expect("parse")], None).expect("merge")
}

#[test]
fn reference_cycle_lowers_and_emits() {
    let file = merged(SOURCE);
    let prog = lower::lower_program(&file).expect("lower");
    verify::verify_program(&prog).expect("verify");
    let cpp = tbir::emit(&prog, &file, &cpp_tb::EmitOpts::default()).expect("emit");
    assert!(cpp.contains("struct Branch;"));
    assert!(cpp.contains("Branch* owner = nullptr"));
    assert!(cpp.contains("nested.leaf._last_in_cycle = 0"));
    assert!(!cpp.contains("nested.leaf.owner._last_in_cycle"));
}

#[test]
fn owned_cycles_are_rejected() {
    let file = merged(&SOURCE.replace("owner : ref Branch", "owner : Branch"));
    let error = lower::lower_program(&file).expect_err("by-value cycle");
    assert!(
        error.to_string().contains("by-value component cycle"),
        "{error}"
    );
}

#[test]
fn callback_through_a_reference_checks_the_targets_event_fanout() {
    let source = r#"
agent Leaf
    owner : ref Pipeline
    pulse : out event<uint<8>>
    on 1 cycles
        emit owner.source.pulse(1)
    end on
end agent Leaf
transactor Sink
    when active
        hookable consume(value: uint<8>)
            wait 1 cycle
            log(info, "value=${value}")
        end consume
    end when
end transactor Sink
env Pipeline
    source : Leaf
    sink : Sink
    connect
        source.pulse -> sink.consume
    end connect
end env Pipeline
test Example
    let dut : Top
    let pipeline : Pipeline active
    run
        pipeline.source.owner = ref pipeline
        wait 2 cycles
    end run
end test Example
"#;
    let passive = merged(&source.replace("Pipeline active", "Pipeline passive"));
    lower::lower_program(&passive).expect("a passive target has no waiting subscriber");
    let error = lower::lower_program(&merged(source))
        .expect_err("a periodic callback must reject a waiting subscriber through a ref")
        .to_string();
    assert!(error.contains("periodic handler"), "{error}");
    assert!(error.contains("may advance simulation time"), "{error}");
    assert!(error.contains(" -> comp_method_"), "{error}");
}

#[test]
fn callbacks_through_refs_use_the_fields_bound_targets() {
    let source = r#"
agent Leaf
    owner : ref Branch
    pulse : out event<uint<8>>
end agent Leaf
agent Branch
    source : Leaf
end agent Branch
test Example
    let dut : Top
    let left : Branch
    let right : Branch
    on 1 cycles
        emit left.source.owner.source.pulse(1)
    end on
    run
        left.source.owner = ref left
        on right.source.pulse(v)
            wait 1 cycle
            log(info, "value=${v}")
        end on
        wait 2 cycles
    end run
end test Example
"#;
    lower::lower_program(&merged(source)).expect("the ref cannot reach the waiting sibling");

    for binding in [
        "left.source.owner = ref right",
        "left.source.owner = ref left
        left.source.owner = ref right",
        "right.source.owner = ref right
        left.source.owner = ref right.source.owner",
        "right.source.owner = ref right
        left.source = right.source",
    ] {
        let source = source.replace("left.source.owner = ref left", binding);
        let error = lower::lower_program(&merged(&source))
            .expect_err("a reference that can reach a waiting sibling must be rejected")
            .to_string();
        assert!(
            error.contains("may advance simulation time"),
            "{binding}: {error}"
        );
        assert!(
            error.contains("Example_on_event_run_"),
            "{binding}: {error}"
        );
    }
}

#[test]
fn reference_cycle_simulates_in_both_layouts() {
    let present = Command::new("verilator")
        .arg("--version")
        .output()
        .is_ok_and(|output| output.status.success());
    assert!(
        present || std::env::var_os("HARC_REQUIRE_VERILATOR").is_none(),
        "Verilator required"
    );
    if !present {
        return;
    }
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let dir = std::env::temp_dir().join(format!("harc_ref_cycles_{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp directory");
    let source = dir.join("cycle.harc");
    std::fs::write(&source, SOURCE).expect("write source");
    for (name, common, mt) in [
        ("standalone", false, false),
        ("self_contained", false, false),
        ("common", true, false),
        ("standalone_mt", false, true),
        ("common_mt", true, true),
    ] {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_harc"));
        cmd.args(["sim", "--codegen", "tbir"]);
        if mt {
            cmd.arg("--mt");
        }
        cmd.arg("--sv")
            .arg(root.join("tests/dut/top_counter.sv"))
            .arg(&source)
            .args(["--top", "Top", "--outdir"])
            .arg(dir.join(name));
        if common {
            cmd.args(["--cpp-split", "tests", "--cpp-split-layout", "common"]);
        } else if name == "self_contained" {
            cmd.args([
                "--cpp-split",
                "tests",
                "--cpp-split-layout",
                "self-contained",
            ]);
        }
        let output = cmd.output().expect("run simulation");
        assert!(
            output.status.success(),
            "{name}:\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let _ = std::fs::remove_dir_all(dir);
}
