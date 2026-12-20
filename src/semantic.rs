//! Backend-independent source checks. Unknown external member types remain opaque;
//! known user callables are checked before any backend lowering.
use crate::{ast::*, lexer::Span};
use std::collections::BTreeMap;

#[derive(Debug, Clone)]
pub struct Diagnostic {
    pub code: &'static str,
    pub message: String,
    pub site: SourceSite,
    pub declaration: Option<SourceSite>,
}
#[derive(Clone, Debug, PartialEq)]
enum Ty {
    Unknown,
    Error,
    Number,
    Bool,
    String,
    Named(String),
    Aggregate(String, Vec<Ty>, Vec<String>),
}
fn ty(t: &TypeExpr) -> Ty {
    match t {
        TypeExpr::Named { name, .. } => Ty::Named(
            name.segments
                .iter()
                .map(|s| s.name.as_str())
                .collect::<Vec<_>>()
                .join("."),
        ),
        TypeExpr::Builtin { name, .. } => match name {
            BuiltinTy::String => Ty::String,
            BuiltinTy::Bool | BuiltinTy::BoolLower => Ty::Bool,
            BuiltinTy::UInt
            | BuiltinTy::SInt
            | BuiltinTy::Bits
            | BuiltinTy::UIntCap
            | BuiltinTy::SIntCap
            | BuiltinTy::Int
            | BuiltinTy::Bit => Ty::Number,
            BuiltinTy::Vec
            | BuiltinTy::Queue
            | BuiltinTy::TSeq
            | BuiltinTy::Buffer
            | BuiltinTy::Stream
            | BuiltinTy::Event
            | BuiltinTy::EventComb
            | BuiltinTy::State => {
                let TypeExpr::Builtin { args, .. } = t else {
                    unreachable!()
                };
                Ty::Aggregate(
                    format!("{name:?}"),
                    args.iter()
                        .filter_map(|a| match a {
                            TypeArg::Type(t) => Some(ty(t)),
                            _ => None,
                        })
                        .collect(),
                    args.iter()
                        .filter_map(|a| match a {
                            TypeArg::Expr(e) => Some(match e.kind.as_ref() {
                                ExprKind::Int(n) => {
                                    integer(n).map(|n| n.to_string()).unwrap_or("?".into())
                                }
                                _ => "?".into(),
                            }),
                            _ => None,
                        })
                        .collect(),
                )
            }
            _ => Ty::Unknown,
        },
    }
}
#[derive(Clone)]
struct Signature {
    params: Vec<Param>,
    result: Ty,
    site: SourceSite,
}
type Scope = BTreeMap<String, Ty>;
#[derive(Default)]
struct Checker {
    globals: Scope,
    calls: BTreeMap<String, Signature>,
    members: BTreeMap<String, Scope>,
    errors: Vec<Diagnostic>,
    source: SourceId,
    components: BTreeMap<String, (Item, SourceId)>,
    checked_components: std::collections::BTreeSet<String>,
    extensions: BTreeMap<String, Vec<(Vec<ComponentItem>, SourceId)>>,
    packages: BTreeMap<String, (PackageDecl, SourceId)>,
    active_packages: std::collections::BTreeSet<String>,
}
/// Check all supplied files together, preserving their original source spans.
pub fn check(files: &[SourceFile]) -> Vec<Diagnostic> {
    let mut c = Checker::default();
    for file in files {
        for (i, item) in file.items.iter().enumerate() {
            c.source = file.item_source(i);
            c.collect(item);
            if matches!(
                item,
                Item::Agent(_)
                    | Item::Env(_)
                    | Item::Scoreboard(_)
                    | Item::Sequencer(_)
                    | Item::Transactor(_)
            ) {
                c.components.insert(
                    item.as_construct().name().name.clone(),
                    (item.clone(), c.source),
                );
            }
        }
    }
    // Direct top-level extensions are active without an apply clause. Package
    // aspects are not made globally visible here.
    for file in files {
        for (i, item) in file.items.iter().enumerate() {
            if let Item::Extend(extension) = item {
                c.source = file.item_source(i);
                if let ExtendBody::Component(items) = &extension.body {
                    let owner = Ident {
                        name: extension
                            .target
                            .segments
                            .iter()
                            .map(|s| s.name.as_str())
                            .collect::<Vec<_>>()
                            .join("."),
                        span: extension.target.span,
                    };
                    c.collect_members(&owner, items);
                    c.extensions
                        .entry(owner.name)
                        .or_default()
                        .push((items.clone(), c.source));
                }
            }
        }
    }
    for file in files {
        for (i, item) in file.items.iter().enumerate() {
            if let Item::Apply(apply) = item {
                c.source = file.item_source(i);
                c.activate(apply);
            }
        }
    }
    for file in files {
        for (i, item) in file.items.iter().enumerate() {
            c.source = file.item_source(i);
            if !c.components.contains_key(&item.as_construct().name().name) {
                c.item(item);
            }
        }
    }
    for (name, (item, source)) in c.components.clone() {
        if !c.checked_components.contains(&name) {
            c.source = source;
            c.item(&item);
        }
    }
    c.errors
        .sort_by_key(|d| (d.site.source_id, d.site.span.start));
    c.errors
        .dedup_by(|a, b| a.site == b.site && a.code == b.code && a.message == b.message);
    c.errors
}
impl Checker {
    fn error(
        &mut self,
        code: &'static str,
        message: String,
        span: Span,
        declaration: Option<SourceSite>,
    ) {
        self.errors.push(Diagnostic {
            code,
            message,
            site: SourceSite::new(self.source, span),
            declaration,
        });
    }
    fn signature(&mut self, name: String, id: &Ident, params: &[Param], ret: &Option<TypeExpr>) {
        let sig = Signature {
            params: params.to_vec(),
            result: ret.as_ref().map(ty).unwrap_or(Ty::Unknown),
            site: SourceSite::new(self.source, id.span),
        };
        if let Some(old) = self.calls.get(&name) {
            self.error(
                "E_DUPLICATE",
                format!("duplicate callable `{name}`"),
                id.span,
                Some(old.site),
            );
        } else {
            self.calls.insert(name.clone(), sig);
        }
        self.globals
            .insert(name.clone(), Ty::Named(format!("@{name}")));
    }
    fn collect_members(&mut self, owner: &Ident, items: &[ComponentItem]) {
        let mut members = Scope::new();
        for item in items {
            match item {
                ComponentItem::Field(f) => {
                    members.insert(f.name.name.clone(), ty(&f.ty));
                }
                ComponentItem::Hookable(f) => {
                    self.signature(
                        format!("{}.{}", owner.name, f.name.name),
                        &f.name,
                        &f.params,
                        &f.return_ty,
                    );
                }
                _ => {}
            }
        }
        self.members
            .entry(owner.name.clone())
            .or_default()
            .extend(members);
    }
    fn collect(&mut self, item: &Item) {
        match item {
            Item::Function(f) => {
                self.signature(f.name.name.clone(), &f.name, &f.params, &f.return_ty)
            }
            Item::ExternFn(f) => {
                self.signature(f.name.name.clone(), &f.name, &f.params, &f.return_ty)
            }
            Item::Tseq(f) => self.signature(f.name.name.clone(), &f.name, &f.params, &f.return_ty),
            Item::Const(f) => {
                self.globals.insert(
                    f.name.name.clone(),
                    f.ty.as_ref().map(ty).unwrap_or(Ty::Unknown),
                );
            }
            Item::Agent(c) | Item::Env(c) | Item::Scoreboard(c) | Item::Sequencer(c) => {
                self.collect_members(&c.name, &c.items)
            }
            Item::Transactor(c) => {
                self.collect_members(&c.name, &c.items);
                if let Some(items) = &c.when_active {
                    self.collect_members(&c.name, items);
                }
            }
            Item::Enum(e) => {
                for v in &e.variants {
                    self.globals
                        .insert(v.name.clone(), Ty::Named(e.name.name.clone()));
                }
            }
            Item::Package(p) => {
                self.packages
                    .insert(p.name.name.clone(), (p.clone(), self.source));
                let outer = std::mem::take(&mut self.globals);
                let outer_calls = std::mem::take(&mut self.calls);
                for item in &p.items {
                    self.collect(item);
                }
                let local = std::mem::replace(&mut self.globals, outer);
                let mut members = Scope::new();
                for (name, value) in local {
                    let qualified = format!("{}.{}", p.name.name, name);
                    let value = if matches!(&value, Ty::Named(n) if n.starts_with('@')) {
                        Ty::Named(format!("@{qualified}"))
                    } else {
                        value
                    };
                    members.insert(name, value.clone());
                    self.globals.insert(qualified, value);
                }
                let local_calls = std::mem::replace(&mut self.calls, outer_calls);
                for (name, sig) in local_calls {
                    self.calls.insert(format!("{}.{}", p.name.name, name), sig);
                }
                self.members.insert(p.name.name.clone(), members);
                self.globals
                    .insert(p.name.name.clone(), Ty::Named(p.name.name.clone()));
            }
            Item::Struct(r) => {
                self.members.insert(
                    r.name.name.clone(),
                    r.fields
                        .iter()
                        .map(|f| (f.name.name.clone(), ty(&f.ty)))
                        .collect(),
                );
            }
            Item::Transaction(r) => {
                let mut fields = Scope::new();
                self.transaction_fields(&r.body, &mut fields);
                self.members.insert(r.name.name.clone(), fields);
            }
            Item::Regblock(r) => {
                self.globals
                    .insert(format!("@regblock:{}", r.name.name), Ty::Unknown);
            }
            Item::Use(_) | Item::Extend(_) | Item::Apply(_) => {}
            _ => {
                self.globals
                    .insert(item.as_construct().name().name.clone(), Ty::Unknown);
            }
        }
    }
    fn transaction_fields(&mut self, items: &[TxnBodyItem], fields: &mut Scope) {
        for item in items {
            match item {
                TxnBodyItem::Field(f) => {
                    fields.insert(f.name.name.clone(), ty(&f.ty));
                }
                TxnBodyItem::When(w) => self.transaction_fields(&w.items, fields),
                _ => {}
            }
        }
    }
    fn constraints(&mut self, target: &Expr, body: &[Expr], scope: &Scope) {
        let target_ty = self.expr(target, scope);
        let mut local = scope.clone();
        if let Ty::Named(name) = target_ty {
            if let Some(fields) = self.members.get(&name) {
                local.extend(fields.clone());
            }
        }
        for e in body {
            self.expr(e, &local);
        }
    }
    fn distribution(&mut self, entries: &[DistEntry], scope: &Scope) {
        for e in entries {
            self.expr(&e.value, scope);
            self.expr(&e.weight, scope);
        }
    }
    fn count(&mut self, count: &HashCount, scope: &Scope) {
        match count {
            HashCount::Const(e) => {
                self.expr(e, scope);
            }
            HashCount::Range { lo, hi } => {
                self.expr(lo, scope);
                self.expr(hi, scope);
            }
        }
    }
    fn params(&mut self, params: &[Param], scope: &mut Scope) {
        for p in params {
            if let Some(e) = &p.default {
                self.expr(e, scope);
            }
            scope.insert(
                p.name.name.clone(),
                p.ty.as_ref().map(ty).unwrap_or(Ty::Unknown),
            );
        }
    }
    fn owner_scope(&self, name: &str) -> Scope {
        let mut scope = self.globals.clone();
        if let Some(m) = self.members.get(name) {
            scope.extend(m.clone());
        }
        scope.insert("self".into(), Ty::Named(name.into()));
        scope.insert("_tb".into(), Ty::Named(name.into()));
        for (key, sig) in &self.calls {
            if let Some(method) = key.strip_prefix(&format!("{name}.")) {
                scope.insert(method.into(), Ty::Named(format!("@{key}")));
                let _ = sig;
            }
        }
        scope
    }
    fn activate(&mut self, apply: &ApplyDecl) {
        let name = apply
            .path
            .segments
            .iter()
            .map(|i| i.name.as_str())
            .collect::<Vec<_>>()
            .join(".");
        if !self.active_packages.insert(name.clone()) {
            return;
        }
        let Some((package, source)) = self.packages.get(&name).cloned() else {
            self.error(
                "E_NAME",
                format!("unknown aspect package `{name}`"),
                apply.path.span,
                None,
            );
            return;
        };
        let previous_source = self.source;
        self.source = source;
        for item in &package.items {
            match item {
                Item::Extend(extension) => {
                    if let ExtendBody::Component(items) = &extension.body {
                        let owner = Ident {
                            name: extension
                                .target
                                .segments
                                .iter()
                                .map(|s| s.name.as_str())
                                .collect::<Vec<_>>()
                                .join("."),
                            span: extension.target.span,
                        };
                        self.collect_members(&owner, items);
                        self.extensions
                            .entry(owner.name)
                            .or_default()
                            .push((items.clone(), source));
                    }
                }
                Item::Apply(apply) => self.activate(apply),
                _ => {}
            }
        }
        self.source = previous_source;
    }
    fn item(&mut self, item: &Item) {
        let saved_aspects = if let Item::Test(t) = item {
            let saved = (
                self.globals.clone(),
                self.calls.clone(),
                self.members.clone(),
                self.extensions.clone(),
                self.active_packages.clone(),
            );
            for (i, item) in t.items.iter().enumerate() {
                if let TestItem::Apply(apply) = item {
                    let source = self.source;
                    self.source = t.item_source(i);
                    self.activate(apply);
                    self.source = source;
                }
            }
            Some(saved)
        } else {
            None
        };
        let mut scope = self.globals.clone();
        match item {
            Item::Function(f) => {
                self.params(&f.params, &mut scope);
                self.block(&f.body, &scope);
            }
            Item::Tseq(f) => {
                self.params(&f.params, &mut scope);
                self.block(&f.body, &scope);
            }
            Item::Test(t) => {
                if let Some(owner) = &t.for_testbench {
                    scope = self.owner_scope(&owner.name);
                }
                self.params(&t.params, &mut scope);
                let mut captures = scope.clone();
                for item in &t.items {
                    match item {
                        TestItem::Let(l) => {
                            captures.insert(
                                l.name.name.clone(),
                                l.ty.as_ref().map(ty).unwrap_or(Ty::Unknown),
                            );
                        }
                        TestItem::Phase(name, _) => {
                            scope.insert(name.name.clone(), Ty::Unknown);
                        }
                        _ => {}
                    }
                }
                let mut pending: Vec<String> = captures
                    .values()
                    .filter_map(|v| {
                        if let Ty::Named(n) = v {
                            Some(n.clone())
                        } else {
                            None
                        }
                    })
                    .collect();
                if let Some(owner) = &t.for_testbench {
                    pending.push(owner.name.clone());
                }
                let saved_globals = self.globals.clone();
                let saved_source = self.source;
                let mut visited = std::collections::BTreeSet::new();
                while let Some(owner) = pending.pop() {
                    if !visited.insert(owner.clone()) {
                        continue;
                    }
                    if let Some(members) = self.members.get(&owner) {
                        pending.extend(members.values().filter_map(|v| {
                            if let Ty::Named(n) = v {
                                Some(n.clone())
                            } else {
                                None
                            }
                        }));
                    }
                    if let Some((item, source)) = self.components.get(&owner).cloned() {
                        self.globals = captures.clone();
                        self.source = source;
                        self.checked_components.insert(owner);
                        self.item(&item);
                    }
                }
                self.globals = saved_globals;
                self.source = saved_source;
                for (i, item) in t.items.iter().enumerate() {
                    self.source = t.item_source(i);
                    match item {
                        TestItem::Let(l) => self.let_stmt(l, &mut scope),
                        TestItem::Clock(c) => {
                            self.expr(&c.period, &scope);
                            scope.insert(c.name.name.clone(), Ty::Unknown);
                        }
                        TestItem::Stmt(s) => self.stmt(s, &mut scope),
                        TestItem::Phase(_, b) => self.block(b, &scope),
                        TestItem::Scope(s) => {
                            for b in [&s.setup, &s.run, &s.check, &s.teardown]
                                .into_iter()
                                .flatten()
                            {
                                self.block(b, &scope);
                            }
                        }
                        _ => {}
                    }
                }
            }
            Item::Agent(c) | Item::Env(c) | Item::Scoreboard(c) | Item::Sequencer(c) => {
                self.component(&c.name, &c.params, &c.items)
            }
            Item::Transactor(c) => {
                self.component(&c.name, &c.params, &c.items);
                if let Some(items) = &c.when_active {
                    self.component(&c.name, &c.params, items);
                }
            }
            Item::Const(c) => {
                self.expr(&c.value, &scope);
            }
            Item::Package(p) => {
                let saved = self.globals.clone();
                if let Some(members) = self.members.get(&p.name.name) {
                    self.globals.extend(members.clone());
                }
                for item in &p.items {
                    self.item(item);
                }
                self.globals = saved;
            }
            _ => {}
        }
        if let Some((globals, calls, members, extensions, active)) = saved_aspects {
            self.globals = globals;
            self.calls = calls;
            self.members = members;
            self.extensions = extensions;
            self.active_packages = active;
        }
    }
    fn component(&mut self, owner: &Ident, params: &[Param], items: &[ComponentItem]) {
        if let Some(extensions) = self.extensions.remove(&owner.name) {
            let source = self.source;
            for (items, extension_source) in &extensions {
                self.source = *extension_source;
                self.component(owner, params, items);
            }
            self.source = source;
            self.extensions.insert(owner.name.clone(), extensions);
        }
        let mut scope = self.owner_scope(&owner.name);
        self.params(params, &mut scope);
        scope.insert("bus".into(), Ty::Unknown);
        for item in items {
            match item {
                ComponentItem::Field(f) => {
                    if let Some(e) = &f.default {
                        self.expr(e, &scope);
                    }
                }
                ComponentItem::Hookable(f) => {
                    let mut local = scope.clone();
                    self.params(&f.params, &mut local);
                    self.block(&f.body, &local);
                }
                ComponentItem::Lifecycle(_, b) => self.block(b, &scope),
                ComponentItem::OnHandler(h) => self.handler(h, &scope),
                ComponentItem::TargetTlmThread(t) => {
                    let mut local = scope.clone();
                    self.params(&t.params, &mut local);
                    self.block(&t.body, &local);
                }
                _ => {}
            }
        }
    }
    fn handler(&mut self, h: &OnHandler, scope: &Scope) {
        let mut local = scope.clone();
        if let ExprKind::Call { callee, args } = h.event.kind.as_ref() {
            self.expr(callee, scope);
            for arg in args {
                if let ExprKind::Ident(id) = arg_expr(arg).kind.as_ref() {
                    local.insert(id.name.clone(), Ty::Unknown);
                } else {
                    self.expr(arg_expr(arg), scope);
                }
            }
        } else {
            self.expr(&h.event, scope);
            if let ExprKind::Field { target, name } = h.event.kind.as_ref() {
                if let Ty::Named(owner) = self.expr(target, scope) {
                    if h.hook.is_some() {
                        if let Some(sig) =
                            self.calls.get(&format!("{owner}.{}", name.name)).cloned()
                        {
                            self.params(&sig.params, &mut local);
                        }
                    }
                    if self.globals.contains_key(&format!("@regblock:{owner}")) {
                        local.insert("data".into(), Ty::Number);
                    }
                }
            }
        }
        self.block(&h.body, &local);
    }
    fn block(&mut self, b: &Block, parent: &Scope) {
        let saved = self.source;
        let mut scope = parent.clone();
        for (i, stmt) in b.stmts.iter().enumerate() {
            self.source = b.stmt_source(i);
            self.stmt(stmt, &mut scope);
        }
        self.source = saved;
    }
    fn let_stmt(&mut self, l: &LetStmt, scope: &mut Scope) {
        let actual = l
            .value
            .as_ref()
            .map(|e| self.expr(e, scope))
            .unwrap_or(Ty::Unknown);
        scope.insert(l.name.name.clone(), l.ty.as_ref().map(ty).unwrap_or(actual));
    }
    fn args(&mut self, args: &[CallArg], scope: &Scope) -> Vec<Ty> {
        args.iter().map(|a| self.expr(arg_expr(a), scope)).collect()
    }
    fn stmt(&mut self, s: &Stmt, scope: &mut Scope) {
        match &s.kind {
            StmtKind::Let(l) => self.let_stmt(l, scope),
            StmtKind::Expr(e) | StmtKind::Yield(e) | StmtKind::Release(e) => {
                self.expr(e, scope);
            }
            StmtKind::Return(e) => {
                if let Some(e) = e {
                    self.expr(e, scope);
                }
            }
            StmtKind::Assign { target, value } | StmtKind::Send { target, value } => {
                self.expr(target, scope);
                self.expr(value, scope);
            }
            StmtKind::For(f) => {
                self.expr(&f.iter, scope);
                let mut local = scope.clone();
                local.insert(f.var.name.clone(), Ty::Unknown);
                self.block(&f.body, &local);
            }
            StmtKind::Repeat(r) => {
                self.expr(&r.count, scope);
                self.block(&r.body, scope);
            }
            StmtKind::Loop(b) => self.block(b, scope),
            StmtKind::While { cond, body, .. } => {
                self.expr(cond, scope);
                self.block(body, scope);
            }
            StmtKind::If(i) => {
                self.expr(&i.cond, scope);
                self.block(&i.then_block, scope);
                for (e, b) in &i.elsifs {
                    self.expr(e, scope);
                    self.block(b, scope);
                }
                if let Some(b) = &i.else_block {
                    self.block(b, scope);
                }
            }
            StmtKind::Fork(f) => {
                for b in &f.branches {
                    self.block(b, scope);
                }
            }
            StmtKind::Parallel(bs) | StmtKind::Schedule(bs) => {
                for b in bs {
                    self.block(b, scope);
                }
            }
            StmtKind::Select(arms) => {
                for a in arms {
                    self.expr(&a.event, scope);
                    self.block(&a.action, scope);
                }
            }
            StmtKind::Assert(v) | StmtKind::Assume(v) | StmtKind::Cover(v) => {
                for e in [&v.expr, &v.else_fail].into_iter().flatten() {
                    self.expr(e, scope);
                }
            }
            StmtKind::Log { args, .. } | StmtKind::LogF { args, .. } => {
                let mut seen = std::collections::BTreeSet::new();
                for arg in args {
                    match arg {
                        CallArg::Named { name, value } if name.name == "verbosity" => {
                            if !seen.insert("verbosity") {
                                self.error(
                                    "E_LOG",
                                    "more than one `verbosity=` argument".into(),
                                    name.span,
                                    None,
                                );
                            }
                            if !matches!(value.kind.as_ref(), ExprKind::Ident(id) if matches!(id.name.as_str(), "NONE" | "LOW" | "MEDIUM" | "HIGH" | "FULL" | "DEBUG"))
                            {
                                self.error(
                                    "E_LOG",
                                    "`verbosity` takes a verbosity level".into(),
                                    value.span,
                                    None,
                                );
                            }
                        }
                        CallArg::Named { name, value } if name.name == "id" => {
                            if !matches!(value.kind.as_ref(), ExprKind::String(s) if !s.is_empty() && !s.contains("${"))
                            {
                                self.error(
                                    "E_LOG",
                                    "`id` takes a non-interpolated string literal".into(),
                                    value.span,
                                    None,
                                );
                            }
                        }
                        _ => {
                            self.expr(arg_expr(arg), scope);
                        }
                    }
                }
            }
            StmtKind::Emit { args, .. } => {
                self.args(args, scope);
            }
            StmtKind::After { duration, body, .. } => {
                self.expr(duration, scope);
                self.block(body, scope);
            }
            StmtKind::Wait { duration, .. } => {
                self.expr(duration, scope);
            }
            StmtKind::WaitUntil {
                conditions,
                timeout,
                ..
            } => {
                for e in conditions {
                    self.expr(e, scope);
                }
                if let Some(t) = timeout {
                    self.expr(&t.cycles, scope);
                    if let Some(e) = &t.message {
                        self.expr(e, scope);
                    }
                }
            }
            StmtKind::Fail { msg, .. } => {
                self.expr(msg, scope);
            }
            StmtKind::Randomize {
                target, with_body, ..
            } => self.constraints(target, with_body, scope),
            StmtKind::On(h) => self.handler(h, scope),
            StmtKind::Break { .. }
            | StmtKind::Continue { .. }
            | StmtKind::JoinAll { .. }
            | StmtKind::Apply(_) => {}
        }
    }
    fn expr(&mut self, e: &Expr, scope: &Scope) -> Ty {
        match e.kind.as_ref() {
            ExprKind::Ident(id) => {
                if let Some(t) = scope.get(&id.name) {
                    return t.clone();
                }
                if builtin(&id.name) {
                    return Ty::Unknown;
                }
                let suggestion = nearest_name(&id.name, scope.keys().map(String::as_str));
                let message = match suggestion {
                    Some(name) => {
                        format!("unknown identifier `{}`; did you mean `{name}`?", id.name)
                    }
                    None => format!("unknown identifier `{}`", id.name),
                };
                self.error("E_NAME", message, id.span, None);
                Ty::Error
            }
            ExprKind::Int(_) | ExprKind::Float(_) => Ty::Number,
            ExprKind::String(text) => {
                let mut rest = text.as_str();
                while let Some(start) = rest.find("${") {
                    rest = &rest[start + 2..];
                    let Some(end) = rest.find('}') else {
                        break;
                    };
                    let capture = &rest[..end];
                    let expression = capture
                        .rsplit_once(':')
                        .map(|(expression, _)| expression)
                        .unwrap_or(capture);
                    if let Ok(expr) = crate::parser::parse_expr_fragment_complete(expression.trim())
                    {
                        let before = self.errors.len();
                        self.expr(&expr, scope);
                        for diagnostic in &mut self.errors[before..] {
                            diagnostic.site.span = e.span;
                        }
                    }
                    rest = &rest[end + 1..];
                }
                Ty::String
            }
            ExprKind::Bool(_) => Ty::Bool,
            ExprKind::Field { target, name } => {
                let base = self.expr(target, scope);
                if let Ty::Named(owner) = base {
                    if let Some(t) = self.members.get(&owner).and_then(|m| m.get(&name.name)) {
                        return t.clone();
                    }
                }
                Ty::Unknown
            }
            ExprKind::Call { callee, args } => {
                let key = match callee.kind.as_ref() {
                    ExprKind::Ident(id) => match scope.get(&id.name) {
                        Some(Ty::Named(n)) if n.starts_with('@') => Some(n[1..].to_string()),
                        Some(Ty::Unknown) | None => Some(id.name.clone()),
                        _ => {
                            self.error(
                                "E_NOT_CALLABLE",
                                format!("`{}` is not callable", id.name),
                                id.span,
                                None,
                            );
                            None
                        }
                    },
                    ExprKind::Field { target, name } => match self.expr(target, scope) {
                        Ty::Named(n) => {
                            let key = format!("{n}.{}", name.name);
                            if self.components.contains_key(&n)
                                && !self.calls.contains_key(&key)
                                && !matches!(
                                    name.name.as_str(),
                                    "idle" | "idle_in" | "idle_out" | "quiesced" | "heartbeat"
                                )
                            {
                                self.error(
                                    "E_MEMBER",
                                    format!("unknown method `{}` on `{n}`", name.name),
                                    name.span,
                                    None,
                                );
                            }
                            Some(key)
                        }
                        _ => None,
                    },
                    _ => {
                        self.expr(callee, scope);
                        None
                    }
                };
                let actual = self.args(args, scope);
                if let Some(sig) = key.as_ref().and_then(|k| self.calls.get(k)).cloned() {
                    let key = key.unwrap();
                    let required = sig.params.iter().filter(|p| p.default.is_none()).count();
                    if args.len() < required || args.len() > sig.params.len() {
                        self.error(
                            "E_ARITY",
                            format!(
                                "`{key}` expects {} arguments, but {} supplied",
                                sig.params.len(),
                                args.len()
                            ),
                            e.span,
                            Some(sig.site),
                        );
                    }
                    let mut bound = vec![false; sig.params.len()];
                    for (i, (a, actual)) in args.iter().zip(actual).enumerate() {
                        let param = match a {
                            CallArg::Expr(_) => sig.params.get(i),
                            CallArg::Named { name, .. } => {
                                sig.params.iter().find(|p| p.name.name == name.name)
                            }
                        };
                        if let Some(p) = param {
                            let index = sig
                                .params
                                .iter()
                                .position(|candidate| candidate.name.name == p.name.name)
                                .unwrap();
                            if bound[index] {
                                self.error(
                                    "E_ARGUMENT_BINDING",
                                    format!("parameter `{}` supplied more than once", p.name.name),
                                    arg_expr(a).span,
                                    Some(sig.site),
                                );
                            }
                            bound[index] = true;
                            if let Some(expected) = &p.ty {
                                let expected = ty(expected);
                                if incompatible(&expected, &actual) {
                                    self.error("E_ARGUMENT_TYPE", format!("argument `{}` to `{key}` has incompatible type: expected {expected:?}, got {actual:?}", p.name.name), arg_expr(a).span, Some(sig.site));
                                }
                            }
                        } else if let CallArg::Named { name, .. } = a {
                            self.error(
                                "E_ARGUMENT_BINDING",
                                format!("unknown parameter `{}` for `{key}`", name.name),
                                name.span,
                                Some(sig.site),
                            );
                        }
                    }
                    if args.len() >= required && args.len() <= sig.params.len() {
                        for (p, present) in sig.params.iter().zip(bound) {
                            if !present && p.default.is_none() {
                                self.error(
                                    "E_ARITY",
                                    format!("missing argument `{}` to `{key}`", p.name.name),
                                    e.span,
                                    Some(sig.site),
                                );
                            }
                        }
                    }
                    sig.result
                } else {
                    if matches!(callee.kind.as_ref(), ExprKind::Ident(_)) {
                        self.expr(callee, scope);
                    }
                    Ty::Unknown
                }
            }
            ExprKind::Binary { op, lhs, rhs } => {
                let a = self.expr(lhs, scope);
                let b = self.expr(rhs, scope);
                if a == Ty::Error || b == Ty::Error {
                    Ty::Error
                } else if matches!(
                    op,
                    BinaryOp::Eq
                        | BinaryOp::Ne
                        | BinaryOp::Lt
                        | BinaryOp::Le
                        | BinaryOp::Gt
                        | BinaryOp::Ge
                        | BinaryOp::AndAnd
                        | BinaryOp::OrOr
                        | BinaryOp::AndKw
                        | BinaryOp::OrKw
                        | BinaryOp::In
                        | BinaryOp::Inside
                ) {
                    Ty::Bool
                } else {
                    a
                }
            }
            ExprKind::Send {
                target: lhs,
                value: rhs,
            }
            | ExprKind::CoverArrow { lhs, rhs, .. } => {
                let a = self.expr(lhs, scope);
                let b = self.expr(rhs, scope);
                if a == Ty::Error || b == Ty::Error {
                    Ty::Error
                } else {
                    a
                }
            }
            ExprKind::Unary { expr, .. }
            | ExprKind::Ref(expr)
            | ExprKind::Paren(expr)
            | ExprKind::ForkCall { call: expr }
            | ExprKind::NamedArg { value: expr, .. } => self.expr(expr, scope),
            ExprKind::HashHash { expr, count } | ExprKind::SeqRepeat { expr, count } => {
                self.count(count, scope);
                self.expr(expr, scope)
            }
            ExprKind::Cast { expr, ty: t } => {
                self.expr(expr, scope);
                ty(t)
            }
            ExprKind::Index { target, index } => {
                self.expr(target, scope);
                self.expr(index, scope);
                Ty::Unknown
            }
            ExprKind::BitSlice { target, hi, lo } => {
                self.expr(target, scope);
                self.expr(hi, scope);
                self.expr(lo, scope);
                Ty::Number
            }
            ExprKind::Ternary {
                cond,
                then_branch,
                else_branch,
            } => {
                self.expr(cond, scope);
                let a = self.expr(then_branch, scope);
                self.expr(else_branch, scope);
                a
            }
            ExprKind::SetLit(es)
            | ExprKind::SystemCall { args: es, .. }
            | ExprKind::SolveOrder { args: es } => {
                for e in es {
                    self.expr(e, scope);
                }
                Ty::Unknown
            }
            ExprKind::RangeLit { lo, hi } => {
                for e in [lo, hi].into_iter().flatten() {
                    self.expr(e, scope);
                }
                Ty::Unknown
            }
            ExprKind::StructLit { ty: t, fields } => {
                for f in fields {
                    self.expr(&f.value, scope);
                }
                ty(t)
            }
            ExprKind::Membership { expr, set } => {
                self.expr(expr, scope);
                self.expr(set, scope);
                Ty::Bool
            }
            ExprKind::Randomize {
                target, with_body, ..
            } => {
                self.constraints(target, with_body, scope);
                Ty::Bool
            }
            ExprKind::SoftConstraint(s) => {
                self.expr(&s.expr, scope);
                if let Some(w) = &s.weight {
                    self.expr(w, scope);
                }
                Ty::Unknown
            }
            ExprKind::DistDirective { target, entries } => {
                self.expr(target, scope);
                self.distribution(entries, scope);
                Ty::Unknown
            }
            ExprKind::DistLit(entries) => {
                self.distribution(entries, scope);
                Ty::Unknown
            }
            ExprKind::ForEachConstraint { var, iter, body } => {
                self.expr(iter, scope);
                let mut local = scope.clone();
                local.insert(var.name.clone(), Ty::Unknown);
                for e in body {
                    self.expr(e, &local);
                }
                Ty::Unknown
            }
            ExprKind::Time(_) | ExprKind::ImplicitSelf => Ty::Unknown,
        }
    }
}
fn arg_expr(a: &CallArg) -> &Expr {
    match a {
        CallArg::Expr(e) | CallArg::Named { value: e, .. } => e,
    }
}
fn incompatible(a: &Ty, b: &Ty) -> bool {
    if let (Ty::Aggregate(ak, at, ad), Ty::Aggregate(bk, bt, bd)) = (a, b) {
        return ak != bk
            || at.len() != bt.len()
            || at.iter().zip(bt).any(|(a, b)| incompatible(a, b))
            || ad.len() != bd.len()
            || ad
                .iter()
                .zip(bd)
                .any(|(a, b)| a != "?" && b != "?" && a != b);
    }
    !matches!(a, Ty::Unknown | Ty::Error)
        && !matches!(b, Ty::Unknown | Ty::Error)
        && a != b
        && !matches!((a, b), (Ty::Number, Ty::Bool) | (Ty::Bool, Ty::Number))
}
fn builtin(n: &str) -> bool {
    matches!(
        n,
        "info"
            | "warn"
            | "warning"
            | "error"
            | "fatal"
            | "debug"
            | "trace"
            | "LOW"
            | "MEDIUM"
            | "HIGH"
            | "NONE"
            | "FULL"
            | "DEBUG"
            | "cycle_count"
            | "bitbash"
            | "errors"
            | "range"
            | "len"
            | "min"
            | "max"
            | "abs"
            | "random"
            | "urandom"
            | "finish"
            | "idle"
            | "posedge"
            | "negedge"
    )
}

