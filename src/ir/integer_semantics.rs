//! Experimental SV integral sizing, separate from executable legacy IR.
use super::{BinOp, Expr, IrType, UnOp, WidthCastKind};
use std::fmt;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IntegralType {
    pub width: u32,
    pub signed: bool,
}
impl IntegralType {
    fn from_ir(ty: IrType) -> Result<Self, SizingError> {
        match ty {
            IrType::UInt(Some(width)) if width > 0 => Ok(Self {
                width,
                signed: false,
            }),
            IrType::SInt(Some(width)) if width > 0 => Ok(Self {
                width,
                signed: true,
            }),
            IrType::Bool => Ok(Self {
                width: 1,
                signed: false,
            }),
            _ => Err(SizingError("requires a statically sized integral type")),
        }
    }
}
impl fmt::Display for IntegralType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}{}", if self.signed { "s" } else { "u" }, self.width)
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Conversion {
    ZeroExtend,
    SignExtend,
    Truncate,
    Reinterpret,
}
#[derive(Clone, Debug)]
pub struct TypedExpr {
    pub ty: IntegralType,
    pub kind: TypedExprKind,
}
#[derive(Clone, Debug)]
pub enum TypedExprKind {
    Leaf(Expr),
    Unary(UnOp, Box<TypedExpr>),
    Binary(BinOp, Box<TypedExpr>, Box<TypedExpr>),
    Ternary(Box<TypedExpr>, Box<TypedExpr>, Box<TypedExpr>),
    Convert(Conversion, Box<TypedExpr>),
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SizingError(pub &'static str);
impl fmt::Display for SizingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}
impl std::error::Error for SizingError {}
impl fmt::Display for TypedExpr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.kind {
            TypedExprKind::Leaf(e) => match e {
                Expr::Local(id) => write!(f, "%{}:{}", id.0, self.ty),
                Expr::Literal { value, .. } => write!(f, "{value}:{}", self.ty),
                _ => write!(f, "leaf({e:?}):{}", self.ty),
            },
            TypedExprKind::Unary(op, a) => write!(f, "{op:?}:{}({a})", self.ty),
            TypedExprKind::Binary(op, a, b) => write!(f, "{op:?}:{}({a}, {b})", self.ty),
            TypedExprKind::Ternary(c, a, b) => write!(f, "select:{}({c}, {a}, {b})", self.ty),
            TypedExprKind::Convert(op, a) => write!(f, "{op:?}:{}({a})", self.ty),
        }
    }
}
fn comparison(op: BinOp) -> bool {
    matches!(
        op,
        BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge
    )
}
fn logical(op: BinOp) -> bool {
    matches!(op, BinOp::And | BinOp::Or)
}
const BOOL: IntegralType = IntegralType {
    width: 1,
    signed: false,
};
fn common(a: IntegralType, b: IntegralType) -> IntegralType {
    IntegralType {
        width: a.width.max(b.width),
        signed: a.signed && b.signed,
    }
}
fn convert(mut e: TypedExpr, to: IntegralType) -> TypedExpr {
    if e.ty.width != to.width {
        let op = if to.width < e.ty.width {
            Conversion::Truncate
        } else if e.ty.signed {
            Conversion::SignExtend
        } else {
            Conversion::ZeroExtend
        };
        e = TypedExpr {
            ty: IntegralType {
                width: to.width,
                signed: e.ty.signed,
            },
            kind: TypedExprKind::Convert(op, Box::new(e)),
        };
    }
    if e.ty.signed != to.signed {
        e = TypedExpr {
            ty: to,
            kind: TypedExprKind::Convert(Conversion::Reinterpret, Box::new(e)),
        };
    }
    e
}
fn intrinsic(
    e: &Expr,
    leaf: &impl Fn(&Expr) -> Option<IrType>,
) -> Result<IntegralType, SizingError> {
    Ok(match e {
        Expr::Literal { ty, .. } => IntegralType::from_ir(ty.clone())?,
        Expr::Local(_) | Expr::Port(_) | Expr::RecordField { .. } => {
            IntegralType::from_ir(leaf(e).ok_or(SizingError("missing integral leaf type"))?)?
        }
        Expr::Unary(UnOp::BitNotHost, _) => {
            return Err(SizingError(
                "legacy host complement requires source-level sizing metadata",
            ))
        }
        Expr::Unary(op, a) => {
            let t = intrinsic(a, leaf)?;
            if *op == UnOp::Not {
                BOOL
            } else {
                t
            }
        }
        Expr::Binary(op, a, b) => {
            let a = intrinsic(a, leaf)?;
            let b = intrinsic(b, leaf)?;
            if comparison(*op) || logical(*op) {
                BOOL
            } else if matches!(op, BinOp::Shl | BinOp::Shr | BinOp::Ashr) {
                a
            } else {
                common(a, b)
            }
        }
        Expr::Ternary(c, a, b) => {
            intrinsic(c, leaf)?;
            common(intrinsic(a, leaf)?, intrinsic(b, leaf)?)
        }
        Expr::WidthCast {
            kind,
            width,
            inner,
            src_width,
        } => {
            let src = intrinsic(inner, leaf)?;
            if *src_width != Some(src.width) {
                return Err(SizingError(
                    "width conversion source metadata is absent or inconsistent",
                ));
            }
            if *width == 0 {
                return Err(SizingError("zero-width conversion"));
            }
            match kind {
                WidthCastKind::Resize => IntegralType {
                    width: *width,
                    signed: src.signed,
                },
                WidthCastKind::Trunc if *width <= src.width => IntegralType {
                    width: *width,
                    signed: false,
                },
                WidthCastKind::Zext if *width >= src.width => IntegralType {
                    width: *width,
                    signed: false,
                },
                WidthCastKind::Sext if *width >= src.width => IntegralType {
                    width: *width,
                    signed: true,
                },
                _ => {
                    return Err(SizingError(
                        "unsupported or direction-invalid width conversion",
                    ))
                }
            }
        }
        _ => {
            return Err(SizingError(
                "unsupported expression or unresolved literal kind in SV sizing",
            ))
        }
    })
}
fn build(
    e: &Expr,
    leaf: &impl Fn(&Expr) -> Option<IrType>,
    context: Option<IntegralType>,
) -> Result<TypedExpr, SizingError> {
    let natural = intrinsic(e, leaf)?;
    let ty = context
        .map(|c| IntegralType {
            width: natural.width.max(c.width),
            signed: c.signed,
        })
        .unwrap_or(natural);
    let node = match e {
        Expr::Literal { .. } | Expr::Local(_) | Expr::Port(_) | Expr::RecordField { .. } => {
            // Common unsigned typing precedes extension in mixed operations.
            let raw = TypedExpr {
                ty: natural,
                kind: TypedExprKind::Leaf(e.clone()),
            };
            let raw = convert(
                raw,
                IntegralType {
                    width: natural.width,
                    signed: ty.signed,
                },
            );
            return Ok(convert(raw, ty));
        }
        Expr::Unary(UnOp::Not, a) => TypedExpr {
            ty: BOOL,
            kind: TypedExprKind::Unary(UnOp::Not, Box::new(build(a, leaf, None)?)),
        },
        Expr::Unary(op, a) => TypedExpr {
            ty,
            kind: TypedExprKind::Unary(*op, Box::new(build(a, leaf, Some(ty))?)),
        },
        Expr::Binary(op, a, b) if comparison(*op) || logical(*op) => {
            let operand_context = if comparison(*op) {
                Some(common(intrinsic(a, leaf)?, intrinsic(b, leaf)?))
            } else {
                None
            };
            TypedExpr {
                ty: BOOL,
                kind: TypedExprKind::Binary(
                    *op,
                    Box::new(build(a, leaf, operand_context)?),
                    Box::new(build(b, leaf, operand_context)?),
                ),
            }
        }
        Expr::Binary(op, a, b) => {
            let rhs = if matches!(op, BinOp::Shl | BinOp::Shr | BinOp::Ashr) {
                let b = build(b, leaf, None)?;
                let t = IntegralType {
                    signed: false,
                    ..b.ty
                };
                convert(b, t)
            } else {
                build(b, leaf, Some(ty))?
            };
            TypedExpr {
                ty,
                kind: TypedExprKind::Binary(
                    *op,
                    Box::new(build(a, leaf, Some(ty))?),
                    Box::new(rhs),
                ),
            }
        }
        Expr::Ternary(c, a, b) => TypedExpr {
            ty,
            kind: TypedExprKind::Ternary(
                Box::new(build(c, leaf, None)?),
                Box::new(build(a, leaf, Some(ty))?),
                Box::new(build(b, leaf, Some(ty))?),
            ),
        },
        Expr::WidthCast { kind, inner, .. } => {
            let input = build(inner, leaf, None)?;
            let signed = matches!(kind, WidthCastKind::Sext)
                || (matches!(kind, WidthCastKind::Resize) && input.ty.signed);
            let before = IntegralType { signed, ..input.ty };
            convert(convert(input, before), natural)
        }
        _ => return Err(SizingError("unsupported expression in SV sizing")),
    };
    let node = if matches!(e, Expr::WidthCast { .. }) {
        let before = IntegralType {
            width: node.ty.width,
            signed: ty.signed,
        };
        convert(node, before)
    } else {
        node
    };
    Ok(convert(node, ty))
}
/// Destination width supplies context; destination signedness applies only to
/// final assignment conversion. No legacy IR is mutated.
///
/// The leaf callback must supply authoritative types for local and port reads.
/// Explicitly sized literal types are trusted as provided by the caller; this
/// API does not reconstruct original lexical kind or sizing provenance from
/// legacy lowered literals. Widthless literals therefore fail closed.
pub fn resolve(
    e: &Expr,
    leaf: &impl Fn(&Expr) -> Option<IrType>,
    destination: Option<IrType>,
) -> Result<TypedExpr, SizingError> {
    let natural = intrinsic(e, leaf)?;
    let dest = destination.map(IntegralType::from_ir).transpose()?;
    let context = dest.map(|d| IntegralType {
        width: natural.width.max(d.width),
        signed: natural.signed,
    });
    let result = build(e, leaf, context)?;
    Ok(if let Some(d) = dest {
        convert(result, d)
    } else {
        result
    })
}
/// Evaluate a resolved scalar constant as its unsigned bit pattern. Each node
/// is normalized at its own effective width, including shift counts.
pub(crate) fn constant_bits(expr: &TypedExpr) -> Option<u128> {
    fn mask(width: u32) -> Option<u128> {
        match width {
            1..=127 => Some((1u128 << width) - 1),
            128 => Some(u128::MAX),
            _ => None,
        }
    }
    let width_mask = mask(expr.ty.width)?;
    let sign_bias_for = |ty: IntegralType| 1u128 << (ty.width - 1);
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
        TypedExprKind::Unary(op, inner) => {
            let bits = constant_bits(inner)?;
            match op {
                UnOp::Neg => bits.wrapping_neg(),
                UnOp::Not => u128::from(bits == 0),
                UnOp::BitNot => !bits,
                UnOp::BitNotHost => return None,
            }
        }
        TypedExprKind::Binary(op, lhs, rhs) => {
            let a = constant_bits(lhs)?;
            if *op == BinOp::And && a == 0 {
                return Some(0);
            }
            if *op == BinOp::Or && a != 0 {
                return Some(1);
            }
            let b = constant_bits(rhs)?;
            let sign_bias = if lhs.ty.signed && rhs.ty.signed {
                1 << (lhs.ty.width - 1)
            } else {
                0
            };
            match op {
                BinOp::Add => a.wrapping_add(b),
                BinOp::Sub => a.wrapping_sub(b),
                BinOp::Mul => a.wrapping_mul(b),
                BinOp::BitOr => a | b,
                BinOp::BitAnd => a & b,
                BinOp::BitXor => a ^ b,
                BinOp::Shl if b < u128::from(lhs.ty.width) => a << b,
                BinOp::Shr | BinOp::Ashr if b < u128::from(lhs.ty.width) => {
                    let shifted = a >> b;
                    if *op == BinOp::Ashr && lhs.ty.signed && a & sign_bias_for(lhs.ty) != 0 {
                        shifted | (width_mask ^ mask(lhs.ty.width - b as u32)?)
                    } else {
                        shifted
                    }
                }
                BinOp::Ashr if lhs.ty.signed && a & sign_bias_for(lhs.ty) != 0 => width_mask,
                BinOp::Shl | BinOp::Shr | BinOp::Ashr => 0,
                BinOp::Eq => u128::from(a == b),
                BinOp::Ne => u128::from(a != b),
                BinOp::Lt => u128::from((a ^ sign_bias) < (b ^ sign_bias)),
                BinOp::Le => u128::from((a ^ sign_bias) <= (b ^ sign_bias)),
                BinOp::Gt => u128::from((a ^ sign_bias) > (b ^ sign_bias)),
                BinOp::Ge => u128::from((a ^ sign_bias) >= (b ^ sign_bias)),
                BinOp::And | BinOp::Or => u128::from(b != 0),
                _ => return None,
            }
        }
        TypedExprKind::Ternary(c, a, b) => {
            constant_bits(if constant_bits(c)? != 0 { a } else { b })?
        }
        _ => return None,
    };
    Some(value & width_mask)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn lit(v: u64, w: u32, signed: bool) -> Expr {
        Expr::Literal {
            value: v,
            ty: if signed {
                IrType::SInt(Some(w))
            } else {
                IrType::UInt(Some(w))
            },
        }
    }
    fn bin(op: BinOp, a: Expr, b: Expr) -> Expr {
        Expr::Binary(op, Box::new(a), Box::new(b))
    }
    fn dump(e: Expr, w: u32) -> String {
        resolve(&e, &|_| None, Some(IrType::UInt(Some(w))))
            .unwrap()
            .to_string()
    }
    #[test]
    fn complement_context_precedes_operation() {
        assert_eq!(
            dump(Expr::Unary(UnOp::BitNot, Box::new(lit(15, 8, false))), 64),
            "BitNot:u64(ZeroExtend:u64(15:u8))"
        );
    }
    #[test]
    fn mixed_signed_operand_zero_extends() {
        assert_eq!(
            dump(bin(BinOp::Add, lit(255, 8, true), lit(1, 16, false)), 16),
            "Add:u16(ZeroExtend:u16(Reinterpret:u8(255:s8)), 1:u16)"
        );
    }
    #[test]
    fn narrow_destination_truncates_after_operation() {
        assert_eq!(
            dump(bin(BinOp::Add, lit(255, 16, false), lit(1, 16, false)), 8),
            "Truncate:u8(Add:u16(255:u16, 1:u16))"
        );
    }
    #[test]
    fn comparison_context_is_boundary() {
        assert_eq!(
            dump(bin(BinOp::Eq, lit(1, 8, false), lit(2, 8, false)), 64),
            "ZeroExtend:u64(Eq:u1(1:u8, 2:u8))"
        );
    }
    #[test]
    fn truncation_boundary_precedes_widening() {
        let e = Expr::WidthCast {
            kind: WidthCastKind::Trunc,
            width: 8,
            src_width: Some(16),
            inner: Box::new(lit(256, 16, false)),
        };
        assert_eq!(dump(e, 64), "ZeroExtend:u64(Truncate:u8(256:u16))");
    }
    #[test]
    fn count_is_not_context_sized() {
        assert_eq!(
            dump(bin(BinOp::Shl, lit(1, 8, false), lit(40, 8, false)), 64),
            "Shl:u64(ZeroExtend:u64(1:u8), 40:u8)"
        );
    }
    #[test]
    fn unresolved_literal_fails_closed() {
        assert!(resolve(
            &Expr::Literal {
                value: 1,
                ty: IrType::Unknown
            },
            &|_| None,
            None
        )
        .is_err());
    }
    #[test]
    fn nested_shift_context_reaches_inner_operation() {
        let e = bin(
            BinOp::Shr,
            bin(BinOp::Shl, lit(128, 8, false), lit(1, 8, false)),
            lit(1, 8, false),
        );
        assert_eq!(
            dump(e, 64),
            "Shr:u64(Shl:u64(ZeroExtend:u64(128:u8), 1:u8), 1:u8)"
        );
    }
    #[test]
    fn signed_assignment_extends_before_destination_reinterpret() {
        assert_eq!(
            dump(lit(128, 8, true), 64),
            "Reinterpret:u64(SignExtend:s64(128:s8))"
        );
    }
    #[test]
    fn unknown_conversion_metadata_fails_closed() {
        let e = Expr::WidthCast {
            kind: WidthCastKind::Trunc,
            width: 8,
            src_width: None,
            inner: Box::new(lit(256, 16, false)),
        };
        assert!(resolve(&e, &|_| None, None).is_err());
    }
    #[test]
    fn mixed_signed_conversion_boundary_zero_extends() {
        let e = Expr::WidthCast {
            kind: WidthCastKind::Sext,
            width: 8,
            src_width: Some(8),
            inner: Box::new(lit(128, 8, true)),
        };
        assert_eq!(
            dump(bin(BinOp::Add, e, lit(0, 16, false)), 16),
            "Add:u16(ZeroExtend:u16(Reinterpret:u8(128:s8)), 0:u16)"
        );
    }
    #[test]
    fn ternary_condition_is_self_determined_and_branches_receive_context() {
        let condition = bin(BinOp::Add, lit(255, 8, false), lit(1, 8, false));
        let e = Expr::Ternary(
            Box::new(condition),
            Box::new(lit(1, 8, false)),
            Box::new(lit(2, 16, false)),
        );
        assert_eq!(
            dump(e, 64),
            "select:u64(Add:u8(255:u8, 1:u8), ZeroExtend:u64(1:u8), ZeroExtend:u64(2:u16))"
        );
    }
    #[test]
    fn signed_count_reinterprets_without_context_widening() {
        let e = bin(BinOp::Shr, lit(128, 8, false), lit(255, 8, true));
        assert_eq!(
            dump(e, 64),
            "Shr:u64(ZeroExtend:u64(128:u8), Reinterpret:u8(255:s8))"
        );
    }
    #[test]
    fn operation_width_is_not_limited_by_host_carrier() {
        let e = bin(BinOp::Shl, lit(1, 8, false), lit(128, 16, false));
        assert_eq!(dump(e, 129), "Shl:u129(ZeroExtend:u129(1:u8), 128:u16)");
    }
}
