//! Recover SV sizing input from retained source, never from folded legacy literals.
use crate::ast::{BinaryOp, Expr as AstExpr, ExprKind, UnaryOp};
use crate::ir::integer_semantics::SizingError;
use crate::ir::{BinOp, Expr, IrType, LocalId, PortRef, UnOp, WidthCastKind};

fn literal(text: &str) -> Result<Expr, SizingError> {
    let text = text.replace('_', "");
    let (width, signed, radix, digits) = if let Some((width, body)) = text.split_once('\'') {
        let width: u32 = width
            .parse()
            .map_err(|_| SizingError("invalid sized literal width"))?;
        if width == 0 || width > 1024 {
            return Err(SizingError(
                "literal width outside supported 1..=1024 range",
            ));
        }
        let (signed, body) = if body.starts_with(['s', 'S']) {
            (true, &body[1..])
        } else {
            (false, body)
        };
        let (base, digits) = body
            .split_at_checked(1)
            .ok_or(SizingError("missing literal base"))?;
        let radix = match base {
            "h" | "H" => 16,
            "b" | "B" => 2,
            "d" | "D" => 10,
            "o" | "O" => 8,
            _ => return Err(SizingError("unsupported literal base")),
        };
        (Some(width), signed, radix, digits)
    } else if let Some(digits) = text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
        (None, false, 16, digits)
    } else if let Some(digits) = text.strip_prefix("0b").or_else(|| text.strip_prefix("0B")) {
        (None, false, 2, digits)
    } else {
        (None, true, 10, text.as_str())
    };
    // Intentionally fail before narrowing: values above u128 require typed wide
    // literal leaves in the resolver, not a masked host-carrier approximation.
    let mut value = u128::from_str_radix(digits, radix).map_err(|_| {
        SizingError("literal value is unsupported (invalid digits, X/Z, or above 128 bits)")
    })?;
    let width = match width {
        Some(width) => width,
        None => {
            // SV permits implementation variation for large unsized numbers.
            // Even leading zero digits can affect Icarus and Verilator
            // differently. Do not silently choose a simulator-specific policy.
            let digit_bits = match radix {
                16 => digits.len().saturating_mul(4),
                2 => digits.len(),
                _ => 0,
            };
            if (signed && value > i32::MAX as u128)
                || (!signed && (value > u32::MAX as u128 || digit_bits > 32))
            {
                return Err(SizingError(
                    "unsized literal width is implementation-dependent; use an explicitly sized literal",
                ));
            }
            32
        }
    };
    if width < 128 {
        value &= (1u128 << width) - 1;
    }
    let ty = if signed {
        IrType::SInt(Some(width))
    } else {
        IrType::UInt(Some(width))
    };
    Ok(bit_literal(value, ty, width))
}

/// Encode a typed bit pattern, including values beyond the IR literal carrier.
pub(crate) fn bit_literal(value: u128, ty: IrType, width: u32) -> Expr {
    if value <= u64::MAX as u128 {
        return Expr::Literal {
            value: value as u64,
            ty,
        };
    }
    let lower = Expr::Literal {
        value: value as u64,
        ty: ty.clone(),
    };
    let upper = Expr::Literal {
        value: (value >> 64) as u64,
        ty,
    };
    let inner = Expr::Binary(
        BinOp::BitOr,
        Box::new(lower),
        Box::new(Expr::Binary(
            BinOp::Shl,
            Box::new(upper),
            Box::new(Expr::Literal {
                value: 64,
                ty: IrType::UInt(Some(32)),
            }),
        )),
    );
    Expr::WidthCast {
        kind: WidthCastKind::Resize,
        width,
        src_width: Some(width),
        inner: Box::new(inner),
    }
}

/// Translate retained source with its lexical local bindings. Unsupported syntax
/// stays unresolved; it is never replaced by legacy folded or inferred values.
pub fn lower(
    expr: &AstExpr,
    local: &impl Fn(&str) -> Option<LocalId>,
) -> Result<Expr, SizingError> {
    lower_typed(expr, local, &|_| None, &|_| None)
}

