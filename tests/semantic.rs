use harc::{
    parser::parse_source_named,
    semantic::{check, Diagnostic},
};
fn errors(src: &str) -> Vec<Diagnostic> {
    check(&[parse_source_named("test.harc", src).unwrap()])
}
#[test]
fn named_argument_binding_and_recovery() {
    let ds = errors("function f(a: uint<8>, b: uint<8>)\nend function f\nfunction caller()\n f(a=1, a=2)\n f(a=1, typo=2)\nend function caller\n");
    assert_eq!(
        ds.iter().filter(|d| d.code == "E_ARGUMENT_BINDING").count(),
        2,
        "{ds:?}"
    );
    assert_eq!(
        ds.iter().filter(|d| d.code == "E_ARITY").count(),
        2,
        "{ds:?}"
    );
}
#[test]
fn lexical_shadowing_does_not_resolve_global_function() {
    let ds = errors("function f(a: uint<8>)\nend function f\nfunction caller()\n let f : uint<8> = 1\n f(1)\nend function caller\n");
    assert_eq!(ds.len(), 1, "{ds:?}");
    assert_eq!(ds[0].code, "E_NOT_CALLABLE");
}
#[test]
fn forward_calls_and_block_scope() {
    let ds = errors("function caller()\n f(1)\n if true\n let block_local : uint<8> = 1\n end if\n let x = block_local\nend function caller\nfunction f(a: uint<8>)\nend function f\n");
    assert_eq!(ds.len(), 1, "{ds:?}");
    assert!(ds[0].message.contains("block_local"));
}
#[test]
fn package_functions_are_qualified() {
    let ds = errors("package P\n function f(a: uint<8>)\n end function f\nend package P\npackage Q\n function f()\n end function f\nend package Q\nfunction caller()\n P.f(1)\n Q.f()\nend function caller\n");
    assert!(ds.is_empty(), "{ds:?}");
}
#[test]
fn handler_body_accumulates_errors() {
    let ds = errors("function f(a: uint<8>, b: uint<8>)\nend function f\ntest T\n on 1 cycles\n let x = absent + 1\n f(1)\n end on\nend test T\n");
    assert_eq!(ds.len(), 2, "{ds:?}");
    assert!(ds.iter().any(|d| d.code == "E_NAME"));
    assert!(ds.iter().any(|d| d.code == "E_ARITY"));
}
#[test]
fn aggregate_arguments_are_checked() {
    let ds = errors("function f(a: Vec<uint<8>, 2>)\nend function f\nfunction caller()\n let a : Vec<uint<8>, 3>\n f(a)\nend function caller\n");
    assert_eq!(ds.len(), 1, "{ds:?}");
    assert_eq!(ds[0].code, "E_ARGUMENT_TYPE");
}
#[test]
fn error_type_suppresses_argument_cascade() {
    let ds = errors("function f(a: string)\nend function f\nfunction caller()\n f(absent + 1)\nend function caller\n");
    assert_eq!(ds.len(), 1, "{ds:?}");
    assert_eq!(ds[0].code, "E_NAME");
}
#[test]
fn method_and_sequence_arity_are_checked() {
    let ds = errors("agent A\n hookable f(a: uint<8>)\n end f\nend agent A\ntseq send_items(a: uint<8>)\nend tseq send_items\ntest T\n let a : A\n run\n a.f()\n send_items()\n end run\nend test T\n");
    assert_eq!(ds.len(), 2, "{ds:?}");
    assert!(ds.iter().all(|d| d.code == "E_ARITY"));
}
#[test]
fn equivalent_vector_dimensions_and_boolean_comparisons() {
    let ds = errors("function f(a: Vec<uint<8>, 2>, b: bool)\nend function f\nfunction caller()\n let a : Vec<uint<8>, 0x2>\n f(a, \"a\" == \"b\")\nend function caller\n");
    assert!(ds.is_empty(), "{ds:?}");
}
#[test]
fn unknown_component_method_is_an_error() {
    let ds = errors("agent A\n function f()\n end function f\nend agent A\ntest T\n let a : A\n run\n a.typo()\n end run\nend test T\n");
    assert_eq!(ds.len(), 1, "{ds:?}");
    assert_eq!(ds[0].code, "E_MEMBER");
}
#[test]
fn spelling_suggestion_uses_visible_names() {
    let ds = errors("function f(payload: uint<8>)\n let x = paylod\nend function f\n");
    assert_eq!(ds.len(), 1, "{ds:?}");
    assert!(ds[0].message.contains("did you mean `payload`"));
}
#[test]
fn direct_component_extension_signatures_are_visible() {
    let ds = errors("agent A\nend agent A\nextend A\n hookable f(a: uint<8>)\n end f\nend extend A\ntest T\n let a : A\n run\n a.f(1)\n a.f()\n end run\nend test T\n");
    assert_eq!(ds.len(), 1, "{ds:?}");
    assert_eq!(ds[0].code, "E_ARITY");
    assert!(ds[0].declaration.is_some());
}
#[test]
fn package_extension_activation_is_local_to_the_applying_test() {
    let ds = errors("agent A\nend agent A\npackage P\n extend A\n hookable f(a: uint<8>)\n end f\n end extend A\nend package P\ntest Active\n apply P\n let a : A\n run\n a.f(1)\n a.f()\n end run\nend test Active\ntest Inactive\n let a : A\n run\n a.f(1)\n end run\nend test Inactive\n");
    assert_eq!(ds.len(), 2, "{ds:?}");
    assert_eq!(ds[0].code, "E_ARITY");
    assert_eq!(ds[1].code, "E_MEMBER");
}
