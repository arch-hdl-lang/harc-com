//! Scalar SV bit-vector rendering. Every intermediate is normalized explicitly.
use crate::codegen::emission::EmitError;
use crate::ir::integer_semantics::{Conversion, TypedExpr, TypedExprKind};
use crate::ir::{BinOp, Expr, UnOp};

fn mask(width: u32) -> String {
    if width == 128 {
        "~static_cast<_harc_u128>(0)".into()
    } else {
        format!("((static_cast<_harc_u128>(1) << {width}) - 1)")
    }
}
fn normalized(value: String, width: u32) -> String {
    format!("(static_cast<_harc_u128>({value}) & ({}))", mask(width))
}
fn extend(value: String, width: u32) -> String {
    if width == 128 {
        value
    } else {
        let sign = format!("(static_cast<_harc_u128>(1) << {})", width - 1);
        format!("((({value}) ^ {sign}) - {sign})")
    }
}

/// Return the normalized unsigned bit pattern. The caller supplies local reads.
pub(super) fn render(
    expr: &TypedExpr,
    leaf: &impl Fn(&Expr) -> Result<String, EmitError>,
) -> Result<String, EmitError> {
    if !(1..=128).contains(&expr.ty.width) {
        return Err(EmitError(
            "SV integer mode currently supports widths 1..=128".into(),
        ));
    }
    let recurse = |e: &TypedExpr| render(e, leaf);
    let value = match &expr.kind {
        TypedExprKind::Leaf(Expr::Literal { value, .. }) => format!("{value}ULL"),
        TypedExprKind::Leaf(e @ (Expr::Local(_) | Expr::Port(_) | Expr::RecordField { .. })) => {
            leaf(e)?
        }
        TypedExprKind::Leaf(_) => return Err(EmitError("unsupported SV integer leaf".into())),
        TypedExprKind::Convert(kind, inner) => {
            let value = recurse(inner)?;
            if *kind == Conversion::SignExtend {
                extend(value, inner.ty.width)
            } else {
                value
            }
        }
        TypedExprKind::Unary(op, inner) => {
            let value = recurse(inner)?;
            match op {
                UnOp::Neg => format!("(0ULL - ({value}))"),
                UnOp::Not => format!("(!({value}))"),
                UnOp::BitNot => format!("(~({value}))"),
                UnOp::BitNotHost => {
                    return Err(EmitError(
                        "legacy host complement in SV integer mode".into(),
                    ))
                }
            }
        }
        TypedExprKind::Binary(op, a, b) => {
            let mut left = recurse(a)?;
            let mut right = recurse(b)?;
            if matches!(op, BinOp::Div | BinOp::Mod) {
                return Err(EmitError(
                    "SV integer division/remainder are not implemented yet".into(),
                ));
            }
            if *op == BinOp::Ashr && a.ty.signed {
                let width = a.ty.width;
                // Clamp the full-width count before conversion to the runtime
                // helper's host count type. The helper supplies overshift fill.
                format!("harc_rt::harc_ashr_u128({left}, ([](_harc_u128 n) -> uint64_t {{ return n >= {width} ? {width} : static_cast<uint64_t>(n); }}({right})), {width})")
            } else if matches!(op, BinOp::Shl | BinOp::Shr | BinOp::Ashr) {
                let symbol = if *op == BinOp::Shl { "<<" } else { ">>" };
                format!("([](_harc_u128 v, _harc_u128 n) -> _harc_u128 {{ return n >= {}ULL ? 0ULL : (v {symbol} n); }}({left}, {right}))", a.ty.width)
            } else {
                if matches!(op, BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge)
                    && a.ty.signed
                    && b.ty.signed
                {
                    let sign = format!("(static_cast<_harc_u128>(1) << {})", a.ty.width - 1);
                    left = format!("(({left}) ^ {sign})");
                    right = format!("(({right}) ^ {sign})");
                }
                let symbol = match op {
                    BinOp::Add => "+",
                    BinOp::Sub => "-",
                    BinOp::Mul => "*",
                    BinOp::Eq => "==",
                    BinOp::Ne => "!=",
                    BinOp::Lt => "<",
                    BinOp::Le => "<=",
                    BinOp::Gt => ">",
                    BinOp::Ge => ">=",
                    BinOp::And => "&&",
                    BinOp::Or => "||",
                    BinOp::BitAnd => "&",
                    BinOp::BitOr => "|",
                    BinOp::BitXor => "^",
                    _ => unreachable!(),
                };
                format!("(({left}) {symbol} ({right}))")
            }
        }
        TypedExprKind::Ternary(c, a, b) => format!(
            "(({}) ? ({}) : ({}))",
            recurse(c)?,
            recurse(a)?,
            recurse(b)?
        ),
    };
    Ok(normalized(value, expr.ty.width))
}

