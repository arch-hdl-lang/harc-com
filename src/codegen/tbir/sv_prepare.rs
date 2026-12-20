//! Fail-closed preparation for the initial scalar SV semantics backend.
use crate::codegen::emission::EmitError;
use crate::ir::{
    self, Expr, IrType, ResolvedAssignment, ResolvedCondition, Stmt, TbProgram, Terminator,
};

fn unsupported(message: &str) -> EmitError {
    EmitError(format!("SV integer semantics: {message}"))
}

/// Prepare a separate program: executable legacy IR in the caller is untouched.
/// Supported scope is scalar assignments, conditions, leaf diagnostics, and fixed waits.
pub fn prepare(program: &TbProgram) -> Result<TbProgram, EmitError> {
    if !program.records.is_empty()
        || !program.components.is_empty()
        || !program.transactors.is_empty()
        || !program.scoreboards.is_empty()
        || !program.covgroups.is_empty()
        || !program.constraint_sites.is_empty()
        || !program.property_checks.is_empty()
        || !program.cover_checks.is_empty()
        || !program.cycle_handlers.is_empty()
        || !program.regblocks.is_empty()
        || !program.probes.is_empty()
    {
        return Err(unsupported(
            "this initial mode supports scalar tests only; schemas/constraints are not supported",
        ));
    }
    if program.testbenches.iter().any(|tb| {
        !tb.state_fields.is_empty()
            || !tb.scalar_fields.is_empty()
            || !tb.queue_fields.is_empty()
            || !tb.record_fields.is_empty()
    }) {
        return Err(unsupported(
            "testbench host state is outside the initial scalar-local subset",
        ));
    }
    let report = ir::passes::sv_integer_sizing::run(program);
    let mut result = program.clone();
    for function in &mut result.functions {
        function.sv_assignments = Some(Vec::new());
        function.sv_conditions = Some(Vec::new());
    }
    for row in report.assignments {
        let expression = row.result.map_err(|error| {
            unsupported(&format!(
                "fn{} bb{} stmt{}: {error}",
                row.function.0, row.block.0, row.statement
            ))
        })?;
        // Validate every operation before producing any output.
        super::sv_integer::render_sink(&expression, &|_| Ok("0ULL".into()))?;
        let function = &mut result.functions[row.function.index()];
        if !matches!(function.locals[row.destination.index()].ty, IrType::Bool) {
            function.locals[row.destination.index()].ty = if expression.ty.signed {
                IrType::SInt(Some(expression.ty.width))
            } else {
                IrType::UInt(Some(expression.ty.width))
            };
        }
        function
            .sv_assignments
            .as_mut()
            .unwrap()
            .push(ResolvedAssignment {
                block: row.block,
                statement: row.statement,
                destination: row.destination,
                expression,
            });
    }
    for function in &mut result.functions {
        // The assignment pass has replaced legacy inference with source types.
        // Conditions are self-determined: converting to bool before evaluation
        // would incorrectly discard every bit except bit zero.
        for (block_index, block) in function.blocks.iter().enumerate() {
            let locations = block
                .stmts
                .iter()
                .enumerate()
                .filter_map(|(index, stmt)| {
                    matches!(stmt, Stmt::AssertCheck { .. } | Stmt::AssumeCheck { .. })
                        .then_some(Some(index))
                })
                .chain(matches!(block.terminator, Terminator::Branch(..)).then_some(None));
            for statement in locations {
                let block = ir::BlockId(block_index as u32);
                let sources: Vec<_> = function
                    .condition_sources
                    .iter()
                    .filter(|source| source.block == block && source.statement == statement)
                    .collect();
                let [source] = sources.as_slice() else {
                    return Err(unsupported(
                        "missing or ambiguous condition source provenance",
                    ));
                };
                let source_expr = ir::integer_source::lower(&source.expression, &|name| {
                    source.bindings.get(name).copied()
                })
                .map_err(|error| unsupported(&error.to_string()))?;
                let expression = ir::integer_semantics::resolve(
                    &source_expr,
                    &|expr| match expr {
                        Expr::Local(id) => function
                            .locals
                            .get(id.index())
                            .map(|local| local.ty.clone()),
                        _ => None,
                    },
                    None,
                )
                .map_err(|error| unsupported(&error.to_string()))?;
                super::sv_integer::render(&expression, &|_| Ok("0ULL".into()))?;
                function
                    .sv_conditions
                    .as_mut()
                    .unwrap()
                    .push(ResolvedCondition {
                        block,
                        statement,
                        expression,
                    });
            }
        }
        for local in &function.locals {
            if !matches!(
                local.ty,
                IrType::Bool | IrType::UInt(Some(1..=64)) | IrType::SInt(Some(1..=64))
            ) {
                return Err(unsupported(&format!(
                    "local {} has unsupported type {:?}",
                    local.name, local.ty
                )));
            }
        }
        for block in &function.blocks {
            for stmt in &block.stmts {
                match stmt {
                    Stmt::Assign(..) => {}
                    Stmt::AssertCheck { on_fail, .. } | Stmt::AssumeCheck { on_fail, .. } => {
                        if on_fail
                            .args
                            .iter()
                            .any(|arg| !matches!(arg.expr, Expr::Local(_)))
                        {
                            return Err(unsupported("assertion diagnostics support local values only; compute expressions in a local first"));
                        }
                    }
                    Stmt::Log { .. } => {
                        ir::visit::try_visit_stmt_exprs(stmt, &mut |expr| {
                            if matches!(expr, Expr::Local(_)) {
                                Ok(())
                            } else {
                                Err(unsupported("logging supports local values only; compute expressions in a local first"))
                            }
                        })?;
                    }
                    _ => {
                        return Err(unsupported(
                            "statement is outside the scalar assignment/check/logging subset",
                        ))
                    }
                }
            }
            match &block.terminator {
                Terminator::Return | Terminator::Jump(_) | Terminator::Branch(..) => {}
                Terminator::WaitCycles(Expr::Literal { .. }, _, _) => {}
                _ => return Err(unsupported(
                    "control flow supports only source-resolved branches, fixed cycle waits, returns and jumps",
                )),
            }
        }
    }
    result.requires_sv_preparation = false;
    Ok(result)
}
