//! End-to-end runtime coverage for indexed fixed-vector *test-scope locals*.
//!
//! #843 ("Support indexed fixed-vector locals in TBIR") added the
//! `LocalVecElementWrite` lowering path so a `let m : Vec<T, N>` local can be
//! written and read at a computed index. That feature had strong *static*
//! coverage — lowering, verify-time negatives, and emitted-C++ string checks
//! in `tests/tbir.rs` — but no test compiled and ran the emitted C++, so a bug
//! that corrupted the stored value, lane, or width at runtime would pass every
//! gate (the blind spot #841/#714 warn about).
//!
//! This file closes that gap: it simulates indexed-local writes and reads
//! through Verilator in both `--cpp-split-layout`s and asserts the observed
//! values. Constant-index read-backs independently witness the lanes written
//! by the computed-index loops, and both wide lanes are pinned to hex
//! constants so a shared fault in the 128-bit shift/add cannot corrupt the
//! stored and expected values the same way and cancel out.

use harc::codegen::{cpp_tb, tbir};
use harc::parser::parse_source;

const LOCAL_SOURCE: &str = r#"
domain SysDomain
  freq_mhz: 100
end domain SysDomain

testbench Tb
    dut : Top
end testbench Tb

impl Check for Tb
    clock clk = SysDomain

    run
        // Scalar fixed-vector local: written at a loop-computed index, read
        // back at a computed index and at constant indices. Lane values span
        // the high bit (0x40, 0x70, 0xa0, 0xd0) so a dropped bit 7 or an
        // 8-bit truncation fault is witnessed.
        let m : Vec<uint<8>, 4>
        for i in 0 ..= 3
            m[i] = (0x40 + (i * 0x30)).resize<8>()
        end for
        // Wide (>64-bit) elements: a shared shift/add corrupting both the
        // stored and the expected value would cancel, so pin BOTH lanes to
        // hex constants -- lane 1's nonzero low word independently witnesses
        // the `+ index` add in the 128-bit case.
        let bit : uint<128> = 1
        let wide : Vec<uint<128>, 2>
        for i in 0 ..= 1
            wide[i] = ((bit << 100) + i).resize<128>()
        end for
        // Nested fixed-vector local: written with two computed indices, read
        // back at a computed index and at a constant index.
        let nested : Vec<Vec<uint<8>, 2>, 2>
        for i in 0 ..= 1
            for k in 0 ..= 1
                nested[i][k] = (((i * 2) + k) + 1).resize<8>()
            end for
        end for
        wait 1 cycle
        let j : uint<8> = 2
        let got : uint<8> = m[j]
        assert got == 0xa0 else fail("scalar computed-index read")
        assert m[0] == 0x40 else fail("scalar lane 0 constant")
        assert m[3] == 0xd0 else fail("scalar lane 3 constant")
        m[j] = 0xc3
        assert m[2] == 0xc3 else fail("scalar computed-index write")
        assert m[1] == 0x70 else fail("scalar neighbor untouched")
        let jj : uint<8> = 1
        assert wide[jj] == ((bit << 100) + 1).resize<128>() else fail("wide computed-index read")
        assert wide[0] == 0x10000000000000000000000000 else fail("wide lane 0 constant")
        assert wide[1] == 0x10000000000000000000000001 else fail("wide lane 1 constant")
        let ni : uint<8> = 1
        let nk : uint<8> = 0
        let nget : uint<8> = nested[ni][nk]
        assert nget == 3 else fail("nested computed-index read")
        assert nested[0][1] == 2 else fail("nested lane constant")
    end run
end impl Check
"#;

#[test]
fn indexed_fixed_vector_locals_lower_and_emit() {
    let parsed = parse_source(LOCAL_SOURCE).unwrap();
    let program =
        harc::ir::lower::lower_program(&parsed).expect("indexed fixed-vector locals must lower");
    harc::ir::verify::verify_program(&program).unwrap();
    tbir::emit(&program, &parsed, &cpp_tb::EmitOpts::default()).unwrap();
}

#[test]
fn indexed_fixed_vector_locals_execute_in_both_tbir_layouts() {
    use std::process::Command;
    let present = Command::new("verilator")
        .arg("--version")
        .output()
        .is_ok_and(|out| out.status.success());
    assert!(
        present || std::env::var_os("HARC_REQUIRE_VERILATOR").is_none(),
        "Verilator required"
    );
    if !present {
        eprintln!("skipping: Verilator absent");
        return;
    }
    let dir = std::env::temp_dir().join(format!("harc-local-vec-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let source = dir.join("local_vec.harc");
    std::fs::write(&source, LOCAL_SOURCE).unwrap();
    for layout in ["self-contained", "common"] {
        let result = Command::new(env!("CARGO_BIN_EXE_harc"))
            .env("HARC_NO_LEARN", "1")
            .args([
                "sim",
                "--sv",
                "tests/dut/top_counter.sv",
                "--top",
                "Top",
                "--cpp-split",
                "tests",
                "--cpp-split-layout",
                layout,
                "--outdir",
            ])
            .arg(dir.join(layout))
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
            "{layout}: {log}"
        );
    }
    std::fs::remove_dir_all(dir).unwrap();
}
