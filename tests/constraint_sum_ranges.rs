use harc::parser::parse_source;
use std::{fs, process::Command};

const PROGRAM: &str = r#"transaction P
    items : list<uint<8>>
    bare : uint<16>
    half : uint<16>
    inclusive : uint<16>
    singleton : uint<16>
    empty_sum : uint<16>
    reversed_sum : uint<16>
    through_max : uint<16>
    full : uint<16>
end transaction P

test T
    let dut : Top
    run
        let p : P
        randomize(p) with
            p.items.len() == 4
            p.items[0] == 1
            p.items[1] == 2
            p.items[2] == 4
            p.items[3] == 8
            p.bare == sum(p.items[1..3])
            p.half == sum(p.items[1..<3])
            p.inclusive == sum(p.items[1..=3])
            p.singleton == sum(p.items[0..=0])
            p.empty_sum == sum(p.items[0..<0])
            p.reversed_sum == sum(p.items[3..=1])
            p.through_max == sum(p.items[2..=0xffffffffffffffff])
            p.full == sum(p.items[0..<p.items.len()])
        end randomize
        assert p.bare == 14
        assert p.half == 6
        assert p.inclusive == 14
        assert p.singleton == 1
        assert p.empty_sum == 0
        assert p.reversed_sum == 0
        assert p.through_max == 12
        assert p.full == 15

        randomize(p) with
            p.items.len() <= 4
            p.items.len() == 0
            p.full == sum(p.items[0..<p.items.len()])
        end randomize
        assert p.full == 0
        randomize(p) with
            p.items.len() <= 4
            p.empty_sum == 0
            p.items.len() == p.empty_sum
            p.items[0] == 9
            p.inclusive == sum(p.items[0..=0])
        end randomize
        assert p.inclusive == 0
    end run
end test T
"#;

#[test]
fn range_spelling_and_warning_survive_formatting() {
    let (_, loops, sums) =
        harc::parser::parse_source_with_range_diagnostics("sum", PROGRAM).unwrap();
    assert!(loops.is_empty());
    assert_eq!(sums.len(), 1);
    assert_eq!(sums[0].start as usize, PROGRAM.find("1..3").unwrap() + 1);
    assert_eq!(sums[0].end - sums[0].start, 2);
    for (op, count) in [("..", 1), ("..<", 0)] {
        let legacy = PROGRAM.replace("p.items[1..3]", &format!("p.items[[1{op}3]]"));
        let (_, _, spans) =
            harc::parser::parse_source_with_range_diagnostics("legacy", &legacy).unwrap();
        assert_eq!(spans.len(), count);
    }
    let printed = harc::pretty::print(&parse_source(PROGRAM).unwrap());
    for expr in [
        "sum(p.items[1..3])",
        "sum(p.items[1..<3])",
        "sum(p.items[1..=3])",
    ] {
        assert!(printed.contains(expr), "{printed}");
    }
    assert_eq!(
        harc::pretty::print(&parse_source(&printed).unwrap()),
        printed
    );
    assert!(parse_source(
        &PROGRAM.replace("assert p.full == 15", "assert sum(p.items[1..<3]) == 6")
    )
    .is_err());
}

#[test]
fn declared_sum_relation_keeps_its_scalar_argument() {
    let source = "relation sum(x: uint<8>) = x > 0\ntransaction P\n    n : uint<8>\n    keep sum(n)\nend transaction P";
    let file = parse_source(source).unwrap();
    let diagnostics = harc::semantic::check(&[file]);
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
}

#[test]
fn sums_and_migration_diagnostic_on_both_backends() {
    let dir = std::env::temp_dir().join(format!("harc_sum_ranges_{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let file = dir.join("sum.harc");
    fs::write(&file, PROGRAM).unwrap();
    let dut = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/predicate_equality_solver.sv");
    for backend in ["v1", "tbir"] {
        let output = Command::new(env!("CARGO_BIN_EXE_harc"))
            .arg("sim")
            .arg(&file)
            .arg("--sv")
            .arg(&dut)
            .args([
                "--top",
                "Top",
                "--codegen",
                backend,
                "--jobs",
                "2",
                "--outdir",
            ])
            .arg(dir.join(backend))
            .env("HARC_NO_LEARN", "1")
            .output()
            .unwrap();
        let log = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            output.status.success() && log.contains("ALL TESTS PASSED"),
            "{backend}: {log}"
        );
        assert!(
            log.contains("Use `..=` for the current inclusive sum or `..<` for the previous half-open sum"),
            "{log}"
        );
    }
    let output = Command::new(env!("CARGO_BIN_EXE_harc"))
        .arg("check")
        .arg(&file)
        .arg("--allow-bare-ranges")
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(!String::from_utf8_lossy(&output.stderr).contains("warning[bare-range]"));
    fs::remove_dir_all(dir).unwrap();
}
