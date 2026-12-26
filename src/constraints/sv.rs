//! Resolve scalar randomize clauses with the procedural SV sizing rules.

use crate::ast::{Expr as AstExpr, ExprKind};
use crate::ir::integer_semantics::{SizingError, TypedExpr};
use crate::ir::{integer_source, ConstraintSite, Expr, IrType, LocalId, RecordSchema, TypedLocal};
use std::cell::RefCell;
use std::collections::BTreeMap;

mod relations;
pub(crate) use relations::value_index as relation_value_index;
use relations::{RecordArgument, Relations};

#[derive(Debug, Clone)]
pub struct SvConstraintSource {
    pub keep_count: usize,
    pub bindings: BTreeMap<String, LocalId>,
}

#[derive(Debug, Clone)]
pub struct SvCapture {
    pub name: String,
    pub local: LocalId,
    pub field: Option<String>,
    pub ty: IrType,
}

#[derive(Debug, Clone)]
pub struct SvConstraints {
    /// Resolved local leaves index fields first, then snapshots.
    pub fields: Vec<(String, IrType)>,
    pub captures: Vec<SvCapture>,
    pub clauses: Vec<TypedExpr>,
    pub relation_values: Vec<TypedExpr>,
}

pub(crate) const UNRESOLVED_CAPTURE: SizingError = SizingError(
    "SV runtime capture type is unresolved without interface metadata or source sizing",
);

