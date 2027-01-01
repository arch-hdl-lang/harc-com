//! Compare declared HARC probe widths with Verilator's elaborated widths.
//!
//! Bind input connections evaluate $bits in each DUT specialization. The
//! resulting cell pins in the JSON tree retain the constants for each
//! specialization, even when the bound module itself is shared.
use crate::{write_if_changed, IntoDiagnostic, Path, PathBuf, Result};
use harc::ast::Probe;
use serde_json::Value;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::fs;
use std::process::Command;

const INSTANCE: &str = "__harc_width_checks";

fn parse_const(value: &Value) -> Option<u32> {
    if value.get("type")?.as_str()? != "CONST" {
        return None;
    }
    let text = value.get("name")?.as_str()?;
    let (_, literal) = text.split_once('\'')?;
    let literal = literal.strip_prefix('s').unwrap_or(literal);
    let (radix, digits) = literal.split_at_checked(1)?;
    let radix = match radix {
        "h" => 16,
        "d" => 10,
        "b" => 2,
        "o" => 8,
        _ => return None,
    };
    u32::from_str_radix(&digits.replace('_', ""), radix).ok()
}

fn check_tree(tree: &Value, dut: &str, binder: &str, probes: &[Probe]) -> Result<()> {
    let modules = tree
        .get("modulesp")
        .and_then(Value::as_array)
        .ok_or_else(|| miette::miette!("probe width check: missing Verilator modules"))?;
    let module_names: HashMap<_, _> = modules
        .iter()
        .filter_map(|module| Some((module.get("addr")?.as_str()?, module.get("name")?.as_str()?)))
        .collect();
    let mut count = 0;
    for module in modules {
        if module.get("origName").and_then(Value::as_str) != Some(dut) {
            continue;
        }
        count += 1;
        let module_name = module.get("name").and_then(Value::as_str).unwrap_or(dut);
        let statements = module
            .get("stmtsp")
            .and_then(Value::as_array)
            .ok_or_else(|| {
                miette::miette!("probe width check: missing statements for {module_name}")
            })?;
        let cells: Vec<_> = statements
            .iter()
            .filter(|stmt| {
                stmt.get("type").and_then(Value::as_str) == Some("CELL")
                    && stmt.get("name").and_then(Value::as_str) == Some(INSTANCE)
                    && stmt
                        .get("modp")
                        .and_then(Value::as_str)
                        .and_then(|addr| module_names.get(addr).copied())
                        == Some(binder)
            })
            .collect();
        if cells.len() != 1 {
            miette::bail!(
                "probe width check: expected one {binder} cell in {module_name}, found {}",
                cells.len()
            );
        }
        let pins = cells[0]
            .get("pinsp")
            .and_then(Value::as_array)
            .ok_or_else(|| miette::miette!("probe width check: missing pins in {module_name}"))?;
        for (i, probe) in probes.iter().enumerate() {
            let pin_name = format!("width_{i}");
            let matches: Vec<_> = pins
                .iter()
                .filter(|pin| {
                    pin.get("type").and_then(Value::as_str) == Some("PIN")
                        && pin.get("name").and_then(Value::as_str) == Some(&pin_name)
                })
                .collect();
            let observed = if matches.len() == 1 {
                matches[0]
                    .get("exprp")
                    .and_then(Value::as_array)
                    .filter(|expr| expr.len() == 1)
                    .and_then(|expr| parse_const(&expr[0]))
            } else {
                None
            }
            .ok_or_else(|| {
                miette::miette!(
                    "probe width check: missing or nonconstant width for {} at {} in {module_name}",
                    probe.name.name,
                    probe.path
                )
            })?;
            let declared =
                harc::codegen::sv_stub::probe_width_bits(&probe.ty).ok_or_else(|| {
                    miette::miette!("invalid declared probe width for {}", probe.name.name)
                })?;
            if observed != declared {
                miette::bail!(
                    "probe width mismatch: {} at {} in {module_name}: declared {declared} bits, elaborated SV target {observed} bits",
                    probe.name.name, probe.path
                );
            }
        }
    }
    if count == 0 {
        miette::bail!("probe width check: DUT module {dut} missing from Verilator metadata");
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn check(
    top: &str,
    sv: &[PathBuf],
    vlt: &[PathBuf],
    outdir: &Path,
    params: &[String],
    extra_args: &[String],
    cosim: bool,
    dut: &str,
    probes: &[Probe],
) -> Result<()> {
    let binder = format!("__harc_width_check_{dut}");
    let mut source = String::new();
    writeln!(source, "module {binder} (").unwrap();
    for i in 0..probes.len() {
        let comma = if i + 1 == probes.len() { "" } else { "," };
        writeln!(source, "    input wire [31:0] width_{i}{comma}").unwrap();
    }
    writeln!(source, "); endmodule").unwrap();
    writeln!(source, "bind {dut} {binder} {INSTANCE} (").unwrap();
    for (i, probe) in probes.iter().enumerate() {
        let comma = if i + 1 == probes.len() { "" } else { "," };
        writeln!(source, "    .width_{i}($bits({})){comma}", probe.path).unwrap();
    }
    writeln!(source, ");").unwrap();
    let source_path = outdir.join("harc_probe_width_check.sv");
    write_if_changed(&source_path, source.as_bytes())?;
    let meta_dir = outdir.join("probe_width_metadata");
    fs::create_dir_all(&meta_dir).into_diagnostic()?;
    let tree_path = meta_dir.join("widths.json");
    let meta_path = meta_dir.join("widths.meta.json");
    // A failed or incomplete invocation must never reuse an old tree.
    fs::write(&tree_path, []).into_diagnostic()?;
    let mut command = Command::new("verilator");
    command.args([
        "-Wno-fatal",
        "-Wno-WIDTH",
        "-Wno-BLKANDNBLK",
        "-Wno-UNOPTFLAT",
    ]);
    if !cosim {
        command.arg("--no-timing");
    } else {
        command.arg("--timing");
    }
    command.args(["--top-module", top]);
    command.args(extra_args);
    for param in params {
        command.arg(format!("-G{param}"));
    }
    command.arg("--json-only");
    command
        .arg("--Mdir")
        .arg(&meta_dir)
        .arg("--json-only-output")
        .arg(&tree_path)
        .arg("--json-only-meta-output")
        .arg(&meta_path);
    command.args(vlt).args(sv).arg(&source_path);
    let output = command.output().into_diagnostic()?;
    if !output.status.success() {
        miette::bail!(
            "Verilator probe width elaboration failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let bytes = fs::read(&tree_path).into_diagnostic()?;
    let tree: Value = serde_json::from_slice(&bytes)
        .map_err(|error| miette::miette!("invalid Verilator probe width metadata: {error}"))?;
    check_tree(&tree, dut, &binder, probes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn probes() -> Vec<Probe> {
        let source = "testbench Tb\nend testbench Tb\nimpl T for Tb\n    let dut : Top\n        probe sample : uint<8> at ctr.sig\n    end let dut\n    run\n    end run\nend impl T\n";
        let parsed = harc::parser::parse_source(source).unwrap();
        harc::codegen::probe_catalog::dut_probes(&parsed)
            .unwrap()
            .unwrap()
            .1
    }

    #[test]
    fn metadata_rejects_missing_and_nonconstant_values() {
        let probes = probes();
        let tree = json!({"modulesp": [
            {"name": "Top", "origName": "Top", "addr": "(A)", "stmtsp": [
                {"type": "CELL", "name": INSTANCE, "modp": "(B)", "pinsp": [
                    {"type": "PIN", "name": "width_0", "exprp": [{"type": "VARREF", "name": "x"}]}
                ]}
            ]},
            {"name": "Binder", "addr": "(B)"}
        ]});
        assert!(check_tree(&tree, "Top", "Binder", &probes).is_err());
        let mut valid = tree.clone();
        valid["modulesp"][0]["stmtsp"][0]["pinsp"][0]["exprp"][0] =
            json!({"type": "CONST", "name": "32'h8"});
        assert!(check_tree(&valid, "Top", "Binder", &probes).is_ok());
        let mut duplicate_pin = valid.clone();
        let pin = duplicate_pin["modulesp"][0]["stmtsp"][0]["pinsp"][0].clone();
        duplicate_pin["modulesp"][0]["stmtsp"][0]["pinsp"]
            .as_array_mut()
            .unwrap()
            .push(pin);
        assert!(check_tree(&duplicate_pin, "Top", "Binder", &probes).is_err());
        let mut duplicate_cell = valid.clone();
        let cell = duplicate_cell["modulesp"][0]["stmtsp"][0].clone();
        duplicate_cell["modulesp"][0]["stmtsp"]
            .as_array_mut()
            .unwrap()
            .push(cell);
        assert!(check_tree(&duplicate_cell, "Top", "Binder", &probes).is_err());
        assert!(check_tree(&valid, "Missing", "Binder", &probes).is_err());

        assert!(check_tree(&json!({"modulesp": []}), "Top", "Binder", &probes).is_err());
        assert!(parse_const(&json!({"type": "CONST", "name": "32'"})).is_none());
    }

    #[test]
    fn checks_all_specialized_dut_cells() {
        let present = Command::new("verilator")
            .arg("--version")
            .output()
            .map(|out| out.status.success())
            .unwrap_or(false);
        assert!(present || std::env::var_os("HARC_REQUIRE_VERILATOR").is_none());
        if !present {
            return;
        }
        let dir = std::env::temp_dir().join(format!("harc_probe_metadata_{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let dut = dir.join("dut.sv");
        fs::write(&dut, "module Child #(parameter W=8); logic [W-1:0] sig; endmodule\nmodule Top #(parameter W=8); Child #(.W(W)) ctr(); endmodule\nmodule Harness; Top #(.W(8)) a(); Top #(.W(12)) b(); endmodule\n").unwrap();
        let error = check(
            "Harness",
            &[dut],
            &[],
            &dir,
            &[],
            &[],
            false,
            "Top",
            &probes(),
        )
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("declared 8 bits, elaborated SV target 12 bits"),
            "{error}"
        );
        fs::remove_dir_all(dir).unwrap();
    }
}
