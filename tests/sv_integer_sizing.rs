//! Actual HARC lowering -> read-only SV sizing, without changing executable IR.
use harc::codegen::merge;
use harc::ir::{lower, passes::sv_integer_sizing, verify};
use harc::parser::parse_source;

const SOURCE: &str = r#"
function complement(x: uint<8>) -> uint<64>
    return ~x
end function complement

function shifted(x: uint<8>, n: uint<8>) -> uint<64>
    return (x << n) >> n
end function shifted

function inferred(x: uint<8>) -> uint<64>
    let y = x
    return ~y
end function inferred

function converted(x: uint<16>) -> uint<64>
    return x.trunc<8>()
end function converted

testbench SizingTb
    dut : Top
end testbench SizingTb

impl SizingTest for SizingTb
    run
        let x : uint<8> = 15
        let n : uint<8> = 1
        let a : uint<64> = complement(x)
        let b : uint<64> = shifted(x, n)
        let c : uint<64> = inferred(x)
        let w : uint<16> = 256
        let d : uint<64> = converted(w)
        wait 1 cycle
    end run
end impl SizingTest
"#;

#[test]
fn real_lowering_exposes_typed_assignments_without_mutation() {
    let parsed = parse_source(SOURCE).expect("parse");
    let merged = merge::merge_for_sim(vec![parsed], None).expect("merge");
    let program = lower::lower_program(&merged).expect("lower");
    verify::verify_program(&program).expect("verify");
    let before = format!("{program}");
    let report = sv_integer_sizing::run(&program);
    let text = report.to_string();
    assert_eq!(
        before,
        format!("{program}"),
        "preview must not mutate executable IR"
    );
    assert!(text.contains("runtime unchanged"));
    assert!(!report.assignments.is_empty());
    assert!(
        report.assignments.iter().any(|row| row.result.is_ok()),
        "{text}"
    );
    // Calls are deliberately outside this stage, not fabricated typed leaves.
    assert!(
        report.assignments.iter().any(|row| row.result.is_err()),
        "{text}"
    );
    let mut helper_rows = 0;
    let mut converted_returns = 0;
    let mut inferred_returns = 0;
    for row in &report.assignments {
        let function = &program.functions[row.function.index()];
        if function.name.contains("complement") || function.name.contains("shifted") {
            helper_rows += 1;
            let expr = row
                .result
                .as_ref()
                .unwrap_or_else(|e| panic!("{}: {e}", function.name));
            assert_eq!(expr.ty.width, 64);
            assert!(!expr.ty.signed);
        }
        if function.name.contains("inferred") && function.ret == Some(row.destination) {
            inferred_returns += 1;
            assert!(
                row.result.is_ok(),
                "source-inferred local must resolve: {text}"
            );
        }
        if function.name.contains("converted") && function.ret == Some(row.destination) {
            converted_returns += 1;
            let expression = row
                .result
                .as_ref()
                .expect("explicit conversion must resolve from source");
            assert_eq!(expression.ty.width, 64);
            let typed = expression.to_string();
            assert!(typed.contains("Truncate:u8"), "{typed}");
            assert!(typed.contains("ZeroExtend:u64"), "{typed}");
        }
    }
    assert_eq!(
        helper_rows, 2,
        "must inspect both declared return expressions: {text}"
    );
    assert_eq!(converted_returns, 1);
    assert_eq!(inferred_returns, 1);
}

#[test]
fn cli_registers_preview_pass_and_reports_unresolved_work() {
    let path = std::env::temp_dir().join(format!("harc-sv-sizing-{}.harc", std::process::id()));
    std::fs::write(&path, SOURCE).unwrap();
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_harc"))
        .args(["dump-ir", "--pass", "sv-integer-sizing"])
        .arg(&path)
        .output()
        .expect("run harc");
    std::fs::remove_file(&path).unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(
        text.contains("sv-integer-sizing (preview; source local assignments; runtime unchanged)")
    );
    assert!(text.contains("UNRESOLVED:"), "{text}");
}

fn lower_source(source: &str) -> harc::ir::TbProgram {
    let parsed = parse_source(source).expect("parse");
    let merged = merge::merge_for_sim(vec![parsed], None).expect("merge");
    let program = lower::lower_program(&merged).expect("lower");
    verify::verify_program(&program).expect("verify");
    program
}

