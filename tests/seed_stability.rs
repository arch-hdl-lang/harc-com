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
transaction Complex
    !mode : uint<8>
    when mode == 0
        selector : uint<1> with [range(1, 1)]
        when selector == 1
            left : uint<8> default 12 with [range(2, 2)]
        end when
    end when
    when mode == 1
        right : uint<8> default 13 with [range(3, 3)]
    end when
    items : list<uint<8>>
    first : uint<8>
    keep items.len() >= 1
    keep items.len() <= 3
    keep first == items[0]
    keep for item in items
        item <= 3
    end for
end transaction Complex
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
            let c : Complex
            c.mode = (i % 2).trunc<8>()
            let n : uint<8> = (i % 3 + 1).trunc<8>()
            randomize(c) with c.items.len() == n end randomize
            assert (c.mode == 0 && c.selector == 1 && c.left == 2 && c.right == 13) || (c.mode == 1 && c.selector == 0 && c.left == 12 && c.right == 3)
            log(info, "SAMPLE complex mode=${c.mode} selector=${c.selector} left=${c.left} right=${c.right} first=${c.first}")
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
    // Check identities directly: a solver may coincidentally return the same
    // model for different seeds, masking span-dependent fallback identities.
    let mut baseline_ids: Option<Vec<std::collections::BTreeSet<String>>> = None;
    let mut baseline = None;
    for (i, text) in edits.iter().enumerate() {
        // The compatibility emitter does not recover test-body scalar captures.
        // Use a literal only for this cross-renderer identity assertion.
        let identity_source = text.replace("c.items.len() == n", "c.items.len() == 3");
        let parsed = harc::parser::parse_source(&identity_source).unwrap();
        let program = harc::ir::lower::lower_program(&parsed).unwrap();
        let outputs = [
            harc::codegen::cpp_tb::emit(&parsed).unwrap(),
            harc::codegen::tbir::emit(&program, &parsed, &Default::default()).unwrap(),
        ];
        let ids: Vec<std::collections::BTreeSet<String>> = outputs
            .iter()
            .map(|cpp| {
                cpp.lines()
                    .filter(|line| line.contains("HarcRuntimeCallSite "))
                    .filter_map(|line| line.split_once(" = ").map(|(_, value)| value.to_string()))
                    .collect()
            })
            .collect();
        assert!(
            ids.iter().all(|set| set.len() >= 4),
            "missing fallback sites"
        );
        if let Some(expected) = &baseline_ids {
            for (renderer, (before, after)) in std::iter::zip(expected, &ids).enumerate() {
                assert!(
                    before.is_subset(after),
                    "edit {i}, renderer {renderer} changed seed IDs"
                );
            }
        } else {
            baseline_ids = Some(ids);
        }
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
        assert_eq!(draws.len(), 100, "{log}");
        if let Some(expected) = &baseline {
            assert_eq!(&draws, expected, "edit {i} changed draws");
        } else {
            baseline = Some(draws);
        }
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn scoped_component_aspect_variants_preserve_component_seed_ids() {
    let source = r#"
transaction Sample
    value : uint<16>
end transaction Sample
package P
    agent Draws
        hookable draw()
            let s : Sample
            randomize(s)
            log(info, "SAMPLE value=${s.value}")
        end draw
    end agent Draws
end package P
package First
    extend P.Draws
        function marker()
        end function marker
    end extend P.Draws
end package First
test Stable
    apply First
    let dut : Top
    let draws : P.Draws
    run
        draws.marker()
        draws.draw()
    end run
end test Stable
"#;
    let other = r#"
package Other
    extend P.Draws
        function other_marker()
        end function other_marker
    end extend P.Draws
end package Other
test Aardvark
    apply Other
    let dut : Top
    let draws : P.Draws
    run
        draws.other_marker()
    end run
end test Aardvark
"#;
    let original = v1_site_ids(&[source], None);
    assert_eq!(original.len(), 1);
    assert_eq!(original, v1_site_ids(&[source, other], None));
    assert_eq!(original, v1_site_ids(&[source, other], Some("Stable")));
}

fn v1_site_ids(inputs: &[&str], pick: Option<&str>) -> std::collections::BTreeSet<String> {
    let files = inputs
        .iter()
        .enumerate()
        .map(|(i, input)| {
            harc::parser::parse_source_named(format!("seed-{i}.harc"), input).unwrap()
        })
        .collect();
    let mut merged = harc::codegen::merge::merge_for_sim(files, pick).unwrap();
    if let Some(name) = pick {
        merged = harc::codegen::merge::filter_tests_for_codegen(&merged, name).unwrap();
    }
    let cpp = harc::codegen::cpp_tb::emit(&merged).unwrap();
    cpp.lines()
        .filter(|line| line.contains("HarcRuntimeCallSite ") && line.contains("_call_site = "))
        .map(|line| line.split_once(" = ").unwrap().1.to_owned())
        .collect::<std::collections::BTreeSet<_>>()
}

#[test]
fn prepending_an_unrelated_aspect_preserves_scoped_hook_seed_ids() {
    let source = r#"
transaction Sample
    value : uint<16>
end transaction Sample
package P
    agent Draws
        hookable draw()
        end draw
        hookable unrelated()
        end unrelated
    end agent Draws
end package P
package First
    extend P.Draws
        on P.Draws.draw pre
            let sample : Sample
            blocking randomize(sample) with
                sample.value > 3
            end randomize
        end on
        on P.Draws.draw post
            let sample : Sample
            blocking randomize(sample) with
                sample.value > 3
            end randomize
        end on
    end extend P.Draws
end package First
package Other
    extend P.Draws
        on P.Draws.unrelated pre
            log(info, "unrelated")
        end on
    end extend P.Draws
end package Other
test Stable
    apply First
    let dut : Top
    let draws : P.Draws
    run
        draws.draw()
    end run
end test Stable
"#;
    let baseline = v1_site_ids(&[source], None);
    assert_eq!(baseline.len(), 2, "pre and post must have distinct sites");
    let edited = source.replace("    apply First", "    apply Other\n    apply First");
    assert_eq!(baseline, v1_site_ids(&[&edited], None));
}

#[test]
fn earlier_test_does_not_change_component_local_aspect_seed_ids() {
    let source = r#"
transaction Sample
    value : uint<16>
end transaction Sample
agent Draw
    hookable run_draw()
        let sample : Sample
        blocking randomize(sample) with
            sample.value > 3
        end randomize
    end run_draw
end agent Draw
package First
    extend Draw
        function marker()
        end function marker
    end extend Draw
end package First
agent Branch
    apply First
    draw : Draw
end agent Branch
test Stable
    let dut : Top
    let branch : Branch
    run
        branch.draw.marker()
        branch.draw.run_draw()
    end run
end test Stable
"#;
    let unrelated = r#"
agent Other
end agent Other
test Aardvark
    let dut : Top
    let other : Other
    run
        log(info, "unrelated")
    end run
end test Aardvark
"#;
    let baseline = v1_site_ids(&[source], None);
    assert_eq!(baseline.len(), 1);
    assert_eq!(baseline, v1_site_ids(&[source, unrelated], None));
    assert_eq!(baseline, v1_site_ids(&[source, unrelated], Some("Stable")));
}
