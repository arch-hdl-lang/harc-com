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
