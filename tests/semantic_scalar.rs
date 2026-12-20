use harc::{parser::parse_source_named, semantic::check};
fn check_body(body: &str) -> Vec<harc::semantic::Diagnostic> {
    let source = format!("function take_u8(x: uint<8>)\nend function take_u8\nfunction take_s8(x: sint<8>)\nend function take_s8\nfunction test_scalars()\n{body}\nend function test_scalars\n");
    check(&[parse_source_named("scalars.harc", &source).unwrap()])
}
#[test]
fn rejects_width_signedness_and_exact_fit_at_calls() {
    for (body, expected) in [
        ("let a : uint<16> = 1\ntake_u8(a)", "narrowing"),
        ("let a : sint<8> = 1\ntake_u8(a)", "signedness mismatch"),
        ("take_u8(256)", "does not fit"),
        ("take_s8(128)", "does not fit"),
        ("take_u8(~0)", "does not fit"),
        ("let a : uint<8> = 1\ntake_u8(a + 1)", "9-bit"),
        ("let a : uint<8> = 1\ntake_u8(a * a)", "16-bit"),
        (
            "let a : sint<8> = 1\nlet b : uint<8> = 1\nlet c = a + b",
            "mixes signed and unsigned operands",
        ),
        ("let a : uint<8> = 1\nassert a == 300", "does not fit"),
    ] {
        let errors = check_body(body);
        assert!(
            errors.iter().any(|e| e.message.contains(expected)),
            "{body}: {errors:?}"
        );
    }
}
#[test]
fn accepts_explicit_conversions_and_exact_wide_values() {
    let errors=check_body("let a : uint<8> = 1\ntake_u8((a + 1).trunc<8>())\ntake_u8(a +% 1)\ntake_s8(a as sint<8>)\nlet huge : uint<256> = 0x100000000000000000000000000000000\nlet s : sint<256> = -0x100000000000000000000000000000000\nlet larger = huge * huge\nlet copy : uint<512> = larger\nlet w : uint<128> = 3 << 63");
    assert!(errors.is_empty(), "{errors:?}");
}
#[test]
fn inferred_width_survives_local_and_aggregate_accesses() {
    let errors=check_body("let a : uint<8> = 1\nlet carried = a + 1\ntake_u8(carried)\nlet vector : Vec<uint<16>, 2>\ntake_u8(vector[0])\nlet q : queue<uint<16>>\ntake_u8(q.front())\nq.push(65536)");
    assert_eq!(errors.len(), 4, "{errors:?}");
}
#[test]
fn checks_returns_fields_and_assignments() {
    let source="function bad(a: uint<8>) -> uint<8>\nreturn a + 1\nend function bad\nagent A\nvalue : uint<8> default 300\nfunction set(a: uint<16>)\nvalue = a\nend function set\nend agent A\n";
    let errors = check(&[parse_source_named("returns.harc", source).unwrap()]);
    assert_eq!(errors.len(), 3, "{errors:?}");
}
#[test]
fn constants_and_parameter_dimensions_preserve_precise_values() {
    let source="const W : uint<32> = 32'h8\nconst K = 256\nfunction take(x: uint<W>)\nend function take\nfunction f()\ntake(K)\nend function f\n";
    let errors = check(&[parse_source_named("constants.harc", source).unwrap()]);
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(errors[0].message.contains("does not fit"));
}
#[test]
fn literal_arithmetic_is_exact_and_invalid_evaluation_is_reported() {
    for body in [
        "let v : uint<64> = 3 << 63",
        "let v : uint<8> = 1 / 0",
        "let v : uint<64> = 1 << 1025",
    ] {
        let errors = check_body(body);
        assert!(!errors.is_empty(), "{body}");
    }
}
#[test]
fn sized_literals_do_not_erase_declared_width() {
    let errors = check_body("take_u8(16'h1)");
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(errors[0].message.contains("16-bit"));
}
#[test]
fn conditional_literals_preserve_sign_and_fit() {
    for body in [
        "let x : uint<8> = true ? -1 : 1",
        "let a : uint<8> = 1\ntake_u8(true ? a : -1)",
        "let x : uint<8> = true ? 1 : 300",
    ] {
        assert!(!check_body(body).is_empty(), "{body}");
    }
    assert!(check_body("let x : uint<8> = true ? 1 : 200").is_empty());
}
#[test]
fn package_constants_and_membership_are_checked() {
    let source="package P\nconst X : uint<8> = 1\nfunction f(a: uint<8>) -> uint<8>\nreturn a + X\nend function f\nend package P\n";
    let errors = check(&[parse_source_named("package.harc", source).unwrap()]);
    assert!(
        errors.iter().any(|d| d.message.contains("9-bit")),
        "{errors:?}"
    );
    assert!(!check_body("let a : uint<8> = 1\nassert a in {1,300}").is_empty());
}
#[test]
fn invalid_scalar_dimensions_are_diagnosed() {
    for width in ["0", "1025", "MissingWidth"] {
        let source = format!("function f(a: uint<{width}>)\nend function f\n");
        let errors = check(&[parse_source_named("width.harc", &source).unwrap()]);
        assert!(errors.iter().any(|d| d.code == "E_WIDTH"), "{errors:?}");
    }
}
#[test]
fn pure_helper_constants_remain_supported() {
    let source="function value() -> uint<8>\nreturn 255\nend function value\nconst MAX_VALUE : uint<8> = value()\nfunction f()\nlet x : uint<8> = MAX_VALUE\nend function f\n";
    let errors = check(&[parse_source_named("helper.harc", source).unwrap()]);
    assert!(errors.is_empty(), "{errors:?}");
}
#[test]
fn unary_conditional_alternatives_and_literal_only_inference() {
    for body in [
        "let x : uint<8> = -(true ? 1 : 2)",
        "let x : uint<8> = ~(true ? 1 : 2)",
        "let x = true ? 1 : 2",
    ] {
        assert!(!check_body(body).is_empty(), "{body}");
    }
    assert!(check_body("let x : sint<8> = -(true ? 1 : 2)").is_empty());
}
#[test]
fn packaged_signature_dimensions_resolve_in_declaration_scope() {
    let src="package P\nconst W : uint<32> = 8\nfunction f(a: uint<W>)\nend function f\nend package P\nfunction caller()\nP.f(256)\nend function caller\n";
    let errors = check(&[parse_source_named("package.harc", src).unwrap()]);
    assert!(
        errors.iter().any(|e| e.message.contains("does not fit")),
        "{errors:?}"
    );
}
#[test]
fn constant_short_circuit_does_not_evaluate_unreachable_arithmetic() {
    let src = "const SAFE : uint<8> = true ? 1 : 1 / 0\n";
    let errors = check(&[parse_source_named("lazy.harc", src).unwrap()]);
    assert!(errors.is_empty(), "{errors:?}");
}
#[test]
fn sized_constant_literals_follow_constant_value_rules() {
    let src = "const SMALL : uint<8> = 32'h8\n";
    let errors = check(&[parse_source_named("constant.harc", src).unwrap()]);
    assert!(errors.is_empty(), "{errors:?}");
}

