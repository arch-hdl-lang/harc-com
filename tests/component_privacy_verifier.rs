use harc::{component_privacy, parser::parse_source_named};
const TYPES: &str = "agent Vault\n private count : uint<8> default 1\n private incoming : event<uint<8>>\n private hookable change(v: uint<8>)\n end change\nend agent Vault\n";
fn parse(s: &str) -> harc::ast::SourceFile {
    parse_source_named("privacy-verifier.harc", s).unwrap()
}
#[test]
fn private_event_emission_is_access() {
    let s =
        format!("{TYPES}\ntest T\n let v : Vault\n run\n emit v.incoming(1)\n end run\nend test T");
    let e = component_privacy::validate(&[parse(&s)]).expect_err("private event emission");
    assert!(e.message.contains("Vault.incoming"), "{e:?}");
}
#[test]
fn temporal_count_expressions_are_checked() {
    for variant in 0..3 {
        // Inject a parsed expression into a regular condition so each AST count
        // form is covered independently of temporal backend support.
        let mut file = parse(&format!(
            "{TYPES}\ntest T\n let v : Vault\n run\n assert true\n end run\nend test T"
        ));
        use harc::ast::{Expr, ExprKind, HashCount};
        let member = harc::parser::parse_expr_fragment_complete("v.count").unwrap();
        let truth = harc::parser::parse_expr_fragment_complete("true").unwrap();
        let span = member.span;
        let count = HashCount::Const(member);
        let kind = match variant {
            0 => ExprKind::HashHash { count, expr: truth },
            1 => ExprKind::SeqRepeat { count, expr: truth },
            _ => ExprKind::CoverArrow {
                lhs: truth.clone(),
                rhs: truth,
                count: Some(count),
            },
        };
        let expr = Expr::new(kind, span);
        let mut replaced = false;
        if let harc::ast::Item::Test(t) = file.items.last_mut().unwrap() {
            for item in &mut t.items {
                let block = match item {
                    harc::ast::TestItem::Phase(_, block) => Some(block),
                    harc::ast::TestItem::Scope(scope) => scope.run.as_mut(),
                    _ => None,
                };
                if let Some(block) = block {
                    if let harc::ast::StmtKind::Assert(a) = &mut block.stmts[0].kind {
                        a.expr = Some(expr.clone());
                        replaced = true;
                    }
                }
            }
        }
        assert!(replaced, "test must exercise temporal expression");
        let e = component_privacy::validate(&[file]).expect_err("private temporal count");
        assert!(e.message.contains("Vault.count"), "{e:?}");
    }
}

#[test]
fn instantiated_covergroup_hook_cannot_access_private_method() {
    let coverage = "covergroup Cov @(v.change(x) post)\n cp : cover x\nend covergroup Cov\n";
    for test in [
        "test T\n let v : Vault\n let cov : Cov\nend test T",
        "test T\n let actual : Vault\n let v = actual\n let cov : Cov\nend test T",
        "testbench Tb\n v : Vault\n cov : Cov\nend testbench Tb\nimpl T for Tb\n run\n log(info, \"test\")\n end run\nend impl T",
    ] {
        let s = format!("{TYPES}\n{coverage}\n{test}");
        let error = component_privacy::validate(&[parse(&s)]).expect_err("private covergroup hook");
        assert!(error.message.contains("Vault.change"), "{error:?}");
        let public = s.replace("private hookable change", "hookable change");
        component_privacy::validate(&[parse(&public)]).expect("public hook remains usable");
    }
}

const BOUND_TYPES: &str = r#"
agent Child
    private value : uint<8>
end agent Child
agent Public
    count : uint<8>
end agent Public
testbench Tb
    dut : Top
    private count : uint<8>
    child : Child
    private hookable bump()
        count = count + 1
    end bump
end testbench Tb
"#;

#[test]
fn explicit_testbench_receiver_does_not_grant_private_access() {
    for (body, member) in [
        ("_tb.count = 3", "Tb.count"),
        ("let n = _tb.count", "Tb.count"),
        ("_tb.child.value = 3", "Child.value"),
        ("_tb.bump()", "Tb.bump"),
        ("on _tb.bump pre\n log(info, \"hook\")\nend on", "Tb.bump"),
    ] {
        let source = format!("{BOUND_TYPES}\nimpl T for Tb\n run\n {body}\n end run\nend impl T");
        let file = parse(&source);
        let error = component_privacy::validate(&[file.clone()]).expect_err(body);
        assert!(error.message.contains(member), "{error:?}");
        assert!(harc::ir::lower::lower_program(&file).is_err());
    }
}

