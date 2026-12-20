//! Exercise the declared probe contract against Verilator elaboration.
use std::{fs, path::Path, process::Command};

fn available() -> bool {
    let present = Command::new("verilator")
        .arg("--version")
        .output()
        .map(|out| out.status.success())
        .unwrap_or(false);
    assert!(
        present || std::env::var_os("HARC_REQUIRE_VERILATOR").is_none(),
        "HARC_REQUIRE_VERILATOR is set but verilator is unavailable"
    );
    present
}

fn write_test(path: &Path, force: bool, width: u32, target: &str) {
    let kind = if force { "force " } else { "" };
    fs::write(path, format!(
        "testbench Tb\nend testbench Tb\nimpl T for Tb\n    let dut : Top\n        probe {kind}sample : uint<{width}> at {target}\n    end let dut\n    run\n        wait 1 cycle\n    end run\nend impl T\n"
    )).unwrap();
}

fn run(dir: &Path, top: &str, width: u32) -> (bool, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_harc"))
        .arg("sim")
        .arg("--sv")
        .arg(dir.join("dut.sv"))
        .arg(dir.join("test.harc"))
        .args(["--top", top, "--outdir"])
        .arg(dir.join("build"))
        .args(["--param", &format!("W={width}")])
        .arg(format!("--verilator-arg=-I{}", dir.display()))
        .arg("--verilator-arg=-Wno-WIDTH")
        .arg("--verilator-arg=-f")
        .arg(format!("--verilator-arg={}", dir.join("flags.f").display()))
        .output()
        .unwrap();
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn declared_width_matches_each_elaborated_target() {
    if !available() {
        return;
    }
    let dir = std::env::temp_dir().join(format!("harc_probe_width_{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("child.sv"),
        "module Child #(parameter W=8); logic [W-1:0] sig = '0; endmodule\n",
    )
    .unwrap();
    fs::write(dir.join("dut.sv"),
        "`include \"child.sv\"\nmodule Top #(parameter W=8)(input logic clk); logic [W-1:0] sig = '0; Child #(.W(W)) ctr(); endmodule\n").unwrap();
    fs::write(
        dir.join("waiver.vlt"),
        "`verilator_config\nlint_off -rule WIDTH -file \"*\"\n",
    )
    .unwrap();
    fs::write(
        dir.join("flags.f"),
        format!("{}\n", dir.join("waiver.vlt").display()),
    )
    .unwrap();
    let test = dir.join("test.harc");
    for target in ["sig", "ctr.sig", "ctr.sig[3:0]", "ctr.sig[0]"] {
        for force in [false, true] {
            for (declared, param) in [(1, 8), (8, 8), (8, 12), (16, 12)] {
                let observed = match target {
                    "ctr.sig[3:0]" => 4,
                    "ctr.sig[0]" => 1,
                    _ => param,
                };
                write_test(&test, force, declared, target);
                let (ok, err) = run(&dir, "Top", param);
                let normalized = err
                    .replace('│', "")
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ");
                if declared == observed {
                    assert!(ok, "{target} force={force}: {err}");
                } else {
                    assert!(
                        !ok && err.contains("probe width mismatch")
                            && normalized.contains(&format!(
                                "declared {declared} bits, elaborated SV target {observed} bits"
                            )),
                        "{target} force={force}: {err}"
                    );
                }
            }
        }
    }
    fs::remove_dir_all(dir).unwrap();
}
