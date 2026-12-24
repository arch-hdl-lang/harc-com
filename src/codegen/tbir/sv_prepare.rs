//! Fail-closed preparation for the initial scalar SV semantics backend.
use crate::codegen::emission::{EmitError, EmitOpts};
use crate::ir::{
    self, Expr, IrType, ResolvedAssignment, ResolvedCondition, Stmt, TbProgram, Terminator,
};

fn unsupported(message: &str) -> EmitError {
    EmitError(format!("SV integer semantics: {message}"))
}

fn annotate_port(port: &mut ir::PortRef, opts: &EmitOpts, write: bool) -> Result<(), EmitError> {
    if port.port_path.len() != 1
        || !matches!(port.origin, ir::PortOrigin::Dut)
        || !matches!(port.access, ir::PortAccess::Port)
    {
        return Err(unsupported("only direct scalar DUT ports are supported"));
    }
    let interface = opts
        .dut_interface
        .as_ref()
        .ok_or_else(|| unsupported("DUT accesses require a typed interface catalog"))?;
    let entry = interface
        .port(&port.port_path[0])
        .ok_or_else(|| unsupported("DUT port is absent from the interface catalog"))?;
    if port.lane.is_some() && !entry.index_is_zero_based() {
        return Err(unsupported("SV indexed ports currently require zero-based unpacked ranges or descending packed ranges ending at zero"));
    }
    let (width, ty) = if port.lane.is_some() {
        if let Some(width) = entry.packed_lane_width() {
            if entry.resolved_width().is_none_or(|w| w > 128) {
                return Err(unsupported(
                    "packed indexed DUT storage must have width 1..=128",
                ));
            }
            (Some(width), entry.packed_lane_type().cloned().unwrap_or(IrType::UInt(Some(width))))
        } else if entry.unpacked_elements().is_some() {
            (entry.resolved_width(), entry.value_type().clone())
        } else {
            return Err(unsupported("DUT port has no indexed shape"));
        }
    } else {
        if entry.unpacked_elements().is_some() {
            return Err(unsupported("unpacked DUT port requires an index"));
        }
        (entry.resolved_width(), entry.value_type().clone())
    };
    if !matches!(
        ty,
        IrType::Bool | IrType::UInt(Some(1..=128)) | IrType::SInt(Some(1..=128))
    ) {
        return Err(unsupported(
            "DUT access requires a resolved scalar port type of width 1..=128",
        ));
    }
    if write && entry.direction() != ir::PortDirection::In {
        return Err(unsupported("cannot write a DUT output port"));
    }
    port.width = width;
    port.value_type = Some(ty);
    port.direction = Some(entry.direction());
    Ok(())
}

fn annotate_expr(expr: &mut Expr, opts: &EmitOpts) -> Result<(), EmitError> {
    let mut error = None;
    ir::visit::walk_expr_mut(expr, &mut |e| {
        if let Expr::Port(port) = e {
            if let Err(e) = annotate_port(port, opts, false) {
                error = Some(e);
            }
        }
    });
    error.map_or(Ok(()), Err)
}

