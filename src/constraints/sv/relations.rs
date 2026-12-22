//! Expand hard relation calls with typed scalar argument boundaries.

use crate::ast::{self, CallArg, Expr as AstExpr, ExprKind, RelationBody, RelationDecl, TypeExpr};
use crate::ir::integer_semantics::{resolve, SizingError, TypedExpr};
use crate::ir::{integer_source, BinOp, Expr, IrType, LocalId, RecordId, UnOp};
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;

#[derive(Clone, Copy)]
pub(super) struct RecordArgument {
    pub schema: RecordId,
    /// None identifies the current solver target. Other records are snapshots.
    pub capture: Option<LocalId>,
}

enum Argument {
    Scalar(Expr),
    Record(RecordArgument),
}

struct Scope<'a> {
    named: &'a dyn Fn(&AstExpr) -> Option<Expr>,
    record: &'a dyn Fn(&str) -> Option<RecordArgument>,
}

pub(super) struct Relations<'a> {
    declarations: &'a BTreeMap<String, RelationDecl>,
    pub values: RefCell<Vec<TypedExpr>>,
    budget: Cell<u32>,
}

/// Keep relation temporaries separate from fields and captures, whose IDs
/// start at zero. The expansion budget keeps these ID ranges disjoint.
pub(crate) fn value_index(id: LocalId) -> usize {
    (u32::MAX - id.0) as usize
}

impl<'a> Relations<'a> {
    pub(super) fn new(declarations: &'a BTreeMap<String, RelationDecl>) -> Self {
        Self {
            declarations,
            values: RefCell::new(Vec::new()),
            budget: Cell::new(ast::RELATION_EXPANSION_BUDGET),
        }
    }

    fn bind(&self, value: TypedExpr) -> Result<Expr, SizingError> {
        // Report an unsupported operation at this clause even if another
        // clause needs interface metadata to finish sizing.
        crate::solver::sv_z3::render(&value, &|_, _| Some("operand".into()))?;
        let mut values = self.values.borrow_mut();
        let id = LocalId(u32::MAX - values.len() as u32);
        values.push(value);
        Ok(Expr::Local(id))
    }

    pub(super) fn leaf_type(
        &self,
        expr: &Expr,
        leaf: &impl Fn(&Expr) -> Option<IrType>,
    ) -> Option<IrType> {
        if let Expr::Local(id) = expr {
            if let Some(value) = self.values.borrow().get(value_index(*id)) {
                let ty = value.ty;
                return Some(if ty.signed {
                    IrType::SInt(Some(ty.width))
                } else {
                    IrType::UInt(Some(ty.width))
                });
            }
        }
        leaf(expr)
    }

    pub(super) fn lower_clause(
        &self,
        source: &AstExpr,
        named: &dyn Fn(&AstExpr) -> Option<Expr>,
        record: &dyn Fn(&str) -> Option<RecordArgument>,
        constant: &impl Fn(&str) -> Option<Expr>,
        field: &impl Fn(RecordArgument, &str) -> Option<Expr>,
        schema_name: &impl Fn(RecordId) -> Option<&'a str>,
        leaf: &impl Fn(&Expr) -> Option<IrType>,
    ) -> Result<TypedExpr, SizingError> {
        let environment = Environment {
            constant,
            field,
            schema_name,
            leaf,
        };
        let lowered = self.lower(source, &Scope { named, record }, &environment, &[])?;
        resolve(&lowered, &|expr| self.leaf_type(expr, leaf), None)
    }

    fn lower(
        &self,
        expr: &AstExpr,
        scope: &Scope<'_>,
        env: &Environment<'_, 'a>,
        stack: &[&str],
    ) -> Result<Expr, SizingError> {
        integer_source::lower_with_bindings(
            expr,
            &|_| None,
            &|_| None,
            &|expr| self.leaf_type(expr, &env.leaf),
            &|expr| {
                if let ExprKind::Call { callee, args } = expr.kind.as_ref() {
                    if let ExprKind::Ident(name) = callee.kind.as_ref() {
                        let relation = self
                            .declarations
                            .get(&name.name)
                            .ok_or(SizingError("unknown relation in SV hard constraint"))?;
                        return self.call(relation, args, scope, env, stack).map(Some);
                    }
                }
                Ok((scope.named)(expr))
            },
        )
    }