/// Convert a final signed bit pattern into a host signed value without overflow
/// or implementation-defined unsigned-to-signed conversion.
pub(super) fn render_sink(
    expr: &TypedExpr,
    leaf: &impl Fn(&Expr) -> Result<String, EmitError>,
) -> Result<String, EmitError> {
    let bits = render(expr, leaf)?;
    if !expr.ty.signed || expr.ty.width > 64 {
        return Ok(bits);
    }
    let bits = extend(bits, expr.ty.width);
    Ok(format!("([](uint64_t bits) -> int64_t {{ return (bits & (1ULL << 63)) ? (-static_cast<int64_t>(~bits) - 1) : static_cast<int64_t>(bits); }}(static_cast<uint64_t>({bits})))"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::integer_semantics::resolve;
    use crate::ir::IrType;
    fn literal(value: u64, width: u32, signed: bool) -> Expr {
        Expr::Literal {
            value,
            ty: if signed {
                IrType::SInt(Some(width))
            } else {
                IrType::UInt(Some(width))
            },
        }
    }
    fn binary(op: BinOp, a: Expr, b: Expr) -> Expr {
        Expr::Binary(op, Box::new(a), Box::new(b))
    }
    #[test]
    fn unsupported_widths_and_division_fail_closed() {
        for expr in [
            literal(1, 129, false),
            binary(BinOp::Div, literal(4, 8, false), literal(2, 8, false)),
        ] {
            let typed = resolve(&expr, &|_| None, None).unwrap();
            assert!(render(&typed, &|_| unreachable!()).is_err());
        }
    }
    #[test]
    fn compiled_scalar_values_are_defined_under_ubsan() {
        let cases = [
            (
                binary(BinOp::Shl, literal(1, 8, false), literal(40, 32, true)),
                64,
                false,
                1u64 << 40,
            ),
            (
                Expr::Unary(UnOp::BitNot, Box::new(literal(15, 8, false))),
                64,
                false,
                u64::MAX - 15,
            ),
            (
                binary(
                    BinOp::Shr,
                    binary(BinOp::Shl, literal(128, 8, false), literal(1, 32, true)),
                    literal(1, 32, true),
                ),
                64,
                false,
                128,
            ),
            (
                binary(BinOp::Shl, literal(1, 64, false), literal(64, 64, false)),
                64,
                false,
                0,
            ),
            (
                binary(BinOp::Lt, literal(128, 8, true), literal(1, 8, true)),
                1,
                false,
                1,
            ),
            (literal(128, 8, true), 8, true, (-128i64) as u64),
            (literal(1u64 << 63, 64, true), 64, true, 1u64 << 63),
            (
                binary(
                    BinOp::Mul,
                    literal(u64::MAX, 64, false),
                    literal(2, 64, false),
                ),
                64,
                false,
                u64::MAX - 1,
            ),
        ];
        let path = std::env::temp_dir().join(format!("harc-sv-render-{}", std::process::id()));
        std::fs::create_dir_all(&path).unwrap();
        let mut source =
            String::from("#include \"harc_thread_rt.h\"\n#include <cassert>\nint main(){\n");
        for (expr, width, signed, expected) in cases {
            let ty = if signed {
                IrType::SInt(Some(width))
            } else {
                IrType::UInt(Some(width))
            };
            let typed = resolve(&expr, &|_| None, Some(ty)).unwrap();
            let cpp = render_sink(&typed, &|_| unreachable!()).unwrap();
            source.push_str(&format!("assert((uint64_t)({cpp}) == {expected}ULL);\n"));
        }
        let wide_cases = [
            (
                binary(BinOp::Ashr, literal(128, 8, true), literal(8, 128, false)),
                "255",
            ),
            (
                binary(BinOp::Ashr, literal(128, 8, false), literal(1, 8, false)),
                "64",
            ),
            (
                binary(BinOp::Ashr, literal(1, 1, true), literal(255, 8, false)),
                "1",
            ),
            (
                binary(
                    BinOp::Ashr,
                    Expr::Unary(UnOp::Neg, Box::new(literal(128, 65, true))),
                    binary(BinOp::Shl, literal(1, 128, false), literal(64, 32, false)),
                ),
                "((static_cast<_harc_u128>(1) << 65) - 1)",
            ),
            (
                binary(
                    BinOp::Ashr,
                    binary(BinOp::Shl, literal(1, 128, true), literal(127, 32, false)),
                    literal(127, 32, false),
                ),
                "~static_cast<_harc_u128>(0)",
            ),
            (
                binary(BinOp::Shl, literal(1, 128, false), literal(127, 32, false)),
                "(static_cast<_harc_u128>(1) << 127)",
            ),
            (
                binary(BinOp::Shl, literal(1, 128, false), literal(128, 32, false)),
                "0",
            ),
            (
                binary(
                    BinOp::Shl,
                    literal(1, 128, false),
                    binary(BinOp::Shl, literal(1, 128, false), literal(100, 32, false)),
                ),
                "0",
            ),
            (
                Expr::Unary(UnOp::BitNot, Box::new(literal(0, 128, false))),
                "~static_cast<_harc_u128>(0)",
            ),
            (
                Expr::Unary(UnOp::Neg, Box::new(literal(1, 65, true))),
                "((static_cast<_harc_u128>(1) << 65)-1)",
            ),
            (
                binary(
                    BinOp::Lt,
                    Expr::Unary(UnOp::Neg, Box::new(literal(1, 128, true))),
                    literal(0, 128, true),
                ),
                "1",
            ),
            (
                binary(
                    BinOp::Mul,
                    Expr::Unary(UnOp::BitNot, Box::new(literal(0, 128, false))),
                    literal(2, 128, false),
                ),
                "(~static_cast<_harc_u128>(0)-1)",
            ),
        ];
        for (expr, expected) in wide_cases {
            let typed = resolve(&expr, &|_| None, None).unwrap();
            let cpp = render(&typed, &|_| unreachable!()).unwrap();
            source.push_str(&format!(
                "assert(static_cast<_harc_u128>({cpp}) == ({expected}));\n"
            ));
        }
        // Lambda temporaries must not shadow user locals in argument expressions.
        source.push_str("uint64_t v=1, n=1; int64_t bits=-128;\n");
        let shifted = binary(
            BinOp::Shl,
            Expr::Local(crate::ir::LocalId(0)),
            Expr::Local(crate::ir::LocalId(1)),
        );
        let typed = resolve(
            &shifted,
            &|_| Some(IrType::UInt(Some(8))),
            Some(IrType::UInt(Some(64))),
        )
        .unwrap();
        let cpp = render_sink(&typed, &|e| match e {
            Expr::Local(id) => Ok(if id.0 == 0 { "v" } else { "n" }.into()),
            _ => unreachable!(),
        })
        .unwrap();
        source.push_str(&format!("assert(({cpp}) == 2);\n"));
        let typed = resolve(
            &Expr::Local(crate::ir::LocalId(0)),
            &|_| Some(IrType::SInt(Some(8))),
            None,
        )
        .unwrap();
        let cpp = render_sink(&typed, &|_| Ok("bits".into())).unwrap();
        source.push_str(&format!("assert(({cpp}) == -128);\n"));
        source.push_str("}\n");
        std::fs::write(path.join("test.cpp"), source).unwrap();
        let output = std::process::Command::new("c++")
            .args([
                "-std=c++20",
                "-fsanitize=undefined",
                "-fno-sanitize-recover=undefined",
            ])
            .arg("-I")
            .arg(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("runtime"))
            .arg(path.join("test.cpp"))
            .arg("-o")
            .arg(path.join("test"))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(std::process::Command::new(path.join("test"))
            .status()
            .unwrap()
            .success());
        std::fs::remove_dir_all(path).unwrap();
    }
}
