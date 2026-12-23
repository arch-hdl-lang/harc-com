//! Check explicit component handles along reachable synchronous control flow.
//!
//! A handle stores the address of its target, not the name of another handle.
//! Value copies copy those addresses. Each CFG state describes concrete handle
//! bindings; joins retain alternatives, including the initially null binding.
//! Scheduled callbacks and recursive calls have no single static invocation
//! point. Their remaining accesses retain the runtime null guard.

use super::visit::{try_visit_stmt_exprs, try_visit_terminator_exprs, try_walk_expr};
use super::*;
use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

type Path = Vec<String>;
type State = BTreeMap<Path, Path>;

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
                    let mut label = path[..=i].join(".");
                    if label.starts_with('@') {
                        label = format!("{}.{}", cx.function.name, segment);
                    }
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

    fn expr(&self, cx: &Context<'_>, state: &State, expr: &Expr) -> Result<(), String> {
        try_walk_expr(expr, &mut |e| {
            match e {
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
            Ok(())
        })
    }

    fn stmt(
        &self,
        cx: &Context<'_>,
        state: &mut State,
        stmt: &Stmt,
        stack: &mut Vec<FunctionId>,
    ) -> Result<(), String> {
        try_visit_stmt_exprs(stmt, &mut |e| self.expr(cx, state, e))?;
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
                        // Bound drivers can enqueue under --mt. Defer their
                        // handler until the next scheduler wait, when its
                        // binding state is known. Other component events
                        // dispatch synchronously.
                        if self.active(&receiver)
                            && self.schema(cx, &receiver).is_some_and(|id| {
                                self.program.components[id.index()].bound_bus.is_some()
                            })
                        {
                            let mut pending = vec!["@pending".into(), event.clone()];
                            pending.extend(receiver);
                            state.insert(pending, Vec::new());
                        } else {
                            self.emit(&receiver, event, args, cx, state, stack)?;
                        }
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
                state.retain(|p, _| !p.starts_with(&root));
                self.initialize(state, *component, &root);
            }
            Stmt::ComponentSubAssign {
                dst,
                field,
                src,
                is_ref,
            } => {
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
                let dst = self.base(cx, state, dst)?;
                let src = self.base(cx, state, src)?;
                if let (Some(dst), Some(src)) = (dst, src) {
                    self.copy(cx, state, &dst, &src);
                } else {
                    forget(state);
                }
            }
            Stmt::ComponentCall {
                base,
                function,
                args,
                ..
            } => {
                if let Some(receiver) = self.base(cx, state, base)? {
                    let method = match stmt {
                        Stmt::ComponentCall { method, .. } => method,
                        _ => unreachable!(),
                    };
                    self.hooks(
                        &receiver,
                        method,
                        crate::ast::HookSide::Pre,
                        cx,
                        state,
                        stack,
                    )?;
                    self.call(*function, Some(receiver), args, cx, state, stack)?;
                    if let Some(receiver) = self.base(cx, state, base)? {
                        self.hooks(
                            &receiver,
                            method,
                            crate::ast::HookSide::Post,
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
                self.call(*function, None, args, cx, state, stack)?;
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
        args: &[Expr],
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
        args: &[Expr],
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
        for handler in &schema.on_handlers {
            if handler.event == event
                && (handler.activation == Activation::Always || self.active(receiver))
            {
                self.call(
                    handler.function,
                    Some(receiver.clone()),
                    args,
                    cx,
                    state,
                    stack,
                )?;
            }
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
                        self.hooks(&sink, method, crate::ast::HookSide::Pre, cx, state, stack)?;
                        self.call(m.function, Some(sink.clone()), args, cx, state, stack)?;
                        self.hooks(&sink, method, crate::ast::HookSide::Post, cx, state, stack)?;
                    }
                }
            }
        }
        Ok(())
    }

    fn hooks(
        &self,
        receiver: &Path,
        method: &str,
        side: crate::ast::HookSide,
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
            self.call(FunctionId(id), None, &[], cx, state, stack)?;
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
            if p.len() >= 3 {
                self.emit(&p[2..].to_vec(), &p[1], &[], cx, state, stack)?;
            }
        }
        Ok(())
    }

    fn call(
        &self,
        id: FunctionId,
        receiver: Option<Path>,
        args: &[Expr],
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
        for (i, arg) in args.iter().enumerate() {
            if let Expr::ComponentValue { base } = arg {
                if let Some(src) = self.base(caller, state, base)? {
                    let dst = vec![Self::local_name(id, LocalId(i as u32))];
                    self.copy(&cx, state, &dst, &src);
                }
            }
        }
        let states = self.function(&cx, state.clone(), stack)?;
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
        stack: &mut Vec<FunctionId>,
    ) -> Result<Vec<State>, String> {
        stack.push(cx.function.id);
        let result = (|| {
            let mut work = VecDeque::from([(cx.function.entry, initial)]);
            let mut seen = BTreeSet::new();
            let mut exits = BTreeSet::new();
            while let Some((block, mut state)) = work.pop_front() {
                if self.steps.get() >= 50_000 || seen.len() >= 4096 {
                    forget(&mut state);
                    return Ok(vec![state]);
                }
                self.steps.set(self.steps.get() + 1);
                if !seen.insert((block, state.clone())) {
                    continue;
                }
                // Bound pathological programs; the runtime guard remains in
                // place if the number of distinct binding states explodes.
                let Some(block) = cx.function.blocks.get(block.index()) else {
                    continue;
                };
                for stmt in &block.stmts {
                    self.stmt(cx, &mut state, stmt, stack)?;
                }
                try_visit_terminator_exprs(&block.terminator, &mut |e| self.expr(cx, &state, e))?;
                if matches!(
                    block.terminator,
                    Terminator::WaitCycles(..)
                        | Terminator::WaitCyclesSync(..)
                        | Terminator::WaitTimePs(..)
                        | Terminator::WaitUntil { .. }
                        | Terminator::WaitUntilTimeout { .. }
                ) {
                    self.wait(cx, &mut state, stack)?;
                }
                match &block.terminator {
                    Terminator::Jump(next)
                    | Terminator::WaitCycles(_, _, next)
                    | Terminator::WaitCyclesSync(_, next)
                    | Terminator::WaitTimePs(_, next)
                    | Terminator::WaitUntil { succ: next, .. }
                    | Terminator::Randomize { succ: next, .. } => work.push_back((*next, state)),
                    Terminator::TbLifecycleCall { function, succ } => {
                        self.call(*function, None, &[], cx, &mut state, stack)?;
                        work.push_back((*succ, state));
                    }
                    Terminator::Branch(
                        Expr::Literal {
                            value,
                            ty: IrType::Bool,
                        },
                        yes,
                        no,
                    ) => {
                        work.push_back((if *value != 0 { *yes } else { *no }, state));
                    }
                    Terminator::Branch(_, yes, no)
                    | Terminator::WaitUntilTimeout {
                        on_fire: yes,
                        on_timeout: no,
                        ..
                    } => {
                        work.push_back((*yes, state.clone()));
                        work.push_back((*no, state));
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
        let modes = tb
            .component_fields
            .iter()
            .map(|f| (f.field.clone(), f.mode))
            .collect();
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
        let states = analysis.function(&cx, State::new(), &mut Vec::new())?;
        if let Some(check) = test.check {
            let cx = analysis.context(&program.functions[check.index()], None);
            for state in states {
                analysis.function(&cx, state, &mut Vec::new())?;
            }
        }
    }
    Ok(())
}
