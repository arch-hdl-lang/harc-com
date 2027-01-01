use harc::codegen::{cpp_tb, merge, tbir};
use harc::ir::{lower, verify};
use harc::parser::parse_source;

#[test]
fn range_only_preference_batch_preserves_the_incremental_fallback() {
    // Four sites cover wide and signed independent ranges, persistent
    // uniqueness, and a runtime constraint that overrides a preference.
    let parsed = parse_source(include_str!("fixtures/randomize_range_boundary_test.harc")).unwrap();
    let merged = merge::merge_for_sim(vec![parsed], None).unwrap();
    let program = lower::lower_program(&merged).unwrap();
    verify::verify_program(&program).unwrap();
    let ir_cpp = tbir::emit(&program, &merged, &cpp_tb::EmitOpts::default()).unwrap();
    let compatibility_cpp = cpp_tb::emit(&merged).unwrap();
    for cpp in [ir_cpp, compatibility_cpp] {
        let sites: Vec<_> = cpp
            .split("auto _harc_rt_generated_solver =")
            .skip(1)
            .collect();
        assert_eq!(sites.len(), 4);
        for (index, site) in sites.iter().enumerate() {
            assert_eq!(
                site.contains("harc_z3_assert_preferences("),
                index < 2,
                "incorrect range-only eligibility at site {index}"
            );
            assert!(site.contains("harc_z3_incremental_preferences("));
            if index < 2 {
                let eligibility = site.find("if ((static_cast<decltype(_pref_").unwrap();
                let coverage = site.find("harc_auto_cov_finish_selection(").unwrap();
                let assert = site.find("harc_z3_assert_preferences(").unwrap();
                let retry = site
                    .find("if (_r != z3::sat) { _s.pop(); _s.push(); }")
                    .unwrap();
                let incremental = site.find("harc_z3_incremental_preferences(").unwrap();
                assert!(coverage < eligibility && eligibility < assert);
                assert!(assert < retry && retry < incremental);
            }
        }
    }
}

#[test]
fn singleton_range_replays_when_coverage_prefers_an_out_of_range_value() {
    use std::{fs, process::Command};

    if !Command::new("verilator")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
    {
        assert!(std::env::var_os("HARC_REQUIRE_VERILATOR").is_none());
        return;
    }

    let directory =
        std::env::temp_dir().join(format!("harc_range_singleton_{}", std::process::id()));
    fs::create_dir(&directory).unwrap();
    let source = directory.join("singleton.harc");
    fs::write(
        &source,
        r#"
transaction Singleton
    flag : uint<1> with [range(1, 1)]
end transaction Singleton
test SingletonReplay
    let dut : Top
    run
        for i in 0 ..< 8
            let t : Singleton
            randomize(t)
            assert t.flag == 1 else fail("range violated")
        end for
        wait 1 cycle
    end run
end test SingletonReplay
"#,
    )
    .unwrap();
    let mut outputs = Vec::new();
    for i in 0..2 {
        let trace = directory.join(format!("trace-{i}.jsonl"));
        let coverage = directory.join(format!("coverage-{i}.jsonl"));
        let run = Command::new(env!("CARGO_BIN_EXE_harc"))
            .args([
                "sim",
                "--sv",
                "tests/dut/top_counter.sv",
                "--top",
                "Top",
                "--seed",
                "7",
                "--outdir",
            ])
            .arg(directory.join("build"))
            .arg(&source)
            .env("HARC_NO_LEARN", "1")
            .env("HARC_TRACE", &trace)
            .env("HARC_COVERAGE_JSONL", &coverage)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&run.stdout);
        assert!(
            run.status.success() && stdout.contains("ALL TESTS PASSED"),
            "{stdout}\n{}",
            String::from_utf8_lossy(&run.stderr)
        );
        let trace = fs::read_to_string(trace).unwrap();
        assert_eq!(trace.matches("\"type\":\"randomize\"").count(), 8);
        let coverage = fs::read_to_string(coverage).unwrap();
        let bins: Vec<serde_json::Value> = coverage
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        for (label, hit) in [("Singleton.flag=0", false), ("Singleton.flag=1", true)] {
            assert!(
                bins.iter()
                    .any(|bin| bin["label"] == label && bin["hit"] == hit),
                "expected {label} with hit={hit}: {coverage}"
            );
        }
        outputs.push((trace, coverage));
    }
    assert_eq!(outputs[0], outputs[1]);
    fs::remove_dir_all(directory).unwrap();
}