#[test]
fn source_local_inference_literals_and_reassignment_use_sv_types() {
    let source = SOURCE
        .replacen(
            "function complement",
            r#"
function locals_probe(x: uint<8>) -> uint<64>
    let narrow = ~x
    let wide : uint<64> = ~x
    wide = (x << 1) >> 1
    wide = x << 40
    let decimal : sint<64> = 15
    let based : uint<64> = 0x0f
    based = 36'h100000000
    let inferred_value = x + 1
    inferred_value = x
    return ~narrow
end function locals_probe
function complement"#,
            1,
        )
        .replace(
            "wait 1 cycle",
            "let result_probe : uint<64> = locals_probe(x)\n        wait 1 cycle",
        );
    let program = lower_source(&source);
    let before = program.to_string();
    let report = sv_integer_sizing::run(&program);
    let function = program
        .functions
        .iter()
        .find(|f| f.name.contains("locals_probe"))
        .unwrap();
    let mut seen = std::collections::HashMap::<String, Vec<String>>::new();
    for row in report
        .assignments
        .iter()
        .filter(|r| r.function == function.id)
    {
        let result = row
            .result
            .as_ref()
            .unwrap_or_else(|e| panic!("{}: {e}", report));
        seen.entry(function.locals[row.destination.index()].name.clone())
            .or_default()
            .push(result.to_string());
    }
    assert!(seen["narrow"][0].starts_with("BitNot:u8("));
    assert!(seen["wide"][0].starts_with("BitNot:u64(ZeroExtend:u64("));
    assert!(seen["wide"][1].starts_with("Shr:u64(Shl:u64(ZeroExtend:u64("));
    assert!(seen["wide"][2].starts_with("Shl:u64(ZeroExtend:u64("));
    assert_eq!(seen["decimal"], ["SignExtend:s64(15:s32)"]);
    assert_eq!(
        seen["based"],
        ["ZeroExtend:u64(15:u32)", "ZeroExtend:u64(4294967296:u36)"]
    );
    assert!(seen["inferred_value"][0].starts_with("Add:u32("));
    assert!(seen["inferred_value"][1].starts_with("ZeroExtend:u32("));
    assert_eq!(before, program.to_string());
    let raw = function
        .assignment_sources
        .iter()
        .find(|s| function.locals[s.destination.index()].name == "based")
        .unwrap();
    assert!(
        matches!(&*raw.expression.as_ref().unwrap().kind, harc::ast::ExprKind::Int(text) if text == "0x0f")
    );
}

#[test]
fn captured_bindings_preserve_shadowing_and_cfg_coordinates() {
    let source = SOURCE
        .replacen(
            "function complement",
            r#"
function shadows(x: uint<8>) -> uint<64>
    let same : uint<8> = 1
    if true
        let same : uint<16> = 256
        let inner_mask = ~same
    end if
    let outside = ~same
    return outside
end function shadows
function complement"#,
            1,
        )
        .replace(
            "wait 1 cycle",
            "let result_probe : uint<64> = shadows(x)\n        wait 1 cycle",
        );
    let program = lower_source(&source);
    let report = sv_integer_sizing::run(&program);
    let function = program
        .functions
        .iter()
        .find(|f| f.name.contains("shadows"))
        .unwrap();
    let mut checked = 0;
    for row in report
        .assignments
        .iter()
        .filter(|r| r.function == function.id)
    {
        let name = &function.locals[row.destination.index()].name;
        if name == "inner_mask" || name == "outside" {
            checked += 1;
            let expr = row.result.as_ref().unwrap();
            assert_eq!(expr.ty.width, if name == "inner_mask" { 16 } else { 8 });
            let source = function
                .assignment_sources
                .iter()
                .find(|s| s.destination == row.destination)
                .unwrap();
            let captured = source.bindings["same"];
            assert_eq!(
                function.locals[captured.index()].name,
                if name == "inner_mask" {
                    "same_2"
                } else {
                    "same"
                }
            );
            assert!(
                matches!(&function.blocks[source.block.index()].stmts[source.statement], harc::ir::Stmt::Assign(id, _) if *id == source.destination)
            );
        }
    }
    assert_eq!(checked, 2);
}

