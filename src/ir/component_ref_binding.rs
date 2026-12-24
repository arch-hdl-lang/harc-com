//! Check explicit component handles along reachable synchronous control flow.
//!
//! A handle stores the address of its target, not the name of another handle.
//! Value copies copy those addresses. Each CFG state describes concrete handle
//! bindings; joins retain alternatives, including the initially null binding.
//! Scheduled callbacks and recursive calls have no single static invocation
//! point. Their remaining accesses retain the runtime null guard.

use super::visit::{try_visit_expr_children, try_visit_stmt_exprs, try_visit_terminator_exprs};
use super::*;
use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

type Path = Vec<String>;
type State = BTreeMap<Path, Path>;

// Only reason about small, nonnegative scalar literals. Their comparison
// is the same in the signed and unsigned carriers used by the loop header.
type Constants = BTreeMap<u32, u64>;

fn constant(expr: &Expr, locals: &Constants) -> Option<u64> {
    match expr {
        Expr::Literal {
            value,
            ty: IrType::Bool | IrType::UInt(_) | IrType::Unknown,
        } if *value <= u32::MAX as u64 => Some(*value),
        Expr::Local(local) => locals.get(&local.0).copied(),
        Expr::Unary(UnOp::Not, inner) => Some(u64::from(constant(inner, locals)? == 0)),
        Expr::Binary(op, lhs, rhs) => {
            let lhs = constant(lhs, locals)?;
            if matches!(op, BinOp::And) && lhs == 0 {
                return Some(0);
            }
            if matches!(op, BinOp::Or) && lhs != 0 {
                return Some(1);
            }
            let rhs = constant(rhs, locals)?;
            Some(u64::from(match op {
                BinOp::Eq => lhs == rhs,
                BinOp::Ne => lhs != rhs,
                BinOp::Lt => lhs < rhs,
                BinOp::Le => lhs <= rhs,
                BinOp::Gt => lhs > rhs,
                BinOp::Ge => lhs >= rhs,
                BinOp::And | BinOp::Or => rhs != 0,
                _ => return None,
            }))
        }
        _ => None,
    }
}

#[derive(Default)]
struct Arguments<'a> {
    expressions: &'a [Expr],
    values: Vec<Option<u64>>,
}

impl<'a> Arguments<'a> {
    fn from_exprs(expressions: &'a [Expr], locals: &Constants) -> Self {
        let values = expressions
            .iter()
            .map(|expr| constant(expr, locals))
            .collect();
        Self {
            expressions,
            values,
        }
    }
}

fn set_constant(locals: &mut Constants, local: LocalId, ty: &IrType, value: Option<u64>) {
    let bits = match ty {
        IrType::Unknown | IrType::UInt(None) => 64,
        IrType::UInt(Some(bits)) => *bits,
        IrType::Bool => 1,
        _ => 0,
    };
    match value.filter(|v| bits != 0 && (bits >= 64 || *v < 1_u64 << bits)) {
        Some(value) => {
            locals.insert(local.0, value);
        }
        None => {
            locals.remove(&local.0);
        }
    }
}

fn unknown() -> Path {
    vec!["@unknown".into()]
}

fn null() -> Path {
    vec!["@null".into()]
}

fn forget(state: &mut State) {
    state.clear();
    state.insert(vec!["@uncertain".into()], Vec::new());
}

struct Context<'a> {
    function: &'a TbFunction,
    receiver: Option<Path>,
}

struct Analysis<'a> {
    program: &'a TbProgram,
    tb: &'a TestbenchSchema,
    roots: BTreeMap<String, ComponentId>,
    modes: BTreeMap<String, Option<ComponentInstanceMode>>,
    callbacks_may_change_refs: bool,
    steps: Cell<usize>,
}

