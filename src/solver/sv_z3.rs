//! Z3 C++ rendering of resolved SV integral clauses.

use crate::ir::integer_semantics::{Conversion, SizingError, TypedExpr, TypedExprKind};
use crate::ir::{BinOp, Expr, LocalId, UnOp};

fn bv(value: u64, width: u32) -> String {
    format!("_ctx.bv_val(static_cast<uint64_t>({value}ULL), {width})")
}

fn truth(value: &str, width: u32) -> String {
    format!("(({value}) != {})", bv(0, width))
}

/// Render unsigned bit patterns at their exact SV widths, including BV1
/// for logical results. Convert to solver Bool only in predicate positions.
pub(crate) fn predicate(
    clause: &TypedExpr,
    field: &impl Fn(LocalId, u32) -> Option<String>,
) -> Result<String, SizingError> {
    Ok(truth(&render(clause, field)?, clause.ty.width))
}

pub(crate) fn render(
    expr: &TypedExpr,
    field: &impl Fn(LocalId, u32) -> Option<String>,
) -> Result<String, SizingError> {
    let width = expr.ty.width;
    if !(1..=128).contains(&width) {
        return Err(SizingError(
            "SV constraint expression width must be in 1..=128",
        ));
    }
    let boolean = |value: &str| format!("z3::ite(({value}), {}, {})", bv(1, 1), bv(0, 1));
    Ok(match &expr.kind {
        TypedExprKind::Leaf(Expr::Literal { value, .. }) => bv(*value, width),
        TypedExprKind::Leaf(Expr::Local(id)) => {
            field(*id, width).ok_or(SizingError("SV constraint field has no solver binding"))?
        }
        TypedExprKind::Leaf(_) => return Err(SizingError("unsupported SV constraint operand")),
        TypedExprKind::Convert(op, inner) => {
            let value = render(inner, field)?;
            match op {
                Conversion::Reinterpret => value,
                Conversion::Truncate => format!("({value}).extract({}, 0)", width - 1),
                Conversion::SignExtend => format!("z3::sext({value}, {})", width - inner.ty.width),
                Conversion::ZeroExtend => format!("z3::zext({value}, {})", width - inner.ty.width),
            }
        }
        TypedExprKind::Unary(op, inner) => {
            let value = render(inner, field)?;
            match op {
                UnOp::Neg => format!("(-({value}))"),
                UnOp::BitNot => format!("(~({value}))"),
                UnOp::Not => boolean(&format!("!{}", truth(&value, inner.ty.width))),
                UnOp::BitNotHost => {
                    return Err(SizingError("unsupported SV constraint complement"))
                }
            }
        }
        TypedExprKind::Binary(op, lhs, rhs) => {
            let mut a = render(lhs, field)?;
            let mut b = render(rhs, field)?;
            match op {
                BinOp::Shl | BinOp::Shr | BinOp::Ashr => {
                    // Equalize Z3 widths without dropping count bits. Extend a
                    // signed arithmetic operand with its sign so extending to
                    // the count width preserves both normal and overshift fill.
                    let arithmetic = *op == BinOp::Ashr && lhs.ty.signed;
                    let common = lhs.ty.width.max(rhs.ty.width);
                    if lhs.ty.width < common {
                        let extension = if arithmetic { "sext" } else { "zext" };
                        a = format!("z3::{extension}({a}, {})", common - lhs.ty.width);
                    }
                    if rhs.ty.width < common {
                        b = format!("z3::zext({b}, {})", common - rhs.ty.width);
                    }
                    let name = if *op == BinOp::Shl {
                        "shl"
                    } else if arithmetic {
                        "ashr"
                    } else {
                        "lshr"
                    };
                    let value = format!("z3::{name}({a}, {b})");
                    if common > width {
                        format!("{value}.extract({}, 0)", width - 1)
                    } else {
                        value
                    }
                }
                BinOp::Eq => boolean(&format!("({a}) == ({b})")),
                BinOp::Ne => boolean(&format!("({a}) != ({b})")),
                BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge => {
                    let relation = match op {
                        BinOp::Lt => "lt",
                        BinOp::Le => "le",
                        BinOp::Gt => "gt",
                        _ => "ge",
                    };
                    let sign = if lhs.ty.signed && rhs.ty.signed {
                        's'
                    } else {
                        'u'
                    };
                    boolean(&format!("z3::{sign}{relation}({a}, {b})"))
                }
                BinOp::And | BinOp::Or => {
                    let operator = if *op == BinOp::And { "&&" } else { "||" };
                    boolean(&format!(
                        "{} {operator} {}",
                        truth(&a, lhs.ty.width),
                        truth(&b, rhs.ty.width)
                    ))
                }
                _ => {
                    let operator = match op {
                        BinOp::Add => "+",
                        BinOp::Sub => "-",
                        BinOp::Mul => "*",
                        BinOp::BitAnd => "&",
                        BinOp::BitOr => "|",
                        BinOp::BitXor => "^",
                        _ => return Err(SizingError("unsupported SV constraint arithmetic")),
                    };
                    format!("(({a}) {operator} ({b}))")
                }
            }
        }
        TypedExprKind::Ternary(c, a, b) => format!(
            "z3::ite({}, {}, {})",
            truth(&render(c, field)?, c.ty.width),
            render(a, field)?,
            render(b, field)?,
        ),
    })
}
