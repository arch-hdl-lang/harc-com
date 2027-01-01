//! Phase 4 scaffold parity sweep.
//!
//! This does not execute Z3 and does not replace `cpp_tb.rs`. It proves that
//! every fixture can be walked, every clean typed lowering can be handed to
//! the solver backend boundary, and unsupported backend cases are reported as
//! structured entries rather than panics.

use std::fs;
use std::path::Path;

use harc::constraints::typed::{CType, Sign};
use harc::constraints::typed_lower::LowerError;
use harc::parser::parse_source;
use harc::solver::problem_table::{
    build_typed_solver_problem_table, TypedSolverProblemBuild, TypedSolverProblemSource,
};
use harc::solver::SolverBuildError;

#[test]
fn typed_z3_backend_builds_for_clean_fixture_lowers() {
    let fixtures_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let mut entries: Vec<_> = fs::read_dir(&fixtures_dir)
        .expect("read fixtures dir")
        .filter_map(|e| e.ok())
        .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("harc"))
        .collect();
    entries.sort_by_key(|e| e.path());

    let mut total_fixtures = 0usize;
    let mut total_problems = 0usize;
    let mut z3_built = 0usize;
    let mut expected_lower_errors = Vec::new();
    let mut unexpected_lower_errors = Vec::new();
    let mut expected_backend_errors = Vec::new();
    let mut backend_errors = Vec::new();

    for entry in entries {
        let path = entry.path();
        let src = match fs::read_to_string(&path) {
            Ok(s) => s,
            Err(_) => continue,
        };
        let parsed = match parse_source(&src) {
            Ok(p) => p,
            Err(_) => continue,
        };
        total_fixtures += 1;

        let table = build_typed_solver_problem_table(&parsed);
        total_problems += table.entries.len();
        for entry in table.entries {
            match entry.build {
                TypedSolverProblemBuild::Z3 { typed, z3 } => {
                    assert!(
                        z3.smt.contains("(check-sat)"),
                        "Z3 scaffold output for {} {} missed check-sat",
                        path.display(),
                        source_label(&entry.source)
                    );
                    assert_eq!(
                        z3.assertions.len(),
                        typed.constraints.len() + typed.soft_constraints.len(),
                        "assertion origin map lost clauses for {} {}",
                        path.display(),
                        source_label(&entry.source)
                    );
                    z3_built += 1;
                }
                TypedSolverProblemBuild::LowerError(errors) => {
                    let label = source_label(&entry.source);
                    let rendered = format!("{} {label}: {errors:#?}", path.display());
                    if let Some(reason) = expected_lower_error_reason(&path, &entry.source, &errors)
                    {
                        expected_lower_errors.push(format!("{rendered}\n  classified: {reason}"));
                    } else {
                        unexpected_lower_errors.push(rendered);
                    }
                }
                TypedSolverProblemBuild::BackendError(err) => {
                    let rendered = format!(
                        "{} {}: {err:#?}",
                        path.display(),
                        source_label(&entry.source)
                    );
                    if let Some(reason) = expected_backend_error_reason(&path, &entry.source, &err)
                    {
                        expected_backend_errors.push(format!("{rendered}\n  classified: {reason}"));
                    } else {
                        backend_errors.push(rendered);
                    }
                }
            }
        }
    }

    eprintln!(
        "[typed_z3 sweep] fixtures={total_fixtures} problems={total_problems} \
         z3_built={z3_built} expected_lower_errors={expected_lower_errors} \
         unexpected_lower_errors={unexpected_lower_errors} \
         expected_backend_errors={expected_backend_errors} backend_errors={backend_errors}",
        expected_lower_errors = expected_lower_errors.len(),
        unexpected_lower_errors = unexpected_lower_errors.len(),
        expected_backend_errors = expected_backend_errors.len(),
        backend_errors = backend_errors.len()
    );
    for line in expected_lower_errors.iter().take(12) {
        eprintln!("[typed_z3 expected-lower-error] {line}");
    }
    for line in unexpected_lower_errors.iter().take(12) {
        eprintln!("[typed_z3 unexpected-lower-error] {line}");
    }
    for line in expected_backend_errors.iter().take(12) {
        eprintln!("[typed_z3 expected-backend-error] {line}");
    }
    for line in backend_errors.iter().take(12) {
        eprintln!("[typed_z3 backend-error] {line}");
    }

    assert!(
        total_fixtures > 0,
        "no fixtures found in {}",
        fixtures_dir.display()
    );
    assert!(
        total_problems > 0,
        "no typed constraint problems discovered"
    );
    assert!(
        z3_built > 0,
        "no fixture problem reached the Z3 backend scaffold"
    );
    assert!(
        unexpected_lower_errors.is_empty(),
        "unexpected typed-lowering errors reached the typed Z3 sweep:\n{}",
        unexpected_lower_errors.join("\n")
    );
    assert!(
        backend_errors.is_empty(),
        "typed Z3 backend errors reached the sweep:\n{}",
        backend_errors.join("\n")
    );
}

