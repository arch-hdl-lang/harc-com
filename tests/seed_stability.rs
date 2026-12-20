//! Issue #946: replay streams across edits to the same named source file.
use std::{fs, process::Command};

#[test]
fn source_edits_preserve_test_and_component_streams() {
    if !Command::new("verilator")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
    {
        assert!(
            std::env::var_os("HARC_REQUIRE_VERILATOR").is_none(),
            "Verilator required"
        );
        return;
    }
    let dir = std::env::temp_dir().join(format!("harc_seed_edits_{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let source = dir.join("stable.harc");
    let original = r#"
transaction Free
    value : uint<32>
end transaction Free
transaction Packet
    a : uint<8> with [range(0, 15)]
    b : uint<8> with [range(0, 15)]
    keep a + b == 15
end transaction Packet
agent Draws
    hookable draw()
        let p : Packet
        randomize(p)
        log(info, "SAMPLE component a=${p.a} b=${p.b}")
        randomize(p)
        log(info, "SAMPLE second a=${p.a} b=${p.b}")
        let f : Free
        randomize(f)
        log(info, "SAMPLE free value=${f.value}")
    end draw
end agent Draws
test Stable
    let dut : Top
    let draws : Draws
    run
        for i in 0 .. 19
            let p : Packet
            randomize(p)
            log(info, "SAMPLE test a=${p.a} b=${p.b}")
            draws.draw()
        end for
        wait 1 cycle
    end run
end test Stable
"#;
    let edits = [
        original.to_string(),
        format!("// unrelated leading comment\n\n{original}"),
        original.replace(
            "        let p : Packet",
            "        log(info, \"extra logging\")\n        let p : Packet",
        ),
        format!(
            "transaction Unrelated\n    value : uint<8>\nend transaction Unrelated\n{original}"
        ),
    ];
    let mut edits = edits.to_vec();
    edits.push(original.replacen("agent Draws", "agent Draws\n    hookable unused()\n        let p : Packet\n        randomize(p)\n    end unused", 1));
    let mut baseline = None;
    for (i, text) in edits.iter().enumerate() {
        fs::write(&source, text).unwrap();
        let result = Command::new(env!("CARGO_BIN_EXE_harc"))
            .env("HARC_NO_LEARN", "1")
            .args([
                "sim",
                "--sv",
                "tests/dut/top_counter.sv",
                "--top",
                "Top",
                "--seed",
                "7",
                "--rebuild",
                "--outdir",
            ])
            .arg(dir.join(format!("build-{i}")))
            .arg(&source)
            .output()
            .unwrap();
        let log = format!(
            "{}\n{}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
        assert!(
            result.status.success() && log.contains("ALL TESTS PASSED"),
            "edit {i}: {log}"
        );
        let draws: Vec<String> = log
            .lines()
            .filter_map(|line| {
                line.split_once("SAMPLE ")
                    .map(|(_, sample)| sample.to_owned())
            })
            .collect();
        assert_eq!(draws.len(), 80, "{log}");
        if let Some(expected) = &baseline {
            assert_eq!(&draws, expected, "edit {i} changed draws");
        } else {
            baseline = Some(draws);
        }
    }
    fs::remove_dir_all(dir).unwrap();
}
