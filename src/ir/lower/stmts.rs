//! Statement lowering — one IR form per AST construct (design doc
//! §"Statements within a run / check / transactor body").

use super::{not_implemented, FuncBuilder, LowerError, V1Status};
use crate::ast::{
    BuiltinTy, CallArg, Expr as AstExpr, ExprKind, Ident, Stmt as AstStmt, StmtKind, TypeArg,
    TypeExpr,
};
use crate::ir::{
    ComponentBase, ComponentFieldKind, EventChannelRef, Expr, FileLogLevel, FmtArg, FmtArgs,
    IrType, LogLevel, MethodHookTarget, Stmt, TbFunction, Terminator, TypedParam,
};

/// Resolve a strict (no-parentheses) method-hook path against the current
/// testbench. Returns `None` for a path v1's method-hook resolver rejects.
fn resolve_statement_method_hook_target(
    b: &super::FuncBuilder<'_>,
    h: &crate::ast::OnHandler,
) -> Result<Option<(MethodHookTarget, Vec<TypedParam>)>, LowerError> {
    let Some(raw) = super::strict_method_hook_path(&h.event) else {
        return Ok(None);
    };
    let explicit_tb = raw.len() >= 2
        && Some(raw[0].as_str()) == b.ctx.tb_field.as_deref()
        && (b.ctx.transactor_fields.contains_key(&raw[1])
            || b.ctx.component_fields.contains_key(&raw[1]));
    let segs = if explicit_tb { &raw[1..] } else { &raw };
    if segs.len() < 2 {
        return Ok(None);
    }
    if !explicit_tb && b.lookup(&segs[0]).is_some() {
        return Err(LowerError::Invalid(format!(
            "method-hook registration through local `{}` is not supported; the receiver must be test-owned",
            segs[0]
        )));
    }
    let receiver = &segs[..segs.len() - 1];
    let method = segs.last().expect("hook path has method").clone();
    if let [field] = receiver {
        let Some(xid) = b.ctx.transactor_fields.get(field).copied() else {
            // A component field with the same one-segment receiver is
            // handled below.
            if !b.ctx.component_fields.contains_key(field) {
                return Ok(None);
            }
            return resolve_component_hook_target(b, receiver, method);
        };
        let x = &b.ctx.transactors[xid.index()];
        let Some(m) = x.methods.iter().find(|m| m.name == method && m.hookable) else {
            return Ok(None);
        };
        if m.active_only && b.ctx.passive_transactor_fields.contains(field) {
            return Ok(None);
        }
        let params = m
            .param_names
            .iter()
            .cloned()
            .zip(m.param_tys.iter().cloned())
            .map(|(name, ty)| TypedParam { name, ty })
            .collect();
        return Ok(Some((
            MethodHookTarget::Transactor {
                field: field.clone(),
                transactor: xid,
                method,
            },
            params,
        )));
    }
    resolve_component_hook_target(b, receiver, method)
}

/// Mirror v1's declaration choice for `let x = RHS`: top-level calls and
/// wrapping expressions use `auto`, including through parentheses. Every
/// other untyped integer-shaped RHS is stored in `int64_t`.
fn v1_untyped_let_uses_auto(e: &AstExpr) -> bool {
    match &*e.kind {
        ExprKind::Call { .. } => true,
        ExprKind::Binary { op, .. } => matches!(
            op,
            crate::ast::BinaryOp::AddWrap
                | crate::ast::BinaryOp::SubWrap
                | crate::ast::BinaryOp::MulWrap
        ),
        ExprKind::Paren(inner) => v1_untyped_let_uses_auto(inner),
        _ => false,
    }
}

fn resolve_component_hook_target(
    b: &super::FuncBuilder<'_>,
    receiver: &[String],
    method: String,
) -> Result<Option<(MethodHookTarget, Vec<TypedParam>)>, LowerError> {
    let Some((head, tail)) = receiver.split_first() else {
        return Ok(None);
    };
    let Some(&head_cid) = b.ctx.component_fields.get(head) else {
        return Ok(None);
    };
    let cid = b.resolve_component_recv(head_cid, tail)?;
    let comp = &b.ctx.components[cid.index()];
    let Some(m) = comp.methods.iter().find(|m| m.name == method && m.hookable) else {
        return Ok(None);
    };
    b.require_component_activation(
        head,
        head_cid,
        b.binding_mode(head),
        tail,
        m.activation,
        "method hook",
        &method,
    )?;
    let params = m
        .param_names
        .iter()
        .cloned()
        .zip(m.param_tys.iter().cloned())
        .map(|(name, ty)| TypedParam { name, ty })
        .collect();
    Ok(Some((
        MethodHookTarget::Component {
            base: ComponentBase::Path(receiver.to_vec()),
            component: cid,
            method,
        },
        params,
    )))
}

/// A literal spelling whose value can never be a live periodic cadence.
/// Parentheses do not change the classification; any unary-minus integer
/// literal is non-positive, including `-0`.
fn period_literal_value(e: &AstExpr) -> Option<u64> {
    match &*e.kind {
        ExprKind::Int(s) => super::exprs::parse_int_literal_expr(e)
            .or_else(|| super::exprs::parse_sized_int_literal(s)),
        ExprKind::Paren(inner) => period_literal_value(inner),
        _ => None,
    }
}

fn is_non_positive_period_literal(e: &AstExpr) -> bool {
    match &*e.kind {
        ExprKind::Int(_) => matches!(period_literal_value(e), Some(0)),
        ExprKind::Paren(inner) => is_non_positive_period_literal(inner),
        ExprKind::Unary {
            op: crate::ast::UnaryOp::Neg,
            expr,
        } => period_literal_value(expr).is_some(),
        _ => false,
    }
}

/// Name resolution scope for the randomize-site signedness walk.
#[derive(Clone)]
struct ConstraintScope<'a> {
    record_id: crate::ir::RecordId,
    /// The randomize target's name (`""` for record-level `keep`s).
    target_name: &'a str,
    /// `foreach` variables in scope, with their element type.
    bound: Vec<(String, Option<IrType>)>,
    /// Whether visible locals resolve (a `with` body), or only the record.
    locals: bool,
}

impl FuncBuilder<'_> {
    pub(crate) fn source_bindings(
        &self,
        expression: &AstExpr,
    ) -> std::collections::BTreeMap<String, crate::ir::LocalId> {
        // Only the scalar syntax accepted by the sizing adapter needs name
        // bindings. Unsupported syntax remains unresolved, not guessed. Walk
        // the expression rather than copying an ever-growing local scope.
        fn names(e: &crate::ast::Expr, out: &mut Vec<String>) {
            match &*e.kind {
                ExprKind::Ident(id) => out.push(id.name.clone()),
                ExprKind::Paren(e)
                | ExprKind::Unary { expr: e, .. }
                | ExprKind::Cast { expr: e, .. } => names(e, out),
                ExprKind::Binary { lhs, rhs, .. } => {
                    names(lhs, out);
                    names(rhs, out);
                }
                ExprKind::Ternary {
                    cond,
                    then_branch,
                    else_branch,
                } => {
                    names(cond, out);
                    names(then_branch, out);
                    names(else_branch, out);
                }
                ExprKind::Call { callee, args } => {
                    names(callee, out);
                    for arg in args { if let crate::ast::CallArg::Expr(e) = arg { names(e, out); } }
                }
                ExprKind::Field { target, .. } => names(target, out),
                ExprKind::Index { target, index } => { names(target,out); names(index,out); }
                _ => {}
            }
        }
        let mut referenced = Vec::new();
        names(expression, &mut referenced);
        referenced
            .into_iter()
            .filter_map(|name| self.lookup(&name).map(|id| (name, id)))
            .collect()
    }

    pub(crate) fn source_ports(&self, expression: &AstExpr) -> std::collections::BTreeMap<String, crate::ir::PortRef> {
        fn walk(b: &FuncBuilder<'_>, e: &AstExpr, out: &mut std::collections::BTreeMap<String, crate::ir::PortRef>) {
            if let ExprKind::Index { target, index } = e.kind.as_ref() {
                if let Ok(Some(mut port)) = b.as_port_ref(target) {
                    if let Some(key) = crate::ir::integer_source::port_key(target) {
                        port.lane = Some(crate::ir::LaneIndex::Const(0));
                        out.insert(format!("{key}[]"), port);
                    }
                    walk(b, index, out);
                    return;
                }
            }
            if let Ok(Some(port)) = b.as_port_ref(e) {
                if let Some(key) = crate::ir::integer_source::port_key(e) { out.insert(key, port); }
                return;
            }
            match e.kind.as_ref() {
                ExprKind::Paren(e) | ExprKind::Unary { expr:e, .. } | ExprKind::Cast { expr:e, .. } => walk(b,e,out),
                ExprKind::Binary { lhs,rhs,.. } => { walk(b,lhs,out); walk(b,rhs,out); }
                ExprKind::Ternary { cond,then_branch,else_branch } => { walk(b,cond,out); walk(b,then_branch,out); walk(b,else_branch,out); }
                ExprKind::Call { callee,args } => {
                    if let ExprKind::Field { target,.. } = callee.kind.as_ref() { walk(b,target,out); }
                    for arg in args { if let crate::ast::CallArg::Expr(e) = arg { walk(b,e,out); } }
                }
                _ => {}
            }
        }
        let mut out = std::collections::BTreeMap::new();
        walk(self, expression, &mut out);
        out
    }

    pub(crate) fn lower_stmt(&mut self, s: &AstStmt) -> Result<(), LowerError> {
        // Capture source names before lowering introduces temporaries or a
        // declaration shadows an existing name. lookup enforces inline fences.
        let source = match &s.kind {
            StmtKind::Let(l) => Some((
                l.value.clone(),
                Some(l.name.name.clone()),
                None,
                Some(l.ty.is_some()),
            )),
            StmtKind::Assign { target, value } => match &*target.kind {
                ExprKind::Ident(name) => self
                    .lookup(&name.name)
                    .map(|id| (Some(value.clone()), None, Some(id), None)),
                _ => None,
            },
            StmtKind::Return(Some(value)) if self.inline_frames.is_empty() => self
                .helper_ret
                .map(|id| (Some(value.clone()), None, Some(id), None)),
            _ => None,
        };
        let write_source = match &s.kind {
            StmtKind::Assign { target, value } if self.as_port_ref(target)?.is_some()
                || matches!(target.kind.as_ref(), ExprKind::Index { target, .. } if self.as_port_ref(target)?.is_some()) =>
                Some((value.clone(), self.source_bindings(value), self.source_ports(value))),
            _ => None,
        };
        let ports = source.as_ref().and_then(|(e,..)| e.as_ref()).map(|e| self.source_ports(e)).unwrap_or_default();
        let bindings = source.as_ref().map(|(expression, ..)| {
            expression
                .as_ref()
                .map(|e| self.source_bindings(e))
                .unwrap_or_default()
        });
        let old_lengths: Vec<_> = if source.is_some() || write_source.is_some() {
            self.blocks.iter().map(|b| b.stmts.len()).collect()
        } else {
            Vec::new()
        };
        let result = self.lower_stmt_inner(s);
        if result.is_ok() {
            if let Some((expression, declared_name, existing, declaration)) = source {
                let destination = declared_name
                    .as_deref()
                    .and_then(|name| self.lookup(name))
                    .or(existing);
                if let Some(destination) = destination {
                    let mut sites = Vec::new();
                    for (block, body) in self.blocks.iter().enumerate() {
                        for (statement, stmt) in body
                            .stmts
                            .iter()
                            .enumerate()
                            .skip(old_lengths.get(block).copied().unwrap_or(0))
                        {
                            if matches!(stmt, Stmt::Assign(id, _) | Stmt::DutRead(id, _) if *id == destination) {
                                sites.push((block, statement));
                            }
                        }
                    }
                    // Multiple stores can arise from expanded constructs; do
                    // not guess which one corresponds to the source expression.
                    if let [(block, statement)] = sites.as_slice() {
                        self.assignment_sources.push(crate::ir::AssignmentSource {
                            source_id: self.current_source_id,
                            ports,
                            block: crate::ir::BlockId(*block as u32),
                            statement: *statement,
                            destination,
                            expression,
                            bindings: bindings.unwrap_or_default(),
                            declaration,
                        });
                    }
                }
            }
        }
        if result.is_ok() {
            if let Some((expression, bindings, ports)) = write_source {
                let mut sites = Vec::new();
                for (block, body) in self.blocks.iter().enumerate() {
                    for (statement, stmt) in body.stmts.iter().enumerate().skip(old_lengths.get(block).copied().unwrap_or(0)) {
                        if matches!(stmt, Stmt::DutWrite(..)) { sites.push((block,statement)); }
                    }
                }
                if let [(block,statement)] = sites.as_slice() {
                    self.write_sources.push(crate::ir::ConditionSource {
                        source_id: self.current_source_id,
                        block: crate::ir::BlockId(*block as u32), statement:Some(*statement), expression, bindings, ports,
                    });
                }
            }
        }
        if result.is_err() {
            self.record_error_span(s.span);
        }
        result
    }

    fn lower_stmt_inner(&mut self, s: &AstStmt) -> Result<(), LowerError> {
        self.ensure_open_block();
        match &s.kind {
            StmtKind::Let(l) => self.lower_let(l),
            StmtKind::Assign { target, value } | StmtKind::Send { target, value } => {
                self.lower_assign(target, value)
            }
            StmtKind::For(f) => self.lower_for(f),
            StmtKind::Repeat(r) => self.lower_repeat(r),
            StmtKind::Loop(b) => self.lower_loop(b),
            StmtKind::While { cond, body, .. } => self.lower_while(cond, body),
            StmtKind::Break { .. } => {
                // Loops opened in a caller are off-limits to an inlined
                // helper body — same floor rule as name lookup.
                let floor = self.inline_frames.last().map_or(0, |f| f.loop_floor);
                let Some(frame) = self.loop_stack.get(floor..).and_then(|s| s.last()) else {
                    return Err(LowerError::Invalid("`break` outside a loop".to_string()));
                };
                self.terminate(Terminator::Jump(frame.break_to));
                Ok(())
            }
            StmtKind::Continue { .. } => {
                let floor = self.inline_frames.last().map_or(0, |f| f.loop_floor);
                let Some(frame) = self.loop_stack.get(floor..).and_then(|s| s.last()) else {
                    return Err(LowerError::Invalid("`continue` outside a loop".to_string()));
                };
                self.terminate(Terminator::Jump(frame.continue_to));
                Ok(())
            }
            StmtKind::If(i) => self.lower_if(i),
            StmtKind::Wait {
                duration, clock, ..
            } => {
                // Wall-clock wait (`wait 80ns`): resolved to
                // picoseconds at lowering, suspended via the inline
                // `eval_clocks_until(now_ps + N)` form. Only
                // test-scoped bodies may use it because emitted helpers
                // must capture the surrounding scheduler runtime.
                let bare_duration = super::exprs::unparen_expr(duration);
                if let ExprKind::Time(s) = &*bare_duration.kind {
                    if clock.is_some() {
                        return Err(LowerError::Invalid(
                            "`wait <time> on <clock>` is invalid: clock-qualified waits take a cycle count"
                                .to_string(),
                        ));
                    }
                    if !self.ctx.allow_scheduler_time_waits {
                        return Err(LowerError::Invalid(
                            "internal error: a scheduler-time wait reached a non-runtime lowering context"
                                .to_string(),
                        ));
                    }
                    let ps = super::time_literal_to_ps(s).map_err(LowerError::Invalid)?;
                    let next = self.new_block();
                    self.terminate(Terminator::WaitTimePs(ps, next));
                    self.start_block(next);
                    return Ok(());
                }
                // `wait N cycles [on <clock>]`. The clock qualifier
                // resolves against the test's declared clocks HERE —
                // v1 deferred the unknown-clock error to emission; the
                // IR pipeline rejects it at lowering with the same
                // message shape plus the declared-clock list.
                self.lower_wait_cycles(duration, clock.as_ref())
            }
            StmtKind::Return(None) => {
                if self.lower_helper_return(None)? {
                    return Ok(());
                }
                self.terminate(Terminator::Return);
                Ok(())
            }
            StmtKind::Return(Some(e)) => {
                if self.lower_helper_return(Some(e))? {
                    return Ok(());
                }
                // v1 emits a bare `return <expr>;` inside the run
                // coroutine, which a C++20 coroutine cannot do (only
                // `co_return`), so the generated TB does not compile.
                Err(not_implemented(
                    "`return <expr>`",
                    "run/check bodies do not return a value",
                    V1Status::EmitsUncompilable,
                ))
            }
            StmtKind::Assert(v) => self.lower_assert(v),
            StmtKind::Fail { msg, .. } => {
                // Unconditional failure — design doc: `fail` is a
                // synonym for the failing arm of an assert at this
                // layer, so lower as an AssertCheck with a false
                // condition (identical runtime-observable behavior).
                let on_fail = self.lower_fail_msg(msg)?;
                self.push(Stmt::AssertCheck {
                    cond: Expr::Literal {
                        value: 0,
                        ty: IrType::Bool,
                    },
                    on_fail,
                });
                Ok(())
            }
            StmtKind::Log { args, .. } => self.lower_log(args, None),
            StmtKind::LogF { args, .. } => {
                let path = args.iter().find_map(|a| match a {
                    CallArg::Expr(e) => match &*e.kind {
                        ExprKind::String(s) => Some(s.clone()),
                        _ => None,
                    },
                    _ => None,
                });
                let Some(path) = path else {
                    return Err(LowerError::Invalid(
                        "`logf` requires a string file path as its first argument".to_string(),
                    ));
                };
                self.lower_log(args, Some(path))
            }
            StmtKind::WaitUntil {
                mode,
                conditions,
                timeout,
                ..
            } => self.lower_wait_until(*mode, conditions, timeout.as_ref()),
            // `after N cycles ... end after` — suspend N cycles, then run
            // the body (§7.4 suspend primitive). Mirrors v1: the cycle wait
            // uses the exact same coroutine/sync split as a clockless
            // `wait N cycles`, after which the body statements execute. The
            // duration is a cycle count (no wall-clock `Time` form here —
            // v1's `after` emit never special-cased a time literal).
            StmtKind::After { duration, body, .. } => {
                self.lower_wait_cycles(duration, None)?;
                self.push_scope();
                let result = self.lower_block_stmts(body);
                self.pop_scope();
                result
            }
            // ── Explicit unsupported stubs (MVP) ────────────────────
            StmtKind::Randomize {
                blocking,
                target,
                with_body,
            } => self.lower_randomize(*blocking, target, with_body),
            // `join_all` drains the RHS-fork TLM barrier (`let x = fork
            // bus.m(...)`); the block-form `fork ... and ... join`
            // statement is out of subset.
            StmtKind::JoinAll { .. } => self.lower_tlm_join_all(),
            // The block form (`fork branch … end branch … join_all`) has
            // no emitter in either backend — v1 hits its
            // "statement not supported in v0 cpp_tb" fallback. Only the
            // RHS-fork TLM form is implemented, and only in TB-IR.
            StmtKind::Fork(_) => Err(not_implemented(
                "block-form `fork ... branch ... join_all`",
                "only the RHS-fork TLM form (`let x = fork bus.m(...)` + `join_all`) is \
                 lowered, and only by the TB-IR backend",
                V1Status::Rejects,
            )),
            // The PSS-style activity-composition operators (spec §17.1).
            // Parsed, but no backend emits them — v1 hits its
            // "statement not supported in v0 cpp_tb" fallback for each.
            StmtKind::Parallel(_) => Err(not_implemented(
                "`parallel`",
                "the activity-composition operators (spec §17.1) are parsed but not \
                 lowered by any backend",
                V1Status::Rejects,
            )),
            StmtKind::Schedule(_) => Err(not_implemented(
                "`schedule`",
                "the activity-composition operators (spec §17.1) are parsed but not \
                 lowered by any backend",
                V1Status::Rejects,
            )),
            StmtKind::Select(_) => Err(not_implemented(
                "`select`",
                "the activity-composition operators (spec §17.1) are parsed but not \
                 lowered by any backend",
                V1Status::Rejects,
            )),
            StmtKind::On(h) => self.lower_on_handler(h),
            StmtKind::Emit { name, args, .. } => self.lower_emit(name, args),
            StmtKind::Yield(e) => self.lower_yield(e),
            // Aspect activation (spec §3.6). Parsed, but no backend
            // applies an aspect — v1 hits its "statement not supported in
            // v0 cpp_tb" fallback, so a `package`'s `extend` blocks are
            // inert under both backends.
            StmtKind::Apply(_) => Err(not_implemented(
                "`apply`",
                "aspect activation (spec §3.6) is parsed but not lowered by any backend, \
                 so a `package`'s `extend` blocks never take effect",
                V1Status::Rejects,
            )),
            StmtKind::Release(e) => self.lower_release(e),
            StmtKind::Assume(v) => self.lower_assume(v),
            StmtKind::Cover(v) => self.lower_cover(v),
            StmtKind::Expr(e) => {
                // Statement-position `fork bus.m(...)` — issue the request
                // now and discard the response at the next `join_all`.
                if self.try_lower_tlm_fork(e, super::bus::BusCallDest::Discard)? {
                    return Ok(());
                }
                // Statement-position bus calls: `mem.poke(a, d)` (call
                // edge, result-less or discarded) and bare
                // `axil.w.send(...)` / `axil.r.recv()` handshakes.
                if self.try_lower_bus_call(e, super::bus::BusCallDest::Discard)? {
                    return Ok(());
                }
                // `bitbash(regs)` — RAL walk-all over the regblock's RW
                // registers (write/read both patterns + compare).
                if self.try_lower_bitbash(e)? {
                    return Ok(());
                }
                // TBIR-native regblock mirror reset. This must precede
                // generic method-call dispatch, which otherwise treats
                // `regs.reset_all()` as an unknown component method.
                if self.try_lower_regblock_reset_all(e)? {
                    return Ok(());
                }
                // `regs.record_write(addr, data)` — passive mirror update
                // of an observed bus write (no bus, no callback).
                if self.try_lower_record_write(e)? {
                    return Ok(());
                }
                // #619 M4a: a reserved `__harc_tb_lifecycle_<phase>()`
                // marker call (emitted by the lifecycle-SHARING desugar
                // under `HARC_TBIR_NATIVE_LIFECYCLE`). It lowers to a
                // `Terminator::TbLifecycleCall` call edge to the once-
                // lowered `TestbenchLifecycle` function for this phase —
                // NOT a CFG-inline (that is the no-ownership pattern this
                // replaces). The emitter re-inlines the callee body at the
                // call site. Intercepted BEFORE the generic call handlers.
                if let ExprKind::Call { callee, args } = &*e.kind {
                    if let ExprKind::Ident(id) = &*callee.kind {
                        if let Some(phase) =
                            crate::codegen::source_transform::tb_lifecycle_marker_phase(&id.name)
                        {
                            if !args.is_empty() {
                                return Err(LowerError::Invalid(format!(
                                    "internal: lifecycle marker `{}` takes no arguments",
                                    id.name
                                )));
                            }
                            let function =
                                *self.ctx.tb_lifecycle_fns.get(&phase).ok_or_else(|| {
                                    LowerError::Invalid(format!(
                                        "internal: no lowered TestbenchLifecycle function for \
                                         marker `{}`",
                                        id.name
                                    ))
                                })?;
                            let cont = self.new_block();
                            self.terminate(Terminator::TbLifecycleCall {
                                function,
                                succ: cont,
                            });
                            self.start_block(cont);
                            return Ok(());
                        }
                    }
                }
                // Testbench helper method call (`_tb.reset()`), CFG-
                // inlined like an impure helper; statement position
                // discards the (usually void) result.
                if let ExprKind::Call { callee, args } = &*e.kind {
                    if let Some(m) = self.tb_method_call_name(callee) {
                        self.lower_tb_method_call(&m, args)?;
                        return Ok(());
                    }
                }
                // `front()` is a value query, but discarding it must still
                // execute the empty-queue guard. Route every queue owner
                // through the expression seam and materialize the result;
                // size/empty remain harmless no-ops in their owner-specific
                // branches below.
                if let ExprKind::Call { callee, args } = &*e.kind {
                    if matches!(
                        &*callee.kind,
                        ExprKind::Field { name, .. } if name.name == "front"
                    ) {
                        if let Some(value) = self.lower_queue_value_call(callee, args)? {
                            self.materialize_ordered_value(value);
                            return Ok(());
                        }
                    }
                }
                // Testbench-owned queue mutation: `_tb.pending.push(x)`.
                // `.pop()` must bind its result in a `let`, matching every
                // other typed queue owner.
                if let ExprKind::Call { callee, args } = &*e.kind {
                    if let Some((field, method)) = self.as_tb_queue_call(callee) {
                        if method == "push" {
                            let [CallArg::Expr(arg)] = args.as_slice() else {
                                return Err(LowerError::Invalid(format!(
                                    "testbench queue `{field}.push` takes exactly one positional argument"
                                )));
                            };
                            let value = self.lower_expr_no_ports(arg)?;
                            let elem = self.tb_queue_elem(&field)?;
                            self.check_queue_push(
                                &value,
                                &elem,
                                &format!("testbench queue `{field}`"),
                            )?;
                            self.push(Stmt::TbQueuePush { field, value });
                            return Ok(());
                        }
                        if method == "pop" {
                            queue_pop_takes_no_arguments(
                                &format!("testbench queue `{field}`"),
                                args,
                            )?;
                            let elem = self.tb_queue_elem(&field)?;
                            let dest = self.discard_slot(elem);
                            self.push(Stmt::TbQueuePop { field, dest });
                            return Ok(());
                        }
                        if discard_queue_query_statement(
                            &format!("testbench queue `{field}`"),
                            &method,
                            args,
                        )? {
                            return Ok(());
                        }
                        return Err(queue_method_in_statement_position(&format!(
                            "testbench queue method `{field}.{method}(...)`"
                        )));
                    }
                }
                // `cov.report()` (post-desugar `_tb.cov.report()`) on a
                // covergroup-typed testbench field → CovReport.
                if let ExprKind::Call { callee, args } = &*e.kind {
                    if let ExprKind::Field { target, name } = &*callee.kind {
                        if name.name == "report" && args.is_empty() {
                            if let Some((field, rest)) = self.as_cov_field_path(target) {
                                if rest.is_empty() {
                                    let covgroup = self.ctx.cov_fields[&field];
                                    self.push(Stmt::CovReport(crate::ir::CovgroupInstance {
                                        tb_field: field,
                                        covgroup,
                                    }));
                                    return Ok(());
                                }
                            }
                        }
                    }
                }
                // Statement-position scoreboard queue op:
                // `sb.expected.push(x)` / `sb.expected.pop()`. A bare pop
                // discards its value into an unread temp — the mutation is
                // the point of writing it that way.
                if let ExprKind::Call { callee, args } = &*e.kind {
                    if let Some((sb, field, queue, method, nested_path)) =
                        self.as_scoreboard_queue_call(callee)
                    {
                        if method == "push" {
                            // Validate `queue` is a declared queue field
                            // (a scalar/unknown field would mis-lower to
                            // `_tb.<sb>.<scalar>.push(...)` — invalid C++).
                            self.scoreboard_queue_field(sb, &queue)?;
                            let [CallArg::Expr(arg)] = args.as_slice() else {
                                return Err(LowerError::Invalid(format!(
                                    "scoreboard `{field}.{queue}.push` takes exactly one \
                                     positional argument"
                                )));
                            };
                            let value = self.lower_expr_no_ports(arg)?;
                            let elem = self.scoreboard_queue_elem(sb, &queue)?;
                            self.check_queue_push(
                                &value,
                                &elem,
                                &format!("scoreboard queue `{queue}`"),
                            )?;
                            self.push(Stmt::ScoreboardOp {
                                sb,
                                field,
                                op: crate::ir::ScoreboardOp::QueuePush { queue, value },
                                nested_path,
                            });
                            return Ok(());
                        }
                        if method == "pop" {
                            queue_pop_takes_no_arguments(
                                &format!("scoreboard queue `{field}.{queue}`"),
                                args,
                            )?;
                            let elem = self.scoreboard_queue_elem(sb, &queue)?;
                            let dest = self.discard_slot(elem);
                            self.push(Stmt::ScoreboardOp {
                                sb,
                                field,
                                op: crate::ir::ScoreboardOp::QueuePop { queue, dest },
                                nested_path,
                            });
                            return Ok(());
                        }
                        if discard_queue_query_statement(
                            &format!("scoreboard queue `{field}.{queue}`"),
                            &method,
                            args,
                        )? {
                            return Ok(());
                        }
                        return Err(queue_method_in_statement_position(&format!(
                            "scoreboard queue method `{field}.{queue}.{method}(...)`"
                        )));
                    }
                }
                // Statement-position component-queue op:
                // `errors.push(e)` (self) / `checker.sb.errors.push(e)`
                // (path), and the discarding `errors.pop()`, mirroring the
                // scoreboard form.
                if let ExprKind::Call { callee, args } = &*e.kind {
                    if let Some((base, queue, method)) = self.as_component_queue_call(callee)? {
                        if method == "push" {
                            let [CallArg::Expr(arg)] = args.as_slice() else {
                                return Err(LowerError::Invalid(format!(
                                    "component `{queue}.push` takes exactly one positional argument"
                                )));
                            };
                            let value = self.lower_expr_no_ports(arg)?;
                            let elem = self.component_queue_elem(&base, &queue)?;
                            self.check_queue_push(
                                &value,
                                &elem,
                                &format!("component queue `{queue}`"),
                            )?;
                            self.push(Stmt::ComponentQueuePush { base, queue, value });
                            return Ok(());
                        }
                        if method == "pop" {
                            queue_pop_takes_no_arguments(
                                &format!("component queue `{queue}`"),
                                args,
                            )?;
                            let elem = self.component_queue_elem(&base, &queue)?;
                            let dest = self.discard_slot(elem);
                            self.push(Stmt::ComponentQueuePop { base, queue, dest });
                            return Ok(());
                        }
                        if discard_queue_query_statement(
                            &format!("component queue `{queue}`"),
                            &method,
                            args,
                        )? {
                            return Ok(());
                        }
                        return Err(queue_method_in_statement_position(&format!(
                            "component queue method `{queue}.{method}(...)`"
                        )));
                    }
                }
                // Statement-position bound-to target-responder queue
                // state-field op: `pending.push(x)` / `pending.pop()`
                // (bare field name), mirroring the component form.
                if let ExprKind::Call { callee, args } = &*e.kind {
                    if let ExprKind::Field { target, .. } = &*callee.kind {
                        self.reject_inactive_target_state_root(target)?;
                    }
                    if let Some((field, method)) = self.as_state_queue_call(callee) {
                        if method == "push" {
                            let [CallArg::Expr(arg)] = args.as_slice() else {
                                return Err(LowerError::Invalid(format!(
                                    "target-state `{field}.push` takes exactly one positional \
                                     argument"
                                )));
                            };
                            let value = self.lower_expr_no_ports(arg)?;
                            // The FIFTH queue lane. Same rule as the
                            // scoreboard/component/testbench pushes; it
                            // reads its element from `target_state_fields`
                            // rather than a queue table.
                            if let Some(crate::ir::StateFieldKind::Queue { elem }) =
                                self.target_state_fields.get(&field).cloned()
                            {
                                self.check_queue_push(
                                    &value,
                                    &elem,
                                    &format!("target-state queue `{field}`"),
                                )?;
                            }
                            self.push(Stmt::TransactorStateQueuePush {
                                instance: String::new(),
                                field,
                                value,
                            });
                            return Ok(());
                        }
                        if method == "pop" {
                            queue_pop_takes_no_arguments(
                                &format!("target-state queue `{field}`"),
                                args,
                            )?;
                            let crate::ir::StateFieldKind::Queue { elem } =
                                self.target_state_fields[&field].clone()
                            else {
                                unreachable!("as_state_queue_call gated on the Queue kind");
                            };
                            let dest = self.discard_slot(elem);
                            self.push(Stmt::TransactorStateQueuePop {
                                instance: String::new(),
                                field,
                                dest,
                            });
                            return Ok(());
                        }
                        if discard_queue_query_statement(
                            &format!("target-state queue `{field}`"),
                            &method,
                            args,
                        )? {
                            return Ok(());
                        }
                        return Err(queue_method_in_statement_position(&format!(
                            "target-state queue method `{field}.{method}(...)`"
                        )));
                    }
                }
                // Statement-position TEST-SCOPE target-responder queue
                // state op: `target.pending.push(x)` /
                // `target.pending.pop()` (fully resolved instance).
                if let ExprKind::Call { callee, args } = &*e.kind {
                    if let ExprKind::Field { target, name } = &*callee.kind {
                        if let Some((instance, field, kind)) = self.as_transactor_state_any(target)
                        {
                            if matches!(kind, crate::ir::StateFieldKind::Queue { .. }) {
                                let method = name.name.clone();
                                if method == "push" {
                                    let [CallArg::Expr(arg)] = args.as_slice() else {
                                        return Err(LowerError::Invalid(format!(
                                            "target-state `{instance}.{field}.push` takes exactly \
                                             one positional argument"
                                        )));
                                    };
                                    let value = self.lower_expr_no_ports(arg)?;
                                    // The SIXTH lane — the test-scope
                                    // spelling of the same push. `kind`
                                    // is already the queue's, from the
                                    // `matches!` this branch gated on.
                                    if let crate::ir::StateFieldKind::Queue { elem } = &kind {
                                        self.check_queue_push(
                                            &value,
                                            elem,
                                            &format!("target-state queue `{instance}.{field}`"),
                                        )?;
                                    }
                                    self.push(Stmt::TransactorStateQueuePush {
                                        instance,
                                        field,
                                        value,
                                    });
                                    return Ok(());
                                }
                                if method == "pop" {
                                    queue_pop_takes_no_arguments(
                                        &format!("target-state queue `{instance}.{field}`"),
                                        args,
                                    )?;
                                    let crate::ir::StateFieldKind::Queue { elem } = kind else {
                                        unreachable!("the enclosing `matches!` gated on Queue");
                                    };
                                    let dest = self.discard_slot(elem);
                                    self.push(Stmt::TransactorStateQueuePop {
                                        instance,
                                        field,
                                        dest,
                                    });
                                    return Ok(());
                                }
                                if discard_queue_query_statement(
                                    &format!("target-state queue `{instance}.{field}`"),
                                    &method,
                                    args,
                                )? {
                                    return Ok(());
                                }
                                return Err(queue_method_in_statement_position(&format!(
                                    "target-state queue method \
                                         `{instance}.{field}.{method}(...)`"
                                )));
                            }
                        }
                    }
                }
                // Statement-position component method call:
                // `env.source.publish(3)` — call for effect, result (if
                // any) discarded.
                if let ExprKind::Call { callee, args } = &*e.kind {
                    if let Some((base, component, method)) =
                        self.as_component_method_call(callee)?
                    {
                        let schema = self.ctx.components[component.index()]
                            .method(&method)
                            .cloned();
                        let owner =
                            format!("`{}.{method}`", self.ctx.components[component.index()].name);
                        let declared = schema.as_ref().map(|m| {
                            (
                                m.param_names.as_slice(),
                                m.param_tys.as_slice(),
                                owner.as_str(),
                            )
                        });
                        let lowered = self.lower_component_call_args(args, declared)?;
                        self.check_component_call_args(component, &method, &lowered, args)?;
                        self.push(Stmt::ComponentCall {
                            base,
                            component,
                            method,
                            function: schema
                                .as_ref()
                                .expect("component-call resolution guarantees a declared method")
                                .function,
                            args: lowered,
                            dest: None,
                        });
                        return Ok(());
                    }
                    // Component predicates are pure boolean values. Preserve
                    // statement-position evaluation (including the threshold)
                    // by assigning the value to an unread boolean temporary.
                    if let Some(predicate) = self.as_component_builtin_predicate(callee, args)? {
                        let discard = self.fresh_temp();
                        self.set_local_type(discard, crate::ir::IrType::Bool);
                        self.push(Stmt::Assign(discard, predicate));
                        return Ok(());
                    }
                }
                // A direct transactor heartbeat predicate is a pure value,
                // not a method edge. In statement position v1 still
                // evaluates its threshold expression and discards the
                // boolean, so retain it in an unread temp rather than
                // dropping the statement or routing it through
                // `Stmt::TransactorCall`.
                if let ExprKind::Call { callee, args } = &*e.kind {
                    if let Some(idle) = self.as_transactor_idle(callee, args)? {
                        let discard = self.fresh_temp();
                        self.set_local_type(discard, crate::ir::IrType::Bool);
                        self.push(Stmt::Assign(discard, idle));
                        return Ok(());
                    }
                }
                // Statement-position transactor method call:
                // `xact.write1(2, 17, true)` — call for effect, result
                // (if any) discarded, mirroring v1.
                if let ExprKind::Call { callee, args } = &*e.kind {
                    if let Some(call) = self.lower_transactor_call(callee, args, false)? {
                        self.push(Stmt::TransactorCall { dest: None, call });
                        return Ok(());
                    }
                }
                // Dynamic record-list queries are pure values, but a
                // statement-position call still evaluates any index
                // expressions in its receiver. Try this only after all
                // real component/transactor method namespaces, so a user
                // method named `size`, `len`, or `empty` keeps winning.
                if let ExprKind::Call { callee, args } = &*e.kind {
                    if args.is_empty()
                        && matches!(
                            &*callee.kind,
                            ExprKind::Field { name, .. }
                                if matches!(name.name.as_str(), "len" | "size" | "empty")
                        )
                    {
                        let query = self.lower_expr_no_ports(e)?;
                        let query = self.hoist_transactor_calls(query);
                        if let crate::ir::Expr::DynamicListQuery { query: kind, .. } = &query {
                            let discard = self.fresh_temp();
                            self.set_local_type(
                                discard,
                                match kind {
                                    crate::ir::DynamicListQuery::Size => {
                                        crate::ir::IrType::UInt(None)
                                    }
                                    crate::ir::DynamicListQuery::Empty => crate::ir::IrType::Bool,
                                },
                            );
                            self.push(Stmt::Assign(discard, query));
                            return Ok(());
                        }
                    }
                }
                let what = match &*e.kind {
                    ExprKind::Call { callee, args } => match &*callee.kind {
                        ExprKind::Ident(id) => {
                            if self.in_testbench_method_scope()
                                && self.ctx.tb_methods.contains_key(&id.name)
                            {
                                self.lower_tb_method_call(&id.name, args)?;
                                return Ok(());
                            }
                            if let Some(call) =
                                self.lower_transactor_self_call(&id.name, args, false)?
                            {
                                self.push(Stmt::TransactorSelfCall { dest: None, call });
                                return Ok(());
                            }
                            if self.helpers.contains(&id.name) {
                                // Statement-position helper call: lower
                                // for effect, discard the value. Impure
                                // helpers inline to an `Expr::Local`
                                // (already evaluated); pure calls keep
                                // the `Expr::Call` in a discard temp so
                                // the C++ call survives, mirroring v1.
                                let void_pure = self
                                    .helpers
                                    .get(&id.name)
                                    .is_some_and(|entry| entry.pure && entry.decl.return_ty.is_none());
                                let val = self.lower_helper_call(&id.name, args)?;
                                if void_pure {
                                    self.push(Stmt::HelperCall { call: val });
                                    return Ok(());
                                }
                                if !matches!(val, crate::ir::Expr::Local(_)) {
                                    let val = self.hoist_ports(val);
                                    let t = self.fresh_temp();
                                    self.push(Stmt::Assign(t, val));
                                }
                                return Ok(());
                            }
                            // A bare unresolved call is not a TB-IR-only gap:
                            // v1 passes the name straight through to C++,
                            // where an omitted cross-file helper or an illegal
                            // attempt to capture a sibling testbench method is
                            // undeclared. Keep field calls on the ordinary
                            // Unsupported path below because several of those
                            // still have working v1 implementations.
                            return Err(not_implemented(
                                &format!("unresolved helper call `{}(...)`", id.name),
                                "v1 accepts the source but emits a call to an undeclared C++ function",
                                V1Status::EmitsUncompilable,
                            ));
                        }
                        ExprKind::Field { name, .. } => {
                            format!("method call `.{}(...)`", name.name)
                        }
                        _ => "an expression statement".to_string(),
                    },
                    _ => {
                        // A side-effect-free value in statement position is
                        // still evaluated by v1 and discarded. Preserve that
                        // evaluation in an unread temporary so port reads and
                        // arithmetic keep their source ordering.
                        let value = self.lower_expr_no_ports(e)?;
                        let value = self.hoist_ports(value);
                        let ty = self.expr_type(&value).unwrap_or(crate::ir::IrType::Unknown);
                        let discard = self.fresh_temp();
                        self.set_local_type(discard, ty);
                        self.push(Stmt::Assign(discard, value));
                        return Ok(());
                    }
                };
                Err(not_implemented(
                    &what,
                    "v1 emits the unresolved statement expression verbatim; the generated C++ \
                     either names no callable member or discards a source construct it cannot type",
                    V1Status::EmitsUncompilable,
                ))
            }
        }
    }

    /// Lower a cycle-count wait — `wait N cycles [on <clock>]` and the
    /// suspend prefix of `after N cycles ... end after`. The clock
    /// qualifier resolves against the test's declared clocks HERE — v1
    /// deferred the unknown-clock error to emission; the IR pipeline
    /// rejects it at lowering with the same message shape plus the
    /// declared-clock list.
    fn lower_wait_cycles(
        &mut self,
        duration: &crate::ast::Expr,
        clock: Option<&crate::ast::Ident>,
    ) -> Result<(), LowerError> {
        if self.in_transactor_method && clock.is_some() {
            return Err(not_implemented(
                "`wait N cycles on <clock>` inside a transactor method",
                "method bodies run synchronously and know no test clocks; v1 emits a named-clock \
                 suspension from the synchronous method lambda and the generated C++ cannot compile",
                V1Status::EmitsUncompilable,
            ));
        }
        let clock = match clock {
            Some(c) => {
                let Some(index) = self.ctx.clock_names.iter().position(|n| n == &c.name) else {
                    let declared = if self.ctx.clock_names.is_empty() {
                        "none".to_string()
                    } else {
                        self.ctx.clock_names.join(", ")
                    };
                    return Err(LowerError::Invalid(format!(
                        "wait ... on {}: no clock named `{}` declared in this \
                         test (declared clocks: {declared})",
                        c.name, c.name
                    )));
                };
                Some(crate::ir::WaitClock {
                    name: c.name.clone(),
                    index,
                })
            }
            None => None,
        };
        let n = self.lower_expr_no_ports(duration)?;
        self.validate_numeric_expr(&n, "wait cycle count")?;
        if matches!(n, Expr::Literal { value: 0, .. }) {
            return Ok(());
        }
        // A wide cycle count lowers: the emitter saturates it to the
        // `uint32_t` limit the terminator takes.
        //
        // This USED to be refused, on the grounds that a wide operand
        // reaches the count through `HarcWide`'s two implicit
        // conversions and g++ calls the narrowing ambiguous. That is
        // v1's emission, not TB-IR's — measured, TB-IR's C++ compiles
        // and harc#647's `wait sb.wide cycles` runs. Refusing it made
        // TB-IR lower LESS than v1, the wrong direction (harc#662).
        //
        // Counts past the runtime carrier are saturated rather than
        // modulo-cast: a 2^32-cycle wait must not silently become zero.
        let next = self.new_block();
        // Plain waits inside an inlined helper / testbench-method body
        // take v1's synchronous lambda path (no coroutine yield) — see
        // `Terminator::WaitCyclesSync`.
        if clock.is_none() && !self.inline_frames.is_empty() {
            self.terminate(Terminator::WaitCyclesSync(n, next));
        } else {
            self.terminate(Terminator::WaitCycles(n, clock, next));
        }
        self.start_block(next);
        Ok(())
    }

    /// `Some(payload)` when this `let` declares a test-scope event
    /// channel (`let e : event<T>`), resolving `T` through the same
    /// payload rules a component's `event<T>` FIELD uses. `None` for
    /// every other `let`.
    fn event_let_payload(
        &self,
        l: &crate::ast::LetStmt,
    ) -> Result<Option<crate::ir::EventPayload>, LowerError> {
        let Some(TypeExpr::Builtin {
            name: BuiltinTy::Event,
            args,
            ..
        }) = l.ty.as_ref()
        else {
            return Ok(None);
        };
        let payload = super::components::lower_event_payload(
            "<test scope>",
            &l.name.name,
            args.first(),
            &self.ctx.record_ids,
            &self.ctx.enum_names,
        )?;
        Ok(Some(payload))
    }

    fn lower_let(&mut self, l: &crate::ast::LetStmt) -> Result<(), LowerError> {
        super::exprs::reject_untyped_literal_let(l, &self.ctx.consts)?;
        if super::helpers::is_nested_string_type(l.ty.as_ref()) {
            if let Some(ty) = &l.ty {
                self.record_error_span(match ty {
                    TypeExpr::Named { span, .. } | TypeExpr::Builtin { span, .. } => *span,
                });
            }
            return Err(super::not_implemented(
                &format!("local `{}` whose type contains `String`", l.name.name),
                "String containers and aggregates are not supported; v1 erases nested String leaves to `uint64_t` in ephemeral storage",
                super::V1Status::SilentlyMisLowers,
            ));
        }
        if !l.probes.is_empty() {
            return Err(not_implemented(
                "probe declarations on a run-scope local",
                "declare probes on the test's `dut` binding; v1 emits no probe accessor for a run-scope local, so any probe read fails to compile",
                V1Status::EmitsUncompilable,
            ));
        }
        if l.bind {
            // Test-scope bindings (`let axil : BusAxiLite = bind ...`,
            // regblock / addrmap / transactor binds) are lowered by
            // `lower_test`, which sees the testbench surface. Reaching
            // here means a `= bind` in STATEMENT position, which v1
            // accepts and then emits as an ordinary `let` — the `bind`
            // is dropped, so the binding the user wrote never happens.
            return Err(not_implemented(
                "a `= bind ...` declaration in statement position",
                "declare the binding at test scope (as a `let` on the test or a field on \
                 the testbench), where the bind surface is resolved",
                V1Status::SilentlyMisLowers,
            ));
        }
        // `let v = _tb.pending.pop()` on a testbench-owned queue. This
        // precedes the generic scalar/record let paths so record-element
        // pops retain their record type.
        if let Some((call, args)) = pop_call_parts(&l.value) {
            if let Some((field, method)) = self.as_tb_queue_call(call) {
                if method == "pop" {
                    queue_pop_takes_no_arguments(&format!("testbench queue `{field}`"), args)?;
                    let elem = self.tb_queue_elem(&field)?;
                    self.check_pop_let_type(l, &elem, &format!("testbench queue `{field}`"))?;
                    let id = self.declare(&l.name.name);
                    self.type_queue_pop_local(id, &elem, l.ty.as_ref());
                    self.push(Stmt::TbQueuePop { field, dest: id });
                    return Ok(());
                }
            }
        }
        // `let v = <recv>.<queue>.pop()` on a composite-component queue —
        // pop the front into a new local. Checked before the record-typed
        // / scalar let-RHS forms: a record-element pop is `let err :
        // CheckerError = ...pop()` (a record-typed let WITH an initializer,
        // which the record-local block below rejects). The popped local's
        // type comes from the queue element (record id from the field, or a
        // scalar width from the optional `let` annotation).
        if let Some((call, args)) = pop_call_parts(&l.value) {
            if let Some((base, queue, method)) = self.as_component_queue_call(call)? {
                if method == "pop" {
                    queue_pop_takes_no_arguments(&format!("component queue `{queue}`"), args)?;
                    let elem = self.component_queue_elem(&base, &queue)?;
                    self.check_pop_let_type(l, &elem, &format!("component queue `{queue}`"))?;
                    let id = self.declare(&l.name.name);
                    self.type_queue_pop_local(id, &elem, l.ty.as_ref());
                    self.push(Stmt::ComponentQueuePop {
                        base,
                        queue,
                        dest: id,
                    });
                    return Ok(());
                }
            }
        }
        // `let v = sb.q.pop()` on a data-only scoreboard queue — pop the
        // front into a new local. Checked here (before the record-typed /
        // scalar let-RHS forms) for the same reason as the component-queue
        // pop above: a record-element pop is `let s : Sample = ...pop()`
        // (a record-typed let WITH an initializer, which the record-local
        // block below would otherwise reject). The popped local's type
        // comes from the queue element — the record id for a value-record
        // element, or a scalar width from the optional `let` annotation.
        if let Some(value) = &l.value {
            if let Some((sb, field, queue, nested_path)) = self.as_scoreboard_pop(value)? {
                let elem = self.scoreboard_queue_elem(sb, &queue)?;
                self.check_pop_let_type(l, &elem, &format!("scoreboard queue `{queue}`"))?;
                let id = self.declare(&l.name.name);
                self.type_queue_pop_local(id, &elem, l.ty.as_ref());
                self.push(Stmt::ScoreboardOp {
                    sb,
                    field,
                    op: crate::ir::ScoreboardOp::QueuePop { queue, dest: id },
                    nested_path,
                });
                return Ok(());
            }
        }
        // `let v = pending.pop()` on a bound-to target-responder queue
        // state field (bare field name). Same ordering rationale as the
        // component/scoreboard pops above: a record-element pop is a
        // record-typed let WITH an initializer. The popped local's type
        // comes from the queue element.
        if let Some((call, args)) = pop_call_parts(&l.value) {
            if let Some((field, method)) = self.as_state_queue_call(call) {
                if method == "pop" {
                    queue_pop_takes_no_arguments(&format!("target-state queue `{field}`"), args)?;
                    let crate::ir::StateFieldKind::Queue { elem } =
                        self.target_state_fields[&field].clone()
                    else {
                        // as_state_queue_call already gated on Queue kind.
                        unreachable!("state-queue pop on a non-queue field");
                    };
                    self.check_pop_let_type(l, &elem, &format!("target-state queue `{field}`"))?;
                    let id = self.declare(&l.name.name);
                    self.type_queue_pop_local(id, &elem, l.ty.as_ref());
                    self.push(Stmt::TransactorStateQueuePop {
                        instance: String::new(),
                        field,
                        dest: id,
                    });
                    return Ok(());
                }
            }
        }
        // `let v = target.pending.pop()` — TEST-SCOPE pop on a bound-to
        // responder queue state field (fully resolved instance). Same
        // ordering rationale as the responder-body state-queue pop above.
        if let Some((call, args)) = pop_call_parts(&l.value) {
            if let ExprKind::Field { target, name } = &*call.kind {
                if name.name == "pop" {
                    if let Some((instance, field, kind)) = self.as_transactor_state_any(target) {
                        if let crate::ir::StateFieldKind::Queue { elem } = kind {
                            queue_pop_takes_no_arguments(
                                &format!("target-state queue `{instance}.{field}`"),
                                args,
                            )?;
                            self.check_pop_let_type(
                                l,
                                &elem,
                                &format!("target-state queue `{instance}.{field}`"),
                            )?;
                            let id = self.declare(&l.name.name);
                            self.type_queue_pop_local(id, &elem, l.ty.as_ref());
                            self.push(Stmt::TransactorStateQueuePop {
                                instance,
                                field,
                                dest: id,
                            });
                            return Ok(());
                        }
                    }
                }
            }
        }
        // A `let` whose declared type names a REGBLOCK or ADDRMAP is an
        // instantiation, and an instantiation without `= bind <helper>`
        // has no bus for its registers to reach. v1 states that rule and
        // refuses to emit at all — "regblock instantiation requires
        // `= bind <helper>` (a transactor with write/read methods)" —
        // for every spelling: at test scope, inside `run`, with no
        // initializer, and with a same-typed mirror on the right.
        //
        // This ran BEFORE the record arm below because a regblock's
        // mirror record shares the regblock's name, so without the guard
        // the let landed on the ordinary record-local path and lowered
        // clean. The emitted testbench then served every register access
        // from that mirror and issued NO bus traffic at all: the control
        // emits `AxilHelper_write(40, 64); v = AxilHelper_read(40);` and
        // the unbound one emits `v = regs.MM2S_LEN;`. The test passes
        // without ever touching the DUT.
        //
        // A properly bound `let regs : R = bind <helper>` never reaches
        // here — the test-item walk in `mod.rs` consumes it — and a
        // `= bind` written in statement position is rejected on its own
        // before this. Divergence 104.
        if let Some(e) = self.regblock_instantiation_error(l) {
            return Err(e);
        }
        // Record-typed local: `let t : TxnType` default-constructs (v1
        // declares the struct at the let site, so field defaults re-run
        // on every loop iteration — RecordInit mirrors that).
        if let Some(TypeExpr::Named { name, .. }) = l.ty.as_ref() {
            let simple = name.segments.last().map(|s| s.name.as_str()).unwrap_or("");
            if let Some(&rid) = self.ctx.record_ids.get(simple) {
                if let Some(value) = &l.value {
                    // `let t2 : Txn = t1` — a by-value copy from a
                    // same-typed record value: a record local, a whole
                    // nested-record field read (`s.inner`), or one
                    // `Vec<Record, N>` element (`tbl.entries[i]`). v1
                    // emits `Txn t2 = <rhs>;`, a C++ struct copy; we
                    // mirror it by declaring a record-typed local and
                    // binding it with `Stmt::Assign`, which the emitter
                    // renders as the same `name = <rhs>;` copy. This
                    // matches the discipline of the whole-record
                    // assignment path (`u = t` in `lower_assign`): only a
                    // same-typed record value copies; any other RHS stays
                    // a precise rejection rather than a verifier
                    // TypeMismatch or a C++ compile error.
                    let e = self.lower_expr_no_ports(value)?;
                    let same_record = self.record_id_of_expr(&e) == Some(rid);
                    if same_record {
                        let id = self.declare(&l.name.name);
                        self.set_local_type(id, IrType::Record(rid));
                        self.push(Stmt::Assign(id, e));
                        return Ok(());
                    }
                    // The INITIALIZER spelling of the write the
                    // assignment arms below reject. It rejected the same
                    // family under one `Unsupported`, so it promised
                    // `--codegen v1` for `let b : Beat = 5` (v1:
                    // `Beat b = 5;` — "conversion from 'int' to
                    // non-scalar type 'Beat' requested"), `= x` on an
                    // unrelated record, and `= s.n` on a scalar
                    // component field. Now that the RHS types
                    // definitively, so does the verdict.
                    return Err(self.record_assign_mismatch(
                        &e,
                        rid,
                        format!("transaction local `{}`", l.name.name),
                        "copy from a same-typed transaction local, or default-construct \
                         and assign the fields individually",
                    ));
                }
                let id = self.declare(&l.name.name);
                self.set_local_type(id, IrType::Record(rid));
                self.push(Stmt::RecordInit(id, rid));
                return Ok(());
            }
        }
        // A test-scope event channel (`let e : event<uint<8>>`, spec
        // §3.4). v1 declares it as a subscriber vector local in the run
        // coroutine; `on e(v)` pushes, `emit e(x)` fans out. It has no
        // initializer by construction, so it is decided before the
        // uninitialized-scalar arm below.
        if let Some(payload) = self.event_let_payload(l)? {
            if l.value.is_some() {
                return Err(LowerError::Invalid(format!(
                    "`let {} : event<...>` takes no initializer — an event channel starts \
                     empty and gains subscribers through `on {}(...)`",
                    l.name.name, l.name.name
                )));
            }
            let id = self.declare(&l.name.name);
            self.set_local_type(id, IrType::Event(payload));
            return Ok(());
        }
        // A named component with an initializer is a by-value snapshot;
        // without one it is a fresh component instance whose field defaults
        // run at this source position. Keep the latter explicit in the IR:
        // locals are hoisted by the C++ backend, so declaration alone would
        // fail to reinitialize a component declared inside a loop.
        if let Some(TypeExpr::Named { name, mode, .. }) = l.ty.as_ref() {
            let simple = name.segments.last().map(|segment| segment.name.as_str());
            if let Some(component) = simple.and_then(|name| {
                self.ctx
                    .components
                    .iter()
                    .position(|candidate| candidate.name == name)
                    .map(|index| crate::ir::ComponentId(index as u32))
            }) {
                super::components::reject_component_generic_args(
                    l.ty.as_ref(),
                    &format!("`let {}`", l.name.name),
                )?;
                if let Some(value) = &l.value {
                    if mode.is_some() {
                        return Err(LowerError::Invalid(format!(
                            "component value local `{}` cannot carry an active/passive instance mode",
                            l.name.name
                        )));
                    }
                    let Some((base, actual)) = self.component_copy_source(value)? else {
                        return Err(LowerError::Invalid(format!(
                            "component value local `{}` requires a component initializer",
                            l.name.name
                        )));
                    };
                    if actual != component {
                        return Err(LowerError::Invalid(format!(
                            "cannot initialize component local `{}` of type `{}` from component `{}`",
                            l.name.name,
                            self.ctx.components[component.index()].name,
                            self.ctx.components[actual.index()].name,
                        )));
                    }
                    let id = self.declare(&l.name.name);
                    self.set_local_type(id, IrType::Component(component));
                    // Component assignment copies user state only; runtime
                    // callback vectors belong to the destination instance.
                    // Install that destination graph before applying the
                    // source snapshot whenever this component's local
                    // runtime surface is supported.
                    self.component_local_modes.insert(id, None);
                    self.push(Stmt::ComponentInit {
                        local: id,
                        component,
                        mode: None,
                    });
                    self.push(Stmt::Assign(id, Expr::ComponentValue { base }));
                    return Ok(());
                }

                let instance_mode = super::component_mode_from_type(l.ty.as_ref());
                let binding = crate::ir::ComponentFieldBinding {
                    field: l.name.name.clone(),
                    component,
                    connects: Vec::new(),
                    mode: instance_mode,
                };
                crate::ir::validate_component_binding_modes(
                    &self.ctx.components,
                    std::slice::from_ref(&binding),
                )
                .map_err(|error| {
                    LowerError::Invalid(format!(
                        "component local `{}` has invalid instance modes: {error}",
                        l.name.name
                    ))
                })?;
                let id = self.declare(&l.name.name);
                self.set_local_type(id, IrType::Component(component));
                self.component_local_modes.insert(id, instance_mode);
                self.push(Stmt::ComponentInit {
                    local: id,
                    component,
                    mode: instance_mode,
                });
                return Ok(());
            }
        }
        let Some(value) = &l.value else {
            // Unlike the retiring v1 emitter, TBIR carries fixed-vector locals
            // as real aggregate values. Initialize them explicitly at the
            // source `let` so whole-value calls and copies observe a defined,
            // default-constructed std::array value.
            let fixed_ty = match l.ty.as_ref() {
                Some(ty) => super::components::fixed_vec_ir_type_with_records_and_consts(
                    ty,
                    &self.ctx.record_ids,
                    &self.ctx.consts,
                )?,
                None => None,
            };
            if let Some(ty @ IrType::FixedVec { .. }) = fixed_ty {
                let id = self.declare(&l.name.name);
                self.set_local_type(id, ty);
                self.push(Stmt::AggregateInit(id));
                return Ok(());
            }
            // An explicitly typed transaction-sequence local begins as an
            // empty dynamic sequence. This is the local analogue of a tseq
            // accumulator/return slot and therefore uses AggregateInit rather
            // than the scalar zero initializer below.
            if let Some(seq) = super::helpers::callable_tseq_ir_type(
                || format!("uninitialized `let {} : TSeq<...>`", l.name.name),
                l.ty.as_ref(),
                &self.ctx.record_ids,
            )? {
                if matches!(seq, IrType::RecordSeq(_) | IrType::Seq(_)) {
                    let id = self.declare(&l.name.name);
                    self.set_local_type(id, seq);
                    self.push(Stmt::AggregateInit(id));
                    return Ok(());
                }
            }
            // Uninitialized scalar `let x: uint<N>;` — the declare-then-
            // assign-in-loop idiom. The local is hoisted as `<cty> x = 0;`
            // by `declare_locals` (v1 emits `int64_t x = 0;`), so we just
            // register the typed local; later `=` assignments fill it.
            // Requires a declared scalar type to size it; an untyped
            // `let x;` with no initializer cannot be sized → rejected.
            // (Uninitialized records are handled by the record arm above.)
            if let Some(ty) = l.ty.as_ref().and_then(uninitialized_typed_let_ir_type) {
                let id = self.declare(&l.name.name);
                if let Some(w) = l.ty.as_ref().and_then(typed_let_width) {
                    self.let_widths.insert(id, w);
                }
                self.set_local_type(id, ty.clone());
                // Explicit zero-init definition: matches v1's `<cty> x = 0;`
                // and gives the verifier's dominance check a definition that
                // dominates every later read of the declared-then-assigned
                // local.
                let initial = if matches!(ty, IrType::String) {
                    Expr::StringLiteral(String::new())
                } else {
                    Expr::Literal { value: 0, ty }
                };
                self.push(Stmt::Assign(id, initial));
                return Ok(());
            }
            if l.ty.is_none() {
                // v1 emits no declaration for an untyped, uninitialized
                // `let x`; it is only a source-level placeholder. Mirror
                // that behavior by lowering it to no IR. If `x` is
                // subsequently used, the ordinary unresolved-local
                // diagnostic fires at the use site, where we can explain
                // the actual error precisely.
                return Ok(());
            }
            // A typed declaration that did not match any supported type
            // above is not an inert placeholder. Keep the subset boundary:
            // dropping it could also drop semantic registration (for
            // example, an unknown aggregate-typed local).
            return Err(not_implemented(
                &format!(
                    "uninitialized `let {}` without a supported scalar, record, event, or fixed-vector type",
                    l.name.name
                ),
                "use a supported explicit type or give the declaration an initializer; v1 \
                 erases unsupported local types to a scalar carrier, so the declaration does \
                 not retain the source type",
                V1Status::SilentlyMisLowers,
            ));
        };
        // Explicit scalar bit-width of the declaration, tracked on
        // every path for the width-method receiver inference (v1's
        // `let_widths` seeds from typed lets regardless of RHS shape).
        let declared_width = l.ty.as_ref().and_then(typed_let_width);
        let declared_scalar_ty = l.ty.as_ref().and_then(typed_let_ir_type);
        // Direct DUT-read form: `let x = dut.port` → DutRead(x, port).
        if let Some(port) = self.as_port_ref(value)? {
            return self.lower_direct_port_let(
                &l.name.name,
                declared_width,
                declared_scalar_ty,
                port,
            );
        }
        // Bus-bound signal read (`let x = axil.r.data`) — same shape.
        if let Some(port) = self.as_bus_port_ref(value)? {
            return self.lower_direct_port_let(
                &l.name.name,
                declared_width,
                declared_scalar_ty,
                port,
            );
        }
        // `let x = fork bus.<method>(a)` — issue the request now, defer
        // the response capture to the next `join_all`. Checked before the
        // plain bus call (a `ForkCall` RHS is never a plain `Call`).
        if self.try_lower_tlm_fork(value, super::bus::BusCallDest::Declare(&l.name.name))? {
            return Ok(());
        }
        // Bus call RHS: `let x = mem.read(a)` (TransactorMethod call
        // edge) or `let x = axil.r.recv()` (CFG-inlined handshake).
        // Checked before transactor fields: the namespaces are
        // disjoint (collision rejected at testbench construction).
        if self.try_lower_bus_call(value, super::bus::BusCallDest::Declare(&l.name.name))? {
            return Ok(());
        }
        // (A `let v = sb.q.pop()` scoreboard-queue pop is handled earlier,
        // before the record-typed-local block, so a record-element pop
        // `let s : Sample = sb.q.pop()` is recognized as a pop rather than
        // rejected as a record-typed let with an initializer — mirrors the
        // composite-component pop placement.)
        // `let txns = RandomTxns(5)` — a tseq generator call. The result
        // is an `IrType::RecordSeq` assigned into a fresh test-scope local;
        // the call edge is a `CallTarget::Tseq` whose args lower like any
        // scalar call. Checked before the transactor-call form (a tseq
        // name and a transactor field are disjoint namespaces).
        if let ExprKind::Call { callee, args } = &*value.kind {
            if let ExprKind::Ident(name) = &*callee.kind {
                if let Some((_, elem, _, _)) = self.ctx.tseqs.get(&name.name) {
                    let seq_ty = elem.seq_type();
                    let call = self.lower_tseq_call(&name.name, args, value.span)?;
                    let id = self.declare(&l.name.name);
                    self.set_local_type(id, seq_ty);
                    self.push(Stmt::Assign(id, call));
                    return Ok(());
                }
            }
        }
        // `let v = xact.method(...)` — a transactor call edge with a
        // result destination.
        let transactor_value = super::exprs::unparen_expr(value);
        if let ExprKind::Call { callee, args } = &*transactor_value.kind {
            if let Some(call) = self.lower_transactor_call(callee, args, true)? {
                let ret_ty = self.transactor_call_ret_ty(&call);
                if let (Some(expected), Some(actual)) =
                    (declared_scalar_ty.as_ref(), ret_ty.as_ref())
                {
                    self.check_string_types(expected, actual, &format!("local `{}`", l.name.name))?;
                }
                let id = self.declare(&l.name.name);
                if let Some(ty) = ret_ty {
                    if matches!(ty, IrType::RecordSeq(_) | IrType::Seq(_)) {
                        if let Some(declared) = l.ty.as_ref().and_then(|declared| {
                            super::helpers::tseq_ir_type(Some(declared), &self.ctx.record_ids)
                        }) {
                            if declared != ty {
                                return Err(LowerError::Invalid(format!(
                                    "`let {}` TSeq annotation does not match the transactor method return",
                                    l.name.name
                                )));
                            }
                        } else if l.ty.is_some() {
                            return Err(LowerError::Invalid(format!(
                                "`let {}` is declared with a non-TSeq type and initialised from a TSeq",
                                l.name.name
                            )));
                        }
                    }
                    if let Some(declared) = declared_scalar_ty.clone() {
                        if !transactor_method_result_compatible(&declared, &ty) {
                            return Err(LowerError::Invalid(format!(
                                "`let {}` type {declared:?} is incompatible with transactor method return {ty:?}",
                                l.name.name
                            )));
                        }
                        if let Some(width) = declared_width {
                            self.let_widths.insert(id, width);
                        }
                        self.set_local_type(id, declared);
                    } else {
                        self.set_local_type(id, ty);
                    }
                }
                self.push(Stmt::TransactorCall {
                    dest: Some(id),
                    call,
                });
                return Ok(());
            }
        }
        // RAL reads type their local like any typed `let`: the annotation,
        // checked against the read's value type, or that value type.
        let ral_dest = super::regblock::RalLetDest {
            name: &l.name.name,
            declared: declared_scalar_ty.clone(),
            declared_width,
        };
        // RAL passive record read: `let v = regs.record_read(addr)`.
        if self.try_lower_record_read_let(&ral_dest, value)? {
            return Ok(());
        }
        // RAL frontdoor register-level read: `let v = regs.NAME`.
        if self.try_lower_regblock_read_let(&ral_dest, value)? {
            return Ok(());
        }
        // RAL frontdoor field-level read: `let v = regs.REG.FIELD`.
        if self.try_lower_regblock_subfield_read_let(&ral_dest, value)? {
            return Ok(());
        }
        // RAL addrmap read: `let v = chip.inst.REG[.FIELD]`.
        if self.try_lower_addrmap_read_let(&ral_dest, value)? {
            return Ok(());
        }
        // Any other regblock-binding access in `let`-RHS position
        // (an unknown register) is out of subset — reject precisely.
        self.reject_out_of_subset_regblock_access(value, "read")?;
        self.reject_out_of_subset_addrmap_access(value, "read")?;
        // Testbench method call RHS: `let x = _tb.m(...)`.
        if self.try_lower_tb_method_let(l, value)? {
            return Ok(());
        }
        let e = self.lower_expr_no_ports(value)?;
        if self.record_id_of_expr(&e).is_none() && self.bool_expr_has_invalid_record_operand(&e) {
            return Err(LowerError::Invalid(format!(
                "`let {}` is initialised from an invalid record composition",
                l.name.name
            )));
        }
        // Record-valued RHS with no `: T` annotation — the bare copy form
        // `let t2 = t1`. v1's untyped fallback would mis-declare it as
        // `int64_t t2 = t1;` (broken for a struct); typing the dest as the
        // source record makes the generic record-local declare + struct-copy
        // `Stmt::Assign` carry it correctly. Scalars are untouched (only a
        // record-typed RHS opts in here).
        let record_ty = self
            .expr_type(&e)
            .filter(|t| matches!(t, IrType::Record(_)))
            // `expr_type` types only the record shapes it owns tables
            // for (`Local`, `RecordField`). It has no arm for a
            // record-valued COMPONENT field, transactor state field or
            // nested state subfield — while `record_id_of_expr` has an
            // arm for all of them — so `let c = src.cur` fell through
            // to the scalar default and the DEFAULT backend emitted
            // `uint64_t c = 0; ... c = src.cur;`: "cannot convert
            // 'Beat' to 'uint64_t' in assignment". (v1 emitted
            // `int64_t c = self.src.cur;`, uncompilable the same way.)
            .or_else(|| self.record_id_of_expr(&e).map(IrType::Record));
        let helper_aggregate_ty = match &e {
            Expr::Call(
                crate::ir::CallTarget::Helper {
                    ret: ty @ IrType::FixedVec { .. },
                    ..
                },
                _,
            ) => Some(ty.clone()),
            _ => None,
        }
        .or_else(|| {
            let value = super::exprs::unparen_expr(value);
            let ExprKind::Call { callee, .. } = &*value.kind else {
                return None;
            };
            let ExprKind::Ident(name) = &*callee.kind else {
                return None;
            };
            let entry = self.helpers.get(&name.name)?;
            if entry.pure {
                return None;
            }
            self.expr_type(&e)
                .filter(|ty| matches!(ty, IrType::FixedVec { .. }))
        })
        // Canonical component/testbench value calls materialize their return
        // into a typed local before this generic let path sees the expression.
        // Preserve that fixed-vector type just as we preserve sequence types
        // below; otherwise an unannotated `let got = component.snapshot()`
        // degrades to Unknown and the next aggregate call fails verification.
        .or_else(|| {
            self.expr_type(&e)
                .filter(|ty| matches!(ty, IrType::FixedVec { .. }))
        });
        let helper_seq_ty = match &e {
            Expr::Call(
                crate::ir::CallTarget::Helper {
                    ret: ty @ (IrType::RecordSeq(_) | IrType::Seq(_)),
                    ..
                },
                _,
            ) => Some(ty.clone()),
            _ => None,
        };
        let helper_seq_ty = helper_seq_ty.or_else(|| {
            let value = super::exprs::unparen_expr(value);
            let ExprKind::Call { callee, .. } = &*value.kind else {
                return None;
            };
            let ExprKind::Ident(name) = &*callee.kind else {
                return None;
            };
            let entry = self.helpers.get(&name.name)?;
            if entry.pure {
                return None;
            }
            self.expr_type(&e)
                .filter(|ty| matches!(ty, IrType::RecordSeq(_) | IrType::Seq(_)))
        });
        // A `let` annotation must AGREE with a fixed-vector helper return,
        // not be laundered away by it (harc#745 Finding 1). Mirrors the
        // identical disagreement check the testbench-method vector-return
        // path already runs (`try_lower_tb_method_let`, ~700 lines down):
        // a fixed-vector annotation of a different shape, or any non-vector
        // annotation, is a disagreement that belongs to neither backend.
        // Without this the `helper_aggregate_ty` slot below wins the `.or`
        // chain ahead of `declared_scalar_ty`, so `let x : uint<8> =
        // echo_vec(v)` declared a `std::array<uint64_t, 2> x` local with NO
        // diagnostic while v1 emitted `uint64_t x = echo_vec(...);`, which
        // g++ refuses ("cannot convert `std::array<...>` to `uint64_t`").
        // Classification matches the neighbouring #734 checks: a
        // well-formed program under neither backend is `Invalid`.
        if let Some(ret) = &helper_aggregate_ty {
            let declared_fixed = match l.ty.as_ref() {
                Some(ty) => super::components::fixed_vec_ir_type_with_records_and_consts(
                    ty,
                    &self.ctx.record_ids,
                    &self.ctx.consts,
                )?,
                None => None,
            };
            if let Some(declared) = declared_fixed {
                if &declared != ret {
                    // Name what the value actually comes from: this path
                    // also sees a plain vector local, not only a helper.
                    let (what, source) = if matches!(
                        &*super::exprs::unparen_expr(value).kind,
                        ExprKind::Call { .. }
                    ) {
                        ("the helper return", "the helper returns a value that")
                    } else {
                        ("its initializer", "the initializer")
                    };
                    return Err(LowerError::Invalid(format!(
                        "`let {}` fixed-vector annotation does not match {what}: {}",
                        l.name.name,
                        super::exprs::fixed_vec_mismatch_detail(&declared, ret, source)
                    )));
                }
            } else if l.ty.is_some() {
                return Err(LowerError::Invalid(format!(
                    "`let {}` is declared with a non-vector type and initialised from a fixed vector",
                    l.name.name
                )));
            }
        }
        if let Some(ret) = &helper_seq_ty {
            if let Some(declared) =
                l.ty.as_ref()
                    .and_then(|ty| super::helpers::tseq_ir_type(Some(ty), &self.ctx.record_ids))
            {
                if &declared != ret {
                    return Err(LowerError::Invalid(format!(
                        "`let {}` TSeq annotation does not match the helper return",
                        l.name.name
                    )));
                }
            } else if l.ty.is_some() {
                return Err(LowerError::Invalid(format!(
                    "`let {}` is declared with a non-TSeq type and initialised from a TSeq",
                    l.name.name
                )));
            }
        }
        let sequence_ty = self
            .expr_type(&e)
            .filter(|t| matches!(t, IrType::RecordSeq(_) | IrType::Seq(_)));
        let queue_query_ty = match &e {
            Expr::TbQueueQuery { query, .. }
            | Expr::TransactorStateQueueQuery { query, .. }
            | Expr::ScoreboardQuery { query, .. }
            | Expr::ComponentQueueQuery { query, .. } => query.value_type(),
            _ => None,
        };
        // …but a record RHS under a DECLARED SCALAR type is a
        // disagreement, not an inference. `record_ty` wins the `.or`
        // chain below, so without this the annotation is discarded
        // silently: `let c : uint<8> = s.cur` declared `Beat c{}` and
        // the DEFAULT backend laundered the type with no diagnostic,
        // while v1 emitted `uint64_t c = _tb.s.cur;` — "cannot convert
        // 'Beat' to 'uint64_t' in initialization". Now that the RHS
        // types definitively, the disagreement is visible and belongs
        // to neither backend.
        if let (Some(IrType::Record(rid)), Some(_)) = (&record_ty, &l.ty) {
            // Reaching the untyped tail with an annotation still on the
            // `let` means every annotation-specific path declined it —
            // including the record-typed one above, which claims
            // `let c : Beat = <Beat>` and rejects `let c : Beat = <not
            // a Beat>`. So an annotation here disagrees with a record
            // RHS by construction.
            //
            // Keyed on `l.ty`, not on `declared_scalar_ty`:
            // `typed_let_ir_type` answers `None` for `int` and for
            // `bit` (which parses as a `Named` type), and both spellings
            // then kept discarding the annotation — tbir declared
            // `Beat c{}` while v1 emitted `uint64_t c = _tb.s.cur;` and
            // `Vbit* c = _tb.s.cur;`, neither of which compiles.
            //
            // The message does not re-render the annotation: this
            // context holds an `IrType` at best, and `bits<16>`,
            // `time` and `bit` all collapse into or past it, so any
            // reconstruction would quote a type the user did not write.
            return Err(LowerError::Invalid(format!(
                "`let {}` is declared with a non-record type and initialised from a `{}`",
                l.name.name,
                self.ctx.records[rid.index()].name
            )));
        }
        // Untyped wide-scalar RHS (`let t96 = s128.trunc<96>()`): when the
        // RHS infers to a >64-bit `uint`/`sint`, propagate that width so the
        // local declares as `_harc_u128` (`local_scalar_cty`) rather than
        // silently clamping to `uint64_t`. Mirrors v1's `auto t96 = ...`,
        // whose deduced type is `_harc_u128`. ≤64-bit RHS keeps the existing
        // `uint64_t` default untouched.
        //
        // `host_state_scalar_type`, not `expr_type`: the latter answers
        // `None` for every HOST-STATE read — a testbench field, a
        // scoreboard/component field, a transactor state field — and
        // those are exactly the leaves a declared WIDE field made
        // reachable. `let observed = state.value` off a `uint<256>`
        // component field therefore declared `uint64_t observed` and
        // the read truncated to the low word with no diagnostic (issue
        // #642's minimal reproducer; clang says "shift count >= width
        // of type" on the use site and nothing at all on the copy).
        // The fallthrough of `host_state_scalar_type` IS `expr_type`,
        // so every non-host-state shape keeps the type it had.
        let wide_scalar_ty = self
            .host_state_scalar_type(&e)
            .filter(|t| matches!(t, IrType::UInt(Some(w)) | IrType::SInt(Some(w)) if *w > 64));
        // Owner decision D2: an untyped `let` of a composed expression
        // infers the ARCH result type (`let c = a + 1` is `uint<9>`).
        let arch_scalar_ty = if l.ty.is_none() {
            self.arch_inferred_type(&e)
        } else {
            None
        };
        // v1 declares a non-call untyped let as `int64_t`, even when a
        // newly admitted sized literal makes the RHS wider than 64 bits.
        // TBIR would otherwise infer the wide carrier and preserve bits that
        // v1 truncates. Keep the explicitly typed parity-safe spelling and
        // diagnose the untyped one rather than silently changing behavior.
        if l.ty.is_none()
            && wide_scalar_ty.is_some()
            && l.value.as_ref().is_some_and(|value| {
                !v1_untyped_let_uses_auto(value)
                    && super::exprs::ast_expr_contains_sized_literal(value)
            })
        {
            let v1_native_literal_overflow = l.value.as_ref().is_some_and(|value| {
                super::exprs::ast_expr_contains_wide_sized_native_literal(value)
            });
            let (detail, v1_status) = if v1_native_literal_overflow {
                (
                    format!(
                        "give `{}` an explicit wide type for TBIR; v1 emits the binary or decimal value as an oversized native C++ literal",
                        l.name.name
                    ),
                    V1Status::EmitsUncompilable,
                )
            } else {
                (
                    format!(
                        "give `{}` an explicit wide type, such as `let {} : uint<128> = ...`",
                        l.name.name, l.name.name
                    ),
                    V1Status::SilentlyMisLowers,
                )
            };
            return Err(not_implemented(
                "an untyped local initialized from a wide expression containing a sized literal",
                detail,
                v1_status,
            ));
        }
        // Untyped signed-scalar RHS (`let d = NEG` where NEG is a `sint`
        // const): v1's `auto` deduces `int64_t` from the signed
        // expression, so the local must carry signedness or `d >> 1` /
        // `d / 2` silently go unsigned (#524 adversarial-review finding
        // 6). A declared type still wins via the `.or` chain below.
        let signed_scalar_ty = self.host_state_scalar_type(&e).filter(|t| {
            matches!(t, IrType::SInt(None)) || matches!(t, IrType::SInt(Some(w)) if *w <= 64)
        });
        // A newly admitted sized literal expression follows v1's signed host
        // scalar model when no stronger result type exists. Keep that source
        // provenance separate from ordinary unsized literals, whose existing
        // widthless/unsigned inference remains unchanged.
        let sized_scalar_ty = l.value.as_ref().and_then(|value| {
            if !super::exprs::ast_expr_contains_sized_literal(value) {
                return None;
            }
            match self.scalar_assignment_type(&e) {
                Some(IrType::Unknown) | None => Some(IrType::SInt(None)),
                ty => ty,
            }
        });
        let string_ty = self.expr_type(&e).filter(|ty| matches!(ty, IrType::String));
        let id = self.declare(&l.name.name);
        if let Some(w) = declared_width {
            self.let_widths.insert(id, w);
        }
        if let Some(ty) = record_ty
            .or(helper_aggregate_ty)
            .or(helper_seq_ty)
            .or(sequence_ty)
            .or(declared_scalar_ty)
            .or(arch_scalar_ty)
            .or(queue_query_ty)
            .or(wide_scalar_ty)
            .or(signed_scalar_ty)
            .or(sized_scalar_ty)
            .or(string_ty)
        {
            self.set_local_type(id, ty);
        }
        if let Err(error) = self.check_string_assignment(
            self.local_type(id),
            &e,
            &format!("local `{}`", l.name.name),
        ) {
            self.record_error_span(value.span);
            return Err(error);
        }
        // An untyped `let` has no declared slot: its type is inferred, so
        // the D2 result-width rule does not judge its initializer.
        self.check_scalar_assign_width(id, &e, &l.name.name, l.ty.is_some())?;
        self.push(Stmt::Assign(id, e));
        Ok(())
    }

    fn lower_direct_port_let(
        &mut self,
        name: &str,
        declared_width: Option<u32>,
        declared_ty: Option<IrType>,
        port: crate::ir::PortRef,
    ) -> Result<(), LowerError> {
        let source_ty = port
            .value_type
            .clone()
            .or_else(|| port.width.map(|width| IrType::UInt(Some(width))));
        let id = self.declare(name);
        let local_ty = declared_ty.clone().or_else(|| source_ty.clone());
        if let Some(ty) = local_ty {
            self.set_local_type(id, ty);
        }
        let inferred_width = source_ty.as_ref().and_then(|ty| match ty {
            IrType::UInt(Some(width)) | IrType::SInt(Some(width)) => Some(*width),
            _ => None,
        });
        if let Some(width) = declared_width.or(inferred_width) {
            self.let_widths.insert(id, width);
        }

        if let (Some(expected), Some(actual)) = (declared_ty.as_ref(), source_ty.as_ref()) {
            if !queue_scalar_assignment_compatible(expected, actual) {
                self.check_scalar_assign_width(id, &Expr::Port(port.clone()), name, true)?;
                return Err(LowerError::Invalid(format!(
                    "`let {name}` is declared {expected:?}, but the DUT signal has type {actual:?}"
                )));
            }
        }
        self.push(Stmt::DutRead(id, port));
        Ok(())
    }

    /// Divergence 104's rule, stated once and asked from two places.
    ///
    /// A `let` whose declared type names a REGBLOCK or ADDRMAP is an
    /// instantiation, and one without `= bind <helper>` has no bus for
    /// its registers to reach. The declaration guard in `lower_let`
    /// enforces it — but the queue-pop lanes run BEFORE that guard, so
    /// `let z : DmaRegs = sb.q.pop()` reached a pop lane first. The
    /// pop lanes ask here so the actionable message wins wherever the
    /// spelling lands.
    fn regblock_instantiation_error(&self, l: &crate::ast::LetStmt) -> Option<LowerError> {
        let TypeExpr::Named { name, .. } = l.ty.as_ref()? else {
            return None;
        };
        let simple = name.segments.last().map(|s| s.name.as_str())?;
        self.ctx.regblock_instance_types.contains(simple).then(|| {
            LowerError::Invalid(format!(
                "`let {} : {simple}` instantiates a register block without a bus: a \
                 regblock/addrmap instantiation requires `= bind <helper>` (a \
                 transactor with write/read methods)",
                l.name.name
            ))
        })
    }

    /// A `let <name> [: T] = <queue>.pop()` types its local from the
    /// QUEUE ELEMENT, which is right — but only if the annotation
    /// agrees. All three pop lanes (component queue, scoreboard queue,
    /// target-state queue) discarded a disagreeing `T` in silence, so
    /// `let b : Other = sb.q.pop()` on a `queue<Beat>` declared `Beat`
    /// and RAN, while v1's `Other b = _tb.sb.q.pop();` gets "conversion
    /// from 'Beat' to non-scalar type 'Other' requested". Same defect
    /// as the untyped-`let` one a screen down, at the spelling that
    /// already had a type to check against.
    fn check_pop_let_type(
        &self,
        l: &crate::ast::LetStmt,
        elem: &crate::ir::QueueElem,
        what: &str,
    ) -> Result<(), LowerError> {
        let Some(ty) = l.ty.as_ref() else {
            return Ok(());
        };
        // A REGBLOCK name is in `record_ids` too — its mirror record is
        // filed under the regblock's own name — and these lanes run
        // BEFORE divergence 104's instantiation guard. Answering from
        // this function would replace its actionable message with a
        // sentence about queue element types; declining outright would
        // let the program lower. Ask the rule directly.
        if let Some(e) = self.regblock_instantiation_error(l) {
            return Err(e);
        }
        let declared_record = match ty {
            TypeExpr::Named { name, .. } => name
                .segments
                .last()
                .and_then(|seg| self.ctx.record_ids.get(seg.name.as_str()).copied()),
            _ => None,
        };
        let got = match elem {
            crate::ir::QueueElem::Record(rid) => {
                if declared_record == Some(*rid) {
                    return Ok(());
                }
                format!("a `{}`", self.ctx.records[rid.index()].name)
            }
            crate::ir::QueueElem::Scalar { ty: actual } => {
                if declared_record.is_none() {
                    let Some(expected) = typed_let_ir_type(ty) else {
                        return Ok(());
                    };
                    if component_method_result_compatible(&expected, actual) {
                        return Ok(());
                    }
                    let scalar_shape = |ty: &IrType| match ty {
                        IrType::UInt(Some(width)) => Some((*width, false)),
                        IrType::SInt(Some(width)) => Some((*width, true)),
                        _ => None,
                    };
                    if let (Some((dest_width, dest_signed)), Some((src_width, src_signed))) =
                        (scalar_shape(&expected), scalar_shape(actual))
                    {
                        if dest_signed != src_signed {
                            return Err(LowerError::Invalid(format!(
                                "{what} yields a {} {src_width}-bit value, but `let {}` is \
                                 declared as {} {dest_width}-bit. Signedness must match — \
                                 relabel the value explicitly with `as {}<{dest_width}>`.",
                                if src_signed { "signed" } else { "unsigned" },
                                l.name.name,
                                if dest_signed { "signed" } else { "unsigned" },
                                if dest_signed { "sint" } else { "uint" },
                            )));
                        }
                        if src_width > dest_width {
                            return Err(LowerError::Invalid(format!(
                                "{what} yields a {src_width}-bit value, but `let {}` is \
                                 declared {dest_width}-bit, so the pop assignment narrows. \
                                 Use `.trunc<{dest_width}>()` explicitly after popping into \
                                 a {src_width}-bit local, or widen the declaration.",
                                l.name.name
                            )));
                        }
                    }
                    return Err(LowerError::Invalid(format!(
                        "{what} yields {actual:?}, but `let {}` is declared {expected:?}",
                        l.name.name
                    )));
                }
                "a scalar".to_string()
            }
            crate::ir::QueueElem::FixedVec { .. } => {
                let expected = elem.ir_type();
                let declared =
                    super::components::queue_fixed_vec_elem_ir_type(ty, &self.ctx.record_ids);
                if declared.as_ref() == Some(&expected) {
                    return Ok(());
                }
                format!("a fixed vector {expected:?}")
            }
            crate::ir::QueueElem::List { .. } => {
                let expected = elem.ir_type();
                let declared = super::records::record_list_elem_ir_type(ty, &self.ctx.record_ids)
                    .map(|elem| match elem {
                        IrType::Record(record) => IrType::RecordSeq(record),
                        scalar => IrType::Seq(Box::new(scalar)),
                    });
                if declared.as_ref() == Some(&expected) {
                    return Ok(());
                }
                format!("a dynamic list {expected:?}")
            }
        };
        let want = match declared_record {
            Some(rid) => format!("a `{}`", self.ctx.records[rid.index()].name),
            None => "a scalar".to_string(),
        };
        Err(LowerError::Invalid(format!(
            "`let {}` is declared as {want} and {what} yields {got}",
            l.name.name
        )))
    }

    /// Type a direct testbench, scoreboard, or composite-component queue-pop
    /// destination from the queue element unless the source `let` supplied a
    /// scalar annotation. Record handling is unchanged; scalar inference
    /// preserves the field's exact width and signedness.
    fn type_queue_pop_local(
        &mut self,
        dest: crate::ir::LocalId,
        elem: &crate::ir::QueueElem,
        declared: Option<&TypeExpr>,
    ) {
        let ty = match elem {
            crate::ir::QueueElem::Scalar { ty } => declared
                .and_then(typed_let_ir_type)
                .unwrap_or_else(|| ty.clone()),
            crate::ir::QueueElem::Record(rid) => IrType::Record(*rid),
            crate::ir::QueueElem::FixedVec { .. } | crate::ir::QueueElem::List { .. } => {
                elem.ir_type()
            }
        };
        if let IrType::UInt(Some(width)) | IrType::SInt(Some(width)) = &ty {
            self.let_widths.insert(dest, *width);
        }
        self.set_local_type(dest, ty);
    }

    /// Keep String as a distinct host-side value family. It may flow only
    /// through slots declared `String`; treating it as an ordinary scalar
    /// would let C++ pointer conversions stand in for language semantics.
    fn check_string_assignment(
        &self,
        expected: &IrType,
        value: &Expr,
        what: &str,
    ) -> Result<(), LowerError> {
        let actual = self.expr_type(value).unwrap_or(IrType::Unknown);
        self.check_string_types(expected, &actual, what)
    }

    fn check_string_types(
        &self,
        expected: &IrType,
        actual: &IrType,
        what: &str,
    ) -> Result<(), LowerError> {
        if matches!(expected, IrType::String) == matches!(actual, IrType::String) {
            return Ok(());
        }
        if matches!(expected, IrType::String) || matches!(actual, IrType::String) {
            return Err(LowerError::Invalid(format!(
                "{what} has type {expected:?}, but the assigned value has type {actual:?}"
            )));
        }
        Ok(())
    }

    /// Reject a narrowing scalar assignment at lowering, where it can
    /// carry a source-level fix.
    ///
    /// The verifier's invariant 15 already rejects `let b : uint<200> = a`
    /// on a 256-bit `a` — but that channel reports compiler bugs, so the
    /// user saw `internal error: TB-IR failed verification after
    /// lowering` for a program `harc check` had just accepted. v1 had no
    /// diagnostic at all and emitted `HarcWide<7> b = a;`, which does not
    /// compile (narrowing between word counts is deliberately not a
    /// conversion). Both now name the offending widths and the fix.
    fn check_scalar_assign_width(
        &self,
        dest: crate::ir::LocalId,
        e: &Expr,
        name: &str,
        judge_result_width: bool,
    ) -> Result<(), LowerError> {
        // Signedness, not just width: invariant 15's `assign_compatible`
        // also requires the two to agree, so `let s : sint<8> = a +% b`
        // (a wrap's residue is unsigned per spec §2.4) reached the
        // internal-error channel for a program `harc check` accepts.
        let (dw, d_signed) = match self.local_type(dest) {
            IrType::UInt(Some(w)) => (*w, false),
            IrType::SInt(Some(w)) => (*w, true),
            _ => return Ok(()),
        };
        // Experimental SV uses source-typed context sizing and explicit store
        // conversions. Only supported scalar local storage is deferred; fields,
        // containers and nonintegral assignments retain their existing checks.
        if self.ctx.sv_semantics
            && dw <= 128
            && (super::exprs::expr_is_untyped_literal(e)
                || matches!(
                    self.scalar_assignment_type(e),
                    Some(IrType::UInt(_) | IrType::SInt(_) | IrType::Bool)
                ))
        {
            return Ok(());
        }
        // An untyped literal value (a wide literal or untyped constant
        // included) is judged only by strict fit, not by a manufactured
        // `uint<bits>` signedness.
        if super::exprs::expr_is_untyped_literal(e) {
            return self.check_literal_store_fits(
                e,
                &self.local_type(dest).clone(),
                &format!("`{name}`"),
            );
        }
        // `scalar_assignment_type` bottoms out on
        // `host_state_scalar_type`, so this now sees a FIELD source
        // too. `expr_type` answered `None` for those, and while a field
        // could not exceed 64 bits both sides were `uint64_t` anyway;
        // once they could, `a : uint<160> = b : uint<256>` lowered into
        // `HarcWide<5> = HarcWide<8>`, which has no `operator=`.
        if judge_result_width {
            self.check_arch_result_width(e, dw, &format!("`{name}`"))?;
        }
        let (aw, a_signed) =
            match self
                .arch_composed_type(e)
                .or(match self.scalar_assignment_type(e) {
                    Some(IrType::UInt(Some(w))) => Some((w, false)),
                    Some(IrType::SInt(Some(w))) => Some((w, true)),
                    _ => None,
                }) {
                Some(shape) => shape,
                None => {
                    return self.check_literal_store_fits(
                        e,
                        &self.local_type(dest).clone(),
                        &format!("`{name}`"),
                    )
                }
            };
        if a_signed != d_signed {
            let (article, from, to) = if a_signed {
                ("a", "signed", "unsigned")
            } else {
                ("an", "unsigned", "signed")
            };
            return Err(LowerError::Invalid(format!(
                "assignment of {article} {from} {aw}-bit value to `{name}`, declared \
                 {to} {dw} bits. Signedness must match — relabel the value \
                 explicitly with `as {}<{dw}>`.",
                if d_signed { "sint" } else { "uint" }
            )));
        }
        if aw > dw {
            return Err(LowerError::Invalid(format!(
                "assignment of a {aw}-bit value to `{name}`, declared {dw} bits, \
                 narrows. Widths must not shrink implicitly — use \
                 `.trunc<{dw}>()` to narrow explicitly, or widen the \
                 declaration to {aw} bits."
            )));
        }
        self.check_literal_store_fits(e, &self.local_type(dest).clone(), &format!("`{name}`"))
    }

    /// Owner decision D2 (R16 hunt 1): an arithmetic result carries its
    /// ARCH-style static width (`uint<8> + 1` is 9 bits), and storing it
    /// into a narrower typed slot is the ordinary narrowing error.
    /// `what` names the destination as it should read in the message.
    /// Strict fit (owner decision, R16 review): an untyped literal value
    /// stored into a typed slot must fit it exactly — `let x : uint<8> =
    /// -1`, `let s : sint<8> = 0xFF` and `let u : uint<32> = ~0` are errors,
    /// exactly as the same `const` declarations are.
    pub(super) fn check_literal_store_fits(
        &self,
        e: &Expr,
        dest: &IrType,
        what: &str,
    ) -> Result<(), LowerError> {
        let (IrType::UInt(Some(w)) | IrType::SInt(Some(w))) = dest else {
            return Ok(());
        };
        let signed = matches!(dest, IrType::SInt(_));
        match super::exprs::untyped_literal_misfit(e, *w, signed)
            .map_err(|detail| LowerError::Invalid(format!("{what}: {detail}")))?
        {
            Some(v) => Err(LowerError::Invalid(format!(
                "the untyped literal value {v} ({}) does not fit {what}, declared \
                 {}. An untyped literal must fit its destination exactly — write the intended \
                 value (e.g. a hex literal), or convert explicitly with `as {}<{w}>`.",
                super::exprs::literal_width_spelling(&v),
                super::exprs::scalar_range_spelling(*w, signed),
                if signed { "sint" } else { "uint" },
            ))),
            None => Ok(()),
        }
    }

    pub(super) fn check_arch_result_width(
        &self,
        e: &Expr,
        dest_width: u32,
        what: &str,
    ) -> Result<(), LowerError> {
        // Only a composed result can widen; a plain leaf's width is its
        // declared one, which the ordinary narrowing check already judges
        // with its own wording.
        if !matches!(e, Expr::Binary(..) | Expr::Unary(..) | Expr::Ternary(..)) {
            return Ok(());
        }
        let Some(rw) = self.arch_result_width(e) else {
            return Ok(());
        };
        if rw <= dest_width {
            return Ok(());
        }
        let wrap = if dest_width <= 64 {
            "a wrapping operator (`+%`, `-%`, `*%`), "
        } else {
            ""
        };
        Err(LowerError::Invalid(format!(
            "assignment to {what}, declared {dest_width} bits, narrows: the result \
                 widens to {rw} bits (`+`/`-` add one bit to the wider operand, `*` sums \
                 the operand widths). Widths must not shrink implicitly — use {wrap}\
                 `.trunc<{dest_width}>()`, or widen the declaration to {rw} bits."
        )))
    }

    /// Refuse a WIDE value assigned into a narrower wide slot.
    ///
    /// The local narrowing check above is keyed on `local_type`, so a
    /// FIELD destination never reaches it. `HarcWide<A> = HarcWide<B>`
    /// has no `operator=` for `A != B`, so `a = b` between two declared
    /// fields lowered into C++ nobody could build — in v1 too. Only
    /// wide pairs are judged here; every narrower assignment keeps the
    /// rule it had.
    fn reject_wide_narrowing_into(
        &self,
        dest: Option<IrType>,
        e: &Expr,
        what: &str,
    ) -> Result<(), LowerError> {
        let words = |ty: Option<&IrType>| match ty {
            Some(IrType::UInt(Some(w)) | IrType::SInt(Some(w)))
                if *w > super::BUILTIN_SCALAR_BITS =>
            {
                Some(w.div_ceil(32))
            }
            _ => None,
        };
        let (Some(dw), Some(sw)) = (words(dest.as_ref()), self.wide_scalar_words(e)) else {
            return Ok(());
        };
        if dw == sw {
            return Ok(());
        }
        Err(not_implemented(
            &format!("a {sw}-word value assigned into {what}, which holds {dw} words"),
            "a scalar wider than 128 bits is held as `harc_rt::HarcWide<N>`, and there is \
             no assignment between two different `N`. Narrow the value explicitly with \
             `.trunc<N>()`, or declare both at the same width. v1 emits the same \
             assignment and its C++ does not compile either, so `--codegen v1` is not a \
             way out"
                .to_string(),
            V1Status::EmitsUncompilable,
        ))
    }

    /// A numeric/boolean destination cannot accept an aggregate or String
    /// value. String stays a distinct host-side value family; letting it
    /// reach one of these slots would rely on an accidental C++ pointer
    /// conversion rather than a HARC operation.
    ///
    /// The mirror of `record_assign_mismatch`: a SCALAR destination
    /// whose RHS types to a record.
    ///
    /// The record-destination direction has been guarded arm by arm;
    /// this direction was guarded at exactly one site (a scalar
    /// transactor-state field). Everywhere else — a DUT port, a
    /// testbench field, a scoreboard counter, a scalar component field,
    /// a scalar record field or `Vec` element, a record-state scalar
    /// subfield, a scalar local — `x = <record>` LOWERED, VERIFIED and
    /// emitted from the DEFAULT backend, where g++ answers "cannot
    /// convert 'Beat' to 'uint64_t' in assignment". v1 emits the same
    /// line and fails the same way, so no backend runs it.
    ///
    /// `record_id_of_expr` supplies the aggregate classification for every
    /// supported record-carrying RHS; an unknown result remains permissive.
    pub(crate) fn reject_record_into_scalar(
        &self,
        e: &crate::ir::Expr,
        what: &str,
    ) -> Result<(), LowerError> {
        match self.record_id_of_expr(e) {
            Some(rid) => Err(LowerError::Invalid(format!(
                "{what} is a scalar and the value assigned to it is a `{}`",
                self.ctx.records[rid.index()].name
            ))),
            None if self.bool_expr_has_invalid_record_operand(e) => Err(LowerError::Invalid(
                format!("{what} is scalar but its value contains an invalid record composition"),
            )),
            None if matches!(self.expr_type(e), Some(IrType::String)) => Err(LowerError::Invalid(
                format!("{what} is numeric or boolean and cannot be assigned a `String` value"),
            )),
            None => Ok(()),
        }
    }

    /// Each argument of a component-method call must match its
    /// parameter's type. The lambda renders as
    /// `<Comp>_<method>(Comp&, uint64_t)` or `(Comp&, <Record>)`, and
    /// handing it the other kind is "no match for call to ..." in both
    /// backends — measured on a scalar parameter given a record, and a
    /// record parameter given a scalar and given a different record.
    ///
    /// Arity IS checked here, first. The comment that used to sit in
    /// this spot claimed a wrong count was "a separate diagnostic" —
    /// there was none, and `zip` silently stopped at the shorter side,
    /// so an under-supplied call disabled the type check on every
    /// parameter past the last supplied one. Both backends refuse the
    /// wrong-arity call, so it is `Invalid`.
    pub(crate) fn check_component_call_args(
        &self,
        component: crate::ir::ComponentId,
        method: &str,
        args: &[crate::ir::Expr],
        source_args: &[CallArg],
    ) -> Result<(), LowerError> {
        let Some(m) = self.ctx.components[component.index()].method(method) else {
            return Ok(());
        };
        let comp_name = &self.ctx.components[component.index()].name;
        if args.len() != m.param_tys.len() {
            return Err(LowerError::Invalid(format!(
                "component method `{comp_name}.{method}` takes {} argument(s), call passes {}",
                m.param_tys.len(),
                args.len()
            )));
        }
        for (i, (a, ty)) in args.iter().zip(m.param_tys.iter()).enumerate() {
            let pname = m
                .param_names
                .get(i)
                .cloned()
                .unwrap_or_else(|| format!("#{}", i + 1));
            // `param_tys` already carries the schema's `TSeq<T>` as a
            // `RecordSeq`/`Seq`, so reading it through `check_slot_ir`
            // rather than collapsing it to "record or not" is what lets
            // `k.feed(1)` on a `TSeq<Beat>` parameter be rejected at all
            // — and stops the `Beat` case from being told the slot takes
            // a non-record value.
            if let Err(error) = self.check_slot_ir(
                a,
                ty,
                &format!("parameter `{pname}` of `{comp_name}.{method}`"),
            ) {
                let source = match &source_args[i] {
                    CallArg::Expr(expr) | CallArg::Named { value: expr, .. } => expr,
                };
                self.record_error_span(source.span);
                return Err(error);
            }
        }
        Ok(())
    }

    /// A value entering a TYPED SLOT — a queue element, a method
    /// parameter, an event payload — must match that slot's type.
    ///
    /// `want` is the slot's record, or `None` for a scalar slot. Both
    /// directions are wrong and both were open: a record into a scalar
    /// slot, and a scalar (or a DIFFERENT record) into a record slot.
    ///
    /// This is the assignment rule at the other half of the surface.
    /// Every combination was measured on both backends, and only the
    /// matching one compiles — for instance on a `queue<Beat>`,
    /// `q.push(b)` compiles while `q.push(1)` gets "cannot convert
    /// 'long unsigned int' to 'Beat'" and `q.push(o)` "cannot convert
    /// 'Other' to 'Beat'". So `Invalid` throughout: no backend runs any
    /// of them, and there is nothing for a future TB-IR to implement.
    ///
    /// For a slot that is a sequence rather than a record-or-scalar, use
    /// `check_slot_ir`: this spelling would describe a `TSeq<Beat>`
    /// parameter as taking "a non-record value", which is false.
    pub(crate) fn check_slot_type(
        &self,
        value: &crate::ir::Expr,
        want: Option<crate::ir::RecordId>,
        what: &str,
    ) -> Result<(), LowerError> {
        self.check_slot_shape(value, Slot::of_record(want), what)
    }

    /// `check_slot_type` for a slot whose declared `IrType` is in hand —
    /// the method-parameter positions, where the declaration may name a
    /// `TSeq<T>` as well as a record or a scalar.
    pub(crate) fn check_slot_ir(
        &self,
        value: &crate::ir::Expr,
        want: &IrType,
        what: &str,
    ) -> Result<(), LowerError> {
        self.check_slot_shape(value, Slot::of_ir(want), what)?;
        if let (IrType::Seq(expected), Some(IrType::Seq(actual))) = (want, self.expr_type(value)) {
            if !crate::ir::sequence_element_compatible(expected, &actual) {
                return Err(LowerError::Invalid(format!(
                    "{what} takes {want:?} and was given {:?}",
                    IrType::Seq(actual)
                )));
            }
        }
        Ok(())
    }

    fn check_slot_shape(
        &self,
        value: &crate::ir::Expr,
        want: Slot,
        what: &str,
    ) -> Result<(), LowerError> {
        // A record-valued operand under an operator that does not
        // PRODUCE a record — `s.obs(b + 1)`, or a ternary whose arms name
        // different records. `expr_type` propagates its operand's type
        // through `Binary`/`Unary`/`Ternary` without asking whether the
        // operator preserves record-ness, while `record_id_of_expr` does
        // ask (its ternary arm requires both arms to name the SAME
        // record). So the two disagreeing is not noise — it is exactly
        // the signature of a malformed record expression, and reading
        // the value's shape off `expr_type` alone made the diagnostic
        // assert that `b + 1` IS a `Beat`. That is the same absence
        // dressed as a claim this rule exists to stop, mirrored onto the
        // value side.
        //
        // Measured on both backends with a compiling control
        // (`s.obs(b)`): `s.obs(b + 1)` gives "no match for `operator+`
        // (operand types are `Beat` and `int`)" and the mismatched
        // ternary "operands to `?:` have different types `Beat` and
        // `Other`", from v1 and tbir alike. No backend runs it.
        if self.record_id_of_expr(value).is_none()
            && self.bool_expr_has_invalid_record_operand(value)
        {
            return Err(LowerError::Invalid(format!(
                "{what} was given a record-valued operand in a position that does not \
                 produce a record (an arithmetic or bitwise operator, or a `?:` whose \
                 arms name different records)"
            )));
        }
        let got = self.slot_shape_of(value);
        if matches!(got, Slot::String) != matches!(want, Slot::String) {
            return Err(LowerError::Invalid(format!(
                "{what} takes {} and was given {}",
                self.slot_name(want),
                self.slot_name(got)
            )));
        }
        if got == want || !want.known() || !got.known() {
            return Ok(());
        }
        Err(LowerError::Invalid(format!(
            "{what} takes {} and was given {}",
            self.slot_name(want),
            self.slot_name(got)
        )))
    }

    /// The slot shape a lowered value presents. `record_id_of_expr`
    /// answers the record question on its own terms; everything else is
    /// read off the value's `IrType`, and a type this compiler could not
    /// infer stays `Unknown` rather than being called a scalar. An
    /// untyped local is the single most common way a correct program
    /// reached the old `Scalar` fallback and got rejected for it.
    fn slot_shape_of(&self, value: &crate::ir::Expr) -> Slot {
        if let Some(rid) = self.record_id_of_expr(value) {
            return Slot::Record(rid);
        }
        // A literal is a scalar whatever its `ty` says. Bare integer
        // literals carry `ty: Unknown` (the width is inferred at the
        // use site), so reading their shape off `expr_type` alone would
        // make `q.push(1)` into a `queue<Beat>` unknown — and that cell
        // is the one this whole family started from.
        if matches!(value, crate::ir::Expr::StringLiteral(_)) {
            return Slot::String;
        }
        if matches!(
            value,
            crate::ir::Expr::Literal { .. } | crate::ir::Expr::WideLiteral(_)
        ) {
            return Slot::Scalar;
        }
        match self.expr_type(value) {
            // UNREACHABLE from the one caller, and kept so the
            // condition has one verdict everywhere it is written.
            // `record_id_of_expr` is the authority on records and has
            // already said no by the time this runs, so a `Record` here
            // is the two sources disagreeing — and `check_slot_shape`
            // turns that disagreement into a rejection before it calls
            // this. Confirmed by mutation: deleting this arm fails no
            // test. It stays because the alternative is a line that
            // silently re-asserts the record-ness the caller just
            // refused, if the order of those two ever changes.
            Some(IrType::Record(_)) => Slot::Unknown,
            Some(ty) => Slot::of_ir(&ty),
            None => Slot::Unknown,
        }
    }

    fn slot_name(&self, s: Slot) -> String {
        match s {
            Slot::Record(rid) => format!("a `{}`", self.ctx.records[rid.index()].name),
            Slot::Seq(Some(rid)) => {
                format!("a `TSeq<{}>`", self.ctx.records[rid.index()].name)
            }
            Slot::Seq(None) => "a scalar `TSeq`".to_string(),
            Slot::FixedVec => "a fixed-vector value".to_string(),
            Slot::String => "a `String` value".to_string(),
            Slot::Scalar => "a non-record value".to_string(),
            // Unreachable: `check_slot_shape` returns `Ok` before
            // building a message when either side is `Unknown`.
            Slot::Unknown => "a value of unknown type".to_string(),
        }
    }

    /// `check_slot_type` for a queue element.
    pub(crate) fn check_queue_push(
        &self,
        value: &crate::ir::Expr,
        elem: &crate::ir::QueueElem,
        what: &str,
    ) -> Result<(), LowerError> {
        if matches!(
            elem,
            crate::ir::QueueElem::FixedVec { .. } | crate::ir::QueueElem::List { .. }
        ) {
            let expected = elem.ir_type();
            let actual = self.expr_type(value);
            if actual.as_ref() == Some(&expected) {
                return Ok(());
            }
            return Err(LowerError::Invalid(format!(
                "{what} holds {expected:?}, but the pushed value is {}",
                actual
                    .map(|ty| format!("{ty:?}"))
                    .unwrap_or_else(|| "not a typed aggregate value".to_string())
            )));
        }

        let want = match elem {
            crate::ir::QueueElem::Record(rid) => Some(*rid),
            crate::ir::QueueElem::Scalar { .. }
            | crate::ir::QueueElem::FixedVec { .. }
            | crate::ir::QueueElem::List { .. } => None,
        };
        self.check_slot_type(value, want, what)?;

        let crate::ir::QueueElem::Scalar { ty: expected } = elem else {
            return Ok(());
        };
        if super::exprs::expr_is_untyped_literal(value) {
            return self.check_literal_store_fits(value, expected, what);
        }
        if let IrType::UInt(Some(dest_width)) | IrType::SInt(Some(dest_width)) = expected {
            self.check_arch_result_width(value, *dest_width, what)?;
        }
        let actual = match value {
            crate::ir::Expr::Literal {
                value,
                ty: IrType::Unknown,
            } => Some(IrType::UInt(Some((64 - value.leading_zeros()).max(1)))),
            _ => self.scalar_assignment_type(value),
        };
        let Some(actual) = actual else {
            return self.check_literal_store_fits(value, expected, what);
        };
        if queue_scalar_assignment_compatible(expected, &actual) {
            return self.check_literal_store_fits(value, expected, what);
        }

        let scalar_shape = |ty: &IrType| match ty {
            IrType::UInt(Some(width)) => Some((*width, false)),
            IrType::SInt(Some(width)) => Some((*width, true)),
            _ => None,
        };
        if let (Some((dest_width, dest_signed)), Some((src_width, src_signed))) =
            (scalar_shape(expected), scalar_shape(&actual))
        {
            if dest_signed != src_signed {
                return Err(LowerError::Invalid(format!(
                    "{what} holds an {} {dest_width}-bit value, but the pushed value is {} \
                     {src_width}-bit. Signedness must match — relabel the value explicitly with \
                     `as {}<{src_width}>`.",
                    if dest_signed { "signed" } else { "unsigned" },
                    if src_signed { "signed" } else { "unsigned" },
                    if dest_signed { "sint" } else { "uint" },
                )));
            }
            if src_width > dest_width {
                return Err(LowerError::Invalid(format!(
                    "the value pushed into {what} is {src_width}-bit, but the queue holds \
                     {dest_width}-bit values, so the push narrows. Truncate the value explicitly \
                     before pushing it or widen the queue element type."
                )));
            }
        }
        Err(LowerError::Invalid(format!(
            "{what} holds {expected:?}, but the pushed value is {actual:?}"
        )))
    }

    /// Directional assignment compatibility for a write into a
    /// DECLARED SCALAR STATE FIELD, whoever owns it.
    ///
    /// Written for data-only scoreboard fields and now shared with
    /// method-bearing component fields, which reached no width or
    /// signedness check at all. `value : uint<65>` written from a
    /// `uint<129>` shares the `_harc_u128` carrier, so C++ accepted the
    /// assignment and the bits above 65 stayed live in storage with no
    /// diagnostic anywhere — issue #642's "required negative
    /// assignment". `reject_wide_narrowing_into` cannot see that pair:
    /// it only judges `HarcWide<N>` operands past 128 bits.
    ///
    /// Sharing the function rather than copying its policy is the
    /// point. A `sint<8>` refused on a scoreboard field and accepted on
    /// a component field is one language with two rules, and the
    /// over-width LITERAL arm below (`f = 256` into `uint<8>`) is
    /// exactly the kind of case a second copy forgets.
    ///
    /// `what` is rendered verbatim and names the destination
    /// ("scoreboard field `narrow`", "component field `state.value`").
    pub(super) fn check_owner_scalar_field_write(
        &self,
        value: &crate::ir::Expr,
        expected: &IrType,
        what: &str,
    ) -> Result<(), LowerError> {
        if super::exprs::expr_is_untyped_literal(value) {
            return self.check_literal_store_fits(value, expected, what);
        }
        if let IrType::UInt(Some(dw)) | IrType::SInt(Some(dw)) = expected {
            self.check_arch_result_width(value, *dw, what)?;
        }
        self.check_owner_scalar_field_write_declared(value, expected, what)?;
        self.check_literal_store_fits(value, expected, what)
    }

    /// aggregates-1 (R16 hunt 1): a scalar write into a declared-type
    /// slot of an aggregate — a record or transaction field, a `Vec`
    /// element — gets the same signedness/narrowing rules as a typed
    /// `let`. These slots used to accept `r.h = a` for a `uint<16>` `a`
    /// into a `uint<8>` field, or a `sint` into a `uint` field, silently.
    fn check_aggregate_scalar_slot_write(
        &self,
        value: &crate::ir::Expr,
        slot: &IrType,
        what: &str,
    ) -> Result<(), LowerError> {
        if !matches!(slot, IrType::UInt(_) | IrType::SInt(_)) {
            return Ok(());
        }
        if super::exprs::expr_is_untyped_literal(value) {
            return self.check_literal_store_fits(value, slot, what);
        }
        if let IrType::UInt(Some(dw)) | IrType::SInt(Some(dw)) = slot {
            self.check_arch_result_width(value, *dw, what)?;
        }
        self.check_owner_scalar_field_write_declared(value, slot, what)?;
        self.check_literal_store_fits(value, slot, what)
    }

    fn check_owner_scalar_field_write_declared(
        &self,
        value: &crate::ir::Expr,
        expected: &IrType,
        what: &str,
    ) -> Result<(), LowerError> {
        // A non-negative untyped literal into a SIGNED field takes the
        // field's signedness, as it does for a typed `let`; it only has to
        // fit the field's non-negative range. Typing it as `uint<bits>`
        // refused every such write with a meaningless `as sint<bits>` hint
        // (components-2).
        if let (
            crate::ir::Expr::Literal {
                value: lit,
                ty: IrType::Unknown,
            },
            IrType::SInt(Some(dw)),
        ) = (value, expected)
        {
            let bits = 64 - lit.leading_zeros();
            if bits < *dw {
                return Ok(());
            }
            // `bits >= dw` with `bits <= 64`, so `dw <= 64` here.
            return Err(LowerError::Invalid(format!(
                "the literal {lit} does not fit {what}, declared `sint<{dw}>` (largest \
                 positive value is {}).",
                (1u64 << (dw - 1)) - 1
            )));
        }
        let actual = match value {
            crate::ir::Expr::Literal {
                value,
                ty: IrType::Unknown,
            } => Some(IrType::UInt(Some((64 - value.leading_zeros()).max(1)))),
            _ => match self.arch_composed_type(value) {
                Some((w, true)) => Some(IrType::SInt(Some(w))),
                Some((w, false)) => Some(IrType::UInt(Some(w))),
                None => self.scalar_assignment_type(value),
            },
        };
        let Some(actual) = actual else {
            return Ok(());
        };
        if queue_scalar_assignment_compatible(expected, &actual) {
            return Ok(());
        }
        let scalar_shape = |ty: &IrType| match ty {
            IrType::UInt(Some(width)) => Some((*width, false)),
            IrType::SInt(Some(width)) => Some((*width, true)),
            _ => None,
        };
        if let (Some((dest_width, dest_signed)), Some((src_width, src_signed))) =
            (scalar_shape(expected), scalar_shape(&actual))
        {
            if dest_signed != src_signed {
                return Err(LowerError::Invalid(format!(
                    "{what} is {} {dest_width}-bit state, but the assigned value is {} \
                     {src_width}-bit. Signedness must match — relabel the value explicitly with \
                     `as {}<{src_width}>`.",
                    if dest_signed { "signed" } else { "unsigned" },
                    if src_signed { "signed" } else { "unsigned" },
                    if dest_signed { "sint" } else { "uint" },
                )));
            }
            // The narrowing verdict rests only on a DECLARED source
            // width. When the width was manufactured from a widthless
            // leaf (`seen + N` for a file-scope `const N`, a widthless
            // DUT-port read, a dynamic bit-slice), `scalar_assignment_
            // type` reports the 64-bit host-ABI placeholder, and
            // flagging that against a narrower field is a false positive
            // with no honest source fix. `n = n + v[0][1]` on a
            // declared `uint<128>` element is judged and refused as
            // before — that width is real (harc#658).
            if src_width > dest_width && !self.rhs_width_manufactured(value) {
                return Err(LowerError::Invalid(format!(
                    "assignment of a {src_width}-bit value to {what}, declared {dest_width} \
                     bits, narrows. Widths must not shrink implicitly — truncate the value \
                     explicitly or widen the field declaration."
                )));
            }
            // Two scalars, signedness agrees, width fits (or is
            // manufactured): compatible. Reaching here means
            // `queue_scalar_assignment_compatible` already said the pair
            // was not trivially compatible, so only a manufactured-width
            // narrowing lands here as `Ok`; every real narrowing errored
            // above.
            return Ok(());
        }
        Err(LowerError::Invalid(format!(
            "{what} is declared {expected:?}, but the assigned value is {actual:?}"
        )))
    }

    /// The verdict for a whole-record assignment whose RHS did not type
    /// to the destination's record.
    ///
    /// Always `Invalid` — but only because every RHS shape that reaches
    /// here now types DEFINITIVELY. The first version of this guard
    /// read `record_id_of_expr`, whose `None` meant two different
    /// things: an expression that is not a record (a literal, an
    /// arithmetic result), and one this context could not type. That
    /// made `drv.rec = src.cur` — a whole-record copy from a
    /// record-typed component field, which BOTH backends compile — a
    /// type error. The second version kept an escape hatch for the
    /// shapes it could not type, which promised `--codegen v1` for
    /// `b = src.n` and `b = count`, which v1 cannot compile either.
    ///
    /// The fix is upstream of the verdict: `record_id_of_expr` now
    /// types every record-carrying shape (`component_field_record`
    /// walks a dotted component-field path three-valued, `Ternary`
    /// resolves to its arms' common record), so a `None` here really
    /// does mean "not a record".
    fn record_assign_mismatch(
        &self,
        e: &crate::ir::Expr,
        want: crate::ir::RecordId,
        what: String,
        hint: &str,
    ) -> LowerError {
        let want_name = &self.ctx.records[want.index()].name;
        let got = match self.record_id_of_expr(e) {
            Some(other) => format!("a `{}`", self.ctx.records[other.index()].name),
            None => "not a record".to_string(),
        };
        LowerError::Invalid(format!(
            "{what}: it is a `{want_name}` and the value assigned to it is {got} — {hint}"
        ))
    }

    fn lower_assign(
        &mut self,
        target: &crate::ast::Expr,
        value: &crate::ast::Expr,
    ) -> Result<(), LowerError> {
        self.reject_inactive_target_state_root(target)?;
        if matches!(&*value.kind, ExprKind::Ref(_)) && self.lower_component_sub_assign(target, value)? {
            return Ok(());
        }
        // Scoreboard value write. Resolve this before generic component
        // paths: data-only scoreboard bindings are structural owners too,
        // but their value schema lives in `ScoreboardSchema`.
        if let ExprKind::Field { target: ft, name } = &*target.kind {
            if let Some((sb, field, nested_path)) = self.scoreboard_root(ft) {
                let scalar = self.scoreboard_scalar_field(sb, &name.name)?;
                let expected = self.scoreboard_scalar_type(sb, &name.name)?;
                let e = if let IrType::FixedVec { elem, len } = &expected {
                    self.whole_vec_copy_rhs((*len, (**elem).clone()), value)?
                        .ok_or_else(|| {
                            LowerError::Invalid(format!(
                                "scoreboard fixed-vector field `{}` requires a matching Vec value",
                                name.name
                            ))
                        })?
                } else {
                    self.lower_expr_no_ports(value)?
                };
                match expected {
                    IrType::Record(record) => {
                        if self.record_id_of_expr(&e) != Some(record) {
                            return Err(self.record_assign_mismatch(
                                &e,
                                record,
                                format!("scoreboard record field `{}`", name.name),
                                "assign a value of the same record type",
                            ));
                        }
                    }
                    IrType::FixedVec { .. } => {}
                    _ => {
                        self.reject_record_into_scalar(
                            &e,
                            &format!("scoreboard field `{}`", name.name),
                        )?;
                        self.check_owner_scalar_field_write(
                            &e,
                            &expected,
                            &format!("scoreboard field `{}`", name.name),
                        )?;
                    }
                }
                self.push(Stmt::ScoreboardOp {
                    sb,
                    field,
                    op: crate::ir::ScoreboardOp::ScalarWrite { scalar, value: e },
                    nested_path,
                });
                return Ok(());
            }
        }
        if let Some(port) = self.as_port_ref(target)? {
            // Writing a read-only `probe` is a hard error: only a
            // `probe force` declaration opts into the SV procedural-force
            // write path. Point the user at the `force` modifier (mirrors
            // v1's `emit_signal_assignment` read-only-probe rejection).
            if matches!(port.access, crate::ir::PortAccess::Probe) {
                return Err(LowerError::Invalid(format!(
                    "write to `dut.{}`: read-only probe — declare with \
                     `probe force` to enable fault injection",
                    port.port_path.join("."),
                )));
            }
            let e = self.lower_expr(value)?; // ports allowed in DutWrite values
            let e = self.hoist_transactor_calls(e);
            self.reject_record_into_scalar(&e, &format!("`dut.{}`", port.port_path.join(".")))?;
            self.push(Stmt::DutWrite(port, e));
            return Ok(());
        }
        // Bus-bound signal write: `axil.aw.valid = 1`.
        if let Some(port) = self.as_bus_port_ref(target)? {
            let e = self.lower_expr(value)?;
            let e = self.hoist_transactor_calls(e);
            self.reject_record_into_scalar(&e, &format!("`{}`", port.port_path.join(".")))?;
            self.push(Stmt::DutWrite(port, e));
            return Ok(());
        }
        // Constant-lane DUT port write: `dut.lane_id_in[1] = 9`.
        if let Some(port) = self.as_lane_port_ref(target)? {
            let e = self.lower_expr(value)?;
            let e = self.hoist_transactor_calls(e);
            self.reject_record_into_scalar(&e, &format!("`{}`", port.port_path.join(".")))?;
            self.push(Stmt::DutWrite(port, e));
            return Ok(());
        }
        // Scalar testbench field write: `_tb.expected = 3`.
        if let Some(field) = self.as_tb_scalar_field(target) {
            let e = self.lower_expr_no_ports(value)?;
            self.reject_record_into_scalar(&e, &format!("testbench field `{field}`"))?;
            if let Some(expected) = self.ctx.tb_scalar_fields.get(&field) {
                self.check_owner_scalar_field_write(
                    &e,
                    expected,
                    &format!("testbench field `{field}`"),
                )?;
            }
            self.reject_wide_narrowing_into(
                self.ctx.tb_scalar_fields.get(&field).cloned(),
                &e,
                &format!("testbench field `{field}`"),
            )?;
            self.push(Stmt::TbFieldWrite { field, value: e });
            return Ok(());
        }
        // Scalar testbench host state (`expected_checks = ...`) and
        // promoted test-scope lets write the shared `_tb` cell. Locals
        // shadow; free helpers stay fenced by the capture-scope helper.
        if let crate::ast::ExprKind::Ident(id) = &*target.kind {
            if self.lookup(&id.name).is_none() {
                if let Some(field) = self.tb_scalar_field_in_capture_scope(&id.name) {
                    // A fixed-vector host field is scalar-shaped storage but
                    // a whole-`Vec` value; a bare whole-`Vec` write is not a
                    // scalar field write. Element writes (`mem[i] = v`) take
                    // the indexed lane; fall through so a whole-`Vec` write
                    // is refused rather than mis-lowered.
                    if !matches!(
                        self.ctx.tb_scalar_fields.get(&field),
                        Some(IrType::FixedVec { .. })
                    ) {
                        let e = self.lower_expr_no_ports(value)?;
                        self.reject_record_into_scalar(&e, &format!("testbench field `{field}`"))?;
                        if let Some(expected) = self.ctx.tb_scalar_fields.get(&field) {
                            self.check_owner_scalar_field_write(
                                &e,
                                expected,
                                &format!("testbench field `{field}`"),
                            )?;
                        }
                        self.push(Stmt::TbFieldWrite { field, value: e });
                        return Ok(());
                    }
                }
            }
        }
        // Subfield write of a bound-to target responder's whole-record
        // state field: `last.addr = addr` (responder body) /
        // `responder.last.addr = ...` (test). Checked before the whole-
        // record `as_transactor_state` write lane, which only fires when
        // there is no further subfield.
        let state_record_chain = if matches!(&*target.kind, ExprKind::Field { .. }) {
            self.as_transactor_state_record_field(target)?
        } else {
            None
        };
        if let Some(mut chain) = state_record_chain {
            chain.mid_indices = chain
                .mid_indices
                .into_iter()
                .map(|(position, index)| (position, self.hoist_ports(index)))
                .collect();
            chain.leaf_index = chain.leaf_index.map(|index| self.hoist_ports(index));
            if let IrType::Seq(elem) = &chain.leaf_ty {
                let dotted = format!("{}.{}", chain.field, chain.path.join("."));
                let rhs = crate::ir::value_abi_class(elem)
                    .map(|class| self.whole_seq_copy_rhs(class, value))
                    .transpose()?
                    .flatten();
                let Some(rhs) = rhs else {
                    return Err(not_implemented(
                        &format!("a whole-list write of record state field `{dotted}` with a non-matching RHS"),
                        "assign a whole dynamic list with the same element ABI",
                        V1Status::EmitsUncompilable,
                    ));
                };
                self.push(Stmt::TransactorStateRecordFieldWrite {
                    instance: chain.instance,
                    field: chain.field,
                    path: chain.path,
                    mid_indices: chain.mid_indices,
                    index: chain.leaf_index,
                    value: rhs,
                });
                return Ok(());
            }
            if let Some(len) = chain.leaf_vec_len {
                let dotted = format!("{}.{}", chain.field, chain.path.join("."));
                // A matching-shape copy lowers, as it does in the other
                // two lanes: v1 emits `target.ba.data = target.bb.data;`
                // and g++ accepts it (measured, 0 errors), so refusing
                // it was a gap rather than a subset boundary. "Matching"
                // is the neutral value ABI class — which
                // makes `Vec<uint<8>, 4> = Vec<uint<32>, 4>` a copy too,
                // exactly as v1 renders it.
                let rhs = self.whole_vec_copy_rhs((len, chain.leaf_ty.clone()), value)?;
                let Some(rhs) = rhs else {
                    // What is left is uniformly uncompilable under v1,
                    // measured: a length mismatch and a scalar RHS each
                    // give "no match for `operator=`" on the
                    // `std::array` member. The `--codegen v1` this used
                    // to promise was a dead end.
                    return Err(not_implemented(
                        &format!(
                            "a whole-`Vec` write of record state field `{dotted}` \
                             with a non-matching RHS"
                        ),
                        // Real names: this detail was a plain string, so
                        // `{field}.{vec}` printed the braces at the user.
                        format!("assign the field element-wise (`{dotted}[i] = ...`)"),
                        V1Status::EmitsUncompilable,
                    ));
                };
                self.push(Stmt::TransactorStateRecordFieldWrite {
                    instance: chain.instance,
                    field: chain.field,
                    path: chain.path,
                    mid_indices: chain.mid_indices,
                    index: chain.leaf_index,
                    value: rhs,
                });
                return Ok(());
            }
            let e = self.lower_expr_no_ports(value)?;
            self.reject_record_into_scalar(
                &e,
                &format!("`{}.{}`", chain.field, chain.path.join(".")),
            )?;
            self.check_aggregate_scalar_slot_write(
                &e,
                &chain.leaf_ty,
                &format!("`{}.{}`", chain.field, chain.path.join(".")),
            )?;
            self.push(Stmt::TransactorStateRecordFieldWrite {
                instance: chain.instance,
                field: chain.field,
                path: chain.path,
                mid_indices: chain.mid_indices,
                index: chain.leaf_index,
                value: e,
            });
            return Ok(());
        }
        // Test-scope write of a bound-to target responder's persistent
        // state field: `target.read_count = 0` (scalar) or a whole-record
        // copy `target.last = <same-typed record>`.
        if let Some((instance, field)) = self.as_transactor_state(target) {
            if let Some(crate::ir::StateFieldKind::FixedVec { ty }) = self
                .ctx
                .target_state
                .get(&instance)
                .and_then(|fields| fields.get(&field))
            {
                let IrType::FixedVec { elem, len } = ty else {
                    unreachable!("fixed-vector state kind carries a fixed-vector type")
                };
                let e = self.whole_vec_copy_rhs((*len, (**elem).clone()), value)?;
                let Some(e) = e else {
                    return Err(LowerError::Invalid(format!(
                        "`{instance}.{field}` requires a matching fixed-vector value"
                    )));
                };
                self.push(Stmt::TransactorStateWrite {
                    instance,
                    field,
                    value: e,
                });
                return Ok(());
            }
            let e = self.lower_expr_no_ports(value)?;
            // The SAME record-type check the bare-name lane below makes,
            // which this lane did not. Without it `drv.rec = 5` lowered,
            // verified and emitted `drv.rec = 5;` — as uncompilable as
            // v1's `_tb.drv.rec = 5;` ("no match for 'operator=', operand
            // types are 'Beat' and 'int'"). The bare-name spelling of the
            // same write was rejected, so the hole was reachable only
            // from test scope, which is where a user writes it.
            // The mirror of the same hole, one line away: a SCALAR
            // state field assigned a record. v1 emits `drv.st = b;` and
            // g++ refuses it ("cannot convert 'Beat' to 'uint64_t' in
            // assignment"); TB-IR lowered, verified and emitted the same
            // line.
            if self.target_state_record(&instance, &field).is_none() {
                if let Some(rid) = self.record_id_of_expr(&e) {
                    return Err(LowerError::Invalid(format!(
                        "`{instance}.{field}` is a scalar state field and the value \
                         assigned to it is a `{}`",
                        self.ctx.records[rid.index()].name
                    )));
                }
            }
            if let Some(crate::ir::StateFieldKind::Scalar { ty, .. }) = self
                .ctx
                .target_state
                .get(&instance)
                .and_then(|fields| fields.get(&field))
            {
                self.check_owner_scalar_field_write(
                    &e,
                    ty,
                    &format!("transactor state field `{instance}.{field}`"),
                )?;
            }
            if let Some(record) = self.target_state_record(&instance, &field) {
                if self.record_id_of_expr(&e) != Some(record) {
                    return Err(self.record_assign_mismatch(
                        &e,
                        record,
                        format!("`{instance}.{field}`"),
                        "assign a value of the same record type, or set the record fields \
                         individually (`<inst>.<field>.<sub> = ...`)",
                    ));
                }
            }
            self.push(Stmt::TransactorStateWrite {
                instance,
                field,
                value: e,
            });
            return Ok(());
        }
        // Event-driven transactor DUT bind (`drv.dut = dut` /
        // `env.drv.dut = dut`): the component's `Dut` handle field is bound
        // to the test DUT. Erased like the `TransactorSchema` DUT bind —
        // the on-handler body's `DutWrite`s already resolve to the test's
        // `dut` pointer (tbir's `port_signal` emits `dut->...`), so the
        // copy is cosmetic; v1 emits `_tb.drv.dut = dut;` with no
        // observable effect on a well-formed program.
        if self.lower_component_dut_bind(target, value)? {
            return Ok(());
        }
        if let Some((base, field, vec)) = self.as_component_vec_field(target)? {
            let rhs = self.whole_vec_copy_rhs((vec.len, vec.elem.clone()), value)?;
            let Some(rhs) = rhs else {
                let dotted = super::components::dotted_path(target)
                    .map(|path| path.join("."))
                    .unwrap_or_else(|| field.clone());
                return Err(not_implemented(
                    &format!(
                        "a whole-vector write to component field `{dotted}` with a non-matching RHS"
                    ),
                    format!("assign the field element-wise (`{dotted}[i] = ...`)"),
                    V1Status::EmitsUncompilable,
                ));
            };
            self.push(Stmt::ComponentFieldWrite {
                base,
                field,
                value: rhs,
            });
            return Ok(());
        }
        // Composite-component scalar/record-leaf field write — self-relative
        // inside a method body (`count = ...`) or a dotted path from a
        // test-scope component local (`env.src.current.value = ...`). Record
        // leaves must be claimed before whole-sub-component assignment:
        // otherwise that resolver mistakes `current` for a `Sub` receiver.
        if let Some(chain) = self.as_indexed_component_record_field(target)? {
            let index = self.hoist_ports(chain.index);
            if let IrType::Seq(elem) = &chain.leaf_ty {
                let rhs = crate::ir::value_abi_class(elem)
                    .map(|class| self.whole_seq_copy_rhs(class, value))
                    .transpose()?
                    .flatten();
                let Some(value) = rhs else {
                    return Err(not_implemented(
                        &format!(
                            "a whole-list write of indexed component record field `{}` with a non-matching RHS",
                            chain.field
                        ),
                        "assign a whole dynamic list with the same element ABI",
                        V1Status::EmitsUncompilable,
                    ));
                };
                self.push(Stmt::ComponentVecElementWrite {
                    base: chain.base,
                    field: chain.field,
                    index_pos: chain.index_pos,
                    index,
                    inner_index: None,
                    value,
                });
                return Ok(());
            }
            let value = self.lower_expr_no_ports(value)?;
            if let IrType::Record(record) = chain.leaf_ty {
                if self.record_id_of_expr(&value) != Some(record) {
                    return Err(self.record_assign_mismatch(
                        &value,
                        record,
                        format!("indexed component record field `{}`", chain.field),
                        "assign a value of the selected field's record type",
                    ));
                }
            } else {
                self.reject_record_into_scalar(
                    &value,
                    &format!("indexed component record field `{}`", chain.field),
                )?;
                self.check_aggregate_scalar_slot_write(
                    &value,
                    &chain.leaf_ty,
                    &format!("indexed component record field `{}`", chain.field),
                )?;
            }
            self.push(Stmt::ComponentVecElementWrite {
                base: chain.base,
                field: chain.field,
                index_pos: chain.index_pos,
                index,
                inner_index: None,
                value,
            });
            return Ok(());
        }
        if let Some(tgt) = self.as_component_field_target(target)? {
            let (base, field) = (tgt.base, tgt.field);
            if let Some(IrType::Seq(elem)) = &tgt.leaf_ty {
                let rhs = crate::ir::value_abi_class(elem)
                    .map(|class| self.whole_seq_copy_rhs(class, value))
                    .transpose()?
                    .flatten();
                let Some(rhs) = rhs else {
                    return Err(not_implemented(
                        &format!("a whole-list write of component record field `{}` with a non-matching RHS", tgt.dotted),
                        "assign a whole dynamic list with the same element ABI",
                        V1Status::EmitsUncompilable,
                    ));
                };
                self.push(Stmt::ComponentFieldWrite {
                    base,
                    field,
                    value: rhs,
                });
                return Ok(());
            }
            // A whole-`Vec` component record field takes a whole-`Vec`
            // read of the same `std::array<elem, N>` shape — the third
            // spelling of the copy the record-local and responder-state
            // lanes already lower. v1 emits
            // `self.a.data = self.b.data;` and g++ accepts it (0 errors,
            // measured), so refusing it was a gap.
            if let Some((len, elem)) = tgt.leaf_vec {
                let rhs = self.whole_vec_copy_rhs((len, elem), value)?;
                let Some(rhs) = rhs else {
                    // Everything else this arm covers has v1 emitting an
                    // assignment g++ refuses — `a.data = 5` gives "no
                    // match for `operator=` … `std::array<long unsigned
                    // int, 4>` and `int`", measured. The `--codegen v1`
                    // it used to promise was true only for the copy,
                    // which is no longer refused.
                    return Err(not_implemented(
                        &format!(
                            "a whole-`Vec` write of component record field `{}` with a non-matching RHS",
                            tgt.dotted
                        ),
                        format!("assign the field element-wise (`{}[i] = ...`)", tgt.dotted),
                        V1Status::EmitsUncompilable,
                    ));
                };
                self.push(Stmt::ComponentFieldWrite {
                    base,
                    field,
                    value: rhs,
                });
                return Ok(());
            }
            let e = self.lower_expr_no_ports(value)?;
            // A whole-record component field takes a record value. The
            // same rule as the transactor-state write above, at the
            // third spelling of it.
            match self.component_field_record(&base, &field) {
                Some(rid) => {
                    if self.record_id_of_expr(&e) != Some(rid) {
                        return Err(self.record_assign_mismatch(
                            &e,
                            rid,
                            format!("component record field `{field}`"),
                            "assign a value of the same record type, or set the record \
                             fields individually (`<comp>.<field>.<sub> = ...`)",
                        ));
                    }
                }
                // …and the mirror: a SCALAR component field taking a
                // record. Both directions of one rule; only the first
                // had a guard.
                None => {
                    self.reject_record_into_scalar(&e, &format!("component field `{field}`"))?;
                    // …and then the SCALAR-to-scalar direction, which
                    // had no guard at all. `host_state_scalar_type`
                    // resolves both a direct scalar field and a dotted
                    // record LEAF (`cur.w`) off the component schema —
                    // the same resolver the READ side uses, so a write
                    // cannot disagree with a read about what the
                    // destination holds. An unresolvable shape stays
                    // `Unknown`, which the check passes.
                    let dest = self
                        .host_state_scalar_type(&Expr::ComponentField {
                            base: base.clone(),
                            field: field.clone(),
                        })
                        .unwrap_or(IrType::Unknown);
                    // Only a destination PAST 64 BITS is judged, and
                    // No longer bounded to widths past 64 (harc#658).
                    // The bound existed because a widthless operand
                    // (an `on ev(t)` payload param, a file-scope const)
                    // manufactured a 64-bit result width, which flagged
                    // `seen = seen + t` — the counting idiom — as a
                    // narrowing into a ≤64-bit field. Payload params
                    // now carry their declared width, and
                    // `check_owner_scalar_field_write` skips a
                    // manufactured width outright, so the check is sound
                    // at every width and matches the data-only
                    // scoreboard rule.
                    self.check_owner_scalar_field_write(
                        &e,
                        &dest,
                        &format!("component field `{}`", tgt.dotted),
                    )?;
                }
            }
            self.push(Stmt::ComponentFieldWrite {
                base,
                field,
                value: e,
            });
            return Ok(());
        }
        // Composite-component whole-value copy of a sub-component. This
        // covers test-scope paths and method-local self/parameter copies;
        // lowering resolves and schema-checks both bases.
        if self.lower_component_sub_assign(target, value)? {
            return Ok(());
        }
        // RAL frontdoor register-level write: `regs.NAME = expr`.
        if self.try_lower_regblock_write(target, value)? {
            return Ok(());
        }
        // RAL frontdoor field-level write: `regs.REG.FIELD = expr`.
        if self.try_lower_regblock_subfield_write(target, value)? {
            return Ok(());
        }
        // RAL addrmap write: `chip.inst.REG[.FIELD] = expr`.
        if self.try_lower_addrmap_write(target, value)? {
            return Ok(());
        }
        // A write to a regblock binding that is NOT a known register
        // (`regs.FOO = ...` for an undeclared register) is out of
        // subset — reject precisely rather than fall through and
        // mis-lower.
        self.reject_out_of_subset_regblock_access(target, "write")?;
        self.reject_out_of_subset_addrmap_access(target, "write")?;
        if self.lower_transactor_dut_bind(target, value)? {
            return Ok(());
        }
        if let ExprKind::Ident(id) = &*target.kind {
            if let Some(local) = self.lookup(&id.name) {
                // `beats = MakeBeats()` — materialize a tseq generator into
                // an already-declared typed sequence local. Fresh-`let`
                // generator calls are handled by `lower_let`; this is the
                // declare-then-assign twin used by typed empty TSeq locals.
                // Unwrap parentheses just as the other value-returning call
                // lanes do, but keep the generator namespace check ahead of
                // generic expression lowering (which intentionally rejects
                // helper-shaped calls it cannot classify).
                let tseq_value = super::exprs::unparen_expr(value);
                if let ExprKind::Call { callee, args } = &*tseq_value.kind {
                    if let ExprKind::Ident(name) = &*callee.kind {
                        if let Some(actual) = self
                            .ctx
                            .tseqs
                            .get(&name.name)
                            .map(|(_, elem, _, _)| elem.seq_type())
                        {
                            let expected = self.local_type(local).clone();
                            if expected != actual {
                                return Err(LowerError::Invalid(format!(
                                    "local `{}` is declared {:?}, but tseq `{}` returns {:?}",
                                    id.name, expected, name.name, actual
                                )));
                            }
                            let call = self.lower_tseq_call(&name.name, args, tseq_value.span)?;
                            self.push(Stmt::Assign(local, call));
                            return Ok(());
                        }
                    }
                }
                // `v = pending.pop()` on a direct testbench scalar queue.
                // Unlike a generic expression, `pop()` is a mutating queue
                // operation and therefore lowers directly to a statement
                // whose destination is the already-declared local.
                if let ExprKind::Call { callee, args } = &*value.kind {
                    if let Some((field, method)) = self.as_tb_queue_call(callee) {
                        if method == "pop" {
                            queue_pop_takes_no_arguments(
                                &format!("testbench queue `{field}`"),
                                args,
                            )?;
                            let elem = self.tb_queue_elem(&field)?;
                            if matches!(elem, crate::ir::QueueElem::Scalar { .. }) {
                                let expected = self.local_type(local).clone();
                                let actual = elem.ir_type();
                                if !component_method_result_compatible(&expected, &actual) {
                                    return Err(LowerError::Invalid(format!(
                                        "local `{}` is declared {:?} and testbench queue \
                                         `{field}` yields {:?}",
                                        id.name, expected, actual
                                    )));
                                }
                                self.push(Stmt::TbQueuePop { field, dest: local });
                                return Ok(());
                            }
                        }
                    }
                }
                // `v = <component>.<queue>.pop()` into an existing scalar
                // local. Record-result assignment remains outside the shipped
                // component-queue surface; a fresh record-typed `let` is the
                // existing supported spelling.
                if let ExprKind::Call { callee, args } = &*value.kind {
                    if let Some((base, queue, method)) = self.as_component_queue_call(callee)? {
                        if method == "pop" {
                            queue_pop_takes_no_arguments(
                                &format!("component queue `{queue}`"),
                                args,
                            )?;
                            let elem = self.component_queue_elem(&base, &queue)?;
                            if matches!(elem, crate::ir::QueueElem::Scalar { .. }) {
                                let expected = self.local_type(local).clone();
                                let actual = elem.ir_type();
                                if !component_method_result_compatible(&expected, &actual) {
                                    return Err(LowerError::Invalid(format!(
                                        "local `{}` is declared {:?} and component queue \
                                         `{queue}` yields {:?}",
                                        id.name, expected, actual
                                    )));
                                }
                                self.push(Stmt::ComponentQueuePop {
                                    base,
                                    queue,
                                    dest: local,
                                });
                                return Ok(());
                            }
                        }
                    }
                }
                // NOTE: `x = bus.m(...)` (bus call into an existing
                // local) is deliberately NOT lowered — v1 supports bus
                // calls only in `let`-RHS and statement position, and
                // the reference surface is v1's. The value lowering
                // below rejects it with a precise message.
                // `v = sb.q.pop()` — pop into an existing local.
                if let Some((sb, field, queue, nested_path)) = self.as_scoreboard_pop(value)? {
                    let elem = self.scoreboard_queue_elem(sb, &queue)?;
                    // The mirror, first: a SCALAR local taking a
                    // RECORD element. v1 emits `x = _tb.sb.q.pop();`
                    // under a `uint64_t x` — "cannot convert 'Beat' to
                    // 'uint64_t' in assignment" — and so did tbir. The
                    // `let` spelling of this exact program is already
                    // rejected by `check_pop_let_type`; the assignment
                    // spelling was the unchecked lane.
                    if self.record_of_local(local).is_none() {
                        if let crate::ir::QueueElem::Record(rid) = &elem {
                            return Err(LowerError::Invalid(format!(
                                "local `{}` is a scalar and scoreboard queue `{queue}` \
                                 yields a `{}`",
                                id.name,
                                self.ctx.records[rid.index()].name
                            )));
                        }
                    }
                    if let Some(rid) = self.record_of_local(local) {
                        // Two very different programs under one arm.
                        // `queue<Beat>` popped into a `Beat` local is
                        // well typed, and v1 emits `b = _tb.sb.q.pop();`
                        // which compiles — a real escape hatch. Popping
                        // a `queue<uint<8>>` into the same local is a
                        // type error, and v1's identical line then gets
                        // "no match for 'operator=', operand types are
                        // 'Beat' and 'long unsigned int'".
                        if elem != crate::ir::QueueElem::Record(rid) {
                            return Err(LowerError::Invalid(format!(
                                "transaction local `{}` is a `{}`, and scoreboard queue \
                                 `{queue}` does not hold that record type",
                                id.name,
                                self.ctx.records[rid.index()].name
                            )));
                        }
                    }
                    let expected = self.local_type(local).clone();
                    let actual = elem.ir_type();
                    if !component_method_result_compatible(&expected, &actual) {
                        return Err(LowerError::Invalid(format!(
                            "local `{}` is declared {:?} and scoreboard queue `{queue}` \
                             yields {:?}",
                            id.name, expected, actual
                        )));
                    }
                    self.push(Stmt::ScoreboardOp {
                        sb,
                        field,
                        op: crate::ir::ScoreboardOp::QueuePop { queue, dest: local },
                        nested_path,
                    });
                    return Ok(());
                }
                // `v = pending.pop()` inside a target responder. Scalar
                // state queues support the same existing-local assignment
                // spelling as the other direct queue owners; record-result
                // assignment remains on its established fresh-`let` path.
                if let ExprKind::Call { callee, args } = &*value.kind {
                    if let Some((field, method)) = self.as_state_queue_call(callee) {
                        if method == "pop" {
                            queue_pop_takes_no_arguments(
                                &format!("target-state queue `{field}`"),
                                args,
                            )?;
                            let crate::ir::StateFieldKind::Queue { elem } =
                                self.target_state_fields[&field].clone()
                            else {
                                unreachable!("as_state_queue_call gated on the Queue kind");
                            };
                            if matches!(elem, crate::ir::QueueElem::Scalar { .. }) {
                                let expected = self.local_type(local).clone();
                                let actual = elem.ir_type();
                                if !component_method_result_compatible(&expected, &actual) {
                                    return Err(LowerError::Invalid(format!(
                                        "local `{}` is declared {:?} and target-state queue \
                                         `{field}` yields {:?}",
                                        id.name, expected, actual
                                    )));
                                }
                                self.push(Stmt::TransactorStateQueuePop {
                                    instance: String::new(),
                                    field,
                                    dest: local,
                                });
                                return Ok(());
                            }
                        }
                    }
                }
                // `v = responder.pending.pop()` at test scope: the same
                // scalar assignment operation with an already-resolved
                // persistent-state instance.
                if let ExprKind::Call { callee, args } = &*value.kind {
                    if let ExprKind::Field { target, name } = &*callee.kind {
                        if name.name == "pop" {
                            if let Some((instance, field, kind)) =
                                self.as_transactor_state_any(target)
                            {
                                if let crate::ir::StateFieldKind::Queue { elem } = kind {
                                    queue_pop_takes_no_arguments(
                                        &format!("target-state queue `{instance}.{field}`"),
                                        args,
                                    )?;
                                    if matches!(elem, crate::ir::QueueElem::Scalar { .. }) {
                                        let expected = self.local_type(local).clone();
                                        let actual = elem.ir_type();
                                        if !component_method_result_compatible(&expected, &actual) {
                                            return Err(LowerError::Invalid(format!(
                                                "local `{}` is declared {:?} and target-state \
                                                 queue `{instance}.{field}` yields {:?}",
                                                id.name, expected, actual
                                            )));
                                        }
                                        self.push(Stmt::TransactorStateQueuePop {
                                            instance,
                                            field,
                                            dest: local,
                                        });
                                        return Ok(());
                                    }
                                }
                            }
                        }
                    }
                }
                // `v = xact.method(...)` — call edge into an existing
                // local.
                if let ExprKind::Call { callee, args } = &*value.kind {
                    if let Some(call) = self.lower_transactor_call(callee, args, true)? {
                        if let Some(rid) = self.record_of_local(local) {
                            // Every method that reaches here returns a
                            // SCALAR: a record return type is refused
                            // upstream ("transactor method `<T>.<m>`
                            // return type"), so there is no well-typed
                            // program under this arm. v1 emits
                            // `b = Drv_get(_tb.drv);` and g++ refuses it
                            // ("operand types are 'Beat' and 'uint64_t'").
                            return Err(LowerError::Invalid(format!(
                                "transaction local `{}` is a `{}`, and a transactor method \
                                 returns a scalar",
                                id.name,
                                self.ctx.records[rid.index()].name
                            )));
                        }
                        if let Some(actual) = self.transactor_call_ret_ty(&call) {
                            let expected = self.local_type(local).clone();
                            self.check_string_types(
                                &expected,
                                &actual,
                                &format!("local `{}`", id.name),
                            )?;
                        }
                        self.push(Stmt::TransactorCall {
                            dest: Some(local),
                            call,
                        });
                        return Ok(());
                    }
                }
                let e = self.lower_expr_no_ports(value)?;
                // Whole-record assignment: only a same-typed record
                // value copies (`t = u`, `t = s.inner`, or a
                // `t = tbl.entries[i]` element read — C++ struct
                // assignment in both backends). Anything else would
                // otherwise surface as a verifier TypeMismatch (the
                // internal-bug channel) or a C++ compile error.
                match self.record_of_local(local) {
                    Some(rid) => {
                        if self.record_id_of_expr(&e) != Some(rid) {
                            // A type error rather than a subset gap: v1
                            // emits `b = o;` / `b = 5;` and g++ refuses
                            // both ("no match for 'operator='"). Nothing
                            // a future TB-IR could sensibly implement,
                            // and `--codegen v1` does not run it either.
                            return Err(self.record_assign_mismatch(
                                &e,
                                rid,
                                format!("transaction local `{}`", id.name),
                                "assign fields individually, or copy from a same-typed \
                                 transaction local",
                            ));
                        }
                    }
                    // …and the mirror. `x = b` on a scalar `x` reached
                    // the VERIFIER's `TypeMismatch`, which `main.rs`
                    // renders as "internal error: TB-IR failed
                    // verification after lowering" — a compiler-bug
                    // report for a program error. The comment above
                    // named that channel as the thing this guard exists
                    // to keep programs out of, in one direction only.
                    None if matches!(self.local_type(local), IrType::String) => {}
                    None => self.reject_record_into_scalar(&e, &format!("local `{}`", id.name))?,
                }
                if let Err(error) = self.check_string_assignment(
                    self.local_type(local),
                    &e,
                    &format!("local `{}`", id.name),
                ) {
                    self.record_error_span(value.span);
                    return Err(error);
                }
                self.check_scalar_assign_width(local, &e, &id.name, true)?;
                self.push(Stmt::Assign(local, e));
                return Ok(());
            }
            // Persistent state-field write inside a bound-to target
            // responder body (`read_count = read_count + 1`). The
            // instance is a placeholder filled at the test-binding stage.
            // Only a scalar field is bare-assignable; a queue field is
            // mutated via `.push`/`.pop` (rejected here).
            if let Some(kind) = self.target_state_fields.get(&id.name).cloned() {
                match kind {
                    crate::ir::StateFieldKind::Scalar { ty, .. } => {
                        let e = self.lower_expr_no_ports(value)?;
                        // The bare-name spelling of the write whose
                        // DOTTED spelling the mirror already guards.
                        // The polarity of the hole is reversed from the
                        // record direction — there the bare name was
                        // guarded and the dotted one was not — but it
                        // is the same one-lane-checked-one-not shape.
                        self.reject_record_into_scalar(&e, &format!("state field `{}`", id.name))?;
                        self.check_owner_scalar_field_write(
                            &e,
                            &ty,
                            &format!("state field `{}`", id.name),
                        )?;
                        self.push(Stmt::TransactorStateWrite {
                            instance: String::new(),
                            field: id.name.clone(),
                            value: e,
                        });
                        return Ok(());
                    }
                    // Bare whole-record copy (`last = beat`): the RHS must
                    // be a value of the SAME record type (a same-typed
                    // record local or a whole nested-record read). Emits a
                    // C++ struct copy via `TransactorStateWrite`. Reject any
                    // other RHS rather than emit a bad assignment.
                    crate::ir::StateFieldKind::Record { record } => {
                        let e = self.lower_expr_no_ports(value)?;
                        if self.record_id_of_expr(&e) != Some(record) {
                            // A type error, not a subset gap: v1 emits
                            // the assignment and g++ refuses it ("no
                            // match for 'operator=', operand types are
                            // 'Beat' and 'int'"), so no backend runs it
                            // and `--codegen v1` is no help. The
                            // test-scope spelling of this write is
                            // guarded by the same rule above.
                            return Err(self.record_assign_mismatch(
                                &e,
                                record,
                                format!("state field `{}`", id.name),
                                "assign a value of the same record type, or set the record \
                                 fields individually (`<field>.<sub> = ...`)",
                            ));
                        }
                        self.push(Stmt::TransactorStateWrite {
                            instance: String::new(),
                            field: id.name.clone(),
                            value: e,
                        });
                        return Ok(());
                    }
                    crate::ir::StateFieldKind::FixedVec { ty } => {
                        let IrType::FixedVec { elem, len } = &ty else {
                            unreachable!("fixed-vector state kind carries a fixed-vector type")
                        };
                        let e = self.whole_vec_copy_rhs((*len, (**elem).clone()), value)?;
                        let Some(e) = e else {
                            return Err(LowerError::Invalid(format!(
                                "state field `{}` requires a matching fixed-vector value",
                                id.name
                            )));
                        };
                        self.push(Stmt::TransactorStateWrite {
                            instance: String::new(),
                            field: id.name.clone(),
                            value: e,
                        });
                        return Ok(());
                    }
                    crate::ir::StateFieldKind::Queue { .. } => {
                        // Not a `--codegen v1` escape: v1 emits the bare
                        // assignment and g++ refuses "no match for
                        // `operator=` (`harc_rt::HarcQueue<...>` and int)"
                        // (measured). Mutate via the queue ops instead.
                        return Err(not_implemented(
                            &format!("bare assignment to the `queue` state field `{}`", id.name),
                            "mutate a queue state field via `.push(x)` / `.pop()`",
                            V1Status::EmitsUncompilable,
                        ));
                    }
                }
            }
            if self.in_check && self.ctx.test_scope_lets.contains(&id.name) {
                return Err(LowerError::Invalid(format!(
                    "internal error: promoted test-scope `let {}` escaped check-phase assignment lowering",
                    id.name
                )));
            }
            // Same as the read side: v1 emits `nosuchthing = 1;`
            // against an undeclared name.
            return Err(not_implemented(
                &format!("assignment to unknown name `{}`", id.name),
                "",
                V1Status::EmitsUncompilable,
            ));
        }
        // `t.field[i] = value` on a `Vec<T, N>` record field, at any nesting
        // depth (`s.a.b[i] = v`). Resolve the field chain, then lower the
        // index and value into an indexed `RecordFieldWrite`.
        if let ExprKind::Index { target: it, index } = &*target.kind {
            // `local[i][j] = value` on a nested fixed-vector local.
            if let ExprKind::Index {
                target: inner_target,
                index: outer_index,
            } = &*it.kind
            {
                if let ExprKind::Ident(id) = &*inner_target.kind {
                    if let Some(local) = self.lookup(&id.name) {
                        if let IrType::FixedVec { len, elem } = self.local_type(local).clone() {
                            if let IrType::FixedVec {
                                len: inner_len,
                                elem: inner_elem,
                            } = *elem
                            {
                                if !matches!(*inner_elem, IrType::FixedVec { .. }) {
                                    let outer = self.lower_expr_no_ports(outer_index)?;
                                    self.validate_numeric_expr(&outer, "outer local `Vec` index")?;
                                    super::exprs::check_literal_vec_index_bounds(
                                        &id.name, &outer, len,
                                    )?;
                                    let inner = self.lower_expr_no_ports(index)?;
                                    self.validate_numeric_expr(&inner, "inner local `Vec` index")?;
                                    super::exprs::check_literal_vec_index_bounds(
                                        &id.name, &inner, inner_len,
                                    )?;
                                    let value = self.lower_expr_no_ports(value)?;
                                    if let IrType::Record(expected) = *inner_elem {
                                        if self.record_id_of_expr(&value) != Some(expected) {
                                            return Err(self.record_assign_mismatch(
                                                &value,
                                                expected,
                                                format!(
                                                    "element of nested fixed-vector local `{}`",
                                                    id.name
                                                ),
                                                "assign a value of the vector element's record type",
                                            ));
                                        }
                                    } else {
                                        self.reject_record_into_scalar(
                                            &value,
                                            &format!(
                                                "element of nested fixed-vector local `{}`",
                                                id.name
                                            ),
                                        )?;
                                        self.check_aggregate_scalar_slot_write(
                                            &value,
                                            &inner_elem,
                                            &format!(
                                                "element of nested fixed-vector local `{}`",
                                                id.name
                                            ),
                                        )?;
                                    }
                                    self.push(Stmt::LocalVecElementWrite {
                                        local,
                                        index: outer,
                                        inner_index: Some(inner),
                                        value,
                                    });
                                    return Ok(());
                                }
                            }
                        }
                    }
                }
            }
            // `local[i] = value` on a fixed-vector local.
            if let ExprKind::Ident(id) = &*it.kind {
                if let Some(local) = self.lookup(&id.name) {
                    if let IrType::FixedVec { len, elem } = self.local_type(local).clone() {
                        let index = self.lower_expr_no_ports(index)?;
                        self.validate_numeric_expr(&index, "local `Vec` index")?;
                        super::exprs::check_literal_vec_index_bounds(&id.name, &index, len)?;
                        let value = self.lower_expr_no_ports(value)?;
                        if let IrType::Record(expected) = *elem {
                            if self.record_id_of_expr(&value) != Some(expected) {
                                return Err(self.record_assign_mismatch(
                                    &value,
                                    expected,
                                    format!("element of fixed-vector local `{}`", id.name),
                                    "assign a value of the vector element's record type",
                                ));
                            }
                        } else {
                            self.reject_record_into_scalar(
                                &value,
                                &format!("element of fixed-vector local `{}`", id.name),
                            )?;
                            self.check_aggregate_scalar_slot_write(
                                &value,
                                &elem,
                                &format!("element of fixed-vector local `{}`", id.name),
                            )?;
                        }
                        self.push(Stmt::LocalVecElementWrite {
                            local,
                            index,
                            inner_index: None,
                            value,
                        });
                        return Ok(());
                    }
                }
            }
            if let Some(selected) = self.as_transactor_state_fixed_vec_element(target)? {
                let mid_indices = selected
                    .mid_indices
                    .into_iter()
                    .map(|(position, index)| (position, self.hoist_ports(index)))
                    .collect();
                let index = self.hoist_ports(selected.index);
                let value = self.lower_expr_no_ports(value)?;
                match &selected.elem_ty {
                    IrType::Record(expected) => {
                        if self.record_id_of_expr(&value) != Some(*expected) {
                            return Err(self.record_assign_mismatch(
                                &value,
                                *expected,
                                format!("element of fixed-vector state field `{}`", selected.field),
                                "assign a value of the vector's declared record element type",
                            ));
                        }
                    }
                    expected => {
                        self.reject_record_into_scalar(
                            &value,
                            &format!("element of fixed-vector state field `{}`", selected.field),
                        )?;
                        self.check_owner_scalar_field_write(
                            &value,
                            expected,
                            &format!("element of fixed-vector state field `{}`", selected.field),
                        )?;
                    }
                }
                self.push(Stmt::TransactorStateRecordFieldWrite {
                    instance: selected.instance,
                    field: selected.field,
                    path: Vec::new(),
                    mid_indices,
                    index: Some(index),
                    value,
                });
                return Ok(());
            }
            if let Some(mut chain) = self.as_transactor_state_record_field(it)? {
                if matches!(chain.leaf_ty, IrType::Seq(_)) {
                    let dotted = format!("{}.{}", chain.field, chain.path.join("."));
                    return Err(super::exprs::dynamic_record_list_index(&dotted));
                }
                if let Some(previous) = chain.leaf_index.take() {
                    let Some(len) = chain.leaf_vec_len else {
                        return Err(not_implemented(
                            "indexing past a scalar responder record-state field",
                            "only nested `Vec<T, N>` layers are indexable",
                            V1Status::EmitsUncompilable,
                        ));
                    };
                    super::exprs::check_literal_vec_index_bounds(&chain.field, &previous, len)?;
                    chain.mid_indices.push((chain.path.len() - 1, previous));
                    match chain.leaf_ty {
                        IrType::FixedVec { len, ref elem } => {
                            chain.leaf_vec_len = Some(len);
                            chain.leaf_ty = (**elem).clone();
                        }
                        _ => chain.leaf_vec_len = None,
                    }
                }
                if let Some(len) = chain.leaf_vec_len {
                    chain.mid_indices = chain
                        .mid_indices
                        .into_iter()
                        .map(|(position, index)| (position, self.hoist_ports(index)))
                        .collect();
                    let idx = self.lower_expr_no_ports(index)?;
                    self.validate_numeric_expr(&idx, "record `Vec` index")?;
                    super::exprs::check_literal_vec_index_bounds(
                        &format!("{}.{}", chain.field, chain.path.join(".")),
                        &idx,
                        len,
                    )?;
                    let value = self.lower_expr_no_ports(value)?;
                    self.reject_record_into_scalar(
                        &value,
                        &format!(
                            "element of responder record state `{}.{}`",
                            chain.field,
                            chain.path.join(".")
                        ),
                    )?;
                    self.check_aggregate_scalar_slot_write(
                        &value,
                        &chain.leaf_ty,
                        &format!(
                            "element of responder record state `{}.{}`",
                            chain.field,
                            chain.path.join(".")
                        ),
                    )?;
                    chain.leaf_index = Some(idx);
                    self.push(Stmt::TransactorStateRecordFieldWrite {
                        instance: chain.instance,
                        field: chain.field,
                        path: chain.path,
                        mid_indices: chain.mid_indices,
                        index: chain.leaf_index,
                        value,
                    });
                    return Ok(());
                }
            }
            // `v[i][j] = x` — nested fixed-vector element write. The
            // assign target is `Index { Index { v, i }, j }`, so `it`
            // here is itself `v[i]`; resolve its inner target `v` to a
            // vec whose element is a scalar-leaf `FixedVec`, and carry
            // both indices. A deeper `FixedVec` leaf (triple nesting)
            // does not match — `v[i][j]` would still be a vector, and
            // writing a scalar into it falls through to the refusal.
            if let ExprKind::Index {
                target: inner_t,
                index: outer_idx,
            } = &*it.kind
            {
                if let Some((base, field, vec)) = self.as_component_vec_field(inner_t)? {
                    if let IrType::FixedVec {
                        len: inner_len,
                        elem: inner_elem,
                    } = &vec.elem
                    {
                        if !matches!(**inner_elem, IrType::FixedVec { .. }) {
                            let outer = self.lower_expr_no_ports(outer_idx)?;
                            self.validate_numeric_expr(&outer, "outer `Vec` index")?;
                            super::exprs::check_literal_component_vec_index_bounds(
                                &base, &field, &outer, vec.len,
                            )?;
                            let inner = self.lower_expr_no_ports(index)?;
                            self.validate_numeric_expr(&inner, "inner `Vec` index")?;
                            super::exprs::check_literal_component_vec_index_bounds(
                                &base, &field, &inner, *inner_len,
                            )?;
                            let value = self.lower_expr_no_ports(value)?;
                            if let IrType::Record(record) = **inner_elem {
                                if self.record_id_of_expr(&value) != Some(record) {
                                    return Err(self.record_assign_mismatch(
                                        &value,
                                        record,
                                        format!("element of nested `Vec` field `{field}`"),
                                        "assign a value of the vector element's record type",
                                    ));
                                }
                            } else {
                                self.reject_record_into_scalar(
                                    &value,
                                    &format!("element of nested `Vec` field `{field}`"),
                                )?;
                                self.check_aggregate_scalar_slot_write(
                                    &value,
                                    inner_elem,
                                    &format!("element of nested `Vec` field `{field}`"),
                                )?;
                            }
                            self.push(Stmt::ComponentVecElementWrite {
                                base,
                                field,
                                index_pos: 0,
                                index: outer,
                                inner_index: Some(inner),
                                value,
                            });
                            return Ok(());
                        }
                    }
                }
            }
            if let Some((base, field, vec)) = self.as_component_vec_field(it)? {
                let index = self.lower_expr_no_ports(index)?;
                self.validate_numeric_expr(&index, "component `Vec` index")?;
                super::exprs::check_literal_component_vec_index_bounds(
                    &base, &field, &index, vec.len,
                )?;
                let value = self.lower_expr_no_ports(value)?;
                if let IrType::Record(record) = vec.elem {
                    if self.record_id_of_expr(&value) != Some(record) {
                        return Err(self.record_assign_mismatch(
                            &value,
                            record,
                            format!("element of component `Vec` field `{field}`"),
                            "assign a value of the vector element's record type",
                        ));
                    }
                } else {
                    self.reject_record_into_scalar(
                        &value,
                        &format!("element of component `Vec` field `{field}`"),
                    )?;
                    self.check_aggregate_scalar_slot_write(
                        &value,
                        &vec.elem,
                        &format!("element of component `Vec` field `{field}`"),
                    )?;
                }
                self.push(Stmt::ComponentVecElementWrite {
                    base,
                    field,
                    index_pos: 0,
                    index,
                    inner_index: None,
                    value,
                });
                return Ok(());
            }
            // `mem[i][j] = v` — nested fixed-vector testbench-field element
            // write. `it` here is `mem[i]`; its inner target `mem` must be
            // a `Vec` whose element is a scalar-leaf `FixedVec` (triple
            // nesting does not match, mirroring the component lane).
            if let ExprKind::Index {
                target: inner_t,
                index: outer_idx,
            } = &*it.kind
            {
                if let Some((field, IrType::FixedVec { elem, len })) = self.as_tb_vec_field(inner_t)
                {
                    if let IrType::FixedVec {
                        len: inner_len,
                        elem: inner_elem,
                    } = &*elem
                    {
                        if !matches!(**inner_elem, IrType::FixedVec { .. }) {
                            let outer = self.lower_expr_no_ports(outer_idx)?;
                            self.validate_numeric_expr(&outer, "outer `Vec` index")?;
                            super::exprs::check_literal_tb_vec_index_bounds(&field, &outer, len)?;
                            let inner = self.lower_expr_no_ports(index)?;
                            self.validate_numeric_expr(&inner, "inner `Vec` index")?;
                            super::exprs::check_literal_tb_vec_index_bounds(
                                &field, &inner, *inner_len,
                            )?;
                            let value = self.lower_expr_no_ports(value)?;
                            self.reject_record_into_scalar(
                                &value,
                                &format!("element of nested testbench `Vec` field `{field}`"),
                            )?;
                            self.check_aggregate_scalar_slot_write(
                                &value,
                                inner_elem,
                                &format!("element of nested testbench `Vec` field `{field}`"),
                            )?;
                            self.push(Stmt::TbFieldVecElementWrite {
                                field,
                                index: outer,
                                inner_index: Some(inner),
                                value,
                            });
                            return Ok(());
                        }
                    }
                }
            }
            // `mem[i] = v` — single fixed-vector testbench-field element
            // write (`_tb.mem[i] = v`).
            if let Some((field, IrType::FixedVec { len, elem })) = self.as_tb_vec_field(it) {
                let index = self.lower_expr_no_ports(index)?;
                self.validate_numeric_expr(&index, "testbench `Vec` index")?;
                super::exprs::check_literal_tb_vec_index_bounds(&field, &index, len)?;
                let value = self.lower_expr_no_ports(value)?;
                self.reject_record_into_scalar(
                    &value,
                    &format!("element of testbench `Vec` field `{field}`"),
                )?;
                self.check_aggregate_scalar_slot_write(
                    &value,
                    &elem,
                    &format!("element of testbench `Vec` field `{field}`"),
                )?;
                self.push(Stmt::TbFieldVecElementWrite {
                    field,
                    index,
                    inner_index: None,
                    value,
                });
                return Ok(());
            }
            // `a.data[i] = v` — element write to a `Vec<T, N>` LEAF
            // inside a component RECORD field. The read side of the same
            // spelling lowers through `ComponentVecElement`; without
            // this the write fell all the way to "assignment to a target
            // that is neither a DUT port nor a local", labelled
            // `SilentlyMisLowers` — the loudest verdict in the enum, and
            // false: v1 emits `self.a.data[0] = 1;` and g++ accepts it.
            if let Some(rf) = self.as_component_record_field(it)? {
                if matches!(rf.leaf_ty, IrType::Seq(_)) {
                    return Err(super::exprs::dynamic_record_list_index(&rf.dotted));
                }
                if let Some((len, elem)) = rf.leaf_vec.clone() {
                    let index = self.lower_expr_no_ports(index)?;
                    self.validate_numeric_expr(&index, "component record `Vec` index")?;
                    super::exprs::check_literal_component_vec_index_bounds(
                        &rf.base, &rf.dotted, &index, len,
                    )?;
                    let value = self.lower_expr_no_ports(value)?;
                    // BOTH halves of the guard pair the record-local
                    // element write carries, not just the first. A
                    // `Vec<Record, N>` leaf takes a value of the
                    // ELEMENT's record type and nothing else: without
                    // the second half `a.kids[0] = 5` lowered into
                    // `self.a.kids[0] = 5;`, which g++ refuses ("no
                    // match for `operator=` … `Kid` and `int`") — a
                    // program cleanly refused before this lane existed.
                    if let IrType::Record(elem_rid) = elem {
                        if self.record_id_of_expr(&value) != Some(elem_rid) {
                            return Err(self.record_assign_mismatch(
                                &value,
                                elem_rid,
                                format!(
                                    "an element of component `Vec` record field `{}`",
                                    rf.dotted
                                ),
                                "assign a value of the element's record type, or set the \
                                 element's fields individually",
                            ));
                        }
                    }
                    self.reject_record_into_scalar(
                        &value,
                        &format!("element of component `Vec` field `{}`", rf.dotted),
                    )?;
                    self.check_aggregate_scalar_slot_write(
                        &value,
                        &elem,
                        &format!("element of component `Vec` field `{}`", rf.dotted),
                    )?;
                    let index_pos = rf.field.split('.').count() - 1;
                    self.push(Stmt::ComponentVecElementWrite {
                        base: rf.base,
                        field: rf.field,
                        index_pos,
                        index,
                        inner_index: None,
                        value,
                    });
                    return Ok(());
                }
            }
            if let Some(chain) = self.try_record_field_chain(it)? {
                if matches!(chain.leaf_ty, IrType::Seq(_)) {
                    return Err(super::exprs::dynamic_record_list_index(&chain.spelled));
                }
                if chain.leaf_vec_len.is_none() {
                    // v1 emits `b.v[1] = 3;` — a subscript on a
                    // `uint64_t` member.
                    return Err(not_implemented(
                        &format!("indexing the scalar record field `{}`", chain.dotted),
                        "only `Vec<T, N>` record fields are indexable",
                        V1Status::EmitsUncompilable,
                    ));
                }
                let idx = self.lower_expr_no_ports(index)?;
                self.validate_numeric_expr(&idx, "record `Vec` index")?;
                super::exprs::check_literal_vec_index_bounds(
                    &chain.dotted,
                    &idx,
                    chain.leaf_vec_len.unwrap_or(0),
                )?;
                let e = self.lower_expr_no_ports(value)?;
                // A `Vec<Record, N>` element store (`tbl.entries[i] = e`)
                // is a C++ struct copy: the RHS must be a whole record
                // value of the MATCHING element type (a same-typed record
                // local, a nested-record field read, or another element
                // read). Reject any other RHS rather than emit
                // `Entry = <scalar>` / a mismatched struct assignment.
                if !matches!(chain.leaf_ty, IrType::Record(_)) {
                    // The mirror: a SCALAR `Vec` element taking a
                    // record. v1 and tbir both emit
                    // `h.nums[1] = b;` — "cannot convert 'Beat' to
                    // 'std::array<...>::value_type'".
                    self.reject_record_into_scalar(
                        &e,
                        &format!("element of `Vec` field `{}`", chain.dotted),
                    )?;
                    self.check_aggregate_scalar_slot_write(
                        &e,
                        &chain.leaf_ty,
                        &format!("element of `Vec` field `{}`", chain.dotted),
                    )?;
                }
                if let IrType::Record(elem_rid) = chain.leaf_ty {
                    if self.record_id_of_expr(&e) != Some(elem_rid) {
                        // The same verdict its sibling one screen down
                        // reaches for the same program: v1 emits
                        // `tbl.entries[1] = 5;` against a
                        // `std::array<Entry, 4>` and g++ refuses it
                        // ("no match for 'operator='"). It had been an
                        // `Unsupported`, so it promised `--codegen v1`.
                        return Err(self.record_assign_mismatch(
                            &e,
                            elem_rid,
                            format!("an element of `Vec` record field `{}`", chain.dotted),
                            "assign a value of the element's record type, or set the \
                             element's fields individually",
                        ));
                    }
                }
                self.push(Stmt::RecordFieldWrite {
                    local: chain.local,
                    field: chain.field,
                    path: chain.path,
                    mid_indices: chain.mid_indices,
                    index: Some(idx),
                    value: e,
                });
                return Ok(());
            }
        }
        // `t.field = value` on a record-typed local (and nested
        // `s.a.b = v`). Resolve the destination field chain to its leaf.
        if let ExprKind::Field { .. } = &*target.kind {
            if let Some(chain) = self.try_record_field_chain(target)? {
                if let IrType::Seq(elem) = &chain.leaf_ty {
                    let rhs = crate::ir::value_abi_class(elem)
                        .map(|class| self.whole_seq_copy_rhs(class, value))
                        .transpose()?
                        .flatten();
                    let Some(rhs) = rhs else {
                        return Err(not_implemented(
                            &format!(
                                "a whole-list write of record field `{}` with a non-matching RHS",
                                chain.dotted
                            ),
                            "assign a whole dynamic list with the same element ABI",
                            V1Status::EmitsUncompilable,
                        ));
                    };
                    self.push(Stmt::RecordFieldWrite {
                        local: chain.local,
                        field: chain.field,
                        path: chain.path,
                        mid_indices: chain.mid_indices,
                        index: None,
                        value: rhs,
                    });
                    return Ok(());
                }
                // A whole-`Vec` field write (`dst.data = src.data`) lowers
                // to `Stmt::RecordFieldWrite { index: None }` — the tbir
                // backend renders it as `name.field = e`, a plain
                // `std::array` copy, mirroring v1's C++ member assignment.
                // The ONLY admissible RHS is a whole-`Vec` read of a record
                // field with a MATCHING shape (same `vec_len`, same element
                // type/width). The RHS is lowered with the whole-`Vec`
                // read permission ON (`whole_vec_copy_rhs`), because a
                // whole-`Vec` read is exactly what an admissible RHS is
                // — the read arm refuses one by default, and this is one
                // of the two landings that lift that. Verify the shape
                // FIRST and reject any other RHS (scalar,
                // mismatched-shape field, …) with a structured
                // diagnostic, so the tbir backend never emits a
                // `std::array = <scalar>` miscompile. (Element writes
                // `rec.data[i] = v` are handled earlier.)
                if let Some(dst_len) = chain.leaf_vec_len {
                    let dst_dotted = chain.dotted.clone();
                    // The suggestion uses the user's spelling; the
                    // construct name uses the record-rooted one.
                    let dst_spelled = chain.spelled.clone();
                    // The ELEMENT-WIDTH mismatch that used to land here
                    // no longer does. v1 collapses every scalar of 64
                    // bits or fewer to `uint64_t`, so
                    // `Vec<uint<32>, 4> = Vec<uint<16>, 4>` emits
                    // `std::array<uint64_t, 4> = std::array<uint64_t, 4>`
                    // and compiles — the shape check below asks
                    // the neutral value ABI class, which IS that collapse, so
                    // the copy lowers instead of being refused. Both
                    // backends emit `a.data = b.w16;`, measured.
                    //
                    // With that landing gone the arm is no longer mixed,
                    // and it stopped being entitled to `Unsupported`:
                    // every mismatch that still reaches it — a length
                    // mismatch, a signedness mismatch at or below 64
                    // bits, a record-vs-scalar element, a scalar RHS —
                    // has v1 emitting an assignment g++ refuses (one
                    // error each, measured on all four). There is no
                    // `--codegen v1` left to send anyone to.
                    let mismatch = || {
                        not_implemented(
                            &format!(
                                "a whole-`Vec` write of record field `{dst_dotted}` \
                                 with a non-matching RHS"
                            ),
                            // The user's own spelling, and a real
                            // `format!`: this detail was a plain string,
                            // so `{rec}.{field}` printed the braces at
                            // the user verbatim.
                            format!("assign the field element-wise (`{dst_spelled}[i] = ...`)"),
                            V1Status::EmitsUncompilable,
                        )
                    };
                    // The RHS goes through the SAME helper the other
                    // two write lanes use. Resolving it here with
                    // `try_record_field_chain` saw record LOCALS only,
                    // so a cross-lane RHS — `r.data = c.a.data`, a
                    // component record field — was reported as
                    // "non-matching" and, since this arm now claims
                    // `EmitsUncompilable`, told the user no backend runs
                    // it. v1 emits `r.data = c.a.data;` and g++ accepts
                    // it (0 errors, measured).
                    let rhs = self.whole_vec_copy_rhs((dst_len, chain.leaf_ty.clone()), value)?;
                    let Some(rhs) = rhs else {
                        return Err(mismatch());
                    };
                    self.push(Stmt::RecordFieldWrite {
                        local: chain.local,
                        field: chain.field,
                        path: chain.path,
                        mid_indices: chain.mid_indices,
                        index: None,
                        value: rhs,
                    });
                    return Ok(());
                }
                // A whole nested-record field assignment (`o.a = d`): the
                // leaf is itself a record. The RHS must be a whole record
                // value of the MATCHING record type — a same-typed record
                // local or a whole nested-record field read. v1 emits a C++
                // struct copy (`name.field.p… = <rhs>;`). Reject any other
                // RHS (scalar, mismatched record, indexed element) rather
                // than emit a bad C++ assignment.
                if let IrType::Record(dst_rid) = chain.leaf_ty {
                    let rhs = self.lower_expr_no_ports(value)?;
                    if self.record_id_of_expr(&rhs) != Some(dst_rid) {
                        // v1 emits `o.p = q;` between two unrelated
                        // structs, which has no conversion — and there
                        // is nothing for a future TB-IR to implement,
                        // so `Invalid` rather than the
                        // `EmitsUncompilable` this arm carried before
                        // the RHS could be typed definitively.
                        return Err(self.record_assign_mismatch(
                            &rhs,
                            dst_rid,
                            format!("record field `{}`", chain.dotted),
                            "assign a value of the same record type, or set the nested \
                             fields individually",
                        ));
                    }
                    self.push(Stmt::RecordFieldWrite {
                        local: chain.local,
                        field: chain.field,
                        path: chain.path,
                        mid_indices: chain.mid_indices,
                        index: None,
                        value: rhs,
                    });
                    return Ok(());
                }
                // Scalar field write: RHS is an ordinary scalar expression,
                // lowered through the normal path — and it must actually
                // be one. The mirror of the record-leaf check above.
                let e = self.lower_expr_no_ports(value)?;
                self.reject_record_into_scalar(&e, &format!("record field `{}`", chain.dotted))?;
                self.check_aggregate_scalar_slot_write(
                    &e,
                    &chain.leaf_ty,
                    &format!("record field `{}`", chain.dotted),
                )?;
                self.push(Stmt::RecordFieldWrite {
                    local: chain.local,
                    field: chain.field,
                    path: chain.path,
                    mid_indices: chain.mid_indices,
                    index: None,
                    value: e,
                });
                return Ok(());
            }
        }
        // A whole-record TESTBENCH field write (`tbrec = b`). It is
        // NOT the catch-all's business, and the catch-all's verdict is
        // false for it in both directions: v1 emits `_tb.tbrec = b;`
        // for a same-typed RHS and g++ ACCEPTS it (so a working escape
        // hatch was being withheld under "silently emits something
        // else"), and emits `_tb.tbrec = 5;` for a mismatched one,
        // which g++ refuses (so it is a type error, not a silent
        // mis-lowering). Same split as every other record destination.
        if let Some(rid) = self.tb_record_field_target(target) {
            let e = self.lower_expr_no_ports(value)?;
            if self.record_id_of_expr(&e) != Some(rid) {
                return Err(self.record_assign_mismatch(
                    &e,
                    rid,
                    format!(
                        "testbench record field `{}`",
                        self.ctx.records[rid.index()].name
                    ),
                    "assign a value of the same record type, or set the record fields \
                     individually (`<field>.<sub> = ...`)",
                ));
            }
            let local = self
                .record_target_local(target)
                .expect("tb_record_field_target resolved a declared synthetic record local");
            self.push(Stmt::Assign(local, e));
            return Ok(());
        }
        // Two measured shapes, and they are not the same failure.
        //
        //   * `5 = n` — v1 emits `5 = _tb.n;`. g++: "lvalue required as
        //     left operand of assignment".
        //   * a method PARAMETER shadowing the transactor's `dut` field
        //     (`hookable poke(dut: uint<8>)` with `dut.en = 1` in the
        //     body) — v1 ignores the shadowing entirely and emits
        //     `harc_rt::harc_assign(self.dut->en, 1)`, writing to the
        //     DUT PORT. Built and run: `dut.en=1`, and the parameter
        //     was never touched. The program says `dut` is a `uint<8>`
        //     and v1 pokes hardware.
        //
        // The second is why this is not `Invalid`: v1 runs that program,
        // just not the one that was written. Worst-under-arm, and a
        // silent write to the DUT is the worst thing here.
        self.reject_scoreboard_list_index(target, "write")?;
        self.reject_indexed_component_record_path(target, "a write through")?;
        self.record_error_span(target.span);
        Err(not_implemented(
            "assignment to a target that is neither a DUT port nor a local",
            "v1 either emits an assignment to a non-place, which does not compile, or — \
             when the target NAME is shadowed by a local or parameter — resolves it to \
             the shadowed DUT handle and writes to the port instead",
            V1Status::SilentlyMisLowers,
        ))
    }

    /// `release dut.<probe>` — disable an active SV procedural force on a
    /// `probe force` signal so the DUT signal returns to its natural
    /// value. Lowers to a `ProbeRelease(PortRef)`; the PortRef must
    /// resolve to a `Force` probe (releasing a read-only probe or an
    /// ordinary port is a hard error). Mirrors v1's `release` lowering
    /// (`<mangled>_en = 0`).
    fn lower_release(&mut self, target: &crate::ast::Expr) -> Result<(), LowerError> {
        let Some(port) = self.as_port_ref(target)? else {
            // MEASURED: v1 refuses this too, with "`release` target must
            // be `dut.<probe_name>`". Pointing at v1 was a dead end, and
            // `release` naming something that is not a DUT probe is a
            // program error under both backends.
            return Err(LowerError::Invalid(
                "`release` applies only to a `probe force` signal on the DUT".to_string(),
            ));
        };
        match port.access {
            crate::ir::PortAccess::Force => {
                self.push(Stmt::ProbeRelease(port));
                Ok(())
            }
            crate::ir::PortAccess::Probe => Err(LowerError::Invalid(format!(
                "`release dut.{}`: read-only probe — only a `probe force` \
                 signal can be released",
                port.port_path.join("."),
            ))),
            crate::ir::PortAccess::Port => Err(LowerError::Invalid(format!(
                "`release dut.{}`: not a probe — `release` applies only to a \
                 `probe force` signal",
                port.port_path.join("."),
            ))),
        }
    }

    /// Recognize a scoreboard queue method access `sb.<queue>.<method>`
    /// (the callee of a call expression). Returns `(sb id, field name,
    /// queue field name, method)` when `sb` is a scoreboard testbench
    /// field and `<queue>` is one of its `queue<T>` fields. Validates
    /// the queue field exists (an unknown field is a hard error, not a
    /// silent `None` fall-through — that would mis-route to v1's
    /// "method call" rejection and lose the precise message).
    pub(crate) fn as_scoreboard_queue_call(
        &self,
        callee: &crate::ast::Expr,
    ) -> Option<(
        crate::ir::ScoreboardId,
        String,
        String,
        String,
        Option<Vec<String>>,
    )> {
        let ExprKind::Field {
            target,
            name: method,
        } = &*callee.kind
        else {
            return None;
        };
        let mut target = target;
        while let ExprKind::Paren(inner) = &*target.kind {
            target = inner;
        }
        let ExprKind::Field {
            target: sb_t,
            name: queue,
        } = &*target.kind
        else {
            return None;
        };
        let (sb, field, nested) = self.scoreboard_root(sb_t)?;
        Some((sb, field, queue.name.clone(), method.name.clone(), nested))
    }

    /// Recognize a bound-to target-responder queue state-field method
    /// access `<field>.<method>` (a bare field name inside a responder
    /// body). Returns `(field, method)` when `<field>` is a `queue<T>`
    /// state field of the transactor being lowered. A local of the same
    /// name shadows the field (matching the bare-read/-write order), and a
    /// scalar state field is NOT a queue call (returns `None` so the
    /// scalar path handles it).
    pub(crate) fn as_state_queue_call(
        &self,
        callee: &crate::ast::Expr,
    ) -> Option<(String, String)> {
        let ExprKind::Field {
            target,
            name: method,
        } = &*callee.kind
        else {
            return None;
        };
        let ExprKind::Ident(id) = &*target.kind else {
            return None;
        };
        if self.lookup(&id.name).is_some() {
            return None;
        }
        matches!(
            self.target_state_fields.get(&id.name),
            Some(crate::ir::StateFieldKind::Queue { .. })
        )
        .then(|| (id.name.clone(), method.name.clone()))
    }

    /// Recognize a testbench-owned queue call after impl-form desugaring:
    /// `_tb.pending.push(x)` / `.pop()` / `.size()` / `.empty()`.
    pub(crate) fn as_tb_queue_call(&self, callee: &crate::ast::Expr) -> Option<(String, String)> {
        let ExprKind::Field {
            target,
            name: method,
        } = &*callee.kind
        else {
            return None;
        };
        let ExprKind::Field {
            target,
            name: field,
        } = &*target.kind
        else {
            return None;
        };
        let ExprKind::Ident(root) = &*target.kind else {
            return None;
        };
        (self.ctx.tb_field.as_deref() == Some(root.name.as_str())
            && self.ctx.tb_queue_fields.contains_key(&field.name))
        .then(|| (field.name.clone(), method.name.clone()))
    }

    pub(crate) fn tb_queue_elem(&self, field: &str) -> Result<crate::ir::QueueElem, LowerError> {
        self.ctx.tb_queue_fields.get(field).cloned().ok_or_else(|| {
            LowerError::Invalid(format!(
                "unknown testbench queue field `{field}`; declare the queue on the reusable \
                 testbench"
            ))
        })
    }

    /// Resolve a scoreboard-field access root. Three forms:
    ///   * `sb` (classic) / `_tb.sb` (impl) — a scoreboard TESTBENCH
    ///     field; returns `nested_path = None` (emission uses `_tb.<sb>`).
    ///   * `top.sb` / `_tb.top.sb` — a data-only scoreboard held as an
    ///     ENV sub-component; returns `nested_path = Some(["top","sb"])`
    ///     (emission uses the dotted run-scope path verbatim).
    /// The returned `field` is the resolved access leg name (the last
    /// segment) — used only for the testbench-field-form diagnostics.
    pub(crate) fn scoreboard_root(
        &self,
        e: &crate::ast::Expr,
    ) -> Option<(crate::ir::ScoreboardId, String, Option<Vec<String>>)> {
        let mut e = e;
        while let ExprKind::Paren(inner) = &*e.kind {
            e = inner;
        }
        // Testbench-field form first (single-segment, possibly `_tb`-
        // prefixed): keeps the established `_tb.<field>` emission.
        match &*e.kind {
            ExprKind::Field { target, name } => {
                if let Some(tb_field) = self.ctx.tb_field.as_deref() {
                    if let ExprKind::Ident(root) = &*target.kind {
                        if root.name == tb_field {
                            if let Some(&sb) = self.ctx.scoreboard_fields.get(&name.name) {
                                return Some((sb, name.name.clone(), None));
                            }
                        }
                    }
                }
            }
            ExprKind::Ident(root) => {
                if self.lookup(&root.name).is_some() {
                    return None;
                }
                if let Some(&sb) = self.ctx.scoreboard_fields.get(&root.name) {
                    return Some((sb, root.name.clone(), None));
                }
                // Self-relative form inside a component body: the receiver
                // `sb` (in `sb.writes`) names a `ScoreboardSub` field of
                // `self_component`. The cycle-trigger / on-handler body of an
                // agent-mode transactor pokes its own sub-scoreboard. The
                // nested path is rooted at the synthetic `self` token; the
                // tbir emitter re-roots it at the running instance via
                // `self_subst`. (`scoreboard_root`'s `e` is the receiver,
                // not the full `sb.writes` field expression.)
                if self.lookup(&root.name).is_none() {
                    if let Some(cid) = self.self_component {
                        let comp = &self.ctx.components[cid.index()];
                        if let Some(crate::ir::ComponentFieldKind::ScoreboardSub { scoreboard }) =
                            comp.field(&root.name).map(|f| &f.kind)
                        {
                            return Some((
                                *scoreboard,
                                root.name.clone(),
                                Some(vec!["self".to_string(), root.name.clone()]),
                            ));
                        }
                    }
                }
            }
            _ => {}
        }
        // Env-nested form: `<env-local>.<subs...>.<scoreboard-sub>`. The
        // impl-for desugaring prefixes a testbench-field env with `_tb`
        // (`_tb.top.sb`) — strip it so both bindings resolve through
        // `component_fields` by the bare head name.
        let raw = super::components::dotted_path(e)?;
        let explicit_tb = raw.len() >= 2 && Some(raw[0].as_str()) == self.ctx.tb_field.as_deref()
            && self.ctx.component_fields.contains_key(&raw[1]);
        let path = self.strip_tb_prefix(&raw).to_vec();
        if !explicit_tb && self.lookup(&path[0]).is_some() {
            return None;
        }
        if path.len() < 2 {
            return None;
        }
        let &head_cid = self.ctx.component_fields.get(&path[0])?;
        let (sid, nested) = self.resolve_scoreboard_sub(head_cid, &path[1..], path[0].clone())?;
        Some((sid, path.last().unwrap().clone(), Some(nested)))
    }

    /// Reject direct indexing of persistent scoreboard list storage with an
    /// honest v1 classification. v1 emits `std::vector::operator[]`, but a
    /// scoreboard list starts empty and HARC exposes no operation that can
    /// populate or resize it, so that apparent fallback is an unchecked
    /// out-of-bounds access rather than a usable implementation.
    pub(crate) fn reject_scoreboard_list_index(
        &self,
        e: &crate::ast::Expr,
        action: &str,
    ) -> Result<(), LowerError> {
        let mut root = e;
        let mut saw_index = false;
        loop {
            match &*root.kind {
                ExprKind::Index { target, .. } => {
                    saw_index = true;
                    root = target;
                }
                ExprKind::Paren(inner) => root = inner,
                _ => break,
            }
        }
        if !saw_index {
            return Ok(());
        }
        let ExprKind::Field {
            target: sb_target,
            name,
        } = &*root.kind
        else {
            return Ok(());
        };
        let Some((sb, _, _)) = self.scoreboard_root(sb_target) else {
            return Ok(());
        };
        let schema = &self.ctx.scoreboards[sb.index()];
        if !matches!(
            schema.field(&name.name).map(|f| &f.kind),
            Some(crate::ir::ScoreboardFieldKind::List { .. })
        ) {
            return Ok(());
        }
        Err(not_implemented(
            &format!(
                "indexed {action} of scoreboard list `{}.{}`",
                schema.name, name.name
            ),
            "scoreboard lists start empty and expose no populate or resize operation; v1 emits \
             unchecked `std::vector::operator[]`, so the access is out of bounds rather than a \
             safe fallback",
            V1Status::SilentlyMisLowers,
        ))
    }

    /// Walk a sub-component path from an env head down to a data-only
    /// `ScoreboardSub` leaf. `segs` is the path after the head local;
    /// `acc` accumulates the full dotted access path (starting with the
    /// head local name). Returns the leaf scoreboard id + the full path.
    pub(crate) fn resolve_scoreboard_sub(
        &self,
        head: crate::ir::ComponentId,
        segs: &[String],
        acc_head: String,
    ) -> Option<(crate::ir::ScoreboardId, Vec<String>)> {
        let mut cid = head;
        let mut acc = vec![acc_head];
        for (i, seg) in segs.iter().enumerate() {
            let comp = &self.ctx.components[cid.index()];
            match comp.field(seg).map(|f| &f.kind) {
                Some(crate::ir::ComponentFieldKind::Sub { component, .. }) => {
                    cid = *component;
                    acc.push(seg.clone());
                }
                Some(crate::ir::ComponentFieldKind::ScoreboardSub { scoreboard }) => {
                    // A scoreboard sub must be the terminal segment.
                    if i != segs.len() - 1 {
                        return None;
                    }
                    acc.push(seg.clone());
                    return Some((*scoreboard, acc));
                }
                _ => return None,
            }
        }
        None
    }

    /// Recognize `sb.<queue>.pop()` as a value expression and validate
    /// it: the field must be a declared `queue<T>` of the scoreboard.
    /// Returns `(sb id, field name, queue field name)`.
    fn as_scoreboard_pop(
        &self,
        e: &crate::ast::Expr,
    ) -> Result<Option<(crate::ir::ScoreboardId, String, String, Option<Vec<String>>)>, LowerError>
    {
        let ExprKind::Call { callee, args } = &*e.kind else {
            return Ok(None);
        };
        let Some((sb, field, queue, method, nested)) = self.as_scoreboard_queue_call(callee) else {
            return Ok(None);
        };
        if method != "pop" {
            // size()/empty() are value-producing reads, not pop — those
            // lower as `Expr::ScoreboardQuery` in expression position.
            // Anything else on a queue is unsupported here.
            return Ok(None);
        }
        if !args.is_empty() {
            return Err(LowerError::Invalid(format!(
                "scoreboard `{field}.{queue}.pop()` takes no arguments"
            )));
        }
        // Validate the queue field exists and is a queue.
        self.scoreboard_queue_field(sb, &queue)?;
        Ok(Some((sb, field, queue, nested)))
    }

    /// Validate that `<field>` is a declared scalar field of scoreboard
    /// `sb`; returns the field name (clone) on success.
    pub(crate) fn scoreboard_scalar_field(
        &self,
        sb: crate::ir::ScoreboardId,
        field: &str,
    ) -> Result<String, LowerError> {
        let schema = &self.ctx.scoreboards[sb.index()];
        match schema.field(field) {
            Some(f) => match &f.kind {
                crate::ir::ScoreboardFieldKind::Scalar { .. }
                | crate::ir::ScoreboardFieldKind::Record { .. } => Ok(field.to_string()),
                crate::ir::ScoreboardFieldKind::Queue { .. }
                | crate::ir::ScoreboardFieldKind::List { .. } => Err(LowerError::Invalid(format!(
                    "scoreboard `{}` field `{field}` is a container, not a scalar",
                    schema.name
                ))),
            },
            None => Err(LowerError::Invalid(format!(
                "scoreboard `{}` has no field `{field}`",
                schema.name
            ))),
        }
    }

    fn scoreboard_scalar_type(
        &self,
        sb: crate::ir::ScoreboardId,
        field: &str,
    ) -> Result<IrType, LowerError> {
        let schema = &self.ctx.scoreboards[sb.index()];
        match schema.field(field) {
            Some(crate::ir::ScoreboardFieldSchema {
                kind: crate::ir::ScoreboardFieldKind::Scalar { ty, .. },
                ..
            }) => Ok(ty.clone()),
            Some(crate::ir::ScoreboardFieldSchema {
                kind: crate::ir::ScoreboardFieldKind::Record { record },
                ..
            }) => Ok(IrType::Record(*record)),
            _ => Err(LowerError::Invalid(format!(
                "scoreboard `{}` has no scalar field `{field}`",
                schema.name
            ))),
        }
    }

    /// The `QueueElem` of scoreboard `sb`'s queue field `<field>`, so a
    /// record-element `pop()` can type its destination local as the record
    /// (mirrors the composite-component path's `component_queue_elem`).
    /// Errors identically to `scoreboard_queue_field` for a non-queue /
    /// missing field.
    pub(crate) fn scoreboard_queue_elem(
        &self,
        sb: crate::ir::ScoreboardId,
        field: &str,
    ) -> Result<crate::ir::QueueElem, LowerError> {
        let schema = &self.ctx.scoreboards[sb.index()];
        match schema.field(field) {
            Some(f) => match &f.kind {
                crate::ir::ScoreboardFieldKind::Queue { elem } => Ok(elem.clone()),
                crate::ir::ScoreboardFieldKind::Scalar { .. } => Err(LowerError::Invalid(format!(
                    "scoreboard `{}` field `{field}` is a scalar, not a queue",
                    schema.name
                ))),
                crate::ir::ScoreboardFieldKind::Record { .. } => Err(LowerError::Invalid(format!(
                    "scoreboard `{}` field `{field}` is a record, not a queue",
                    schema.name
                ))),
                crate::ir::ScoreboardFieldKind::List { .. } => Err(LowerError::Invalid(format!(
                    "scoreboard `{}` field `{field}` is a list, not a queue",
                    schema.name
                ))),
            },
            None => Err(LowerError::Invalid(format!(
                "scoreboard `{}` has no field `{field}`",
                schema.name
            ))),
        }
    }

    /// Validate that `<field>` is a declared queue field of scoreboard
    /// `sb`.
    pub(crate) fn scoreboard_queue_field(
        &self,
        sb: crate::ir::ScoreboardId,
        field: &str,
    ) -> Result<(), LowerError> {
        let schema = &self.ctx.scoreboards[sb.index()];
        match schema.field(field) {
            Some(f) => match &f.kind {
                crate::ir::ScoreboardFieldKind::Queue { .. } => Ok(()),
                crate::ir::ScoreboardFieldKind::Scalar { .. } => Err(LowerError::Invalid(format!(
                    "scoreboard `{}` field `{field}` is a scalar, not a queue",
                    schema.name
                ))),
                crate::ir::ScoreboardFieldKind::Record { .. } => Err(LowerError::Invalid(format!(
                    "scoreboard `{}` field `{field}` is a record, not a queue",
                    schema.name
                ))),
                crate::ir::ScoreboardFieldKind::List { .. } => Err(LowerError::Invalid(format!(
                    "scoreboard `{}` field `{field}` is a list, not a queue",
                    schema.name
                ))),
            },
            None => Err(LowerError::Invalid(format!(
                "scoreboard `{}` has no field `{field}`",
                schema.name
            ))),
        }
    }

    /// Validate a read-only `.size()` / `.empty()` receiver. Both queue and
    /// list storage provide these operations with the same IR representation.
    pub(crate) fn scoreboard_container_field(
        &self,
        sb: crate::ir::ScoreboardId,
        field: &str,
    ) -> Result<(), LowerError> {
        let schema = &self.ctx.scoreboards[sb.index()];
        match schema.field(field) {
            Some(f)
                if matches!(
                    f.kind,
                    crate::ir::ScoreboardFieldKind::Queue { .. }
                        | crate::ir::ScoreboardFieldKind::List { .. }
                ) =>
            {
                Ok(())
            }
            Some(_) => Err(LowerError::Invalid(format!(
                "scoreboard `{}` field `{field}` is not a queue or list",
                schema.name
            ))),
            None => Err(LowerError::Invalid(format!(
                "scoreboard `{}` has no field `{field}`",
                schema.name
            ))),
        }
    }

    /// Lower `callee(args)` into the `Expr::Call(TransactorMethod ..)`
    /// payload of a `Stmt::TransactorCall`, or `None` when `callee` is
    /// not a transactor-method access. `need_ret` enforces that a
    /// result-binding site calls a `-> T` method (v1 surfaces that as
    /// a C++ compile error; the IR rejects at lowering).
    pub(crate) fn lower_transactor_call(
        &mut self,
        callee: &crate::ast::Expr,
        args: &[CallArg],
        need_ret: bool,
    ) -> Result<Option<Expr>, LowerError> {
        let Some((tb_field, xid, method)) = self.as_transactor_call(callee)? else {
            return Ok(None);
        };
        if self.in_fmt_args {
            return Err(lazy_message_call_error(&format!(
                "transactor method call `{tb_field}.{method}(...)`"
            )));
        }
        // Detach the schema borrow from `self` (the arg loop below
        // lowers through `&mut self`).
        let ctx: &crate::ir::lower::LowerCtx = self.ctx;
        let schema = &ctx.transactors[xid.index()];
        let m = schema
            .method(&method)
            .expect("as_transactor_call validated the method");
        let schema_name = schema.name.clone();
        let param_names = m.param_names.clone();
        let param_tys = m.param_tys.clone();
        let active_only = m.active_only;
        let has_ret = m.has_ret;
        // A `when active` method is not callable on a `passive` instance —
        // the method structurally does not exist there. Reject the call at
        // lowering (mirroring v1's "`<m>` is declared inside `when active`"
        // diagnostic) rather than emitting an unresolved method reference.
        if active_only && ctx.passive_transactor_fields.contains(&tb_field) {
            return Err(LowerError::Invalid(format!(
                "method `{tb_field}.{method}(...)` is declared inside `when active` and is not \
                 callable on the passive instance `{tb_field}`; bind the instance `active` to \
                 call its `when active` methods, or move the method out of `when active` if it \
                 should exist on passive instances"
            )));
        }
        if args.len() != param_names.len() {
            return Err(LowerError::Invalid(format!(
                "transactor method `{}.{method}` takes {} argument(s), call passes {}",
                schema_name,
                param_names.len(),
                args.len()
            )));
        }
        if need_ret && !has_ret {
            return Err(LowerError::Invalid(format!(
                "transactor method `{}.{method}` returns no value",
                schema_name
            )));
        }
        if self.in_reevaluated_predicate
            && matches!(
                m.ret_ty,
                Some(
                    IrType::Record(_)
                        | IrType::Seq(_)
                        | IrType::RecordSeq(_)
                        | IrType::FixedVec { .. }
                )
            )
        {
            return Err(not_implemented(
                &format!(
                    "aggregate-returning transactor method `{}.{method}` in a `wait until` \
                     predicate",
                    schema.name
                ),
                "v1 accepts the aggregate as a truth value but emits C++ that does not compile; \
                 use a method that returns bool or an integer",
                V1Status::EmitsUncompilable,
            ));
        }
        // v1 drops argument names and binds by position, so a name in
        // its own position is inert and only a reordered one swaps the
        // values (measured: `axil_write(data = t.value, addr = t.addr)`
        // emits `AxilXactor_axil_write(_tb.env.drv, t.value, t.addr)`).
        // The names come from `TransactorMethodSchema::param_names`,
        // which used to be a bare `n_params` count — the seam had
        // nothing to check against, which is why this arm refused every
        // named argument including the working form.
        super::reject_misplaced_named_args(
            args,
            &param_names,
            &format!("transactor method call `{tb_field}.{method}(...)`"),
        )?;
        let arg_exprs: Vec<&crate::ast::Expr> = args
            .iter()
            .map(|arg| match arg {
                CallArg::Expr(expr) | CallArg::Named { value: expr, .. } => expr,
            })
            .collect();
        let slots: Vec<String> = param_names
            .iter()
            .map(|name| format!("parameter `{name}` of `{schema_name}.{method}`"))
            .collect();
        let arg_effects: Vec<bool> = arg_exprs
            .iter()
            .map(|expr| self.expr_has_effectful_value_prelude(expr))
            .collect();
        let mut lowered = Vec::with_capacity(args.len());
        for (index, (e, ty)) in arg_exprs.iter().zip(param_tys.iter()).enumerate() {
            let mut value = self.lower_transactor_arg_expr(e, ty)?;
            let hint = match self.check_callable_argument(&value, ty, &slots[index]) {
                Ok(hint) => hint,
                Err(error) => {
                    self.record_error_span(e.span);
                    return Err(error);
                }
            };
            if arg_effects[index + 1..].iter().any(|effect| *effect) {
                value = self.materialize_ordered_value_as(value, hint);
            }
            lowered.push(value);
        }
        Ok(Some(Expr::Call(
            crate::ir::CallTarget::TransactorMethod {
                bus_field: tb_field,
                method,
                target: crate::ir::TransactorMethodTarget::Callable {
                    transactor: xid,
                    function: m.function,
                },
            },
            lowered,
        )))
    }

    pub(crate) fn transactor_call_ret_ty(&self, call: &Expr) -> Option<IrType> {
        let Expr::Call(target, _) = call else {
            return None;
        };
        match target {
            crate::ir::CallTarget::TransactorMethod {
                bus_field, method, ..
            } => {
                if let Some(xid) = self.ctx.transactor_fields.get(bus_field) {
                    self.ctx.transactors[xid.index()]
                        .method(method)?
                        .ret_ty
                        .clone()
                } else {
                    let bus = self.ctx.bus_bindings.get(bus_field)?;
                    let method = bus
                        .tlm_methods
                        .iter()
                        .find(|candidate| candidate.name.name == *method)?;
                    method
                        .ret
                        .as_ref()
                        .map(|ty| super::helpers::ir_type_of(Some(ty)))
                }
            }
            crate::ir::CallTarget::TransactorSelfMethod { method, .. } => {
                self.self_transactor_methods.get(method)?.2.clone()
            }
            _ => None,
        }
    }

    /// Lower a bare sibling method call inside a DUT-poking transactor
    /// method body: `idle()` / `readv()`. This is distinct from
    /// `xact.idle()` at testbench scope: no testbench field is involved,
    /// and emission calls the sibling method lambda directly.
    pub(crate) fn lower_transactor_self_call(
        &mut self,
        name: &str,
        args: &[CallArg],
        need_ret: bool,
    ) -> Result<Option<Expr>, LowerError> {
        if !self.in_transactor_method {
            return Ok(None);
        }
        let Some(transactor) = self.self_transactor.clone() else {
            return Ok(None);
        };
        let Some((param_names, param_tys, ret_ty, callee_active_only, function)) =
            self.self_transactor_methods.get(name).cloned()
        else {
            return Ok(None);
        };
        let n_params = param_names.len();
        if self.in_fmt_args {
            return Err(lazy_message_call_error(&format!(
                "transactor sibling method call `{name}(...)`"
            )));
        }
        if args.len() != n_params {
            return Err(LowerError::Invalid(format!(
                "transactor method `{transactor}.{name}` takes {n_params} argument(s), call passes {}",
                args.len()
            )));
        }
        if need_ret && ret_ty.is_none() {
            return Err(LowerError::Invalid(format!(
                "transactor method `{transactor}.{name}` returns no value"
            )));
        }
        if self.in_reevaluated_predicate
            && matches!(
                ret_ty,
                Some(
                    IrType::Record(_)
                        | IrType::Seq(_)
                        | IrType::RecordSeq(_)
                        | IrType::FixedVec { .. }
                )
            )
        {
            return Err(not_implemented(
                &format!(
                    "aggregate-returning transactor sibling method `{transactor}.{name}` in a `wait until` predicate"
                ),
                "v1 accepts the aggregate as a truth value but emits C++ that does not compile; \
                 use a sibling method that returns bool or an integer",
                V1Status::EmitsUncompilable,
            ));
        }
        if callee_active_only && !self.self_transactor_method_active_only {
            let caller = self
                .current_body_name
                .as_deref()
                .unwrap_or("<current method>");
            return Err(LowerError::Invalid(format!(
                "transactor sibling method call `{name}(...)` from always-on method `{caller}` \
                 is invalid: `{name}` is declared inside `when active`; move `{caller}` into \
                 `when active`, or call `{name}` only from active-only code",
            )));
        }
        // Same as the bound-instance arm above.
        super::reject_misplaced_named_args(
            args,
            &param_names,
            &format!("transactor sibling method call `{transactor}.{name}(...)`"),
        )?;
        let arg_exprs: Vec<&crate::ast::Expr> = args
            .iter()
            .map(|arg| match arg {
                CallArg::Expr(expr) | CallArg::Named { value: expr, .. } => expr,
            })
            .collect();
        let slots: Vec<String> = param_names
            .iter()
            .map(|pname| format!("parameter `{pname}` of `{transactor}.{name}`"))
            .collect();
        let arg_effects: Vec<bool> = arg_exprs
            .iter()
            .map(|expr| self.expr_has_effectful_value_prelude(expr))
            .collect();
        let mut lowered = Vec::with_capacity(args.len());
        for (index, (e, ty)) in arg_exprs.iter().zip(param_tys.iter()).enumerate() {
            let mut value = self.lower_transactor_arg_expr(e, ty)?;
            let hint = match self.check_callable_argument(&value, ty, &slots[index]) {
                Ok(hint) => hint,
                Err(error) => {
                    self.record_error_span(e.span);
                    return Err(error);
                }
            };
            if arg_effects[index + 1..].iter().any(|effect| *effect) {
                value = self.materialize_ordered_value_as(value, hint);
            }
            lowered.push(value);
        }
        Ok(Some(Expr::Call(
            crate::ir::CallTarget::TransactorSelfMethod {
                transactor: self
                    .self_transactor_id
                    .expect("a transactor method scope has a typed owner"),
                transactor_name: transactor,
                method: name.to_string(),
                function,
            },
            lowered,
        )))
    }

    /// Whole fixed vectors are legal only at an explicitly typed aggregate
    /// seam. Temporarily enable the same whole-vector read mode used by
    /// event payloads; scalar/record/sequence parameters keep the ordinary
    /// expression restrictions.
    fn lower_transactor_arg_expr(
        &mut self,
        value: &crate::ast::Expr,
        expected: &IrType,
    ) -> Result<Expr, LowerError> {
        if !matches!(expected, IrType::FixedVec { .. }) {
            return if self.in_reevaluated_predicate {
                self.lower_expr(value)
            } else {
                self.lower_expr_no_ports(value)
            };
        }
        let saved = self.vec_read_ok;
        let saved_span = self.vec_read_span;
        self.vec_read_ok = true;
        self.vec_read_span = Some(super::exprs::unparen_expr(value).span);
        let lowered = if self.in_reevaluated_predicate {
            self.lower_expr(value)
        } else {
            self.lower_expr_no_ports(value)
        };
        self.vec_read_ok = saved;
        self.vec_read_span = saved_span;
        lowered
    }

    /// `_tb.<xfield>.<dut_field> = dut` — the instance's DUT bind.
    /// Validated, then erased: the IR's single-DUT model makes the
    /// bind static (the method bodies' `PortRef`s already resolve to
    /// the test's DUT). v1 emits a pointer copy here; the only
    /// observable difference is on broken programs that CALL a method
    /// without ever binding — v1 dereferences null, the IR backend
    /// drives the DUT anyway. Returns `true` when the statement was
    /// consumed.
    fn lower_transactor_dut_bind(
        &mut self,
        target: &crate::ast::Expr,
        value: &crate::ast::Expr,
    ) -> Result<bool, LowerError> {
        // target = `_tb.<xfield>.<sub>` (testbench-field instance) or
        // `<xfield>.<sub>` (test-scope-let instance, bare name).
        let ExprKind::Field {
            target: mid,
            name: sub,
        } = &*target.kind
        else {
            return Ok(false);
        };
        let xfield_name = match &*mid.kind {
            ExprKind::Field {
                target: root_expr,
                name: xfield,
            } => {
                let ExprKind::Ident(root) = &*root_expr.kind else {
                    return Ok(false);
                };
                if Some(root.name.as_str()) != self.ctx.tb_field.as_deref() {
                    return Ok(false);
                }
                xfield.name.clone()
            }
            ExprKind::Ident(id)
                if self.lookup(&id.name).is_none()
                    && (self.ctx.bare_transactor_fields.contains(&id.name)
                        || self.ctx.transactor_fields.contains_key(&id.name)) =>
            {
                id.name.clone()
            }
            _ => return Ok(false),
        };
        let xfield = &xfield_name;
        let Some(&xid) = self.ctx.transactor_fields.get(xfield) else {
            return Ok(false);
        };
        let schema = &self.ctx.transactors[xid.index()];
        if sub.name != schema.dut_field {
            return Err(LowerError::Invalid(format!(
                "assignment to transactor field `{}.{}` is not a DUT bind; the module-typed \
                 bind field is `{}.{}`",
                xfield, sub.name, xfield, schema.dut_field
            )));
        }
        // RHS must be the test's DUT.
        let is_dut = match &*value.kind {
            ExprKind::Ident(id) => self.is_dut_name(&id.name),
            _ => false,
        };
        if !is_dut {
            return Err(LowerError::Invalid(format!(
                "binding `{}.{}` to something other than the test DUT",
                xfield, sub.name
            )));
        }
        Ok(true)
    }

    /// `randomize(t)` / `randomize(t) with {...}` → `Terminator::Randomize`.
    ///
    /// Resolves the target record local, builds the constraint-IR site
    /// (transaction `keep`s merged ahead of the `with {...}` body — v1's
    /// spec-§4 merge order — plus the typed-problem-id handle), records
    /// it in the program-wide constraint table, and terminates the
    /// current block with `Randomize { target, constraints, succ }`.
    fn lower_randomize(
        &mut self,
        blocking: bool,
        target: &crate::ast::Expr,
        with_body: &[crate::ast::Expr],
    ) -> Result<(), LowerError> {
        // The target must be a bare record-typed local (`let t : Txn`).
        // v1 rejects non-ident / non-record targets with the same intent;
        // mirror that as a precise lowering error.
        let ExprKind::Ident(id) = &*target.kind else {
            return Err(not_implemented(
                "`randomize` of a non-identifier target",
                "randomize a record-typed local declared with `let t : <Transaction>`",
                V1Status::Rejects,
            ));
        };
        let Some(local) = self.lookup(&id.name) else {
            return Err(LowerError::Invalid(format!(
                "randomize({}): `{}` is not in scope",
                id.name, id.name
            )));
        };
        let Some(record_id) = self.record_of_local(local) else {
            return Err(LowerError::Invalid(format!(
                "randomize({0}): `{0}` is not a transaction/struct local — declare it with \
                 `let {0} : <Transaction>`",
                id.name
            )));
        };
        fn record_contains_nested_fixed_vec(
            records: &[crate::ir::RecordSchema],
            record_id: crate::ir::RecordId,
            seen: &mut std::collections::HashSet<crate::ir::RecordId>,
        ) -> bool {
            if !seen.insert(record_id) {
                return false;
            }
            records.get(record_id.index()).is_some_and(|record| {
                record.fields.iter().any(|field| match field.ty {
                    IrType::FixedVec { .. } => true,
                    IrType::Record(nested) => {
                        record_contains_nested_fixed_vec(records, nested, seen)
                    }
                    _ => false,
                })
            })
        }
        if record_contains_nested_fixed_vec(
            &self.ctx.records,
            record_id,
            &mut std::collections::HashSet::new(),
        ) {
            return Err(not_implemented(
                &format!(
                    "`randomize({})` of a record with a nested fixed-vector field",
                    id.name
                ),
                "nested fixed-vector records are valid state values, but the current \
                 randomize/trace path treats the inner array as a scalar; v1 emits the \
                 same invalid scalar assignment and its C++ does not compile either",
                V1Status::EmitsUncompilable,
            ));
        }
        let record = self.ctx.records[record_id.index()].name.clone();

        // Spec §4: transaction/struct-level `keep`s are part of every
        // `randomize(t)` of that type. Merge them ahead of the call-site
        // `with {...}` body, exactly as v1's `StmtKind::Randomize` arm.
        let mut constraints: Vec<crate::ast::Expr> = Vec::new();
        if let Some(keeps) = self.ctx.record_keeps.get(&record) {
            constraints.extend(keeps.iter().cloned());
        }
        constraints.extend(with_body.iter().cloned());
        // Record-level `keep`s see only the record (and file constants);
        // the `with` body also sees the site's locals.
        let keeps = self
            .ctx
            .record_keeps
            .get(&record)
            .cloned()
            .unwrap_or_default();
        let sv_constraints = if self.ctx.sv_semantics {
            let schema = &self.ctx.records[record_id.index()];
            if !crate::constraints::sv::scalar_record(schema) {
                return Err(LowerError::Invalid(
                    "SV randomize requires scalar fields of width 1..=128 without field attributes".into(),
                ));
            }
            let resolved = crate::constraints::sv::lower(schema, &keeps, with_body, &id.name, &|name| {
                super::sv_constants::as_expr(self.ctx.consts.get(name)?)
            }).map_err(|(span, error)| {
                self.record_error_span(span);
                LowerError::Invalid(format!("SV randomize constraint: {error}"))
            })?;
            for clause in &resolved.clauses {
                // Check representability even for inspection-only entry points.
                crate::solver::sv_z3::predicate(clause, &|_, _| Some("field".into()))
                    .map_err(|e| LowerError::Invalid(format!("SV randomize constraint: {e}")))?;
            }
            Some(resolved)
        } else {
            let record_scope = ConstraintScope {
                record_id,
                target_name: "",
                bound: Vec::new(),
                locals: false,
            };
            for clause in &keeps {
                self.constraint_sign_walk(clause, &record_scope)?;
            }
            let with_scope = ConstraintScope {
                record_id,
                target_name: &id.name,
                bound: Vec::new(),
                locals: true,
            };
            for clause in with_body {
                self.constraint_sign_walk(clause, &with_scope)?;
            }

            None
        };

        // Problem-id handle (constraint-IR layer), keyed by target span
        // exactly like v1's `runtime_randomize_problem_id`.
        let problem_id = self
            .ctx
            .randomize_problem_ids
            .get(&crate::ast::SourceSite::new(
                self.current_source_id,
                target.span,
            ))
            .copied();

        let mut visible = std::collections::BTreeMap::new();
        let floor = self.inline_frames.last()
            .map_or(0, |frame| frame.scope_floor.min(self.scopes.len()));
        for scope in &self.scopes[floor..] {
            for (name, local) in scope {
                visible.insert(name.clone(), *local);
            }
        }
        let scalar_bindings = visible
            .iter()
            .map(|(name, local)| (name.clone(), *local))
            .filter_map(|(name, local)| {
                let ty = &self.locals[local.index()].ty;
                matches!(ty, IrType::UInt(_) | IrType::SInt(_) | IrType::Bool)
                    .then(|| (name, local, ty.clone()))
            })
            .collect();
        let record_bindings = visible
            .into_iter()
            .filter_map(|(name, local)| {
                self.record_of_local(local).map(|record_id| {
                    (name, self.ctx.records[record_id.index()].name.clone())
                })
            })
            .collect();

        let constraints_ref = self.push_constraint_site(crate::ir::ConstraintSite {
            sv_constraints,
            record,
            target: target.clone(),
            source_id: self.current_source_id,
            constraints,
            blocking,
            scalar_bindings,
            record_bindings,
            problem_id,
        });

        let succ = self.new_block();
        self.terminate(Terminator::Randomize {
            target: local,
            constraints: constraints_ref,
            succ,
        });
        self.start_block(succ);
        Ok(())
    }

    /// Declared type of a leaf in a randomize constraint: a field of the
    /// target record (bare or through the target's name), an element of a
    /// `Vec`/list field (`v[0]`, `t.items[i]`), a `foreach` variable (its
    /// list's element type), a visible scalar/record local (`with` bodies
    /// only), a field of a visible record local, or a typed file-scope
    /// constant. `None` for anything else (literals, untyped constants,
    /// enum variants).
    fn constraint_leaf_type(
        &self,
        e: &crate::ast::Expr,
        scope: &ConstraintScope<'_>,
    ) -> Option<IrType> {
        match &*e.kind {
            ExprKind::Paren(inner) => self.constraint_leaf_type(inner, scope),
            ExprKind::Ident(id) => {
                if let Some((_, ty)) = scope.bound.iter().rev().find(|(name, _)| *name == id.name) {
                    return ty.clone();
                }
                if id.name == scope.target_name {
                    return Some(IrType::Record(scope.record_id));
                }
                if let Some(field) = self.ctx.records[scope.record_id.index()].field(&id.name) {
                    return field.vec_len.is_none().then(|| field.ty.clone());
                }
                // A file-scope constant wins over a same-named runtime
                // capture in a constraint (the emitters' precedence).
                if let Some(c) = self.ctx.consts.get(&id.name) {
                    return match &c.provenance {
                        super::ConstProvenance::Typed(ty) => Some(ty.clone()),
                        _ => None,
                    };
                }
                if !scope.locals {
                    return None;
                }
                let local = self.lookup(&id.name)?;
                if let Some(rid) = self.record_of_local(local) {
                    return Some(IrType::Record(rid));
                }
                Some(self.local_type(local).clone())
            }
            ExprKind::Field { target, name } => {
                let IrType::Record(rid) = self.constraint_leaf_type(target, scope)? else {
                    return None;
                };
                let field = self.ctx.records.get(rid.index())?.field(&name.name)?;
                field.vec_len.is_none().then(|| field.ty.clone())
            }
            ExprKind::Index { target, .. } => self.constraint_element_type(target, scope),
            _ => None,
        }
    }

    /// Element type of a `Vec`/list field named by `e` (`v`, `t.items`).
    fn constraint_element_type(
        &self,
        e: &crate::ast::Expr,
        scope: &ConstraintScope<'_>,
    ) -> Option<IrType> {
        let field = match &*e.kind {
            ExprKind::Paren(inner) => return self.constraint_element_type(inner, scope),
            ExprKind::Ident(id) => self.ctx.records[scope.record_id.index()].field(&id.name)?,
            ExprKind::Field { target, name } => {
                let IrType::Record(rid) = self.constraint_leaf_type(target, scope)? else {
                    return None;
                };
                self.ctx.records.get(rid.index())?.field(&name.name)?
            }
            _ => return None,
        };
        match (&field.ty, field.vec_len) {
            (IrType::Seq(elem), _) => Some((**elem).clone()),
            (ty, Some(_)) => Some(ty.clone()),
            _ => None,
        }
    }

    /// The exact value of an untyped literal tree or untyped constant in a
    /// constraint (`-`, `~`, arithmetic, bitwise and shifts over literals).
    /// `Ok(None)` when `e` is not one; `Err` for an evaluation a constant
    /// would reject (a zero divisor, a shift amount out of range).
    fn constraint_literal_eval(
        &self,
        e: &crate::ast::Expr,
    ) -> Result<Option<crate::exact_int::ExactInt>, String> {
        use crate::ast::{BinaryOp, UnaryOp};
        use crate::exact_int::ExactInt;
        Ok(Some(match &*e.kind {
            ExprKind::Paren(inner) => return self.constraint_literal_eval(inner),
            ExprKind::Int(text) => match super::exprs::parse_int_literal(text) {
                Some(v) => ExactInt::from_bits(v, v <= i64::MAX as u64),
                None => match super::exprs::parse_wide_int_literal(text) {
                    Some(w) => ExactInt::from_words(&w),
                    None => return Ok(None),
                },
            },
            ExprKind::Ident(id) => match self.ctx.consts.get(&id.name) {
                Some(c) if matches!(c.provenance, super::ConstProvenance::Untyped) => {
                    c.exact.clone()
                }
                _ => return Ok(None),
            },
            ExprKind::Unary {
                op: UnaryOp::Neg,
                expr,
            } => match self.constraint_literal_eval(expr)? {
                Some(v) => v.neg(),
                None => return Ok(None),
            },
            ExprKind::Unary {
                op: UnaryOp::BitNot,
                expr,
            } => match self.constraint_literal_eval(expr)? {
                Some(v) => v.not(),
                None => return Ok(None),
            },
            ExprKind::Binary { op, lhs, rhs } => {
                let (Some(x), Some(y)) = (
                    self.constraint_literal_eval(lhs)?,
                    self.constraint_literal_eval(rhs)?,
                ) else {
                    return Ok(None);
                };
                let label = if matches!(op, BinaryOp::Div) {
                    "division"
                } else {
                    "modulo"
                };
                let shift = |y: &ExactInt| {
                    if y.is_negative() {
                        return Err(format!("negative shift amount ({y})"));
                    }
                    y.to_u32()
                        .filter(|n| *n <= crate::MAX_WIDTH_METHOD_BITS)
                        .ok_or_else(|| {
                            format!(
                                "shift amount {y} is out of range (shift amounts must be 0..={})",
                                crate::MAX_WIDTH_METHOD_BITS
                            )
                        })
                };
                match op {
                    BinaryOp::Add => x.add(&y),
                    BinaryOp::Sub => x.sub(&y),
                    BinaryOp::Mul => x.mul(&y),
                    BinaryOp::Div | BinaryOp::Mod => {
                        let (q, r) = x.div_rem(&y).ok_or_else(|| format!("{label} by zero"))?;
                        if matches!(op, BinaryOp::Div) {
                            q
                        } else {
                            r
                        }
                    }
                    BinaryOp::BitAnd => x.and(&y),
                    BinaryOp::BitOr => x.or(&y),
                    BinaryOp::BitXor => x.xor(&y),
                    BinaryOp::Shl => x.shl(shift(&y)?),
                    BinaryOp::Shr => x.shr(shift(&y)?),
                    _ => return Ok(None),
                }
            }
            _ => return Ok(None),
        }))
    }

    fn constraint_literal_exact(&self, e: &crate::ast::Expr) -> Option<crate::exact_int::ExactInt> {
        self.constraint_literal_eval(e).ok().flatten()
    }

    /// The declared signedness of an untyped literal tree or untyped
    /// constant in a constraint: `Some(true)` when its exact value is
    /// negative (owner decision, R16 review), else `None` (it adapts to its
    /// peer).
    fn constraint_negative_literal(&self, e: &crate::ast::Expr) -> Option<bool> {
        self.constraint_literal_exact(e)
            .filter(|v| v.is_negative())
            .map(|_| true)
    }

    /// Strict fit in a constraint: an untyped literal compared or combined
    /// with a typed leaf must fit the leaf's type.
    fn constraint_literal_misfit(
        &self,
        what: &str,
        l: &crate::ast::Expr,
        r: &crate::ast::Expr,
        scope: &ConstraintScope<'_>,
    ) -> Result<(), LowerError> {
        for (lit, peer) in [(l, r), (r, l)] {
            // An untyped literal tree must be evaluable wherever it appears.
            let v = self.constraint_literal_eval(lit).map_err(|detail| {
                LowerError::Invalid(format!("in a randomize constraint: {what}: {detail}"))
            })?;
            let Some(v) = v else {
                continue;
            };
            let leaf = match &*peer.kind {
                ExprKind::Ident(_) | ExprKind::Field { .. } | ExprKind::Paren(_) => {
                    self.constraint_leaf_type(peer, scope)
                }
                ExprKind::Index { target, .. } => self.constraint_element_type(target, scope),
                _ => None,
            };
            let (w, signed) = match leaf {
                Some(IrType::UInt(Some(w))) => (w, false),
                Some(IrType::SInt(Some(w))) => (w, true),
                _ => continue,
            };
            // `+ - *` widen per ARCH: the literal need only match the
            // peer's signedness (D1).
            if ["`+`", "`-`", "`*`"]
                .iter()
                .any(|op| what == format!("operator {op}"))
            {
                continue;
            }
            if !v.fits(w, signed) {
                return Err(LowerError::Invalid(format!(
                    "in a randomize constraint: {what}: the untyped literal value {v} does not \
                     fit its operand's type {}. An untyped literal adapts to its peer only \
                     when its value fits — write a value that fits, or convert explicitly \
                     with `as sint<N>` / `as uint<N>`.",
                    super::exprs::scalar_range_spelling(w, signed)
                )));
            }
        }
        Ok(())
    }

    /// Owner decision D1 (R16 hunt 1) at a `randomize` site: reject a
    /// binary operator, or a conditional's arms, mixing operands of
    /// declared, different signedness. Unlike the constraint-IR typing,
    /// this sees the site's scope, so `t.s < lc` against an outer `uint`
    /// local, `t.s < other.u` against another record, `t.v[0] > ls` and a
    /// `foreach` variable are judged too. Returns the operand's declared
    /// signedness, if any.
    fn constraint_sign_walk(
        &self,
        e: &crate::ast::Expr,
        scope: &ConstraintScope<'_>,
    ) -> Result<Option<bool>, LowerError> {
        use crate::ast::{BinaryOp, BuiltinTy, CallArg, TypeExpr, UnaryOp};
        let walk = |x: &crate::ast::Expr| self.constraint_sign_walk(x, scope);
        let mix = |what: String, ls: bool, rs: bool| {
            let side = |signed: bool| if signed { "signed" } else { "unsigned" };
            LowerError::Invalid(format!(
                "in a randomize constraint: {what} mixes signed and unsigned operands \
                 (left is {}, right is {}). Signed and unsigned values never combine \
                 implicitly — convert one operand explicitly with `as sint<N>` or \
                 `as uint<N>`.",
                side(ls),
                side(rs),
            ))
        };
        if let Some(negative) = self.constraint_negative_literal(e) {
            return Ok(Some(negative));
        }
        match &*e.kind {
            ExprKind::Ident(_) | ExprKind::Field { .. } => {
                Ok(match self.constraint_leaf_type(e, scope) {
                    Some(IrType::UInt(Some(_))) => Some(false),
                    Some(IrType::SInt(Some(_))) => Some(true),
                    _ => None,
                })
            }
            ExprKind::Paren(inner) => walk(inner),
            ExprKind::Cast { expr, ty } => {
                walk(expr)?;
                Ok(match ty {
                    TypeExpr::Builtin {
                        name: BuiltinTy::SInt | BuiltinTy::SIntCap,
                        ..
                    } => Some(true),
                    TypeExpr::Builtin {
                        name: BuiltinTy::UInt | BuiltinTy::UIntCap | BuiltinTy::Bits,
                        ..
                    } => Some(false),
                    _ => None,
                })
            }
            ExprKind::Unary { op, expr } => {
                let inner = walk(expr)?;
                Ok(match op {
                    UnaryOp::Neg | UnaryOp::BitNot => inner,
                    _ => None,
                })
            }
            ExprKind::Binary { op, lhs, rhs } => {
                let (l, r) = (walk(lhs)?, walk(rhs)?);
                match op {
                    BinaryOp::Shl | BinaryOp::Shr => {
                        // An untyped literal shifted by a non-constant
                        // amount has no width (owner decision, R16 review).
                        let lit = self.constraint_literal_eval(lhs).map_err(|detail| {
                            LowerError::Invalid(format!("in a randomize constraint: {detail}"))
                        })?;
                        let count = self.constraint_literal_eval(rhs).map_err(|detail| {
                            LowerError::Invalid(format!("in a randomize constraint: {detail}"))
                        })?;
                        if lit.is_some() && count.is_none() {
                            let mut text = String::new();
                            crate::pretty::print_expr(&mut text, lhs);
                            return Err(LowerError::Invalid(format!(
                                "in a randomize constraint: an untyped literal shifted by a \
                                 non-constant amount has no width: give it one with a cast, \
                                 e.g. `({text} as uint<16>) {} ...`.",
                                if matches!(op, BinaryOp::Shl) {
                                    "<<"
                                } else {
                                    ">>"
                                }
                            )));
                        }
                        Ok(l)
                    }
                    BinaryOp::AndAnd
                    | BinaryOp::OrOr
                    | BinaryOp::AndKw
                    | BinaryOp::OrKw
                    | BinaryOp::PipeImplies
                    | BinaryOp::PipeImpliesNext
                    | BinaryOp::Throughout
                    | BinaryOp::Within
                    | BinaryOp::Intersect
                    | BinaryOp::In
                    | BinaryOp::Inside => Ok(None),
                    _ => {
                        if let (Some(ls), Some(rs)) = (l, r) {
                            if ls != rs {
                                return Err(mix(
                                    format!("operator `{}`", crate::pretty::binary_op_str(*op)),
                                    ls,
                                    rs,
                                ));
                            }
                        }
                        if !matches!(
                            op,
                            BinaryOp::AddWrap | BinaryOp::SubWrap | BinaryOp::MulWrap
                        ) {
                            self.constraint_literal_misfit(
                                &format!("operator `{}`", crate::pretty::binary_op_str(*op)),
                                lhs,
                                rhs,
                                scope,
                            )?;
                        }
                        Ok(match op {
                            BinaryOp::Eq
                            | BinaryOp::Ne
                            | BinaryOp::Lt
                            | BinaryOp::Le
                            | BinaryOp::Gt
                            | BinaryOp::Ge => None,
                            BinaryOp::AddWrap | BinaryOp::SubWrap | BinaryOp::MulWrap => {
                                Some(false)
                            }
                            _ => l.or(r),
                        })
                    }
                }
            }
            ExprKind::Ternary {
                cond,
                then_branch,
                else_branch,
            } => {
                walk(cond)?;
                let (t, f) = (walk(then_branch)?, walk(else_branch)?);
                if let (Some(ts), Some(fs)) = (t, f) {
                    if ts != fs {
                        return Err(mix("a conditional `? :`".to_string(), ts, fs));
                    }
                }
                Ok(t.or(f))
            }
            ExprKind::Membership { expr, set } => {
                walk(expr)?;
                walk(set)?;
                // Strict fit: each literal member or range bound is
                // compared with `expr`, so it must fit `expr`'s type.
                let mut members = Vec::new();
                fn collect<'e>(e: &'e crate::ast::Expr, out: &mut Vec<&'e crate::ast::Expr>) {
                    match &*e.kind {
                        ExprKind::Paren(inner) => collect(inner, out),
                        ExprKind::SetLit(items) => items.iter().for_each(|i| collect(i, out)),
                        ExprKind::RangeLit { lo, hi, .. } => {
                            lo.iter().chain(hi.iter()).for_each(|b| collect(b, out))
                        }
                        _ => out.push(e),
                    }
                }
                collect(set, &mut members);
                for member in members {
                    self.constraint_literal_misfit("a membership test `in`", expr, member, scope)?;
                }
                Ok(None)
            }
            ExprKind::SetLit(items) => {
                for item in items {
                    walk(item)?;
                }
                Ok(None)
            }
            ExprKind::RangeLit { lo, hi, .. } => {
                if let Some(lo) = lo {
                    walk(lo)?;
                }
                if let Some(hi) = hi {
                    walk(hi)?;
                }
                Ok(None)
            }
            ExprKind::Index { target, index } => {
                walk(index)?;
                Ok(match self.constraint_element_type(target, scope) {
                    Some(IrType::UInt(Some(_))) => Some(false),
                    Some(IrType::SInt(Some(_))) => Some(true),
                    _ => None,
                })
            }
            ExprKind::Call { args, .. } => {
                for arg in args {
                    match arg {
                        CallArg::Expr(x) | CallArg::Named { value: x, .. } => {
                            walk(x)?;
                        }
                    }
                }
                Ok(None)
            }
            ExprKind::SoftConstraint(soft) => {
                walk(&soft.expr)?;
                Ok(None)
            }
            ExprKind::ForEachConstraint { var, iter, body } => {
                walk(iter)?;
                let mut inner = scope.clone();
                inner
                    .bound
                    .push((var.name.clone(), self.constraint_element_type(iter, scope)));
                for clause in body {
                    self.constraint_sign_walk(clause, &inner)?;
                }
                Ok(None)
            }
            _ => Ok(None),
        }
    }

    /// Lower a tseq generator call (`RandomTxns(5)`) into a
    /// `CallTarget::Tseq` edge. Arguments retain their declared scalar,
    /// record, or sequence type and are lowered like other call arguments;
    /// named args are rejected (tseq params are positional, matching v1).
    pub(crate) fn lower_tseq_call(
        &mut self,
        name: &str,
        args: &[crate::ast::CallArg],
        call_span: crate::lexer::Span,
    ) -> Result<Expr, LowerError> {
        // v1 drops argument names and binds by position here too:
        // measured, `RandomTxns(n = 5)` emits `RandomTxns(5)` against
        // `auto RandomTxns = [&](uint64_t n)` — byte-identical to the
        // positional call. The names ride in `ctx.tseqs` for this.
        let Some((function, _, param_names, param_tys)) = self.ctx.tseqs.get(name) else {
            self.record_error_span(call_span);
            return Err(LowerError::Invalid(format!(
                "tseq call references missing declaration `{name}`"
            )));
        };
        let function = *function;
        let param_names = param_names.clone();
        let param_tys = param_tys.clone();
        super::reject_misplaced_named_args(
            args,
            &param_names,
            &format!("tseq call `{name}(...)`"),
        )?;
        if args.len() != param_tys.len() {
            self.record_error_span(call_span);
            return Err(LowerError::Invalid(format!(
                "tseq `{name}` takes {} argument(s), call passes {}",
                param_tys.len(),
                args.len()
            )));
        }
        let arg_exprs: Vec<&crate::ast::Expr> = args
            .iter()
            .map(|arg| match arg {
                crate::ast::CallArg::Expr(expr)
                | crate::ast::CallArg::Named { value: expr, .. } => expr,
            })
            .collect();
        let slots = vec![format!("parameter of tseq `{name}`"); param_tys.len()];
        let lowered = self.lower_checked_ordered_args(&arg_exprs, &param_tys, &slots, false)?;
        Ok(Expr::Call(
            crate::ir::CallTarget::Tseq {
                function,
                name: name.to_string(),
            },
            lowered,
        ))
    }

    /// `yield e` inside a `tseq` body — append a value onto the sequence
    /// accumulator. The accumulator is the tseq function's `ret` local (set
    /// by `tseqs::lower_tseq` via `set_tseq_result`); v1 emits
    /// `_result.push_back(<e>)`.
    ///
    /// For a `RecordSeq` accumulator the yielded value must be a record
    /// local whose type matches the accumulator's element record (a
    /// type mismatch would fail to compile in v1's `push_back`). For a
    /// scalar `Seq` accumulator any scalar expression is yielded (lowered
    /// like a `let`-RHS scalar; DUT reads hoisted into the current block).
    fn lower_yield(&mut self, value: &crate::ast::Expr) -> Result<(), LowerError> {
        let Some(seq) = self.tseq_result else {
            // v1 raises its own "`yield` outside a `tseq` body is not
            // supported in v0 cpp_tb" here, so it is not an escape hatch.
            return Err(not_implemented(
                "`yield` outside a `tseq` body",
                "yield is only valid inside a `tseq ... end tseq` body",
                V1Status::Rejects,
            ));
        };
        let elem = self
            .seq_of_local(seq)
            .expect("tseq accumulator is always RecordSeq/Seq-typed");
        match elem {
            // Scalar-element sequence: yield any scalar expression.
            IrType::UInt(_) | IrType::SInt(_) | IrType::Bool | IrType::Unknown => {
                let v = self.lower_expr_no_ports(value)?;
                if matches!(self.expr_type(&v), Some(IrType::String)) {
                    self.record_error_span(value.span);
                    return Err(LowerError::Invalid(
                        "`yield` does not support String values; TSeq elements must be numeric, boolean, or record values"
                            .into(),
                    ));
                }
                // A scalar-element sequence must not accept a RECORD.
                // Without this the record local is pushed verbatim and
                // the emitter writes `std::vector<int64_t>::push_back(t)`
                // with `t` a struct — uncompilable C++, no diagnostic.
                //
                // Previously unreachable: every scalar-element seq came
                // from an explicit `TSeq<uint<N>>`, and a body yielding a
                // record against that annotation was caught by the type
                // in the annotation. Defaulting an UNANNOTATED tseq to a
                // scalar element made it reachable — the check the
                // narrower gate had been providing for free.
                if let Expr::Local(id) = &v {
                    // Any NON-SCALAR local, not just a record: a
                    // sequence-typed one (`let xs = Inner(2); yield xs`)
                    // slips through a record-only check and pushes a
                    // `std::vector` into a `std::vector<int64_t>` just
                    // as silently.
                    let want = match self.local_type(*id) {
                        IrType::UInt(_) | IrType::SInt(_) | IrType::Bool | IrType::Unknown => None,
                        IrType::Record(rid) => Some(self.ctx.records[rid.index()].name.clone()),
                        other => Some(format!("{other:?}")),
                    };
                    if let Some(what) = want {
                        // v1 accepts this and emits the mismatched
                        // `push_back` — same behaviour, and so the same
                        // classification, as the sibling bad-element-type
                        // arm in `tseqs.rs`.
                        return Err(not_implemented(
                            "`yield` of a non-scalar value in a tseq whose element type is a \
                             scalar",
                            format!(
                                "annotate the tseq with `-> TSeq<{what}>`; v1 emits the \
                                 mismatched `push_back`, which does not compile"
                            ),
                            V1Status::EmitsUncompilable,
                        ));
                    }
                }
                self.push(Stmt::SeqPush { seq, value: v });
                Ok(())
            }
            // Record-element sequence: yield any expression that produces
            // the accumulator's record type. v1 emits the expression
            // directly into `push_back`, so parenthesized locals and
            // record-valued ternaries are just as valid as a bare local.
            IrType::Record(elem_rid) => {
                let v = self.lower_expr_no_ports(value)?;
                if matches!(self.expr_type(&v), Some(IrType::String)) {
                    self.record_error_span(value.span);
                    return Err(LowerError::Invalid(
                        "`yield` does not support String values; TSeq elements must be numeric, boolean, or record values"
                            .into(),
                    ));
                }
                if self.record_id_of_expr(&v) != Some(elem_rid) {
                    // A distinct record, scalar or malformed record
                    // expression is accepted by v1's frontend and pasted
                    // into `vector<Elem>::push_back`, where C++ rejects it.
                    // Keep that measured classification while widening the
                    // successful path from locals to record expressions.
                    return Err(not_implemented(
                        &format!(
                            "`yield` whose value is not a `{}` record expression",
                            self.ctx.records[elem_rid.index()].name
                        ),
                        "yield an expression of the tseq's record type; v1 emits the \
                         mismatched `push_back`, which does not compile",
                        V1Status::EmitsUncompilable,
                    ));
                }
                self.push(Stmt::SeqPush { seq, value: v });
                Ok(())
            }
            expected @ IrType::FixedVec { .. } => {
                let saved = self.vec_read_ok;
                let saved_span = self.vec_read_span;
                self.vec_read_ok = true;
                self.vec_read_span = Some(super::exprs::unparen_expr(value).span);
                let v = self.lower_expr_no_ports(value);
                self.vec_read_ok = saved;
                self.vec_read_span = saved_span;
                let v = v?;
                let actual = self.ir_whole_vec_type(&v);
                if actual.as_ref() != Some(&expected) {
                    return Err(LowerError::Invalid(format!(
                        "`yield` into a fixed-vector tseq expects {expected:?}, got {actual:?}"
                    )));
                }
                self.push(Stmt::SeqPush { seq, value: v });
                Ok(())
            }
            other => Err(LowerError::Invalid(format!(
                "tseq accumulator has unexpected element type {other:?} (lowering bug)"
            ))),
        }
    }

    /// A registration statement installs something that outlives the
    /// statement — a `_checkers` closure, an event subscriber. That is
    /// only sound in a test's own `run`/`check` body, where the statement
    /// runs at most once (conditional registration is allowed). Loops
    /// cannot register because each iteration would append a new closure.
    /// Anywhere else (a transactor method, a helper,
    /// another handler's body) it would re-register on every call, and
    /// its `[&]` capture would outlive the parameters it captured.
    fn require_test_body(&self, what: &str) -> Result<(), LowerError> {
        if self.in_test_body {
            if !self.loop_stack.is_empty() {
                return Err(not_implemented(
                    &format!("{what} inside a loop"),
                    "a registration persists for the simulation and must execute at most once \
                     per run/check invocation — move it outside the loop",
                    V1Status::SilentlyMisLowers,
                ));
            }
            return Ok(());
        }
        // v1 is no escape hatch here: it emits the registration inline in
        // the method/helper lambda, so the program builds and then
        // re-registers on every call while its `[&]` capture reads
        // parameters that died with the call.
        Err(not_implemented(
            &format!("{what} outside a test's `run`/`check` body"),
            "a registration installs a closure that outlives the statement, so it must run \
             exactly once — move it into the test's `run` (or `check`) body",
            V1Status::SilentlyMisLowers,
        ))
    }

    /// Reserve a slot in the out-of-line function table BEFORE lowering
    /// the body, so a nested registration inside that body claims the
    /// NEXT slot instead of colliding on the same index. The placeholder
    /// is overwritten by `commit_pending_function`.
    fn reserve_pending_function(&mut self) -> crate::ir::FunctionId {
        let mut tables = self.side_tables.borrow_mut();
        let id = crate::ir::FunctionId(tables.pending_functions.len() as u32);
        tables
            .pending_functions
            .push(super::placeholder_function(id));
        id
    }

    fn commit_pending_function(&mut self, id: crate::ir::FunctionId, f: TbFunction) {
        self.side_tables.borrow_mut().pending_functions[id.index()] = f;
    }

    fn reserve_test_hook_site(&mut self) -> crate::ir::TestHookSiteId {
        let owner = self
            .test_hook_site_owner
            .clone()
            .expect("test-hook sites are reserved only in test bodies");
        let mut tables = self.side_tables.borrow_mut();
        let ordinal = tables.next_test_hook_site.entry(owner.clone()).or_default();
        let site = crate::ir::TestHookSiteId {
            owner,
            ordinal: *ordinal,
        };
        *ordinal += 1;
        site
    }

    /// `on <channel>(<param>) ... end on` — subscribe to a test-scope
    /// event channel or a component event field. The body becomes a
    /// ONE-parameter `FunctionKind::TestHook` function whose parameter is
    /// the payload;
    /// the registration statement pushes a closure calling it onto the
    /// channel vector, exactly as v1 pushes its inline closure.
    fn lower_event_subscription(
        &mut self,
        h: &crate::ast::OnHandler,
        callee: &AstExpr,
        args: &[CallArg],
    ) -> Result<(), LowerError> {
        self.require_test_body("an `on <event>(...)` subscription")?;
        let (event_ref, payload, display_name) = if let ExprKind::Ident(id) = &*callee.kind {
            let Some(channel) = self.lookup(&id.name) else {
                // `lookup` failing means the name is not a LOCAL here. It
                // does NOT mean the name is undefined — an earlier version
                // of this comment said so and was wrong. Measured, all of
                // these land here: a testbench component field (`s`), a
                // testbench scalar field (`seen`), the clock (`clk`), the
                // DUT binding (`dut`), an agent TYPE name (`Src`), and a
                // component METHOD name (`fire`). Every one is declared
                // somewhere in the program.
                //
                // The verdict survives anyway, and that was measured too:
                // v1 emits `<name>.push_back(...)` for each and g++ refuses
                // all six ("'s' was not declared in this scope", "request
                // for member 'push_back' in 'dut', which is of pointer type
                // 'VTop*'", and so on). The message says "names no event
                // channel in scope", which is true of all of them; it is
                // the reasoning that was over-stated, not the wording.
                //
                // MEASURED: v1 emits `nosuch.push_back([&](int64_t v) {...})`
                // — g++: "'nosuch' was not declared in this scope". A
                // program error under both backends.
                //
                // A component event path is handled by the branch below;
                // this diagnostic is only for a bare name with no local
                // event-channel binding.
                return Err(LowerError::Invalid(format!(
                    "`on {}(...)`: `{}` names no event channel in scope",
                    id.name, id.name
                )));
            };
            let IrType::Event(payload) = self.local_type(channel) else {
                return Err(LowerError::Invalid(format!(
                    "`on {}(...)`: `{}` is not an event channel",
                    id.name, id.name
                )));
            };
            (
                EventChannelRef::Local(channel),
                payload.clone(),
                id.name.clone(),
            )
        } else {
            let Some(raw) = super::components::dotted_path(callee) else {
                return Err(LowerError::Invalid(
                    "an event subscription target must be an event-channel name or component \
                     event path"
                        .to_string(),
                ));
            };
            let path = self.strip_tb_prefix(&raw).to_vec();
            if path.len() < 2 {
                return Err(LowerError::Invalid(format!(
                    "`on {}(...)` does not name a component event field",
                    path.join(".")
                )));
            }
            let head = path[0].clone();
            let explicit_tb = raw.len() >= 2
                && Some(raw[0].as_str()) == self.ctx.tb_field.as_deref()
                && self.ctx.component_fields.contains_key(&raw[1]);
            if !explicit_tb && self.lookup(&head).is_some() {
                return Err(LowerError::Invalid(format!(
                    "event subscription through local `{head}` is not supported; the receiver must be test-owned"
                )));
            }
            let Some(&head_cid) = self.ctx.component_fields.get(&head) else {
                return Err(LowerError::Invalid(format!(
                    "`on {}(...)`: `{head}` is not a component binding",
                    path.join(".")
                )));
            };
            let recv = path[..path.len() - 1].to_vec();
            let event = path.last().expect("path has event segment").clone();
            let cid = self.resolve_component_recv(head_cid, &recv[1..])?;
            let comp = &self.ctx.components[cid.index()];
            let Some(field) = comp.field(&event) else {
                return Err(LowerError::Invalid(format!(
                    "component `{}` has no event field `{event}`",
                    comp.name
                )));
            };
            let ComponentFieldKind::Event { payload } = &field.kind else {
                return Err(LowerError::Invalid(format!(
                    "component `{}.{event}` is not an event field",
                    comp.name
                )));
            };
            let activation = field.activation;
            self.require_component_activation(
                &head,
                head_cid,
                self.binding_mode(&head),
                &recv[1..],
                activation,
                "event",
                &event,
            )?;
            let display = path.join(".");
            (
                EventChannelRef::Component {
                    base: ComponentBase::Path(recv),
                    component: cid,
                    event,
                    payload: payload.clone(),
                },
                payload.clone(),
                display,
            )
        };
        // The payload binding: at most one, and a plain name. A
        // no-payload `on <ev>()` (`None`) is IMPLEMENTED, matching v1 —
        // which synthesizes a throwaway parameter and compiles (measured,
        // same as the component-definition path). Two or more remains an
        // arity error (a different construct, out of this scope).
        let param: Option<String> = match args {
            [] => None,
            [CallArg::Expr(e)] => match &*e.kind {
                ExprKind::Ident(p) => Some(p.name.clone()),
                _ => {
                    return Err(LowerError::Invalid(format!(
                        "`on {display_name}(...)`: the payload binding must be a name"
                    )))
                }
            },
            _ => {
                return Err(LowerError::Invalid(format!(
                    "`on {display_name}(...)` takes exactly one payload binding, got {}",
                    args.len()
                )))
            }
        };

        let site = self.reserve_test_hook_site();
        let pending_id = self.reserve_pending_function();
        let param_ty = match payload {
            // `scalar_ir_type()`, which keeps the DECLARED width. This
            // arm open-coded the conversion with `None` — the comment
            // above it said the param "IS widthless" — and that is what
            // made a wide payload unrepresentable downstream.
            crate::ir::EventPayload::Scalar { .. }
            | crate::ir::EventPayload::Record(_)
            | crate::ir::EventPayload::FixedVec { .. } => payload.value_ir_type(),
        };
        let mut b = FuncBuilder::new(self.ctx, self.helpers, self.side_tables);
        super::reserve_tb_record_names(&mut b, self.ctx);
        // The payload binding is local 0, which is the verifier's
        // parameter convention (`locals[..params.len()]` mirror the
        // params one-to-one and are defined at entry). A named binding is a
        // resolvable local (`declare`); a synthesized no-payload slot is a
        // fresh TEMP — pushed for the signature but NOT entered in the name
        // scope, so a body identifier resolves to what it names rather than
        // shadowing to the throwaway param, matching v1.
        let p = match &param {
            Some(name) => b.declare(name),
            None => b.fresh_temp(),
        };
        b.set_local_type(p, param_ty.clone());
        b.lower_block_stmts(&h.body)?;
        if !b.is_terminated() {
            b.terminate(Terminator::Return);
        }
        let mut f = b.finish(
            pending_id,
            crate::ir::TestHookMember::EventSubscription(site.clone()).function_name(""),
            crate::ir::FunctionKind::TestHook {
                member: crate::ir::TestHookMember::EventSubscription(site.clone()),
            },
            self.ctx.owner,
        )?;
        // Build the param from the local's final (de-duplicated / synthesized)
        // name — the emitter takes the signature name from the local.
        let name = f.locals[p.index()].name.clone();
        f.params = vec![crate::ir::TypedParam { name, ty: param_ty }];

        self.commit_pending_function(pending_id, f);
        self.push(Stmt::EventSubscribe {
            site,
            event: event_ref,
            handler: pending_id,
        });
        Ok(())
    }

    /// A statement-position `on ... end on` handler inside a run or check
    /// body (spec §7.10 and the cycle-trigger form).
    ///
    /// Two shapes lower: the cycle trigger (`on <bool-expr>`, gated on the
    /// declared edge mode) and the periodic form (`on <N> cycles`). Both
    /// become a `_checkers` / `_post_eval_services` closure installed at
    /// this statement's position, which is where v1's `emit_cycle_trigger`
    /// pushes them — a handler written after a `wait` never observes the
    /// earlier cycles under either backend.
    ///
    /// The remaining shapes stay out of subset with precise messages:
    /// method hooks (`on <obj>.<m> pre/post`) need the reference-capturing
    /// hook vectors the component path owns, and event subscriptions
    /// (`on <ev>(arg)`) need a subscriber list on a component field.
    fn lower_on_handler(&mut self, h: &crate::ast::OnHandler) -> Result<(), LowerError> {
        use crate::ir::{CycleHandlerKind, CycleHandlerSchema};
        self.require_test_body("an `on ... end on` handler")?;
        if h.hook.is_some() {
            // A hook side in statement position splits on the TRIGGER,
            // because v1 does. v1 routes any hooked `on` here through
            // its method-hook resolver, which wants an `<obj>.<method>`
            // path and refuses anything else outright.
            //
            //   * `on s.send pre` — v1 emits the same
            //     `<Type>_<method>_pre.push_back` registration a
            //     test-scope hook gets, so `--codegen v1` is a real
            //     escape hatch and this stays `Unsupported`.
            //   * `on <bool-expr> pre`, `on <N> cycles pre`,
            //     `on ev(x) pre` — v1 REFUSES ("obj.method must resolve
            //     to a `hookable` on a known component type"). Pointing
            //     at v1 there sends the user to a second error.
            //
            // The destination named below used to be "the component or
            // testbench", and BOTH of those fail — a hook in a component
            // body hits `components::validate_cycle_handler` and one in
            // a `testbench` declaration hits the testbench-scope arm in
            // `mod.rs`. The destination that works is the test / `impl
            // ... for` body, against a DIRECT transactor field, which is
            // what `axilite_hooks_test` exercises in the equivalence
            // registry. (A path that is well-formed but does not resolve
            // to a `hookable` — `w.plain`, `nosuch.send` — is refused by
            // v1 too; those keep the suggestion, and the user lands on
            // v1's own precise message rather than on silence.)
            // The phase is called out separately from the trigger shape:
            // both are `Rejects`, but "not a method path" would be a
            // false explanation for `on s.send pre phase post_eval`,
            // whose path is fine and whose phase is not.
            if h.phase == crate::ast::OnPhase::PostEval {
                return Err(not_implemented(
                    "a `phase post_eval` modifier on a `pre`/`post` hook in statement position",
                    "v1 refuses a phase modifier on a method hook and suggests a \
                     cycle-trigger `on <expr> phase post_eval` instead",
                    V1Status::Rejects,
                ));
            }
            if !super::is_v1_method_hook_shape(h) {
                return Err(not_implemented(
                    "a `pre`/`post` hook on a non-method-path `on` handler in statement position",
                    "a hook side names a method to wrap; v1 routes every hooked `on` through \
                     its method-hook resolver and refuses a trigger that is not an \
                     `<obj>.<method>` path",
                    V1Status::Rejects,
                ));
            }
            // Shape is not resolution, and this arm used to stop at
            // shape. `is_v1_method_hook_shape` accepts any dotted path
            // of the right length, so `drv.send.x`, `nosuch.send`,
            // `drv.plain` and `dut.rst.x` all reached the suggestion
            // below — and MEASURED, v1 refuses every one of them with
            // "obj.method must resolve to a `hookable` on a known
            // component type", while the resolving `drv.send` emits.
            // So the suggestion was honest for exactly one of the five
            // and misdirection for the rest.
            //
            // This is v1's own condition, and it is the same check the
            // test-scope arm in `mod.rs` makes: does `<obj>.<method>`
            // name a `hookable` on a transactor or component testbench
            // field? Checked in the recoverable direction — a miss
            // yields the honest `Rejects`, and a hit only ever upgrades
            // to the suggestion.
            let Some((target, params)) = resolve_statement_method_hook_target(self, h)? else {
                return Err(not_implemented(
                    "a `pre`/`post` hook whose path names no `hookable` in statement position",
                    "v1 routes every hooked `on` through its method-hook resolver and \
                     refuses a path that does not resolve to a `hookable` on a known \
                     component type, so it is not a way to run this program",
                    V1Status::Rejects,
                ));
            };
            let captures = self.method_hook_captures(&params, &h.body);
            let capture_params: Vec<TypedParam> = captures
                .iter()
                .map(|(name, local)| TypedParam {
                    name: name.clone(),
                    ty: self.local_type(*local).clone(),
                })
                .collect();
            let site = self.reserve_test_hook_site();
            let pending_id = self.reserve_pending_function();
            let hook_fn = super::lower_method_hook_body(
                pending_id,
                crate::ir::TestHookMember::MethodSubscription(site.clone()).function_name(""),
                self.ctx.owner,
                &params,
                &capture_params,
                &h.body,
                self.ctx,
                self.helpers,
                self.side_tables,
                crate::ir::TestHookMember::MethodSubscription(site.clone()),
            )?;
            self.commit_pending_function(pending_id, hook_fn);
            self.push(Stmt::MethodHookSubscribe {
                site,
                target,
                side: h.hook.expect("hook branch has a side"),
                handler: pending_id,
                captures: captures.into_iter().map(|(_, local)| local).collect(),
            });
            return Ok(());
        }
        // `on e(v) ... end on` — an event subscription. A test-scope
        // channel (`let e : event<T>`) subscribes here; a component's
        // `event` FIELD is reached through the component path instead,
        // which a statement position cannot name.
        if !h.periodic {
            if let ExprKind::Call { callee, args } = &*h.event.kind {
                return self.lower_event_subscription(h, callee, args);
            }
        }

        let kind = if h.periodic {
            // A non-positive LITERAL remains outside the supported source
            // subset: v1 emits a registration its own `period > 0` guard
            // never fires. A runtime scalar expression is different here:
            // statement-position registration occurs after the surrounding
            // run/check locals have been declared, so the closure can capture
            // and re-read them exactly like v1.
            //
            //   * a named period — v1 registers the closure where the
            //     statement is WRITTEN, after the impl's `let`s, so it
            //     resolves correctly. Built and run: 10 firings in 21
            //     cycles at period 2, with a shadowing `const` present.
            //     That is the escape hatch this arm's suggestion offers,
            //     and it is real. (Divergence 78 — the same construct
            //     mis-lowers at four other landings precisely because
            //     they register ABOVE the `let`s.)
            //   * `on 0 cycles` — v1 emits the handler and its own
            //     `period > 0` guard never lets it fire. Built and run:
            //     0 firings in 21 cycles. The program asked for a
            //     handler and got a no-op, silently.
            //
            let bare_period = super::exprs::unparen_expr(&h.event);
            if let ExprKind::Call { callee, .. } = &*bare_period.kind {
                if let ExprKind::Ident(helper) = &*callee.kind {
                    if self.helpers.contains(&helper.name) {
                        if self
                            .lookup(&helper.name)
                            .is_some_and(|local| matches!(self.local_type(local), IrType::Event(_)))
                        {
                            return Err(not_implemented(
                                "a bare helper call shadowed by an event local as a statement-position periodic handler period",
                                format!(
                                    "v1 resolves `{0}.push_back(...)` to the same-named local \
                                     event channel and installs a subscriber instead of a \
                                     periodic checker, so the requested period is silently lost — \
                                     rename the event or bind the helper result to a differently \
                                     named `let` before the handler",
                                    helper.name
                                ),
                                V1Status::SilentlyMisLowers,
                            ));
                        }
                        return Err(not_implemented(
                            "a bare helper call used as a statement-position periodic handler period",
                            format!(
                                "v1 emits `{0}.push_back(...)` as though `{0}` were an event \
                                 channel, but `{0}` is a helper callable, so the generated C++ \
                                 does not compile — bind the helper result to a `let` before the \
                                 handler and use that name as the period",
                                helper.name
                            ),
                            V1Status::EmitsUncompilable,
                        ));
                    }
                }
            }
            if is_non_positive_period_literal(&h.event) {
                return Err(not_implemented(
                    "an `on <N> cycles` handler with a non-positive literal period",
                    "a non-positive literal makes v1 emit a handler its own `period > 0` guard \
                     never fires, so the registration is a silent no-op",
                    V1Status::SilentlyMisLowers,
                ));
            }
            // The expression lives in a per-cycle closure but may capture
            // locals already initialized at this statement position. Reuse
            // the concurrent-expression escape guard: pure expressions and
            // live port reads remain inline, while anything that pushes a
            // statement or splits the CFG is rejected instead of being
            // evaluated once and cached at registration.
            let period =
                self.with_check_body(&[], "a statement-position periodic handler period", |b| {
                    b.lower_expr(&h.event)
                })?;
            if !matches!(
                self.expr_type(&period),
                Some(IrType::UInt(_) | IrType::SInt(_) | IrType::Unknown) | None
            ) {
                return Err(LowerError::Invalid(
                    "a statement-position periodic handler period must be an integer scalar"
                        .to_string(),
                ));
            }
            CycleHandlerKind::Periodic { period }
        } else {
            // The trigger is re-evaluated every cycle inside the
            // registration closure, which owns no statement slot — same
            // constraint as a concurrent check body.
            let trigger = self.with_check_body(&[], "an `on <bool-expr>` trigger", |b| {
                b.lower_expr(&h.event)
            })?;
            self.validate_truth_expr(&trigger, "cycle-handler trigger")?;
            CycleHandlerKind::Trigger {
                trigger,
                edge: crate::ir::CycleEdge::from_ast(h.edge),
            }
        };

        // The body becomes its own zero-parameter `TestHook` function.
        // It cannot see the enclosing function's locals (run and hook are
        // separate IR functions, so v1's shared `[&]` capture is not
        // representable); testbench fields and DUT ports resolve as usual,
        // and an unresolved name is reported by the ordinary lookup path.
        let site = self.reserve_test_hook_site();
        let pending_id = self.reserve_pending_function();
        let mut b = FuncBuilder::new(self.ctx, self.helpers, self.side_tables);
        super::reserve_tb_record_names(&mut b, self.ctx);
        b.lower_block_stmts(&h.body)?;
        if !b.is_terminated() {
            b.terminate(Terminator::Return);
        }
        let f = b.finish(
            pending_id,
            crate::ir::TestHookMember::StatementCycle(site.clone()).function_name(""),
            crate::ir::FunctionKind::TestHook {
                member: crate::ir::TestHookMember::StatementCycle(site.clone()),
            },
            self.ctx.owner,
        )?;

        self.commit_pending_function(pending_id, f);
        let id = {
            let mut tables = self.side_tables.borrow_mut();
            tables
                .synchronous_callbacks
                .push(super::SynchronousCallbackSite {
                    function: pending_id,
                    pending: true,
                    kind: super::SynchronousCallbackKind::StatementCycle,
                    source_id: self.ctx.source_id,
                    span: h.span,
                });
            let id = crate::ir::CycleHandlerId(tables.cycle_handlers.len() as u32);
            tables.cycle_handlers.push(CycleHandlerSchema {
                site,
                kind,
                function: pending_id,
                phase: crate::ir::HandlerPhase::from_ast(h.phase),
            });
            id
        };
        self.push(Stmt::CycleHandler(id));
        Ok(())
    }

    /// An explicit `assert property NAME` / `assume property NAME` /
    /// `cover property NAME` whose `NAME` is not a declared property.
    ///
    /// The `property` keyword does not change v1's dispatch (it classifies
    /// on the property table alone), so v1 falls through to the immediate
    /// form and emits the bare identifier — a name that does not exist in
    /// the generated C++. The keyword does, however, state the author's
    /// intent unambiguously, so name it in the diagnostic instead of
    /// letting the generic unresolved-name path report it. A program
    /// error under every backend, hence `Invalid` — no `--codegen v1`
    /// suggestion.
    fn reject_unknown_named_property(
        &self,
        kw: &str,
        v: &crate::ast::Verify,
    ) -> Result<(), LowerError> {
        if !v.property_kw {
            return Ok(());
        }
        let Some(expr) = &v.expr else {
            return Ok(());
        };
        if let ExprKind::Ident(id) = &*expr.kind {
            if !self.ctx.properties.contains_key(&id.name) {
                return Err(LowerError::Invalid(format!(
                    "{kw} property `{}`: no property declaration with that name",
                    id.name
                )));
            }
        }
        Ok(())
    }

    /// The check-body operand of a `assert`/`assume`/`cover`: a bare
    /// identifier naming a declared `property` resolves to that
    /// property's body, everything else is the written expression. Same
    /// resolution v1 performs at the reference site.
    fn resolve_check_body(&self, expr: &AstExpr) -> AstExpr {
        if let ExprKind::Ident(id) = &*expr.kind {
            if let Some(body) = self.ctx.properties.get(&id.name) {
                return body.clone();
            }
        }
        expr.clone()
    }

    /// Lower one concurrent check body (a property shape or a cover
    /// predicate) with the temporal latch slots pre-assigned.
    ///
    /// A check body executes inside a per-cycle closure that owns no
    /// statement slot, so nothing it lowers may push a statement into the
    /// current block: a hoisted DUT read, an inlined impure helper, or a
    /// transactor call edge would run ONCE at registration instead of
    /// every cycle. `f` is run with `temporal_slots` installed and the
    /// block's statement count is checked afterwards; a body that pushed
    /// is rejected rather than silently mis-lowered.
    fn with_check_body<T>(
        &mut self,
        temporals: &[crate::codegen::source_transform::Temporal],
        construct: &str,
        f: impl FnOnce(&mut Self) -> Result<T, LowerError>,
    ) -> Result<T, LowerError> {
        let saved = std::mem::take(&mut self.temporal_slots);
        for (i, t) in temporals.iter().enumerate() {
            let kind = match t.kind {
                crate::ast::SystemFn::Past => crate::ir::TemporalFn::Past,
                crate::ast::SystemFn::Rose => crate::ir::TemporalFn::Rose,
                crate::ast::SystemFn::Fell => crate::ir::TemporalFn::Fell,
                crate::ast::SystemFn::Stable => crate::ir::TemporalFn::Stable,
                // `collect_temporal_occurrences` only yields the four
                // temporal readings; `clog2` is filtered out upstream.
                crate::ast::SystemFn::Clog2 => continue,
            };
            self.temporal_slots
                .insert(self.source_site(t.call_span), (i as u32, kind));
        }
        // A body that pushes a statement, opens a block, or moves the
        // cursor has escaped the closure: an inlined suspending helper
        // splits the CFG, so checking the current block's length alone
        // would miss it.
        let before = (
            self.current,
            self.blocks.len(),
            self.blocks[self.current].stmts.len(),
        );
        let out = f(self);
        self.temporal_slots = saved;
        let out = out?;
        let after = (
            self.current,
            self.blocks.len(),
            self.blocks[self.current].stmts.len(),
        );
        if after != before {
            // A sync-wait terminator somewhere in the inlined CFG does not
            // prove that v1 calls `tick()`: `wait 0 cycles`, a runtime count,
            // or a conditional/unreachable wait may execute zero iterations.
            // Restrict the recursion verdict to the shape that guarantees at
            // least one tick on every evaluation: the entry block ends in an
            // unconditional positive-literal synchronous wait.
            let guaranteed_sync_tick = matches!(
                &self.blocks[before.0].term,
                Some(Terminator::WaitCyclesSync(
                    Expr::Literal { value, .. },
                    _
                )) if *value > 0
            );
            let is_concurrent_check =
                construct.starts_with("a concurrent ") || construct == "a `cover` witness";
            if guaranteed_sync_tick && is_concurrent_check {
                return Err(not_implemented(
                    construct,
                    "v1 evaluates the suspending helper inside the per-cycle checker and its \
                     synchronous `tick()` re-enters that same checker, causing unbounded \
                     recursion when the expression is evaluated — move the helper call out \
                     of the concurrent expression",
                    V1Status::SilentlyMisLowers,
                ));
            }
            if guaranteed_sync_tick && construct == "a statement-position periodic handler period" {
                return Err(not_implemented(
                    construct,
                    "v1 evaluates the composite period inside the per-cycle checker; its \
                     inlined helper executes a synchronous `tick()` that re-enters the same \
                     checker, causing unbounded recursion — bind the helper result before \
                     registering the handler",
                    V1Status::SilentlyMisLowers,
                ));
            }
            if guaranteed_sync_tick && construct == "an `on <bool-expr>` trigger" {
                return Err(not_implemented(
                    construct,
                    "v1 evaluates the composite trigger inside the per-cycle checker; its \
                     inlined helper executes a synchronous `tick()` that re-enters the same \
                     checker, causing unbounded recursion — bind the helper result before \
                     registering the handler",
                    V1Status::SilentlyMisLowers,
                ));
            }
            return Err(LowerError::Invalid(format!(
                "{construct} must be a side-effect-free per-cycle expression; this body \
                 needs a statement-level step (a hoisted DUT read, an inlined helper, or \
                 a transactor call)"
            )));
        }
        Ok(out)
    }

    /// Lower the latch operands of a check body. Each is lowered with NO
    /// slot map installed, so a nested `past(past(x))` is rejected by the
    /// ordinary temporal-system-call gate rather than silently aliasing a
    /// slot (v1's occurrence walk likewise does not recurse into operands).
    fn lower_temporal_slots(
        &mut self,
        temporals: &[crate::codegen::source_transform::Temporal],
        construct: &str,
    ) -> Result<Vec<crate::ir::TemporalSlot>, LowerError> {
        let mut out = Vec::with_capacity(temporals.len());
        for t in temporals {
            let inner = self.with_check_body(&[], construct, |b| b.lower_expr(&t.inner))?;
            self.validate_truth_expr(&inner, "temporal operand")?;
            out.push(crate::ir::TemporalSlot { inner });
        }
        Ok(out)
    }

    /// `assert`/`assume` whose operand names a declared property or
    /// carries a temporal operator: a concurrent check registered here
    /// and evaluated on every primary-clock edge from this point on.
    fn lower_property_check(
        &mut self,
        severity: crate::ir::PropertySeverity,
        v: &crate::ast::Verify,
        raw: &AstExpr,
    ) -> Result<(), LowerError> {
        use crate::ast::BinaryOp;
        use crate::ir::{PropertyCheckSchema, PropertyShape};

        let construct = match severity {
            crate::ir::PropertySeverity::Fail => "a concurrent `assert`",
            crate::ir::PropertySeverity::AssumeFail => "a concurrent `assume`",
        };
        self.require_test_body(construct)?;
        let body = self.resolve_check_body(raw);
        let temporals = crate::codegen::source_transform::collect_temporal_occurrences(&body);
        let slots = self.lower_temporal_slots(&temporals, construct)?;

        let shape = match &*body.kind {
            ExprKind::Binary {
                op: op @ (BinaryOp::PipeImplies | BinaryOp::PipeImpliesNext),
                lhs,
                rhs,
            } => {
                let next = matches!(op, BinaryOp::PipeImpliesNext);
                let (ante, cons) = self.with_check_body(&temporals, construct, |b| {
                    Ok((b.lower_expr(lhs)?, b.lower_expr(rhs)?))
                })?;
                self.validate_truth_expr(&ante, "property antecedent")?;
                self.validate_truth_expr(&cons, "property consequent")?;
                if next {
                    PropertyShape::ImpliesNext { ante, cons }
                } else {
                    PropertyShape::Implies { ante, cons }
                }
            }
            _ => {
                let invariant =
                    self.with_check_body(&temporals, construct, |b| b.lower_expr(&body))?;
                self.validate_truth_expr(&invariant, "property condition")?;
                PropertyShape::Invariant(invariant)
            }
        };

        // `assert <temporal> else fail("...")` — the clause names what
        // the failure means, which is strictly more useful than the
        // generic property line, so it replaces it. The message renders
        // in the same per-cycle closure as the condition, so it is held
        // to the same rule: it may read locals and ports, but it may not
        // push a statement into the test.
        //
        // Lowered with NO slot map, like a latch operand. `lower_fmt`
        // re-parses each `${…}` capture as a standalone fragment, whose
        // spans are relative to the fragment rather than to the file, so
        // a capture's span can collide with a real temporal occurrence
        // and get rewritten into that occurrence's `Expr::TemporalSlot`.
        // With the map empty a `${past(x)}` reaches the ordinary
        // temporal gate and is rejected by name instead.
        let message = match v.else_fail.as_ref() {
            Some(e) => {
                let msg = self.else_fail_literal(e)?;
                Some(self.with_check_body(&[], construct, |b| b.lower_fmt(&msg))?)
            }
            None => None,
        };

        let id = {
            let mut tables = self.side_tables.borrow_mut();
            let id = crate::ir::PropertyCheckId(tables.property_checks.len() as u32);
            tables.property_checks.push(PropertyCheckSchema {
                tag: format!("_p_{}_{}", raw.span.start, raw.span.end),
                label: crate::codegen::source_transform::property_label(v, raw),
                severity,
                shape,
                temporals: slots,
                message,
            });
            id
        };
        self.push(Stmt::PropertyCheck(id));
        Ok(())
    }

    /// `cover <expr>` (spec §5) — a flat witness counter bumped on every
    /// primary-clock edge the predicate holds, reported at end of test.
    pub(crate) fn lower_cover(&mut self, v: &crate::ast::Verify) -> Result<(), LowerError> {
        self.reject_unknown_named_property("cover", v)?;
        let Some(raw) = &v.expr else {
            // v1 returns silently on a bodyless `cover`; the parser
            // always produces one, so this is unreachable in practice.
            return Ok(());
        };
        self.require_test_body("a `cover` witness")?;
        // A `cover` has no failure line to name: it counts the cycles
        // its predicate held and reports hit/total. The parser accepts
        // the clause on any `verify` statement, and v1 drops it here
        // without a word — the same "written, accepted, lost" shape
        // that `else fail(...)` on a concurrent `assert` had.
        if v.else_fail.is_some() {
            return Err(LowerError::Invalid(
                "`cover` counts witnesses; it has no failure to report, so an \
                 `else fail(...)` clause has nothing to name (use `assert` if the \
                 condition must hold)"
                    .to_string(),
            ));
        }
        let construct = "a `cover` witness";
        let label = match &*raw.kind {
            ExprKind::Ident(id) => id.name.clone(),
            _ => format!("cov_{}_{}", raw.span.start, raw.span.end),
        };
        let body = self.resolve_check_body(raw);
        let temporals = crate::codegen::source_transform::collect_temporal_occurrences(&body);
        let slots = self.lower_temporal_slots(&temporals, construct)?;
        let cond = self.with_check_body(&temporals, construct, |b| b.lower_expr(&body))?;
        self.validate_truth_expr(&cond, "cover condition")?;

        let id = {
            let mut tables = self.side_tables.borrow_mut();
            let id = crate::ir::CoverCheckId(tables.cover_checks.len() as u32);
            tables.cover_checks.push(crate::ir::CoverCheckSchema {
                // The index, not just the span, keys the counter: one
                // source `cover` inlined at two call sites is two
                // registrations, and two file-scope statics with the same
                // name would not compile.
                tag: format!("c{}_{}_{}", id.0, raw.span.start, raw.span.end),
                label,
                cond,
                temporals: slots,
            });
            id
        };
        self.push(Stmt::CoverCheck(id));
        Ok(())
    }

    /// `assume <plain bool>` — an immediate, point-in-time assumption.
    /// Logs `ASSUME` on violation and, unlike `assert`, does NOT bump the
    /// error counter (v1's `emit_inline_assume`).
    pub(crate) fn lower_assume(&mut self, v: &crate::ast::Verify) -> Result<(), LowerError> {
        self.reject_unknown_named_property("assume", v)?;
        let Some(expr) = &v.expr else {
            return Err(LowerError::Invalid("assume without expression".to_string()));
        };
        if crate::codegen::source_transform::is_concurrent_assertion(expr, &self.ctx.properties) {
            return self.lower_property_check(crate::ir::PropertySeverity::AssumeFail, v, expr);
        }
        // Ports stay inline (lazy eval, like an immediate assert); a
        // transactor call edge hoists ahead of the check.
        let bindings = self.source_bindings(expr);
        let ports = self.source_ports(expr);
        let cond = self.lower_expr(expr)?;
        let cond = self.hoist_transactor_calls(cond);
        self.validate_truth_expr(&cond, "assume condition")?;
        let msg = match v.else_fail.as_ref() {
            Some(e) => self.else_fail_literal(e)?,
            None => "assumption failed".to_string(),
        };
        self.lower_immediate_check(cond, &msg, true, expr, bindings, ports)
    }

    /// A destination for a queue `pop` whose value is discarded
    /// (`q.pop()` in statement position). The pop still has to run —
    /// `pop` mutates the queue, which is the whole point of writing it
    /// bare — and every IR pop carries a destination, so the value
    /// lands in a temp nothing reads. v1 emits the same call and drops
    /// the return value.
    ///
    /// Typed from the queue's exact element so both record and scalar pops
    /// declare the same storage they would have used in a bound `let`.
    fn discard_slot(&mut self, elem: crate::ir::QueueElem) -> crate::ir::LocalId {
        let dest = self.fresh_temp();
        self.set_local_type(dest, elem.ir_type());
        dest
    }

    /// The string literal in an `else fail("...")` clause. A non-literal
    /// message is rejected the same way for `assert` and `assume`, in
    /// the immediate and concurrent forms alike.
    fn else_fail_literal(&self, e: &AstExpr) -> Result<String, LowerError> {
        match &*e.kind {
            ExprKind::String(s) => Ok(s.clone()),
            _ => Err(not_implemented(
                "non-string-literal `else fail(...)` message",
                "interpolate the value into the literal instead — \
                 `else fail(\"x=${v}\")`",
                V1Status::SilentlyMisLowers,
            )),
        }
    }

    fn lower_assert(&mut self, v: &crate::ast::Verify) -> Result<(), LowerError> {
        self.reject_unknown_named_property("assert", v)?;
        let Some(expr) = &v.expr else {
            return Err(LowerError::Invalid("assert without expression".to_string()));
        };
        // Spec §2 LL(1) table: a bare identifier naming a declared
        // `property`, or any expression carrying a temporal operator, is
        // a CONCURRENT assertion (evaluated every primary-clock edge);
        // everything else is the immediate point-in-time check. The
        // legacy `property` keyword still parses but no longer changes
        // dispatch — same rule as v1's `is_concurrent_assertion`.
        if crate::codegen::source_transform::is_concurrent_assertion(expr, &self.ctx.properties) {
            return self.lower_property_check(crate::ir::PropertySeverity::Fail, v, expr);
        }
        // Ports stay inline (lazy assert eval), but a transactor-method
        // call edge cannot stay nested in the condition — hoist it into a
        // preceding `Stmt::TransactorCall` (the seam rule, and the call may
        // advance simulated time). `(helper.read(0) & 1) == 1`.
        let bindings = self.source_bindings(expr);
        let ports = self.source_ports(expr);
        let cond = self.lower_expr(expr)?; // ports allowed in assert conditions
        let cond = self.hoist_transactor_calls(cond);
        self.validate_truth_expr(&cond, "assert condition")?;
        let msg = match v.else_fail.as_ref() {
            Some(e) => self.else_fail_literal(e)?,
            None => "assertion failed".to_string(),
        };
        self.lower_immediate_check(cond, &msg, false, expr, bindings, ports)
    }

    /// Lower an immediate assert/assume while preserving lazy diagnostic
    /// evaluation. Most messages remain a compact inline check. When a
    /// capture needs a statement-level call edge (an impure helper,
    /// component/testbench/transactor method, or suspending TLM call), split the CFG:
    /// branch on the condition first, then hoist the capture calls *inside*
    /// the failure arm before emitting an unconditional diagnostic check.
    /// This matches v1's call-at-the-log-site behavior without running the
    /// call on the successful path.
    fn lower_immediate_check(
        &mut self,
        cond: Expr,
        msg: &str,
        assume: bool,
        source: &AstExpr,
        bindings: std::collections::BTreeMap<String, crate::ir::LocalId>,
        ports: std::collections::BTreeMap<String, crate::ir::PortRef>,
    ) -> Result<(), LowerError> {
        // Decide with an AST-only probe. Calling `lower_fmt` as the probe is
        // not safe: lowering a call under `&&`/`||` or `?:` can create blocks,
        // locals, and a merge before discovering that the capture needs the
        // selected failure-side CFG.
        if !self.fmt_requires_statement_materialization(msg)? {
            let on_fail = self.lower_fmt(msg)?;
            self.condition_sources.push(crate::ir::ConditionSource {
                source_id: self.current_source_id,
                ports,
                block: crate::ir::BlockId(self.current as u32),
                statement: Some(self.blocks[self.current].stmts.len()),
                expression: source.clone(),
                bindings,
            });
            if assume {
                self.push(Stmt::AssumeCheck { cond, on_fail });
            } else {
                self.push(Stmt::AssertCheck { cond, on_fail });
            }
            return Ok(());
        }

        // This transformed path intentionally has no source condition record:
        // its synthetic unconditional diagnostic must not be mistaken for the
        // original expression by the experimental SV preparation pass.
        // A CFG Branch cannot carry raw DUT reads: unlike the inline
        // AssertCheck emitter, control-flow terminators require every port
        // value to be sampled into a local first. The read still occurs
        // exactly once at the original assert/assume site.
        let cond = self.hoist_ports(cond);
        let success = self.new_block();
        let failure = self.new_block();
        self.terminate(Terminator::Branch(cond, success, failure));

        self.start_block(failure);
        let on_fail = self.lower_fmt_hoisting(msg)?;
        let failed = Expr::Literal {
            value: 0,
            ty: IrType::Bool,
        };
        if assume {
            self.push(Stmt::AssumeCheck {
                cond: failed,
                on_fail,
            });
        } else {
            self.push(Stmt::AssertCheck {
                cond: failed,
                on_fail,
            });
        }
        if !self.is_terminated() {
            self.terminate(Terminator::Jump(success));
        }
        self.start_block(success);
        Ok(())
    }

    fn lower_fail_msg(&mut self, msg: &crate::ast::Expr) -> Result<FmtArgs, LowerError> {
        // A bare `fail(...)` statement lowers to an always-failing
        // `AssertCheck`, so its message is unconditionally evaluated —
        // CFG-inlined calls may be hoisted (matches v1's inline eval).
        match &*msg.kind {
            ExprKind::String(s) => self.lower_fmt_hoisting(s),
            // v1 does not evaluate a non-literal message: it emits the
            // fixed text "fail() with non-string arg" and DROPS the
            // expression, so the failure line says nothing about the
            // value that caused it.
            _ => Err(not_implemented(
                "non-string-literal `fail(...)` message",
                "interpolate the value into the literal instead — `fail(\"x=${v}\")`",
                V1Status::SilentlyMisLowers,
            )),
        }
    }

    fn lower_log(&mut self, args: &[CallArg], file: Option<String>) -> Result<(), LowerError> {
        // Both extractors below match `CallArg::Expr` only, so a NAMED
        // argument hides whatever it wraps — and v1's do the same, so
        // this is a silent mis-lowering under both backends rather than
        // a divergence:
        //
        //   `log(level = fatal, "BOOM")`  -> `sim_log_line("INFO", "BOOM")`
        //   `log(fatal, msg = "BOOM")`    -> `sim_log_line("FATAL", "")`
        //
        // The first is the dangerous one. A `fatal` silently becomes an
        // `info`: no `ctx.errors++`, no `_fatal`, and a test that should
        // abort passes green. The severity guard further down rejects a
        // TYPO (`log(errror, ...)`) for exactly this reason — "rejecting
        // it is what makes `log(error, ...)` trustworthy" — and a named
        // severity walked straight past it.
        //
        // Gated on what the name HIDES **and on the slot being empty**.
        // The extractors take positional matches only, so a named
        // argument costs the user something exactly when a slot it could
        // have filled is left unfilled:
        //
        //   * `log` needs ONE string (the message).
        //   * `logf` needs TWO — the path is the first, the message the
        //     next. A named path with only one positional string left
        //     promotes the message to filename:
        //     `logf(path = "t.log", error, "BOOM", "EXTRA")` writes to a
        //     file called `BOOM`. Modelling only the message slot missed
        //     that; this counts strings instead of comparing them, which
        //     also retires a `file`-equality test nothing pinned.
        //   * a severity slot is filled by any positional bare ident.
        //
        // With a slot filled positionally the named argument is inert
        // under both backends and must lower: `log(fatal, "BOOM", lvl =
        // warn)` emits `FATAL`, `log(level = fatal, error, "BOOM")`
        // emits `ERROR`, and `logf(p = "a.log", "t.log", error, "BOOM")`
        // logs `BOOM`. Refusing those would be refusing correct
        // programs, which two earlier versions of this gate did.
        let positional_strings = args
            .iter()
            .filter(|a| matches!(a, CallArg::Expr(e) if matches!(&*e.kind, ExprKind::String(_))))
            .count();
        let strings_needed = if file.is_some() { 2 } else { 1 };
        let has_positional_sev = args
            .iter()
            .any(|a| matches!(a, CallArg::Expr(e) if matches!(&*e.kind, ExprKind::Ident(_))));
        let what = if file.is_some() { "logf" } else { "log" };
        // Per-message attributes (spec §7.7): `verbosity=LEVEL` overrides the
        // severity's default verbosity and `id="..."` selects a
        // `--verbosity-of ID=LEVEL` threshold. Both feed the runtime print
        // filter only.
        let mut attrs = crate::ir::LogAttrs::default();
        for a in args {
            let CallArg::Named { name, value } = a else {
                continue;
            };
            match name.name.as_str() {
                "verbosity" => {
                    let level = match &*value.kind {
                        ExprKind::Ident(id) => crate::ir::LogVerbosity::parse(&id.name),
                        _ => None,
                    };
                    let Some(level) = level else {
                        return Err(LowerError::Invalid(format!(
                            "`{what}(..., verbosity=...)` takes a verbosity level: LOW, \
                             MEDIUM, HIGH, DEBUG or FULL (spec §7.7)"
                        )));
                    };
                    if attrs.verbosity.replace(level).is_some() {
                        return Err(LowerError::Invalid(format!(
                            "`{what}` has more than one `verbosity=` argument"
                        )));
                    }
                    continue;
                }
                "id" => {
                    let id = match &*value.kind {
                        ExprKind::String(s) if !s.contains("${") && !s.is_empty() => {
                            Some(s.clone())
                        }
                        _ => None,
                    };
                    let Some(id) = id else {
                        return Err(LowerError::Invalid(format!(
                            "`{what}(..., id=...)` takes a non-empty, non-interpolated \
                             string literal (spec §7.7)"
                        )));
                    };
                    if attrs.id.replace(id).is_some() {
                        return Err(LowerError::Invalid(format!(
                            "`{what}` has more than one `id=` argument"
                        )));
                    }
                }
                _ => {}
            }
            let hidden = match &*value.kind {
                // Only a REAL severity can be hidden. `who = nosuch` was
                // never going to become one — positionally it would have
                // been rejected by the severity guard below, not
                // silently used — so refusing it claims a loss that
                // cannot happen.
                ExprKind::Ident(id)
                    if !has_positional_sev && is_log_severity(&id.name.to_lowercase()) =>
                {
                    "a severity"
                }
                ExprKind::String(_) if positional_strings < strings_needed => {
                    if file.is_some() {
                        "a path or message"
                    } else {
                        "the message"
                    }
                }
                _ => continue,
            };
            return Err(not_implemented(
                &format!(
                    "a named argument `{}` carrying {hidden} in `{what}`",
                    name.name
                ),
                "both backends read the severity, path and message positionally and skip \
                 named arguments entirely, so with no positional one to fall back on this \
                 drops what the name wraps — a named `fatal` becomes `info`, which bumps \
                 no failure counter",
                V1Status::SilentlyMisLowers,
            ));
        }
        // Mirror v1's extraction rules: first bare ident is the
        // severity (default info); the message is the first positional
        // string AFTER the one `logf` consumes as its path.
        //
        // v1 CONSUMES the path (`StmtKind::LogF` splits the first
        // positional string out of the list and hands `emit_log` what
        // is left), so its rule is POSITIONAL. This used to compare
        // each string's VALUE against the path instead, which is the
        // same answer only while the message happens to differ from the
        // path:
        //
        //   `logf("t.log", "t.log", error, "BOOM")` gave TB-IR "BOOM"
        //   where v1 emits "t.log", and `logf("t.log", error, "t.log")`
        //   gave TB-IR "" where v1 emits "t.log".
        //
        // Both backends accept both programs, so that was a live silent
        // DIVERGENCE, not a shared mis-lowering.
        //
        // The named-argument guard above deliberately still runs on the
        // FULL argument list, before the path is consumed: it exists to
        // catch a named argument that leaves a positional slot empty,
        // and counting a list the path has already been removed from
        // would tell it there was one fewer slot to fill.
        let sev = args
            .iter()
            .find_map(|a| match a {
                CallArg::Expr(e) => match &*e.kind {
                    ExprKind::Ident(id) => Some(id.name.to_lowercase()),
                    _ => None,
                },
                _ => None,
            })
            .unwrap_or_else(|| "info".to_string());
        let msg = args
            .iter()
            .filter_map(|a| match a {
                CallArg::Expr(e) => match &*e.kind {
                    ExprKind::String(s) => Some(s.clone()),
                    _ => None,
                },
                _ => None,
            })
            .nth(usize::from(file.is_some()))
            .unwrap_or_default();

        let base = match sev.as_str() {
            "debug" => FileLogLevel::Debug,
            "info" => FileLogLevel::Info,
            "warn" => FileLogLevel::Warn,
            "error" => FileLogLevel::Error,
            "fatal" => FileLogLevel::Fatal,
            // Spec §7.7: `Severity` is a closed enum
            // (`debug`/`info`/`warn`/`error`/`fatal`), so anything else
            // names no severity. This is not a missing feature in
            // either backend — v1 accepts it by uppercasing whatever
            // ident it finds, which turns a typo (`log(errror, ...)`)
            // into an `ERRROR`-tagged line that never bumps the failure
            // counter. Rejecting it is what makes `log(error, ...)`
            // trustworthy.
            other => {
                return Err(LowerError::Invalid(format!(
                    "`{other}` is not a log severity; spec §7.7 defines \
                     `Severity` as debug, info, warn, error, fatal"
                )));
            }
        };
        let level = match file {
            Some(path) => LogLevel::File { path, level: base },
            None => match base {
                FileLogLevel::Debug => LogLevel::Debug,
                FileLogLevel::Info => LogLevel::Info,
                FileLogLevel::Warn => LogLevel::Warn,
                FileLogLevel::Error => LogLevel::Error,
                FileLogLevel::Fatal => LogLevel::Fatal,
            },
        };
        let fmt_args = self.lower_fmt_hoisting(&msg)?;
        self.push(Stmt::Log {
            level,
            args: fmt_args,
            attrs,
        });
        Ok(())
    }

    /// `let x = _tb.m(...)` — testbench method call RHS. Returns `true`
    /// when the RHS was such a call and `x` receives the callable result.
    pub(crate) fn try_lower_tb_method_let(
        &mut self,
        l: &crate::ast::LetStmt,
        value: &crate::ast::Expr,
    ) -> Result<bool, LowerError> {
        let ExprKind::Call { callee, args } = &*value.kind else {
            return Ok(false);
        };
        let Some(m) = self.tb_method_call_name(callee) else {
            return Ok(false);
        };
        let v = self.lower_tb_method_call(&m, args)?;
        // Preserve the canonical callable's result type on the source local.
        let ret_record = self.record_id_of_expr(&v);
        let ret_fixed = self
            .expr_type(&v)
            .and_then(|ty| matches!(ty, IrType::FixedVec { .. }).then(|| ty.clone()));
        let ret_seq = self
            .expr_type(&v)
            .and_then(|ty| matches!(ty, IrType::RecordSeq(_) | IrType::Seq(_)).then(|| ty.clone()));
        let ret_string = self.expr_type(&v).filter(|ty| matches!(ty, IrType::String));
        let declared_ty = l.ty.as_ref().and_then(typed_let_ir_type);
        if let Some(expected) = declared_ty.as_ref() {
            let actual = self.expr_type(&v).unwrap_or(IrType::Unknown);
            self.check_string_types(expected, &actual, &format!("local `{}`", l.name.name))?;
        }
        // A record result cannot flow into a scalar annotation. Record-typed
        // annotations are handled by the record-local path before this one;
        // only scalar/non-record annotations reach this lane.
        if let (Some(_), Some(rid)) = (&l.ty, ret_record) {
            return Err(LowerError::Invalid(format!(
                "`let {}` is declared with a non-record type and initialised from a `{}`",
                l.name.name,
                self.ctx.records[rid.index()].name
            )));
        }
        let id = self.declare(&l.name.name);
        if let Some(rid) = ret_record {
            self.set_local_type(id, IrType::Record(rid));
        } else if let Some(ty) = ret_fixed {
            let declared_fixed = match l.ty.as_ref() {
                Some(ty) => super::components::fixed_vec_ir_type_with_records_and_consts(
                    ty,
                    &self.ctx.record_ids,
                    &self.ctx.consts,
                )?,
                None => None,
            };
            if let Some(declared) = declared_fixed {
                if declared != ty {
                    return Err(LowerError::Invalid(format!(
                        "`let {}` fixed-vector annotation does not match the testbench method return: {}",
                        l.name.name,
                        super::exprs::fixed_vec_mismatch_detail(
                            &declared,
                            &ty,
                            "the method's return value"
                        )
                    )));
                }
            } else if l.ty.is_some() {
                return Err(LowerError::Invalid(format!(
                    "`let {}` is declared with a non-vector type and initialised from a fixed vector",
                    l.name.name
                )));
            }
            self.set_local_type(id, ty);
        } else if let Some(ty) = ret_seq {
            if let Some(declared) =
                l.ty.as_ref()
                    .and_then(|ty| super::helpers::tseq_ir_type(Some(ty), &self.ctx.record_ids))
            {
                if declared != ty {
                    return Err(LowerError::Invalid(format!(
                        "`let {}` TSeq annotation does not match the testbench method return",
                        l.name.name
                    )));
                }
            } else if l.ty.is_some() {
                return Err(LowerError::Invalid(format!(
                    "`let {}` is declared with a non-TSeq type and initialised from a TSeq",
                    l.name.name
                )));
            }
            self.set_local_type(id, ty);
        } else if let Some(ty) = ret_string {
            self.set_local_type(id, ty);
        }
        self.push(Stmt::Assign(id, v));
        Ok(true)
    }

    /// Lower an interpolated message string into pre-parsed `FmtArgs`,
    /// reusing v1's `process_interp` so format tokens (and therefore
    /// runtime log/trace text) are byte-identical across backends.
    ///
    /// Used by conditionally-evaluated messages when the caller has no
    /// failure-side CFG seam. Effectful calls stay rejected here because
    /// eagerly hoisting them ahead of the check would run the body even when
    /// the message is never emitted. Immediate checks and timeout headers
    /// retry only after entering their failure/timeout block.
    pub(crate) fn lower_fmt(&mut self, msg: &str) -> Result<FmtArgs, LowerError> {
        self.lower_fmt_impl(msg, false)
    }

    /// Read-only preflight for immediate diagnostic messages. It must stay in
    /// lockstep with `lower_fmt_impl`'s two materialization detectors, but it
    /// deliberately performs no IR lowering or builder mutation.
    fn fmt_requires_statement_materialization(&self, msg: &str) -> Result<bool, LowerError> {
        let (_, captures) = crate::codegen::source_transform::process_interp(msg);
        for capture in captures {
            let parsed = parse_fmt_capture(&capture.expr)?;
            if self.fmt_expr_has_hoistable_call(&parsed)?
                || self.fmt_expr_has_conditional_hoistable_call(&parsed, false)?
                || self
                    .expr_value_prelude_summary(&parsed)
                    .has_inline_statements()
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// `lower_fmt` for messages that are unconditional in the current CFG
    /// block (`log(...)`, a bare `fail(...)`, or a check's failure block):
    /// every interpolation is evaluated exactly once at the statement, so
    /// an effectful call can be hoisted ahead of it with identical observable
    /// order/count.
    pub(crate) fn lower_fmt_hoisting(&mut self, msg: &str) -> Result<FmtArgs, LowerError> {
        self.lower_fmt_impl(msg, true)
    }

    fn lower_fmt_impl(&mut self, msg: &str, hoist: bool) -> Result<FmtArgs, LowerError> {
        let (fmt, caps) = crate::codegen::source_transform::process_interp(msg);
        let mut parsed_caps = Vec::with_capacity(caps.len());
        for c in caps {
            // `Invalid`, not `Unsupported`. A capture that does not parse is
            // a static error in the program, not a gap in this backend —
            // string interpolation is supported — and the old `Unsupported`
            // mapping offered `--codegen v1` as the way out, which was the
            // backend that wrote the raw HARC text into its C++ for the same
            // input (harc#593). The parser now rejects such a capture up
            // front, so this should be unreachable; it stays as a
            // fail-closed backstop rather than a claim about v1.
            let parsed = parse_fmt_capture(&c.expr)?;
            parsed_caps.push((parsed, c.wide_hex, c.expr));
        }

        // If any capture needs statement-level lowering, snapshot every
        // completed capture before moving to the next one. Leaving an earlier
        // scalar read embedded in FmtArgs while a later capture mutates state
        // would reverse their observable evaluation order at emission time.
        let ordered = hoist
            && parsed_caps.iter().try_fold(false, |found, (e, _, _)| {
                Ok::<_, LowerError>(
                    found
                        || self.fmt_expr_has_hoistable_call(e)?
                        || self.fmt_expr_has_conditional_hoistable_call(e, false)?
                        || self.expr_value_prelude_summary(e).has_inline_statements(),
                )
            })?;
        let mut args = Vec::with_capacity(parsed_caps.len());
        for (mut parsed, wide_hex, capture) in parsed_caps {
            // A message interpolation lowers lazily (the captured expr is
            // re-evaluated at the log/failure site), so an effectful helper or
            // component/testbench method call cannot live inside it. For a
            // message unconditional in its current block, v1
            // evaluates each `${...}` exactly once, in place, at the message point;
            // mirror that by eagerly HOISTING every such call into a fresh
            // temp before the statement, then referencing the temp in the
            // format arg. Hoisting preserves the evaluation-count-of-one
            // and the left-to-right capture order, so the runtime trace is
            // identical to v1's inline form.
            //
            // Suspending bus/TLM and transactor calls take the same ordered
            // statement-position path inside this already-selected block.
            // A call under `&&`/`||` or a ternary branch cannot be lifted on
            // its own. Lower the COMPLETE capture through the ordinary lazy
            // expression CFG instead, then format its merged result local.
            let capture_materialized = if hoist {
                if self.fmt_expr_has_conditional_hoistable_call(&parsed, false)? {
                    self.materialize_effectful_fmt_ast_expr(&mut parsed)?;
                    true
                } else {
                    self.hoist_fmt_calls(&mut parsed)?;
                    false
                }
            } else {
                false
            };

            // Ports are allowed in format args. Any call that still reaches
            // this message context lives under a lazy subexpression and must
            // retain the existing rejection rather than becoming eager.
            let was = self.in_fmt_args;
            self.in_fmt_args = true;
            let lowered = self.lower_expr(&parsed);
            self.in_fmt_args = was;
            let mut expr = lowered?;
            if self.record_id_of_expr(&expr).is_some() {
                return Err(not_implemented(
                    &format!("aggregate interpolation capture `${{{capture}}}`"),
                    "printf-style message captures must produce a scalar value; select a scalar field or lane",
                    V1Status::EmitsUncompilable,
                ));
            }
            if self.bool_expr_has_invalid_record_operand(&expr) {
                return Err(LowerError::Invalid(format!(
                    "interpolation capture `${{{capture}}}` applies a scalar operator to an incompatible record value"
                )));
            }
            let ty = self.scalar_assignment_type(&expr);
            if ty.as_ref().is_some_and(|ty| !fmt_arg_type_is_scalar(ty)) {
                return Err(not_implemented(
                    &format!("aggregate interpolation capture `${{{capture}}}`"),
                    "printf-style message captures must produce a scalar value; select a scalar field or lane",
                    V1Status::EmitsUncompilable,
                ));
            }
            if ordered && !capture_materialized {
                expr = self.hoist_fmt_ports(expr);
                let name = self.fresh_msg_tmp_name();
                let tmp = self.declare(&name);
                let fallback = match &expr {
                    Expr::Local(local) if matches!(self.local_type(*local), IrType::Unknown) => {
                        IrType::Unknown
                    }
                    _ => IrType::PortSnapshot,
                };
                self.set_local_type(
                    tmp,
                    ty.filter(|ty| *ty != IrType::Unknown).unwrap_or(fallback),
                );
                self.push(Stmt::Assign(tmp, expr));
                expr = Expr::Local(tmp);
            }
            args.push(FmtArg { expr, wide_hex });
        }
        Ok(FmtArgs { fmt, args })
    }

    /// Eagerly hoist CFG-inlined calls out of one message-interpolation
    /// AST expression, in place. Any call that would be rejected inside a
    /// `${...}` (an impure/DUT-touching file-scope helper, or a testbench
    /// method) is lowered NOW — outside `in_fmt_args`, so its inlined CFG
    /// lands as ordinary statements before the message — assigned to a
    /// fresh unique `__msg_tmpN` local, and the call node is replaced by an
    /// `Ident(__msg_tmpN)` so the later fmt-arg lowering just reads the
    /// temp. Recurses depth-first, left-to-right (argument/operand order),
    /// and does NOT descend into a call once it has been hoisted whole.
    /// Pure helpers and width-cast intrinsics lower fine inside a message,
    /// so they are left in place (only their sub-expressions are visited,
    /// in case an impure call is nested as an argument).
    fn hoist_fmt_calls(&mut self, e: &mut AstExpr) -> Result<(), LowerError> {
        if self.fmt_outer_call_needs_hoist(e)? {
            self.reject_lazy_fmt_call_arguments(e)?;
        }
        // A suspending bus/TLM (or transactor) method call inside an
        // unconditionally-evaluated message: hoist it through the
        // statement-position lowering (which drives the protocol and lands
        // the `wait`/suspend before the message), then read the resolved
        // value in the fmt arg. This is exactly the manual rewrite the
        // former reject diagnostic suggested. Checked before the
        // impure-helper hoist so a bus/transactor call is never routed
        // through `lower_expr` (which rejects it in expression position).
        if self.hoist_fmt_suspending_call(e)? {
            return Ok(());
        }
        let is_queue_pop = matches!(&*e.kind, ExprKind::Call { callee, .. }
            if self.is_queue_pop_call(callee));
        if self.fmt_call_needs_hoist(e) || self.fmt_component_call_needs_hoist(e)? || is_queue_pop {
            // Hoist the whole call once. Lower it in normal (non-fmt-args)
            // context so an impure helper emits its inline statements and a
            // method emits its call edge ahead of the message.
            let call = std::mem::replace(e, AstExpr::new(ExprKind::Bool(false), e.span));
            let span = call.span;
            let lowered = self.lower_expr(&call)?;
            let lowered = self.hoist_fmt_ports(lowered);
            let ty = self.expr_type(&lowered).unwrap_or(IrType::Unknown);
            // Use a source name that is unique BEFORE `declare` sees it, so
            // `declare` stores it verbatim (no dedup suffix) and scope-keys
            // it under that exact name — the fmt-arg `Ident` below then
            // resolves to precisely this local via `lookup`.
            let name = self.fresh_msg_tmp_name();
            let tmp = self.declare(&name);
            self.set_local_type(tmp, ty);
            self.push(Stmt::Assign(tmp, lowered));
            *e = AstExpr::new(ExprKind::Ident(Ident { name, span }), span);
            return Ok(());
        }
        // An indexed lane's target is structural input to the existing
        // `dut.<port>[i]` / record-Vec recognizers, so replacing that target
        // with a synthetic temp would destroy the supported source shape.
        // Traverse both sides target-first; the selector call is resolved to
        // a temp, then the completed lane value is snapshotted by the capture
        // materialization in `lower_fmt_impl`.
        if let ExprKind::Index { target, index } = &mut *e.kind {
            if self.fmt_expr_has_hoistable_call(index)? {
                if let Some(port) = self.as_port_ref(target)? {
                    // Sample the packed target before the selector emits any
                    // statements. Lowering the final lane as a dynamic
                    // one-bit slice of that snapshot preserves target-first
                    // source order even when the selector writes the DUT.
                    let sample_name = self.fresh_msg_tmp_name();
                    let sample = self.declare(&sample_name);
                    self.set_local_type(sample, IrType::PortSnapshot);
                    self.push(Stmt::DutRead(sample, port.clone()));
                    self.hoist_fmt_calls(index)?;
                    let was = self.in_fmt_args;
                    self.in_fmt_args = true;
                    let lowered_index = self.lower_expr(index);
                    self.in_fmt_args = was;
                    let lowered_index = self.hoist_ports(lowered_index?);
                    let index_name = self.fresh_msg_tmp_name();
                    let index_tmp = self.declare(&index_name);
                    let index_ty = self.expr_type(&lowered_index).unwrap_or(IrType::UInt(None));
                    self.set_local_type(index_tmp, index_ty);
                    self.push(Stmt::Assign(index_tmp, lowered_index));
                    let lane = Expr::PortSnapshotLane {
                        snapshot: sample,
                        port,
                        index: Box::new(Expr::Local(index_tmp)),
                    };
                    let span = e.span;
                    let name = self.fresh_msg_tmp_name();
                    let tmp = self.declare(&name);
                    self.set_local_type(tmp, IrType::Unknown);
                    self.push(Stmt::Assign(tmp, lane));
                    *e = AstExpr::new(ExprKind::Ident(Ident { name, span }), span);
                    return Ok(());
                }
            }
            self.hoist_fmt_calls(target)?;
            self.hoist_fmt_calls(index)?;
            return Ok(());
        }
        // Not a hoisted call itself — descend into children in source
        // (left-to-right) order to catch impure calls nested inside pure
        // calls, operators, casts, etc.
        let mut children = fmt_expr_children_mut(e);
        let needs_hoist = children
            .iter()
            .map(|child| self.fmt_expr_has_hoistable_call(child))
            .collect::<Result<Vec<_>, _>>()?;
        for i in 0..children.len() {
            self.hoist_fmt_calls(children[i])?;
            if needs_hoist[i + 1..].iter().any(|needed| *needed) {
                self.materialize_fmt_ast_expr(children[i])?;
            }
        }
        Ok(())
    }

    /// Whether the always-evaluated portion of `e` contains a call that the
    /// message lowering will turn into statements. Lazy RHS/ternary branches
    /// deliberately stay excluded, matching `fmt_expr_children_mut`.
    fn fmt_expr_has_hoistable_call(&self, e: &AstExpr) -> Result<bool, LowerError> {
        if let ExprKind::Call { callee, .. } = &*e.kind {
            let is_bus_tlm = matches!(&*callee.kind, ExprKind::Field { target, .. }
                if matches!(&*target.kind, ExprKind::Ident(id)
                    if self.ctx.bus_bindings.contains_key(&id.name)));
            if self.fmt_call_needs_hoist(e)
                || is_bus_tlm
                || self.as_transactor_call(callee)?.is_some()
                || self.fmt_self_transactor_method(callee).is_some()
                || matches!(self.as_component_method_call(callee), Ok(Some(_)))
                || self.is_queue_pop_call(callee)
            {
                return Ok(true);
            }
        }
        for child in fmt_expr_children(e) {
            if self.fmt_expr_has_hoistable_call(child)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn fmt_outer_call_needs_hoist(&self, e: &AstExpr) -> Result<bool, LowerError> {
        let ExprKind::Call { callee, .. } = &*e.kind else {
            return Ok(false);
        };
        let is_bus_tlm = matches!(&*callee.kind, ExprKind::Field { target, .. }
            if matches!(&*target.kind, ExprKind::Ident(id)
                if self.ctx.bus_bindings.contains_key(&id.name)));
        Ok(self.fmt_call_needs_hoist(e)
            || is_bus_tlm
            || self.as_transactor_call(callee)?.is_some()
            || self.fmt_self_transactor_method(callee).is_some()
            || matches!(self.as_component_method_call(callee), Ok(Some(_)))
            || self.is_queue_pop_call(callee))
    }

    fn reject_lazy_fmt_call_arguments(&self, e: &AstExpr) -> Result<(), LowerError> {
        let ExprKind::Call { args, .. } = &*e.kind else {
            return Ok(());
        };
        for arg in args {
            let (CallArg::Expr(value) | CallArg::Named { value, .. }) = arg;
            if self.fmt_expr_has_conditional_hoistable_call(value, false)? {
                return Err(lazy_message_call_error(
                    "statement-producing call in a conditionally evaluated call argument",
                ));
            }
        }
        Ok(())
    }

    fn fmt_expr_has_conditional_hoistable_call(
        &self,
        e: &AstExpr,
        conditional: bool,
    ) -> Result<bool, LowerError> {
        if conditional && self.fmt_outer_call_needs_hoist(e)? {
            return Ok(true);
        }
        match &*e.kind {
            ExprKind::Binary { op, lhs, rhs }
                if matches!(
                    op,
                    crate::ast::BinaryOp::AndAnd
                        | crate::ast::BinaryOp::OrOr
                        | crate::ast::BinaryOp::AndKw
                        | crate::ast::BinaryOp::OrKw
                ) =>
            {
                Ok(
                    self.fmt_expr_has_conditional_hoistable_call(lhs, conditional)?
                        || self.fmt_expr_has_conditional_hoistable_call(rhs, true)?,
                )
            }
            ExprKind::Ternary {
                cond,
                then_branch,
                else_branch,
            } => Ok(
                self.fmt_expr_has_conditional_hoistable_call(cond, conditional)?
                    || self.fmt_expr_has_conditional_hoistable_call(then_branch, true)?
                    || self.fmt_expr_has_conditional_hoistable_call(else_branch, true)?,
            ),
            _ => {
                for child in fmt_expr_children(e) {
                    if self.fmt_expr_has_conditional_hoistable_call(child, conditional)? {
                        return Ok(true);
                    }
                }
                Ok(false)
            }
        }
    }

    /// Snapshot one always-evaluated child before a later sibling emits an
    /// impure/suspending call. Lower in message context so a call hidden in a
    /// lazy subexpression remains rejected instead of becoming eager.
    fn materialize_fmt_ast_expr(&mut self, e: &mut AstExpr) -> Result<(), LowerError> {
        self.materialize_fmt_ast_expr_with_context(e, true)
    }

    /// Materialize a complete lazy message capture through the ordinary
    /// expression CFG. The message statement is already in its selected
    /// failure/log block, so branches created here preserve short-circuit and
    /// ternary evaluation without moving the call ahead of the message edge.
    fn materialize_effectful_fmt_ast_expr(&mut self, e: &mut AstExpr) -> Result<(), LowerError> {
        self.materialize_fmt_ast_expr_with_context(e, false)
    }

    fn materialize_fmt_ast_expr_with_context(
        &mut self,
        e: &mut AstExpr,
        in_fmt_args: bool,
    ) -> Result<(), LowerError> {
        let original = std::mem::replace(e, AstExpr::new(ExprKind::Bool(false), e.span));
        let span = original.span;
        let was = self.in_fmt_args;
        self.in_fmt_args = in_fmt_args;
        let lowered = self.lower_expr(&original);
        self.in_fmt_args = was;
        let lowered = self.hoist_fmt_ports(lowered?);
        // Width metadata may be absent for a raw DUT read; the ordinary
        // scalar local ABI is the same conservative fallback used by the
        // existing call-result hoist. A known aggregate retains its exact
        // type so record equality/field selection remains well-typed.
        let ty = self
            .expr_type(&lowered)
            .filter(|ty| *ty != IrType::Unknown)
            .unwrap_or(IrType::PortSnapshot);
        let name = self.fresh_msg_tmp_name();
        let tmp = self.declare(&name);
        self.set_local_type(tmp, ty);
        self.push(Stmt::Assign(tmp, lowered));
        *e = AstExpr::new(ExprKind::Ident(Ident { name, span }), span);
        Ok(())
    }

    /// If `e` is a SUSPENDING call — a bus/TLM `tlm_method` call
    /// (`mem.read(a)`) or a transactor method call (`xact.read(a)`) — hoist
    /// it out of a message unconditional in its current CFG block: lower it
    /// through its statement-position path (which drives the protocol / method body,
    /// including the wait/suspend) into a fresh `__msg_tmpN` local, and
    /// replace the call node with `Ident(__msg_tmpN)` so the later fmt-arg
    /// lowering just reads the resolved value. Returns `Ok(true)` when the
    /// node was such a call and was hoisted; `Ok(false)` otherwise (the
    /// caller falls through to the impure-helper hoist / child recursion).
    ///
    /// Only reached from `hoist_fmt_calls`, which runs exclusively where the
    /// message is unconditional in its current block and only descends into
    /// always-evaluated operands (`fmt_expr_children_mut` skips
    /// short-circuit `&&`/`||` RHS and ternary branches), so hoisting here
    /// never changes the source-level evaluation count/order — a suspending
    /// call in a lazy/conditional position still reaches the reject in
    /// `lower_expr`.
    fn hoist_fmt_suspending_call(&mut self, e: &mut AstExpr) -> Result<bool, LowerError> {
        let ExprKind::Call { callee, .. } = &*e.kind else {
            return Ok(false);
        };
        // A bus channel `send`/`recv` handshake (`axil.r.recv()`) can also
        // suspend, but it is void or captures only a scalar and has no
        // in-message surface in v1's reject shape; the `tlm_method` call
        // edge (`bind.method(...)`) and the transactor method call are the
        // two value-bearing suspending forms rejected inside a message.
        let is_bus_tlm = matches!(&*callee.kind, ExprKind::Field { target, .. }
            if matches!(&*target.kind, ExprKind::Ident(id)
                if self.ctx.bus_bindings.contains_key(&id.name)));
        let is_transactor = self.as_transactor_call(callee)?.is_some();
        let self_method = self.fmt_self_transactor_method(callee);
        if !is_bus_tlm && !is_transactor && self_method.is_none() {
            return Ok(false);
        }
        let span = e.span;
        let name = self.fresh_msg_tmp_name();
        if is_bus_tlm {
            // Route through the statement-position bus-call lowering with a
            // `Declare` destination: it declares `name`, drives the req/rsp
            // handshake, and binds the response into that local — the same
            // lowering as `let name = bind.method(...)`.
            let lowered = self.try_lower_bus_call(e, super::bus::BusCallDest::Declare(&name))?;
            debug_assert!(
                lowered,
                "bus tlm_method call failed to lower after classification"
            );
        } else if is_transactor {
            // Transactor method call edge with a result destination — the
            // same lowering as `let name = xact.method(...)`.
            let ExprKind::Call { callee, args } = &*e.kind else {
                unreachable!("classified as a call above");
            };
            let call = self
                .lower_transactor_call(callee, args, true)?
                .expect("transactor call failed to lower after classification");
            let id = self.declare(&name);
            if let Some(ty) = self.transactor_call_ret_ty(&call) {
                self.set_local_type(id, ty);
            }
            self.push(Stmt::TransactorCall {
                dest: Some(id),
                call,
            });
        } else {
            let ExprKind::Call { args, .. } = &*e.kind else {
                unreachable!("classified as a sibling transactor call above");
            };
            let method = self_method.expect("sibling method classification");
            let call = self
                .lower_transactor_self_call(&method, args, true)?
                .expect("sibling transactor call failed to lower after classification");
            let id = self.declare(&name);
            if let Some(ty) = self.transactor_call_ret_ty(&call) {
                self.set_local_type(id, ty);
            }
            self.push(Stmt::TransactorSelfCall {
                dest: Some(id),
                call,
            });
        }
        *e = AstExpr::new(ExprKind::Ident(Ident { name, span }), span);
        Ok(true)
    }

    fn fmt_self_transactor_method(&self, callee: &AstExpr) -> Option<String> {
        let ExprKind::Ident(method) = &*callee.kind else {
            return None;
        };
        (self.in_transactor_method && self.self_transactor_methods.contains_key(&method.name))
            .then(|| method.name.clone())
    }

    /// A `__msg_tmpN` source name guaranteed unique against every local
    /// declared so far, so `declare` keeps it verbatim (the `Ident` that
    /// references it must match the scope key exactly).
    fn fresh_msg_tmp_name(&mut self) -> String {
        loop {
            let candidate = format!("__msg_tmp{}", self.temp_counter);
            self.temp_counter += 1;
            if !self.local_names.contains(&candidate) {
                break candidate;
            }
        }
    }

    /// A `Call` expression that must be hoisted out of a message because it
    /// is effectful and cannot lower inside a lazily-evaluated `${...}`.
    /// Component methods use the same hoist after resolving their receiver
    /// and result type. Pure helpers, extern fns, width-cast
    /// intrinsics, and value-query method calls lower fine in place.
    /// Bus/TLM and transactor calls are deliberately NOT hoisted here:
    /// they can suspend, so they stay statement-only and keep their own
    /// rejects.
    fn fmt_call_needs_hoist(&self, e: &AstExpr) -> bool {
        let ExprKind::Call { callee, .. } = &*e.kind else {
            return false;
        };
        match &*callee.kind {
            // `f(...)` — an impure file-scope helper CFG-inlines; a pure
            // helper or extern fn does not.
            ExprKind::Ident(id) => self
                .helpers
                .get(&id.name)
                .map_or(false, |entry| !entry.pure),
            // `_tb.m(...)` — a testbench method is an effectful call edge.
            ExprKind::Field { .. } => self.tb_method_call_name(callee).is_some(),
            _ => false,
        }
    }

    fn fmt_component_call_needs_hoist(&self, e: &AstExpr) -> Result<bool, LowerError> {
        let ExprKind::Call { callee, .. } = &*e.kind else {
            return Ok(false);
        };
        Ok(matches!(self.as_component_method_call(callee), Ok(Some(_))))
    }
}

/// Children of an AST expression to visit when hoisting message calls,
/// in source (left-to-right) evaluation order. Deliberately does NOT
/// descend into a `Call`'s own subtree — the caller decides per-node
/// whether to hoist the whole call (and stop) or recurse into it.
fn fmt_expr_children_mut(e: &mut AstExpr) -> Vec<&mut AstExpr> {
    match &mut *e.kind {
        ExprKind::Paren(inner)
        | ExprKind::Unary { expr: inner, .. }
        | ExprKind::Cast { expr: inner, .. } => vec![inner],
        ExprKind::Field { target, .. } => vec![target],
        ExprKind::Index { target, index } => vec![target, index],
        // Short-circuiting logical operators evaluate the RHS only
        // conditionally (v1 emits `&&`/`||`, which C++ short-circuits), so
        // a call in the RHS must NOT be hoisted unconditionally — descend
        // into the always-evaluated LHS only and leave any RHS call in
        // place to hit the existing lazy-message reject. Bitwise `&`/`|`
        // always evaluate both operands, so both are safe to visit.
        ExprKind::Binary { op, lhs, rhs } => {
            use crate::ast::BinaryOp as B;
            if matches!(op, B::AndAnd | B::OrOr | B::AndKw | B::OrKw) {
                vec![lhs]
            } else {
                vec![lhs, rhs]
            }
        }
        ExprKind::BitSlice { target, hi, lo } => vec![target, hi, lo],
        // A ternary evaluates only the taken branch, so only the always-
        // evaluated condition is safe to hoist from; a call in either
        // branch stays in place (and hits the lazy-message reject). (In
        // practice `process_interp` splits on `:`, so a `?:` inside a
        // `${...}` rarely survives parsing at all — this is belt-and-
        // suspenders for the forms that do.)
        ExprKind::Ternary { cond, .. } => vec![cond],
        // A pure call: descend into its arguments so an impure call nested
        // as an argument still hoists. (An impure call is caught by
        // `fmt_call_needs_hoist` before we ever recurse into it.)
        ExprKind::Call { args, .. } => {
            let mut v = Vec::with_capacity(args.len());
            for a in args {
                let (CallArg::Expr(inner) | CallArg::Named { value: inner, .. }) = a;
                v.push(inner);
            }
            v
        }
        // Leaves and forms that never contain a hoistable call in a
        // message position.
        _ => Vec::new(),
    }
}

/// Immutable twin of `fmt_expr_children_mut`, used to preflight whether a
/// later always-evaluated child will emit statements before we start mutating
/// the AST/CFG.
fn fmt_expr_children(e: &AstExpr) -> Vec<&AstExpr> {
    match &*e.kind {
        ExprKind::Paren(inner)
        | ExprKind::Unary { expr: inner, .. }
        | ExprKind::Cast { expr: inner, .. } => vec![inner],
        ExprKind::Field { target, .. } => vec![target],
        ExprKind::Index { target, index } => vec![target, index],
        ExprKind::Binary { op, lhs, rhs } => {
            use crate::ast::BinaryOp as B;
            if matches!(op, B::AndAnd | B::OrOr | B::AndKw | B::OrKw) {
                vec![lhs]
            } else {
                vec![lhs, rhs]
            }
        }
        ExprKind::BitSlice { target, hi, lo } => vec![target, hi, lo],
        ExprKind::Ternary { cond, .. } => vec![cond],
        ExprKind::Call { args, .. } => args
            .iter()
            .map(|a| match a {
                CallArg::Expr(inner) | CallArg::Named { value: inner, .. } => inner,
            })
            .collect(),
        _ => Vec::new(),
    }
}

fn fmt_arg_type_is_scalar(ty: &IrType) -> bool {
    matches!(
        ty,
        IrType::UInt(_) | IrType::SInt(_) | IrType::Bool | IrType::Unknown | IrType::PortSnapshot
    )
}

fn parse_fmt_capture(capture: &str) -> Result<AstExpr, LowerError> {
    crate::parser::parse_expr_fragment_unanchored(capture).map_err(|_| {
        LowerError::Invalid(format!(
            "`${{{capture}}}` is not an expression; an interpolation holds one complete expression, optionally followed by `:` and a format spec"
        ))
    })
}

pub(crate) fn lazy_message_call_error(what: &str) -> LowerError {
    LowerError::Invalid(format!(
        "{what} inside a message cannot be represented by the lazy failure-side CFG; \
         bind the expression to a `let` before formatting it"
    ))
}

/// The `callee` of a `let ... = <callee>(...)` initializer when the RHS is
/// a call (the shape a `.pop()` access takes), or `None`.
fn pop_call_parts(value: &Option<crate::ast::Expr>) -> Option<(&crate::ast::Expr, &[CallArg])> {
    let v = value.as_ref()?;
    match &*v.kind {
        ExprKind::Call { callee, args } => Some((callee, args.as_slice())),
        _ => None,
    }
}

/// What a typed slot accepts, or what a value presents, to the precision
/// lowering can actually decide.
///
/// `Unknown` is the load-bearing variant, and the first version of this
/// enum did not have it: everything lowering could not name fell into
/// `Scalar`, which turns an ABSENCE of information into the positive
/// claim "this is not a record". Three well-typed programs were called
/// `Invalid` on the strength of that claim — a `-> TSeq<T>` method
/// result, a `TSeq<T>` transactor parameter, a `TSeq<T>` tseq parameter
/// — each one compiled by v1 and each one rejected by the DEFAULT
/// backend. `component_base_id` already states the rule this broke:
/// callers must treat "cannot tell" as cannot tell, never as "not a
/// record".
///
/// So the guard is conservative by construction — it rejects only when
/// it can name BOTH sides. A slot whose declared type this compiler
/// cannot resolve (an enum, an unresolved path) is unchecked rather
/// than assumed scalar; the program is no worse off than before any of
/// this existed, and a wrong verdict is worse than no verdict.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Slot {
    /// A declared record — `t: Beat`, `queue<Beat>`, `event<Beat>`.
    Record(crate::ir::RecordId),
    /// A `TSeq<T>`; `Some(rid)` when the element is a declared record.
    Seq(Option<crate::ir::RecordId>),
    /// A fixed-size aggregate vector. Exact shape is enforced by queue
    /// transfers; typed ABI slots must still distinguish it from scalars.
    FixedVec,
    /// A host-side immutable C string.
    String,
    /// Known to be a scalar — `uint<N>`, `sint<N>`, `bit`, `bool`.
    Scalar,
    /// Not nameable here. Never compared, never reported.
    Unknown,
}

impl Slot {
    /// For the many slots that genuinely are record-or-scalar — a queue
    /// element, an event payload — where `None` means the slot was
    /// declared scalar rather than "could not be read".
    fn of_record(want: Option<crate::ir::RecordId>) -> Self {
        match want {
            Some(rid) => Slot::Record(rid),
            None => Slot::Scalar,
        }
    }

    fn of_ir(want: &IrType) -> Self {
        match want {
            IrType::Record(rid) => Slot::Record(*rid),
            IrType::RecordSeq(rid) => Slot::Seq(Some(*rid)),
            IrType::Seq(_) => Slot::Seq(None),
            IrType::FixedVec { .. } => Slot::FixedVec,
            IrType::String => Slot::String,
            IrType::UInt(_) | IrType::SInt(_) | IrType::Bool => Slot::Scalar,
            _ => Slot::Unknown,
        }
    }

    fn known(self) -> bool {
        !matches!(self, Slot::Unknown)
    }
}

/// `pop` removes and returns the front element, so it takes nothing.
///
/// Every `pop` branch used to check only the method NAME and drop the
/// argument list on the floor, which let `q.pop(7, 9)` lower and emit
/// cleanly while v1 emitted `_tb.pend.pop(7, 9);` — g++: "no matching
/// function for call to `harc_rt::HarcQueue<long unsigned int>::pop(int,
/// int)`". Neither backend runs it, so this is `Invalid`, and it is the
/// mirror of the `push` branches' `[CallArg::Expr(arg)]` pattern, which
/// has always been exact.
pub(crate) fn queue_pop_takes_no_arguments(what: &str, args: &[CallArg]) -> Result<(), LowerError> {
    if args.is_empty() {
        return Ok(());
    }
    Err(LowerError::Invalid(format!(
        "{what}: `pop` takes no arguments (it removes and returns the front element), \
         but {} were passed",
        args.len()
    )))
}

/// Explicit bit width of a typed scalar `let` annotation
/// (`let s64 : uint<64> = ...`), for the width-method receiver
/// inference. Mirrors v1's `let_widths` seeding: explicit widths only.
fn typed_let_width(t: &TypeExpr) -> Option<u32> {
    let TypeExpr::Builtin { name, args, .. } = t else {
        return None;
    };
    if !matches!(
        name,
        BuiltinTy::UInt
            | BuiltinTy::UIntCap
            | BuiltinTy::SInt
            | BuiltinTy::SIntCap
            | BuiltinTy::Bits
    ) {
        return None;
    }
    match args.first()? {
        TypeArg::Expr(e) => match &*e.kind {
            ExprKind::Int(s) => s.replace('_', "").parse::<u32>().ok(),
            _ => None,
        },
        _ => None,
    }
}

fn typed_let_ir_type(t: &TypeExpr) -> Option<IrType> {
    let TypeExpr::Builtin { name, args, .. } = t else {
        return None;
    };
    let width = match args.first() {
        Some(TypeArg::Expr(e)) => match &*e.kind {
            ExprKind::Int(s) => Some(s.replace('_', "").parse::<u32>().ok()?),
            _ => return None,
        },
        Some(_) => return None,
        None => None,
    };
    if width.is_some_and(|w| w == 0) {
        return None;
    }
    match name {
        BuiltinTy::UInt | BuiltinTy::UIntCap | BuiltinTy::Bits => Some(IrType::UInt(width)),
        BuiltinTy::SInt | BuiltinTy::SIntCap => Some(IrType::SInt(width)),
        BuiltinTy::Bool | BuiltinTy::BoolLower | BuiltinTy::Bit => Some(IrType::Bool),
        BuiltinTy::String => Some(IrType::String),
        // `let t : time` → `uint64_t` (v1's `c_type_for(Time)`); the RHS
        // time literal lowers to a bare `Expr::Literal` of its numeric
        // prefix (`100ns` -> 100).
        BuiltinTy::Time => Some(IrType::UInt(Some(64))),
        _ => None,
    }
}

/// Scalar type accepted specifically by an uninitialized declaration.
///
/// v1's `c_type_for` stores builtin `int` in the same unsigned 64-bit
/// carrier as other narrow integral spellings while retaining a 32-bit
/// language width. Keep this addition local to declare-then-assign lets:
/// initialized values, queue pops, DUT reads, and component results have
/// their own compatibility rules and are not widened by this batch.
fn uninitialized_typed_let_ir_type(t: &TypeExpr) -> Option<IrType> {
    if matches!(
        t,
        TypeExpr::Builtin {
            name: BuiltinTy::Int,
            ..
        }
    ) {
        Some(IrType::UInt(Some(32)))
    } else {
        typed_let_ir_type(t)
    }
}

fn queue_scalar_assignment_compatible(expected: &IrType, actual: &IrType) -> bool {
    if matches!(expected, IrType::Unknown) || matches!(actual, IrType::Unknown) {
        return true;
    }
    if expected == actual {
        return true;
    }
    let widthless = |ty: &IrType| matches!(ty, IrType::UInt(None) | IrType::SInt(None));
    if widthless(expected) || widthless(actual) {
        return true;
    }
    match (expected, actual) {
        (IrType::UInt(Some(ew)), IrType::UInt(Some(aw)))
        | (IrType::SInt(Some(ew)), IrType::SInt(Some(aw))) => aw <= ew,
        (IrType::UInt(Some(ew)), IrType::Bool) | (IrType::SInt(Some(ew)), IrType::Bool) => *ew >= 1,
        _ => false,
    }
}

fn component_method_result_compatible(expected: &IrType, actual: &IrType) -> bool {
    if matches!(expected, IrType::Unknown) || matches!(actual, IrType::Unknown) {
        return true;
    }
    if expected == actual {
        return true;
    }
    let widthless = |ty: &IrType| matches!(ty, IrType::UInt(None) | IrType::SInt(None));
    if widthless(expected) || widthless(actual) {
        let scalar = |ty: &IrType| {
            matches!(
                ty,
                IrType::UInt(_) | IrType::SInt(_) | IrType::Bool | IrType::Unknown
            )
        };
        return scalar(expected) && scalar(actual);
    }
    match (expected, actual) {
        (IrType::UInt(Some(ew)), IrType::UInt(Some(aw)))
        | (IrType::SInt(Some(ew)), IrType::SInt(Some(aw))) => aw <= ew,
        (IrType::UInt(Some(ew)), IrType::Bool) | (IrType::SInt(Some(ew)), IrType::Bool) => *ew >= 1,
        _ => false,
    }
}

/// Directional compatibility for a transactor method RESULT bound to a
/// declared `let` type: the destination (`expected`) receives a returned
/// value (`actual`). A widthless destination is the callable ABI's 64-bit
/// carrier — `uint` stores an unsigned 64-bit value and `sint` a signed
/// 64-bit value — not an unrestricted scalar wildcard. Same-signed concrete
/// values widen; opposite signedness and values wider than the destination
/// carrier require an explicit conversion.
fn transactor_method_result_compatible(expected: &IrType, actual: &IrType) -> bool {
    if matches!(expected, IrType::Unknown) || matches!(actual, IrType::Unknown) {
        return true;
    }
    if expected == actual {
        return true;
    }
    match expected {
        IrType::UInt(None) => {
            matches!(actual, IrType::UInt(Some(w)) if *w <= 64) || matches!(actual, IrType::Bool)
        }
        IrType::SInt(None) => {
            matches!(actual, IrType::SInt(Some(w)) if *w <= 64) || matches!(actual, IrType::Bool)
        }
        IrType::UInt(Some(ew)) => match actual {
            IrType::UInt(Some(aw)) => aw <= ew,
            IrType::Bool => *ew >= 1,
            _ => false,
        },
        IrType::SInt(Some(ew)) => match actual {
            IrType::SInt(Some(aw)) => aw <= ew,
            IrType::Bool => *ew >= 1,
            _ => false,
        },
        _ => false,
    }
}

/// The closed `Severity` set (spec §7.7). Shared by `lower_log`'s
/// named-argument gate and its severity guard, so "is this a severity"
/// is answered the same way in both — the gate must not claim a name
/// hides a severity that the guard would have rejected outright.
fn is_log_severity(s: &str) -> bool {
    matches!(s, "debug" | "info" | "warn" | "error" | "fatal")
}

/// Handle a queue query in statement position after `push`, `pop`, and `front`
/// have been claimed. Discarded `size` and `empty` calls are legal no-ops for
/// every queue-owner form. Other members are outside the `HarcQueue` API;
/// width intrinsics are also invalid for a queue receiver even though their
/// syntax is recognized earlier.
fn discard_queue_query_statement(
    what: &str,
    method: &str,
    args: &[CallArg],
) -> Result<bool, LowerError> {
    if !matches!(method, "size" | "empty") {
        return Ok(false);
    }
    if !args.is_empty() {
        return Err(LowerError::Invalid(format!(
            "{what}.{method}() takes no arguments, got {}",
            args.len()
        )));
    }
    // The result is intentionally discarded. An IR statement is not
    // needed for this pure host-state query; omitting it is behaviorally
    // identical to v1's emitted `<queue>.size();` / `.empty();` no-op.
    Ok(true)
}

fn queue_method_in_statement_position(what: &str) -> LowerError {
    LowerError::Invalid(format!(
        "{what} in statement position: `HarcQueue` has only `push`, `pop`, `size`, \
         `empty`, and `front`"
    ))
}
