//! Source-aware constant folding for experimental SV integral semantics.

use super::{ConstFoldErr, ConstProvenance, ConstVal, ExactInt};
use crate::ast::{BuiltinTy, ConstDecl, Expr as AstExpr, ExprKind, TypeArg, TypeExpr};
use crate::ir::{integer_semantics, integer_source, Expr, IrType};
use std::collections::HashMap;

pub(crate) fn name(expr: &AstExpr) -> Option<String> {
    integer_source::port_key(expr)
}

pub(crate) fn as_expr(value: &ConstVal) -> Option<Expr> {
    if value.is_boolean_kind() {
        return Some(Expr::Literal {
            value: value.bits,
            ty: IrType::Bool,
        });
    }
    let width = value.width.filter(|width| (1..=128).contains(width))?;
    let ty = value.value_type();
    let bits = value
        .exact
        .pattern_words(width)
        .iter()
        .enumerate()
        .fold(0u128, |bits, (i, word)| {
            bits | (u128::from(*word) << (32 * i))
        });
    Some(integer_source::bit_literal(bits, ty, width))
}

pub(crate) fn destination(ty: &TypeExpr) -> Option<IrType> {
    let TypeExpr::Builtin { name, args, .. } = ty else {
        return None;
    };
    match (name, args.as_slice()) {
        (BuiltinTy::Bool | BuiltinTy::BoolLower | BuiltinTy::Bit, []) => Some(IrType::Bool),
        (BuiltinTy::Int, []) => Some(IrType::UInt(Some(32))),
        (BuiltinTy::UInt | BuiltinTy::UIntCap, []) => Some(IrType::UInt(Some(64))),
        (BuiltinTy::SInt | BuiltinTy::SIntCap, []) => Some(IrType::SInt(Some(64))),
        (
            BuiltinTy::UInt
            | BuiltinTy::UIntCap
            | BuiltinTy::Bits
            | BuiltinTy::SInt
            | BuiltinTy::SIntCap,
            [TypeArg::Expr(width)],
        ) => {
            let ExprKind::Int(text) = width.kind.as_ref() else {
                return None;
            };
            let width = text.replace('_', "").parse::<u32>().ok()?;
            if !(1..=128).contains(&width) {
                return None;
            }
            if matches!(name, BuiltinTy::SInt | BuiltinTy::SIntCap) {
                Some(IrType::SInt(Some(width)))
            } else {
                Some(IrType::UInt(Some(width)))
            }
        }
        _ => None,
    }
}

pub(crate) fn fold(
    decl: &ConstDecl,
    consts: &HashMap<String, ConstVal>,
) -> Result<ConstVal, ConstFoldErr> {
    let ty = decl
        .ty
        .as_ref()
        .map(|ty| {
            destination(ty).ok_or_else(|| {
                ConstFoldErr::Invalid(
                    "SV constant requires an integral type of width 1..=128".into(),
                )
            })
        })
        .transpose()?;
    let invalid = |e: integer_semantics::SizingError| ConstFoldErr::Invalid(e.to_string());
    let expr =
        integer_source::lower_with_names(&decl.value, &|_| None, &|_| None, &|_| None, &|expr| {
            let name = name(expr)?;
            // A declaration may shadow an earlier declaration from another scope.
            // Never resolve its own initializer to an old value of the same name.
            if name == decl.name.name {
                return None;
            }
            as_expr(consts.get(&name)?)
        })
        .map_err(invalid)?;
    let typed = integer_semantics::resolve(&expr, &|_| None, ty.clone()).map_err(invalid)?;
    let bits = integer_semantics::constant_bits(&typed).ok_or_else(|| {
        ConstFoldErr::Invalid("unsupported SV constant operation or width".into())
    })?;
    let width = typed.ty.width;
    let signed = typed.ty.signed;
    let exact = if signed && bits & (1 << (width - 1)) != 0 {
        let signed_bits = if width < 128 {
            bits | (u128::MAX << width)
        } else {
            bits
        };
        ExactInt::from_i128(signed_bits as i128)
    } else {
        ExactInt::from_u128(bits)
    };
    let inferred = if signed {
        IrType::SInt(Some(width))
    } else {
        IrType::UInt(Some(width))
    };
    let ty = ty.unwrap_or_else(|| {
        if matches!(
            expr,
            Expr::Literal {
                ty: IrType::Bool,
                ..
            }
        ) {
            IrType::Bool
        } else {
            inferred
        }
    });
    Ok(ConstVal::from_exact(
        exact,
        Some(width),
        signed,
        ConstProvenance::Typed(ty),
    ))
}
