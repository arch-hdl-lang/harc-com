//! Owned components can refer back to their owner without owning it.
use harc::codegen::{cpp_tb, merge, tbir};
use harc::ir::{lower, verify};
use harc::parser::parse_source;
use std::process::Command;

const SOURCE: &str = r#"
agent Leaf
    private secret : uint<8> default 3
    branch : ref Branch
    incoming : event<uint<8>>
    seen : uint<8>
    on incoming(v)
        seen = seen +% 1
    end on
    function read_other() -> uint<8>
        return branch.leaf.secret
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
    run
        let nested : Branch
        nested.leaf.set_secret(7)
        choice.leaf.branch = ref choice
        original.branch = ref choice
        choice.leaf.set_secret(9)
        assert original.read_other() == 9 else fail("alias lost")
        assert choice.leaf.read_other() == 9 else fail("back reference lost")
        emit choice.leaf.incoming(1)
        wait 1 cycle
        assert choice.leaf.seen == 1 else fail("duplicate or missing owned handler")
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
    assert!(cpp.contains("Branch* branch = nullptr"));
    assert!(cpp.contains("nested.leaf._last_in_cycle = 0"));
    assert!(!cpp.contains("nested.leaf.branch._last_in_cycle"));
}

#[test]
fn owned_cycles_are_rejected() {
    let file = merged(&SOURCE.replace("branch : ref Branch", "branch : Branch"));
    let error = lower::lower_program(&file).expect_err("by-value cycle");
    assert!(
        error.to_string().contains("by-value component cycle"),
        "{error}"
    );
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
