//! Persistent solver assertions must not retain values captured by earlier calls.
use std::{fs, process::Command};

#[test]
fn changing_inputs_soft_scopes_and_unique_recycling_replay() {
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
    let dir = std::env::temp_dir().join(format!("harc_persistent_solver_{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let source = dir.join("changing.harc");
    fs::write(
        &source,
        r#"
transaction Packet
    a : uint<8> with [range(0, 15)]
    b : uint<8> with [range(0, 15)]
    keep a + b == 15
end transaction Packet
struct Bound
    value : uint<8>
end struct Bound
transaction Pinned
    !mode : uint<8>
    value : uint<8>
    keep value == mode
end transaction Pinned
transaction Tiny
    value : uint<2> with [unique within test]
end transaction Tiny
transaction Items
    values : list<uint<8>>
    keep values.len() <= 3
    keep for value in values
        value == 2
    end for
end transaction Items
transaction DynamicItems
    values : list<uint<8>>
    first : uint<8>
    keep values.len() >= 1
    keep values.len() <= 3
    keep first == values[0]
end transaction DynamicItems
transaction Guarded
    !mode : uint<8>
    value : uint<8>
    keep !(mode == 0) || value == 3
    keep !(mode == 1) || value == 9
end transaction Guarded
test Persistent
    let dut : Top
    run
        let seen : uint<8> = 0
        for i in 0 ..= 15
            let limit : uint<8> = (i % 8).trunc<8>()
            let bound : Bound
            bound.value = limit
            let p : Packet
            randomize(p) with
                p.a <= bound.value
                soft p.a == limit weight 10
                soft p.a == 15 weight 1
            end randomize
            assert p.a == limit
            assert p.a + p.b == 15
            let pinned : Pinned
            pinned.mode = limit
            randomize(pinned)
            assert pinned.mode == limit
            assert pinned.value == limit
            let n : uint<8> = (i % 3 + 1).trunc<8>()
            let items : Items
            randomize(items) with items.values.len() == n end randomize
            assert items.values.len() == n
            let dynamic : DynamicItems
            randomize(dynamic) with
                dynamic.values.len() == n
                for element in dynamic.values
                    element == limit
                end for
            end randomize
            assert dynamic.first == limit
            let guarded : Guarded
            guarded.mode = (i % 2).trunc<8>()
            randomize(guarded)
            assert (guarded.mode == 0 && guarded.value == 3) || (guarded.mode == 1 && guarded.value == 9)
            if i % 4 == 0
                seen = 0
            end if
            let tiny : Tiny
            randomize(tiny)
            let one : uint<8> = 1
            let mask : uint<8> = one << tiny.value
            assert (seen & mask) == 0
            seen = seen | mask
            if i % 4 == 3
                assert seen == 15
            end if
            log(info, "SAMPLE a=${p.a} pinned=${pinned.value} n=${n} unique=${tiny.value}")
        end for
        wait 1 cycle
    end run
end test Persistent
"#,
    )
    .unwrap();
    let mut baseline = None;
    for (i, extra) in [
        vec![],
        vec!["--cpp-split", "tests", "--cpp-split-layout", "common"],
        vec!["--mt"],
        vec![
            "--mt",
            "--cpp-split",
            "tests",
            "--cpp-split-layout",
            "common",
        ],
    ]
    .iter()
    .enumerate()
    {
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
                "--outdir",
            ])
            .arg(dir.join(format!("build-{i}")))
            .args(extra)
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
            "layout {i}: {log}"
        );
        let draws: Vec<_> = log
            .lines()
            .filter_map(|l| l.split_once("SAMPLE ").map(|(_, s)| s.to_owned()))
            .collect();
        assert_eq!(draws.len(), 16, "{log}");
        if let Some(expected) = &baseline {
            assert_eq!(&draws, expected, "layout {i}");
        } else {
            baseline = Some(draws);
        }
    }
    fs::remove_dir_all(dir).unwrap();
}