fn integer(raw: &str) -> Option<u128> {
    let raw = raw.replace('_', "");
    if let Some(n) = raw.strip_prefix("0x").or_else(|| raw.strip_prefix("0X")) {
        u128::from_str_radix(n, 16).ok()
    } else if let Some(n) = raw.strip_prefix("0b").or_else(|| raw.strip_prefix("0B")) {
        u128::from_str_radix(n, 2).ok()
    } else {
        raw.parse().ok()
    }
}

fn nearest_name<'a>(name: &str, candidates: impl Iterator<Item = &'a str>) -> Option<&'a str> {
    if name.len() < 3 {
        return None;
    }
    let mut best = None;
    let mut best_distance = 3;
    let mut tied = false;
    for candidate in candidates.filter(|candidate| !candidate.contains(['.', '@'])) {
        let mut row: Vec<usize> = (0..=candidate.chars().count()).collect();
        for (i, a) in name.chars().enumerate() {
            let mut previous = row[0];
            row[0] = i + 1;
            for (j, b) in candidate.chars().enumerate() {
                let old = row[j + 1];
                row[j + 1] = (row[j] + 1)
                    .min(old + 1)
                    .min(previous + usize::from(a != b));
                previous = old;
            }
        }
        let distance = *row.last().unwrap();
        if distance < best_distance {
            best = Some(candidate);
            best_distance = distance;
            tied = false;
        } else if distance == best_distance {
            tied = true;
        }
    }
    if tied {
        None
    } else {
        best
    }
}
