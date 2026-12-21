//! Conservative source-level diagnostics for copies of verification components.
//! References are edges to another owner; only by-value fields propagate state.
use crate::{ast::*, lexer::Span};
use std::collections::{BTreeMap, HashMap};

#[derive(Debug, Clone)]
pub struct CopyWarning {
    pub source: SourceId,
    pub span: Span,
    pub component: String,
    pub reason: String,
}

#[derive(Clone, Default)]
struct Signature {
    params: Vec<Param>,
    result: Option<TypeExpr>,
}
#[derive(Clone, Default)]
struct Shape {
    fields: HashMap<String, (Option<String>, bool)>,
    methods: HashMap<String, Signature>,
    marker: Option<&'static str>,
}
#[derive(Default)]
struct Model {
    shapes: BTreeMap<String, Shape>,
    functions: HashMap<String, Signature>,
    reasons: HashMap<String, String>,
    tests: HashMap<String, (Option<String>, HashMap<String, Option<String>>)>,
}
fn named(ty: Option<&TypeExpr>) -> Option<String> {
    match ty? {
        TypeExpr::Named { name, .. } if name.segments.len() == 1 => {
            Some(name.segments[0].name.clone())
        }
        _ => None,
    }
}
fn marked_block(b: &Block) -> Option<&'static str> {
    for s in &b.stmts {
        let marker = match &s.kind {
            StmtKind::Assert(_) => Some("assertion"),
            StmtKind::Cover(_) => Some("coverage"),
            StmtKind::Fail { .. } => Some("fail statement"),
            StmtKind::Expr(e) if matches!(&*e.kind, ExprKind::Call { callee, .. } if matches!(&*callee.kind, ExprKind::Ident(i) if i.name == "fail")) => {
                Some("fail call")
            }
            StmtKind::For(x) => marked_block(&x.body),
            StmtKind::Repeat(x) => marked_block(&x.body),
            StmtKind::Loop(x)
            | StmtKind::While { body: x, .. }
            | StmtKind::After { body: x, .. } => marked_block(x),
            StmtKind::If(x) => marked_block(&x.then_block)
                .or_else(|| x.elsifs.iter().find_map(|(_, b)| marked_block(b)))
                .or_else(|| x.else_block.as_ref().and_then(marked_block)),
            StmtKind::Fork(x) => x.branches.iter().find_map(marked_block),
            StmtKind::Parallel(xs) | StmtKind::Schedule(xs) => xs.iter().find_map(marked_block),
            StmtKind::Select(xs) => xs.iter().find_map(|x| marked_block(&x.action)),
            StmtKind::On(x) => marked_block(&x.body),
            _ => None,
        };
        if marker.is_some() {
            return marker;
        }
    }
    None
}
fn add_items(shape: &mut Shape, items: &[ComponentItem]) {
    for item in items {
        match item {
            ComponentItem::Field(f) => {
                shape
                    .fields
                    .insert(f.name.name.clone(), (named(Some(&f.ty)), f.is_ref));
            }
            ComponentItem::Hookable(m) => {
                shape.methods.insert(
                    m.name.name.clone(),
                    Signature {
                        params: m.params.clone(),
                        result: m.return_ty.clone(),
                    },
                );
                shape.marker = shape.marker.or_else(|| marked_block(&m.body));
            }
            ComponentItem::OnHandler(h) => {
                shape.marker = shape.marker.or_else(|| marked_block(&h.body));
            }
            ComponentItem::TargetTlmThread(t) => {
                shape.marker = shape.marker.or_else(|| marked_block(&t.body));
            }
            ComponentItem::Lifecycle(_, b) => {
                shape.marker = shape.marker.or_else(|| marked_block(b));
            }
            ComponentItem::Watchdog(w) if !w.disabled => {
                shape.marker = shape.marker.or(Some("watchdog"));
            }
            _ => {}
        }
    }
}
impl Model {
    fn build(files: &[SourceFile]) -> Self {
        let mut m = Self::default();
        for file in files {
            for item in &file.items {
                let (name, items, active, scoreboard) = match item {
                    Item::Agent(c) | Item::Env(c) | Item::Sequencer(c) => {
                        (&c.name.name, &c.items, None, false)
                    }
                    Item::Scoreboard(c) => (&c.name.name, &c.items, None, true),
                    Item::Transactor(c) => (&c.name.name, &c.items, c.when_active.as_ref(), false),
                    Item::Function(f) => {
                        m.functions.insert(
                            f.name.name.clone(),
                            Signature {
                                params: f.params.clone(),
                                result: f.return_ty.clone(),
                            },
                        );
                        continue;
                    }
                    Item::ExternFn(f) => {
                        m.functions.insert(
                            f.name.name.clone(),
                            Signature {
                                params: f.params.clone(),
                                result: f.return_ty.clone(),
                            },
                        );
                        continue;
                    }
                    _ => continue,
                };
                let shape = m.shapes.entry(name.clone()).or_default();
                if scoreboard {
                    shape.marker = Some("scoreboard");
                }
                add_items(shape, items);
                if let Some(active) = active {
                    add_items(shape, active);
                }
            }
        }
        for file in files {
            for item in &file.items {
                if let Item::Covergroup(g) = item {
                    m.reasons
                        .insert(g.name.name.clone(), format!("{}: covergroup", g.name.name));
                }
                if let Item::Extend(e) = item {
                    if let ExtendBody::Component(items) = &e.body {
                        if e.target.segments.len() == 1 {
                            if let Some(shape) = m.shapes.get_mut(&e.target.segments[0].name) {
                                add_items(shape, items);
                            }
                        }
                    }
                }
            }
        }
        // Extension bodies share the base test's declarations and testbench
        // receiver even when analyzed before cross-file test merging.
        for file in files {
            for item in &file.items {
                if let Item::Test(t) = item {
                    let fields = t
                        .items
                        .iter()
                        .filter_map(|item| match item {
                            TestItem::Let(l) => {
                                Some((l.name.name.clone(), m.component(named(l.ty.as_ref()))))
                            }
                            _ => None,
                        })
                        .collect();
                    m.tests.insert(
                        t.name.name.clone(),
                        (t.for_testbench.as_ref().map(|n| n.name.clone()), fields),
                    );
                }
            }
        }
        for (name, shape) in &m.shapes {
            if let Some(reason) = shape.marker {
                m.reasons.insert(name.clone(), format!("{name}: {reason}"));
            }
        }
        // Iterate to a fixed point, selecting fields in lexical order for stable reasons.
        loop {
            let mut added = Vec::new();
            for (name, shape) in &m.shapes {
                if m.reasons.contains_key(name) {
                    continue;
                }
                let mut fields: Vec<_> = shape.fields.iter().collect();
                fields.sort_by_key(|(name, _)| *name);
                for (field, (ty, is_ref)) in fields {
                    if *is_ref {
                        continue;
                    }
                    if let Some(reason) = ty.as_ref().and_then(|t| m.reasons.get(t)) {
                        added.push((name.clone(), format!("{name}.{field} -> {reason}")));
                        break;
                    }
                }
            }
            if added.is_empty() {
                break;
            }
            m.reasons.extend(added);
        }
        m
    }
    fn component(&self, ty: Option<String>) -> Option<String> {
        ty.filter(|t| self.shapes.contains_key(t))
    }
}
struct Walk<'a> {
    model: &'a Model,
    scopes: Vec<HashMap<String, Option<String>>>,
    owner: Option<String>,
    result: Option<String>,
    source: SourceId,
    warnings: &'a mut Vec<CopyWarning>,
    normalize: bool,
}
impl Walk<'_> {
    fn lookup(&self, name: &str) -> Option<String> {
        for scope in self.scopes.iter().rev() {
            if let Some(ty) = scope.get(name) {
                return ty.clone();
            }
        }
        if name == "self" {
            return self.owner.clone();
        }
        self.owner
            .as_ref()
            .and_then(|o| self.model.shapes.get(o))
            .and_then(|s| s.fields.get(name))
            .and_then(|(t, _)| self.model.component(t.clone()))
    }
    fn signature(&self, callee: &Expr) -> Option<Signature> {
        match &*callee.kind {
            ExprKind::Ident(i) => {
                if self.scopes.iter().rev().any(|s| s.contains_key(&i.name)) {
                    return None;
                }
                self.owner
                    .as_ref()
                    .and_then(|o| self.model.shapes.get(o))
                    .and_then(|s| s.methods.get(&i.name))
                    .or_else(|| self.model.functions.get(&i.name))
                    .cloned()
            }
            ExprKind::Field { target, name } => self
                .ty(target)
                .and_then(|t| self.model.shapes.get(&t))
                .and_then(|s| s.methods.get(&name.name))
                .cloned(),
            _ => None,
        }
    }
    fn copy_arg<'a>(&self, e: &'a Expr) -> Option<&'a Expr> {
        if let ExprKind::Paren(inner) = &*e.kind {
            return self.copy_arg(inner);
        }
        let ExprKind::Call { callee, args } = &*e.kind else {
            return None;
        };
        let ExprKind::Ident(i) = &*callee.kind else {
            return None;
        };
        if i.name != "copy"
            || self.signature(callee).is_some()
            || self.scopes.iter().rev().any(|s| s.contains_key("copy"))
            || self
                .owner
                .as_ref()
                .and_then(|o| self.model.shapes.get(o))
                .is_some_and(|s| s.fields.contains_key("copy"))
        {
            return None;
        }
        match args.as_slice() {
            [CallArg::Expr(arg)] => Some(arg),
            _ => None,
        }
    }
    fn ty(&self, e: &Expr) -> Option<String> {
        match &*e.kind {
            ExprKind::Ident(i) => self.lookup(&i.name),
            ExprKind::Field { target, name } => self
                .ty(target)
                .and_then(|t| self.model.shapes.get(&t))
                .and_then(|s| s.fields.get(&name.name))
                .and_then(|(t, _)| self.model.component(t.clone())),
            ExprKind::Paren(x) => self.ty(x),
            ExprKind::Call { callee, .. } => {
                if let Some(arg) = self.copy_arg(e) {
                    return self.ty(arg);
                }
                self.model
                    .component(named(self.signature(callee)?.result.as_ref()))
            }
            _ => None,
        }
    }
    fn ref_target(&self, e: &Expr) -> bool {
        match &*e.kind {
            ExprKind::Field { target, name } => self
                .ty(target)
                .and_then(|t| self.model.shapes.get(&t))
                .and_then(|s| s.fields.get(&name.name))
                .is_some_and(|(_, r)| *r),
            ExprKind::Ident(i) if !self.scopes.iter().rev().any(|s| s.contains_key(&i.name)) => {
                self.owner
                    .as_ref()
                    .and_then(|o| self.model.shapes.get(o))
                    .and_then(|s| s.fields.get(&i.name))
                    .is_some_and(|(_, r)| *r)
            }
            _ => false,
        }
    }
    fn value_site(&mut self, e: &mut Expr, expected: Option<&str>) {
        let explicit = self.copy_arg(e).is_some();
        let ty = self.ty(e);
        if explicit && self.normalize && ty.is_some() {
            // Erase the acknowledgement only at a value-copy site. The
            // ordinary assignment or parameter transfer performs the copy.
            let mut value = e.clone();
            while let Some(arg) = self.copy_arg(&value) {
                value = arg.clone();
            }
            *e = value;
        }
        if !explicit {
            if let Some(ty) = ty {
                if expected.is_none_or(|t| t == ty) {
                    if let Some(reason) = self.model.reasons.get(&ty) {
                        self.warnings.push(CopyWarning {
                            source: self.source,
                            span: e.span,
                            component: ty,
                            reason: reason.clone(),
                        });
                    }
                }
            }
        }
    }
    fn expr(&mut self, e: &mut Expr) {
        let literal_span = e.span;
        match e.kind.as_mut() {
            ExprKind::String(text) => {
                let (_, captures) = crate::codegen::source_transform::process_interp(text);
                let mut replacements = Vec::new();
                for capture in captures {
                    let Ok(mut expression) =
                        crate::parser::parse_expr_fragment_complete(&capture.expr)
                    else {
                        continue;
                    };
                    let mut before = String::new();
                    crate::pretty::print_expr(&mut before, &expression);
                    let first_warning = self.warnings.len();
                    self.expr(&mut expression);
                    // Fragment spans start at zero; anchor them in the source
                    // literal (one byte after its opening quote).
                    let offset = literal_span.start_usize() + 1 + capture.expr_range.start;
                    for warning in &mut self.warnings[first_warning..] {
                        warning.span = Span::new(
                            offset + warning.span.start_usize(),
                            offset + warning.span.end_usize(),
                        );
                    }
                    if self.normalize {
                        let mut after = String::new();
                        crate::pretty::print_expr(&mut after, &expression);
                        if before != after {
                            replacements.push((capture.expr_range, after));
                        }
                    }
                }
                // Rewrite only changed expression ranges, right to left, so
                // format specs, escapes, Unicode and other captures stay intact.
                for (range, replacement) in replacements.into_iter().rev() {
                    text.replace_range(range, &replacement);
                }
            }
            ExprKind::Call { callee, args } => {
                let sig = self.signature(callee);
                self.expr(callee);
                for (index, arg) in args.iter_mut().enumerate() {
                    let (name, value) = match arg {
                        CallArg::Expr(v) => (None, v),
                        CallArg::Named { name, value } => (Some(name.name.as_str()), value),
                    };
                    let param = sig.as_ref().and_then(|s| match name {
                        Some(n) => s.params.iter().find(|p| p.name.name == n),
                        None => s.params.get(index),
                    });
                    let expected = self
                        .model
                        .component(named(param.and_then(|p| p.ty.as_ref())));
                    if let Some(t) = expected {
                        self.value_site(value, Some(&t));
                    }
                    self.expr(value);
                }
            }
            ExprKind::ForkCall { call: target }
            | ExprKind::Field { target, .. }
            | ExprKind::Paren(target)
            | ExprKind::Ref(target)
            | ExprKind::Unary { expr: target, .. }
            | ExprKind::Cast { expr: target, .. }
            | ExprKind::NamedArg { value: target, .. } => self.expr(target),
            ExprKind::Index { target, index } => {
                self.expr(target);
                self.expr(index);
            }
            ExprKind::BitSlice { target, hi, lo } => {
                self.expr(target);
                self.expr(hi);
                self.expr(lo);
            }
            ExprKind::Binary { lhs, rhs, .. }
            | ExprKind::Send {
                target: lhs,
                value: rhs,
            }
            | ExprKind::Membership {
                expr: lhs,
                set: rhs,
            } => {
                self.expr(lhs);
                self.expr(rhs);
            }
            ExprKind::Ternary {
                cond,
                then_branch,
                else_branch,
            } => {
                self.expr(cond);
                self.expr(then_branch);
                self.expr(else_branch);
            }
            ExprKind::SystemCall { args, .. }
            | ExprKind::SetLit(args)
            | ExprKind::SolveOrder { args } => {
                for a in args {
                    self.expr(a);
                }
            }
            ExprKind::StructLit { fields, .. } => {
                for f in fields {
                    self.expr(&mut f.value);
                }
            }
            ExprKind::RangeLit { lo, hi, .. } => {
                for bound in [lo, hi].into_iter().flatten() {
                    self.expr(bound);
                }
            }
            ExprKind::HashHash { count, expr } | ExprKind::SeqRepeat { count, expr } => {
                self.hash_count(count);
                self.expr(expr);
            }
            ExprKind::CoverArrow { lhs, rhs, count } => {
                self.expr(lhs);
                self.expr(rhs);
                if let Some(count) = count {
                    self.hash_count(count);
                }
            }
            ExprKind::Randomize {
                target, with_body, ..
            } => {
                self.expr(target);
                for expr in with_body {
                    self.expr(expr);
                }
            }
            ExprKind::SoftConstraint(soft) => {
                self.expr(&mut soft.expr);
                if let Some(weight) = &mut soft.weight {
                    self.expr(weight);
                }
            }
            ExprKind::DistLit(entries) => self.dist_entries(entries),
            ExprKind::DistDirective { target, entries } => {
                self.expr(target);
                self.dist_entries(entries);
            }
            ExprKind::ForEachConstraint { var, iter, body } => {
                self.expr(iter);
                self.scopes.push(HashMap::from([(var.name.clone(), None)]));
                for expr in body {
                    self.expr(expr);
                }
                self.scopes.pop();
            }
            ExprKind::Int(_)
            | ExprKind::Float(_)
            | ExprKind::Time(_)
            | ExprKind::Bool(_)
            | ExprKind::Ident(_)
            | ExprKind::ImplicitSelf => {}
        }
    }
    fn hash_count(&mut self, count: &mut HashCount) {
        match count {
            HashCount::Const(expr) => self.expr(expr),
            HashCount::Range { lo, hi } => {
                self.expr(lo);
                self.expr(hi);
            }
        }
    }
    fn dist_entries(&mut self, entries: &mut [DistEntry]) {
        for entry in entries {
            self.expr(&mut entry.value);
            self.expr(&mut entry.weight);
        }
    }
    fn stmt(&mut self, s: &mut Stmt) {
        match &mut s.kind {
            StmtKind::Let(l) => {
                let inferred = l.value.as_ref().and_then(|v| self.ty(v));
                let ty = self.model.component(named(l.ty.as_ref())).or(inferred);
                if let Some(v) = &mut l.value {
                    if !l.bind && ty.is_some() {
                        self.value_site(v, ty.as_deref());
                    }
                    self.expr(v);
                }
                self.scopes
                    .last_mut()
                    .unwrap()
                    .insert(l.name.name.clone(), ty);
            }
            StmtKind::Assign { target, value } => {
                let ty = self.ty(target);
                if ty.is_some()
                    && !self.ref_target(target)
                    && !matches!(&*value.kind, ExprKind::Ref(_))
                {
                    self.value_site(value, ty.as_deref());
                }
                self.expr(target);
                self.expr(value);
            }
            StmtKind::Return(Some(v)) => {
                let result = self.result.clone();
                if result.is_some() {
                    self.value_site(v, result.as_deref());
                }
                self.expr(v);
            }
            StmtKind::Expr(e) | StmtKind::Yield(e) | StmtKind::Release(e) => self.expr(e),
            StmtKind::Send { target, value } => {
                self.expr(target);
                self.expr(value);
            }
            StmtKind::For(x) => {
                self.expr(&mut x.iter);
                self.scopes
                    .push(HashMap::from([(x.var.name.clone(), None)]));
                self.block(&mut x.body);
                self.scopes.pop();
            }
            StmtKind::Repeat(x) => {
                self.expr(&mut x.count);
                self.block(&mut x.body);
            }
            StmtKind::Loop(b) => self.block(b),
            StmtKind::While { cond, body, .. } => {
                self.expr(cond);
                self.block(body);
            }
            StmtKind::After { duration, body, .. } => {
                self.expr(duration);
                self.block(body);
            }
            StmtKind::If(x) => {
                self.expr(&mut x.cond);
                self.block(&mut x.then_block);
                for (c, b) in &mut x.elsifs {
                    self.expr(c);
                    self.block(b);
                }
                if let Some(b) = &mut x.else_block {
                    self.block(b);
                }
            }
            StmtKind::Fork(x) => {
                for b in &mut x.branches {
                    self.block(b);
                }
            }
            StmtKind::Parallel(xs) | StmtKind::Schedule(xs) => {
                for b in xs {
                    self.block(b);
                }
            }
            StmtKind::Select(xs) => {
                for x in xs {
                    self.expr(&mut x.event);
                    self.block(&mut x.action);
                }
            }
            StmtKind::On(x) => self.handler(x),
            StmtKind::Wait { duration, .. } => self.expr(duration),
            StmtKind::WaitUntil {
                conditions,
                timeout,
                ..
            } => {
                for c in conditions {
                    self.expr(c);
                }
                if let Some(t) = timeout {
                    self.expr(&mut t.cycles);
                    if let Some(msg) = &mut t.message {
                        self.expr(msg);
                    }
                }
            }
            StmtKind::Assert(v) | StmtKind::Assume(v) | StmtKind::Cover(v) => {
                if let Some(e) = &mut v.expr {
                    self.expr(e);
                }
                if let Some(e) = &mut v.else_fail {
                    self.expr(e);
                }
            }
            StmtKind::Randomize {
                target, with_body, ..
            } => {
                self.expr(target);
                for e in with_body {
                    self.expr(e);
                }
            }
            StmtKind::Log { args, .. }
            | StmtKind::LogF { args, .. }
            | StmtKind::Emit { args, .. } => {
                for a in args {
                    match a {
                        CallArg::Expr(v) | CallArg::Named { value: v, .. } => self.expr(v),
                    }
                }
            }
            StmtKind::Fail { msg, .. } => self.expr(msg),
            _ => {}
        }
    }
    fn block(&mut self, b: &mut Block) {
        let old = self.source;
        self.scopes.push(HashMap::new());
        for i in 0..b.stmts.len() {
            self.source = b.stmt_source(i);
            self.stmt(&mut b.stmts[i]);
        }
        self.scopes.pop();
        self.source = old;
    }
    fn handler(&mut self, handler: &mut OnHandler) {
        let mut bindings = HashMap::new();
        if let ExprKind::Call { callee, args } = &*handler.event.kind {
            let signature = self.signature(callee);
            for (index, arg) in args.iter().enumerate() {
                if let CallArg::Expr(expr) = arg {
                    if let ExprKind::Ident(name) = &*expr.kind {
                        // Event/hook arguments declare handler-local payloads,
                        // not references to same-named component fields.
                        let ty = signature
                            .as_ref()
                            .and_then(|s| s.params.get(index))
                            .and_then(|p| self.model.component(named(p.ty.as_ref())));
                        bindings.insert(name.name.clone(), ty);
                    }
                }
            }
        } else {
            self.expr(&mut handler.event);
        }
        self.scopes.push(bindings);
        self.block(&mut handler.body);
        self.scopes.pop();
    }
    fn method(&mut self, m: &mut HookableMethod) {
        self.result = self.model.component(named(m.return_ty.as_ref()));
        self.scopes.push(
            m.params
                .iter()
                .map(|p| {
                    (
                        p.name.name.clone(),
                        self.model.component(named(p.ty.as_ref())),
                    )
                })
                .collect(),
        );
        self.block(&mut m.body);
        self.scopes.pop();
        self.result = None;
    }
    fn items(&mut self, items: &mut [ComponentItem]) {
        for item in items {
            match item {
                ComponentItem::Hookable(m) => self.method(m),
                ComponentItem::OnHandler(h) => self.handler(h),
                ComponentItem::TargetTlmThread(t) => {
                    self.scopes.push(
                        t.params
                            .iter()
                            .map(|p| {
                                (
                                    p.name.name.clone(),
                                    self.model.component(named(p.ty.as_ref())),
                                )
                            })
                            .collect(),
                    );
                    self.block(&mut t.body);
                    self.scopes.pop();
                }
                ComponentItem::Watchdog(w) => self.block(&mut w.body),
                ComponentItem::Lifecycle(_, b) => self.block(b),
                _ => {}
            }
        }
    }
    fn test_items(&mut self, items: &mut [TestItem], sources: &[SourceId]) {
        for (i, item) in items.iter_mut().enumerate() {
            self.source = sources.get(i).copied().unwrap_or(self.source);
            match item {
                TestItem::Let(l) => {
                    if let Some(v) = &mut l.value {
                        let ty = self
                            .model
                            .component(named(l.ty.as_ref()))
                            .or_else(|| self.ty(v));
                        if !l.bind && ty.is_some() {
                            self.value_site(v, ty.as_deref());
                        }
                    }
                    if let Some(v) = &mut l.value {
                        self.expr(v);
                    }
                    let ty = self
                        .model
                        .component(named(l.ty.as_ref()))
                        .or_else(|| l.value.as_ref().and_then(|v| self.ty(v)));
                    self.scopes
                        .last_mut()
                        .unwrap()
                        .insert(l.name.name.clone(), ty);
                }
                TestItem::Stmt(s) => self.stmt(s),
                TestItem::Scope(s) => {
                    for b in [&mut s.setup, &mut s.run, &mut s.check, &mut s.teardown]
                        .into_iter()
                        .flatten()
                    {
                        self.block(b);
                    }
                }
                TestItem::Phase(_, b) => self.block(b),
                _ => {}
            }
        }
    }
}
/// Analyze original source files, and optionally normalize the intrinsic in
/// place for code generation. Call before testbench desugaring or inlining.
pub fn analyze(files: &mut [SourceFile], normalize: bool) -> Vec<CopyWarning> {
    let model = Model::build(files);
    let mut warnings = Vec::new();
    for file in files {
        for i in 0..file.items.len() {
            let source = file.item_source(i);
            let mut walk = Walk {
                model: &model,
                scopes: vec![HashMap::new()],
                owner: None,
                result: None,
                source,
                warnings: &mut warnings,
                normalize,
            };
            match &mut file.items[i] {
                Item::Agent(c) | Item::Env(c) | Item::Scoreboard(c) | Item::Sequencer(c) => {
                    walk.owner = Some(c.name.name.clone());
                    walk.items(&mut c.items);
                }
                Item::Transactor(c) => {
                    walk.owner = Some(c.name.name.clone());
                    walk.items(&mut c.items);
                    if let Some(active) = &mut c.when_active {
                        walk.items(active);
                    }
                }
                Item::Function(f) => {
                    walk.result = model.component(named(f.return_ty.as_ref()));
                    walk.scopes.push(
                        f.params
                            .iter()
                            .map(|p| (p.name.name.clone(), model.component(named(p.ty.as_ref()))))
                            .collect(),
                    );
                    walk.block(&mut f.body);
                }
                Item::Test(t) => {
                    walk.owner = t.for_testbench.as_ref().map(|i| i.name.clone());
                    walk.test_items(&mut t.items, &t.item_sources);
                }
                Item::Extend(e) if e.target.segments.len() == 1 => {
                    walk.owner = Some(e.target.segments[0].name.clone());
                    match &mut e.body {
                        ExtendBody::Component(items) => walk.items(items),
                        ExtendBody::Test(items) => {
                            if let Some((owner, scope)) =
                                model.tests.get(&e.target.segments[0].name)
                            {
                                walk.owner = owner.clone();
                                walk.scopes.push(scope.clone());
                            }
                            walk.test_items(items, &[]);
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        }
    }
    // For analysis without rewriting, callers pass a temporary clone.
    warnings
}
/// Analyze without changing the source AST.
pub fn warnings(files: &[SourceFile]) -> Vec<CopyWarning> {
    analyze(&mut files.to_vec(), false)
}