#[test]
fn aggregate_arguments_require_exact_scalar_element_shapes() {
    for (element, expected_errors) in [("uint<8>", 1), ("sint<16>", 1), ("uint<16>", 0)] {
        let source = format!("function take(x: Vec<uint<16>, 2>)\nend function take\nfunction f()\nlet v : Vec<{element}, 2>\ntake(v)\nend function f\n");
        let errors = check(&[parse_source_named("aggregate.harc", &source).unwrap()]);
        assert_eq!(errors.len(), expected_errors, "{element}: {errors:?}");
    }
}

#[test]
fn signed_wrapping_operands_produce_unsigned_residues() {
    let errors = check_body("let a : sint<8> = -1\nlet b : sint<8> = 2\ntake_u8(a +% b)\ntake_u8(a -% b)\ntake_u8(a *% b)\ntake_u8(-1 +% -2)");
    assert!(errors.is_empty(), "{errors:?}");
}

#[test]
fn temporal_builtins_remain_valid_source_calls() {
    let errors = check_body("let a : uint<8> = 1\nassert past(a) == 1\nassert rose(a)\nassert fell(a)\nassert stable(a)");
    assert!(errors.is_empty(), "{errors:?}");
}

#[test]
fn negated_sized_literals_have_signed_width_and_exact_fit() {
    let errors = check_body("let negative = -8'd1\ntake_s8(negative)\ntake_s8(-8'd128)\nlet parenthesized : sint<8> = -(8'd1)");
    assert!(errors.is_empty(), "{errors:?}");
    let errors = check_body("take_s8(-8'd129)");
    assert!(
        errors.iter().any(|e| e.message.contains("does not fit")),
        "{errors:?}"
    );
}
