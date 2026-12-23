//! Fail-closed preparation for the initial scalar SV semantics backend.
use crate::codegen::emission::EmitError;
use crate::ir::{self, Expr, IrType, ResolvedAssignment, Stmt, TbProgram, Terminator};

fn unsupported(message: &str) -> EmitError {
    EmitError(format!("SV integer semantics: {message}"))
}

/// Prepare a separate program: executable legacy IR in the caller is untouched.
/// Supported scope is scalar local assignments, leaf-only logging, and fixed waits.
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
    for function in &result.functions {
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
                            "statement is outside the initial scalar assignment/logging subset",
                        ))
                    }
                }
            }
            match &block.terminator {
                Terminator::Return | Terminator::Jump(_) => {}
                Terminator::WaitCycles(Expr::Literal { .. }, _, _) => {}
                _ => return Err(unsupported(
                    "control flow supports only fixed cycle waits and unconditional returns/jumps",
                )),
            }
        }
    }
    Ok(result)
}