/// Prepare a separate program: executable legacy IR in the caller is untouched.
/// Supported scope is scalar assignments, conditions, leaf diagnostics, and fixed waits.
pub fn prepare(program: &TbProgram, opts: &EmitOpts) -> Result<TbProgram, EmitError> {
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
    let mut result = program.clone();
    for function in &mut result.functions {
        for source in &mut function.assignment_sources {
            for port in source.ports.values_mut() {
                annotate_port(port, opts, false)?;
            }
        }
        for source in function
            .condition_sources
            .iter_mut()
            .chain(function.write_sources.iter_mut())
        {
            for port in source.ports.values_mut() {
                annotate_port(port, opts, false)?;
            }
        }
        for block in &mut function.blocks {
            for stmt in &mut block.stmts {
                match stmt {
                    Stmt::DutRead(_, port) => annotate_port(port, opts, false)?,
                    Stmt::DutWrite(port, _) => annotate_port(port, opts, true)?,
                    _ => {}
                }
                let mut error = None;
                ir::visit::visit_stmt_exprs_mut(stmt, &mut |e| {
                    if let Err(e) = annotate_expr(e, opts) {
                        error = Some(e);
                    }
                });
                if let Some(e) = error {
                    return Err(e);
                }
            }
            let mut error = None;
            ir::visit::visit_terminator_exprs_mut(&mut block.terminator, &mut |e| {
                if let Err(e) = annotate_expr(e, opts) {
                    error = Some(e);
                }
            });
            if let Some(e) = error {
                return Err(e);
            }
        }
    }
    let report = ir::passes::sv_integer_sizing::run(&result);
    for function in &mut result.functions {
        function.sv_assignments = Some(Vec::new());
        function.sv_conditions = Some(Vec::new());
        function.sv_writes = Some(Vec::new());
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
                let source_expr = ir::integer_source::lower_typed(
                    &source.expression,
                    &|name| source.bindings.get(name).copied(),
                    &|key| source.ports.get(key).cloned(),
                    &|expr| match expr {
                        Expr::Local(id) => function.locals.get(id.index()).map(|l| l.ty.clone()),
                        Expr::Port(port) => port.value_type.clone(),
                        _ => None,
                    },
                )
                .map_err(|error| unsupported(&error.to_string()))?;
                let expression = ir::integer_semantics::resolve(
                    &source_expr,
                    &|expr| match expr {
                        Expr::Local(id) => function
                            .locals
                            .get(id.index())
                            .map(|local| local.ty.clone()),
                        Expr::Port(port) => port.value_type.clone(),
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
        for (block_index, block) in function.blocks.iter().enumerate() {
            for (statement, stmt) in block.stmts.iter().enumerate() {
                if let Stmt::DutWrite(port, _) = stmt {
                    let sources: Vec<_> = function
                        .write_sources
                        .iter()
                        .filter(|s| {
                            s.block.index() == block_index && s.statement == Some(statement)
                        })
                        .collect();
                    let [source] = sources.as_slice() else {
                        return Err(unsupported(
                            "missing or ambiguous DUT write source provenance",
                        ));
                    };
                    let leaf = |e: &Expr| match e {
                        Expr::Local(id) => function.locals.get(id.index()).map(|l| l.ty.clone()),
                        Expr::Port(p) => p.value_type.clone(),
                        _ => None,
                    };
                    let expr = ir::integer_source::lower_typed(
                        &source.expression,
                        &|n| source.bindings.get(n).copied(),
                        &|p| source.ports.get(p).cloned(),
                        &leaf,
                    )
                    .map_err(|e| unsupported(&e.to_string()))?;
                    let expression =
                        ir::integer_semantics::resolve(&expr, &leaf, port.value_type.clone())
                            .map_err(|e| unsupported(&e.to_string()))?;
                    super::sv_integer::render(&expression, &|_| Ok("0ULL".into()))?;
                    function
                        .sv_writes
                        .as_mut()
                        .unwrap()
                        .push(ResolvedCondition {
                            block: ir::BlockId(block_index as u32),
                            statement: Some(statement),
                            expression,
                        });
                }
            }
        }
        for local in &function.locals {
            if !matches!(
                local.ty,
                IrType::Bool | IrType::UInt(Some(1..=128)) | IrType::SInt(Some(1..=128))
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
                    Stmt::Assign(..) | Stmt::DutRead(..) | Stmt::DutWrite(..) => {}
                    Stmt::AssertCheck { on_fail, .. } | Stmt::AssumeCheck { on_fail, .. } => {
                        if on_fail
                            .args
                            .iter()
                            .any(|arg| !matches!(arg.expr, Expr::Local(_) | Expr::Port(_)))
                        {
                            return Err(unsupported("assertion diagnostics support local or scalar DUT values only; compute expressions in a local first"));
                        }
                    }
                    Stmt::Log { .. } => {
                        ir::visit::try_visit_stmt_exprs(stmt, &mut |expr| {
                            if matches!(expr, Expr::Local(_) | Expr::Port(_)) {
                                Ok(())
                            } else {
                                Err(unsupported("logging supports local or scalar DUT values only; compute expressions in a local first"))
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
