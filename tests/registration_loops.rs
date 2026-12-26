//! Persistent registrations must not accumulate across loop iterations (#936).
use harc::{codegen::merge, ir::lower, parser::parse_source};

fn lower_source(src: &str) -> Result<harc::ir::TbProgram, lower::LowerError> {
    let parsed = parse_source(src).expect("parses");
    let merged = merge::merge_for_sim(vec![parsed], None).expect("merges");
    lower::lower_program(&merged)
}

#[test]
fn registrations_in_loops_are_rejected() {
    for phase in ["run", "check"] {
        for (start, end) in [
            ("repeat 3", "end repeat"),
            ("while dut.rst == 1", "end while"),
            ("for i in 0 .. 3", "end for"),
            ("loop", "end loop"),
        ] {
            for statement in [
                "cover dut.rst == 1",
                "assert dut.a |-> dut.b",
                "on dut.rst == 1\nlog(info, \"fired\")\nend on",
                "on ev(x)\nlog(info, \"event\")\nend on",
            ] {
                let src = format!("test T\nlet dut : Top\n{phase}\nlet ev : event<uint<8>>\n{start}\nif dut.rst == 1\n{statement}\nend if\n{end}\nend {phase}\nend test T");
                let err = lower_source(&src).expect_err(&src);
                let msg = format!("{err:?}");
                assert!(msg.contains("inside a loop"), "{src}\n{msg}");
            }
        }
    }
}

#[test]
fn conditional_and_after_loop_registrations_remain_valid() {
    let src = "test T\nlet dut : Top\nrun\nrepeat 3\ndut.rst = 1\nend repeat\nif dut.rst == 1\ncover dut.rst == 1\nend if\ncover dut.rst == 0\nend run\nend test T";
    lower_source(src).expect("conditional registration and registration after a loop remain valid");
}

#[test]
fn registration_in_helper_inlined_into_loop_is_rejected() {
    let src = "function sample(d: Top)\ncover d.rst == 1\nend function sample\ntest T\nlet dut : Top\nrun\nrepeat 3\nsample(dut)\nend repeat\nend run\nend test T";
    let err = lower_source(src).expect_err("inlining must preserve enclosing loop context");
    assert!(format!("{err:?}").contains("inside a loop"));
}