/// Source path identity, not a generated C++ signal spelling.
pub fn port_key(expr: &AstExpr) -> Option<String> {
    match expr.kind.as_ref() {
        ExprKind::Ident(id) => Some(id.name.clone()),
        ExprKind::Field { target, name } => Some(format!("{}.{}", port_key(target)?, name.name)),
        ExprKind::Paren(e) => port_key(e),
        _ => None,
    }
}

fn width_arg(expr: &AstExpr) -> Result<u32, SizingError> {
    let ExprKind::Int(text) = expr.kind.as_ref() else {
        return Err(SizingError(
            "SV width conversion requires a positive literal width",
        ));
    };
    let Expr::Literal { value, .. } = literal(text)? else {
        return Err(SizingError("SV width conversion width must be in 1..=1024"));
    };
    if !(1..=1024).contains(&value) {
        return Err(SizingError("SV width conversion width must be in 1..=1024"));
    }
    Ok(value as u32)
}

pub fn lower_typed(
    expr: &AstExpr,
    local: &impl Fn(&str) -> Option<LocalId>,
    port: &impl Fn(&str) -> Option<PortRef>,
    leaf: &impl Fn(&Expr) -> Option<IrType>,
) -> Result<Expr, SizingError> {
    lower_with_names(expr, local, port, leaf, &|_| None)
}

/// Use the same source adapter with additional named leaves such as constants
/// or constraint fields. Lexical local bindings take priority.
pub(crate) fn lower_with_names(
    expr: &AstExpr,
    local: &impl Fn(&str) -> Option<LocalId>,
    port: &impl Fn(&str) -> Option<PortRef>,
    leaf: &impl Fn(&Expr) -> Option<IrType>,
    named: &impl Fn(&AstExpr) -> Option<Expr>,
) -> Result<Expr, SizingError> {
    lower_with_bindings(expr, local, port, leaf, &|expr| Ok(named(expr)))
}