    fn call(
        &self,
        relation: &RelationDecl,
        args: &[CallArg],
        caller: &Scope<'_>,
        env: &Environment<'_, 'a>,
        stack: &[&str],
    ) -> Result<Expr, SizingError> {
        let name = relation.name.name.as_str();
        if stack.contains(&name) {
            return Err(SizingError("recursive relation in SV hard constraint"));
        }
        if stack.len() >= ast::RELATION_EXPANSION_MAX_DEPTH as usize {
            return Err(SizingError("SV relation expansion exceeds the depth limit"));
        }
        if relation.params.len() != args.len() {
            return Err(SizingError(
                "SV relation argument count does not match its parameters",
            ));
        }
        let clauses = match &relation.body {
            RelationBody::Alias(expr) => std::slice::from_ref(expr),
            RelationBody::Block(clauses) => clauses.as_slice(),
        };
        let cost = clauses.iter().fold(1u32, |sum, expr| {
            sum.saturating_add(ast::expr_node_count(expr))
        });
        self.budget.set(
            self.budget
                .get()
                .checked_sub(cost)
                .ok_or(SizingError("SV relation expansion exceeds the node budget"))?,
        );

        let leaf = |expr: &Expr| self.leaf_type(expr, &env.leaf);
        let mut arguments = BTreeMap::new();
        for (param, arg) in relation.params.iter().zip(args) {
            let actual = match arg {
                CallArg::Expr(expr) => expr,
                CallArg::Named { name, value, .. } if name.name == param.name.name => value,
                CallArg::Named { .. } => {
                    return Err(SizingError(
                        "named SV relation argument must match its parameter position",
                    ))
                }
            };
            let binding = if let Some(TypeExpr::Named { name, generics, .. }) = &param.ty {
                let key = integer_source::port_key(actual).ok_or(SizingError(
                    "SV relation record argument must name a local record",
                ))?;
                let record = (caller.record)(&key).ok_or(SizingError(
                    "SV relation record argument must name a local record",
                ))?;
                if !generics.is_empty()
                    || name.segments.len() != 1
                    || (env.schema_name)(record.schema) != Some(name.segments[0].name.as_str())
                {
                    return Err(SizingError(
                        "SV relation record argument type does not match its parameter",
                    ));
                }
                Argument::Record(record)
            } else if let Some(record) = param
                .ty
                .is_none()
                .then(|| integer_source::port_key(actual).and_then(|key| (caller.record)(&key)))
                .flatten()
            {
                Argument::Record(record)
            } else {
                let destination = param
                    .ty
                    .as_ref()
                    .map(|ty| {
                        crate::ir::lower::sv_constants::destination(ty)
                            .ok_or(SizingError("unsupported SV relation parameter type"))
                    })
                    .transpose()?;
                let value = self.lower(actual, caller, env, stack)?;
                Argument::Scalar(self.bind(resolve(&value, &leaf, destination)?)?)
            };
            if arguments
                .insert(param.name.name.as_str(), binding)
                .is_some()
            {
                return Err(SizingError("duplicate SV relation parameter"));
            }
        }
        let record = |name: &str| match arguments.get(name) {
            Some(Argument::Record(record)) => Some(*record),
            _ => None,
        };
        let named = |expr: &AstExpr| {
            let key = integer_source::port_key(expr)?;
            if let Some((base, member)) = key.split_once('.') {
                if arguments.contains_key(base) {
                    return (env.field)(record(base)?, member);
                }
            }
            match arguments.get(key.as_str()) {
                Some(Argument::Scalar(expr)) => Some(expr.clone()),
                Some(Argument::Record(_)) => None,
                None => (env.constant)(&key),
            }
        };
        let scope = Scope {
            named: &named,
            record: &record,
        };
        let mut active = stack.to_vec();
        active.push(name);
        // Conjoin block clauses as predicates. The result of both body forms
        // is a one-bit predicate even when a body expression is a wider BV.
        let mut predicates = clauses.iter().map(|clause| {
            let expr = self.lower(clause, &scope, env, &active)?;
            let predicate =
                Expr::Unary(UnOp::Not, Box::new(Expr::Unary(UnOp::Not, Box::new(expr))));
            self.bind(resolve(&predicate, &leaf, None)?)
        });
        let mut result = predicates.next().transpose()?.unwrap_or(Expr::Literal {
            value: 1,
            ty: IrType::Bool,
        });
        for predicate in predicates {
            // Materialize the conjunctions to bound the depth of the IR.
            let joined = Expr::Binary(BinOp::And, Box::new(result), Box::new(predicate?));
            result = self.bind(resolve(&joined, &leaf, None)?)?;
        }
        Ok(result)
    }
}

struct Environment<'a, 'schema> {
    constant: &'a dyn Fn(&str) -> Option<Expr>,
    field: &'a dyn Fn(RecordArgument, &str) -> Option<Expr>,
    schema_name: &'a dyn Fn(RecordId) -> Option<&'schema str>,
    leaf: &'a dyn Fn(&Expr) -> Option<IrType>,
}