fn expected_backend_error_reason(
    path: &Path,
    source: &TypedSolverProblemSource,
    error: &SolverBuildError,
) -> Option<&'static str> {
    let file = path.file_name().and_then(|s| s.to_str())?;
    let expected_record = match file {
        "record_list_randomize_test.harc" => "ListPacket",
        "record_list_unsat_test.harc" => "ImpossibleListPacket",
        _ => return None,
    };
    let record = match source {
        TypedSolverProblemSource::TransactionTemplate { transaction, .. }
        | TypedSolverProblemSource::RandomizeSite { transaction, .. } => transaction,
    };
    if record != expected_record {
        return None;
    }
    match error {
        SolverBuildError::Unsupported {
            feature: "field sort",
            detail,
        } if detail.contains("has type list<") => Some(
            "bounded-list behavioral fixtures use the legacy runtime solver path; the staged typed-Z3 backend does not yet assign list fields a direct Z3 sort",
        ),
        _ => None,
    }
}

fn source_label(source: &TypedSolverProblemSource) -> String {
    match source {
        TypedSolverProblemSource::TransactionTemplate { transaction, .. } => {
            format!("bare {transaction}")
        }
        TypedSolverProblemSource::RandomizeSite {
            context, target, ..
        } => {
            if context.contains("randomize(") {
                context.clone()
            } else {
                format!("{context}: randomize({target})")
            }
        }
    }
}

