//! The compatibility renderer supports direct guarded fields; TB-IR still rejects
//! subtype declarations. Exercise its generated C++ without enabling that frontend.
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
    assert!(
        harc::ir::lower::lower_program(&parsed).is_err(),
        "frontend boundary must remain unchanged"
    );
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
