//! Resolve component type identities before checking or lowering. Package
//! components are emitted as ordinary, uniquely named components; source
//! spans and source IDs remain attached to their original declarations.
use crate::{ast::*, lexer::Span};
use std::collections::{HashMap, HashSet};

pub const PREFIX: &str = "__harc_pkg_";

pub fn display_name(name: &str) -> String {
    let decoded = decode(name);
    if let Some(original) = decoded.strip_prefix("$aspect:").and_then(|v| v.split_once(':')).map(|(_, n)| n) {
        return display_name(original);
    }
    decoded
}
fn decode(name: &str) -> String {
    let Some(hex) = name.strip_prefix(PREFIX) else {
        return name.into();
    };
    if hex.len() % 2 != 0 {
        return name.into();
    }
    let bytes: Option<Vec<u8>> = hex
        .as_bytes()
        .chunks_exact(2)
        .map(|p| {
            let s = std::str::from_utf8(p).ok()?;
            u8::from_str_radix(s, 16).ok()
        })
        .collect();
    bytes
        .and_then(|b| String::from_utf8(b).ok())
        .unwrap_or_else(|| name.into())
}
fn encode(name: &str) -> String {
    use std::fmt::Write;
    let mut out = PREFIX.to_owned();
    for b in name.bytes() {
        write!(&mut out, "{b:02x}").unwrap();
    }
    out
}