fn expected_lower_error_reason(
    path: &Path,
    source: &TypedSolverProblemSource,
    errors: &[LowerError],
) -> Option<&'static str> {
    let file = path.file_name().and_then(|s| s.to_str())?;
    if file == "sv_integer_constants_constraints_test.harc" {
        let [LowerError::SignednessMismatch {
            op: "==",
            lhs_sign: Sign::Signed,
            rhs_sign: Sign::Unsigned,
            ..
        }, LowerError::WidthMismatch {
            op: "==",
            lhs_width: 64,
            rhs_width: 8,
            ..
        }, site_errors @ ..] = errors
        else {
            return None;
        };
        let expected_site = match source {
            TypedSolverProblemSource::TransactionTemplate { transaction, .. } => {
                transaction == "SizedSample" && site_errors.is_empty()
            }
            TypedSolverProblemSource::RandomizeSite {
                transaction,
                target,
                ..
            } => {
                transaction == "SizedSample"
                    && target == "r"
                    && matches!(site_errors, [
                        LowerError::BadShiftAmount { found: CType::BV { width: 8, sign: Sign::Signed }, .. },
                        LowerError::WidthMismatch { op: "==", lhs_width: 64, rhs_width: 8, .. },
                        LowerError::UnresolvedIdent { name, .. },
                    ] if name == "ONES")
            }
        };
        return expected_site.then_some(
            "SV-mode fixture uses context-sized scalar constraints and constants; the SV simulation test exercises its live solver path",
        );
    }
    if file == "sv_integer_constraint_captures_test.harc" {
        let TypedSolverProblemSource::RandomizeSite {
            transaction,
            target,
            blocking,
            has_with_body: true,
            ..
        } = source
        else {
            return None;
        };
        if transaction != "CaptureResult" || target != "r" {
            return None;
        }
        let expected = if *blocking {
            matches!(errors, [LowerError::UnresolvedIdent { name, .. }] if name == "sampled")
        } else {
            matches!(errors, [
                LowerError::UnresolvedIdent { name: inferred, .. },
                LowerError::UnsupportedV1 { feature: "field method", .. },
                LowerError::UnresolvedIdent { name: bias, .. },
                LowerError::UnresolvedIdent { name: wide, .. },
                LowerError::UnresolvedIdent { name: huge, .. },
            ] if inferred == "inferred" && bias == "bias"
                && wide == "_harc_sv_capture_values" && huge == "huge")
        };
        return expected.then_some(
            "SV-mode fixture captures locals and record fields with the live solver; the legacy typed sweep cannot resolve these capture operands",
        );
    }
    if file == "sv_integer_relation_constraints_test.harc" {
        let expected_site = matches!(source, TypedSolverProblemSource::RandomizeSite {
            transaction, target, blocking: false, has_with_body: true, ..
        } if transaction == "RelationSample" && target == "sample");
        let expected_errors = matches!(errors, [
            LowerError::UnresolvedIdent { name: one, .. },
            LowerError::UnresolvedIdent { name: amount, .. },
            LowerError::UnresolvedIdent { name: neg, .. },
            LowerError::FieldNotFound { path, .. },
            LowerError::UnresolvedIdent { name: narrow, .. },
        ] if one == "one" && amount == "inferred" && neg == "neg"
            && path == "source.value" && narrow == "inferred");
        return (expected_site && expected_errors).then_some(
            "SV-mode fixture passes typed captures to relations; the live SV solver test exercises these arguments",
        );
    }
    if file == "sv_integer_arithmetic_shift_test.harc" {
        let [LowerError::SignednessMismatch {
            op: "==",
            lhs_sign: Sign::Signed,
            rhs_sign: Sign::Unsigned,
            ..
        }, site_errors @ ..] = errors
        else {
            return None;
        };
        let expected = match source {
            TypedSolverProblemSource::TransactionTemplate { transaction, .. } => {
                transaction == "ArithmeticShiftSample" && site_errors.is_empty()
            }
            TypedSolverProblemSource::RandomizeSite {
                transaction,
                target,
                blocking: false,
                has_with_body: true,
                ..
            } => {
                transaction == "ArithmeticShiftSample"
                    && target == "r"
                    && site_errors.len() == 4
                    && site_errors.iter().all(|error| {
                        matches!(
                            error,
                            LowerError::UnsupportedV1 {
                                feature: "binary operator not supported in v1 constraints",
                                ..
                            }
                        )
                    })
            }
            _ => false,
        };
        return expected.then_some(
            "SV-mode fixture uses arithmetic right shift and contextual signedness; the live SV solver test exercises these constraints",
        );
    }
    if file == "axi_agent.harc" {
        match source {
            TypedSolverProblemSource::TransactionTemplate { transaction, .. }
            | TypedSolverProblemSource::RandomizeSite { transaction, .. } => {
                if transaction == "AxiTxn" {
                    return Some(
                        "spec-sketch transaction uses unresolved imported enum-like types/variants \
                         (`AxiOp`, `BurstType`, `READ`, `WRITE`, `WRAP`) and illustrative AXI bounds; \
                         it is a parser/pretty fixture, not a fully typed constraint fixture",
                    );
                }
            }
        }
    }
    if file == "randomize_range_boundary_test.harc" {
        let transaction = match source {
            TypedSolverProblemSource::TransactionTemplate { transaction, .. }
            | TypedSolverProblemSource::RandomizeSite { transaction, .. } => transaction,
        };
        if transaction == "ExtremeRanges" && errors.len() == 1 {
            if let LowerError::BvLitOutOfRange {
                width: 64,
                value,
                span,
            } = &errors[0]
            {
                let fixture_source = fs::read_to_string(path).ok()?;
                if *value == 1u128 << 63
                    && fixture_source.get(span.start_usize()..span.end_usize())
                        == Some("9223372036854775808")
                    && fixture_source.get(span.start_usize().checked_sub(1)?..span.start_usize())
                        == Some("-")
                {
                    return Some(
                        "INT64_MIN is valid in both executed simulator backends; the staged typed Z3 \
                         lowerer rejects its positive magnitude before applying unary negation",
                    );
                }
            }
        }
    }
    if file == "uint64_unique_randomize_test.harc" {
        let fixture_source = fs::read_to_string(path).ok()?;
        if let TypedSolverProblemSource::RandomizeSite {
            context,
            target,
            transaction,
            blocking: false,
            has_with_body: true,
            ..
        } = source
        {
            if transaction == "Uint64UniqueStim"
                && context == "Uint64UniqueRandomizeTest: randomize(s)"
                && target == "s"
                && errors.len() == 1
            {
                if let LowerError::DisallowedInConstraint {
                    what: "expression form",
                    span: error_span,
                } = &errors[0]
                {
                    if fixture_source.rfind("s.sample[63:32]") == Some(error_span.start_usize())
                        && fixture_source.get(error_span.start_usize()..error_span.end_usize())
                            == Some("s.sample[63:32]")
                    {
                        return Some(
                            "behavioral regression fixture uses a relational `randomize ... with` constraint; \
                             the typed Z3 scaffold currently rejects expression-form constraints, while the \
                             simulator path covers this behavior",
                        );
                    }
                }
            }
        }
    }
    if file == "predicate_equality_solver.harc" {
        let transaction = match source {
            TypedSolverProblemSource::TransactionTemplate { transaction, .. }
            | TypedSolverProblemSource::RandomizeSite { transaction, .. } => transaction,
        };
        let expected = match transaction.as_str() {
            "FlagValue" => "true == flag",
            "PredicateEqNumeric" => "(x == 1) == 1",
            "PredicateEqNumericParen" => "(x == 1) == (1)",
            "NumericBoolValue" => "x == true",
            _ => return None,
        };
        if errors.len() == 1 {
            if let LowerError::NonBvBitwise {
                op: "==",
                found: CType::Bool,
                span,
            } = &errors[0]
            {
                let fixture_source = fs::read_to_string(path).ok()?;
                if fixture_source.get(span.start_usize()..span.end_usize()) == Some(expected) {
                    return Some(
                        "C11 native solver regression fixture intentionally exercises mixed Bool/BV equality; staged typed-Z3 lowering does not yet normalize these operands",
                    );
                }
            }
        }
    }
    None
}