impl Analysis<'_> {
    fn context<'a>(&self, function: &'a TbFunction, receiver: Option<Path>) -> Context<'a> {
        Context { function, receiver }
    }

    fn local_name(function: FunctionId, local: LocalId) -> String {
        // Source identifiers cannot contain '@'.
        format!("@{}:{}", function.0, local.0)
    }

    fn base_path(&self, cx: &Context<'_>, base: &ComponentBase) -> Option<Path> {
        match base {
            ComponentBase::SelfField => cx.receiver.clone(),
            ComponentBase::Path(path) if path.first().is_some_and(|s| s == "self") => {
                let mut p = cx.receiver.clone()?;
                p.extend_from_slice(&path[1..]);
                Some(p)
            }
            ComponentBase::Path(path) => Some(path.clone()),
            ComponentBase::Local(local) => Some(vec![Self::local_name(cx.function.id, *local)]),
            ComponentBase::LocalPath { local, path } => {
                let mut p = vec![Self::local_name(cx.function.id, *local)];
                p.extend(path.iter().cloned());
                Some(p)
            }
        }
    }

    /// Resolve a source path to the actual object. A missing root or schema
    /// belongs to an unsupported context; lowering/verifying handles it.
    fn resolve(
        &self,
        cx: &Context<'_>,
        state: &State,
        path: &[String],
    ) -> Result<Option<Path>, String> {
        if path.first().is_some_and(|s| s == "self") {
            let Some(mut relative) = cx.receiver.clone() else {
                return Ok(None);
            };
            relative.extend_from_slice(&path[1..]);
            return self.resolve(cx, state, &relative);
        }
        // A testbench-owned data scoreboard is a valid ref target too; it
        // has no component schema to traverse.
        if path.len() == 1 {
            return Ok(Some(path.to_vec()));
        }
        let Some(mut component) = path.first().and_then(|root| self.roots.get(root)).copied()
        else {
            return Ok(None);
        };
        let mut actual = vec![path[0].clone()];
        for (i, segment) in path.iter().enumerate().skip(1) {
            let Some(field) = self.program.components[component.index()].field(segment) else {
                return Ok(None);
            };
            actual.push(segment.clone());
            if field.is_ref {
                let target = state.get(&actual);
                if target.is_some_and(|t| t == &unknown())
                    || (target.is_none() && state.contains_key(&vec!["@uncertain".into()]))
                {
                    return Ok(None);
                }
                if target.is_none() || target.is_some_and(|t| t == &null()) {
                    let root_name = path[0]
                        .strip_prefix('@')
                        .and_then(|root| root.split_once(':'))
                        .and_then(|(function, local)| {
                            let function: usize = function.parse().ok()?;
                            let local: usize = local.parse().ok()?;
                            Some(
                                self.program
                                    .functions
                                    .get(function)?
                                    .locals
                                    .get(local)?
                                    .name
                                    .as_str(),
                            )
                        })
                        .unwrap_or(&path[0]);
                    let label = format!("{root_name}.{}", path[1..=i].join("."));
                    return Err(format!("unbound component ref `{segment}` at `{label}`; bind it with `ref <target>` before use"));
                }
                actual = target.unwrap().clone();
            }
            match field.kind {
                ComponentFieldKind::Sub {
                    component: child, ..
                } => component = child,
                ComponentFieldKind::ScoreboardSub { .. } if i + 1 == path.len() => {
                    return Ok(Some(actual))
                }
                _ => return Ok(None),
            }
        }
        Ok(Some(actual))
    }

    fn base(
        &self,
        cx: &Context<'_>,
        state: &State,
        base: &ComponentBase,
    ) -> Result<Option<Path>, String> {
        match self.base_path(cx, base) {
            Some(path) => self.resolve(cx, state, &path),
            None => Ok(None),
        }
    }

    fn schema(&self, _cx: &Context<'_>, path: &[String]) -> Option<ComponentId> {
        let mut component = *self.roots.get(path.first()?)?;
        for name in &path[1..] {
            let ComponentFieldKind::Sub {
                component: child, ..
            } = self.program.components[component.index()].field(name)?.kind
            else {
                return None;
            };
            component = child;
        }
        Some(component)
    }

    fn active(&self, path: &[String]) -> bool {
        let Some(root) = path.first() else {
            return false;
        };
        let Some(mode) = self.modes.get(root).copied() else {
            return false;
        };
        let Some(component) = self.roots.get(root).copied() else {
            return false;
        };
        resolve_component_path_mode(&self.program.components, component, mode, &path[1..])
            .is_ok_and(|r| r.effective_mode == Some(ComponentInstanceMode::Active))
    }

    /// Copy only declared user state, including reference values, recursively.
    /// Read from a snapshot so overlapping source and destination are safe.
    fn copy(&self, cx: &Context<'_>, state: &mut State, dst: &Path, src: &Path) {
        let Some(component) = self.schema(cx, dst) else {
            return;
        };
        let old = state.clone();
        self.copy_fields(state, &old, component, dst, src);
    }

    fn copy_fields(
        &self,
        state: &mut State,
        old: &State,
        component: ComponentId,
        dst: &Path,
        src: &Path,
    ) {
        for field in &self.program.components[component.index()].fields {
            let mut d = dst.clone();
            d.push(field.name.clone());
            let mut s = src.clone();
            s.push(field.name.clone());
            if field.is_ref {
                if let Some(target) = old.get(&s) {
                    state.insert(d, target.clone());
                } else if old.contains_key(&vec!["@uncertain".into()]) {
                    state.insert(d, unknown());
                } else {
                    state.remove(&d);
                }
            } else if let ComponentFieldKind::Sub {
                component: child, ..
            } = field.kind
            {
                self.copy_fields(state, old, child, &d, &s);
            }
        }
    }

    fn initialize(&self, state: &mut State, component: ComponentId, root: &Path) {
        for field in &self.program.components[component.index()].fields {
            let mut path = root.clone();
            path.push(field.name.clone());
            if field.is_ref {
                state.insert(path, null());
            } else if let ComponentFieldKind::Sub {
                component: child, ..
            } = field.kind
            {
                self.initialize(state, child, &path);
            }
        }
    }

    fn expr(
        &self,
        cx: &Context<'_>,
        state: &State,
        constants: &Constants,
        expr: &Expr,
    ) -> Result<(), String> {
        match expr {
            Expr::Binary(op @ (BinOp::And | BinOp::Or), lhs, rhs) => {
                self.expr(cx, state, constants, lhs)?;
                if matches!((op, constant(lhs, constants)), (BinOp::And, Some(0)))
                    || matches!((op, constant(lhs, constants)), (BinOp::Or, Some(v)) if v != 0)
                {
                    return Ok(());
                }
                return self.expr(cx, state, constants, rhs);
            }
            Expr::Ternary(cond, lhs, rhs) => {
                self.expr(cx, state, constants, cond)?;
                if let Some(cond) = constant(cond, constants) {
                    return self.expr(cx, state, constants, if cond != 0 { lhs } else { rhs });
                }
                self.expr(cx, state, constants, lhs)?;
                return self.expr(cx, state, constants, rhs);
            }
            Expr::ComponentField { base, .. }
            | Expr::ComponentVecElement { base, .. }
            | Expr::ComponentValue { base }
            | Expr::ComponentQueueQuery { base, .. }
            | Expr::ComponentIdle { base, .. } => {
                self.base(cx, state, base)?;
            }
            Expr::ScoreboardQuery {
                nested_path: Some(path),
                ..
            } => {
                self.resolve(cx, state, path)?;
            }
            _ => {}
        }
        try_visit_expr_children(expr, &mut |child| self.expr(cx, state, constants, child))
    }

    fn wait_predicates(
        &self,
        cx: &Context<'_>,
        state: &State,
        constants: &Constants,
        predicates: &[PredSrc],
        mode: WaitMode,
    ) -> Result<Option<bool>, String> {
        let short_circuit = matches!(mode, WaitMode::AnyOf);
        let mut combined = Some(!short_circuit);
        for predicate in predicates {
            self.expr(cx, state, constants, &predicate.expr)?;
            match constant(&predicate.expr, constants).map(|value| value != 0) {
                Some(value) if value == short_circuit => return Ok(Some(value)),
                None => combined = None,
                _ => {}
            }
        }
        Ok(combined)
    }

    fn stmt(
        &self,
        cx: &Context<'_>,
        state: &mut State,
        stmt: &Stmt,
        constants: &Constants,
        stack: &mut Vec<FunctionId>,
    ) -> Result<(), String> {
        match stmt {
            Stmt::AssertCheck { cond, .. }
            | Stmt::AssumeCheck { cond, .. }
            | Stmt::FailDiag {
                guard: Some(cond), ..
            } if constant(cond, constants).is_some_and(|value| value != 0) => {
                return self.expr(cx, state, constants, cond);
            }
            _ => {}
        }
        try_visit_stmt_exprs(stmt, &mut |e| self.expr(cx, state, constants, e))?;
        match stmt {
            Stmt::ComponentFieldWrite { base, .. }
            | Stmt::ComponentVecElementWrite { base, .. }
            | Stmt::ComponentQueuePush { base, .. }
            | Stmt::ComponentQueuePop { base, .. } => {
                self.base(cx, state, base)?;
            }
            Stmt::ComponentEmit {
                base,
                subpath,
                event,
                args,
            } => {
                if let Some(mut path) = self.base_path(cx, base) {
                    path.extend_from_slice(subpath);
                    if let Some(receiver) = self.resolve(cx, state, &path)? {
                        self.emit(
                            &receiver,
                            event,
                            &Arguments::from_exprs(args, constants),
                            cx,
                            state,
                            stack,
                        )?;
                    }
                }
            }
            Stmt::ScoreboardOp {
                nested_path: Some(path),
                ..
            } => {
                self.resolve(cx, state, path)?;
            }
            Stmt::ComponentInit {
                local, component, ..
            } => {
                let root = vec![Self::local_name(cx.function.id, *local)];
                state.retain(|p, _| {
                    !p.starts_with(&root)
                        && !(p.first().is_some_and(|key| key == "@event_sub")
                            && p.get(3..).is_some_and(|p| p.starts_with(&root)))
                        && !(p.first().is_some_and(|key| key == "@method_sub")
                            && p.get(4..).is_some_and(|p| p.starts_with(&root)))
                });
                self.initialize(state, *component, &root);
            }
            Stmt::ComponentSubAssign {
                dst,
                field,
                src,
                is_ref,
            } => {
                state.retain(|path, _| path[0] != "@pending");
                let Some(dst) = self.base(cx, state, dst)? else {
                    return Ok(());
                };
                let src = self.base(cx, state, src)?;
                let mut dst = dst;
                dst.push(field.clone());
                if *is_ref {
                    state.insert(dst, src.unwrap_or_else(unknown));
                } else if let Some(src) = src {
                    self.copy(cx, state, &dst, &src);
                } else {
                    forget(state);
                }
            }
            Stmt::ComponentAssign { dst, src } => {
                state.retain(|path, _| path[0] != "@pending");
                let dst = self.base(cx, state, dst)?;
                let src = self.base(cx, state, src)?;
                if let (Some(dst), Some(src)) = (dst, src) {
                    self.copy(cx, state, &dst, &src);
                } else {
                    forget(state);
                }
            }
            Stmt::Assign(local, Expr::ComponentValue { base }) => {
                let dst = vec![Self::local_name(cx.function.id, *local)];
                if let Some(src) = self.base(cx, state, base)? {
                    self.copy(cx, state, &dst, &src);
                } else {
                    forget(state);
                }
            }
            Stmt::ComponentCall {
                base,
                function,
                method,
                args,
                ..
            } => {
                if let Some(receiver) = self.base(cx, state, base)? {
                    let args = Arguments::from_exprs(args, constants);
                    self.hooks(
                        &receiver,
                        method,
                        crate::ast::HookSide::Pre,
                        &args,
                        cx,
                        state,
                        stack,
                    )?;
                    self.call(*function, Some(receiver), &args, cx, state, stack)?;
                    if let Some(receiver) = self.base(cx, state, base)? {
                        self.hooks(
                            &receiver,
                            method,
                            crate::ast::HookSide::Post,
                            &args,
                            cx,
                            state,
                            stack,
                        )?;
                    }
                }
            }
            Stmt::EventSubscribe {
                event: EventChannelRef::Component { base, event, .. },
                handler,
                ..
            } => {
                if let Some(receiver) = self.base(cx, state, base)? {
                    let mut key = vec!["@event_sub".into(), event.clone(), handler.0.to_string()];
                    key.extend(receiver);
                    state.insert(key, Vec::new());
                }
            }
            Stmt::MethodHookSubscribe {
                target: MethodHookTarget::Component { base, method, .. },
                side,
                handler,
                ..
            } => {
                if let Some(receiver) = self.base(cx, state, base)? {
                    let mut key = vec![
                        "@method_sub".into(),
                        method.clone(),
                        format!("{side:?}"),
                        handler.0.to_string(),
                    ];
                    key.extend(receiver);
                    state.insert(key, Vec::new());
                }
            }
            Stmt::TestbenchCall { function, args, .. } => {
                self.call(
                    *function,
                    None,
                    &Arguments::from_exprs(args, constants),
                    cx,
                    state,
                    stack,
                )?;
            }
            _ => {}
        }
        Ok(())
    }

    // An explicit emit invokes the component's own handlers synchronously.
    // Periodic handlers are deliberately not treated as if they ran at every
    // statement: their firing times depend on the scheduler and predicates.
    fn emit(
        &self,
        receiver: &Path,
        event: &str,
        args: &Arguments<'_>,
        cx: &Context<'_>,
        state: &mut State,
        stack: &mut Vec<FunctionId>,
    ) -> Result<(), String> {
        self.emit_edges(receiver, event, args, cx, state, stack, 0)
    }

    fn emit_edges(
        &self,
        receiver: &Path,
        event: &str,
        args: &Arguments<'_>,
        cx: &Context<'_>,
        state: &mut State,
        stack: &mut Vec<FunctionId>,
        depth: usize,
    ) -> Result<(), String> {
        if depth >= 64 {
            forget(state);
            return Ok(());
        }
        let Some(component) = self.schema(cx, receiver) else {
            return Ok(());
        };
        let schema = &self.program.components[component.index()];
        let local = receiver[0].starts_with('@');
        if local {
            self.emit_handlers(receiver, event, args, cx, state, stack)?;
        }
        // Connect edges are installed on the owning component (or on the
        // testbench). Match only the actual source instance that fired.
        let mut edges = Vec::new();
        for edge in &self.tb.connects {
            if edge.src_path == *receiver
                && edge.src_event == event
                && (edge.src_activation == Activation::Always || self.active(receiver))
            {
                edges.push((Vec::new(), edge));
            }
        }
        for n in 1..=receiver.len() {
            let owner = receiver[..n].to_vec();
            let Some(owner_id) = self.schema(cx, &owner) else {
                continue;
            };
            for edge in &self.program.components[owner_id.index()].connects {
                if edge.src_path == receiver[n..]
                    && edge.src_event == event
                    && (edge.src_activation == Activation::Always || self.active(receiver))
                {
                    edges.push((owner.clone(), edge));
                }
            }
        }
        for (owner, edge) in edges {
            let mut sink = owner;
            sink.extend_from_slice(&edge.sink_path);
            if edge.sink_activation == Activation::ActiveOnly && !self.active(&sink) {
                continue;
            }
            let Some(sink) = self.resolve(cx, state, &sink)? else {
                continue;
            };
            match &edge.sink {
                ConnectSink::Event { event } => {
                    self.emit_edges(&sink, event, args, cx, state, stack, depth + 1)?
                }
                ConnectSink::Method { method } => {
                    let Some(id) = self.schema(cx, &sink) else {
                        continue;
                    };
                    if let Some(m) = self.program.components[id.index()].method(method) {
                        self.hooks(
                            &sink,
                            method,
                            crate::ast::HookSide::Pre,
                            args,
                            cx,
                            state,
                            stack,
                        )?;
                        self.call(m.function, Some(sink.clone()), args, cx, state, stack)?;
                        self.hooks(
                            &sink,
                            method,
                            crate::ast::HookSide::Post,
                            args,
                            cx,
                            state,
                            stack,
                        )?;
                    }
                }
            }
        }
        if receiver.len() == 1 && self.active(receiver) && schema.bound_bus.is_some() {
            // MT queues the top-level bound driver handlers. The other
            // listeners on this event still run at the emit.
            let mut pending = vec!["@pending".into(), event.into()];
            pending.extend_from_slice(receiver);
            pending.extend(
                args.values
                    .iter()
                    .map(|value| value.map(|v| v.to_string()).unwrap_or_default()),
            );
            state.insert(pending, Vec::new());
        } else if !local {
            self.emit_handlers(receiver, event, args, cx, state, stack)?;
        }
        let subscribers: Vec<_> = state
            .keys()
            .filter_map(|p| {
                (p.len() >= 4 && p[0] == "@event_sub" && p[1] == event && p[3..] == receiver[..])
                    .then(|| p[2].parse::<u32>().ok())
                    .flatten()
            })
            .collect();
        for id in subscribers {
            self.call(FunctionId(id), None, args, cx, state, stack)?;
        }
        Ok(())
    }

    fn emit_handlers(
        &self,
        receiver: &[String],
        event: &str,
        args: &Arguments<'_>,
        cx: &Context<'_>,
        state: &mut State,
        stack: &mut Vec<FunctionId>,
    ) -> Result<(), String> {
        let Some(component) = self.schema(cx, receiver) else {
            return Ok(());
        };
        for handler in &self.program.components[component.index()].on_handlers {
            if handler.event == event
                && (handler.activation == Activation::Always || self.active(receiver))
            {
                self.call(
                    handler.function,
                    Some(receiver.to_vec()),
                    args,
                    cx,
                    state,
                    stack,
                )?;
            }
        }
        Ok(())
    }

    fn hooks(
        &self,
        receiver: &Path,
        method: &str,
        side: crate::ast::HookSide,
        args: &Arguments<'_>,
        cx: &Context<'_>,
        state: &mut State,
        stack: &mut Vec<FunctionId>,
    ) -> Result<(), String> {
        let side = format!("{side:?}");
        let subscribers: Vec<_> = state
            .keys()
            .filter_map(|p| {
                (p.len() >= 5
                    && p[0] == "@method_sub"
                    && p[1] == method
                    && p[2] == side
                    && p[4..] == receiver[..])
                    .then(|| p[3].parse::<u32>().ok())
                    .flatten()
            })
            .collect();
        for id in subscribers {
            self.call(FunctionId(id), None, args, cx, state, stack)?;
        }
        Ok(())
    }

    fn wait(
        &self,
        cx: &Context<'_>,
        state: &mut State,
        stack: &mut Vec<FunctionId>,
    ) -> Result<(), String> {
        // A callback can call another method that copies component state.
        // When such writes exist outside the test body, scheduler ordering
        // can change any binding before a queued event is delivered.
        if self.callbacks_may_change_refs {
            forget(state);
            return Ok(());
        }
        let pending: Vec<_> = state
            .keys()
            .filter(|p| p.first().is_some_and(|s| s == "@pending"))
            .cloned()
            .collect();
        for p in pending {
            state.remove(&p);
            // Queued drivers are top-level instances; remaining fields
            // encode the scalar payload facts from this particular emit.
            let args = Arguments {
                expressions: &[],
                values: p[3..].iter().map(|value| value.parse().ok()).collect(),
            };
            self.emit_handlers(&p[2..3], &p[1], &args, cx, state, stack)?;
        }
        Ok(())
    }

    fn call(
        &self,
        id: FunctionId,
        receiver: Option<Path>,
        args: &Arguments<'_>,
        caller: &Context<'_>,
        state: &mut State,
        stack: &mut Vec<FunctionId>,
    ) -> Result<(), String> {
        if stack.contains(&id) || self.steps.get() >= 50_000 {
            forget(state);
            return Ok(());
        }
        let Some(function) = self.program.functions.get(id.index()) else {
            return Ok(());
        };
        let cx = self.context(function, receiver);
        // Captured or otherwise unavailable component arguments cannot be
        // assumed to contain null handles. Each invocation has fresh locals.
        for (i, param) in function.params.iter().enumerate() {
            if let IrType::Component(component) = param.ty {
                let root = vec![Self::local_name(id, LocalId(i as u32))];
                state.retain(|p, _| !p.starts_with(&root));
                self.initialize(state, component, &root);
                for (path, target) in state.iter_mut() {
                    if path.starts_with(&root) {
                        *target = unknown();
                    }
                }
            }
        }
        for (i, arg) in args.expressions.iter().enumerate() {
            if let Expr::ComponentValue { base } = arg {
                if let Some(src) = self.base(caller, state, base)? {
                    let dst = vec![Self::local_name(id, LocalId(i as u32))];
                    self.copy(&cx, state, &dst, &src);
                }
            }
        }
        let mut constants = Constants::new();
        for (i, (param, value)) in function.params.iter().zip(&args.values).enumerate() {
            set_constant(&mut constants, LocalId(i as u32), &param.ty, *value);
        }
        let states = self.function(&cx, state.clone(), constants, stack)?;
        if self.steps.get() >= 50_000 {
            forget(state);
            return Ok(());
        }
        // Distinct bound targets are unknown, not unbound. Preserve that
        // distinction when a call has multiple possible return paths.
        if let Some(first) = states.first() {
            *state = first.clone();
            for other in &states[1..] {
                let keys: BTreeSet<_> = state.keys().chain(other.keys()).cloned().collect();
                for key in keys {
                    if state.get(&key) != other.get(&key) {
                        if key.first().is_some_and(|s| {
                            matches!(s.as_str(), "@event_sub" | "@method_sub" | "@pending")
                        }) {
                            state.remove(&key);
                        } else {
                            state.insert(key, unknown());
                        }
                    }
                }
            }
        } else {
            forget(state);
        }
        Ok(())
    }

    fn function(
        &self,
        cx: &Context<'_>,
        initial: State,
        constants: Constants,
        stack: &mut Vec<FunctionId>,
    ) -> Result<Vec<State>, String> {
        stack.push(cx.function.id);
        let result = (|| {
            let mut work = VecDeque::from([(cx.function.entry, initial, constants)]);
            let mut seen = BTreeSet::new();
            let mut exits = BTreeSet::new();
            while let Some((block, mut state, mut constants)) = work.pop_front() {
                if self.steps.get() >= 50_000 || seen.len() >= 4096 {
                    forget(&mut state);
                    return Ok(vec![state]);
                }
                self.steps.set(self.steps.get() + 1);
                if !seen.insert((block, state.clone(), constants.clone())) {
                    continue;
                }
                // Bound pathological programs; the runtime guard remains in
                // place if the number of distinct binding states explodes.
                let Some(block) = cx.function.blocks.get(block.index()) else {
                    continue;
                };
                for stmt in &block.stmts {
                    self.stmt(cx, &mut state, stmt, &constants, stack)?;
                    match stmt {
                        Stmt::Assign(local, expr) => {
                            let value = constant(expr, &constants);
                            set_constant(
                                &mut constants,
                                *local,
                                &cx.function.locals[local.index()].ty,
                                value,
                            );
                        }
                        Stmt::DutRead(local, _)
                        | Stmt::RecordRead { dest: local, .. }
                        | Stmt::ComponentQueuePop { dest: local, .. }
                        | Stmt::TbQueuePop { dest: local, .. }
                        | Stmt::TransactorStateQueuePop { dest: local, .. }
                        | Stmt::ScoreboardOp {
                            op: ScoreboardOp::QueuePop { dest: local, .. },
                            ..
                        } => {
                            constants.remove(&local.0);
                        }
                        Stmt::TransactorCall { dest, .. }
                        | Stmt::TransactorSelfCall { dest, .. }
                        | Stmt::ComponentCall { dest, .. }
                        | Stmt::TestbenchCall { dest, .. } => {
                            if let Some(local) = dest {
                                constants.remove(&local.0);
                            }
                        }
                        Stmt::TlmFork(desc) => {
                            if let Some(local) = desc.dest {
                                constants.remove(&local.0);
                            }
                        }
                        Stmt::TlmJoinAll(_) => constants.clear(),
                        _ => {}
                    }
                }
                let wait_ready = match &block.terminator {
                    Terminator::WaitUntil { preds, mode, .. } => {
                        self.wait_predicates(cx, &state, &constants, preds, *mode)?
                    }
                    Terminator::WaitUntilTimeout {
                        preds,
                        mode,
                        cycles,
                        ..
                    } => {
                        self.expr(cx, &state, &constants, cycles)?;
                        self.wait_predicates(cx, &state, &constants, preds, *mode)?
                    }
                    _ => {
                        try_visit_terminator_exprs(&block.terminator, &mut |expr| {
                            self.expr(cx, &state, &constants, expr)
                        })?;
                        None
                    }
                };
                match &block.terminator {
                    Terminator::WaitCycles(cycles, _, _)
                    | Terminator::WaitCyclesSync(cycles, _)
                        if constant(cycles, &constants) == Some(0) => {}
                    Terminator::WaitCycles(cycles, _, _)
                        if constant(cycles, &constants).is_some_and(|cycles| cycles != 0) =>
                    {
                        self.wait(cx, &mut state, stack)?;
                    }
                    Terminator::WaitUntil { .. } | Terminator::WaitUntilTimeout { .. }
                        if wait_ready == Some(true) => {}
                    Terminator::WaitUntil { .. }
                    | Terminator::WaitCycles(..)
                    | Terminator::WaitCyclesSync(..)
                    | Terminator::WaitTimePs(..)
                    | Terminator::WaitUntilTimeout { .. }
                        if self.callbacks_may_change_refs =>
                    {
                        forget(&mut state);
                    }
                    _ => {}
                }
                match &block.terminator {
                    Terminator::Jump(next) => work.push_back((*next, state, constants)),
                    Terminator::WaitCycles(_, _, next)
                    | Terminator::WaitCyclesSync(_, next)
                    | Terminator::WaitTimePs(_, next)
                    | Terminator::WaitUntil { succ: next, .. }
                    | Terminator::Randomize { succ: next, .. } => {
                        work.push_back((*next, state, Constants::new()))
                    }
                    Terminator::TbLifecycleCall { function, succ } => {
                        self.call(
                            *function,
                            None,
                            &Arguments::default(),
                            cx,
                            &mut state,
                            stack,
                        )?;
                        work.push_back((*succ, state, Constants::new()));
                    }
                    Terminator::Branch(cond, yes, no) => match constant(cond, &constants) {
                        Some(cond) => {
                            work.push_back((if cond != 0 { *yes } else { *no }, state, constants))
                        }
                        None => {
                            work.push_back((*yes, state.clone(), constants.clone()));
                            work.push_back((*no, state, constants));
                        }
                    },
                    Terminator::WaitUntilTimeout { on_fire, .. } if wait_ready == Some(true) => {
                        work.push_back((*on_fire, state, constants));
                    }
                    Terminator::WaitUntilTimeout {
                        cycles, on_timeout, ..
                    } if wait_ready == Some(false) && constant(cycles, &constants) == Some(0) => {
                        work.push_back((*on_timeout, state, constants));
                    }
                    Terminator::WaitUntilTimeout {
                        on_fire,
                        on_timeout,
                        ..
                    } => {
                        work.push_back((*on_fire, state.clone(), Constants::new()));
                        work.push_back((*on_timeout, state, Constants::new()));
                    }
                    Terminator::Return => {
                        exits.insert(state);
                    }
                    Terminator::Fatal(_) => {}
                }
            }
            Ok(exits.into_iter().collect())
        })();
        stack.pop();
        result
    }
}

