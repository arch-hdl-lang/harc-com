//! Shared C++ preference setup for the TBIR and retiring native renderers.

use super::render_support::c_ident;
use crate::ast::{Expr, ExprKind, UnaryOp};
use std::fmt::Write;

pub(crate) struct PreferenceField<'a> {
    pub name: &'a str,
    pub signed: bool,
    pub width: u32,
    pub independent_range: Option<(i128, i128)>,
}

/// Prove that literal bounds agree with the field domain and Z3's literal
/// carriers. Sized literals and expressions with evaluation rules beyond a
/// single sign are deliberately left to the incremental solver.
pub(crate) fn independent_range(
    lo: &Expr,
    hi: &Expr,
    width: u32,
    signed: bool,
    solver_width: u32,
) -> Option<(i128, i128)> {
    fn unsigned_literal(expr: &Expr) -> Option<u64> {
        match &*expr.kind {
            ExprKind::Paren(inner) => unsigned_literal(inner),
            ExprKind::Int(text) => {
                let text = text.replace('_', "");
                match text.get(..2) {
                    Some("0x" | "0X") => u64::from_str_radix(&text[2..], 16).ok(),
                    Some("0b" | "0B") => u64::from_str_radix(&text[2..], 2).ok(),
                    _ if (text == "0" || !text.starts_with('0'))
                        && text.bytes().all(|ch| ch.is_ascii_digit()) =>
                    {
                        text.parse().ok()
                    }
                    _ => None,
                }
            }
            _ => None,
        }
    }
    fn bound(expr: &Expr, solver_width: u32) -> Option<i128> {
        match &*expr.kind {
            ExprKind::Paren(inner) => bound(inner, solver_width),
            ExprKind::Unary {
                op: UnaryOp::Neg,
                expr,
            } => {
                let magnitude = unsigned_literal(expr)?;
                (magnitude <= (1u64 << 63) && solver_width == 64).then_some(-i128::from(magnitude))
            }
            _ => {
                let value = unsigned_literal(expr)?;
                (solver_width == 64 || value <= i64::MAX as u64).then_some(i128::from(value))
            }
        }
    }

    if width == 0 || width > solver_width || solver_width < 64 || (signed && width > 64) {
        return None;
    }
    let (min, max) = if signed {
        let half = 1i128 << (width - 1);
        (-half, half - 1)
    } else {
        (0, (1i128 << width.min(64)) - 1)
    };
    let (lo, hi) = (bound(lo, solver_width)?, bound(hi, solver_width)?);
    (min <= lo && lo <= hi && hi <= max).then_some((lo, hi))
}

fn range_literal(value: i128, signed: bool) -> String {
    if value == i64::MIN as i128 {
        "(-9223372036854775807LL - 1)".into()
    } else if signed {
        format!("{value}LL")
    } else {
        format!("{value}ULL")
    }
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
/// and owns the final retry and uniqueness-recovery scopes.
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
    let mut range_checks = Vec::new();
    let mut all_independent = true;
    for field in fields {
        let name = c_ident(field.name);
        let preference = format!("_pref_{cache_tag}_{name}");
        if let Some((lo, hi)) = field.independent_range {
            let lo = range_literal(lo, field.signed);
            let hi = range_literal(hi, field.signed);
            range_checks.push(format!(
                "(static_cast<decltype({preference})>({lo}) <= {preference} && {preference} <= static_cast<decltype({preference})>({hi}))"
            ));
        } else {
            all_independent = false;
        }
        let value = solver_bv_value_call(&preference, field.signed, field.width, solver_width);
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
    let batch = all_independent && !range_checks.is_empty();
    if batch {
        writeln!(out, "{pad}bool _harc_preferences_rejected = false;").unwrap();
        writeln!(out, "{pad}z3::check_result _r = z3::unknown;").unwrap();
        writeln!(out, "{pad}if ({}) {{", range_checks.join(" && ")).unwrap();
        writeln!(
            out,
            "{pad}    harc_z3_assert_preferences(_s, _harc_preferences, {rotation});"
        )
        .unwrap();
        writeln!(out, "{pad}    _r = _s.check();").unwrap();
        writeln!(
            out,
            "{pad}    if (_r != z3::sat) {{ _s.pop(); _s.push(); }}"
        )
        .unwrap();
        writeln!(out, "{pad}}}").unwrap();
        writeln!(out, "{pad}if (_r != z3::sat) {{").unwrap();
        writeln!(out, "{pad}    _harc_preferences_rejected = harc_z3_incremental_preferences(_s, _harc_preferences, {rotation});").unwrap();
    } else {
        writeln!(out, "{pad}bool _harc_preferences_rejected = harc_z3_incremental_preferences(_s, _harc_preferences, {rotation});").unwrap();
    }
    if let Some(state) = coverage_state {
        let pad = if batch {
            format!("{pad}    ")
        } else {
            pad.clone()
        };
        writeln!(out, "{pad}if (_harc_preferences_rejected) harc_rt::random::harc_auto_cov_defer_selected(_auto_cov_plan_{cache_tag}, {state}, _auto_cov_selection_{cache_tag});").unwrap();
    }
    if batch {
        writeln!(out, "{pad}    _r = _s.check();").unwrap();
        writeln!(out, "{pad}}}").unwrap();
    } else {
        writeln!(out, "{pad}auto _r = _s.check();").unwrap();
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

#[cfg(test)]
mod tests {
    use super::*;

    fn literal(value: &str) -> Expr {
        Expr::new(ExprKind::Int(value.into()), Default::default())
    }

    #[test]
    fn only_exactly_representable_literal_intervals_are_eligible() {
        let zero = literal("0");
        assert_eq!(
            independent_range(&zero, &literal("7"), 200, false, 200),
            Some((0, 7))
        );
        assert_eq!(
            independent_range(&zero, &literal("0xffffffffffffffff"), 64, false, 64),
            Some((0, i128::from(u64::MAX)))
        );
        let min = Expr::new(
            ExprKind::Unary {
                op: UnaryOp::Neg,
                expr: literal("9223372036854775808"),
            },
            Default::default(),
        );
        assert_eq!(
            independent_range(&min, &zero, 64, true, 64),
            Some((i128::from(i64::MIN), 0))
        );
        assert_eq!(independent_range(&min, &zero, 64, true, 128), None);
        assert_eq!(
            independent_range(&zero, &literal("0xffffffffffffffff"), 64, false, 128),
            None
        );
        for bound in ["8'd7", "07", "256"] {
            assert_eq!(
                independent_range(&zero, &literal(bound), 8, false, 64),
                None
            );
        }
        assert_eq!(independent_range(&literal("7"), &zero, 8, false, 64), None);
    }
}
