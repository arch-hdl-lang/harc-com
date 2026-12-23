use harc::parser::{parse_source, parse_source_with_warnings};
use std::{fs, process::Command};

fn source(body: &str) -> String {
    format!("testbench Tb\n dut : Top\nend testbench Tb\nimpl T for Tb\n run\n{body}\n end run\nend impl T\n")
}

#[test]
fn spellings_roundtrip_and_only_bare_warns() {
    let src =
        source("for i in 0 ..< 5\nend for\nfor j in 0 ..= 4\nend for\nfor k in 0 .. 4\nend for");
    let (ast, warnings) = parse_source_with_warnings(&src).unwrap();
    assert_eq!(warnings.len(), 1);
    let span = warnings[0];
    assert_eq!(&src[span.start as usize..span.end as usize], "..");
    let printed = harc::pretty::print(&ast);
    assert!(printed.contains("0 ..< 5") && printed.contains("0 ..= 4"));
    assert_eq!(
        harc::pretty::print(&parse_source(&printed).unwrap()),
        printed
    );
    for expr in ["a[0 ..< 3]", "a[0 ..= 3]", "[0 ..< 3]", "[0 ..= 3]"] {
        assert!(parse_source(&source(&format!("let x = {expr}"))).is_err());
    }
}

#[test]
fn bare_range_warning_can_be_suppressed() {
    let path = std::env::temp_dir().join(format!("harc_range_warning_{}.harc", std::process::id()));
    fs::write(&path, source("for i in 0 .. 4\nend for")).unwrap();
    for allow in [false, true] {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_harc"));
        cmd.arg("check").arg(&path);
        if allow {
            cmd.arg("--allow-bare-ranges");
        }
        let out = cmd.output().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&out.stderr).contains("warning[bare-range]"),
            !allow
        );
    }
    fs::remove_file(path).unwrap();
}

#[test]
fn numeric_range_boundaries_in_both_backends() {
    if Command::new("verilator").arg("--version").output().is_err() {
        assert!(
            std::env::var_os("HARC_SKIP_VERILATOR").is_some(),
            "install Verilator or set HARC_SKIP_VERILATOR"
        );
        return;
    }
    let dir = std::env::temp_dir().join(format!("harc_ranges_{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let mut body = String::new();
    for (n, (range, expected)) in [
        ("(0 - 1) ..< 1", 2),
        ("-2 ..< 2", 4),
        ("-2 ..= 2", 5),
        ("9223372036854775807 ..= 9223372036854775807", 1),
        ("0 ..< 5", 5),
        ("0 ..= 4", 5),
        ("0 .. 4", 5),
        ("0 ..< 0", 0),
        ("0 ..= 0", 1),
        ("5 ..< 3", 0),
        ("5 ..= 3", 0),
        ("18446744073709551615 ..= 18446744073709551615", 1),
        ("18446744073709551614 ..< 18446744073709551615", 1),
    ]
    .iter()
    .enumerate()
    {
        body += &format!("let n{n} : uint<64> = 0\nfor i in {range}\n n{n} = (n{n} + 1).trunc<64>()\n assert n{n} <= 6 else fail(\"nontermination\")\n continue\nend for\nassert n{n} == {expected} else fail(\"count\")\n");
    }
    body += "let bound : uint<64> = 3\nlet n : uint<64> = 0\nfor i in 0 ..< bound\n bound = 0\n n = (n + 1).trunc<64>()\nend for\nassert n == 3 else fail(\"bound snapshot\")\nfor i in 0 ..= 5\n n = (n + 1).trunc<64>()\n break\nend for\nassert n == 4 else fail(\"break\")\n";
    body += "bound = 3\nn = 0\nfor i in 0 ..= bound\n bound = 0\n n = (n + 1).trunc<64>()\nend for\nassert n == 4 else fail(\"inclusive bound snapshot\")\nn = 0\nfor i in 0 ..< 2\n for j in 0 ..= 1\n  n = (n + 1).trunc<64>()\n end for\nend for\nassert n == 4 else fail(\"nested ranges\")\n";
    for op in ["..<", "..="] {
        for upper in ["2", "(true ? 2 : 3)"] {
            body += &format!("n = 0\nfor i in 0 {op} {upper}\n n = (n + 1).trunc<64>()\n i = 18446744073709551615\n if n > 2\n  break\n end if\n continue\nend for\nassert n == 1 else fail(\"counter mutation\")\n");
        }
    }
    body += "let limit : uint<64> = 3\nn = 0\nfor limit in 0 ..< limit\n n = (n + 1).trunc<64>()\nend for\nassert n == 3 else fail(\"outer bound scope\")\n";
    let tb = dir.join("ranges.harc");
    fs::write(&tb, source(&body)).unwrap();
    for backend in ["v1", "tbir"] {
        let out = Command::new(env!("CARGO_BIN_EXE_harc"))
            .args(["--allow-bare-ranges", "sim"])
            .arg(&tb)
            .arg("--sv")
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/dut/top_counter.sv"
            ))
            .args(["--top", "Top", "--codegen", backend, "--outdir"])
            .arg(dir.join(backend))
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