pub(crate) fn is_aspect_variant(name: &str) -> bool {
    decode(name).starts_with("$aspect:")
}
/// Recover the declaring component name for an aspect specialization.
/// Backend-only variants should not change the identity of source sites.
pub(crate) fn source_component_name(name: &str) -> String {
    let decoded = decode(name);
    decoded
        .strip_prefix("$aspect:")
        .and_then(|variant| variant.split_once(':'))
        .map_or_else(|| name.to_owned(), |(_, original)| original.to_owned())
}
#[derive(Debug, Clone)]
pub struct NamespaceError {
    pub source: SourceId,
    pub span: Span,
    pub message: String,
}
impl NamespaceError {
    pub fn render(&self, files: &[SourceFile]) -> String {
        let loc = files
            .iter()
            .find_map(|f| f.source_for_id(self.source))
            .map(|s| {
                let b = &s.text.as_bytes()[..self.span.start_usize().min(s.text.len())];
                let line = 1 + b.iter().filter(|&&x| x == b'\n').count();
                let col = b
                    .iter()
                    .rposition(|&x| x == b'\n')
                    .map_or(b.len() + 1, |i| b.len() - i);
                format!("{}:{line}:{col}", s.name)
            })
            .unwrap_or_else(|| "<unknown source>".into());
        format!("{loc}: {}", self.message)
    }
}
fn component_name(item: &Item) -> Option<&Ident> {
    match item {
        Item::Agent(c) | Item::Env(c) | Item::Scoreboard(c) | Item::Sequencer(c) => Some(&c.name),
        Item::Transactor(c) => Some(&c.name),
        _ => None,
    }
}
#[derive(Clone, Default)]
struct Registry {
    names: HashMap<String, String>,
    members: HashMap<String, Vec<String>>,
    test_bindings: HashMap<String, Vec<String>>,
    test_imports: HashMap<String, Vec<UseDecl>>,
    member_types: HashMap<(String, String), String>,
    hook_params: HashMap<(String, String), Vec<Param>>,
    test_types: HashMap<String, HashMap<String, Option<String>>>,
    // Used only while discovering which normalized component names a body needs.
    referenced: Option<std::cell::RefCell<HashSet<String>>>,
}
impl Registry {
    fn collect(
        &mut self,
        items: &[Item],
        prefix: &str,
        source: SourceId,
    ) -> Result<(), NamespaceError> {
        for item in items {
            if let Item::Package(p) = item {
                let path = if prefix.is_empty() {
                    p.name.name.clone()
                } else {
                    format!("{prefix}.{}", p.name.name)
                };
                self.collect(&p.items, &path, source)?;
            } else if let Some(name) = component_name(item) {
                let path = if prefix.is_empty() {
                    name.name.clone()
                } else {
                    format!("{prefix}.{}", name.name)
                };
                let id = if prefix.is_empty() {
                    name.name.clone()
                } else {
                    encode(&path)
                };
                if self.names.insert(path.clone(), id.clone()).is_some() {
                    return Err(NamespaceError {
                        source,
                        span: name.span,
                        message: format!("duplicate component declaration `{path}`"),
                    });
                }
                let items: &[ComponentItem] = match item {
                    Item::Agent(c) | Item::Env(c) | Item::Scoreboard(c) | Item::Sequencer(c) => {
                        &c.items
                    }
                    Item::Transactor(c) => &c.items,
                    _ => unreachable!(),
                };
                let members = items
                    .iter()
                    .filter_map(|i| match i {
                        ComponentItem::Field(f) => Some(f.name.name.clone()),
                        ComponentItem::Hookable(m) => Some(m.name.name.clone()),
                        _ => None,
                    })
                    .collect();
                self.members.insert(id, members);
            }
        }
        Ok(())
    }
}
struct Rewrite<'a> {
    registry: &'a Registry,
    package: String,
    scopes: Vec<HashMap<String, Option<String>>>,
    imports: HashMap<String, String>,
    source: SourceId,
    error: Option<NamespaceError>,
}
impl Rewrite<'_> {
    fn resolve(&self, path: &str) -> Option<String> {
        let id = self.resolve_name(path)?;
        if let Some(referenced) = &self.registry.referenced {
            referenced.borrow_mut().insert(id.clone());
        }
        Some(id)
    }
    fn resolve_name(&self, path: &str) -> Option<String> {
        let mut package = self.package.as_str();
        while !package.is_empty() {
            if let Some(id) = self.registry.names.get(&format!("{package}.{path}")) {
                return Some(id.clone());
            }
            package = package.rsplit_once('.').map_or("", |(p, _)| p);
        }
        if !path.contains('.') {
            if let Some(full) = self.imports.get(path) {
                if let Some(id) = self.registry.names.get(full) {
                    return Some(id.clone());
                }
            }
        }
        self.registry.names.get(path).cloned()
    }
    fn declaration_id(&self, name: &str) -> String {
        let path = if self.package.is_empty() {
            name.to_owned()
        } else {
            format!("{}.{name}", self.package)
        };
        self.registry
            .names
            .get(&path)
            .cloned()
            .unwrap_or_else(|| name.into())
    }
    fn import(&mut self, u: &UseDecl) {
        let parts = &u.path.segments;
        if let Some(last) = parts.last() {
            self.imports.insert(
                last.name.clone(),
                parts
                    .iter()
                    .map(|i| i.name.as_str())
                    .collect::<Vec<_>>()
                    .join("."),
            );
        }
    }
    fn shadowed(&self, name: &str) -> bool {
        self.scopes.iter().rev().any(|s| s.contains_key(name))
    }
    fn bind(&mut self, name: &str) {
        self.scopes.last_mut().unwrap().insert(name.into(), None);
    }
    fn scope(&mut self) {
        self.scopes.push(HashMap::new());
    }
    fn pop(&mut self) {
        self.scopes.pop();
    }
    fn named_type(&self, ty: Option<&TypeExpr>) -> Option<String> {
        let TypeExpr::Named { name, .. } = ty? else {
            return None;
        };
        let path = name
            .segments
            .iter()
            .map(|i| i.name.as_str())
            .collect::<Vec<_>>()
            .join(".");
        Some(self.resolve(&path).unwrap_or(path))
    }
    fn expr_type(&self, expr: &Expr) -> Option<String> {
        match &*expr.kind {
            ExprKind::Ident(i) => {
                for scope in self.scopes.iter().rev() {
                    if let Some(ty) = scope.get(&i.name) {
                        return ty.clone();
                    }
                }
                self.resolve(&i.name).or_else(|| {
                    self.registry
                        .members
                        .contains_key(&i.name)
                        .then(|| i.name.clone())
                })
            }
            ExprKind::Field { target, name } => self
                .registry
                .member_types
                .get(&(self.expr_type(target)?, name.name.clone()))
                .cloned(),
            ExprKind::Call { callee, .. } | ExprKind::Paren(callee) | ExprKind::Ref(callee) => {
                self.expr_type(callee)
            }
            ExprKind::Cast { ty, .. } => self.named_type(Some(ty)),
            _ => None,
        }
    }
    fn implicit_hook_bindings(&mut self, event: &Expr) {
        let (owner, name) = match &*event.kind {
            ExprKind::Field { target, name } => (self.expr_type(target), &name.name),
            ExprKind::Ident(name) => (
                self.scopes
                    .iter()
                    .rev()
                    .find_map(|s| s.get("self").cloned())
                    .flatten(),
                &name.name,
            ),
            _ => return,
        };
        let Some(owner) = owner else {
            return;
        };
        let Some(params) = self.registry.hook_params.get(&(owner, name.clone())) else {
            return;
        };
        for param in params {
            let ty = self.named_type(param.ty.as_ref());
            self.scopes
                .last_mut()
                .unwrap()
                .insert(param.name.name.clone(), ty);
        }
    }
    fn path(&mut self, p: &mut Path) {
        let text = p
            .segments
            .iter()
            .map(|i| i.name.as_str())
            .collect::<Vec<_>>()
            .join(".");
        if let Some(id) = self.resolve(&text) {
            let span = p.segments.last().map_or(p.span, |i| i.span);
            p.segments = vec![Ident { name: id, span }];
        }
    }
    fn ty(&mut self, t: &mut TypeExpr) {
        match t {
            TypeExpr::Named { name, generics, .. } => {
                let path = name
                    .segments
                    .iter()
                    .map(|i| i.name.as_str())
                    .collect::<Vec<_>>()
                    .join(".");
                if name.segments.len() > 1
                    && self.resolve(&path).is_none()
                    && name.segments.last().is_some_and(|last| {
                        self.registry
                            .names
                            .keys()
                            .any(|n| n.rsplit('.').next() == Some(last.name.as_str()))
                    })
                    && self.error.is_none()
                {
                    self.error = Some(NamespaceError {
                        source: self.source,
                        span: name.span,
                        message: format!("unknown qualified component type `{path}`"),
                    });
                }
                self.path(name);
                for a in generics {
                    self.type_arg(a);
                }
            }
            TypeExpr::Builtin { args, .. } => {
                for a in args {
                    self.type_arg(a);
                }
            }
        }
    }
    fn type_arg(&mut self, a: &mut TypeArg) {
        match a {
            TypeArg::Type(t) => self.ty(t),
            TypeArg::Expr(e) | TypeArg::Named { value: e, .. } => self.expr(e),
        }
    }
    fn params(&mut self, ps: &mut [Param]) {
        for p in ps {
            if let Some(t) = &mut p.ty {
                self.ty(t);
            }
            if let Some(e) = &mut p.default {
                self.expr(e);
            }
            let ty = self.named_type(p.ty.as_ref());
            self.scopes
                .last_mut()
                .unwrap()
                .insert(p.name.name.clone(), ty);
        }
    }
    fn expr_path(e: &Expr) -> Option<Vec<Ident>> {
        match &*e.kind {
            ExprKind::Ident(i) => Some(vec![i.clone()]),
            ExprKind::Field { target, name } => {
                let mut p = Self::expr_path(target)?;
                p.push(name.clone());
                Some(p)
            }
            _ => None,
        }
    }
    fn expr(&mut self, e: &mut Expr) {
        // Rewrite the longest component type prefix of a static path, but
        // never a path rooted in a local or component member.
        if let Some(parts) = Self::expr_path(e) {
            if !self.shadowed(&parts[0].name) {
                for n in (1..=parts.len()).rev() {
                    let path = parts[..n]
                        .iter()
                        .map(|i| i.name.as_str())
                        .collect::<Vec<_>>()
                        .join(".");
                    if let Some(id) = self.resolve(&path) {
                        if id == path {
                            break;
                        }
                        let mut new = Expr::new(
                            ExprKind::Ident(Ident {
                                name: id,
                                span: parts[n - 1].span,
                            }),
                            e.span,
                        );
                        for part in &parts[n..] {
                            new = Expr::new(
                                ExprKind::Field {
                                    target: new,
                                    name: part.clone(),
                                },
                                e.span,
                            );
                        }
                        *e = new;
                        return;
                    }
                }
            }
        }
        match e.kind.as_mut() {
            ExprKind::Field { target, .. }
            | ExprKind::Paren(target)
            | ExprKind::Ref(target)
            | ExprKind::Unary { expr: target, .. }
            | ExprKind::NamedArg { value: target, .. } => self.expr(target),
            ExprKind::Cast { expr, ty } => {
                self.expr(expr);
                self.ty(ty);
            }
            ExprKind::Index { target, index } => {
                self.expr(target);
                self.expr(index);
            }
            ExprKind::BitSlice { target, hi, lo } => {
                self.expr(target);
                self.expr(hi);
                self.expr(lo);
            }
            ExprKind::Call { callee, args } => {
                self.expr(callee);
                for a in args {
                    match a {
                        CallArg::Expr(e) | CallArg::Named { value: e, .. } => self.expr(e),
                    }
                }
            }
            ExprKind::ForkCall { call } => self.expr(call),
            ExprKind::Send {
                target: lhs,
                value: rhs,
            }
            | ExprKind::Binary { lhs, rhs, .. }
            | ExprKind::Membership {
                expr: lhs,
                set: rhs,
            } => {
                self.expr(lhs);
                self.expr(rhs);
            }
            ExprKind::CoverArrow { lhs, rhs, count } => {
                self.expr(lhs);
                self.expr(rhs);
                if let Some(c) = count {
                    self.count(c);
                }
            }
            ExprKind::HashHash { count, expr } | ExprKind::SeqRepeat { count, expr } => {
                self.count(count);
                self.expr(expr);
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
            ExprKind::RangeLit { lo, hi, .. } => {
                if let Some(e) = lo {
                    self.expr(e);
                }
                if let Some(e) = hi {
                    self.expr(e);
                }
            }
            ExprKind::SetLit(es)
            | ExprKind::SystemCall { args: es, .. }
            | ExprKind::SolveOrder { args: es } => {
                for e in es {
                    self.expr(e);
                }
            }
            ExprKind::DistLit(es) => {
                for x in es {
                    self.expr(&mut x.value);
                    self.expr(&mut x.weight);
                }
            }
            ExprKind::Randomize {
                target, with_body, ..
            } => {
                self.expr(target);
                for e in with_body {
                    self.expr(e);
                }
            }
            ExprKind::SoftConstraint(c) => {
                self.expr(&mut c.expr);
                if let Some(e) = &mut c.weight {
                    self.expr(e);
                }
            }
            ExprKind::DistDirective { target, entries } => {
                self.expr(target);
                for x in entries {
                    self.expr(&mut x.value);
                    self.expr(&mut x.weight);
                }
            }
            ExprKind::ForEachConstraint { var, iter, body } => {
                self.expr(iter);
                self.scope();
                self.bind(&var.name);
                for e in body {
                    self.expr(e);
                }
                self.pop();
            }
            ExprKind::StructLit { ty, fields } => {
                self.ty(ty);
                for f in fields {
                    self.expr(&mut f.value);
                }
            }
            ExprKind::String(s) if s.contains("${") => {
                // Interpolation is parsed by the backends. Normalize its
                // expression as well, retaining the enclosing literal span.
                let mut result = String::new();
                let mut rest = s.as_str();
                while let Some((before, tail)) = rest.split_once("${") {
                    let Some((capture, after)) = tail.split_once('}') else {
                        break;
                    };
                    let (expr, fmt) = capture
                        .rsplit_once(':')
                        .map_or((capture, None), |(a, b)| (a, Some(b)));
                    result.push_str(before);
                    result.push_str("${");
                    if let Ok(mut parsed) = crate::parser::parse_expr_fragment_complete(expr.trim())
                    {
                        self.expr(&mut parsed);
                        crate::pretty::print_expr(&mut result, &parsed);
                    } else {
                        result.push_str(expr);
                    }
                    if let Some(fmt) = fmt {
                        result.push(':');
                        result.push_str(fmt);
                    }
                    result.push('}');
                    rest = after;
                }
                result.push_str(rest);
                *s = result;
            }
            ExprKind::Int(_)
            | ExprKind::Float(_)
            | ExprKind::Time(_)
            | ExprKind::String(_)
            | ExprKind::Bool(_)
            | ExprKind::Ident(_)
            | ExprKind::ImplicitSelf => {}
        }
    }
    fn count(&mut self, c: &mut HashCount) {
        match c {
            HashCount::Const(e) => self.expr(e),
            HashCount::Range { lo, hi } => {
                self.expr(lo);
                self.expr(hi);
            }
        }
    }
    fn block(&mut self, b: &mut Block) {
        self.scope();
        for s in &mut b.stmts {
            self.stmt(s);
        }
        self.pop();
    }
    fn args(&mut self, args: &mut [CallArg]) {
        for a in args {
            match a {
                CallArg::Expr(e) | CallArg::Named { value: e, .. } => self.expr(e),
            }
        }
    }
    fn let_stmt(&mut self, l: &mut LetStmt) {
        if let Some(t) = &mut l.ty {
            self.ty(t);
        }
        if let Some(e) = &mut l.value {
            self.expr(e);
        }
        for p in &mut l.probes {
            self.ty(&mut p.ty);
        }
        let ty = self
            .named_type(l.ty.as_ref())
            .or_else(|| l.value.as_ref().and_then(|e| self.expr_type(e)));
        self.scopes
            .last_mut()
            .unwrap()
            .insert(l.name.name.clone(), ty);
    }
    fn handler(&mut self, h: &mut OnHandler) {
        if let ExprKind::Call { callee, args } = h.event.kind.as_mut() {
            self.expr(callee);
            self.scope();
            for a in args {
                match a {
                    CallArg::Expr(e) if matches!(&*e.kind, ExprKind::Ident(_)) => {
                        if let ExprKind::Ident(i) = &*e.kind {
                            self.bind(&i.name);
                        }
                    }
                    CallArg::Expr(e) | CallArg::Named { value: e, .. } => self.expr(e),
                }
            }
        } else {
            self.expr(&mut h.event);
            self.scope();
            self.implicit_hook_bindings(&h.event);
        }
        self.block(&mut h.body);
        self.pop();
    }
    fn stmt(&mut self, s: &mut Stmt) {
        match &mut s.kind {
            StmtKind::Let(l) => self.let_stmt(l),
            StmtKind::Assign { target, value } | StmtKind::Send { target, value } => {
                self.expr(target);
                self.expr(value);
            }
            StmtKind::For(f) => {
                self.expr(&mut f.iter);
                self.scope();
                self.bind(&f.var.name);
                self.block(&mut f.body);
                self.pop();
            }
            StmtKind::Repeat(r) => {
                self.expr(&mut r.count);
                self.block(&mut r.body);
            }
            StmtKind::Loop(b) => self.block(b),
            StmtKind::While { cond, body, .. } => {
                self.expr(cond);
                self.block(body);
            }
            StmtKind::If(i) => {
                self.expr(&mut i.cond);
                self.block(&mut i.then_block);
                for (e, b) in &mut i.elsifs {
                    self.expr(e);
                    self.block(b);
                }
                if let Some(b) = &mut i.else_block {
                    self.block(b);
                }
            }
            StmtKind::Fork(f) => {
                for b in &mut f.branches {
                    self.block(b);
                }
            }
            StmtKind::Parallel(bs) | StmtKind::Schedule(bs) => {
                for b in bs {
                    self.block(b);
                }
            }
            StmtKind::Select(xs) => {
                for x in xs {
                    self.expr(&mut x.event);
                    self.block(&mut x.action);
                }
            }
            StmtKind::On(h) => self.handler(h),
            StmtKind::Emit { name, args, .. } => {
                self.expr_path_rewrite(name);
                self.args(args);
            }
            StmtKind::Yield(e)
            | StmtKind::Release(e)
            | StmtKind::Expr(e)
            | StmtKind::Fail { msg: e, .. }
            | StmtKind::Wait { duration: e, .. } => self.expr(e),
            StmtKind::Return(e) => {
                if let Some(e) = e {
                    self.expr(e);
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
            StmtKind::Log { args, .. } | StmtKind::LogF { args, .. } => self.args(args),
            StmtKind::After { duration, body, .. } => {
                self.expr(duration);
                self.block(body);
            }
            StmtKind::WaitUntil {
                conditions,
                timeout,
                ..
            } => {
                for e in conditions {
                    self.expr(e);
                }
                if let Some(t) = timeout {
                    self.expr(&mut t.cycles);
                    if let Some(e) = &mut t.message {
                        self.expr(e);
                    }
                }
            }
            StmtKind::Break { .. }
            | StmtKind::Continue { .. }
            | StmtKind::JoinAll { .. }
            | StmtKind::Apply(_) => {}
        }
    }
    fn expr_path_rewrite(&mut self, path: &mut Path) {
        if path.segments.is_empty() {
            return;
        }
        let mut e = Expr::new(ExprKind::Ident(path.segments[0].clone()), path.span);
        for n in &path.segments[1..] {
            e = Expr::new(
                ExprKind::Field {
                    target: e,
                    name: n.clone(),
                },
                path.span,
            );
        }
        self.expr(&mut e);
        if let Some(p) = Self::expr_path(&e) {
            path.segments = p;
        }
    }
    fn members_scope(&mut self, id: &str) {
        self.scope();
        if let Some(ms) = self.registry.members.get(id) {
            for name in ms {
                let ty = self
                    .registry
                    .member_types
                    .get(&(id.to_owned(), name.clone()))
                    .cloned();
                self.scopes.last_mut().unwrap().insert(name.clone(), ty);
            }
            self.scopes
                .last_mut()
                .unwrap()
                .insert("self".into(), Some(id.into()));
        }
    }
    fn component_items(&mut self, items: &mut [ComponentItem]) {
        // Extension members share their declaring component's lexical scope,
        // including members declared after the method that uses them.
        for item in items.iter() {
            match item {
                ComponentItem::Field(f) => {
                    let ty = self.named_type(Some(&f.ty));
                    self.scopes
                        .last_mut()
                        .unwrap()
                        .insert(f.name.name.clone(), ty);
                }
                ComponentItem::Hookable(m) => {
                    let ty = self.named_type(m.return_ty.as_ref());
                    self.scopes
                        .last_mut()
                        .unwrap()
                        .insert(m.name.name.clone(), ty);
                }
                _ => {}
            }
        }
        for item in items {
            match item {
                ComponentItem::Field(f) => {
                    self.ty(&mut f.ty);
                    if let Some(t) = &mut f.bound_to {
                        self.ty(t);
                    }
                    if let Some(e) = &mut f.default {
                        self.expr(e);
                    }
                    for p in &mut f.probes {
                        self.ty(&mut p.ty);
                    }
                }
                ComponentItem::Hookable(m) => {
                    self.scope();
                    self.params(&mut m.params);
                    if let Some(t) = &mut m.return_ty {
                        self.ty(t);
                    }
                    self.block(&mut m.body);
                    self.pop();
                }
                ComponentItem::OnHandler(h) => self.handler(h),
                ComponentItem::TargetTlmThread(t) => {
                    self.scope();
                    self.params(&mut t.params);
                    self.block(&mut t.body);
                    self.pop();
                }
                ComponentItem::Connect(c) => {
                    for e in &mut c.edges {
                        self.expr(&mut e.from);
                        self.expr(&mut e.to);
                    }
                }
                ComponentItem::Lifecycle(_, b) => self.block(b),
                ComponentItem::Watchdog(w) => {
                    if let Some(e) = &mut w.period {
                        self.expr(e);
                    }
                    if let Some(e) = &mut w.max_idle {
                        self.expr(e);
                    }
                    self.block(&mut w.body);
                }
                ComponentItem::Apply(_) => {}
            }
        }
    }
    fn test_items(&mut self, items: &mut [TestItem]) {
        for item in items {
            match item {
                TestItem::Let(l) => self.let_stmt(l),
                TestItem::Stmt(s) => self.stmt(s),
                TestItem::Scope(s) => {
                    for b in [&mut s.setup, &mut s.run, &mut s.check, &mut s.teardown]
                        .into_iter()
                        .flatten()
                    {
                        self.block(b);
                    }
                }
                TestItem::Clock(c) => self.expr(&mut c.period),
                TestItem::Phase(_, b) => self.block(b),
                TestItem::Apply(_) | TestItem::Use(_) => {}
            }
        }
    }
    fn txn(&mut self, items: &mut [TxnBodyItem]) {
        for i in items {
            match i {
                TxnBodyItem::Field(f) => {
                    self.ty(&mut f.ty);
                    if let Some(e) = &mut f.default {
                        self.expr(e);
                    }
                    for a in &mut f.attrs {
                        for arg in &mut a.args {
                            match arg {
                                AttrArg::Expr(e) => self.expr(e),
                                AttrArg::Dist(xs) => {
                                    for x in xs {
                                        self.expr(&mut x.value);
                                        self.expr(&mut x.weight);
                                    }
                                }
                                AttrArg::WithinScope(_) => {}
                            }
                        }
                    }
                }
                TxnBodyItem::Keep(k) => self.expr(&mut k.expr),
                TxnBodyItem::When(w) => {
                    self.expr(&mut w.discriminant);
                    self.txn(&mut w.items);
                }
            }
        }
    }
    fn items(&mut self, items: &mut Vec<Item>, flattened: &mut Vec<Item>) {
        let mut kept = Vec::new();
        for mut item in std::mem::take(items) {
            match &mut item {
                Item::Package(p) => {
                    let old_imports = self.imports.clone();
                    for i in &p.items {
                        if let Item::Use(u) = i {
                            self.import(u);
                        }
                    }
                    let old = self.package.clone();
                    self.package = if old.is_empty() {
                        p.name.name.clone()
                    } else {
                        format!("{old}.{}", p.name.name)
                    };
                    self.items(&mut p.items, flattened);
                    self.package = old;
                    self.imports = old_imports;
                }
                Item::Agent(c) | Item::Env(c) | Item::Scoreboard(c) | Item::Sequencer(c) => {
                    let id = self.declaration_id(&c.name.name);
                    self.members_scope(&id);
                    self.scope();
                    self.params(&mut c.params);
                    if let Some(t) = &mut c.bound_to {
                        self.ty(t);
                    }
                    self.component_items(&mut c.items);
                    self.pop();
                    self.pop();
                    if !self.package.is_empty() {
                        c.name.name = id;
                        flattened.push(item);
                        continue;
                    }
                }
                Item::Transactor(c) => {
                    let id = self.declaration_id(&c.name.name);
                    self.members_scope(&id);
                    self.scope();
                    self.params(&mut c.params);
                    if let Some(t) = &mut c.bound_to {
                        self.ty(t);
                    }
                    self.component_items(&mut c.items);
                    if let Some(xs) = &mut c.when_active {
                        self.component_items(xs);
                    }
                    self.pop();
                    self.pop();
                    if !self.package.is_empty() {
                        c.name.name = id;
                        flattened.push(item);
                        continue;
                    }
                }
                Item::Extend(e) => {
                    let text = e
                        .target
                        .segments
                        .iter()
                        .map(|i| i.name.as_str())
                        .collect::<Vec<_>>()
                        .join(".");
                    let old_imports = self.imports.clone();
                    if let Some(imports) = self.registry.test_imports.get(&text) {
                        for u in imports {
                            self.import(u);
                        }
                    }
                    let id = self.resolve(&text);
                    if let Some(id) = &id {
                        self.path(&mut e.target);
                        self.members_scope(id);
                    } else {
                        self.scope();
                    }
                    if let Some(bindings) = self.registry.test_bindings.get(&text) {
                        self.scopes
                            .last_mut()
                            .unwrap()
                            .extend(bindings.iter().cloned().map(|name| (name, None)));
                    }
                    if let Some(types) = self.registry.test_types.get(&text) {
                        self.scopes.last_mut().unwrap().extend(types.clone());
                    }
                    match &mut e.body {
                        ExtendBody::Component(xs) => self.component_items(xs),
                        ExtendBody::Test(xs) => self.test_items(xs),
                        ExtendBody::TxnLike(xs) => self.txn(xs),
                    }
                    self.imports = old_imports;
                    self.pop();
                }
                Item::Test(t) => {
                    if let Some(tb) = &mut t.for_testbench {
                        if let Some(id) = self.resolve(&tb.name) {
                            tb.name = id;
                        }
                    }
                    let id = t
                        .for_testbench
                        .as_ref()
                        .map(|t| t.name.clone())
                        .unwrap_or_default();
                    self.members_scope(&id);
                    self.scope();
                    if let Some(bindings) = self.registry.test_bindings.get(&t.name.name) {
                        self.scopes
                            .last_mut()
                            .unwrap()
                            .extend(bindings.iter().cloned().map(|name| (name, None)));
                    }
                    let old_imports = self.imports.clone();
                    if let Some(imports) = self.registry.test_imports.get(&t.name.name) {
                        for u in imports {
                            self.import(u);
                        }
                    }
                    self.params(&mut t.params);
                    self.test_items(&mut t.items);
                    self.imports = old_imports;
                    self.pop();
                    self.pop();
                }
                Item::Function(f) => {
                    self.scope();
                    self.params(&mut f.params);
                    if let Some(t) = &mut f.return_ty {
                        self.ty(t);
                    }
                    self.block(&mut f.body);
                    self.pop();
                }
                Item::ExternFn(f) => {
                    self.scope();
                    self.params(&mut f.params);
                    if let Some(t) = &mut f.return_ty {
                        self.ty(t);
                    }
                    self.pop();
                }
                Item::Tseq(f) => {
                    self.scope();
                    self.params(&mut f.params);
                    if let Some(t) = &mut f.return_ty {
                        self.ty(t);
                    }
                    self.block(&mut f.body);
                    self.pop();
                }
                Item::Const(c) => {
                    if let Some(t) = &mut c.ty {
                        self.ty(t);
                    }
                    self.expr(&mut c.value);
                }
                Item::Struct(s) => {
                    for f in &mut s.fields {
                        self.ty(&mut f.ty);
                        if let Some(e) = &mut f.default {
                            self.expr(e);
                        }
                    }
                    self.txn(&mut s.body);
                }
                Item::Transaction(t) => {
                    self.scope();
                    self.params(&mut t.params);
                    self.txn(&mut t.body);
                    self.pop();
                }
                Item::Relation(r) => {
                    self.scope();
                    self.params(&mut r.params);
                    match &mut r.body {
                        RelationBody::Block(es) => {
                            for e in es {
                                self.expr(e);
                            }
                        }
                        RelationBody::Alias(e) => self.expr(e),
                    }
                    self.pop();
                }
                Item::Property(p) => {
                    self.scope();
                    self.params(&mut p.params);
                    self.expr(&mut p.body);
                    self.pop();
                }
                Item::Pseq(p) => {
                    self.scope();
                    self.params(&mut p.params);
                    self.expr(&mut p.body);
                    self.pop();
                }
                Item::CoverSequence(c) => self.expr(&mut c.pattern),
                Item::Covergroup(c) => {
                    self.scope();
                    if let Some(t) = &mut c.trigger {
                        match t {
                            CoverTrigger::Clock(e) => self.expr(e),
                            CoverTrigger::Hook { call, .. } => {
                                if let ExprKind::Call { callee, args } = call.kind.as_mut() {
                                    self.expr(callee);
                                    for arg in args {
                                        match arg {
                                            CallArg::Expr(e)
                                                if matches!(&*e.kind, ExprKind::Ident(_)) =>
                                            {
                                                if let ExprKind::Ident(name) = &*e.kind {
                                                    self.bind(&name.name);
                                                }
                                            }
                                            CallArg::Expr(e) | CallArg::Named { value: e, .. } => {
                                                self.expr(e)
                                            }
                                        }
                                    }
                                } else {
                                    self.expr(call);
                                    self.implicit_hook_bindings(call);
                                }
                            }
                        }
                    }
                    for i in &mut c.items {
                        if let CoverItem::Point(p) = i {
                            self.expr(&mut p.target);
                            for b in &mut p.bins {
                                self.expr(&mut b.spec);
                            }
                        }
                    }
                    self.pop();
                }
                _ => {}
            }
            kept.push(item);
        }
        *items = kept;
    }
}
fn plain_extension_fields(items: &[TxnBodyItem]) -> bool {
    items.iter().all(|item| {
        matches!(item, TxnBodyItem::Field(f) if !f.non_random && f.attrs.is_empty())
    })
}

fn needs_component_normalization(items: &[Item], in_package: bool) -> bool {
    items.iter().any(|i| match i {
        Item::Package(p) => needs_component_normalization(&p.items, true),
        Item::Extend(ExtendDecl { body: ExtendBody::TxnLike(items), .. }) =>
            plain_extension_fields(items),
        _ => in_package && component_name(i).is_some(),
    })
}
/// Plain fields are parsed using the shared transaction field grammar.
/// Classify their resolved component targets before indexing any members.
fn classify_field_extensions(rw: &mut Rewrite<'_>, items: &mut [Item]) {
    let imports = rw.imports.clone();
    for item in items.iter() {
        if let Item::Use(u) = item {
            rw.import(u);
        }
    }
    for item in items {
        match item {
            Item::Package(p) => {
                let old = rw.package.clone();
                rw.package = if old.is_empty() {
                    p.name.name.clone()
                } else {
                    format!("{old}.{}", p.name.name)
                };
                classify_field_extensions(rw, &mut p.items);
                rw.package = old;
            }
            Item::Extend(ExtendDecl { target, body, .. }) => {
                let ExtendBody::TxnLike(items) = body else {
                    continue;
                };
                if !plain_extension_fields(items) || rw.resolve(&apply_path(target)).is_none() {
                    continue;
                }
                let fields = std::mem::take(items).into_iter().map(|item| {
                    let TxnBodyItem::Field(f) = item else {
                        unreachable!("field-only extension");
                    };
                    ComponentItem::Field(ComponentField {
                        visibility: MemberVisibility::Public,
                        is_readonly: false,
                        name: f.name,
                        direction: None,
                        ty: f.ty,
                        is_ref: false,
                        is_const: false,
                        bound_to: None,
                        default: f.default,
                        probes: Vec::new(),
                        bind_remap: Vec::new(),
                        span: f.span,
                        doc: f.doc,
                    })
                }).collect();
                *body = ExtendBody::Component(fields);
            }
            _ => {}
        }
    }
    rw.imports = imports;
}

fn signatures(
    rw: &mut Rewrite<'_>,
    items: &[Item],
    types: &mut HashMap<(String, String), String>,
    hooks: &mut HashMap<(String, String), Vec<Param>>,
) {
    let imports = rw.imports.clone();
    for item in items {
        if let Item::Use(u) = item {
            rw.import(u);
        }
    }
    for item in items {
        if let Item::Package(p) = item {
            let old = rw.package.clone();
            rw.package = if old.is_empty() {
                p.name.name.clone()
            } else {
                format!("{old}.{}", p.name.name)
            };
            signatures(rw, &p.items, types, hooks);
            rw.package = old;
            continue;
        }
        let (owner, groups): (Option<String>, Vec<&[ComponentItem]>) = match item {
            Item::Agent(c) | Item::Env(c) | Item::Scoreboard(c) | Item::Sequencer(c) => {
                (Some(rw.declaration_id(&c.name.name)), vec![&c.items])
            }
            Item::Transactor(c) => (
                Some(rw.declaration_id(&c.name.name)),
                std::iter::once(c.items.as_slice())
                    .chain(c.when_active.iter().map(Vec::as_slice))
                    .collect(),
            ),
            Item::Extend(e) => {
                let target = e
                    .target
                    .segments
                    .iter()
                    .map(|i| i.name.as_str())
                    .collect::<Vec<_>>()
                    .join(".");
                (
                    rw.resolve(&target),
                    match &e.body {
                        ExtendBody::Component(xs) => vec![xs],
                        _ => vec![],
                    },
                )
            }
            _ => (None, vec![]),
        };
        let Some(owner) = owner else {
            continue;
        };
        for member in groups.into_iter().flatten() {
            match member {
                ComponentItem::Field(f) => {
                    if let Some(ty) = rw.named_type(Some(&f.ty)) {
                        types.insert((owner.clone(), f.name.name.clone()), ty);
                    }
                }
                ComponentItem::Hookable(m) => {
                    if let Some(ty) = rw.named_type(m.return_ty.as_ref()) {
                        types.insert((owner.clone(), m.name.name.clone()), ty);
                    }
                    let mut params = m.params.clone();
                    for p in &mut params {
                        if let Some(ty) = &mut p.ty {
                            rw.ty(ty);
                        }
                    }
                    hooks.insert((owner.clone(), m.name.name.clone()), params);
                }
                _ => {}
            }
        }
    }
    rw.imports = imports;
}

/// Resolve package component identities across all input files before any
/// checker or backend sees them. Calling this again on the result is a no-op.
pub fn normalize(files: &mut [SourceFile]) -> Result<(), NamespaceError> {
    if !files
        .iter()
        .any(|f| needs_component_normalization(&f.items, false))
    {
        return Ok(());
    }
    let mut registry = Registry::default();
    for f in files.iter() {
        for (i, item) in f.items.iter().enumerate() {
            registry.collect(std::slice::from_ref(item), "", f.item_source(i))?;
        }
    }
    for f in files.iter_mut().filter(|f| !f.items.is_empty()) {
        let mut rw = Rewrite {
            registry: &registry,
            package: String::new(),
            scopes: vec![HashMap::new()],
            imports: HashMap::new(),
            source: f.item_source(0),
            error: None,
        };
        classify_field_extensions(&mut rw, &mut f.items);
    }
    let mut member_types = HashMap::new();
    let mut hook_params = HashMap::new();
    for f in files.iter().filter(|f| !f.items.is_empty()) {
        let mut rw = Rewrite {
            registry: &registry,
            package: String::new(),
            scopes: vec![HashMap::new()],
            imports: HashMap::new(),
            source: f.item_source(0),
            error: None,
        };
        signatures(&mut rw, &f.items, &mut member_types, &mut hook_params);
    }
    registry.member_types = member_types;
    registry.hook_params = hook_params;
    // Direct associated extensions contribute to the component's lexical
    // member scope across files. Test extensions likewise see base bindings.
    let mut extra_members: HashMap<String, Vec<String>> = HashMap::new();
    let mut test_bindings: HashMap<String, Vec<String>> = HashMap::new();
    let mut test_imports: HashMap<String, Vec<UseDecl>> = HashMap::new();
    let mut test_types: HashMap<String, HashMap<String, Option<String>>> = HashMap::new();
    for f in files.iter().filter(|f| !f.items.is_empty()) {
        let mut rw = Rewrite {
            registry: &registry,
            package: String::new(),
            scopes: vec![HashMap::new()],
            imports: HashMap::new(),
            source: f.item_source(0),
            error: None,
        };
        for item in &f.items {
            if let Item::Use(u) = item {
                rw.import(u);
            }
        }
        for item in &f.items {
            match item {
                Item::Test(t) => {
                    test_imports.entry(t.name.name.clone()).or_default().extend(
                        t.items.iter().filter_map(|item| match item {
                            TestItem::Use(u) => Some(u.clone()),
                            _ => None,
                        }),
                    );
                    let local_imports = rw.imports.clone();
                    for item in &t.items {
                        if let TestItem::Use(u) = item {
                            rw.import(u);
                        }
                    }
                    for item in &t.items {
                        if let TestItem::Let(l) = item {
                            test_types
                                .entry(t.name.name.clone())
                                .or_default()
                                .insert(l.name.name.clone(), rw.named_type(l.ty.as_ref()));
                        }
                    }
                    rw.imports = local_imports;
                    let bindings = test_bindings.entry(t.name.name.clone()).or_default();
                    bindings.extend(t.params.iter().map(|p| p.name.name.clone()));
                    bindings.extend(t.items.iter().filter_map(|item| match item {
                        TestItem::Let(l) => Some(l.name.name.clone()),
                        _ => None,
                    }));
                    if let Some(tb) = &t.for_testbench {
                        if let Some(id) = rw.resolve(&tb.name) {
                            bindings
                                .extend(registry.members.get(&id).into_iter().flatten().cloned());
                        }
                    }
                }
                Item::Extend(e) => {
                    let target = e
                        .target
                        .segments
                        .iter()
                        .map(|i| i.name.as_str())
                        .collect::<Vec<_>>()
                        .join(".");
                    match &e.body {
                        ExtendBody::Component(items) => {
                            if let Some(id) = rw.resolve(&target) {
                                extra_members.entry(id).or_default().extend(
                                    items.iter().filter_map(|item| match item {
                                        ComponentItem::Field(f) => Some(f.name.name.clone()),
                                        ComponentItem::Hookable(m) => Some(m.name.name.clone()),
                                        _ => None,
                                    }),
                                );
                            }
                        }
                        ExtendBody::Test(items) => {
                            test_imports.entry(target.clone()).or_default().extend(
                                items.iter().filter_map(|item| match item {
                                    TestItem::Use(u) => Some(u.clone()),
                                    _ => None,
                                }),
                            );
                            test_bindings.entry(target).or_default().extend(
                                items.iter().filter_map(|item| match item {
                                    TestItem::Let(l) => Some(l.name.name.clone()),
                                    _ => None,
                                }),
                            );
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        }
    }
    registry.test_bindings = test_bindings;
    registry.test_imports = test_imports;
    registry.test_types = test_types;
    for (id, names) in extra_members {
        registry.members.entry(id).or_default().extend(names);
    }
    for f in files {
        let mut items = Vec::new();
        let mut sources = Vec::new();
        let mut imports = HashMap::new();
        for item in &f.items {
            if let Item::Use(u) = item {
                if let Some(last) = u.path.segments.last() {
                    imports.insert(
                        last.name.clone(),
                        u.path
                            .segments
                            .iter()
                            .map(|i| i.name.as_str())
                            .collect::<Vec<_>>()
                            .join("."),
                    );
                }
            }
        }
        for (item, source) in std::mem::take(&mut f.items)
            .into_iter()
            .zip(std::mem::take(&mut f.item_sources))
        {
            let mut group = vec![item];
            let mut flattened = Vec::new();
            let mut rw = Rewrite {
                registry: &registry,
                package: String::new(),
                scopes: vec![HashMap::new()],
                imports: imports.clone(),
                source,
                error: None,
            };
            rw.items(&mut group, &mut flattened);
            if let Some(error) = rw.error {
                return Err(error);
            }
            items.extend(group.iter().cloned());
            sources.extend(std::iter::repeat_n(source, group.len()));
            sources.extend(std::iter::repeat_n(source, flattened.len()));
            items.extend(flattened);
        }
        f.items = items;
        f.item_sources = sources;
    }
    Ok(())
}

/// Prepare a single merged file for backends. Direct extensions of package
/// components are associated implementations; package-contained extensions
/// remain aspects and are never folded into the global component.
pub fn fold_associated(file: &mut SourceFile) {
    let mut extensions = Vec::new();
    let mut kept = Vec::new();
    let mut sources = Vec::new();
    for (item, source) in std::mem::take(&mut file.items)
        .into_iter()
        .zip(std::mem::take(&mut file.item_sources))
    {
        match item {
            Item::Extend(e)
                if e.target.segments.len() == 1
                    && e.target.segments[0].name.starts_with(PREFIX) =>
            {
                let name = e.target.segments[0].name.clone();
                match e.body {
                    ExtendBody::Component(xs) if xs.iter().any(|m| matches!(m, ComponentItem::Apply(_))) => {
                        kept.push(Item::Extend(ExtendDecl { body: ExtendBody::Component(xs), ..e }));
                        sources.push(source);
                    }
                    ExtendBody::Component(xs) => extensions.push((name, xs)),
                    ExtendBody::Test(xs)
                        if xs.iter().all(|x| {
                            matches!(
                                x,
                                TestItem::Stmt(Stmt {
                                    kind: StmtKind::On(_),
                                    ..
                                })
                            )
                        }) =>
                    {
                        let xs = xs
                            .into_iter()
                            .map(|x| match x {
                                TestItem::Stmt(Stmt {
                                    kind: StmtKind::On(h),
                                    ..
                                }) => ComponentItem::OnHandler(h),
                                _ => unreachable!(),
                            })
                            .collect();
                        extensions.push((name, xs));
                    }
                    body => {
                        kept.push(Item::Extend(ExtendDecl { body, ..e }));
                        sources.push(source);
                    }
                }
            }
            item => {
                kept.push(item);
                sources.push(source);
            }
        }
    }
    for (name, xs) in extensions {
        for item in &mut kept {
            match item {
                Item::Agent(c) | Item::Env(c) | Item::Scoreboard(c) | Item::Sequencer(c)
                    if c.name.name == name =>
                {
                    c.items.extend(xs);
                    break;
                }
                Item::Transactor(c) if c.name.name == name => {
                    c.items.extend(xs);
                    break;
                }
                _ => {}
            }
        }
    }
    file.items = kept;
    file.item_sources = sources;
}

fn apply_path(path: &Path) -> String {
    path.segments
        .iter()
        .map(|segment| segment.name.as_str())
        .collect::<Vec<_>>()
        .join(".")
}

/// Validate local activation even for components with no generated instance.
/// Follow packages independently of which applies already populated a scope.
pub(crate) fn validate_component_apply<'a>(
    apply: &ApplyDecl,
    source: SourceId,
    packages: impl Fn(&str) -> Option<&'a [(Item, SourceId)]>,
    is_component: impl Fn(&str) -> bool,
) -> Result<(), NamespaceError> {
    let mut pending = vec![(apply_path(&apply.path), apply, source)];
    let mut seen = HashSet::new();
    while let Some((name, apply, source)) = pending.pop() {
        if !seen.insert(name.clone()) {
            continue;
        }
        let Some(items) = packages(&name) else {
            return Err(NamespaceError {
                source,
                span: apply.path.span,
                message: format!("unknown aspect package `{name}`"),
            });
        };
        for (item, item_source) in items {
            match item {
                Item::Apply(a) => pending.push((apply_path(&a.path), a, *item_source)),
                Item::Extend(e) => {
                    let component = e.target.segments.len() == 1
                        && is_component(&e.target.segments[0].name);
                    let body = match &e.body {
                        ExtendBody::Component(members) => {
                            if let Some(a) = members.iter().find_map(|member| match member {
                                ComponentItem::Apply(a) => Some(a),
                                _ => None,
                            }) {
                                return Err(NamespaceError {
                                    source: *item_source,
                                    span: a.span,
                                    message: "component-local apply inside an extension is not supported".into(),
                                });
                            }
                            true
                        }
                        ExtendBody::Test(items) => items.iter().all(|item| {
                            matches!(item, TestItem::Stmt(Stmt { kind: StmtKind::On(_), .. }))
                        }),
                        ExtendBody::TxnLike(_) => false,
                    };
                    if !component || !body {
                        return Err(NamespaceError {
                            source,
                            span: apply.span,
                            message: format!("component-local apply `{name}` must name a package of component extensions"),
                        });
                    }
                }
                _ => {}
            }
        }
    }
    Ok(())
}

/// Materialize a component graph for each distinct test activation set.
/// Run only after source-level privacy validation and associated folding.
pub fn specialize_component_aspects(
    file: &mut SourceFile,
    order_native_methods: bool,
) -> Result<(), NamespaceError> {
    specialize_component_aspects_with_roots(file, order_native_methods, false)
}

pub(crate) fn specialize_component_aspects_for_check(
    file: &mut SourceFile,
) -> Result<(), NamespaceError> {
    specialize_component_aspects_with_roots(file, false, true)
}

fn specialize_component_aspects_with_roots(
    file: &mut SourceFile,
    order_native_methods: bool,
    check_unused: bool,
) -> Result<(), NamespaceError> {
    type AspectPackages = HashMap<String, Vec<(Item, SourceId)>>;
    type SourcedExtension = (ExtendDecl, SourceId, String);
    for (i, item) in file.items.iter().enumerate() {
        if let Item::Extend(ExtendDecl { body: ExtendBody::Component(items), .. }) = item {
            if let Some(a) = items.iter().find_map(|m| match m { ComponentItem::Apply(a) => Some(a), _ => None }) {
                return Err(NamespaceError { source: file.item_source(i), span: a.span,
                    message: "component-local apply inside an extension is not supported".into() });
            }
        }
    }
    // Lower type-wide aspect hooks into the specialized receiver's methods.
    // Separate helpers give hook bodies their own lexical scope, so method
    // locals cannot shadow the hook's parameters or component members.
    fn install_type_hooks(
        owner: &str,
        items: &mut Vec<ComponentItem>,
        hooks: Vec<(OnHandler, SourceId, &str)>,
        source: SourceId,
        order_native_methods: bool,
        active: bool,
    ) -> Result<(), NamespaceError> {
        let mut by_method: HashMap<String, Vec<(HookSide, HookableMethod)>> = HashMap::new();
        let mut occurrences = HashMap::new();
        for (h, hook_source, package) in hooks {
            let parts = Rewrite::expr_path(&h.event).unwrap_or_default();
            let side = match h.hook {
                Some(side) if parts.len() == 2 && parts[0].name == owner => side,
                _ => {
                    return Err(NamespaceError {
                        source: hook_source,
                        span: h.span,
                        message:
                            "scoped type hook must name a hookable method on its own component type"
                                .into(),
                    });
                }
            };
            let method = &parts[1].name;
            let Some(m) = items.iter().find_map(|item| match item {
                ComponentItem::Hookable(m) if m.name.name == *method && m.is_hookable => Some(m),
                _ => None,
            }) else {
                return Err(NamespaceError {
                    source: hook_source,
                    span: h.span,
                    message: format!("scoped type hook names no hookable method `{method}`"),
                });
            };
            // Solver sites include the helper's name in their semantic
            // identity. Keep it stable when unrelated aspects are applied.
            let phase = match side {
                HookSide::Pre => "pre",
                HookSide::Post => "post",
            };
            let index = occurrences
                .entry((package, method.clone(), phase))
                .or_insert(0);
            let helper = HookableMethod {
                visibility: MemberVisibility::Private,
                name: Ident {
                    name: encode(&format!(
                        "$aspect-hook:{active}:{package}:{method}:{phase}:{index}"
                    )),
                    span: h.span,
                },
                params: m.params.clone(),
                return_ty: None,
                body: h.body,
                span: h.span,
                is_hookable: false,
                is_readonly: false,
            };
            *index += 1;
            by_method
                .entry(method.clone())
                .or_default()
                .push((side, helper));
        }
        let mut helpers = Vec::new();
        for item in items.iter_mut() {
            let ComponentItem::Hookable(m) = item else {
                continue;
            };
            let Some(hooks) = by_method.remove(&m.name.name) else {
                continue;
            };
            let span = m.span;
            let call = |name: &str, args: &[Ident]| {
                let callee = Expr::new(
                    ExprKind::Ident(Ident {
                        name: name.into(),
                        span,
                    }),
                    span,
                );
                let args = args
                    .iter()
                    .map(|a| CallArg::Expr(Expr::new(ExprKind::Ident(a.clone()), span)))
                    .collect();
                Stmt {
                    span,
                    kind: StmtKind::Expr(Expr::new(ExprKind::Call { callee, args }, span)),
                }
            };
            let args: Vec<_> = m.params.iter().map(|p| p.name.clone()).collect();
            let mut prefix = Vec::new();
            let mut suffix = Vec::new();
            for (side, helper) in hooks {
                let stmt = call(&helper.name.name, &args);
                if side == HookSide::Pre {
                    prefix.push(stmt);
                } else {
                    suffix.push(stmt);
                }
                helpers.push(ComponentItem::Hookable(helper));
            }
            let mut stmts = prefix;
            let mut sources = vec![source; stmts.len()];
            // Scope body locals separately from the hook arguments. Assignments
            // to parameters still reach the enclosing method scope, while
            // explicit returns continue to bypass post hooks.
            stmts.push(Stmt {
                span,
                kind: StmtKind::If(IfStmt {
                    cond: Expr::new(ExprKind::Bool(true), span),
                    then_block: m.body.clone(),
                    elsifs: vec![],
                    else_block: None,
                    span,
                }),
            });
            sources.push(source);
            sources.extend(vec![source; suffix.len()]);
            stmts.extend(suffix);
            m.body = Block::with_sources(stmts, sources, m.body.span);
        }
        items.extend(helpers);
        if !order_native_methods {
            return Ok(());
        }
        // Native component methods are emitted as lambdas in declaration
        // order. Sort the specialized methods so hooks can call existing
        // component methods and existing methods can call hooked methods.
        let mut methods: Vec<_> = items
            .iter()
            .filter_map(|item| match item {
                ComponentItem::Hookable(m) => Some(m.clone()),
                _ => None,
            })
            .collect();
        let names: HashSet<_> = methods.iter().map(|m| m.name.name.clone()).collect();
        let mut emitted = HashSet::new();
        let mut ordered = Vec::new();
        while !methods.is_empty() {
            let next = methods.iter().position(|m| {
                let mut calls = HashSet::new();
                crate::codegen::native::collect_called_method_names(&m.body, &mut calls, true);
                calls
                    .intersection(&names)
                    .all(|name| emitted.contains(name))
            });
            let Some(next) = next else {
                return Err(NamespaceError {
                    source,
                    span: methods[0].span,
                    message:
                        "scoped type hooks with cyclic component method calls are not supported"
                            .into(),
                });
            };
            let method = methods.remove(next);
            emitted.insert(method.name.name.clone());
            ordered.push(method);
        }
        let mut ordered = ordered.into_iter();
        for item in items.iter_mut() {
            if matches!(item, ComponentItem::Hookable(_)) {
                *item = ComponentItem::Hookable(ordered.next().unwrap());
            }
        }
        Ok(())
    }
    fn activate(
        name: String,
        packages: &AspectPackages,
        seen: &mut HashSet<String>,
        order: &mut Vec<String>,
        extensions: &mut Vec<SourcedExtension>,
    ) {
        if !seen.insert(name.clone()) {
            return;
        }
        order.push(name.clone());
        for (item, source) in packages.get(&name).into_iter().flatten() {
            match item {
                Item::Extend(e) => extensions.push((e.clone(), *source, name.clone())),
                Item::Apply(a) => activate(apply_path(&a.path), packages, seen, order, extensions),
                _ => {}
            }
        }
    }
    fn packages(items: &[Item], prefix: &str, source: SourceId, out: &mut AspectPackages) {
        for item in items {
            if let Item::Package(p) = item {
                let name = if prefix.is_empty() {
                    p.name.name.clone()
                } else {
                    format!("{prefix}.{}", p.name.name)
                };
                out.entry(name.clone())
                    .or_default()
                    .extend(p.items.iter().cloned().map(|item| (item, source)));
                packages(&p.items, &name, source, out);
            }
        }
    }
    let mut pkgs = HashMap::new();
    for (i, item) in file.items.iter().enumerate() {
        packages(std::slice::from_ref(item), "", file.item_source(i), &mut pkgs);
    }
    // File applies belong to the physical source of the test declaration.
    // SourceFile can be a merged compilation unit with several source IDs.
    let mut file_applies: HashMap<SourceId, Vec<ApplyDecl>> = HashMap::new();
    for (i, item) in file.items.iter().enumerate() {
        if let Item::Apply(a) = item {
            file_applies.entry(file.item_source(i)).or_default().push(a.clone());
        }
    }
    // Component applies are inherited by the component's owned subgraph.
    let mut component_applies: HashMap<String, Vec<(ApplyDecl, SourceId)>> = HashMap::new();
    for (i, item) in file.items.iter().enumerate() {
        if let Item::Transactor(c) = item {
            if let Some(a) = c.when_active.iter().flatten().find_map(|m| match m {
                ComponentItem::Apply(a) => Some(a), _ => None,
            }) {
                return Err(NamespaceError { source: file.item_source(i), span: a.span,
                    message: "component-local apply inside `when active` is not supported".into() });
            }
        }
        let (name, members): (&Ident, Vec<&ComponentItem>) = match item {
            Item::Agent(c) | Item::Env(c) | Item::Scoreboard(c) | Item::Sequencer(c) =>
                (&c.name, c.items.iter().collect()),
            Item::Transactor(c) => (&c.name, c.items.iter().chain(c.when_active.iter().flatten()).collect()),
            _ => continue,
        };
        let applies: Vec<_> = members.into_iter().filter_map(|m| match m {
            ComponentItem::Apply(a) => Some((a.clone(), file.item_source(i))),
            _ => None,
        }).collect();
        if !applies.is_empty() {
            component_applies.insert(name.name.clone(), applies);
        }
    }
    if file_applies.is_empty() && component_applies.is_empty() && !file.items.iter().any(|item| {
        matches!(item, Item::Test(test) if test.items.iter().any(|i| matches!(i, TestItem::Apply(_))))
    }) {
        return Ok(());
    }
    let originals = file
        .items
        .iter()
        .zip(&file.item_sources)
        .filter(|(i, _)| component_name(i).is_some())
        .map(|(i, s)| (i.clone(), *s))
        .collect::<Vec<_>>();
    // Associated extensions are unconditional and precede activated aspects.
    // Packaged associated extensions have already been folded by
    // `fold_associated`; collect the remaining top-level component extensions.
    let direct: Vec<SourcedExtension> = if component_applies.is_empty() { Vec::new() } else {
        file.items.iter().enumerate().filter_map(|(i, item)| match item {
            Item::Extend(e) if e.target.segments.len() == 1 && originals.iter().any(|(o, _)|
                component_name(o).unwrap().name == e.target.segments[0].name) =>
                Some((e.clone(), file.item_source(i), "$direct".into())),
            _ => None,
        }).collect()
    };
    let globals_scope: HashMap<String, Option<String>> = file
        .items
        .iter()
        .filter_map(|item| {
            let name = match item {
                Item::Const(c) => &c.name,
                Item::Function(f) => &f.name,
                Item::Tseq(f) => &f.name,
                Item::ExternFn(f) => &f.name,
                _ => return None,
            };
            Some((name.name.clone(), None))
        })
        .collect();
    // Discovery observes the same lexical type and static component paths
    // that the final rewrite handles, before those names become variant IDs.
    // This includes references in bodies and signatures, not just fields.
    let discovery = if component_applies.is_empty() {
        None
    } else {
        let mut registry = Registry {
            referenced: Some(std::cell::RefCell::new(HashSet::new())),
            ..Registry::default()
        };
        for (item, source) in &originals {
            registry.collect(std::slice::from_ref(item), "", *source)?;
        }
        Some(registry)
    };
    fn referenced_components(
        registry: &Registry,
        item: &Item,
        source: SourceId,
        globals_scope: &HashMap<String, Option<String>>,
    ) -> Vec<String> {
        let mut rw = Rewrite {
            registry,
            package: String::new(),
            scopes: vec![globals_scope.clone()],
            imports: HashMap::new(),
            source,
            error: None,
        };
        rw.items(&mut vec![item.clone()], &mut Vec::new());
        let mut referenced: Vec<_> = registry.referenced.as_ref().unwrap().take().into_iter().collect();
        referenced.sort();
        referenced
    }
    let original_by_name: HashMap<_, _> = originals.iter()
        .map(|(item, source)| (component_name(item).unwrap().name.as_str(), (item, *source)))
        .collect();
    for item in &file.items {
        let Some(owner) = component_name(item) else {
            continue;
        };
        for (apply, source) in component_applies.get(&owner.name).into_iter().flatten() {
            validate_component_apply(
                apply,
                *source,
                |name| pkgs.get(name).map(Vec::as_slice),
                |name| original_by_name.contains_key(name),
            )?;
        }
    }

    let mut variant_context_ids = HashMap::new();
    let mut materialized_variants = HashSet::new();
    let privacy_source = (!component_applies.is_empty()).then(|| file.clone());
    let mut variants: HashMap<Vec<String>, Registry> = HashMap::new();
    let mut additions = Vec::new();
    let mut generate_local_variants = |
        discovery: &Registry,
        key: &[String],
        roots: Vec<String>,
        variants: &mut HashMap<Vec<String>, Registry>,
        additions: &mut Vec<(Item, SourceId)>,
    | -> Result<(), NamespaceError> {
        // Memoize (component, inherited context) pairs. A local apply
        // only extends its owner's context along outgoing references.
        // Combining every component with every discovered context would
        // generate all permutations of unrelated sibling applies.
        variants.entry(key.to_vec()).or_default();
        let mut pending: std::collections::VecDeque<_> = roots.into_iter()
            .map(|name| (key.to_vec(), name)).collect();
        let mut generated = Vec::new();
        let mut checked_privacy = HashSet::new();
        while let Some((context, old)) = pending.pop_front() {
            if variants.entry(context.clone()).or_default().names.contains_key(&old) {
                continue;
            }
            let (original, src) = original_by_name[old.as_str()];
            let mut cloned = original.clone();
            let mut seen = HashSet::new();
            let mut effective = Vec::new();
            let mut xs = Vec::new();
            for package in &context {
                activate(package.clone(), &pkgs, &mut seen, &mut effective, &mut xs);
            }
            for (a, _) in component_applies.get(&old).into_iter().flatten() {
                activate(apply_path(&a.path), &pkgs, &mut seen, &mut effective, &mut xs);
            }
            let index = variant_context_ids.len();
            let index = *variant_context_ids.entry(effective.clone()).or_insert(index);
            let id = encode(&format!("$aspect:{index}:{old}"));
            variants.get_mut(&context).unwrap().names.insert(old.clone(), id.clone());
            variants.entry(effective.clone()).or_default().names.insert(old.clone(), id.clone());
            if !materialized_variants.insert(id.clone()) {
                continue;
            }
            if checked_privacy.insert(effective.clone()) {
                let all: Vec<_> = direct.iter().chain(&xs).cloned().collect();
                if let Some(error) = crate::component_privacy::check_aspect_extensions(privacy_source.as_ref().unwrap(), &all) {
                    return Err(NamespaceError { source: error.source, span: error.span, message: error.message });
                }
            }
            let mut members = Vec::new();
            let mut hooks = Vec::new();
            for (ext, ext_source, package) in direct.iter().chain(&xs) {
                if ext.target.segments.len() != 1 || ext.target.segments[0].name != old { continue; }
                if let ExtendBody::Component(xs) = &ext.body {
                    if let Some(a) = xs.iter().find_map(|m| match m {
                        ComponentItem::Apply(a) => Some(a), _ => None,
                    }) {
                        return Err(NamespaceError { source: *ext_source, span: a.span,
                            message: "component-local apply inside an extension is not supported".into() });
                    }
                }
                let mut add = |member: &ComponentItem| match member {
                    ComponentItem::OnHandler(h) if h.hook.is_some() =>
                        hooks.push((h.clone(), *ext_source, package.as_str())),
                    _ => members.push(member.clone()),
                };
                match &ext.body {
                    ExtendBody::Component(xs) => for member in xs { add(member); },
                    ExtendBody::Test(xs) => for item in xs {
                        if let TestItem::Stmt(Stmt { kind: StmtKind::On(h), .. }) = item {
                            add(&ComponentItem::OnHandler(h.clone()));
                        } else {
                            return Err(NamespaceError { source: src, span: component_name(original).unwrap().span,
                                message: format!("component aspect for `{old}` contains an unsupported member") });
                        }
                    },
                    ExtendBody::TxnLike(_) => {}
                }
            }
            let (items, active) = match &mut cloned {
                Item::Agent(c) | Item::Env(c) | Item::Scoreboard(c) | Item::Sequencer(c) =>
                    (&mut c.items, None),
                Item::Transactor(c) => (&mut c.items, c.when_active.as_mut()),
                _ => unreachable!(),
            };
            items.extend(members);
            if !hooks.is_empty() {
                if let Some(active) = active {
                    let (active_hooks, regular_hooks): (Vec<_>, Vec<_>) = hooks.into_iter().partition(|(hook, _, _)| {
                        let parts = Rewrite::expr_path(&hook.event).unwrap_or_default();
                        parts.len() == 2 && active.iter().any(|item|
                            matches!(item, ComponentItem::Hookable(m) if m.is_hookable && m.name.name == parts[1].name))
                    });
                    if !active_hooks.is_empty() {
                        install_type_hooks(&old, active, active_hooks, src, order_native_methods, true)?;
                    }
                    hooks = regular_hooks;
                }
                if !hooks.is_empty() {
                    install_type_hooks(&old, items, hooks, src, order_native_methods, false)?;
                }
            }
            if order_native_methods {
                install_type_hooks(&old, items, Vec::new(), src, true, false)?;
            }
            let reg = variants.get_mut(&context).unwrap();
            let names = reg.members.entry(id.clone()).or_default();
            names.extend(items.iter().filter_map(|m| match m {
                ComponentItem::Field(f) => Some(f.name.name.clone()),
                ComponentItem::Hookable(f) => Some(f.name.name.clone()),
                _ => None,
            }));
            if let Item::Transactor(t) = &cloned {
                names.extend(t.when_active.iter().flatten().filter_map(|m| match m {
                    ComponentItem::Field(f) => Some(f.name.name.clone()),
                    ComponentItem::Hookable(f) => Some(f.name.name.clone()),
                    _ => None,
                }));
            }
            // The discovery registry uses canonical declaration names.
            let deps = referenced_components(discovery, &cloned, src, &globals_scope);
            for dependency in deps {
                if dependency != old {
                    pending.push_back((effective.clone(), dependency));
                }
            }
            let name = match &mut cloned {
                Item::Agent(c) | Item::Env(c) | Item::Scoreboard(c) | Item::Sequencer(c) => &mut c.name,
                Item::Transactor(c) => &mut c.name,
                _ => unreachable!(),
            };
            name.name = id.clone();
            generated.push((cloned, src, effective, old, id));
        }
        // Resolve signatures with the owner's inherited context. A self
        // reference must retain the actual receiver variant.
        let mut types = HashMap::new();
        let mut hooks = HashMap::new();
        for (item, source, effective, old, id) in &generated {
            let mut reg = variants[effective].clone();
            reg.names.insert(old.clone(), id.clone());
            let mut rw = Rewrite { registry: &reg, package: String::new(),
                scopes: vec![globals_scope.clone()], imports: HashMap::new(), source: *source, error: None };
            signatures(&mut rw, std::slice::from_ref(item), &mut types, &mut hooks);
        }
        let members: HashMap<_, _> = variants.values()
            .flat_map(|reg| reg.members.iter().map(|(id, members)| (id.clone(), members.clone())))
            .collect();
        for reg in variants.values_mut() {
            reg.members.extend(members.clone());
            reg.member_types.extend(types.clone());
            reg.hook_params.extend(hooks.clone());
        }
        for (cloned, src, effective, old, id) in &mut generated {
            let mut reg = variants[effective].clone();
            reg.names.insert(old.clone(), id.clone());
            let mut rw = Rewrite { registry: &reg, package: String::new(),
                scopes: vec![globals_scope.clone()], imports: HashMap::new(), source: *src, error: None };
            rw.members_scope(id);
            match cloned {
                Item::Agent(c) | Item::Env(c) | Item::Scoreboard(c) | Item::Sequencer(c) => {
                    rw.params(&mut c.params);
                    if let Some(t) = &mut c.bound_to { rw.ty(t); }
                    rw.component_items(&mut c.items);
                }
                Item::Transactor(c) => {
                    rw.params(&mut c.params);
                    if let Some(t) = &mut c.bound_to { rw.ty(t); }
                    rw.component_items(&mut c.items);
                    if let Some(xs) = &mut c.when_active { rw.component_items(xs); }
                }
                _ => unreachable!(),
            }
            if let Some(e) = rw.error { return Err(e); }
        }
        additions.extend(generated.into_iter().map(|(i, s, ..)| (i, s)));
        Ok(())
    };
    if let Some(discovery) = &discovery {
        // Standalone declarations are emitted independently of any test.
        // Their component types start with an empty inherited activation
        // set, even if a caller has its own file or test applies.
        let mut roots = std::collections::BTreeSet::new();
        let mut declarations = Vec::new();
        for (i, item) in file.items.iter().enumerate() {
            if matches!(item, Item::Function(_) | Item::ExternFn(_) | Item::Tseq(_)
                | Item::Const(_) | Item::Struct(_) | Item::Transaction(_))
            {
                let dependencies = referenced_components(
                    discovery, item, file.item_source(i), &globals_scope,
                );
                if !dependencies.is_empty() {
                    declarations.push(i);
                    roots.extend(dependencies);
                }
            }
        }
        if !declarations.is_empty() {
            generate_local_variants(
                discovery, &[], roots.into_iter().collect(), &mut variants, &mut additions,
            )?;
            let registry = variants.get(&[][..]).unwrap();
            for i in declarations {
                let mut rw = Rewrite {
                    registry,
                    package: String::new(),
                    scopes: vec![globals_scope.clone()],
                    imports: HashMap::new(),
                    source: file.item_source(i),
                    error: None,
                };
                let mut items = vec![file.items[i].clone()];
                rw.items(&mut items, &mut Vec::new());
                if let Some(error) = rw.error {
                    return Err(error);
                }
                file.items[i] = items.pop().unwrap();
            }
        }
    }
    for (item, source) in file.items.iter_mut().zip(&file.item_sources) {
        let Item::Test(test) = item else {
            continue;
        };
        let mut seen = HashSet::new();
        let mut extensions = Vec::new();
        let mut key = Vec::new();
        let inherited = file_applies.get(source).into_iter().flatten().map(|a| (a, *source));
        let local = test.items.iter().enumerate().filter_map(|(j, item)| match item {
            TestItem::Apply(a) => Some((a, test.item_source(j))),
            _ => None,
        });
        for (a, apply_source) in inherited.chain(local) {
            let first = extensions.len();
            activate(apply_path(&a.path), &pkgs, &mut seen, &mut key, &mut extensions);
            for (e, _, _) in &extensions[first..] {
                if e.target.segments.len() != 1
                    || !originals.iter().any(|(i, _)| {
                        component_name(i).is_some_and(|n| n.name == e.target.segments[0].name)
                    })
                {
                    continue;
                }
                let unsupported = match &e.body {
                    ExtendBody::Component(xs) => xs.iter().any(|m| matches!(m, ComponentItem::Apply(_))),
                    ExtendBody::Test(xs) => xs.iter().any(|x| {
                        !matches!(
                            x,
                            TestItem::Stmt(Stmt {
                                kind: StmtKind::On(_),
                                ..
                            })
                        )
                    }),
                    _ => false,
                };
                if unsupported {
                    return Err(NamespaceError {
                        source: apply_source,
                        span: a.span,
                        message: format!(
                            "component aspect `{}` contains an unsupported member",
                            apply_path(&a.path)
                        ),
                    });
                }
            }
        }
        // Packages without component extensions retain the existing lowering
        // behavior for other kinds of aspects.
        let extensions: Vec<_> = extensions
            .into_iter()
            .filter(|(e, _, _)| {
                e.target.segments.len() == 1
                    && originals.iter().any(|(i, _)| {
                        component_name(i).is_some_and(|n| n.name == e.target.segments[0].name)
                    })
            })
            .collect();
        if extensions.is_empty() && component_applies.is_empty() {
            continue;
        }
        let index = variants.len();
        if let Some(discovery) = &discovery {
            let roots = referenced_components(
                discovery, &Item::Test(test.clone()), *source, &globals_scope,
            );
            generate_local_variants(discovery, &key, roots, &mut variants, &mut additions)?;
        } else if !variants.contains_key(&key) {
            let mut registry = Registry::default();
            for (original, _) in &originals {
                let name = component_name(original).unwrap().name.clone();
                // The reserved package prefix cannot be written in source.
                // A colon cannot occur in a qualified source component path.
                let variant = encode(&format!("$aspect:{index}:{name}"));
                registry.names.insert(name, variant);
            }
            let mut generated = Vec::new();
            for (original, src) in &originals {
                let mut cloned = original.clone();
                let old = component_name(&cloned).unwrap().name.clone();
                let mut members = Vec::new();
                let mut hooks = Vec::new();
                for (ext, ext_source, declaring_package) in &extensions {
                    if ext.target.segments[0].name != old {
                        continue;
                    }
                    let mut add = |member: &ComponentItem| match member {
                        ComponentItem::OnHandler(h) if h.hook.is_some() => {
                            hooks.push((h.clone(), *ext_source, declaring_package.as_str()));
                        }
                        _ => members.push(member.clone()),
                    };
                    match &ext.body {
                        ExtendBody::Component(xs) => {
                            for member in xs { add(member); }
                        }
                        ExtendBody::Test(xs) => {
                            for item in xs {
                                if let TestItem::Stmt(Stmt { kind: StmtKind::On(h), .. }) = item {
                                    add(&ComponentItem::OnHandler(h.clone()));
                                }
                            }
                        }
                        ExtendBody::TxnLike(_) => {}
                    }
                }
                let (name, items, active) = match &mut cloned {
                    Item::Agent(c) | Item::Env(c) | Item::Scoreboard(c) | Item::Sequencer(c) => {
                        (&mut c.name, &mut c.items, None)
                    }
                    Item::Transactor(c) => (&mut c.name, &mut c.items, c.when_active.as_mut()),
                    _ => unreachable!(),
                };
                name.name = registry.names[&old].clone();
                items.extend(members);
                if !hooks.is_empty() {
                    if let Some(active) = active {
                        let (active_hooks, regular_hooks): (Vec<_>, Vec<_>) =
                            hooks.into_iter().partition(|(hook, _, _)| {
                                let parts = Rewrite::expr_path(&hook.event).unwrap_or_default();
                                parts.len() == 2
                                    && active.iter().any(|item| {
                                        matches!(item, ComponentItem::Hookable(m)
                                            if m.is_hookable && m.name.name == parts[1].name)
                                    })
                            });
                        if !active_hooks.is_empty() {
                            install_type_hooks(
                                &old, active, active_hooks, *src, order_native_methods, true,
                            )?;
                        }
                        hooks = regular_hooks;
                    }
                    if !hooks.is_empty() {
                        install_type_hooks(
                            &old, items, hooks, *src, order_native_methods, false,
                        )?;
                    }
                }
                registry.members.insert(
                    name.name.clone(),
                    items
                        .iter()
                        .filter_map(|m| match m {
                            ComponentItem::Field(f) => Some(f.name.name.clone()),
                            ComponentItem::Hookable(f) => Some(f.name.name.clone()),
                            _ => None,
                        })
                        .collect(),
                );
                if let Item::Transactor(t) = &cloned {
                    registry
                        .members
                        .entry(t.name.name.clone())
                        .or_default()
                        .extend(t.when_active.iter().flatten().filter_map(|m| match m {
                            ComponentItem::Field(f) => Some(f.name.name.clone()),
                            ComponentItem::Hookable(f) => Some(f.name.name.clone()),
                            _ => None,
                        }));
                }
                generated.push((cloned, *src));
            }
            // Register all variant signatures before rewriting any bodies so
            // implicit handler payloads resolve regardless of declaration order.
            let mut member_types = HashMap::new();
            let mut hook_params = HashMap::new();
            for (item, source) in &generated {
                let mut rw = Rewrite {
                    registry: &registry,
                    package: String::new(),
                    scopes: vec![globals_scope.clone()],
                    imports: HashMap::new(),
                    source: *source,
                    error: None,
                };
                signatures(
                    &mut rw,
                    std::slice::from_ref(item),
                    &mut member_types,
                    &mut hook_params,
                );
            }
            registry.member_types = member_types;
            registry.hook_params = hook_params;
            for (cloned, src) in &mut generated {
                let mut rw = Rewrite {
                    registry: &registry,
                    package: String::new(),
                    scopes: vec![globals_scope.clone()],
                    imports: HashMap::new(),
                    source: *src,
                    error: None,
                };
                // Resolve body names against the fully indexed variant owner.
                rw.members_scope(&component_name(cloned).unwrap().name);
                match cloned {
                    Item::Agent(c) | Item::Env(c) | Item::Scoreboard(c) | Item::Sequencer(c) => {
                        rw.params(&mut c.params);
                        if let Some(t) = &mut c.bound_to {
                            rw.ty(t);
                        }
                        rw.component_items(&mut c.items);
                    }
                    Item::Transactor(c) => {
                        rw.params(&mut c.params);
                        if let Some(t) = &mut c.bound_to {
                            rw.ty(t);
                        }
                        rw.component_items(&mut c.items);
                        if let Some(xs) = &mut c.when_active {
                            rw.component_items(xs);
                        }
                    }
                    _ => unreachable!(),
                }
                if let Some(e) = rw.error {
                    return Err(e);
                }
            }
            additions.extend(generated);
            variants.insert(key.clone(), registry);
        }
        let registry = &variants[&key];
        let mut rw = Rewrite {
            registry,
            package: String::new(),
            scopes: vec![globals_scope.clone()],
            imports: HashMap::new(),
            source: *source,
            error: None,
        };
        if let Some(tb) = &mut test.for_testbench {
            if let Some(id) = registry.names.get(&tb.name) {
                tb.name = id.clone();
            }
            rw.members_scope(&tb.name);
            rw.scopes
                .last_mut()
                .unwrap()
                .insert("_tb".into(), Some(tb.name.clone()));
        }
        rw.scope();
        rw.params(&mut test.params);
        rw.test_items(&mut test.items);
        if let Some(e) = rw.error {
            return Err(e);
        }
        let mut keep_items = Vec::new();
        let mut keep_sources = Vec::new();
        for (t, src) in std::mem::take(&mut test.items)
            .into_iter()
            .zip(std::mem::take(&mut test.item_sources))
        {
            let consumed = if let TestItem::Apply(a) = &t {
                let mut visited = HashSet::new();
                let mut xs = Vec::new();
                activate(apply_path(&a.path), &pkgs, &mut visited, &mut Vec::new(), &mut xs);
                !xs.is_empty()
                    && xs.iter().all(|(e, _, _)| {
                        e.target.segments.len() == 1
                            && originals.iter().any(|(i, _)| {
                                component_name(i)
                                    .is_some_and(|n| n.name == e.target.segments[0].name)
                            })
                    })
            } else {
                false
            };
            if !consumed {
                keep_items.push(t);
                keep_sources.push(src);
            }
        }
        test.items = keep_items;
        test.item_sources = keep_sources;
    }
    if let (true, Some(discovery)) = (check_unused, &discovery) {
        // Check source declarations without instances in an empty inherited
        // scope. Components reached by tests already have variants in their
        // actual activation scopes, and backends only emit reachable variants.
        let instantiated: HashSet<_> = variants.values()
            .flat_map(|registry| registry.names.keys().map(String::as_str))
            .collect();
        let roots = originals.iter()
            .map(|(item, _)| &component_name(item).unwrap().name)
            .filter(|name| !instantiated.contains(name.as_str()))
            .cloned()
            .collect();
        generate_local_variants(discovery, &[], roots, &mut variants, &mut additions)?;
    }
    let mut kept = Vec::new();
    let mut sources = Vec::new();
    for (item, source) in std::mem::take(&mut file.items).into_iter().zip(std::mem::take(&mut file.item_sources)) {
        let consumed = if let Item::Apply(a) = &item {
            let mut xs = Vec::new();
            activate(apply_path(&a.path), &pkgs, &mut HashSet::new(), &mut Vec::new(), &mut xs);
            !xs.is_empty() && xs.iter().all(|(e, _, _)| {
                e.target.segments.len() == 1 && originals.iter().any(|(i, _)| {
                    component_name(i).is_some_and(|n| n.name == e.target.segments[0].name)
                })
            })
        } else { false };
        if !consumed {
            kept.push(item);
            sources.push(source);
        }
    }
    file.items = kept;
    file.item_sources = sources;
    for (item, source) in additions {
        file.items.push(item);
        file.item_sources.push(source);
    }
    if !component_applies.is_empty() {
        // Reachable component references now point at variants. The
        // original declarations can refer to locally added members and must
        // not also be emitted as unactivated components.
        let original_names: HashSet<_> = originals.iter()
            .map(|(item, _)| component_name(item).unwrap().name.clone()).collect();
        let mut kept = Vec::new();
        let mut sources = Vec::new();
        for (item, source) in std::mem::take(&mut file.items).into_iter().zip(std::mem::take(&mut file.item_sources)) {
            if component_name(&item).is_some_and(|name| original_names.contains(&name.name)) {
                continue;
            }
            if let Item::Extend(e) = &item {
                if e.target.segments.len() == 1 && original_names.contains(&e.target.segments[0].name) {
                    continue;
                }
            }
            let mut item = item;
            match &mut item {
                Item::Agent(c) | Item::Env(c) | Item::Scoreboard(c) | Item::Sequencer(c) =>
                    c.items.retain(|m| !matches!(m, ComponentItem::Apply(_))),
                Item::Transactor(c) => {
                    c.items.retain(|m| !matches!(m, ComponentItem::Apply(_)));
                    if let Some(xs) = &mut c.when_active { xs.retain(|m| !matches!(m, ComponentItem::Apply(_))); }
                }
                _ => {}
            }
            kept.push(item);
            sources.push(source);
        }
        file.items = kept;
        file.item_sources = sources;
    }
    // The source-level privacy pass cannot see locally introduced members.
    // Check the specialized graph using the same owner and visibility rules.
    if !component_applies.is_empty() {
        if let Some(error) = crate::semantic::check_variant_types(file) {
            return Err(NamespaceError { source: error.site.source_id, span: error.site.span, message: error.message });
        }
        if let Some(error) = crate::component_privacy::diagnostics_normalized(std::slice::from_ref(file)).into_iter().next() {
            return Err(NamespaceError { source: error.source, span: error.span, message: error.message });
        }
    }
    Ok(())
}
