use harc::codegen::{cpp_tb, tbir};
use harc::parser::parse_source;

const SOURCE: &str = r#"
scoreboard Registers
    regs : Vec<uint<32>, 32>
    writes : uint<32> default 0
    pending : queue<uint<32>>
end scoreboard Registers

testbench Tb
    dut : Top
    a : Registers
    b : Registers
end testbench Tb

impl Check for Tb
    run
        for i in 0 .. 31
            a.regs[i] = i + 1
            b.regs[i] = 100 + i
        end for
        a.pending.push(42)
        let item : uint<32> = a.pending.pop()
        assert item == 42 else fail("queue value")
        assert b.pending.empty() else fail("queue isolation")
        a.writes = (a.writes + 1).resize<32>()
        for i in 0 .. 31
            assert a.regs[i] == i + 1 else fail("a lane")
            assert b.regs[i] == 100 + i else fail("b lane")
        end for
        assert a.writes == 1 else fail("scalar field")
        assert b.writes == 0 else fail("instance isolation")
    end run
end impl Check
"#;

// Edge shapes: a length-1 vector, elements wider than 64 bits, state that
// must survive a simulated cycle, and state written in `run` that `check`
// must still see.
const EDGE_SOURCE: &str = r#"
domain SysDomain
  freq_mhz: 100
end domain SysDomain

scoreboard SingleLane
    regs : Vec<uint<32>, 1>
    tag : uint<16> default 0
end scoreboard SingleLane

scoreboard WideLanes
    regs : Vec<uint<128>, 4>
    tag : uint<32> default 0
end scoreboard WideLanes

testbench Tb
    dut : Top
    one : SingleLane
    w : WideLanes
    x : WideLanes
end testbench Tb

impl Check for Tb
    clock clk = SysDomain

    run
        one.regs[0] = 0xdeadbeef
        one.tag = 7
        let bit : uint<128> = 1
        for i in 0 ..= 3
            w.regs[i] = ((bit << 100) + i).resize<128>()
            x.regs[i] = ((bit << 64) + (i + 1)).resize<128>()
        end for
        w.tag = 9
        wait 1 cycle
        assert one.regs[0] == 0xdeadbeef else fail("len-1 lane")
        assert one.tag == 7 else fail("len-1 scalar")
        for i in 0 ..= 3
            assert w.regs[i] == ((bit << 100) + i).resize<128>() else fail("w wide lane")
            assert x.regs[i] == ((bit << 64) + (i + 1)).resize<128>() else fail("x wide lane")
        end for
        // Pin lanes to constants too, so a fault shared by the shift/add
        // that both stored and compared the values above cannot cancel out.
        assert w.regs[0] == 0x10000000000000000000000000 else fail("w lane 0 constant")
        assert x.regs[3] == 0x10000000000000004 else fail("x lane 3 constant")
        assert w.tag == 9 else fail("w scalar")
        assert x.tag == 0 else fail("wide instance isolation")
    end run

    check
        assert one.regs[0] == 0xdeadbeef else fail("len-1 lane after run")
        let chk_bit : uint<128> = 1
        assert w.regs[3] == ((chk_bit << 100) + 3).resize<128>() else fail("w lane after run")
        assert x.regs[0] == ((chk_bit << 64) + 1).resize<128>() else fail("x lane after run")
        assert w.tag == 9 else fail("w scalar after run")
        assert x.tag == 0 else fail("x scalar after run")
    end check
end impl Check
"#;

#[test]
fn data_only_scoreboard_fixed_vectors_lower_as_instance_state() {
    for source in [SOURCE, EDGE_SOURCE] {
        let parsed = parse_source(source).unwrap();
        let program =
            harc::ir::lower::lower_program(&parsed).expect("fixed-vector scoreboard must lower");
        harc::ir::verify::verify_program(&program).unwrap();
        tbir::emit(&program, &parsed, &cpp_tb::EmitOpts::default()).unwrap();
    }
}

#[test]
fn scoreboard_vectors_execute_in_both_tbir_layouts() {
    simulate_in_both_layouts("basic", SOURCE);
}

#[test]
fn scoreboard_vector_edge_shapes_execute_in_both_tbir_layouts() {
    simulate_in_both_layouts("edge", EDGE_SOURCE);
}

fn simulate_in_both_layouts(name: &str, text: &str) {
    use std::process::Command;
    let present = Command::new("verilator")
        .arg("--version")
        .output()
        .is_ok_and(|out| out.status.success());
    assert!(
        present || std::env::var_os("HARC_REQUIRE_VERILATOR").is_none(),
        "Verilator required"
    );
    if !present {
        eprintln!("skipping: Verilator absent");
        return;
    }
    let dir = std::env::temp_dir().join(format!("harc-sb-vec-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let source = dir.join("scoreboard.harc");
    std::fs::write(&source, text).unwrap();
    for layout in ["self-contained", "common"] {
        let result = Command::new(env!("CARGO_BIN_EXE_harc"))
            .env("HARC_NO_LEARN", "1")
            .args([
                "sim",
                "--sv",
                "tests/dut/top_counter.sv",
                "--top",
                "Top",
                "--cpp-split",
                "tests",
                "--cpp-split-layout",
                layout,
                "--outdir",
            ])
            .arg(dir.join(layout))
            .arg(&source)
            .output()
            .unwrap();
        let log = format!(
            "{}{}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
        assert!(
            result.status.success() && log.contains("ALL TESTS PASSED"),
            "{name} {layout}: {log}"
        );
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn vector_routing_preserves_rejection_of_aggregate_defaults() {
    for field in [
        "q : queue<uint<8>> default 0",
        "v : Vec<uint<8>, 2> default 0",
    ] {
        let source =
            format!("scoreboard S\n regs : Vec<uint<32>, 32>\n {field}\nend scoreboard S\n");
        let parsed = parse_source(&source).unwrap();
        assert!(
            harc::ir::lower::lower_program(&parsed).is_err(),
            "must not discard {field}"
        );
    }
}

#[test]
fn vector_routing_does_not_enable_events_or_nested_boards() {
    for field in ["ev : event<uint<8>>", "child : Child"] {
        let source = format!("scoreboard Child\n count : uint<8> default 0\nend scoreboard Child\nscoreboard S\n regs : Vec<uint<32>, 32>\n {field}\nend scoreboard S\n");
        let parsed = parse_source(&source).unwrap();
        assert!(
            harc::ir::lower::lower_program(&parsed).is_err(),
            "unexpectedly accepted {field}"
        );
    }
}
