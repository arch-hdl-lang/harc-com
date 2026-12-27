//! Type-scoped access checks for component members. Run before desugaring.
use crate::{ast::*, lexer::Span};
use std::{borrow::Cow, collections::HashMap};

#[derive(Debug, Clone)]
pub struct PrivacyError {
    pub source: SourceId,
    pub span: Span,
    pub message: String,
}
impl PrivacyError {
    pub fn render(&self, files: &[SourceFile]) -> String {
        let source = files.iter().find_map(|f| f.source_for_id(self.source));
        let location = source
            .map(|s| {
                let bytes = &s.text.as_bytes()[..self.span.start_usize().min(s.text.len())];
                let line = 1 + bytes.iter().filter(|&&b| b == b'\n').count();
                let col = bytes
                    .iter()
                    .rposition(|&b| b == b'\n')
                    .map_or(bytes.len() + 1, |p| bytes.len() - p);
                format!("{}:{line}:{col}", s.name)
            })
            .unwrap_or_else(|| "<unknown source>".into());
        format!("{location}: {}", self.message)
    }
}

const EVENT_TYPE: &str = "<event>";
const DYNAMIC_LIST_TYPE: &str = "<dynamic-list>";

fn named(ty: Option<&TypeExpr>) -> Option<String> {
    match ty? {
        TypeExpr::Named { name, generics, .. }
            if generics.len() == 1
                && name
                    .segments
                    .last()
                    .is_some_and(|item| matches!(item.name.as_str(), "list" | "List")) =>
        {
            Some(DYNAMIC_LIST_TYPE.to_owned())
        }
        TypeExpr::Named { name, .. } => name.segments.last().map(|i| i.name.clone()),
        TypeExpr::Builtin {
            name: BuiltinTy::Vec,
            args,
            ..
        } => args.iter().find_map(|a| {
            if let TypeArg::Type(t) = a {
                named(Some(t)).map(|n| format!("[]{n}"))
            } else {
                None
            }
        }),
        TypeExpr::Builtin { name: BuiltinTy::Event, .. } => Some(EVENT_TYPE.to_owned()),
        TypeExpr::Builtin { name: BuiltinTy::Queue, args, .. } => Some(
            args.iter()
                .find_map(|arg| match arg {
                    TypeArg::Type(ty) => named(Some(ty)),
                    TypeArg::Expr(expr) => match &*expr.kind {
                        ExprKind::Ident(name) => Some(name.name.clone()),
                        _ => None,
                    },
                    _ => None,
                })
                .map_or_else(|| "queue".to_owned(), |element| format!("queue<{element}>")),
        ),
        _ => None,
    }
}
#[derive(Clone)]
struct Member {
    private: bool,
    field_readonly: bool,
    ty: Option<String>,
    params: Vec<Param>,
    method: bool,
    readonly: bool,
    is_ref: bool,
    is_const_ref: bool,
    is_queue: bool,
}
#[derive(Clone, Default)]
struct Model {
    members: HashMap<String, HashMap<String, Member>>,
    functions: HashMap<String, Option<String>>,
    tests: HashMap<String, Option<String>>,
    test_lets: HashMap<String, Vec<LetStmt>>,
    test_applies: HashMap<String, Vec<ApplyDecl>>,
    records: HashMap<String, HashMap<String, Option<String>>>,
    value_types: std::collections::HashSet<String>,
    has_private: bool,
    has_readonly_fields: bool,
    has_const_refs: bool,
    has_readonly_methods: bool,
    templates: HashMap<String, (Vec<Param>, Expr, SourceId)>,
    packages: HashMap<String, Vec<(Item, SourceId)>>,
    components: HashMap<String, (Item, SourceId)>,
    extensions: Vec<(ExtendDecl, SourceId)>,
}
impl Model {
    fn add(&mut self, owner: &str, items: &[ComponentItem]) {
        let members = self.members.entry(owner.into()).or_default();
        for item in items {
            let (name, member) = match item {
                ComponentItem::Field(f) => (
                    &f.name.name,
                    Member {
                        private: f.visibility == MemberVisibility::Private,
                        field_readonly: f.is_readonly,
                        ty: named(Some(&f.ty)),
                        params: vec![],
                        method: false,
                        readonly: false,
                        is_ref: f.is_ref,
                        is_const_ref: f.is_ref && f.is_const,
                        is_queue: matches!(&f.ty, TypeExpr::Builtin { name: BuiltinTy::Queue, .. }),
                    },
                ),
                ComponentItem::Hookable(m) => (
                    &m.name.name,
                    Member {
                        private: m.visibility == MemberVisibility::Private,
                        field_readonly: false,
                        ty: named(m.return_ty.as_ref()),
                        params: m.params.clone(),
                        method: true,
                        readonly: m.is_readonly,
                        is_ref: false,
                        is_const_ref: false,
                        is_queue: false,
                    },
                ),
                _ => continue,
            };
            self.has_private |= member.private;
            self.has_readonly_fields |= member.field_readonly;
            self.has_const_refs |= member.is_const_ref;
            self.has_readonly_methods |= member.readonly;
            // A duplicate declaration must never make a private member public.
            match members.entry(name.clone()) {
                std::collections::hash_map::Entry::Occupied(mut entry) => {
                    if !entry.get().private {
                        entry.insert(member);
                    }
                }
                std::collections::hash_map::Entry::Vacant(entry) => {
                    entry.insert(member);
                }
            }
        }
    }
    fn build(files: &[SourceFile]) -> Self {
        fn index_packages(items: &[Item], prefix: &str, source: SourceId, out: &mut HashMap<String, Vec<(Item, SourceId)>>) {
            for item in items {
                if let Item::Package(p) = item {
                    let name = if prefix.is_empty() { p.name.name.clone() } else { format!("{prefix}.{}", p.name.name) };
                    out.entry(name.clone()).or_default().extend(p.items.iter().cloned().map(|i| (i, source)));
                    index_packages(&p.items, &name, source, out);
                }
            }
        }
        let mut m = Self::default();
        for file in files {
            for (item_index, item) in file.items.iter().enumerate() {
                index_packages(std::slice::from_ref(item), "", file.item_source(item_index), &mut m.packages);
                if matches!(
                    item,
                    Item::Agent(_)
                        | Item::Env(_)
                        | Item::Scoreboard(_)
                        | Item::Sequencer(_)
                        | Item::Transactor(_)
                ) {
                    m.components.insert(
                        item.as_construct().name().name.clone(),
                        (item.clone(), file.item_source(item_index)),
                    );
                }
                match item {
                    Item::Package(_) => {}
                    Item::Property(p) => {
                        m.templates.insert(
                            p.name.name.clone(),
                            (
                                p.params.clone(),
                                p.body.clone(),
                                file.item_source(item_index),
                            ),
                        );
                    }
                    Item::Pseq(p) => {
                        m.templates.insert(
                            p.name.name.clone(),
                            (
                                p.params.clone(),
                                p.body.clone(),
                                file.item_source(item_index),
                            ),
                        );
                    }
                    Item::CoverSequence(c) => {
                        m.templates.insert(
                            c.name.name.clone(),
                            (vec![], c.pattern.clone(), file.item_source(item_index)),
                        );
                    }
                    Item::Agent(c) | Item::Env(c) | Item::Scoreboard(c) | Item::Sequencer(c) => {
                        m.add(&c.name.name, &c.items)
                    }
                    Item::Transactor(c) => {
                        m.add(&c.name.name, &c.items);
                        if let Some(items) = &c.when_active {
                            m.add(&c.name.name, items);
                        }
                    }
                    Item::Struct(r) => {
                        m.records.insert(
                            r.name.name.clone(),
                            r.fields
                                .iter()
                                .map(|f| (f.name.name.clone(), named(Some(&f.ty))))
                                .collect(),
                        );
                    }
                    Item::Enum(e) => { m.value_types.insert(e.name.name.clone()); }
                    Item::Transaction(r) => {
                        fn fields(
                            items: &[TxnBodyItem],
                            out: &mut HashMap<String, Option<String>>,
                        ) {
                            for item in items {
                                match item {
                                    TxnBodyItem::Field(f) => {
                                        out.insert(f.name.name.clone(), named(Some(&f.ty)));
                                    }
                                    TxnBodyItem::When(w) => fields(&w.items, out),
                                    TxnBodyItem::Keep(_) => {}
                                }
                            }
                        }
                        let mut out = HashMap::new();
                        fields(&r.body, &mut out);
                        m.records.insert(r.name.name.clone(), out);
                    }
                    Item::Function(f) => {
                        m.functions
                            .insert(f.name.name.clone(), named(f.return_ty.as_ref()));
                    }
                    Item::ExternFn(f) => {
                        m.functions
                            .insert(f.name.name.clone(), named(f.return_ty.as_ref()));
                    }
                    Item::Test(t) => {
                        m.test_applies.insert(
                            t.name.name.clone(),
                            t.items
                                .iter()
                                .filter_map(|item| match item {
                                    TestItem::Apply(a) => Some(a.clone()),
                                    _ => None,
                                })
                                .collect(),
                        );
                        m.tests.insert(
                            t.name.name.clone(),
                            t.for_testbench.as_ref().map(|i| i.name.clone()),
                        );
                        m.test_lets.insert(
                            t.name.name.clone(),
                            t.items
                                .iter()
                                .filter_map(|i| {
                                    if let TestItem::Let(l) = i {
                                        Some(l.clone())
                                    } else {
                                        None
                                    }
                                })
                                .collect(),
                        );
                    }
                    _ => {}
                }
            }
        }
        for file in files {
            for (i, item) in file.items.iter().enumerate() {
                if let Item::Extend(e) = item {
                    m.extensions.push((e.clone(), file.item_source(i)));
                    if let ExtendBody::Test(items) = &e.body {
                        if let Some(name) = e.target.segments.last() {
                            if let Some(applies) = m.test_applies.get_mut(&name.name) {
                                applies.extend(items.iter().filter_map(|item| match item {
                                    TestItem::Apply(a) => Some(a.clone()),
                                    _ => None,
                                }));
                            }
                            if let Some(lets) = m.test_lets.get_mut(&name.name) {
                                lets.extend(items.iter().filter_map(|item| match item {
                                    TestItem::Let(l) => Some(l.clone()),
                                    _ => None,
                                }));
                            }
                        }
                    }
                    if let ExtendBody::Component(items) = &e.body {
                        if e.target.segments.len() == 1 {
                            m.add(&e.target.segments[0].name, items);
                        }
                    }
                }
            }
        }
        m
    }
    fn activate(&mut self, apply: &ApplyDecl, seen: &mut std::collections::HashSet<String>) {
        let name = apply
            .path
            .segments
            .iter()
            .map(|s| s.name.as_str())
            .collect::<Vec<_>>()
            .join(".");
        if !seen.insert(name.clone()) {
            return;
        }
        let Some(items) = self.packages.get(&name).cloned() else {
            return;
        };
        for (item, source) in items {
            match item {
                Item::Extend(e) => {
                    if e.target.segments.len() == 1 {
                        if let ExtendBody::Component(items) = &e.body {
                            self.add(&e.target.segments[0].name, items);
                        }
                        self.extensions.push((e, source));
                    }
                }
                Item::Apply(a) => self.activate(&a, seen),
                _ => {}
            }
        }
    }
    fn member(&self, owner: &str, name: &str) -> Option<&Member> {
        self.members.get(owner)?.get(name)
    }
}
struct Walk<'a> {
    model: &'a Model,
    // Only component implementations and their extensions have private access.
    owner: Option<String>,
    // A bound test resolves bare testbench members without acquiring access.
    implicit: Option<String>,
    receiver_readonly: bool,
    scopes: Vec<HashMap<String, Option<String>>>,
    source: SourceId,
    literal_span: Option<Span>,
    errors: &'a mut Vec<PrivacyError>,
    expanding: Vec<String>,
}
impl Walk<'_> {
    fn local(&self, name: &str) -> Option<&Option<String>> {
        self.scopes.iter().rev().find_map(|s| s.get(name))
    }
    fn receiver(&self) -> Option<&str> {
        self.owner.as_deref().or(self.implicit.as_deref())
    }
    fn ident_member(&self, name: &str) -> Option<(&str, &Member)> {
        if self.local(name).is_some() {
            return None;
        }
        let owner = self.receiver()?;
        let member = self.model.member(owner, name)?;
        Some((owner, member))
    }
    fn ty(&self, e: &Expr) -> Option<String> {
        match &*e.kind {
            ExprKind::Ident(i) => {
                if let Some(t) = self.local(&i.name) {
                    return t.clone();
                }
                if i.name == "self" {
                    return self.receiver().map(str::to_owned);
                }
                // Bound tests may explicitly spell the receiver introduced by
                // testbench lowering. It resolves the type, not access rights;
                // a real local of the same name already won above.
                if i.name == "_tb" {
                    return self.implicit.clone();
                }
                if let Some((_, m)) = self.ident_member(&i.name) {
                    return if m.method { None } else { m.ty.clone() };
                }
                self.model
                    .members
                    .contains_key(&i.name)
                    .then(|| i.name.clone())
            }
            ExprKind::ImplicitSelf => self.receiver().map(str::to_owned),
            ExprKind::Field { target, name } => {
                let t = self.ty(target)?;
                if let Some(m) = self.model.member(&t, &name.name) {
                    if m.method {
                        None
                    } else {
                        m.ty.clone()
                    }
                } else {
                    self.model.records.get(&t)?.get(&name.name)?.clone()
                }
            }
            ExprKind::Call { callee, args } => match &*callee.kind {
                ExprKind::Ident(i) if self.local(&i.name).is_none() => {
                    if let Some((_, m)) = self.ident_member(&i.name) {
                        if m.method {
                            return m.ty.clone();
                        }
                    }
                    if let Some(t) = self.model.functions.get(&i.name) {
                        return t.clone();
                    }
                    if i.name == "copy" {
                        if let [CallArg::Expr(arg)] = args.as_slice() {
                            return self.ty(arg);
                        }
                    }
                    None
                }
                ExprKind::Field { target, name } => self
                    .ty(target)
                    .and_then(|t| self.model.member(&t, &name.name))
                    .filter(|m| m.method)
                    .and_then(|m| m.ty.clone()),
                _ => None,
            },
            ExprKind::Paren(x) | ExprKind::Ref(x) => self.ty(x),
            ExprKind::Index { target, .. } => {
                let ty = self.ty(target)?;
                ty.strip_prefix("[]")
                    .map(str::to_owned)
                    .or_else(|| ty.strip_prefix("queue<")?.strip_suffix('>').map(str::to_owned))
            }
            ExprKind::StructLit { ty, .. } => named(Some(ty)),
            ExprKind::Ternary {
                then_branch,
                else_branch,
                ..
            } => {
                let a = self.ty(then_branch)?;
                (self.ty(else_branch).as_ref() == Some(&a)).then_some(a)
            }
            _ => None,
        }
    }
    /// Whether evaluating this path crosses a const-ref binding. The
    /// qualification is transitive through owned subcomponents and handles.
    fn const_view(&self, e: &Expr) -> bool {
        match &*e.kind {
            ExprKind::Ident(i) => {
                if self.local(&i.name).is_some() { return false; }
                if matches!(i.name.as_str(), "self" | "_tb") {
                    return self.receiver_readonly;
                }
                if self.receiver_readonly && matches!(i.name.as_str(), "dut" | "bus") {
                    return true;
                }
                self.ident_member(&i.name).is_some_and(|(owner, m)| {
                    m.is_const_ref || (m.field_readonly && !self.can_write_owner(owner)) || self.receiver_readonly
                })
            }
            ExprKind::ImplicitSelf => self.receiver_readonly,
            ExprKind::Field { target, name } => {
                let direct = self.ty(target).and_then(|ty| {
                    self.model.member(&ty, &name.name).map(|m| {
                        m.is_const_ref || m.field_readonly && !self.can_write_owner(&ty)
                    })
                }).unwrap_or(false);
                direct || self.receiver_readonly && self.is_self_path(target) || self.const_view(target)
            }
            ExprKind::Index { target, .. } | ExprKind::BitSlice { target, .. } => {
                self.const_view(target)
            }
            ExprKind::Ternary { then_branch, else_branch, .. } => {
                self.const_view(then_branch) || self.const_view(else_branch)
            }
            ExprKind::Paren(x) | ExprKind::Ref(x) => self.const_view(x),
            _ => false,
        }
    }
    fn has_readonly_field_path(&self, e: &Expr) -> bool {
        match &*e.kind {
            ExprKind::Ident(i) => self.ident_member(&i.name).is_some_and(|(owner, member)| {
                member.field_readonly && !self.can_write_owner(owner)
            }),
            ExprKind::Field { target, name } => {
                self.has_readonly_field_path(target)
                    || self.ty(target).is_some_and(|ty| {
                        !self.can_write_owner(&ty)
                            && self.model.member(&ty, &name.name)
                                .is_some_and(|member| member.field_readonly)
                    })
            }
            ExprKind::Index { target, .. } | ExprKind::BitSlice { target, .. } => {
                self.has_readonly_field_path(target)
            }
            ExprKind::Ternary { then_branch, else_branch, .. } => {
                self.has_readonly_field_path(then_branch) || self.has_readonly_field_path(else_branch)
            }
            ExprKind::Paren(inner) | ExprKind::Ref(inner) => self.has_readonly_field_path(inner),
            _ => false,
        }
    }
    fn is_self_path(&self, e: &Expr) -> bool {
        match &*e.kind {
            ExprKind::Ident(i) if self.local(&i.name).is_none() => {
                i.name == "self" || i.name == "_tb" || self.ident_member(&i.name).is_some()
            }
            ExprKind::ImplicitSelf => true,
            ExprKind::Field { target, .. } | ExprKind::Index { target, .. } => self.is_self_path(target),
            ExprKind::Paren(inner) => self.is_self_path(inner),
            _ => false,
        }
    }
    fn can_write_owner(&self, owner: &str) -> bool {
        self.owner.as_deref().is_some_and(|requester| {
            requester == owner
                || crate::component_namespace::source_component_name(requester)
                    == crate::component_namespace::source_component_name(owner)
        })
    }
    fn copies_const_component(&self, e: &Expr) -> bool {
        match &*e.kind {
            ExprKind::Call { callee, args }
                if matches!(&*callee.kind, ExprKind::Ident(id) if id.name == "copy") =>
            {
                args.iter().any(|arg| match arg {
                    CallArg::Expr(value) | CallArg::Named { value, .. } => {
                        (self.const_view(value)
                            && self.ty(value).is_some_and(|ty| self.is_component_type(&ty)))
                            || self.copies_const_component(value)
                    }
                })
            }
            ExprKind::Paren(inner) => self.copies_const_component(inner),
            _ => false,
        }
    }
    fn is_component_type(&self, ty: &str) -> bool {
        self.model.components.contains_key(ty) || self.model.members.contains_key(ty)
    }
    fn has_mutable_capability(&self, ty: &str) -> bool {
        fn record_has_handle(model: &Model, ty: &str, seen: &mut std::collections::HashSet<String>) -> bool {
            if ty == EVENT_TYPE || model.components.contains_key(ty) || model.members.contains_key(ty) {
                return true;
            }
            if let Some(element) = ty.strip_prefix("[]") { return record_has_handle(model, element, seen); }
            if let Some(element) = ty.strip_prefix("queue<").and_then(|ty| ty.strip_suffix('>')) {
                return record_has_handle(model, element, seen);
            }
            // Supported dynamic lists contain scalars or records by value.
            if ty == "queue" || ty == DYNAMIC_LIST_TYPE || model.value_types.contains(ty) { return false; }
            if !seen.insert(ty.to_owned()) { return false; }
            if let Some(fields) = model.records.get(ty) {
                return fields.values().flatten().any(|field_ty| record_has_handle(model, field_ty, seen));
            }
            !matches!(ty, "bool" | "string" | "int" | "uint" | "sint" | "time" | "float" | "real")
        }
        record_has_handle(&self.model, ty, &mut std::collections::HashSet::new())
    }
    fn ref_slot(&self, e: &Expr) -> Option<(bool, bool)> {
        let ExprKind::Field { target, name } = &*e.kind else {
            return None;
        };
        let member = self.ty(target).and_then(|ty| self.model.member(&ty, &name.name))?;
        member.is_ref.then_some((member.is_const_ref, self.const_view(target)))
    }
    fn readonly_builtin_query(&self, target: &Expr, name: &str) -> bool {
        let size_query = matches!(name, "size" | "empty" | "len");
        if !size_query && name != "front" {
            return false;
        }
        if size_query
            && self
                .ty(target)
                .is_some_and(|ty| ty.starts_with("[]") || ty == DYNAMIC_LIST_TYPE)
        {
            return true;
        }
        if self
            .ty(target)
            .and_then(|ty| self.model.member(&ty, name))
            .is_some_and(|member| member.method)
        {
            return false;
        }
        let member = match &*target.kind {
            ExprKind::Field { target, name } => {
                self.ty(target).and_then(|ty| self.model.member(&ty, &name.name))
            }
            ExprKind::Ident(id) => self.ident_member(&id.name).map(|(_, m)| m),
            _ => None,
        };
        member.is_some_and(|m| m.is_queue)
    }
    fn const_error(&mut self, span: Span, action: &str) {
        let qualifier = if self.receiver_readonly {
            "a readonly receiver"
        } else {
            "a `const ref` or readonly field"
        };
        self.errors.push(PrivacyError {
            source: self.source,
            span,
            message: format!("cannot {action} through {qualifier}; use a read-only expression"),
        });
    }
    fn check_const_call(&mut self, callee: &Expr) {
        match &*callee.kind {
            ExprKind::Field { target, name } if self.const_view(target) => {
                let allowed = self.readonly_builtin_query(target, &name.name)
                    || self.ty(target).and_then(|ty| self.model.member(&ty, &name.name)).is_some_and(|m| m.method && m.readonly);
                if !allowed { self.const_error(name.span, "call a method or emit an event"); }
            }
            ExprKind::Ident(name) if self.receiver_readonly && self.ident_member(&name.name).is_some_and(|(_, m)| m.method) => {
                if !self.ident_member(&name.name).is_some_and(|(_, m)| m.readonly) {
                    self.const_error(name.span, "call a method or emit an event");
                }
            }
            _ => {}
        }
    }
    fn template(&mut self, name: &str, args: &[CallArg]) {
        if self.expanding.iter().any(|n| n == name) {
            return;
        }
        let Some((params, body, source)) = self.model.templates.get(name).cloned() else {
            return;
        };
        let bindings = params
            .iter()
            .enumerate()
            .map(|(i, p)| {
                let arg = args
                    .iter()
                    .find_map(|arg| match arg {
                        CallArg::Named { name, value } if name.name == p.name.name => Some(value),
                        _ => None,
                    })
                    .or_else(|| match args.get(i) {
                        Some(CallArg::Expr(e)) => Some(e),
                        _ => None,
                    });
                (
                    p.name.name.clone(),
                    named(p.ty.as_ref()).or_else(|| arg.and_then(|e| self.ty(e))),
                )
            })
            .collect();
        let owner = self.owner.take();
        let implicit = self.implicit.clone();
        self.implicit = owner.clone().or(implicit.clone());
        let original_source = self.source;
        self.source = source;
        self.expanding.push(name.to_owned());
        self.bind_scope(bindings, body.span);
        self.expr(&body);
        self.scopes.pop();
        self.expanding.pop();
        self.source = original_source;
        self.owner = owner;
        self.implicit = implicit;
    }
    fn hash_count(&mut self, count: &HashCount) {
        match count {
            HashCount::Const(e) => self.expr(e),
            HashCount::Range { lo, hi } => {
                self.expr(lo);
                self.expr(hi);
            }
        }
    }
    fn path(&mut self, path: &Path) {
        if let Some((first, rest)) = path.segments.split_first() {
            let mut expr = Expr::new(ExprKind::Ident(first.clone()), first.span);
            for member in rest {
                expr = Expr::new(
                    ExprKind::Field {
                        target: expr,
                        name: member.clone(),
                    },
                    path.span,
                );
            }
            self.expr(&expr);
        }
    }
    fn access(&mut self, owner: &str, name: &str, span: Span) {
        if self.model.member(owner, name).is_some_and(|m| m.private)
            && !self.owner.as_deref().is_some_and(|requester| {
                requester == owner
                    || crate::component_namespace::source_component_name(requester)
                        == crate::component_namespace::source_component_name(owner)
            })
        {
            self.errors.push(PrivacyError {
                source: self.source,
                span: self.literal_span.unwrap_or(span),
                message: {
                    let owner = crate::component_namespace::display_name(owner);
                    format!("private component member `{owner}.{name}` is accessible only inside `{owner}`")
                },
            });
        }
    }
    fn expr(&mut self, e: &Expr) {
        match &*e.kind {
            ExprKind::Ident(i) => {
                if self.local(&i.name).is_none() && self.ident_member(&i.name).is_none() {
                    self.template(&i.name, &[]);
                }
                if let Some((owner, _)) = self.ident_member(&i.name) {
                    let owner = owner.to_owned();
                    self.access(&owner, &i.name, e.span);
                }
            }
            ExprKind::Field { target, name } => {
                self.expr(target);
                if let Some(t) = self.ty(target) {
                    self.access(&t, &name.name, name.span);
                }
            }
            ExprKind::Call { callee, args } => {
                self.check_const_call(callee);
                for arg in args {
                    let value = match arg {
                        CallArg::Expr(value) | CallArg::Named { value, .. } => value,
                    };
                    if self.const_view(value)
                        && self.ty(value).is_some_and(|ty| self.is_component_type(&ty) || self.has_mutable_capability(&ty))
                    {
                        self.const_error(value.span, "pass or copy a component value");
                    }
                }
                if let ExprKind::Ident(name) = &*callee.kind {
                    if self.local(&name.name).is_none()
                        && self.ident_member(&name.name).is_none()
                        && self.model.templates.contains_key(&name.name)
                    {
                        self.template(&name.name, args);
                    } else {
                        self.expr(callee);
                    }
                } else {
                    self.expr(callee);
                }
                for arg in args {
                    match arg {
                        CallArg::Expr(v) | CallArg::Named { value: v, .. } => self.expr(v),
                    }
                }
            }
            ExprKind::String(s) => {
                let mut rest = s.as_str();
                while let Some((_, tail)) = rest.split_once("${") {
                    let Some((capture, after)) = tail.split_once('}') else {
                        break;
                    };
                    let expression = capture.rsplit_once(':').map_or(capture, |(e, _)| e).trim();
                    if let Ok(x) = crate::parser::parse_expr_fragment_unanchored(expression) {
                        let old = self.literal_span.replace(e.span);
                        self.expr(&x);
                        self.literal_span = old;
                    }
                    rest = after;
                }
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
            ExprKind::Paren(x)
            | ExprKind::Ref(x)
            | ExprKind::Unary { expr: x, .. }
            | ExprKind::Cast { expr: x, .. }
            | ExprKind::NamedArg { value: x, .. } => self.expr(x),
            ExprKind::ForkCall { call } => self.expr(call),
            ExprKind::Binary { lhs, rhs, .. } | ExprKind::Membership {
                expr: lhs,
                set: rhs,
            } => {
                self.expr(lhs);
                self.expr(rhs);
            }
            ExprKind::Send { target, value } => {
                if self.const_view(target) {
                    self.const_error(target.span, "write");
                }
                self.expr(target);
                self.expr(value);
            }
            ExprKind::HashHash { expr, count } | ExprKind::SeqRepeat { expr, count } => {
                self.expr(expr);
                self.hash_count(count);
            }
            ExprKind::CoverArrow { lhs, rhs, count } => {
                self.expr(lhs);
                self.expr(rhs);
                if let Some(count) = count {
                    self.hash_count(count);
                }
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
                    self.expr(&f.value);
                }
            }
            ExprKind::Randomize {
                target, with_body, ..
            } => {
                if self.const_view(target) {
                    self.const_error(target.span, "randomize");
                }
                self.expr(target);
                for x in with_body {
                    self.expr(x);
                }
            }
            ExprKind::SoftConstraint(x) => {
                self.expr(&x.expr);
                if let Some(w) = &x.weight {
                    self.expr(w);
                }
            }
            ExprKind::DistLit(entries) => {
                for x in entries {
                    self.expr(&x.value);
                    self.expr(&x.weight);
                }
            }
            ExprKind::DistDirective { target, entries } => {
                self.expr(target);
                for x in entries {
                    self.expr(&x.value);
                    self.expr(&x.weight);
                }
            }
            ExprKind::ForEachConstraint { var, iter, body } => {
                self.expr(iter);
                self.bind_scope(HashMap::from([(var.name.clone(), None)]), var.span);
                for x in body {
                    self.expr(x);
                }
                self.scopes.pop();
            }
            ExprKind::RangeLit { lo, hi, .. } => {
                if let Some(x) = lo {
                    self.expr(x);
                }
                if let Some(x) = hi {
                    self.expr(x);
                }
            }
            ExprKind::Int(_)
            | ExprKind::Float(_)
            | ExprKind::Time(_)
            | ExprKind::Bool(_)
            | ExprKind::ImplicitSelf => {}
        }
    }
}
impl Walk<'_> {
    fn block(&mut self, b: &Block) {
        let source = self.source;
        self.scopes.push(HashMap::new());
        for (i, stmt) in b.stmts.iter().enumerate() {
            self.source = b.stmt_source(i);
            self.stmt(stmt);
        }
        self.scopes.pop();
        self.source = source;
    }
    fn check_binding(&mut self, name: &str, span: Span) {
        if name == "_tb"
            && self.implicit.as_ref().is_some_and(|receiver| {
                self.model
                    .tests
                    .values()
                    .any(|tb| tb.as_ref() == Some(receiver))
            })
        {
            self.errors.push(PrivacyError {
                source: self.source,
                span,
                message: "`_tb` is reserved for the bound testbench receiver; choose another binding name".into(),
            });
        }
    }
    fn bind_scope(&mut self, bindings: HashMap<String, Option<String>>, span: Span) {
        for name in bindings.keys() {
            self.check_binding(name, span);
        }
        self.scopes.push(bindings);
    }
    fn let_stmt(&mut self, l: &LetStmt) {
        self.check_binding(&l.name.name, l.name.span);
        if let Some(v) = &l.value {
            let dest_type = named(l.ty.as_ref()).or_else(|| self.ty(v));
            if l.bind && self.const_view(v) {
                self.const_error(v.span, "bind a mutable capability");
            } else if dest_type.as_ref().is_some_and(|ty| self.is_component_type(ty) || self.has_mutable_capability(ty))
                && dest_type == self.ty(v)
                && (self.const_view(v) || self.copies_const_component(v))
            {
                self.const_error(v.span, "copy a component value");
            }
            self.expr(v);
        }
        let ty = named(l.ty.as_ref()).or_else(|| l.value.as_ref().and_then(|v| self.ty(v)));
        self.scopes
            .last_mut()
            .unwrap()
            .insert(l.name.name.clone(), ty);
    }
    fn member_expr(&self, expr: &Expr) -> Option<&Member> {
        match &*expr.kind {
            ExprKind::Ident(i) => self.ident_member(&i.name).map(|(_, m)| m),
            ExprKind::Field { target, name } => self
                .ty(target)
                .and_then(|t| self.model.member(&t, &name.name)),
            ExprKind::Paren(inner) => self.member_expr(inner),
            _ => None,
        }
    }
    fn method_params(&self, callee: &Expr) -> Vec<Param> {
        self.member_expr(callee)
            .filter(|m| m.method)
            .map(|m| m.params.clone())
            .unwrap_or_default()
    }
    fn check_hook_target(&mut self, trigger: &Expr) {
        let target = match &*trigger.kind {
            ExprKind::Call { callee, .. } => callee,
            _ => trigger,
        };
        if self.const_view(target) {
            self.const_error(target.span, "register a hook");
        }
    }
    fn handler(&mut self, h: &OnHandler) {
        // Event and method subscriptions modify the receiver. Edge and
        // periodic polling only evaluate their trigger expression.
        let trigger = match &*h.event.kind {
            ExprKind::Call { callee, .. } => callee,
            _ => &h.event,
        };
        let subscription =
            h.hook.is_some() || (!h.periodic && self.ty(trigger).as_deref() == Some(EVENT_TYPE));
        if !subscription {
            self.expr(&h.event);
            self.block(&h.body);
            return;
        }
        self.check_hook_target(&h.event);
        // Subscription payload names are bindings, not reads of enclosing
        // fields.
        let mut params = HashMap::new();
        if let ExprKind::Call { callee, args } = &*h.event.kind {
            self.expr(callee);
            let signature = self.method_params(callee);
            for (i, arg) in args.iter().enumerate() {
                match arg {
                    CallArg::Expr(v) => {
                        if let ExprKind::Ident(n) = &*v.kind {
                            params.insert(
                                n.name.clone(),
                                signature.get(i).and_then(|p| named(p.ty.as_ref())),
                            );
                        } else {
                            self.expr(v);
                        }
                    }
                    CallArg::Named { value, .. } => self.expr(value),
                }
            }
        } else {
            self.expr(&h.event);
            for p in self.method_params(&h.event) {
                params.insert(p.name.name, named(p.ty.as_ref()));
            }
        }
        self.bind_scope(params, h.event.span);
        self.block(&h.body);
        self.scopes.pop();
    }
    fn stmt(&mut self, s: &Stmt) {
        match &s.kind {
            StmtKind::Let(l) => self.let_stmt(l),
            StmtKind::Assign { target, value } | StmtKind::Send { target, value } => {
                let slot = self.ref_slot(target);
                let is_const_binding = slot.is_some_and(|(is_const, owner_const)| is_const && !owner_const)
                    && !self.has_readonly_field_path(target);
                let mutable_reborrow = slot.is_some_and(|(is_const, _)| !is_const)
                    && matches!(&*value.kind, ExprKind::Ref(inner) if self.const_view(inner));
                let value_type = self.ty(value);
                let target_type = self.ty(target);
                let whole_component_copy = slot.is_none()
                    && value_type.as_ref().is_some_and(|ty| self.is_component_type(ty))
                    && value_type == target_type
                    && (self.const_view(value) || self.copies_const_component(value));
                if mutable_reborrow {
                    self.const_error(value.span, "bind a mutable ref from a const view");
                } else if !is_const_binding && self.const_view(target) {
                    self.const_error(target.span, "write");
                } else if whole_component_copy {
                    self.const_error(value.span, "copy a component value");
                }
                self.expr(target);
                self.expr(value);
            }
            StmtKind::Expr(e) => self.expr(e),
            StmtKind::Release(e) => {
                if self.const_view(e) {
                    self.const_error(e.span, "release a signal");
                }
                self.expr(e);
            }
            StmtKind::Return(e) => {
                if let Some(e) = e {
                    if self.const_view(e)
                        && self.ty(e).is_some_and(|ty| self.is_component_type(&ty) || self.has_mutable_capability(&ty))
                    {
                        self.const_error(e.span, "return a component value");
                    }
                    self.expr(e);
                }
            }
            StmtKind::Yield(e) => {
                if self.const_view(e)
                    && self.ty(e).is_some_and(|ty| self.is_component_type(&ty))
                {
                    self.const_error(e.span, "yield a component value");
                }
                self.expr(e);
            }
            StmtKind::For(x) => {
                self.expr(&x.iter);
                self.bind_scope(HashMap::from([(x.var.name.clone(), None)]), x.var.span);
                self.block(&x.body);
                self.scopes.pop();
            }
            StmtKind::Repeat(x) => {
                self.expr(&x.count);
                self.block(&x.body);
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
                self.expr(&x.cond);
                self.block(&x.then_block);
                for (c, b) in &x.elsifs {
                    self.expr(c);
                    self.block(b);
                }
                if let Some(b) = &x.else_block {
                    self.block(b);
                }
            }
            StmtKind::Fork(x) => {
                for b in &x.branches {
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
                    self.expr(&x.event);
                    self.block(&x.action);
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
                    self.expr(&t.cycles);
                    if let Some(m) = &t.message {
                        self.expr(m);
                    }
                }
            }
            StmtKind::Assert(v) | StmtKind::Assume(v) | StmtKind::Cover(v) => {
                if let Some(name) = &v.named {
                    self.template(&name.name, &[]);
                }
                if let Some(e) = &v.expr {
                    self.expr(e);
                }
                if let Some(e) = &v.else_fail {
                    self.expr(e);
                }
            }
            StmtKind::Randomize {
                target, with_body, ..
            } => {
                if self.const_view(target) {
                    self.const_error(target.span, "randomize");
                }
                self.expr(target);
                for e in with_body {
                    self.expr(e);
                }
            }
            StmtKind::Log { args, .. } | StmtKind::LogF { args, .. } => {
                for a in args {
                    match a {
                        CallArg::Expr(v) | CallArg::Named { value: v, .. } => self.expr(v),
                    }
                }
            }
            StmtKind::Emit { name, args, .. } => {
                if let Some((first, rest)) = name.segments.split_first() {
                    let mut expr = Expr::new(ExprKind::Ident(first.clone()), first.span);
                    for member in rest {
                        expr = Expr::new(
                            ExprKind::Field {
                                target: expr,
                                name: member.clone(),
                            },
                            name.span,
                        );
                    }
                    if self.const_view(&expr) {
                        self.const_error(name.span, "emit an event");
                    }
                }
                self.path(name);
                for arg in args {
                    match arg {
                        CallArg::Expr(v) | CallArg::Named { value: v, .. } => self.expr(v),
                    }
                }
            }
            StmtKind::Fail { msg, .. } => self.expr(msg),
            StmtKind::Break { .. }
            | StmtKind::Continue { .. }
            | StmtKind::JoinAll { .. }
            | StmtKind::Apply(_) => {}
        }
    }
    fn items(&mut self, items: &[ComponentItem]) {
        for item in items {
            match item {
                ComponentItem::Field(f) => {
                    if let Some(v) = &f.default {
                        self.expr(v);
                    }
                }
                ComponentItem::Hookable(m) => {
                    let prior_readonly = self.receiver_readonly;
                    self.receiver_readonly = m.is_readonly;
                    if m.is_readonly {
                        let unsupported_receiver = self
                            .receiver()
                            .and_then(|name| self.model.components.get(name))
                            .is_some_and(|(item, _)| {
                                matches!(item, Item::Transactor(_))
                                    || matches!(item, Item::Env(c) if c.kind == ComponentKind::Testbench)
                            });
                        if unsupported_receiver {
                            self.errors.push(PrivacyError {
                                source: self.source,
                                span: m.name.span,
                                message: "`readonly function` receiver contracts are not supported in transactors or testbenches".to_owned(),
                            });
                        }
                        for param in &m.params {
                            if named(param.ty.as_ref()).is_some_and(|ty| self.has_mutable_capability(&ty)) {
                                self.const_error(param.name.span, "accept a mutable-capability parameter");
                            }
                        }
                    }
                    self.bind_scope(
                        m.params
                            .iter()
                            .map(|p| (p.name.name.clone(), named(p.ty.as_ref())))
                            .collect(),
                        m.body.span,
                    );
                    for p in &m.params {
                        if let Some(v) = &p.default {
                            self.expr(v);
                        }
                    }
                    self.block(&m.body);
                    self.scopes.pop();
                    self.receiver_readonly = prior_readonly;
                }
                ComponentItem::OnHandler(h) => self.handler(h),
                ComponentItem::TargetTlmThread(t) => {
                    self.bind_scope(
                        t.params
                            .iter()
                            .map(|p| (p.name.name.clone(), named(p.ty.as_ref())))
                            .collect(),
                        t.body.span,
                    );
                    self.block(&t.body);
                    self.scopes.pop();
                }
                ComponentItem::Lifecycle(_, b) => self.block(b),
                ComponentItem::Watchdog(w) => {
                    if let Some(e) = &w.period {
                        self.expr(e);
                    }
                    if let Some(e) = &w.max_idle {
                        self.expr(e);
                    }
                    self.block(&w.body);
                }
                ComponentItem::Connect(c) => {
                    for e in &c.edges {
                        if self.const_view(&e.from) {
                            self.const_error(e.from.span, "connect from");
                        }
                        if self.const_view(&e.to) {
                            self.const_error(e.to.span, "connect to");
                        }
                        self.expr(&e.from);
                        self.expr(&e.to);
                    }
                }
                ComponentItem::Apply(_) => {}
            }
        }
    }
    fn test_items(&mut self, items: &[TestItem], sources: &[SourceId]) {
        for (i, item) in items.iter().enumerate() {
            self.source = sources.get(i).copied().unwrap_or(self.source);
            match item {
                TestItem::Let(l) => self.let_stmt(l),
                TestItem::Stmt(s) => self.stmt(s),
                TestItem::Scope(s) => {
                    for b in [&s.setup, &s.run, &s.check, &s.teardown]
                        .into_iter()
                        .flatten()
                    {
                        self.block(b);
                    }
                }
                TestItem::Phase(_, b) => self.block(b),
                TestItem::Clock(c) => self.expr(&c.period),
                TestItem::Apply(_) | TestItem::Use(_) => {}
            }
        }
    }
}