pub(crate) fn lower(
    site: &ConstraintSite,
    target_schema: crate::ir::RecordId,
    locals: &[TypedLocal],
    records: &[RecordSchema],
    local_type: &impl Fn(LocalId) -> Option<IrType>,
    constants: Option<&BTreeMap<String, Expr>>,
    relation_declarations: &BTreeMap<String, crate::ast::RelationDecl>,
) -> Result<SvConstraints, (crate::lexer::Span, SizingError)> {
    let record = records.get(target_schema.index()).ok_or((
        site.target.span,
        SizingError("SV randomize target schema is missing"),
    ))?;
    let source = site.sv_source.as_ref().ok_or((
        site.target.span,
        SizingError("SV randomize binding provenance is missing"),
    ))?;
    if source.keep_count > site.constraints.len() {
        return Err((
            site.target.span,
            SizingError("invalid SV keep clause count"),
        ));
    }
    let ExprKind::Ident(target) = site.target.kind.as_ref() else {
        return Err((
            site.target.span,
            SizingError("SV randomize requires a local target"),
        ));
    };
    let captures = RefCell::new(Vec::<(String, LocalId, Option<String>, Option<IrType>)>::new());
    let leaf = |expr: &Expr| match expr {
        Expr::Local(id) => {
            if let Some(field) = record.fields.get(id.index()) {
                Some(field.ty.clone())
            } else {
                captures
                    .borrow()
                    .get(id.index() - record.fields.len())?
                    .3
                    .clone()
            }
        }
        _ => None,
    };
    let add_capture = |name: String, local, field: Option<String>, ty: Option<IrType>| {
        let mut captures = captures.borrow_mut();
        let index = captures
            .iter()
            .position(|capture| capture.1 == local && capture.2 == field)
            .unwrap_or_else(|| {
                let index = captures.len();
                captures.push((name, local, field, ty));
                index
            });
        Expr::Local(LocalId((record.fields.len() + index) as u32))
    };
    let field = |name: &str| {
        record
            .fields
            .iter()
            .position(|field| field.name == name)
            .map(|index| Expr::Local(LocalId(index as u32)))
    };
    let constant = |name: &str| constants?.get(name).cloned();
    let binding = |name: &str| source.bindings.get(name).copied();
    let scalar_capture = |name: &str| {
        let local = binding(name)?;
        let ty = local_type(local);
        let storage = ty.as_ref().unwrap_or(&locals.get(local.index())?.ty);
        if !matches!(
            storage,
            IrType::Bool | IrType::UInt(_) | IrType::SInt(_) | IrType::Unknown
        ) {
            return None;
        }
        Some(add_capture(name.into(), local, None, ty))
    };
    let relations = Relations::new(relation_declarations);
    let record_at = |local: LocalId| match locals.get(local.index())?.ty {
        IrType::Record(schema) => Some(RecordArgument {
            schema,
            capture: Some(local),
        }),
        _ => None,
    };
    let schema_name = |id: crate::ir::RecordId| records.get(id.index()).map(|r| r.name.as_str());
    let argument_field = |arg: RecordArgument, name: &str| {
        let Some(local) = arg.capture else {
            return field(name);
        };
        let member = records.get(arg.schema.index())?.field(name)?;
        if member.vec_len.is_some() {
            return None;
        }
        let owner = &locals.get(local.index())?.name;
        Some(add_capture(
            format!("{owner}.{name}"),
            local,
            Some(name.into()),
            Some(member.ty.clone()),
        ))
    };
    let mut clauses = Vec::with_capacity(site.constraints.len());
    let mut unresolved = None;
    for (index, ast) in site.constraints.iter().enumerate() {
        let at_call_site = index >= source.keep_count;
        let named = |expr: &AstExpr| match expr.kind.as_ref() {
            ExprKind::Ident(name) => field(&name.name).or_else(|| {
                if at_call_site && binding(&name.name).is_some() {
                    scalar_capture(&name.name)
                } else {
                    constant(&name.name)
                }
            }),
            ExprKind::Field { target: base, name } => {
                if at_call_site {
                    if matches!(base.kind.as_ref(), ExprKind::Ident(base) if base.name == target.name)
                    {
                        return field(&name.name);
                    }
                    if let Some(value @ Expr::RecordField { local, .. }) =
                        integer_source::named_leaf(expr, &binding, locals, records, None)
                    {
                        let ty = integer_source::record_leaf_type(&value, locals, records)?;
                        return Some(add_capture(
                            integer_source::port_key(expr)?,
                            local,
                            Some(name.name.clone()),
                            Some(ty),
                        ));
                    }
                }
                let key = integer_source::port_key(expr)?;
                if at_call_site && binding(key.split('.').next()?).is_some() {
                    return None;
                }
                constant(&key)
            }
            _ => None,
        };
        let record_binding = |name: &str| {
            if !at_call_site {
                return None;
            }
            if name == target.name {
                Some(RecordArgument {
                    schema: target_schema,
                    capture: None,
                })
            } else if record.field(name).is_none() {
                record_at(binding(name)?)
            } else {
                None
            }
        };
        let typed = match relations.lower_clause(
            ast,
            &named,
            &record_binding,
            &constant,
            &argument_field,
            &schema_name,
            &leaf,
        ) {
            Ok(typed) => typed,
            Err(error)
                if error.0 == "missing integral leaf type"
                    && captures.borrow().iter().any(|capture| capture.3.is_none()) =>
            {
                unresolved.get_or_insert((ast.span, UNRESOLVED_CAPTURE));
                continue;
            }
            Err(error) => return Err((ast.span, error)),
        };
        // Validate the solver subset in inspection mode as well.
        crate::solver::sv_z3::predicate(&typed, &|_, _| Some("operand".into()))
            .map_err(|error| (ast.span, error))?;
        clauses.push(typed);
    }
    if let Some(error) = unresolved {
        return Err(error);
    }
    let relation_values = relations.values.into_inner();
    let captures = captures
        .into_inner()
        .into_iter()
        .map(|(name, local, field, ty)| {
            let ty = ty.ok_or((site.target.span, UNRESOLVED_CAPTURE))?;
            Ok(SvCapture {
                name,
                local,
                field,
                ty,
            })
        })
        .collect::<Result<_, _>>()?;
    Ok(SvConstraints {
        fields: record
            .fields
            .iter()
            .map(|f| (f.name.clone(), f.ty.clone()))
            .collect(),
        captures,
        clauses,
        relation_values,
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
