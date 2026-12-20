//! Source scalar rules (spec §2.4), with arbitrary-precision literal values.
use super::Ty;
use crate::ast::BinaryOp as Op;

pub(super) fn shape(t: &Ty) -> Option<(u32, bool)> {
    if let Ty::Choice(a, b) = t {
        let (aw, sa) = shape(a)?;
        let (bw, sb) = shape(b)?;
        return Some((aw.max(bw), sa || sb));
    }
    match t {
        Ty::Scalar(w, s) => Some((*w, *s)),
        Ty::Literal(v) => Some((v.literal_width(), v.is_negative())),
        Ty::Bool => Some((1, false)),
        _ => None,
    }
}
pub(super) fn store(expected: &Ty, actual: &Ty) -> Option<String> {
    if let Ty::Choice(a, b) = actual {
        return store(expected, a).or_else(|| store(expected, b));
    }
    let Ty::Scalar(width, signed) = expected else {
        return None;
    };
    match actual {
        Ty::Literal(value) if !value.fits(*width, *signed) => Some(format!(
            "value {value} does not fit {}<{width}>",
            if *signed { "sint" } else { "uint" }
        )),
        Ty::Scalar(w, s) if s != signed => Some(format!(
            "signedness mismatch: cannot implicitly store {}<{w}> in {}<{width}>",
            if *s { "sint" } else { "uint" },
            if *signed { "sint" } else { "uint" }
        )),
        Ty::Scalar(w, _) if w > width => Some(format!(
            "narrowing a {w}-bit value to {width} bits requires an explicit cast or width method"
        )),
        _ => None,
    }
}
pub(super) fn binary(op: Op, a: Ty, b: Ty) -> Result<Ty, String> {
    use Op::*;
    if let Ty::Choice(x, y) = a {
        return Ok(Ty::Choice(
            Box::new(binary(op, *x, b.clone())?),
            Box::new(binary(op, *y, b)?),
        ));
    }
    if let Ty::Choice(x, y) = b {
        return Ok(Ty::Choice(
            Box::new(binary(op, a.clone(), *x)?),
            Box::new(binary(op, a, *y)?),
        ));
    }
    if a == Ty::Error || b == Ty::Error {
        return Ok(Ty::Error);
    }
    let comparison = matches!(op, Eq | Ne | Lt | Le | Gt | Ge | In | Inside);
    let logical = matches!(op, AndAnd | OrOr | AndKw | OrKw);
    let shift = matches!(op, Shl | Shr);
    if let (Ty::Literal(x), Ty::Literal(y)) = (&a, &b) {
        let shift_amount = || {
            y.to_u32()
                .filter(|n| *n <= crate::MAX_WIDTH_METHOD_BITS)
                .ok_or_else(|| "literal shift amount must be in 0..=1024".to_string())
        };
        let value = match op {
            Add => x.add(y),
            Sub => x.sub(y),
            Mul => x.mul(y),
            Div | Mod => {
                let (q, r) = x.div_rem(y).ok_or("division or modulo by zero")?;
                if op == Div {
                    q
                } else {
                    r
                }
            }
            Shl => x.shl(shift_amount()?),
            Shr => x.shr(shift_amount()?),
            BitAnd => x.and(y),
            BitOr => x.or(y),
            BitXor => x.xor(y),
            AddWrap | SubWrap | MulWrap => {
                if x.is_negative() || y.is_negative() {
                    return Err("wrapping arithmetic requires unsigned operands".into());
                }
                let w = x.literal_width().max(y.literal_width());
                return Ok(Ty::Scalar(w, false));
            }
            _ if comparison || logical => return Ok(Ty::Bool),
            _ => return Ok(Ty::Unknown),
        };
        return Ok(Ty::Literal(value));
    }
    if logical {
        return Ok(Ty::Bool);
    }
    let (Some((aw, asigned)), Some((bw, bsigned))) = (shape(&a), shape(&b)) else {
        return Ok(if comparison { Ty::Bool } else { Ty::Unknown });
    };
    let alit = matches!(a, Ty::Literal(_));
    let blit = matches!(b, Ty::Literal(_));
    if !shift
        && ((!alit && !blit && asigned != bsigned)
            || (alit && asigned && !bsigned)
            || (blit && bsigned && !asigned))
    {
        return Err("mixed signed and unsigned operands require an explicit cast".into());
    }
    if comparison || matches!(op, BitAnd | BitOr | BitXor) {
        if let Ty::Literal(value) = &a {
            if !value.fits(bw, bsigned) {
                return Err(format!(
                    "literal {value} does not fit its {}<{bw}> operand",
                    if bsigned { "sint" } else { "uint" }
                ));
            }
        }
        if let Ty::Literal(value) = &b {
            if !value.fits(aw, asigned) {
                return Err(format!(
                    "literal {value} does not fit its {}<{aw}> operand",
                    if asigned { "sint" } else { "uint" }
                ));
            }
        }
    }
    if comparison {
        return Ok(Ty::Bool);
    }
    let signed = if alit { bsigned } else { asigned };
    if matches!(op, AddWrap | SubWrap | MulWrap) && signed {
        return Err("wrapping arithmetic requires unsigned operands".into());
    }
    if shift && alit {
        return Err(
            "a shifted literal needs an explicit width when the shift count is not constant".into(),
        );
    }
    let width = match op {
        Add | Sub => aw.max(bw).checked_add(1),
        Mul => aw.checked_add(bw),
        Div | Mod | Shl | Shr => Some(aw),
        BitAnd => Some(if !asigned || !bsigned {
            aw.min(bw)
        } else {
            aw.max(bw)
        }),
        BitOr | BitXor => Some(if alit {
            bw
        } else if blit {
            aw
        } else {
            aw.max(bw)
        }),
        AddWrap | SubWrap | MulWrap => Some(aw.max(bw)),
        _ => return Ok(Ty::Unknown),
    }
    .ok_or("scalar result width overflow")?;
    Ok(Ty::Scalar(
        width,
        if op == BitAnd && (!asigned || !bsigned) {
            false
        } else {
            signed
        },
    ))
}

pub(super) fn literal_only(t: &Ty) -> bool {
    match t {
        Ty::Literal(_) => true,
        Ty::Choice(a, b) => literal_only(a) && literal_only(b),
        _ => false,
    }
}
pub(super) fn unary(op: crate::ast::UnaryOp, t: Ty) -> Ty {
    use crate::ast::UnaryOp;
    match (op, t) {
        (_, Ty::Error) => Ty::Error,
        (op, Ty::Choice(a, b)) => Ty::Choice(Box::new(unary(op, *a)), Box::new(unary(op, *b))),
        (UnaryOp::Not | UnaryOp::NotKw, _) => Ty::Bool,
        (UnaryOp::Neg, Ty::Literal(v)) => Ty::Literal(v.neg()),
        (UnaryOp::BitNot, Ty::Literal(v)) => Ty::Literal(v.not()),
        (_, t) => t,
    }
}