impl Walk<'_> {
    fn params(&mut self, params: &[Param]) {
        for p in params {
            self.check_binding(&p.name.name, p.name.span);
        }
        self.scopes.push(
            params
                .iter()
                .map(|p| (p.name.name.clone(), named(p.ty.as_ref())))
                .collect(),
        );
        for p in params {
            if let Some(v) = &p.default {
                self.expr(v);
            }
        }
    }
    fn txn_items(&mut self, items: &[TxnBodyItem]) {
        for item in items {
            match item {
                TxnBodyItem::Field(f) => {
                    if let Some(v) = &f.default {
                        self.expr(v);
                    }
                }
                TxnBodyItem::Keep(k) => self.expr(&k.expr),
                TxnBodyItem::When(w) => {
                    self.expr(&w.discriminant);
                    self.txn_items(&w.items);
                }
            }
        }
    }
    fn covergroup(&mut self, group: &CovergroupDecl) {
        let mut params = HashMap::new();
        if let Some(trigger) = &group.trigger {
            match trigger {
                CoverTrigger::Clock(expr) => self.expr(expr),
                CoverTrigger::Hook { call, .. } => {
                    self.check_hook_target(call);
                    if let ExprKind::Call { callee, args } = &*call.kind {
                        self.expr(callee);
                        let signature = self.method_params(callee);
                        for (i, arg) in args.iter().enumerate() {
                            if let CallArg::Expr(expr) = arg {
                                if let ExprKind::Ident(name) = &*expr.kind {
                                    params.insert(
                                        name.name.clone(),
                                        signature.get(i).and_then(|p| named(p.ty.as_ref())),
                                    );
                                }
                            }
                        }
                    } else {
                        self.expr(call);
                    }
                }
            }
        }
        self.bind_scope(params, group.span);
        for item in &group.items {
            if let CoverItem::Point(point) = item {
                self.expr(&point.target);
                for bin in &point.bins {
                    self.expr(&bin.spec);
                }
            }
        }
        self.scopes.pop();
    }
    fn declaration(&mut self, item: &Item, top_level: bool) {
        let owner = self.owner.take();
        let implicit = self.implicit.take();
        self.scopes.push(HashMap::new());
        match item {
            Item::Package(p) => {
                for item in &p.items {
                    // Package extensions are checked when explicitly applied.
                    if !matches!(item, Item::Extend(_) | Item::Apply(_)) {
                        self.declaration(item, false);
                    }
                }
            }
            Item::Agent(c) | Item::Env(c) | Item::Scoreboard(c) | Item::Sequencer(c) => {
                if top_level {
                    self.owner = Some(c.name.name.clone());
                }
                self.items(&c.items);
            }
            Item::Transactor(c) => {
                if top_level {
                    self.owner = Some(c.name.name.clone());
                }
                self.items(&c.items);
                if let Some(items) = &c.when_active {
                    self.items(items);
                }
            }
            Item::Function(f) => {
                self.params(&f.params);
                self.block(&f.body);
                self.scopes.pop();
            }
            Item::ExternFn(f) => {
                self.params(&f.params);
                self.scopes.pop();
            }
            Item::Tseq(t) => {
                self.params(&t.params);
                self.block(&t.body);
                self.scopes.pop();
            }
            Item::Property(p) => {
                self.params(&p.params);
                self.expr(&p.body);
                self.scopes.pop();
            }
            Item::Pseq(p) => {
                self.params(&p.params);
                self.expr(&p.body);
                self.scopes.pop();
            }
            Item::Const(c) => self.expr(&c.value),
            Item::Struct(r) => {
                for f in &r.fields {
                    if let Some(v) = &f.default {
                        self.expr(v);
                    }
                }
                self.txn_items(&r.body);
            }
            Item::Transaction(r) => {
                self.params(&r.params);
                self.txn_items(&r.body);
                self.scopes.pop();
            }
            Item::Relation(r) => {
                self.params(&r.params);
                match &r.body {
                    RelationBody::Block(es) => {
                        for e in es {
                            self.expr(e);
                        }
                    }
                    RelationBody::Alias(e) => self.expr(e),
                }
                self.scopes.pop();
            }
            Item::CoverSequence(c) => self.expr(&c.pattern),
            Item::Covergroup(g) => self.covergroup(g),
            Item::Test(t) => {
                self.implicit = t.for_testbench.as_ref().map(|n| n.name.clone());
                self.test_items(&t.items, &t.item_sources);
            }
            Item::Extend(e) => match &e.body {
                ExtendBody::Component(items) => {
                    if top_level && e.target.segments.len() == 1 {
                        self.owner = Some(e.target.segments[0].name.clone());
                    }
                    self.items(items);
                }
                ExtendBody::Test(items)
                    if top_level
                        && e.target.segments.len() == 1
                        && self.model.members.contains_key(&e.target.segments[0].name)
                        && !self.model.tests.contains_key(&e.target.segments[0].name) =>
                {
                    self.owner = Some(e.target.segments[0].name.clone());
                    self.test_items(items, &[]);
                }
                ExtendBody::Test(items) => {
                    let target = e.target.segments.last().map(|n| n.name.as_str());
                    self.implicit = target
                        .and_then(|n| self.model.tests.get(n))
                        .cloned()
                        .flatten();
                    if let Some(target) = target {
                        // Test extensions see the base test's instances, but
                        // do not inherit private access to its testbench.
                        let declarations = self
                            .model
                            .test_lets
                            .get(target)
                            .cloned()
                            .unwrap_or_default();
                        for l in declarations {
                            self.let_stmt(&l);
                        }
                    }
                    self.test_items(items, &[]);
                }
                ExtendBody::TxnLike(items) => self.txn_items(items),
            },
            _ => {}
        }
        self.scopes.pop();
        self.owner = owner;
        self.implicit = implicit;
    }
}
/// Validate original sources before testbench expansion or backend emission.
/// Access is granted by the enclosing component type, never by the receiver's
/// storage location, its reference binding, or the source file.
pub fn diagnostics(files: &[SourceFile]) -> Vec<PrivacyError> {
    let mut normalized = files.to_vec();
    if let Err(e) = crate::component_namespace::normalize(&mut normalized) {
        return vec![PrivacyError { source: e.source, span: e.span, message: e.message }];
    }
    diagnostics_normalized(&normalized)
}
pub(crate) fn diagnostics_normalized(files: &[SourceFile]) -> Vec<PrivacyError> {
    let mut errors = Vec::new();
    let model = Model::build(files);
    // Unapplied extensions are absent from the base member table.
    fn restricted_members(extension: &ExtendDecl) -> bool {
        let ExtendBody::Component(items) = &extension.body else {
            return false;
        };
        items.iter().any(|member| match member {
            ComponentItem::Field(field) => {
                field.visibility == MemberVisibility::Private || field.is_readonly
            }
            ComponentItem::Hookable(method) => {
                method.visibility == MemberVisibility::Private || method.is_readonly
            }
            _ => false,
        })
    }
    let restricted_package_extension = || {
        model.packages.values().flatten().any(|(item, _)| {
            matches!(item, Item::Extend(extension) if restricted_members(extension))
        })
    };
    if !model.has_private
        && !model.has_const_refs
        && !model.has_readonly_methods
        && !model.has_readonly_fields
        && !model.extensions.iter().any(|(extension, _)| restricted_members(extension))
        && !restricted_package_extension()
    {
        return errors;
    }
    let mut file_applies: HashMap<SourceId, Vec<ApplyDecl>> = HashMap::new();
    let mut test_sources = HashMap::new();
    for file in files {
        for (i, item) in file.items.iter().enumerate() {
            match item {
                Item::Apply(a) => file_applies.entry(file.item_source(i)).or_default().push(a.clone()),
                Item::Test(t) => { test_sources.insert(t.name.name.clone(), file.item_source(i)); }
                _ => {}
            }
        }
    }
    let scoped_test = |name: &str| {
        let mut applies = test_sources
            .get(name)
            .and_then(|source| file_applies.get(source))
            .into_iter()
            .flatten()
            .chain(model.test_applies.get(name).into_iter().flatten())
            .peekable();
        if applies.peek().is_none() {
            return Cow::Borrowed(&model);
        }
        let mut scoped = model.clone();
        let mut seen = std::collections::HashSet::new();
        for apply in applies {
            scoped.activate(apply, &mut seen);
        }
        Cow::Owned(scoped)
    };
    for file in files {
        for (i, item) in file.items.iter().enumerate() {
            let test_name = match item {
                Item::Test(test) => Some(&test.name.name),
                Item::Extend(extension) if extension.target.segments.len() == 1 => {
                    let name = &extension.target.segments[0].name;
                    model.tests.contains_key(name).then_some(name)
                }
                _ => None,
            };
            let scoped = test_name.map(|name| scoped_test(name));
            let mut w = Walk {
                model: scoped.as_deref().unwrap_or(&model),
                owner: None,
                implicit: None,
                receiver_readonly: false,
                scopes: vec![HashMap::new()],
                source: file.item_source(i),
                literal_span: None,
                errors: &mut errors,
                expanding: Vec::new(),
            };
            w.declaration(item, true);
        }
    }
    // Local applies also affect the component implementation when no test
    // instantiates it. Check each activated extension at its declaration
    // source, with the extension target's private rights.
    for file in files {
        for (i, item) in file.items.iter().enumerate() {
            let members: Vec<&ComponentItem> = match item {
                Item::Agent(c) | Item::Env(c) | Item::Scoreboard(c) | Item::Sequencer(c) =>
                    c.items.iter().collect(),
                Item::Transactor(c) => c.items.iter().chain(c.when_active.iter().flatten()).collect(),
                _ => continue,
            };
            let applies: Vec<_> = members.into_iter().filter_map(|m| match m {
                ComponentItem::Apply(a) => Some(a), _ => None,
            }).collect();
            if applies.is_empty() { continue; }
            let mut scoped = model.clone();
            let mut seen = std::collections::HashSet::new();
            for apply in applies { scoped.activate(apply, &mut seen); }
            let mut walk = Walk { model: &scoped, owner: None, implicit: None, receiver_readonly: false,
                scopes: vec![HashMap::new()], source: file.item_source(i), literal_span: None,
                errors: &mut errors, expanding: Vec::new() };
            walk.declaration(item, true);
            for (extension, source) in &scoped.extensions {
                if extension.target.segments.len() != 1 { continue; }
                let target = &extension.target.segments[0].name;
                if !scoped.members.contains_key(target) { continue; }
                walk.source = *source;
                walk.declaration(&Item::Extend(extension.clone()), true);
            }
        }
    }
    // Covergroup triggers and points execute in each test that instantiates
    // the group. Resolve those receivers using that test's declarations,
    // without granting the test its testbench's private access.
    for file in files {
        for item in &file.items {
            let Item::Test(test) = item else {
                continue;
            };
            let scoped = scoped_test(&test.name.name);
            let implicit = test.for_testbench.as_ref().map(|n| n.name.clone());
            let mut scope = HashMap::new();
            if let Some(lets) = scoped.test_lets.get(&test.name.name) {
                for l in lets {
                    let resolver = Walk {
                        model: &scoped,
                        owner: None,
                        implicit: implicit.clone(),
                        receiver_readonly: false,
                        scopes: vec![scope.clone()],
                        source: file.item_source(0),
                        literal_span: None,
                        errors: &mut errors,
                        expanding: Vec::new(),
                    };
                    let ty = named(l.ty.as_ref())
                        .or_else(|| l.value.as_ref().and_then(|v| resolver.ty(v)));
                    scope.insert(l.name.name.clone(), ty);
                }
            }
            // Component implementations can capture test instances. Check
            // each reachable implementation and its active extensions in that
            // test's scope, granting rights only to the implementation owner.
            let mut pending: Vec<String> = scope.values().flatten().cloned().collect();
            pending.extend(implicit.iter().cloned());
            let mut visited = std::collections::HashSet::new();
            while let Some(owner) = pending.pop() {
                if !visited.insert(owner.clone()) {
                    continue;
                }
                if let Some(members) = scoped.members.get(&owner) {
                    pending.extend(members.values().filter_map(|m| m.ty.clone()));
                }
                let mut captures = scope.clone();
                if let Some(members) = scoped.members.get(&owner) {
                    captures.retain(|name, _| !members.contains_key(name));
                }
                if let Some((component, source)) = scoped.components.get(&owner) {
                    let mut w = Walk {
                        model: &scoped,
                        owner: None,
                        implicit: None,
                        receiver_readonly: false,
                        scopes: vec![captures.clone()],
                        source: *source,
                        literal_span: None,
                        errors: &mut errors,
                        expanding: Vec::new(),
                    };
                    w.declaration(component, true);
                }
                for (extension, source) in &scoped.extensions {
                    if extension.target.segments.len() != 1
                        || extension.target.segments[0].name != owner
                    {
                        continue;
                    }
                    let mut w = Walk {
                        model: &scoped,
                        owner: None,
                        implicit: None,
                        receiver_readonly: false,
                        scopes: vec![captures.clone()],
                        source: *source,
                        literal_span: None,
                        errors: &mut errors,
                        expanding: Vec::new(),
                    };
                    w.declaration(&Item::Extend(extension.clone()), true);
                }
            }
            let mut group_types: Vec<String> = scope.values().flatten().cloned().collect();
            if let Some(members) = implicit.as_ref().and_then(|name| scoped.members.get(name)) {
                group_types.extend(members.values().filter_map(|m| m.ty.clone()));
            }
            for definition in files {
                for (i, item) in definition.items.iter().enumerate() {
                    let Item::Covergroup(group) = item else {
                        continue;
                    };
                    if !group_types.contains(&group.name.name) {
                        continue;
                    }
                    let mut walker = Walk {
                        model: &scoped,
                        owner: None,
                        implicit: implicit.clone(),
                        receiver_readonly: false,
                        scopes: vec![scope.clone()],
                        source: definition.item_source(i),
                        literal_span: None,
                        errors: &mut errors,
                        expanding: Vec::new(),
                    };
                    walker.covergroup(group);
                }
            }
        }
    }
    errors
}

