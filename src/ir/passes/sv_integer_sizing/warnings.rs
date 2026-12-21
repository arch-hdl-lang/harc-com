use super::{AstExpr, ExprKind, SizingWarning, SourceId};
use crate::ir::integer_semantics::{Conversion, TypedExpr, TypedExprKind};
use crate::ir::{BinOp, Expr, UnOp};

fn unconverted(mut expr: &TypedExpr) -> &TypedExpr {
    while let TypedExprKind::Convert(_, inner) = &expr.kind {
        expr = inner;
    }
    expr
}

fn unparenthesized(mut expr: &AstExpr) -> &AstExpr {
    while let ExprKind::Paren(inner) = expr.kind.as_ref() {
        expr = inner;
    }
    expr
}

fn mask(width: u32) -> Option<u128> {
    match width {
        1..=127 => Some((1u128 << width) - 1),
        128 => Some(u128::MAX),
        _ => None,
    }
}

// Evaluate the supported constant count expressions as typed bit patterns.
// The resolver has already reinterpreted the shift count as unsigned.
fn constant_bits(expr: &TypedExpr) -> Option<u128> {
    let value = match &expr.kind {
        TypedExprKind::Leaf(Expr::Literal { value, .. }) => u128::from(*value),
        TypedExprKind::Convert(op, inner) => {
            let value = constant_bits(inner)?;
            if *op == Conversion::SignExtend && value & (1 << (inner.ty.width - 1)) != 0 {
                value | !mask(inner.ty.width)?
            } else {
                value
            }
        }
        TypedExprKind::Unary(UnOp::Neg, inner) => constant_bits(inner)?.wrapping_neg(),
        TypedExprKind::Unary(UnOp::BitNot, inner) => !constant_bits(inner)?,
        TypedExprKind::Binary(op, lhs, rhs) => {
            let (lhs, rhs) = (constant_bits(lhs)?, constant_bits(rhs)?);
            match op {
                BinOp::Add => lhs.wrapping_add(rhs),
                BinOp::Sub => lhs.wrapping_sub(rhs),
                BinOp::Mul => lhs.wrapping_mul(rhs),
                BinOp::BitOr => lhs | rhs,
                BinOp::BitAnd => lhs & rhs,
                BinOp::BitXor => lhs ^ rhs,
                BinOp::Shl if rhs < 128 => lhs << rhs,
                BinOp::Shr if rhs < 128 => lhs >> rhs,
                BinOp::Shl | BinOp::Shr => 0,
                _ => return None,
            }
        }
        _ => return None,
    };
    Some(value & mask(expr.ty.width)?)
}

pub(super) fn inspect(
    source: &AstExpr,
    typed: &TypedExpr,
    source_id: SourceId,
    natural_width: &impl Fn(&AstExpr) -> Option<u32>,
    warnings: &mut Vec<SizingWarning>,
) {
    let source = unparenthesized(source);
    let node = unconverted(typed);
    let mut warn = |site: &AstExpr, code, message| {
        warnings.push(SizingWarning {
            source_id,
            span: site.span,
            code,
            message,
        });
    };
    match (source.kind.as_ref(), &node.kind) {
        (ExprKind::Binary { lhs, rhs, .. }, TypedExprKind::Binary(op, a, b)) => {
            if matches!(op, BinOp::Shl | BinOp::Shr) {
                let width = node.ty.width;
                if let Some(count) = constant_bits(b).filter(|&count| count >= u128::from(width)) {
                    warn(rhs, "SV-OVERSHIFT", format!(
                        "shift count {count} reaches or exceeds the effective {width}-bit width; the result is zero"
                    ));
                }
                if matches!(unparenthesized(lhs).kind.as_ref(), ExprKind::Int(text) if !text.contains('\''))
                    && width > unconverted(a).ty.width
                {
                    warn(lhs, "SV-UNSIZED-SHIFT", format!(
                        "unsized shift operand starts at {} bits and is evaluated at {width} bits; spell the width explicitly to document the intent",
                        unconverted(a).ty.width
                    ));
                }
            }
            inspect(lhs, a, source_id, natural_width, warnings);
            inspect(rhs, b, source_id, natural_width, warnings);
        }
        (ExprKind::Unary { expr, .. }, TypedExprKind::Unary(op, inner)) => {
            if *op == UnOp::BitNot {
                if let Some(width) = natural_width(expr).filter(|width| *width < node.ty.width) {
                    warn(source, "SV-WIDE-COMPLEMENT", format!(
                        "operand widens from {width} to {} bits before complement; the upper bits are complemented too",
                        node.ty.width
                    ));
                }
            }
            inspect(expr, inner, source_id, natural_width, warnings);
        }
        (ExprKind::Cast { expr, .. }, _) => {
            inspect_width_boundary(expr, typed, source_id, natural_width, warnings);
        }
        (ExprKind::Call { callee, .. }, _) => {
            if let ExprKind::Field { target, .. } = callee.kind.as_ref() {
                // Only explicit width methods can reach this visitor.
                inspect_width_boundary(target, typed, source_id, natural_width, warnings);
            }
        }
        (
            ExprKind::Ternary {
                cond,
                then_branch,
                else_branch,
            },
            TypedExprKind::Ternary(c, a, b),
        ) => {
            inspect(cond, c, source_id, natural_width, warnings);
            inspect(then_branch, a, source_id, natural_width, warnings);
            inspect(else_branch, b, source_id, natural_width, warnings);
        }
        _ => {}
    }
}

fn inspect_width_boundary(
    input: &AstExpr,
    typed: &TypedExpr,
    source_id: SourceId,
    natural_width: &impl Fn(&AstExpr) -> Option<u32>,
    warnings: &mut Vec<SizingWarning>,
) {
    let mut op = typed;
    let mut width = op.ty.width;
    while let TypedExprKind::Convert(_, inner) = &op.kind {
        op = inner;
        width = width.max(op.ty.width);
    }
    // The width boundary leaves the original shift as the first operation
    // beneath the conversion chain. Any widening above it happens afterward.
    if matches!(
        unparenthesized(input).kind.as_ref(),
        ExprKind::Binary {
            op: crate::ast::BinaryOp::Shl | crate::ast::BinaryOp::Shr,
            ..
        }
    ) && matches!(op.kind, TypedExprKind::Binary(BinOp::Shl | BinOp::Shr, ..))
        && width > op.ty.width
    {
        warnings.push(SizingWarning {
            source_id,
            span: input.span,
            code: "SV-WIDENED-SHIFT",
            message: format!(
                "shift is evaluated at {} bits before widening to {} bits; widening cannot recover bits lost by the shift",
                op.ty.width, width
            ),
        });
    }
    inspect(input, typed, source_id, natural_width, warnings);
}
