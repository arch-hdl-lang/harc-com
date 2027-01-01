use harc::parser::parse_source;
use std::{fs, process::Command};

const SOURCE: &str = r#"
const MIN : sint<64> = -9223372036854775808
const SMAX : sint<64> = 9223372036854775807
const UMAX : uint<64> = 0xFFFFFFFFFFFFFFFF
scoreboard Sink
    hookable sample(s: sint<64>, u: uint<64>, lo: sint<64>, hi: sint<64>)
    end sample
end scoreboard Sink
covergroup Cov @(sink.sample(s, u, lo, hi) post)
    signed_cp : cover s
        bins
            half = [-1 ..< 5]
            incl = [-1 ..= 4]
            empty = [0 ..< 0]
            equal = [0 ..= 0]
            reversed = [5 ..< 0]
            reversed_incl = [5 ..= 0]
            below_zero = [..< 0]
            through_zero = [..= 0]
            nonnegative = [0 ..<]
            all = [..=]
            min = [MIN ..= MIN]
            min_empty = [MIN ..< MIN]
            max = [SMAX ..= SMAX]
            below_max = [..< SMAX]
            runtime = [lo ..< hi]
            runtime_incl = [lo ..= hi]
            nested = {[-1 ..< 0], {[4 ..= 5], MIN}}
        end bins
    unsigned_cp : cover u
        bins
            half = [0 ..< 5]
            incl = [0 ..= 4]
            legacy = [0 .. 4]
            max_empty = [UMAX ..< UMAX]
            max = [UMAX ..= UMAX]
            top = [UMAX - 1 ..< UMAX]
            below_zero = [..< 0]
            all = [..<]
        end bins
    // WIDE_POINTS
end covergroup Cov
testbench Tb
    dut : Top
    sink : Sink
    cov : Cov
end testbench Tb
impl Test for Tb
    run
        sink.sample(-1, 0, -1, 5)
        sink.sample(0, 4, 0, 4)
        sink.sample(4, 5, 4, 4)
        sink.sample(5, UMAX, 6, 5)
        sink.sample(MIN, (UMAX - 1).trunc<64>(), MIN, MIN)
        sink.sample(SMAX, UMAX, SMAX, SMAX)
        wait 1 cycle
    end run
    check
        // CHECKS
    end check
end impl Test
"#;

fn source(wide: bool) -> String {
    let mut src = SOURCE.to_string();
    let mut checks = String::new();
    for (point, bins) in [
        (
            "signed_cp",
            vec![
                ("half", 3),
                ("incl", 3),
                ("empty", 0),
                ("equal", 1),
                ("reversed", 0),
                ("reversed_incl", 0),
                ("below_zero", 2),
                ("through_zero", 3),
                ("nonnegative", 4),
                ("all", 6),
                ("min", 1),
                ("min_empty", 0),
                ("max", 1),
                ("below_max", 5),
                ("runtime", 2),
                ("runtime_incl", 5),
                ("nested", 4),
            ],
        ),
        (
            "unsigned_cp",
            vec![
                ("half", 2),
                ("incl", 2),
                ("legacy", 2),
                ("max_empty", 0),
                ("max", 2),
                ("top", 1),
                ("below_zero", 0),
                ("all", 6),
            ],
        ),
    ] {
        for (bin, count) in bins {
            checks +=
                &format!("assert cov.{point}.{bin} == {count} else fail(\"{point}.{bin}\")\n");
        }
    }
    if wide {
        let mut points = String::new();
        for width in [128, 256] {
            points += &format!("wide{width} : cover s.sext<{width}>()\n bins\n half = [-1 ..< 5]\n empty = [MIN ..< MIN]\n runtime = [lo.sext<{width}>() ..< hi.sext<{width}>()]\n end bins\n");
            points += &format!("unsigned_wide{width} : cover u.zext<{width}>()\n bins\n below_max = [..< UMAX]\n max = [UMAX ..= UMAX]\n end bins\n");
            checks += &format!("assert cov.unsigned_wide{width}.below_max == 4 else fail(\"wide unsigned less\")\nassert cov.unsigned_wide{width}.max == 2 else fail(\"wide unsigned max\")\n");
            checks += &format!("assert cov.wide{width}.half == 3 else fail(\"wide half\")\nassert cov.wide{width}.empty == 0 else fail(\"wide empty\")\nassert cov.wide{width}.runtime == 2 else fail(\"wide runtime\")\n");
        }
        src = src.replace("// WIDE_POINTS", &points);
    }
    src.replace("// CHECKS", &checks)
}

