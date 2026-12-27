//! Read-only, assignment-scoped preview of the #941 SV integer contract.
//!
//! Resolves captured source without rewriting executable TB-IR.

use crate::ast::{Expr as AstExpr, ExprKind, SourceId};
use crate::ir::integer_semantics::{resolve, SizingError, TypedExpr};
use crate::ir::{BlockId, Expr, FunctionId, IrType, LocalId, Stmt, TbProgram};
use std::fmt::{self, Display, Formatter};

#[derive(Debug)]
pub struct AssignmentSizing {
    pub function: FunctionId,
    pub block: BlockId,
    pub statement: usize,
    pub destination: LocalId,
    pub result: Result<TypedExpr, SizingError>,
}

#[derive(Debug, Default)]
pub struct SizingReport {
    pub assignments: Vec<AssignmentSizing>,
    pub expressions: Vec<ExpressionSizing>,
    pub warnings: Vec<SizingWarning>,
    pub constraints: Vec<ConstraintSizing>,
}

#[derive(Debug)]
pub struct ConstraintSizing {
    pub site: crate::ir::ConstraintRef,
    pub source_id: SourceId,
    pub result: Result<crate::constraints::sv::SvConstraints, (crate::lexer::Span, SizingError)>,
}

impl ConstraintSizing {
    pub fn capture_type_unresolved(&self) -> bool {
        matches!(&self.result, Err((_, error)) if *error == crate::constraints::sv::UNRESOLVED_CAPTURE)
    }
}

#[derive(Debug)]
pub struct ExpressionSizing {
    pub function: FunctionId,
    pub block: BlockId,
    pub statement: Option<usize>,
    pub context: &'static str,
    pub result: Result<TypedExpr, SizingError>,
}

#[derive(Debug)]
pub struct SizingWarning {
    pub source_id: SourceId,
    pub span: crate::lexer::Span,
    pub code: &'static str,
    pub message: String,
}

mod warnings;
use warnings::inspect;

fn scalar_type(expr: &TypedExpr) -> IrType {
    if expr.ty.signed {
        IrType::SInt(Some(expr.ty.width))
    } else {
        IrType::UInt(Some(expr.ty.width))
    }
}

struct SourceScope<'a> {
    program: &'a TbProgram,
    function: &'a crate::ir::TbFunction,
    bindings: &'a std::collections::BTreeMap<String, LocalId>,
    ports: &'a std::collections::BTreeMap<String, crate::ir::PortRef>,
}

impl SourceScope<'_> {
    fn lower(
        &self,
        source: &AstExpr,
        leaf: &impl Fn(&Expr) -> Option<IrType>,
    ) -> Result<Expr, SizingError> {
        let binding = |name: &str| self.bindings.get(name).copied();
        crate::ir::integer_source::lower_with_names(
            source,
            &binding,
            &|key| self.ports.get(key).cloned(),
            leaf,
            &|expr| {
                crate::ir::integer_source::named_leaf(
                    expr,
                    &binding,
                    &self.function.locals,
                    &self.program.records,
                    self.program.sv_constants.as_ref(),
                )
            },
        )
    }

    fn inspect(
        &self,
        source: &AstExpr,
        typed: &TypedExpr,
        source_id: SourceId,
        leaf: &impl Fn(&Expr) -> Option<IrType>,
        warnings: &mut Vec<SizingWarning>,
    ) {
        let natural_width = |expr: &AstExpr| {
            let expr = self.lower(expr, leaf).ok()?;
            Some(resolve(&expr, leaf, None).ok()?.ty.width)
        };
        inspect(source, typed, source_id, &natural_width, warnings);
    }
}

fn assignment_scope<'a>(
    program: &'a TbProgram,
    function: &'a crate::ir::TbFunction,
    source: &'a crate::ir::AssignmentSource,
) -> SourceScope<'a> {
    SourceScope {
        program,
        function,
        bindings: &source.bindings,
        ports: &source.ports,
    }
}

