//! Resolve scalar randomize clauses with the procedural SV sizing rules.

use crate::ast::{Expr as AstExpr, ExprKind};
use crate::ir::integer_semantics::{resolve, SizingError, TypedExpr};
use crate::ir::{integer_source, Expr, IrType, LocalId, RecordSchema};

#[derive(Debug, Clone)]
pub struct SvConstraints {
    /// A resolved local leaf denotes a solver field by its schema position.
    pub fields: Vec<(String, IrType)>,
    pub clauses: Vec<TypedExpr>,
}

pub(crate) fn lower(
    record: &RecordSchema,
    keeps: &[AstExpr],
    with_body: &[AstExpr],
    target: &str,
    constant: &impl Fn(&str) -> Option<Expr>,
) -> Result<SvConstraints, (crate::lexer::Span, SizingError)> {
    let leaf = |expr: &Expr| match expr {
        Expr::Local(id) => record.fields.get(id.index()).map(|field| field.ty.clone()),
        _ => None,
    };
    let field = |name: &str| {
        record
            .fields
            .iter()
            .position(|field| field.name == name)
            .map(|index| Expr::Local(LocalId(index as u32)))
    };
    let clauses = keeps.iter().map(|expr| (expr, None))
        .chain(with_body.iter().map(|expr| (expr, Some(target))))
        .map(|(source, target)| {
            let named = |expr: &AstExpr| match expr.kind.as_ref() {
                ExprKind::Ident(name) => field(&name.name).or_else(|| constant(&name.name)),
                ExprKind::Field { target: base, name } => {
                    if matches!(base.kind.as_ref(), ExprKind::Ident(base) if Some(base.name.as_str()) == target) {
                        field(&name.name)
                    } else {
                        integer_source::port_key(expr).and_then(|key| constant(&key))
                    }
                }
                _ => None,
            };
            integer_source::lower_with_names(source, &|_| None, &|_| None, &leaf, &named)
                .and_then(|expr| resolve(&expr, &leaf, None))
                .map_err(|err| (source.span, err))
        })
        .collect::<Result<_, _>>()?;
    Ok(SvConstraints {
        fields: record
            .fields
            .iter()
            .map(|f| (f.name.clone(), f.ty.clone()))
            .collect(),
        clauses,
    })
}

pub(crate) fn scalar_record(record: &RecordSchema) -> bool {
    record.fields.iter().all(|f| {
        f.vec_len.is_none()
            && f.attr_src.is_empty()
            && matches!(
                f.ty,
                IrType::Bool | IrType::UInt(Some(1..=128)) | IrType::SInt(Some(1..=128))
            )
    })
}
