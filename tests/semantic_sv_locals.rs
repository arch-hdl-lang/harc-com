use harc::{parser::parse_source_named, semantic};

fn checks(body: &str, sv: bool) -> Vec<semantic::Diagnostic> {
    let source = format!("function take(x: uint<8>)\nend function take\nfunction test_local()\n{body}\nend function test_local\n");
    let files = [parse_source_named("sv-locals.harc", &source).unwrap()];
    if sv {
        semantic::check_sv_integer_locals(&files)
    } else {
        semantic::check(&files)
    }
}

#[test]
fn only_sv_local_stores_defer_narrowing() {
    let body = "let count : uint<8> = 0\ncount = count + 1\nlet narrow : uint<8> = count + 1";
    let legacy = checks(body, false);
    assert_eq!(legacy.len(), 2, "{legacy:?}");
    assert!(legacy.iter().all(|e| e.message.contains("narrowing")));
    let sv = checks(body, true);
    assert!(sv.is_empty(), "{sv:?}");
}

#[test]
fn sv_local_mode_retains_call_name_width_and_operation_checks() {
    for (body, expected) in [
        ("let count : uint<8> = 0\ntake(count + 1)", "narrowing"),
        ("let count : uint<8> = missing", "missing"),
        ("let count : uint<0> = 0", "scalar width"),
        (
            "let a : uint<8> = 1\nlet b : sint<8> = 1\nlet c : uint<8> = a + b",
            "mixes signed",
        ),
        ("take(\"text\")", "argument"),
    ] {
        let errors = checks(body, true);
        assert!(
            errors.iter().any(|e| e.message.contains(expected)),
            "{body}: {errors:?}"
        );
    }
}

#[test]
fn sv_local_mode_retains_field_store_checks() {
    let source = "struct R\n x : uint<8>\nend struct R\nfunction f()\n let r : R\n let wide : uint<16> = 1\n r.x = wide\nend function f\n";
    let files = [parse_source_named("fields.harc", source).unwrap()];
    let errors = semantic::check_sv_integer_locals(&files);
    assert!(
        errors.iter().any(|e| e.message.contains("narrowing")),
        "{errors:?}"
    );
}