#[test]
fn explicit_testbench_receiver_in_extensions_and_local_shadows() {
    let source = format!("{BOUND_TYPES}\nimpl T for Tb\n run\n log(info, \"test\")\n end run\nend impl T\nextend T\n if true\n _tb.count = 3\n end if\nend extend T");
    let error = component_privacy::validate(&[parse(&source)])
        .expect_err("test extension cannot access private testbench field");
    assert!(error.message.contains("Tb.count"), "{error:?}");
    let shadow = format!("{BOUND_TYPES}\nimpl T for Tb\n run\n let _tb : Public\n _tb.count = 3\n end run\nend impl T");
    let error = component_privacy::validate(&[parse(&shadow)])
        .expect_err("bound receiver is reserved by lowering");
    assert!(error.message.contains("reserved"), "{error:?}");
    let ordinary = format!(
        "{BOUND_TYPES}\ntest T\n run\n let _tb : Public\n _tb.count = 3\n end run\nend test T"
    );
    component_privacy::validate(&[parse(&ordinary)])
        .expect("ordinary test local has no synthetic receiver");
}

#[test]
fn property_expansion_checks_definition_access_in_use_site_scope() {
    for (definition, assertion) in [
        ("cover sequence Secret = v.count == 1", "cover Secret"),
        (
            "property Secret\n v.count == 1\nend property Secret",
            "assert Secret",
        ),
        (
            "property Secret(x: Vault)\n x.count == 1\nend property Secret",
            "assert Secret(v)",
        ),
        (
            "pseq Seq\n v.count == 1\nend pseq Seq\nproperty Secret\n Seq\nend property Secret",
            "assert Secret",
        ),
    ] {
        let source = format!("{TYPES}\n{definition}\ntest T\n let v : Vault\n run\n {assertion}\n end run\nend test T");
        let err = component_privacy::validate(&[parse(&source)])
            .expect_err("property cannot access private data");
        assert!(err.message.contains("Vault.count"), "{err:?}");
        let public = source.replace("private count", "count");
        component_privacy::validate(&[parse(&public)]).expect("public property is allowed");
    }
}

#[test]
fn global_property_does_not_gain_component_caller_rights() {
    let source = "property Secret\n self.count == 1\nend property Secret\nagent Vault\n private count : uint<8>\n function run_it()\n assert Secret\n end function run_it\nend agent Vault";
    let err = component_privacy::validate(&[parse(source)])
        .expect_err("global definition remains external");
    assert!(err.message.contains("Vault.count"), "{err:?}");
}

#[test]
fn component_members_shadow_global_template_names() {
    let source = "property Secret\n self.count == 1\nend property Secret\nagent Vault\n private count : uint<8>\n Secret : uint<8>\n function value() -> uint<8>\n return Secret\n end function value\nend agent Vault";
    component_privacy::validate(&[parse(source)]).expect("member access is not property expansion");
}

#[test]
fn bound_receiver_is_reserved_at_every_binding_site() {
    let definitions = format!("{BOUND_TYPES}\nagent Source\n hookable receive(_tb: uint<8>)\n end receive\nend agent Source\nproperty Check(_tb: uint<8>)\n _tb == 0\nend property Check\npseq Seq(_tb: uint<8>)\n _tb == 0\nend pseq Seq\ntransaction Packet\n items : list<uint<8>>\nend transaction Packet\n");
    for body in [
        "for _tb in 0 .. 0\n _tb.count = 3\nend for",
        "let src : Source\non src.receive(_tb) post\n _tb.count = 3\nend on",
        "let src : Source\non src.receive post\n _tb.count = 3\nend on",
        "assert Check(0)",
        "assert Seq(0)",
        "let p : Packet\nrandomize(p) with\n for _tb in p.items\n _tb > 0\n end for\nend randomize",
    ] {
        let source = format!("{definitions}\nimpl T for Tb\n run\n {body}\n end run\nend impl T");
        let file = parse(&source);
        let error = component_privacy::validate(&[file.clone()]).expect_err(body);
        assert!(error.message.contains("reserved"), "{body}: {error:?}");
        let error = harc::ir::lower::lower_program(&file).unwrap_err();
        assert!(
            format!("{error:?}").contains("reserved"),
            "{body}: {error:?}"
        );
        let error = harc::codegen::cpp_tb::emit(&file).unwrap_err();
        assert!(error.to_string().contains("reserved"), "{body}: {error:?}");
        let ordinary = format!("{definitions}\ntest T\n run\n {body}\n end run\nend test T");
        component_privacy::validate(&[parse(&ordinary)])
            .expect("unbound test has no reserved receiver");
    }
}

#[test]
fn bound_receiver_is_reserved_in_extensions_and_coverage_payloads() {
    let source = format!("{BOUND_TYPES}\nimpl T for Tb\nend impl T\nextend T\nfor _tb in 0 .. 0\n _tb.count = 3\nend for\nend extend T");
    let error = component_privacy::validate(&[parse(&source)]).unwrap_err();
    assert!(error.message.contains("reserved"), "{error:?}");
    let source = format!("{BOUND_TYPES}\nagent Source\n hookable receive(v: uint<8>)\n end receive\nend agent Source\ncovergroup Cov @(src.receive(_tb) post)\n cp : cover _tb\nend covergroup Cov\nimpl T for Tb\n let src : Source\n let cov : Cov\nend impl T");
    let error = component_privacy::validate(&[parse(&source)]).unwrap_err();
    assert!(error.message.contains("reserved"), "{error:?}");
}