/// Inspect freshly lowered IR. Callers that rewrite statements, block layout,
/// or types must clear assignment, condition, and write source tables first.
/// These tables record coordinates and bindings from the original lowering.
pub fn run(program: &TbProgram) -> SizingReport {
    let mut report = SizingReport::default();
    for function in &program.functions {
        // Source declaration types are authoritative; legacy inferred local
        // types are not. Infer the latter again from captured source trees.
        let mut types = std::collections::HashMap::new();
        for (index, parameter) in function.params.iter().enumerate() {
            types.insert(LocalId(index as u32), parameter.ty.clone());
        }
        if let Some(ret) = function.ret {
            if let Some(local) = function.locals.get(ret.index()) {
                types.insert(ret, local.ty.clone());
            }
        }
        for source in &function.assignment_sources {
            if source.declaration == Some(true) {
                if let Some(local) = function.locals.get(source.destination.index()) {
                    types.insert(source.destination, local.ty.clone());
                }
            }
        }
        // Compiler-generated port snapshots have no source declaration but
        // acquire their exact type from the elaborated interface.
        for block in &function.blocks {
            for stmt in &block.stmts {
                if let Stmt::DutRead(id, port) = stmt {
                    if !function
                        .assignment_sources
                        .iter()
                        .any(|s| s.destination == *id)
                    {
                        if let Some(ty) = &port.value_type {
                            types.insert(*id, ty.clone());
                        }
                    }
                }
            }
        }
        // Usually one sweep suffices (source order); a fixed point also handles
        // CFG block order without interpreting control flow or changing types
        // on later assignments. Missing/cyclic dependencies remain unresolved.
        loop {
            let mut progress = false;
            for source in &function.assignment_sources {
                if source.declaration != Some(false) || types.contains_key(&source.destination) {
                    continue;
                }
                let leaf = |expr: &Expr| match expr {
                    Expr::Local(id) => types.get(id).cloned(),
                    Expr::Port(port) => port.value_type.clone(),
                    _ => crate::ir::integer_source::record_leaf_type(
                        expr,
                        &function.locals,
                        &program.records,
                    ),
                };
                if let Some(expr) = source.expression.as_ref().and_then(|ast| {
                    assignment_scope(program, function, source)
                        .lower(ast, &leaf)
                        .and_then(|expr| resolve(&expr, &leaf, None))
                        .ok()
                }) {
                    types.insert(source.destination, scalar_type(&expr));
                    progress = true;
                }
            }
            if !progress {
                break;
            }
        }
        let leaf = |expr: &Expr| match expr {
            Expr::Local(id) => types.get(id).cloned(),
            Expr::Port(port) => port.value_type.clone(),
            _ => crate::ir::integer_source::record_leaf_type(
                expr,
                &function.locals,
                &program.records,
            ),
        };
        for (block_index, block) in function.blocks.iter().enumerate() {
            for (statement, stmt) in block.stmts.iter().enumerate() {
                if let Stmt::Assign(destination, _) | Stmt::DutRead(destination, _) = stmt {
                    let sources: Vec<_> = function
                        .assignment_sources
                        .iter()
                        .filter(|source| {
                            source.block == BlockId(block_index as u32)
                                && source.statement == statement
                                && source.destination == *destination
                        })
                        .collect();
                    let result = if let [source] = sources.as_slice() {
                        source
                            .expression
                            .as_ref()
                            .ok_or(SizingError(
                                "implicit initialization has no source expression",
                            ))
                            .and_then(|ast| {
                                assignment_scope(program, function, source).lower(ast, &leaf)
                            })
                            .and_then(|expr| {
                                if source.declaration == Some(false) {
                                    resolve(&expr, &leaf, None)
                                } else {
                                    let destination = types.get(destination).cloned().ok_or(
                                        SizingError("source destination type is unresolved"),
                                    )?;
                                    resolve(&expr, &leaf, Some(destination))
                                }
                            })
                    } else if sources.is_empty()
                        && matches!(stmt, Stmt::DutRead(..))
                        && function.port_snapshots.contains(destination)
                    {
                        let Stmt::DutRead(_, port) = stmt else {
                            unreachable!()
                        };
                        resolve(&Expr::Port(port.clone()), &leaf, None)
                    } else {
                        Err(SizingError(
                            "missing or ambiguous assignment source provenance",
                        ))
                    };
                    if let (Ok(typed), [source]) = (&result, sources.as_slice()) {
                        if let Some(expr) = &source.expression {
                            assignment_scope(program, function, source).inspect(
                                expr,
                                typed,
                                source.source_id,
                                &leaf,
                                &mut report.warnings,
                            );
                        }
                    }
                    report.assignments.push(AssignmentSizing {
                        function: function.id,
                        block: BlockId(block_index as u32),
                        statement,
                        destination: *destination,
                        result,
                    });
                }
            }
        }
        for block in &function.blocks {
            let crate::ir::Terminator::Randomize {
                target,
                constraints,
                ..
            } = block.terminator
            else {
                continue;
            };
            let Some(site) = program.constraint_sites.get(constraints.index()) else {
                continue;
            };
            if site.sv_source.is_none() {
                continue;
            }
            let record = function.locals.get(target.index()).and_then(|local| {
                let IrType::Record(id) = local.ty else {
                    return None;
                };
                Some(id)
            });
            let result = record
                .ok_or((
                    site.target.span,
                    SizingError("SV randomize target schema is missing"),
                ))
                .and_then(|record| {
                    crate::constraints::sv::lower(
                        site,
                        record,
                        &function.locals,
                        &program.records,
                        &|id| types.get(&id).cloned(),
                        program.sv_constants.as_ref(),
                        &program.sv_relations,
                    )
                });
            report.constraints.push(ConstraintSizing {
                site: constraints,
                source_id: site.source_id,
                result,
            });
        }
        for (context, sources) in [
            ("condition", &function.condition_sources),
            ("DUT write", &function.write_sources),
        ] {
            for source in sources {
                let scope = SourceScope {
                    program,
                    function,
                    bindings: &source.bindings,
                    ports: &source.ports,
                };
                let result = (|| {
                    let destination = if context == "DUT write" {
                        let statement = source
                            .statement
                            .ok_or(SizingError("missing DUT write site"))?;
                        let Some(Stmt::DutWrite(port, _)) = function
                            .blocks
                            .get(source.block.index())
                            .and_then(|block| block.stmts.get(statement))
                        else {
                            return Err(SizingError("missing DUT write site"));
                        };
                        Some(port.value_type.clone().ok_or(SizingError(
                            "DUT write destination requires a resolved interface type",
                        ))?)
                    } else {
                        None
                    };
                    let expr = scope.lower(&source.expression, &leaf)?;
                    resolve(&expr, &leaf, destination)
                })();
                if let Ok(typed) = &result {
                    scope.inspect(
                        &source.expression,
                        typed,
                        source.source_id,
                        &leaf,
                        &mut report.warnings,
                    );
                }
                report.expressions.push(ExpressionSizing {
                    function: function.id,
                    block: source.block,
                    statement: source.statement,
                    context,
                    result,
                });
            }
        }
    }
    report.warnings.sort_by(|a, b| {
        (a.source_id.0, a.span.start, a.span.end, a.code, &a.message).cmp(&(
            b.source_id.0,
            b.span.start,
            b.span.end,
            b.code,
            &b.message,
        ))
    });
    report.warnings.dedup_by(|a, b| {
        a.source_id == b.source_id && a.span == b.span && a.code == b.code && a.message == b.message
    });
    report
}

impl Display for SizingReport {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "sv-integer-sizing (preview; source expressions; runtime unchanged)"
        )?;
        let mut unresolved = 0;
        for row in &self.assignments {
            write!(
                f,
                "  fn{} bb{} stmt{} %{} = ",
                row.function.0, row.block.0, row.statement, row.destination.0
            )?;
            match &row.result {
                Ok(expr) => writeln!(f, "{expr}")?,
                Err(error) => {
                    unresolved += 1;
                    writeln!(f, "UNRESOLVED: {error}")?;
                }
            }
        }
        for row in &self.expressions {
            write!(f, "  fn{} bb{} ", row.function.0, row.block.0)?;
            match row.statement {
                Some(statement) => write!(f, "stmt{statement} ")?,
                None => write!(f, "terminator ")?,
            }
            write!(f, "{} = ", row.context)?;
            match &row.result {
                Ok(expr) => writeln!(f, "{expr}")?,
                Err(error) => writeln!(f, "UNRESOLVED: {error}")?,
            }
        }
        writeln!(
            f,
            "  {} assignments: {} resolved, {unresolved} unresolved",
            self.assignments.len(),
            self.assignments.len() - unresolved
        )
    }
}