#[test]
fn explicit_bin_spelling_roundtrips_and_stays_out_of_slices() {
    let input = source(true);
    let parsed = parse_source(&input).unwrap();
    let printed = harc::pretty::print(&parsed);
    assert!(printed.contains("..<") && printed.contains("..="));
    assert_eq!(
        harc::pretty::print(&parse_source(&printed).unwrap()),
        printed
    );
    for bad in ["u[0 ..< 5]", "u[0 ..= 4]", "[0 ..< 2 ..= 4]"] {
        let input = SOURCE.replace("[0 ..< 5]", bad);
        assert!(parse_source(&input).is_err(), "accepted {bad}");
    }
}

#[test]
fn explicit_bin_boundaries_and_hits_in_both_backends() {
    let available = Command::new("verilator")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success());
    assert!(
        available || std::env::var_os("HARC_REQUIRE_VERILATOR").is_none(),
        "Verilator required"
    );
    if !available {
        return;
    }
    let dir = std::env::temp_dir().join(format!("harc_explicit_bins_{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("Top.sv"),
        "module Top(input logic clk); endmodule\n",
    )
    .unwrap();
    for backend in ["v1", "tbir"] {
        let src = dir.join(format!("bins_{backend}.harc"));
        fs::write(&src, source(backend == "tbir")).unwrap();
        let out = Command::new(env!("CARGO_BIN_EXE_harc"))
            .args(["sim", "--codegen", backend, "--sv"])
            .arg(dir.join("Top.sv"))
            .arg(&src)
            .args(["--top", "Top", "--jobs", "2", "--outdir"])
            .arg(dir.join(backend))
            .env("HARC_NO_LEARN", "1")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{backend}: {}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn native_rejects_wide_hook_targets_and_bounds() {
    let dir =
        std::env::temp_dir().join(format!("harc_explicit_bins_reject_{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("Top.sv"),
        "module Top(input logic clk); endmodule\n",
    )
    .unwrap();
    for (target, bound, diagnostic) in [("wide", "1", "targets"), ("small", "wide", "bounds")] {
        let src = format!("scoreboard Sink\n hookable sample(wide: uint<128>, small: uint<64>)\n end sample\nend scoreboard Sink\ncovergroup Cov @(sink.sample(wide, small) post)\n cp : cover {target}\n bins\n b = [..< {bound}]\n end bins\nend covergroup Cov\ntestbench Tb\n dut : Top\n sink : Sink\n cov : Cov\nend testbench Tb\nimpl T for Tb\n run\n sink.sample((1 as uint<128>) << 127, 0)\n wait 1 cycle\n end run\nend impl T\n");
        let file = dir.join(format!("{diagnostic}.harc"));
        fs::write(&file, src).unwrap();
        let out = Command::new(env!("CARGO_BIN_EXE_harc"))
            .args(["sim", "--emit-only", "--codegen", "v1", "--sv"])
            .arg(dir.join("Top.sv"))
            .arg(file)
            .args(["--top", "Top", "--outdir"])
            .arg(dir.join(diagnostic))
            .env("HARC_NO_LEARN", "1")
            .output()
            .unwrap();
        assert!(!out.status.success());
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains(&format!(
                "explicit coverage-bin {diagnostic} wider than 64 bits require --codegen tbir"
            )),
            "{stderr}"
        );
    }
    fs::remove_dir_all(dir).unwrap();
}