#[test]
fn classifies_axi_agent_spec_sketch_lowering_gap() {
    let path = Path::new("tests/fixtures/axi_agent.harc");
    let source = TypedSolverProblemSource::TransactionTemplate {
        transaction: "AxiTxn".to_string(),
        source_id: Default::default(),
        span: Default::default(),
    };
    let reason = expected_lower_error_reason(path, &source, &[]).expect("classified");
    assert!(reason.contains("spec-sketch transaction"));
    assert!(reason.contains("unresolved imported enum-like types"));

    let site = TypedSolverProblemSource::RandomizeSite {
        context: "tseq RandomTxns".to_string(),
        target: "t".to_string(),
        transaction: "AxiTxn".to_string(),
        blocking: false,
        has_with_body: false,
        source_id: Default::default(),
        span: Default::default(),
    };
    assert!(expected_lower_error_reason(path, &site, &[]).is_some());

    let unrelated_site = TypedSolverProblemSource::RandomizeSite {
        context: "SmokeTest".to_string(),
        target: "t".to_string(),
        transaction: "OtherTxn".to_string(),
        blocking: false,
        has_with_body: false,
        source_id: Default::default(),
        span: Default::default(),
    };
    assert!(expected_lower_error_reason(path, &unrelated_site, &[]).is_none());
}

