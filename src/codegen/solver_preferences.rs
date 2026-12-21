//! Shared C++ preference setup for the TBIR and retiring native renderers.

use super::render_support::c_ident;
use std::fmt::Write;

pub(crate) struct PreferenceField<'a> {
    pub name: &'a str,
    pub signed: bool,
    pub width: u32,
}

pub(crate) fn solver_bv_value_call(
    value: &str,
    signed: bool,
    value_width: u32,
    solver_width: u32,
) -> String {
    if signed {
        format!("harc_z3_bv_signed_value(_ctx, {value}, {value_width}, {solver_width})")
    } else {
        format!("harc_z3_bv_value(_ctx, {value}, {solver_width})")
    }
}

/// Emit the preference frame and incremental feasibility calls. The caller
/// supplies fields in sampling order after filtering pinned/non-random fields,
/// and owns the final check and uniqueness-recovery scopes.
pub(crate) fn emit_preference_setup<'a>(
    out: &mut String,
    depth: usize,
    fields: impl IntoIterator<Item = PreferenceField<'a>>,
    cache_tag: &str,
    solver_width: u32,
    explicit_order: bool,
    coverage_state: Option<&str>,
) {
    let pad = "    ".repeat(depth);
    writeln!(
        out,
        "{pad}_s.push();   // seeded candidate preferences (free fields only)"
    )
    .unwrap();
    writeln!(out, "{pad}z3::expr_vector _harc_preferences(_ctx);").unwrap();
    for field in fields {
        let name = c_ident(field.name);
        let value = solver_bv_value_call(
            &format!("_pref_{cache_tag}_{name}"),
            field.signed,
            field.width,
            solver_width,
        );
        writeln!(
            out,
            "{pad}_harc_preferences.push_back(_z_{name} == {value});"
        )
        .unwrap();
    }
    // Explicit solve-order hints override default round-robin scheduling.
    let rotation = if explicit_order {
        "0"
    } else {
        "_harc_rt_iteration"
    };
    writeln!(out, "{pad}bool _harc_preferences_rejected = harc_z3_incremental_preferences(_s, _harc_preferences, {rotation});").unwrap();
    if let Some(state) = coverage_state {
        writeln!(out, "{pad}if (_harc_preferences_rejected) harc_rt::random::harc_auto_cov_defer_selected(_auto_cov_plan_{cache_tag}, {state}, _auto_cov_selection_{cache_tag});").unwrap();
    }
}

/// Conservative static-assertion classifier. Unrecognized forms stay call-local;
/// leaves must resolve to solver variables or compile-time constants, never captures.
pub(crate) fn solver_static_expr(
    expr: &crate::ast::Expr,
    leaf: &dyn Fn(&crate::ast::Expr) -> bool,
) -> bool {
    use crate::ast::ExprKind;
    let recur = |e| solver_static_expr(e, leaf);
    match &*expr.kind {
        ExprKind::Int(_) | ExprKind::Bool(_) => true,
        ExprKind::Ident(_) | ExprKind::Field { .. } | ExprKind::Call { .. } => leaf(expr),
        ExprKind::Index { target, index } => recur(target) && recur(index),
        ExprKind::ForEachConstraint { var, iter, body } => {
            recur(iter)
                && body.iter().all(|clause| {
                    solver_static_expr(clause, &|e| {
                        matches!(&*e.kind, ExprKind::Ident(id) if id.name == var.name) || leaf(e)
                    })
                })
        }
        ExprKind::Unary { expr, .. } | ExprKind::Paren(expr) => recur(expr),
        ExprKind::Binary { lhs, rhs, .. } => recur(lhs) && recur(rhs),
        ExprKind::Ternary {
            cond,
            then_branch,
            else_branch,
        } => recur(cond) && recur(then_branch) && recur(else_branch),
        ExprKind::Membership { expr, set } => recur(expr) && recur(set),
        ExprKind::RangeLit { lo, hi, .. } => {
            lo.as_ref().is_none_or(recur) && hi.as_ref().is_none_or(recur)
        }
        ExprKind::SetLit(items) => items.iter().all(recur),
        _ => false,
    }
}