/// Check extension bodies using the members visible in one activation set,
/// retaining each extension's original source location.
pub(crate) fn check_aspect_extensions(
    file: &SourceFile,
    extensions: &[(ExtendDecl, SourceId, String)],
) -> Option<PrivacyError> {
    let mut model = Model::build(std::slice::from_ref(file));
    for (extension, _, _) in extensions {
        if extension.target.segments.len() != 1 { continue; }
        if let ExtendBody::Component(items) = &extension.body {
            model.add(&extension.target.segments[0].name, items);
        }
    }
    if !model.has_private { return None; }
    let mut errors = Vec::new();
    for (extension, source, _) in extensions {
        if extension.target.segments.len() != 1 { continue; }
        if !model.members.contains_key(&extension.target.segments[0].name) { continue; }
        let mut walk = Walk { model: &model, owner: None, implicit: None, receiver_readonly: false,
            scopes: vec![HashMap::new()], source: *source, literal_span: None,
            errors: &mut errors, expanding: Vec::new() };
        walk.declaration(&Item::Extend(extension.clone()), true);
    }
    errors.into_iter().next()
}
/// Validate access for callers that need an immediate failure.
pub fn validate(files: &[SourceFile]) -> Result<(), PrivacyError> {
    diagnostics(files).into_iter().next().map_or(Ok(()), Err)
}
