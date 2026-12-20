//! Probe width checks must survive the warning settings used by `harc sim`.
use harc::{
    codegen::{probe_catalog, sv_stub},
    parser::parse_source,
};
use std::{fs, process::Command};

#[test]
fn probe_width_is_checked_during_elaboration() {
    let present = Command::new("verilator")
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    assert!(
        present || std::env::var_os("HARC_REQUIRE_VERILATOR").is_none(),
        "HARC_REQUIRE_VERILATOR is set but verilator is unavailable"
    );
    if !present {
        eprintln!("Skipping: verilator is unavailable");
        return;
    }
    let dir = std::env::temp_dir().join(format!("harc_probe_width_{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let dut = dir.join("dut.sv");
    let stub = dir.join("stub.sv");
    let wrapper = dir.join("wrapper.sv");
    // The width is determined by elaboration.
    fs::write(&dut, "module Counter #(parameter W = 8); logic [W-1:0] sig = '0; endmodule\nmodule Top #(parameter W = 8); logic [W-1:0] sig = '0; Counter #(.W(W)) ctr(); endmodule\n").unwrap();
    for target in ["sig", "ctr.sig"] {
        for width in [1, 8, 12] {
            for force in [false, true] {
                for declared in [1, 4, 8, 12, 16] {
                    let kind = if force { "force " } else { "" };
                    let source = format!("testbench Tb\nend testbench Tb\nimpl T for Tb\n    let dut : Top\n        probe {kind}sample : uint<{declared}> at {target}\n    end let dut\n    run\n    end run\nend impl T\n");
                    let parsed = parse_source(&source).unwrap();
                    let (_, probes) = probe_catalog::dut_probes(&parsed).unwrap().unwrap();
                    fs::write(&stub, sv_stub::emit_stub("Top", &probes).unwrap()).unwrap();
                    fs::write(&wrapper, format!(
                        "/* verilator lint_off WIDTH */\n`include \"{}\"\n/* verilator lint_on WIDTH */\n`include \"{}\"\n",
                        dut.display(), stub.display())).unwrap();
                    let out = Command::new("verilator")
                        .args([
                            "--lint-only",
                            "-Wno-fatal",
                            "-Werror-WIDTH",
                            "--top-module",
                            "Top",
                        ])
                        .arg(format!("-GW={width}"))
                        .arg(&wrapper)
                        .output()
                        .unwrap();
                    let stderr = String::from_utf8_lossy(&out.stderr);
                    assert_eq!(
                        out.status.success(),
                        declared == width,
                        "force={force} declared={declared}: {stderr}"
                    );
                    if declared != width {
                        assert!(
                            stderr.contains("Error-WIDTH")
                                && stderr.contains("sample")
                                && stderr.contains(&format!("Top.{target}")),
                            "{stderr}"
                        );
                    }
                }
            }
        }
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn harc_sim_enforces_probe_width_with_dut_warnings_disabled() {
    let present = Command::new("verilator")
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    assert!(
        present || std::env::var_os("HARC_REQUIRE_VERILATOR").is_none(),
        "HARC_REQUIRE_VERILATOR is set but verilator is unavailable"
    );
    if !present {
        return;
    }
    let dir = std::env::temp_dir().join(format!("harc_probe_cli_{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("child.sv"), "module Child; logic [7:0] sig = '0; logic [2:0] unrelated; assign unrelated = sig; endmodule\n").unwrap();
    fs::write(
        dir.join("dut.sv"),
        "`include \"child.sv\"\nmodule Top(input logic clk); Child ctr(); endmodule\n",
    )
    .unwrap();
    fs::write(
        dir.join("extra.sv"),
        "module Extra; logic [2:0] x; logic [7:0] y; assign x = y; endmodule\n",
    )
    .unwrap();
    let test = dir.join("test.harc");
    for declared in [4, 8, 16] {
        fs::write(&test, format!("testbench Tb\nend testbench Tb\nimpl T for Tb\n    let dut : Top\n        probe sample : uint<{declared}> at ctr.sig\n    end let dut\n    run\n        wait 1 cycle\n    end run\nend impl T\n")).unwrap();
        let out = Command::new(env!("CARGO_BIN_EXE_harc"))
            .arg("sim")
            .arg("--sv")
            .arg(dir.join("dut.sv"))
            .arg("--sv")
            .arg(dir.join("extra.sv"))
            .arg(&test)
            .args(["--top", "Top", "--outdir"])
            .arg(dir.join("build"))
            .arg(format!("--verilator-arg=-I{}", dir.display()))
            .arg("--verilator-arg=-Wno-WIDTH")
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(
            out.status.success(),
            declared == 8,
            "declared={declared}: {stderr}"
        );
        if declared != 8 {
            assert!(
                stderr.contains("Error-WIDTH") && stderr.contains("Top.ctr.sig"),
                "{stderr}"
            );
        }
    }
    let vlt = dir.join("waiver.vlt");
    fs::write(
        &vlt,
        "`verilator_config\nlint_off -rule WIDTH -file \"*\"\n",
    )
    .unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_harc"))
        .arg("sim")
        .arg("--sv")
        .arg(dir.join("dut.sv"))
        .arg(&test)
        .args(["--top", "Top", "--outdir"])
        .arg(dir.join("build"))
        .arg("--vlt")
        .arg(&vlt)
        .arg(format!("--verilator-arg=-I{}", dir.display()))
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success() && stderr.contains("possibly suppressing VLT"),
        "{stderr}"
    );
    fs::remove_dir_all(dir).unwrap();
}
