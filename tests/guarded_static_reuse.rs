//! Compatibility and TB-IR regressions for guarded transaction fields.
use std::{fs, process::Command};

#[test]
fn compatibility_guarded_fields_refresh_pins_and_keep_branch_phase() {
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
    let parsed = harc::parser::parse_source(r#"
enum Op { READ, WRITE }
transaction Packet
    !op : Op
    !items : list<uint<8>>
    observed : uint<8>
    keep items.len() >= 1
    keep items.len() <= 3
    keep observed == items[0]
    keep for item in items
        item <= 7
    end for
    when op == READ
        r : uint<4> with [range(0, 3)]
        keep r == 2
    end when
    when op == WRITE
        w : uint<4> with [range(8, 15)]
        keep w == 9
    end when
end transaction Packet
test GuardedReuse
    let dut : Top
    run
        for i in 0 ..< 16
            let p : Packet
            if i % 2 == 0
                p.op = READ
            else
                p.op = WRITE
            end if
            for j in 0 ..< (i % 3 + 1)
                p.items.push_back((i % 8).trunc<8>())
            end for
            randomize(p)
            assert p.observed == i % 8
            assert (i % 2 == 0 && p.op == READ && p.r == 2) || (i % 2 == 1 && p.op == WRITE && p.w == 9)
        end for
        wait 1 cycle
    end run
end test GuardedReuse
"#).unwrap();
    let cpp = harc::codegen::cpp_tb::emit(&parsed).expect("compatibility renderer");
    let init = cpp
        .find("_harc_guarded.push_back(")
        .expect("cached formula");
    let scope = cpp.find("HarcZ3SolverCall _harc_solver_call(").unwrap();
    let discriminator = cpp.find("auto _when_r = _s.check();").unwrap();
    let apply = cpp
        .find("_s.add(_harc_ctx_lease.guarded_assertions());")
        .unwrap();
    assert!(init < scope && scope < discriminator && discriminator < apply);
    let root = std::env::current_dir().unwrap();
    let out = std::env::temp_dir().join(format!("harc_guarded_reuse_{}", std::process::id()));
    fs::create_dir_all(&out).unwrap();
    let source = out.join("guarded.cpp");
    fs::write(&source, cpp).unwrap();
    let flags = |option| {
        let p = Command::new("pkg-config")
            .args([option, "z3"])
            .output()
            .unwrap();
        assert!(p.status.success(), "Z3 required");
        String::from_utf8(p.stdout).unwrap().trim().to_owned()
    };
    let p = Command::new("verilator")
        .args([
            "--cc",
            "--exe",
            "--build",
            "-Wno-fatal",
            "-Wno-WIDTH",
            "--top-module",
            "Top",
            "--Mdir",
        ])
        .arg(out.join("obj_dir"))
        .args([
            "-MAKEFLAGS",
            "CFG_CXXFLAGS_STD=-std=gnu++20 CXX=clang++",
            "-CFLAGS",
        ])
        .arg(format!(
            "-I{} {}",
            root.join("runtime").display(),
            flags("--cflags")
        ))
        .arg("-LDFLAGS")
        .arg(flags("--libs"))
        .arg(root.join("tests/dut/top_counter.sv"))
        .arg(source)
        .output()
        .unwrap();
    assert!(
        p.status.success(),
        "{}{}",
        String::from_utf8_lossy(&p.stdout),
        String::from_utf8_lossy(&p.stderr)
    );
    let p = Command::new(out.join("obj_dir/VTop"))
        .env("HARC_SEED", "7")
        .output()
        .unwrap();
    assert!(
        p.status.success() && String::from_utf8_lossy(&p.stdout).contains("ALL TESTS PASSED"),
        "{}{}",
        String::from_utf8_lossy(&p.stdout),
        String::from_utf8_lossy(&p.stderr)
    );
    fs::remove_dir_all(out).unwrap();
}

#[test]
fn tbir_writes_only_active_payloads_using_the_solved_discriminators() {
    if !Command::new("verilator")
        .arg("--version")
        .output()
        .is_ok_and(|output| output.status.success())
    {
        assert!(
            std::env::var_os("HARC_REQUIRE_VERILATOR").is_none(),
            "Verilator required"
        );
        return;
    }
    // Declaring the discriminator last makes host-field-based writeback use
    // the old mode. Force the mode to flip on each draw and reuse the record
    // to verify that each inactive payload retains its previous value.
    let source = r#"
transaction Packet
    when op == 0
        selector : uint<1> with [range(1, 1)]
        detail : uint<1>
        spare : uint<8>
        when detail == 0
            when selector == 0
                when true
                end when
            end when
        end when
        when selector == 0
            when spare == 0
                keep detail == 0
            end when
        end when
        when selector == 1
            a : uint<8> default 40 with [range(3, 3)]
            keep detail == 1
            when detail == 1
                keep spare == 7
            end when
            when detail == 1 && enabled
                b : uint<8> default 41
                keep b == 7
            end when
        end when
    end when
    when op == 1
        list_selector : uint<1> with [range(1, 1)]
        when list_selector == 1
            values : list<uint<8>>
            first : uint<8> default 42
            keep values.len() == 2
            keep for op in values
                op == 9
            end for
            keep first == values[0]
        end when
    end when
    when true
        always_selector : uint<1> with [range(1, 1)]
        when always_selector == 1
            always_payload : uint<8>
            keep always_payload == 47
        end when
    end when
    !enabled : bool
    op : uint<2>
end transaction Packet
test Guarded
    let dut : Top
    run
        let p : Packet
        p.op = 1
        for i in 0 ..< 8
            p.enabled = i >= 2
            if i % 2 == 0
                p.a = 40
            else
                p.first = 42
            end if
            let mode : uint<2> = (i % 2).trunc<2>()
            randomize(p) with p.op == mode end randomize
            assert p.op == mode
            assert p.a == 3
            assert p.always_selector == 1
            assert p.always_payload == 47
            assert p.selector == 1
            assert p.detail == 1
            assert p.spare == 7
            if i == 0
                assert p.first == 42
                assert p.values.len() == 0 else fail("inactive list changed")
            else
                assert p.first == 9
                assert p.values.len() == 2 else fail("active list length")
            end if
            if i < 2
                assert p.b == 41 else fail("inactive nested payload changed")
            else
                assert p.b == 7
            end if
        end for
        wait 1 cycle
    end run
end test Guarded
"#;
    let parsed = harc::parser::parse_source(source).unwrap();
    let program = harc::ir::lower::lower_program(&parsed).unwrap();
    let cpp = harc::codegen::tbir::emit(&program, &parsed, &Default::default()).unwrap();
    let discriminator = cpp.find("auto _when_r = _s.check();").unwrap();
    let selector_stage = cpp.find("// dependent when discriminator stage 1").unwrap();
    let detail_stage = cpp.find("// dependent when discriminator stage 2").unwrap();
    let parent_assertions = cpp.find("guarded_assertions()[_i]").unwrap();
    assert!(discriminator < parent_assertions && parent_assertions < selector_stage);
    assert!(selector_stage < detail_stage);
    let skipped_stage = &cpp[detail_stage..];
    let gate = skipped_stage.lines().nth(1).unwrap();
    assert!(
        gate.contains("_when_possible(") && gate.contains(") && _s.check()"),
        "{gate}"
    );
    assert!(cpp[discriminator..selector_stage].contains("_when_vars.push_back(_z_op)"));
    assert!(cpp[selector_stage..detail_stage].contains("_when_vars.push_back(_z_selector)"));
    let foreach = cpp
        .find("_s.add(z3::ule(_z_values_len, _ctx.bv_val((uint64_t)0,")
        .unwrap();
    assert!(
        selector_stage < foreach && foreach < detail_stage,
        "foreach must run after its discriminator and before the next stage"
    );
    let first_element = cpp[foreach..].lines().next().unwrap();
    assert!(
        first_element.contains("_z_op") && first_element.contains("_z_values_0"),
        "{first_element}"
    );
    let dir = std::env::temp_dir().join(format!("harc_tbir_guarded_{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("guarded.harc");
    fs::write(&path, source).unwrap();
    for (layout, options) in [
        ("single", &[][..]),
        (
            "common",
            &["--cpp-split", "tests", "--cpp-split-layout", "common"][..],
        ),
    ] {
        let run = Command::new(env!("CARGO_BIN_EXE_harc"))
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
            .arg(dir.join(layout))
            .args(options)
            .arg(&path)
            .output()
            .unwrap();
        let out = String::from_utf8_lossy(&run.stdout);
        assert!(
            run.status.success() && out.contains("ALL TESTS PASSED"),
            "{layout}: {out}\n{}",
            String::from_utf8_lossy(&run.stderr),
        );
    }
    fs::remove_dir_all(dir).unwrap();
}