#[test]
fn uninitialized_declaration_type_and_self_shadowing_are_preserved() {
    let source = SOURCE.replace(
        "let n : uint<8> = 1",
        r#"
        let n : uint<8> = 1
        let pending : uint<16>
        pending = 1
        if true
            let x = x
            let shadow_value = ~x
        end if
"#,
    );
    let program = lower_source(&source);
    let report = sv_integer_sizing::run(&program);
    let mut pending = Vec::new();
    let mut shadowed = 0;
    for row in &report.assignments {
        let function = &program.functions[row.function.index()];
        let name = &function.locals[row.destination.index()].name;
        if name == "pending" {
            pending.push(&row.result);
        }
        if name == "x_2" {
            shadowed += 1;
            let source = function
                .assignment_sources
                .iter()
                .find(|s| s.destination == row.destination)
                .unwrap();
            assert_ne!(source.bindings["x"], row.destination);
            assert_eq!(row.result.as_ref().unwrap().ty.width, 8);
        }
    }
    assert_eq!(pending.len(), 2);
    assert!(pending[0].is_err()); // Implicit initialization is not fabricated source.
    assert_eq!(pending[1].as_ref().unwrap().ty.width, 16);
    assert_eq!(shadowed, 1);
}

#[test]
fn condition_sources_preserve_scopes_sites_and_reachable_block_coordinates() {
    let source = SOURCE
        .replacen(
            "function complement",
            r#"
function condition_scope(x: uint<8>) -> uint<8>
    if x == 1
        let x : uint<16> = 256
        assert x == 256
        assume x > 0
        return 1
        assert x == 999
    elsif x == 2
        assert x == 2
    end if
    while x > 3
        break
    end while
    assert x == 0
    return x
end function condition_scope
function complement"#,
            1,
        )
        .replace(
            "wait 1 cycle",
            "let condition_result : uint<8> = condition_scope(x)\n        wait 1 cycle",
        );
    let program = lower_source(&source);
    let function = program
        .functions
        .iter()
        .find(|f| !f.condition_sources.is_empty())
        .unwrap();
    let mut sites = std::collections::BTreeSet::new();
    let (mut branches, mut assertions, mut assumptions, mut shadowed) = (0, 0, 0, 0);
    for source in &function.condition_sources {
        assert!(sites.insert((source.block.0, source.statement)));
        let block = &function.blocks[source.block.index()];
        let condition = match source.statement {
            None => match &block.terminator {
                harc::ir::Terminator::Branch(condition, _, _) => {
                    branches += 1;
                    condition
                }
                other => panic!("condition source identifies non-branch {other:?}"),
            },
            Some(index) => match &block.stmts[index] {
                harc::ir::Stmt::AssertCheck { cond, .. } => {
                    assertions += 1;
                    cond
                }
                harc::ir::Stmt::AssumeCheck { cond, .. } => {
                    assumptions += 1;
                    cond
                }
                other => panic!("condition source identifies non-check {other:?}"),
            },
        };
        let harc::ast::ExprKind::Binary { rhs, .. } = &*source.expression.kind else {
            panic!("expected original comparison syntax");
        };
        assert!(!matches!(&*rhs.kind, harc::ast::ExprKind::Int(value) if value == "999"));
        let captured = source.bindings["x"];
        let harc::ir::Expr::Binary(_, lhs, _) = condition else {
            panic!("expected comparison at recorded coordinate: {condition:?}");
        };
        assert!(matches!(&**lhs, harc::ir::Expr::Local(id) if *id == captured));
        if function.locals[captured.index()].ty == harc::ir::IrType::UInt(Some(16)) {
            shadowed += 1;
            assert!(source.statement.is_some());
        } else {
            assert_eq!(
                function.locals[captured.index()].ty,
                harc::ir::IrType::UInt(Some(8))
            );
        }
    }
    // The unreachable assertion creates a discarded block before later reachable
    // branches; checking their exact expressions also exercises finish's remap.
    assert_eq!((branches, assertions, assumptions, shadowed), (3, 3, 1, 2));
}
