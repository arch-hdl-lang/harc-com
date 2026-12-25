//! Dynamic waiting handlers keep overlapping instances and survive slot growth (#936).
use std::{fs, process::Command};

#[test]
fn waiting_handlers_overlap_and_complete_in_both_layouts() {
    let present = Command::new("verilator")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success());
    assert!(
        present || std::env::var_os("HARC_REQUIRE_VERILATOR").is_none(),
        "Verilator required"
    );
    if !present {
        eprintln!("skipping: Verilator unavailable");
        return;
    }
    let dir = std::env::temp_dir().join(format!("harc_handler_lifetime_{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let sv = dir.join("dut.sv");
    fs::write(
        &sv,
        "module Top(input logic clk, aux, rst, en, input logic [31:0] started, completed); endmodule\n",
    )
    .unwrap();
    let source = dir.join("handler.harc");
    fs::write(
        &source,
        r#"test HandlerLifetime
    let dut : Top
    clock clk = 10ns
    clock aux = 4ns
    run
        dut.started = 0
        dut.completed = 0
        dut.rst = 1
        dut.en = 0
        on dut.rst == 1 level
            dut.started = (dut.started + 1) as uint<32>
            wait 3 cycles
            dut.completed = (dut.completed + 1) as uint<32>
        end on
        wait 1 cycle
        for i in 0 ..< 300
            wait 1 cycle on aux
        end for
        assert dut.started > dut.completed
        dut.rst = 0
        wait 10 cycles
        assert dut.started > 100
        assert dut.started == dut.completed
    end run
end test HandlerLifetime
"#,
    )
    .unwrap();
    for common in [false, true] {
        let outdir = dir.join(if common { "common" } else { "mono" });
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_harc"));
        cmd.env("HARC_NO_LEARN", "1")
            .arg("sim")
            .arg(&source)
            .arg("--sv")
            .arg(&sv)
            .args(["--top", "Top", "--outdir"])
            .arg(outdir);
        if common {
            cmd.args(["--cpp-split", "tests", "--cpp-split-layout", "common"]);
        }
        let out = cmd.output().unwrap();
        let log = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            out.status.success() && log.contains("ALL TESTS PASSED"),
            "common={common}: {log}"
        );
    }
    fs::remove_dir_all(dir).unwrap();
}