/// Like the named-leaf adapter, with a fallible hook for scoped call expansion.
pub(crate) fn lower_with_bindings(
    expr: &AstExpr,
    local: &impl Fn(&str) -> Option<LocalId>,
    port: &impl Fn(&str) -> Option<PortRef>,
    leaf: &impl Fn(&Expr) -> Option<IrType>,
    binding: &dyn Fn(&AstExpr) -> Result<Option<Expr>, SizingError>,
) -> Result<Expr, SizingError> {
    if let ExprKind::Ident(name) = expr.kind.as_ref() {
        if let Some(id) = local(&name.name) {
            return Ok(Expr::Local(id));
        }
    }
    if let Some(value) = binding(expr)? {
        return Ok(value);
    }
    let lower_child = |e| lower_with_bindings(e, local, port, leaf, binding);
    let child = |e| lower_child(e).map(Box::new);
    let conversion = |inner: Expr, kind, width| -> Result<Expr, SizingError> {
        let source = crate::ir::integer_semantics::resolve(&inner, leaf, None)?;
        Ok(Expr::WidthCast {
            kind,
            width,
            src_width: Some(source.ty.width),
            inner: Box::new(inner),
        })
    };
    Ok(match &*expr.kind {
        ExprKind::Int(text) => literal(text)?,
        ExprKind::Bool(value) => Expr::Literal {
            value: u64::from(*value),
            ty: IrType::Bool,
        },
        ExprKind::Ident(_) => {
            return Err(SizingError(
                "source identifier has no captured integral binding",
            ));
        }
        ExprKind::Paren(inner) => lower_child(inner)?,
        ExprKind::Field { .. } => Expr::Port(
            port(&port_key(expr).ok_or(SizingError("unsupported DUT path"))?)
                .ok_or(SizingError("source DUT reference has no captured binding"))?,
        ),
        ExprKind::Index { target, index } => {
            let key = format!(
                "{}[]",
                port_key(target).ok_or(SizingError("indexed SV expression requires a DUT port"))?
            );
            let mut selected =
                port(&key).ok_or(SizingError("indexed DUT reference has no captured binding"))?;
            selected.lane = Some(crate::ir::LaneIndex::Var(Box::new(lower_child(index)?)));
            Expr::Port(selected)
        }
        ExprKind::Call { callee, args } => {
            let ExprKind::Field { target, name } = callee.kind.as_ref() else {
                return Err(SizingError("SV sizing does not support function calls"));
            };
            let kind = match name.name.as_str() {
                "trunc" => WidthCastKind::Trunc,
                "zext" => WidthCastKind::Zext,
                "sext" => WidthCastKind::Sext,
                "resize" => WidthCastKind::Resize,
                _ => return Err(SizingError("SV sizing does not support this method")),
            };
            let [crate::ast::CallArg::Expr(width)] = args.as_slice() else {
                return Err(SizingError(
                    "SV width conversion requires one width argument",
                ));
            };
            let inner = lower_child(target)?;
            let width = width_arg(width)?;
            let source = crate::ir::integer_semantics::resolve(&inner, leaf, None)?;
            if kind == WidthCastKind::Trunc && width >= source.ty.width {
                return Err(SizingError("trunc requires a strictly narrower width"));
            }
            conversion(inner, kind, width)?
        }
        ExprKind::Cast { expr, ty } => {
            let crate::ast::TypeExpr::Builtin { name, args, .. } = ty else {
                return Err(SizingError("SV cast requires a scalar integer type"));
            };
            let signed = match name {
                crate::ast::BuiltinTy::UInt
                | crate::ast::BuiltinTy::UIntCap
                | crate::ast::BuiltinTy::Bits => false,
                crate::ast::BuiltinTy::SInt | crate::ast::BuiltinTy::SIntCap => true,
                _ => return Err(SizingError("SV cast requires uint/sint/bits")),
            };
            let [crate::ast::TypeArg::Expr(width)] = args.as_slice() else {
                return Err(SizingError("SV cast requires an explicit literal width"));
            };
            let width = width_arg(width)?;
            // Resize the self-determined source preserving its signedness,
            // then reinterpret the result at the explicitly requested type.
            let resized = conversion(lower_child(expr)?, WidthCastKind::Resize, width)?;
            conversion(
                resized,
                if signed {
                    WidthCastKind::Sext
                } else {
                    WidthCastKind::Trunc
                },
                width,
            )?
        }
        ExprKind::Unary { op, expr } => Expr::Unary(
            match op {
                UnaryOp::Neg => UnOp::Neg,
                UnaryOp::Not | UnaryOp::NotKw => UnOp::Not,
                UnaryOp::BitNot => UnOp::BitNot,
            },
            child(expr)?,
        ),
        ExprKind::Binary { op, lhs, rhs } => Expr::Binary(
            match op {
                BinaryOp::Add => BinOp::Add,
                BinaryOp::Sub => BinOp::Sub,
                BinaryOp::Mul => BinOp::Mul,
                BinaryOp::Div => BinOp::Div,
                BinaryOp::Mod => BinOp::Mod,
                BinaryOp::Eq => BinOp::Eq,
                BinaryOp::Ne => BinOp::Ne,
                BinaryOp::Lt => BinOp::Lt,
                BinaryOp::Le => BinOp::Le,
                BinaryOp::Gt => BinOp::Gt,
                BinaryOp::Ge => BinOp::Ge,
                BinaryOp::AndAnd | BinaryOp::AndKw => BinOp::And,
                BinaryOp::OrOr | BinaryOp::OrKw => BinOp::Or,
                BinaryOp::BitAnd => BinOp::BitAnd,
                BinaryOp::BitOr => BinOp::BitOr,
                BinaryOp::BitXor => BinOp::BitXor,
                BinaryOp::Shl => BinOp::Shl,
                BinaryOp::Shr => BinOp::Shr,
                BinaryOp::Ashr => BinOp::Ashr,
                _ => {
                    return Err(SizingError(
                        "source operator not supported by SV sizing preview",
                    ))
                }
            },
            child(lhs)?,
            child(rhs)?,
        ),
        ExprKind::Ternary {
            cond,
            then_branch,
            else_branch,
        } => Expr::Ternary(child(cond)?, child(then_branch)?, child(else_branch)?),
        _ => {
            return Err(SizingError(
                "source expression not supported by SV sizing preview",
            ))
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    fn ty(text: &str) -> IrType {
        match literal(text).unwrap() {
            Expr::Literal { ty, .. } => ty,
            _ => unreachable!(),
        }
    }
    #[test]
    fn lexical_kind_controls_signedness_not_value() {
        assert_eq!(ty("15"), IrType::SInt(Some(32)));
        assert_eq!(ty("2147483647"), IrType::SInt(Some(32)));
        assert_eq!(ty("0xffffffff"), IrType::UInt(Some(32)));
        assert_eq!(ty("0x0f"), IrType::UInt(Some(32)));
        assert_eq!(ty("0b1111"), IrType::UInt(Some(32)));
        assert_eq!(ty("8'hff"), IrType::UInt(Some(8)));
        assert_eq!(ty("8'shff"), IrType::SInt(Some(8)));
        assert_eq!(ty("129'h1"), IrType::UInt(Some(129)));
    }
    #[test]
    fn literal_width_and_value_are_not_host_truncated() {
        assert!(literal("0x100000000").is_err());
        assert!(literal("0x0000000001").is_err());
        assert_eq!(ty("36'h100000000"), IrType::UInt(Some(36)));
        assert!(literal("2147483648").is_err());
        assert!(literal("4294967296").is_err());
        assert!(literal("0x10000000000000000").is_err());
        assert!(literal("0'h0").is_err());
        assert!(literal("8'hxx").is_err());
        match literal("4'hff").unwrap() {
            Expr::Literal { value, .. } => assert_eq!(value, 15),
            _ => unreachable!(),
        }
    }
    #[test]
    fn captured_names_and_unary_minus_survive_source_translation() {
        let e = crate::parser::parse_expr_fragment_complete("x + -1").unwrap();
        let translated = lower(&e, &|name| (name == "x").then_some(LocalId(7))).unwrap();
        assert!(matches!(translated, Expr::Binary(BinOp::Add, a, b)
            if matches!(*a, Expr::Local(LocalId(7))) && matches!(*b, Expr::Unary(UnOp::Neg, _))));
        assert!(lower(&e, &|_| None).is_err());
    }
}

/// Resolve a constant or a scalar field of a lexical record local without
/// mistaking a field path for a constant with the same spelling.
pub(crate) fn named_leaf(
    source: &AstExpr,
    binding: &impl Fn(&str) -> Option<LocalId>,
    locals: &[crate::ir::TypedLocal],
    records: &[crate::ir::RecordSchema],
    constants: Option<&std::collections::BTreeMap<String, Expr>>,
) -> Option<Expr> {
    if let ExprKind::Field { target, name } = source.kind.as_ref() {
        if let ExprKind::Ident(base) = target.kind.as_ref() {
            if let Some(local) = binding(&base.name) {
                let IrType::Record(record) = locals.get(local.index())?.ty else {
                    return None;
                };
                let field = records.get(record.index())?.field(&name.name)?;
                if field.vec_len.is_some() {
                    return None;
                }
                return Some(Expr::RecordField {
                    local,
                    field: name.name.clone(),
                    path: Vec::new(),
                    mid_indices: Vec::new(),
                    index: None,
                });
            }
        }
    }
    if let Some(key) = port_key(source) {
        if binding(key.split('.').next()?).is_none() {
            return constants?.get(&key).cloned();
        }
    }
    None
}

pub(crate) fn record_leaf_type(
    expr: &Expr,
    locals: &[crate::ir::TypedLocal],
    records: &[crate::ir::RecordSchema],
) -> Option<IrType> {
    let Expr::RecordField {
        local,
        field,
        path,
        mid_indices,
        index,
    } = expr
    else {
        return None;
    };
    if !path.is_empty() || !mid_indices.is_empty() || index.is_some() {
        return None;
    }
    let IrType::Record(record) = locals.get(local.index())?.ty else {
        return None;
    };
    let field = records.get(record.index())?.field(field)?;
    field.vec_len.is_none().then(|| field.ty.clone())
}
