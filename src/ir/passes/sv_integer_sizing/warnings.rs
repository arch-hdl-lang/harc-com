use super::{AstExpr, ExprKind, SizingWarning, SourceId};
use crate::ir::integer_semantics::{constant_bits, TypedExpr, TypedExprKind};
use crate::ir::{BinOp, UnOp};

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
            if matches!(op, BinOp::Shl | BinOp::Shr | BinOp::Ashr) {
                let width = node.ty.width;
                if let Some(count) = constant_bits(b).filter(|&count| count >= u128::from(width)) {
                    let result = if *op == BinOp::Ashr && a.ty.signed {
                        "the result is filled with the sign bit"
                    } else {
                        "the result is zero"
                    };
                    warn(rhs, "SV-OVERSHIFT", format!(
                        "shift count {count} reaches or exceeds the effective {width}-bit width; {result}"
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
            op: crate::ast::BinaryOp::Shl | crate::ast::BinaryOp::Shr | crate::ast::BinaryOp::Ashr,
            ..
        }
    ) && matches!(
        op.kind,
        TypedExprKind::Binary(BinOp::Shl | BinOp::Shr | BinOp::Ashr, ..)
    ) && width > op.ty.width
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