#[test]
fn classifies_uint64_randomize_with_lowering_gap() {
    let path = Path::new("tests/fixtures/uint64_unique_randomize_test.harc");
    let source = fs::read_to_string(path).expect("read uint64 randomize fixture");
    let parsed = parse_source(&source).expect("parse uint64 randomize fixture");
    let table = build_typed_solver_problem_table(&parsed);
    let entry = table
        .entries
        .iter()
        .find(|entry| match &entry.source {
            TypedSolverProblemSource::RandomizeSite {
                context,
                target,
                transaction,
                blocking: false,
                has_with_body: true,
                ..
            } if context == "Uint64UniqueRandomizeTest: randomize(s)"
                && target == "s"
                && transaction == "Uint64UniqueStim" =>
            {
                true
            }
            _ => false,
        })
        .expect("find uint64 randomize site");
    let errors = match &entry.build {
        TypedSolverProblemBuild::LowerError(errors) => errors,
        build => panic!("expected typed lowering error, got {build:?}"),
    };
    let reason = expected_lower_error_reason(path, &entry.source, errors).expect("classified");
    assert!(reason.contains("relational `randomize ... with` constraint"));
    assert!(reason.contains("typed Z3 scaffold"));

    let wrong_error = [LowerError::DisallowedInConstraint {
        what: "field access target",
        span: Default::default(),
    }];
    assert!(expected_lower_error_reason(path, &entry.source, &wrong_error).is_none());

    let wrong_span = [LowerError::DisallowedInConstraint {
        what: "expression form",
        span: Default::default(),
    }];
    assert!(expected_lower_error_reason(path, &entry.source, &wrong_span).is_none());
}

#[test]
fn classifies_only_the_signed_minimum_magnitude_gap() {
    let path = Path::new("tests/fixtures/randomize_range_boundary_test.harc");
    let parsed = parse_source(&fs::read_to_string(path).unwrap()).unwrap();
    let table = build_typed_solver_problem_table(&parsed);
    let mut classified = 0;
    for entry in table.entries {
        if let TypedSolverProblemBuild::LowerError(errors) = entry.build {
            assert!(expected_lower_error_reason(path, &entry.source, &errors).is_some());
            classified += 1;
            let wrong_span = [LowerError::BvLitOutOfRange {
                width: 64,
                value: 1u128 << 63,
                span: Default::default(),
            }];
            assert!(expected_lower_error_reason(path, &entry.source, &wrong_span).is_none());
            let mut wrong_value = errors.clone();
            if let LowerError::BvLitOutOfRange { value, .. } = &mut wrong_value[0] {
                *value = 1;
            }
            assert!(expected_lower_error_reason(path, &entry.source, &wrong_value).is_none());
            let wrong_transaction = TypedSolverProblemSource::TransactionTemplate {
                transaction: "Other".into(),
                source_id: Default::default(),
                span: Default::default(),
            };
            assert!(expected_lower_error_reason(path, &wrong_transaction, &errors).is_none());
            let mut additional_error = errors.clone();
            additional_error.extend(wrong_span);
            assert!(expected_lower_error_reason(path, &entry.source, &additional_error).is_none());
        }
    }
    assert_eq!(
        classified, 2,
        "template and randomize site should expose the gap"
    );
}

#[test]
fn classifies_only_c11_fixture_mixed_equality_gaps() {
    let path = Path::new("tests/fixtures/predicate_equality_solver.harc");
    let parsed = parse_source(&fs::read_to_string(path).unwrap()).unwrap();
    let table = build_typed_solver_problem_table(&parsed);
    let mut classified = 0;
    for entry in table.entries {
        let transaction = match &entry.source {
            TypedSolverProblemSource::TransactionTemplate { transaction, .. }
            | TypedSolverProblemSource::RandomizeSite { transaction, .. } => transaction,
        };
        if !matches!(
            transaction.as_str(),
            "FlagValue" | "PredicateEqNumeric" | "PredicateEqNumericParen" | "NumericBoolValue"
        ) {
            continue;
        }
        let errors = match &entry.build {
            TypedSolverProblemBuild::LowerError(errors) => errors,
            build => panic!("expected typed lowering error, got {build:?}"),
        };
        assert!(expected_lower_error_reason(path, &entry.source, errors).is_some());
        classified += 1;
        let span = match &errors[0] {
            LowerError::NonBvBitwise { span, .. } => *span,
            error => panic!("expected C11 NonBvBitwise error, got {error:?}"),
        };
        let wrong_error = [LowerError::NonBvBitwise {
            op: "!=",
            found: CType::Bool,
            span,
        }];
        assert!(expected_lower_error_reason(path, &entry.source, &wrong_error).is_none());
        let wrong_transaction = TypedSolverProblemSource::TransactionTemplate {
            transaction: "Other".into(),
            source_id: Default::default(),
            span: Default::default(),
        };
        assert!(expected_lower_error_reason(path, &wrong_transaction, errors).is_none());
    }
    assert!(classified >= 4, "expected all four C11 transaction gaps");
}
