//! Source-located strict-fit checks for explicit covergroup bins.

use super::{Checker, Diagnostic, Scope, Ty};
use crate::ast::{
    CoverItem, CoverTrigger, CovergroupDecl, Expr, ExprKind, SourceId, SourceSite, TypeExpr,
};
use crate::codegen::tbir::{hook_field_key, source_coverpoint_shape};
use crate::ir::lower::{
    covergroups::{
        bin_fit_error, constant_bin_bound, hook_call_arg_names, lower_bin_bound, lower_hook_call,
        lower_point_target,
    },
    fold_const_exact,
    helpers::ir_type_of,
};
use crate::ir::IrType;
use std::collections::HashMap;

impl Checker<'_> {
    pub(super) fn check_covergroup_instance(&mut self, ty: &TypeExpr, scope: &Scope) {
        let Ty::Named(group_name) = self.type_of(ty) else {
            return;
        };
        let Some((group, source)) = self.covergroups.get(&group_name) else {
            return;
        };
        let Some(CoverTrigger::Hook { call, .. }) = &group.trigger else {
            return;
        };
        // The same group may be instantiated in different testbenches.
        // Resolve the receiver from the scope of this instance.
        let Ok((receiver, method)) = lower_hook_call(&group.name.name, call) else {
            return;
        };
        let mut scope = scope;
        let mut owner = None;
        for (index, field) in receiver.iter().enumerate() {
            let Some(Ty::Named(name)) = scope.get(field) else {
                return;
            };
            owner = Some(name);
            if index + 1 != receiver.len() {
                let Some(members) = self.members.get(name) else {
                    return;
                };
                scope = members;
            }
        }
        let Some(owner) = owner else {
            return;
        };
        let Some(signature) = self.calls.get(&format!("{owner}.{method}")) else {
            return;
        };
        let Ok(args) = hook_call_arg_names(&group.name.name, call) else {
            return;
        };
        if !args.iter().map(String::as_str).eq(signature
            .params
            .iter()
            .map(|param| param.name.name.as_str()))
        {
            return;
        }

        let mut hook_types = HashMap::new();
        for (param, ty) in signature.params.iter().zip(&signature.param_types) {
            let arg = &param.name.name;
            let scalar = ir_type_of(param.ty.as_ref());
            if matches!(scalar, IrType::UInt(_) | IrType::SInt(_) | IrType::Bool) {
                hook_types.insert(arg.clone(), scalar);
            } else if let Ty::Named(record) = ty {
                if let Some(fields) = self.members.get(record) {
                    for (field, ty) in fields {
                        let (element, indexed) = match ty {
                            Ty::Aggregate(kind, elements, _) if kind == "Vec" => {
                                (elements.first().unwrap_or(ty), true)
                            }
                            _ => (ty, false),
                        };
                        let scalar = match element {
                            Ty::Named(name) if self.enum_names.contains(name) => {
                                Some(IrType::SInt(None))
                            }
                            _ => scalar_type(element),
                        };
                        if let Some(scalar) = scalar {
                            hook_types.insert(hook_field_key(arg, field, indexed), scalar);
                        }
                    }
                }
            }
        }
        let errors = self.covergroup_bin_diagnostics(group, *source, &args, &hook_types);
        self.errors.extend(errors);
    }

    pub(super) fn covergroup_bin_diagnostics(
        &self,
        group: &CovergroupDecl,
        source: SourceId,
        hook_params: &[String],
        hook_types: &HashMap<String, IrType>,
    ) -> Vec<Diagnostic> {
        let mut errors = Vec::new();
        let group_name = &group.name.name;
        for item in &group.items {
            let CoverItem::Point(point) = item else {
                continue;
            };
            if point.bins.is_empty() {
                continue;
            }
            let point_name = &point.name.name;
            let Ok(target) = lower_point_target(
                group_name,
                point_name,
                &point.target,
                hook_params,
                &self.cover_helpers,
                &self.extern_functions,
                &self.constants,
            ) else {
                continue;
            };
            let Some((width, signed)) = source_coverpoint_shape(&target, hook_types) else {
                continue;
            };
            for bin in &point.bins {
                visit_bounds(&bin.spec, &mut |bound| {
                    let exact = match lower_bin_bound(
                        group_name,
                        &bin.name.name,
                        bound,
                        &self.constants,
                        hook_params,
                        &self.cover_helpers,
                        &self.extern_functions,
                    ) {
                        Ok(lowered) => constant_bin_bound(&lowered),
                        // An integer literal wider than the sampler's
                        // constant carrier still has an exact source value.
                        Err(_) if matches!(bound.kind.as_ref(), ExprKind::Int(_)) => {
                            fold_const_exact(bound, &self.constants, "")
                                .ok()
                                .map(|value| value.exact)
                        }
                        Err(_) => None,
                    };
                    let Some(value) = exact else {
                        return;
                    };
                    if let Some(message) = bin_fit_error(
                        group_name,
                        point_name,
                        &bin.name.name,
                        &value,
                        width,
                        signed,
                    ) {
                        errors.push(Diagnostic {
                            code: "E_COVER_BIN",
                            message,
                            site: SourceSite::new(source, bound.span),
                            declaration: None,
                        });
                    }
                });
            }
        }
        errors
    }
}

fn scalar_type(ty: &Ty) -> Option<IrType> {
    match ty {
        Ty::Bool => Some(IrType::Bool),
        Ty::Scalar(width, false) => Some(IrType::UInt(Some(*width))),
        Ty::Scalar(width, true) => Some(IrType::SInt(Some(*width))),
        _ => None,
    }
}

fn visit_bounds(spec: &Expr, visit: &mut impl FnMut(&Expr)) {
    match spec.kind.as_ref() {
        ExprKind::SetLit(items) => {
            for item in items {
                visit_bounds(item, visit);
            }
        }
        ExprKind::RangeLit { lo, hi, .. } => {
            for bound in [lo, hi].into_iter().flatten() {
                visit(bound);
            }
        }
        ExprKind::Paren(inner) => visit_bounds(inner, visit),
        _ => visit(spec),
    }
}