pub fn validate(program: &TbProgram) -> Result<(), String> {
    if !program
        .components
        .iter()
        .any(|c| c.fields.iter().any(|f| f.is_ref))
    {
        return Ok(());
    }
    for test in &program.tests {
        let tb = &program.testbenches[test.testbench.index()];
        let mut roots: BTreeMap<_, _> = tb
            .component_fields
            .iter()
            .map(|f| (f.field.clone(), f.component))
            .collect();
        // A method receiver can be a subcomponent of a caller's local.
        // Synthetic local names include the function id, so they cannot
        // collide with each other or with source-level testbench fields.
        for function in &program.functions {
            for (i, local) in function.locals.iter().enumerate() {
                if let IrType::Component(component) = local.ty {
                    roots.insert(
                        Analysis::local_name(function.id, LocalId(i as u32)),
                        component,
                    );
                }
            }
        }
        let mut modes: BTreeMap<_, _> = tb
            .component_fields
            .iter()
            .map(|f| (f.field.clone(), f.mode))
            .collect();
        for function in &program.functions {
            for stmt in function.blocks.iter().flat_map(|block| &block.stmts) {
                if let Stmt::ComponentInit { local, mode, .. } = stmt {
                    modes.insert(Analysis::local_name(function.id, *local), *mode);
                }
            }
        }
        let callbacks_may_change_refs = program.functions.iter().any(|f| {
            !matches!(f.kind, FunctionKind::TestBody { .. })
                && f.blocks.iter().any(|b| {
                    b.stmts.iter().any(|s| {
                        matches!(
                            s,
                            Stmt::ComponentSubAssign { .. } | Stmt::ComponentAssign { .. }
                        )
                    })
                })
        });
        let analysis = Analysis {
            program,
            tb,
            roots,
            modes,
            callbacks_may_change_refs,
            steps: Cell::new(0),
        };
        // The check phase follows run on the same testbench instance.
        let run = &program.functions[test.run.index()];
        let cx = analysis.context(run, None);
        let states = analysis.function(&cx, State::new(), Constants::new(), &mut Vec::new())?;
        if let Some(check) = test.check {
            let cx = analysis.context(&program.functions[check.index()], None);
            for state in states {
                analysis.function(&cx, state, Constants::new(), &mut Vec::new())?;
            }
        }
    }
    Ok(())
}
