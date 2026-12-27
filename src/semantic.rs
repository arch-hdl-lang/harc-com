//! Backend-independent source checks. Unknown external member types remain opaque;
//! known user callables are checked before any backend lowering.
use crate::exact_int::ExactInt;
use crate::ir::lower::{
    check_const_decl_type, fold_source_const, fold_source_scalar, helpers::HelperRegistry,
    ConstFoldErr, ConstVal, LowerDiagnosticRecorder,
};
use crate::{ast::*, lexer::Span};
use std::collections::{BTreeMap, HashMap, HashSet};
mod covergroups;
mod numeric;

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
    Number, // explicitly widthless runtime values (e.g. external ports)
    Scalar(u32, bool),
    Literal(ExactInt),
    Choice(Box<Ty>, Box<Ty>),
    Bool,
    String,
    Named(String),
    Aggregate(String, Vec<Ty>, Vec<String>),
}
fn ty(t: &TypeExpr, constants: &HashMap<String, ConstVal>) -> Ty {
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
            | BuiltinTy::Bit => {
                let TypeExpr::Builtin { args, .. } = t else {
                    unreachable!()
                };
                let width = if *name == BuiltinTy::Bit {
                    Some(1)
                } else if *name == BuiltinTy::Int {
                    Some(32)
                } else if args.is_empty() {
                    Some(64)
                } else {
                    args.first().and_then(|a| {
                        if let TypeArg::Expr(e) = a {
                            fold_source_scalar(e, constants, "").ok()?.exact.to_u32()
                        } else {
                            None
                        }
                    })
                };
                match width {
                    Some(w) if w > 0 && w <= crate::MAX_WIDTH_METHOD_BITS => {
                        Ty::Scalar(w, matches!(name, BuiltinTy::SInt | BuiltinTy::SIntCap))
                    }
                    Some(_) => Ty::Error,
                    None => Ty::Unknown,
                }
            }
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
                            TypeArg::Type(t) => Some(ty(t, constants)),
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
    param_types: Vec<Ty>,
    result: Ty,
    site: SourceSite,
}
type Scope = BTreeMap<String, Ty>;
#[derive(Default)]
struct Checker<'a> {
    in_constraint: bool,
    strict_component_variants: bool,
    sv_local_stores: bool,
    sv_constraint: bool,
    local_store_names: std::collections::HashSet<String>,
    globals: Scope,
    calls: BTreeMap<String, Signature>,
    members: BTreeMap<String, Scope>,
    errors: Vec<Diagnostic>,
    source: SourceId,
    components: BTreeMap<String, (Item, SourceId)>,
    checked_components: std::collections::BTreeSet<String>,
    extensions: BTreeMap<String, Vec<(Vec<ComponentItem>, SourceId)>>,
    packages: BTreeMap<String, Vec<(Item, SourceId)>>,
    active_packages: std::collections::BTreeSet<String>,
    file_applies: BTreeMap<SourceId, Vec<ApplyDecl>>,
    constants: HashMap<String, ConstVal>,
    return_type: Option<Ty>,
    functions: HashMap<String, FunctionDecl>,
    extern_functions: HashMap<String, &'a ExternFnDecl>,
    covergroups: BTreeMap<String, (&'a CovergroupDecl, SourceId)>,
    cover_helpers: HelperRegistry<'a>,
    enum_names: std::collections::BTreeSet<String>,
}
/// Check all supplied files together, preserving their original source spans.
pub fn check(files: &[SourceFile]) -> Vec<Diagnostic> {
    check_internal(files, true, false)
}

/// Experimental SV precheck. Fold SV constants and defer integral local
/// stores and constraint operator typing to source-aware SV sizing.
/// Callers must run SV preparation before emitting executable code.
pub fn check_sv_integer_locals(files: &[SourceFile]) -> Vec<Diagnostic> {
    check_internal(files, true, true)
}

fn check_internal(files: &[SourceFile], specialize: bool, sv_local_stores: bool) -> Vec<Diagnostic> {
    let mut normalized = files.to_vec();
    if let Err(e) = crate::component_namespace::normalize(&mut normalized) {
        return vec![Diagnostic { code: "E_NAMESPACE", message: e.message, site: SourceSite::new(e.source, e.span), declaration: None }];
    }
    let files = normalized.as_slice();
    fn index_packages(items: &[Item], prefix: &str, source: SourceId, out: &mut BTreeMap<String, Vec<(Item, SourceId)>>) {
        for item in items {
            if let Item::Package(p) = item {
                let name = if prefix.is_empty() { p.name.name.clone() } else { format!("{prefix}.{}", p.name.name) };
                out.entry(name.clone()).or_default().extend(p.items.iter().cloned().map(|i| (i, source)));
                index_packages(&p.items, &name, source, out);
            }
        }
    }
    let mut c = Checker {
        strict_component_variants: !specialize,
        sv_local_stores,
        ..Checker::default()
    };
    if files.iter().any(|file| {
        file.items.iter().any(|item| matches!(item, Item::Covergroup(_)))
    }) {
        // Helper classification also serves the sampler. An unsupported
        // helper body does not block checking independent coverpoints.
        c.cover_helpers =
            HelperRegistry::build_for_sources(files, &LowerDiagnosticRecorder::default())
                .unwrap_or_default();
    }
    for file in files {
        for (i, item) in file.items.iter().enumerate() {
            index_packages(std::slice::from_ref(item), "", file.item_source(i), &mut c.packages);
        }
    }
    for file in files {
        for item in &file.items {
            if let Item::Function(f) = item {
                c.functions.insert(f.name.name.clone(), f.clone());
            }
        }
    }
    for file in files {
        for (i, item) in file.items.iter().enumerate() {
            c.source = file.item_source(i);
            c.fold_constants(std::slice::from_ref(item));
        }
    }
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
                if let ExtendBody::Component(items) = &extension.body {
                    for member in items {
                        if let ComponentItem::Apply(a) = member {
                            c.errors.push(Diagnostic { code: "E_ASPECT",
                                message: "component-local apply inside an extension is not supported".into(),
                                site: SourceSite::new(file.item_source(i), a.span), declaration: None });
                        }
                    }
                }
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
                c.file_applies.entry(file.item_source(i)).or_default().push(apply.clone());
            }
        }
    }
    // Validate file applies even when their source has no test. Activation
    // here is temporary and cannot affect declarations in another source.
    let test_sources: std::collections::HashSet<_> = files.iter().flat_map(|f|
        f.items.iter().enumerate().filter_map(|(i, item)|
            matches!(item, Item::Test(_)).then_some(f.item_source(i))
        )
    ).collect();
    for (source, applies) in c.file_applies.clone() {
        if test_sources.contains(&source) { continue; }
        let saved = (c.globals.clone(), c.calls.clone(), c.members.clone(),
            c.extensions.clone(), c.active_packages.clone());
        c.source = source;
        for apply in applies { c.activate(&apply); }
        (c.globals, c.calls, c.members, c.extensions, c.active_packages) = saved;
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
    // Resolve local aspects before checking member lookups. Other diagnostics
    // retain their source-level checks and locations.
    if specialize && files.iter().any(|f| f.items.iter().any(|item| match item {
        Item::Agent(c) | Item::Env(c) | Item::Scoreboard(c) | Item::Sequencer(c) =>
            c.items.iter().any(|m| matches!(m, ComponentItem::Apply(_))),
        Item::Transactor(c) => c.items.iter().chain(c.when_active.iter().flatten()).any(|m| matches!(m, ComponentItem::Apply(_))),
        _ => false,
    })) {
        if let Ok(mut merged) = crate::codegen::merge::merge_for_check(files.to_vec()) {
            crate::component_namespace::fold_associated(&mut merged);
            match crate::component_namespace::specialize_component_aspects_for_check(&mut merged) {
                Ok(()) => {
                    // Check references using the effective component types.
                    // Keep the original check for components with no variant.
                    let mut replaced_names = std::collections::HashSet::new();
                    let mut replaced = Vec::new();
                    let mut items = Vec::new();
                    let mut sources = Vec::new();
                    for (item, source) in merged.items.into_iter().zip(merged.item_sources) {
                        let original = match &item {
                            Item::Agent(c) | Item::Env(c) | Item::Scoreboard(c) | Item::Sequencer(c) =>
                                !crate::component_namespace::is_aspect_variant(&c.name.name),
                            Item::Transactor(c) => !crate::component_namespace::is_aspect_variant(&c.name.name),
                            _ => false,
                        };
                        if !original {
                            if matches!(item, Item::Test(_) | Item::Agent(_) | Item::Env(_)
                                | Item::Scoreboard(_) | Item::Sequencer(_) | Item::Transactor(_))
                            {
                                replaced_names.insert(crate::component_namespace::source_component_name(
                                    &item.as_construct().name().name,
                                ));
                            }
                            if matches!(item, Item::Function(_) | Item::ExternFn(_) | Item::Tseq(_)
                                | Item::Struct(_) | Item::Transaction(_) | Item::Const(_))
                            {
                                replaced.push((source, item.as_construct().span()));
                            }
                            items.push(item);
                            sources.push(source);
                        }
                    }
                    merged.items = items;
                    merged.item_sources = sources;
                    let scoped = check_internal(std::slice::from_ref(&merged), false, sv_local_stores);
                    // Preserve diagnostics outside declarations represented
                    // by the specialized component and test graph.
                    fn ranges(
                        items: &[Item],
                        source: SourceId,
                        names: &std::collections::HashSet<String>,
                        out: &mut Vec<(SourceId, Span)>,
                    ) {
                        for item in items {
                            let span = match item {
                                Item::Agent(c) | Item::Env(c) | Item::Scoreboard(c) | Item::Sequencer(c)
                                    if names.contains(&c.name.name) => c.span,
                                Item::Transactor(c) if names.contains(&c.name.name) => c.span,
                                Item::Test(t) if names.contains(&t.name.name) => t.span,
                                Item::Extend(e) if e.target.segments.len() == 1
                                    && names.contains(&e.target.segments[0].name) => e.span,
                                Item::Package(p) => {
                                    ranges(&p.items, source, names, out);
                                    continue;
                                }
                                _ => continue,
                            };
                            out.push((source, span));
                        }
                    }
                    for f in files {
                        for (i, item) in f.items.iter().enumerate() {
                            ranges(
                                std::slice::from_ref(item), f.item_source(i),
                                &replaced_names, &mut replaced,
                            );
                        }
                    }
                    c.errors.retain(|d| {
                        !matches!(d.code, "E_MEMBER" | "E_NAME") || !replaced.iter().any(|(source, span)|
                            *source == d.site.source_id && span.start <= d.site.span.start && d.site.span.start <= span.end)
                    });
                    c.errors.extend(scoped.into_iter().filter(|d| matches!(d.code,
                        "E_MEMBER" | "E_NAME" | "E_VARIANT" | "E_SCALAR" | "E_ARGUMENT_TYPE"
                            | "E_ARGUMENT_BINDING" | "E_ARITY" | "E_COVER_BIN")));
                }
                Err(e) => c.errors.push(Diagnostic {
                    code: if e.message.starts_with("private component member") { "E_PRIVATE" }
                        else if e.message.starts_with("component values with different active aspects") { "E_VARIANT" }
                        else { "E_ASPECT" },
                    message: e.message, site: SourceSite::new(e.source, e.span), declaration: None,
                }),
            }
        }
    }
    c.errors.extend(crate::component_privacy::diagnostics(files).into_iter().map(|e| Diagnostic {
        code: "E_PRIVATE",
        message: e.message,
        site: SourceSite::new(e.source, e.span),
        declaration: None,
    }));
    c.errors
        .sort_by_key(|d| (d.site.source_id, d.site.span.start));
    let mut emitted = HashSet::new();
    c.errors
        .retain(|d| emitted.insert((d.site, d.code, d.message.clone())));
    c.errors
}
pub(crate) fn check_variant_types(file: &SourceFile) -> Option<Diagnostic> {
    check_internal(std::slice::from_ref(file), false, false).into_iter().find(|d| d.code == "E_VARIANT")
}
impl<'a> Checker<'a> {
    fn fold_constants(&mut self, items: &[Item]) {
        for item in items {
            match item {
                Item::Const(decl) => {
                    if let Some(t) = &decl.ty {
                        self.validate_type(t);
                    }
                    if self.sv_local_stores {
                        match crate::ir::lower::sv_constants::fold(decl, &self.constants) {
                            Ok(value) => { self.constants.insert(decl.name.name.clone(), value); }
                            Err(ConstFoldErr::Invalid(message) | ConstFoldErr::Unsupported(message)) => {
                                self.error("E_CONST", message, decl.value.span, None);
                            }
                        }
                        continue;
                    }
                    match fold_source_const(
                        &decl.value,
                        &self.constants,
                        &decl.name.name,
                        &self.functions,
                    ) {
                        Ok(value) => {
                            let actual = match value.width {
                                Some(w) => Ty::Scalar(w, value.signed),
                                None => Ty::Literal(value.exact.clone()),
                            };
                            if let Some(t) = &decl.ty {
                                self.fit(&self.type_of(t), &actual, decl.value.span);
                            }
                            match check_const_decl_type(decl.ty.as_ref(), value) {
                                Ok(value) => {
                                    self.constants.insert(decl.name.name.clone(), value);
                                }
                                Err(message) => {
                                    self.error("E_SCALAR", message, decl.value.span, None)
                                }
                            }
                        }
                        Err(
                            ConstFoldErr::Invalid(message) | ConstFoldErr::Unsupported(message),
                        ) => self.error("E_CONST", message, decl.value.span, None),
                    }
                }
                Item::Enum(e) => {
                    for (i, v) in e.variants.iter().enumerate() {
                        self.constants
                            .insert(v.name.clone(), ConstVal::enum_variant(i as u64));
                    }
                }
                Item::Package(p) => {
                    let saved = self.constants.clone();
                    let saved_functions = self.functions.clone();
                    for item in &p.items {
                        if let Item::Function(f) = item {
                            self.functions.insert(f.name.name.clone(), f.clone());
                        }
                    }
                    self.fold_constants(&p.items);
                    self.functions = saved_functions;
                    let local = std::mem::replace(&mut self.constants, saved.clone());
                    fn names(items: &[Item], prefix: &str, out: &mut Vec<String>) {
                        for item in items {
                            match item {
                                Item::Const(c) => out.push(format!("{prefix}{}", c.name.name)),
                                Item::Package(p) => {
                                    names(&p.items, &format!("{prefix}{}.", p.name.name), out)
                                }
                                _ => {}
                            }
                        }
                    }
                    let mut exported = Vec::new();
                    names(&p.items, "", &mut exported);
                    for name in exported {
                        if let Some(v) = local.get(&name) {
                            self.constants
                                .insert(format!("{}.{name}", p.name.name), v.clone());
                        }
                    }
                }
                _ => {}
            }
        }
    }
    fn enter_constants(&mut self, package: &str) -> HashMap<String, ConstVal> {
        let saved = self.constants.clone();
        for (name, value) in &saved {
            if let Some(local) = name.strip_prefix(&format!("{package}.")) {
                self.constants.insert(local.into(), value.clone());
            }
        }
        saved
    }
    fn validate_type(&mut self, t: &TypeExpr) {
        if let TypeExpr::Builtin { name, args, span } = t {
            if matches!(
                name,
                BuiltinTy::UInt
                    | BuiltinTy::SInt
                    | BuiltinTy::Bits
                    | BuiltinTy::UIntCap
                    | BuiltinTy::SIntCap
            ) {
                let width = args.first().and_then(|a| {
                    if let TypeArg::Expr(e) = a {
                        fold_source_scalar(e, &self.constants, "")
                            .ok()?
                            .exact
                            .to_u32()
                    } else {
                        None
                    }
                });
                if !args.is_empty()
                    && !width.is_some_and(|w| w > 0 && w <= crate::MAX_WIDTH_METHOD_BITS)
                {
                    self.error(
                        "E_WIDTH",
                        "scalar width must resolve to a constant integer in 1..=1024".into(),
                        *span,
                        None,
                    );
                }
            }
            for arg in args {
                if let TypeArg::Type(t) = arg {
                    self.validate_type(t);
                }
            }
        }
    }
    fn membership_bounds(&mut self, expected: &Ty, set: &Expr, scope: &Scope) {
        match set.kind.as_ref() {
            ExprKind::SetLit(es) => {
                for e in es {
                    self.membership_bounds(expected, e, scope);
                }
            }
            ExprKind::RangeLit { lo, hi, .. } => {
                for e in [lo, hi].into_iter().flatten() {
                    self.membership_bounds(expected, e, scope);
                }
            }
            _ => {
                let actual = self.expr(set, scope);
                self.fit(expected, &actual, set.span);
            }
        }
    }
    fn type_of(&self, t: &TypeExpr) -> Ty {
        ty(t, &self.constants)
    }
    fn variant_mismatch(&self, expected: &Ty, actual: &Ty) -> bool {
        if !self.strict_component_variants { return false; }
        let (Ty::Named(expected), Ty::Named(actual)) = (expected, actual) else { return false; };
        expected != actual
            && (crate::component_namespace::is_aspect_variant(expected)
                || crate::component_namespace::is_aspect_variant(actual))
            && crate::component_namespace::source_component_name(expected)
                == crate::component_namespace::source_component_name(actual)
    }
    fn fit(&mut self, expected: &Ty, actual: &Ty, span: Span) {
        if self.variant_mismatch(expected, actual) {
            self.error("E_VARIANT", "component values with different active aspects cannot cross scopes".into(), span, None);
        }
        if let Some(message) = numeric::store(expected, actual) {
            self.error("E_SCALAR", message, span, None);
        }
    }
    fn fit_local(&mut self, expected: &Ty, actual: &Ty, span: Span) {
        if self.sv_local_stores
            && numeric::shape(expected).is_some()
            && numeric::shape(actual).is_some()
        {
            return;
        }
        self.fit(expected, actual, span);
    }
    fn body(&mut self, b: &Block, scope: &Scope, result: &Option<TypeExpr>) {
        let previous = self.return_type.take();
        self.return_type = result.as_ref().map(|t| self.type_of(t));
        self.block(b, scope);
        self.return_type = previous;
    }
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
        if let Some(t) = ret {
            self.validate_type(t);
        }
        for p in params {
            if let Some(t) = &p.ty {
                self.validate_type(t);
            }
        }
        let sig = Signature {
            params: params.to_vec(),
            param_types: params
                .iter()
                .map(|p| {
                    p.ty.as_ref()
                        .map(|t| self.type_of(t))
                        .unwrap_or(Ty::Unknown)
                })
                .collect(),
            result: ret.as_ref().map(|t| self.type_of(t)).unwrap_or(Ty::Unknown),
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
                    self.validate_type(&f.ty);
                    members.insert(f.name.name.clone(), self.type_of(&f.ty));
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
    fn collect(&mut self, item: &'a Item) {
        match item {
            Item::Function(f) => {
                self.signature(f.name.name.clone(), &f.name, &f.params, &f.return_ty)
            }
            Item::ExternFn(f) => {
                self.signature(f.name.name.clone(), &f.name, &f.params, &f.return_ty);
                self.extern_functions.insert(f.name.name.clone(), f);
            }
            Item::Covergroup(group) => {
                self.covergroups
                    .insert(group.name.name.clone(), (group, self.source));
                self.globals.insert(group.name.name.clone(), Ty::Unknown);
            }
            Item::Tseq(f) => self.signature(f.name.name.clone(), &f.name, &f.params, &f.return_ty),
            Item::Const(f) => {
                let value = self
                    .constants
                    .get(&f.name.name)
                    .map(|v| {
                        if f.ty.is_some() {
                            self.type_of(f.ty.as_ref().unwrap())
                        } else {
                            Ty::Literal(v.exact.clone())
                        }
                    })
                    .unwrap_or(Ty::Error);
                self.globals.insert(f.name.name.clone(), value);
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
                self.enum_names.insert(e.name.name.clone());
                for v in &e.variants {
                    self.globals
                        .insert(v.name.clone(), Ty::Named(e.name.name.clone()));
                }
            }
            Item::Package(p) => {
                let saved_constants = self.enter_constants(&p.name.name);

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
                self.constants = saved_constants;
            }
            Item::Struct(r) => {
                for field in &r.fields {
                    self.validate_type(&field.ty);
                }
                self.members.insert(
                    r.name.name.clone(),
                    r.fields
                        .iter()
                        .map(|f| (f.name.name.clone(), self.type_of(&f.ty)))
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
                    self.validate_type(&f.ty);
                    fields.insert(f.name.name.clone(), self.type_of(&f.ty));
                }
                TxnBodyItem::When(w) => self.transaction_fields(&w.items, fields),
                _ => {}
            }
        }
    }
    fn constraint(&mut self, e: &Expr, scope: &Scope) {
        let previous = std::mem::replace(&mut self.in_constraint, true);
        let previous_sv = std::mem::replace(&mut self.sv_constraint, self.sv_local_stores);
        self.expr(e, scope);
        self.sv_constraint = previous_sv;
        self.in_constraint = previous;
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
            self.constraint(e, &local);
        }
    }

    fn record_body(&mut self, items: &[TxnBodyItem], scope: &Scope) {
        for item in items {
            match item {
                TxnBodyItem::Field(f) => {
                    if let Some(e) = &f.default {
                        let actual = self.expr(e, scope);
                        self.fit(&self.type_of(&f.ty), &actual, e.span);
                    }
                }
                TxnBodyItem::Keep(k) => {
                    self.constraint(&k.expr, scope);
                }
                TxnBodyItem::When(w) => {
                    self.expr(&w.discriminant, scope);
                    self.record_body(&w.items, scope);
                }
            }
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
            if let Some(t) = &p.ty {
                self.validate_type(t);
            }
            if let Some(e) = &p.default {
                let actual = self.expr(e, scope);
                if let Some(t) = &p.ty {
                    self.fit(&self.type_of(t), &actual, e.span);
                }
            }
            scope.insert(
                p.name.name.clone(),
                p.ty.as_ref()
                    .map(|t| self.type_of(t))
                    .unwrap_or(Ty::Unknown),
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
        let Some(items) = self.packages.get(&name).cloned() else {
            self.error(
                "E_NAME",
                format!("unknown aspect package `{name}`"),
                apply.path.span,
                None,
            );
            return;
        };
        let previous_source = self.source;
        for (item, source) in &items {
            self.source = *source;
            match item {
                Item::Extend(extension) => {
                    if let ExtendBody::Component(items) = &extension.body {
                        for member in items {
                            if let ComponentItem::Apply(a) = member {
                                self.error("E_ASPECT", "component-local apply inside an extension is not supported".into(), a.span, None);
                            }
                        }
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
                            .push((items.clone(), *source));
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
            for apply in self.file_applies.get(&self.source).cloned().unwrap_or_default() {
                self.activate(&apply);
            }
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
                self.body(&f.body, &scope, &f.return_ty);
            }
            Item::Tseq(f) => {
                self.params(&f.params, &mut scope);
                self.body(&f.body, &scope, &f.return_ty);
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
                                l.ty.as_ref()
                                    .map(|t| self.type_of(t))
                                    .unwrap_or(Ty::Unknown),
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
                        TestItem::Let(l) => {
                            if let Some(t) = &l.ty {
                                self.check_covergroup_instance(t, &captures);
                            }
                            self.let_stmt(l, &mut scope, false);
                        }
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
                    for member in items {
                        if let ComponentItem::Apply(a) = member {
                            self.error("E_ASPECT", "component-local apply inside `when active` is not supported".into(), a.span, None);
                        }
                    }
                    self.component(&c.name, &c.params, items);
                }
            }
            Item::Transaction(t) => {
                if let Some(fields) = self.members.get(&t.name.name) {
                    scope.extend(fields.clone());
                }
                self.params(&t.params, &mut scope);
                self.record_body(&t.body, &scope);
            }
            Item::Struct(t) => {
                if let Some(fields) = self.members.get(&t.name.name) {
                    scope.extend(fields.clone());
                }
                for f in &t.fields {
                    if let Some(e) = &f.default {
                        let actual = self.expr(e, &scope);
                        self.fit(&self.type_of(&f.ty), &actual, e.span);
                    }
                }
                self.record_body(&t.body, &scope);
            }
            Item::Covergroup(group)
                if !matches!(group.trigger, Some(CoverTrigger::Hook { .. })) =>
            {
                let errors =
                    self.covergroup_bin_diagnostics(group, self.source, &[], &HashMap::new());
                self.errors.extend(errors);
            }
            Item::Relation(relation) if !self.sv_local_stores => {
                let clauses = match &relation.body {
                    RelationBody::Alias(expr) => std::slice::from_ref(expr),
                    RelationBody::Block(clauses) => clauses.as_slice(),
                };
                for clause in clauses {
                    if let Some(span) = relation_arithmetic_shift(clause) {
                        self.error("E_SCALAR", "`>>>` requires --integer-semantics sv".into(), span, None);
                    }
                }
            }
            Item::Const(_) => {} // Exact source folding already checked this initializer.
            Item::Package(p) => {
                let saved_constants = self.enter_constants(&p.name.name);
                let saved = self.globals.clone();
                if let Some(members) = self.members.get(&p.name.name) {
                    self.globals.extend(members.clone());
                }
                for item in &p.items {
                    self.item(item);
                }
                self.globals = saved;
                self.constants = saved_constants;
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
        let applies: Vec<_> = items.iter().filter_map(|m| match m {
            ComponentItem::Apply(a) => Some(a), _ => None,
        }).collect();
        if applies.is_empty() {
            self.component_inner(owner, params, items);
            return;
        }
        let saved = (self.globals.clone(), self.calls.clone(), self.members.clone(),
            self.extensions.clone(), self.active_packages.clone());
        for apply in applies {
            match crate::component_namespace::validate_component_apply(
                apply,
                self.source,
                |name| self.packages.get(name).map(Vec::as_slice),
                |name| self.components.contains_key(name),
            ) {
                Ok(()) => self.activate(apply),
                Err(error) => self.errors.push(Diagnostic {
                    code: if error.message.starts_with("unknown aspect package") {
                        "E_NAME"
                    } else {
                        "E_ASPECT"
                    },
                    message: error.message,
                    site: SourceSite::new(error.source, error.span),
                    declaration: None,
                }),
            }
        }
        self.component_inner(owner, params, items);
        (self.globals, self.calls, self.members, self.extensions, self.active_packages) = saved;
    }
    fn component_inner(&mut self, owner: &Ident, params: &[Param], items: &[ComponentItem]) {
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
                    self.check_covergroup_instance(&f.ty, &scope);
                    if let Some(e) = &f.default {
                        let actual = self.expr(e, &scope);
                        self.fit(&self.type_of(&f.ty), &actual, e.span);
                    }
                }
                ComponentItem::Hookable(f) => {
                    let mut local = scope.clone();
                    self.params(&f.params, &mut local);
                    self.body(&f.body, &local, &f.return_ty);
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
            let event_type = self.expr(callee, scope);
            let payload = if let Ty::Aggregate(_, types, _) = event_type {
                types.first().cloned().unwrap_or(Ty::Unknown)
            } else {
                Ty::Unknown
            };
            for arg in args {
                if let ExprKind::Ident(id) = arg_expr(arg).kind.as_ref() {
                    local.insert(id.name.clone(), payload.clone());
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
        let saved_locals = self.local_store_names.clone();
        let mut scope = parent.clone();
        for (i, stmt) in b.stmts.iter().enumerate() {
            self.source = b.stmt_source(i);
            self.stmt(stmt, &mut scope);
        }
        self.source = saved;
        self.local_store_names = saved_locals;
    }
    fn let_stmt(&mut self, l: &LetStmt, scope: &mut Scope, local_store: bool) {
        if let Some(t) = &l.ty {
            self.validate_type(t);
        }
        let actual = l
            .value
            .as_ref()
            .map(|e| self.expr(e, scope))
            .unwrap_or(Ty::Unknown);
        if let Some(t) = &l.ty {
            let span = l.value.as_ref().map(|e| e.span).unwrap_or(l.span);
            if local_store {
                self.fit_local(&self.type_of(t), &actual, span);
            } else {
                self.fit(&self.type_of(t), &actual, span);
            }
        } else if numeric::literal_only(&actual) {
            self.error(
                "E_SCALAR",
                "an untyped literal initializer needs an explicit scalar type".into(),
                l.span,
                None,
            );
        }
        if local_store {
            self.local_store_names.insert(l.name.name.clone());
        }
        scope.insert(
            l.name.name.clone(),
            l.ty.as_ref().map(|t| self.type_of(t)).unwrap_or(actual),
        );
    }
    fn args(&mut self, args: &[CallArg], scope: &Scope) -> Vec<Ty> {
        args.iter().map(|a| self.expr(arg_expr(a), scope)).collect()
    }
    fn stmt(&mut self, s: &Stmt, scope: &mut Scope) {
        match &s.kind {
            StmtKind::Let(l) => {
                if let Some(t) = &l.ty {
                    self.check_covergroup_instance(t, scope);
                }
                self.let_stmt(l, scope, true);
            }
            StmtKind::Expr(e) | StmtKind::Yield(e) | StmtKind::Release(e) => {
                self.expr(e, scope);
            }
            StmtKind::Return(e) => {
                if let Some(e) = e {
                    let actual = self.expr(e, scope);
                    if let Some(expected) = self.return_type.clone() {
                        self.fit(&expected, &actual, e.span);
                    }
                }
            }
            StmtKind::Assign { target, value } | StmtKind::Send { target, value } => {
                let expected = self.expr(target, scope);
                let actual = self.expr(value, scope);
                let local_store = matches!(&s.kind, StmtKind::Assign { .. })
                    && matches!(target.kind.as_ref(), ExprKind::Ident(id) if self.local_store_names.contains(&id.name));
                if local_store {
                    self.fit_local(&expected, &actual, value.span);
                } else {
                    self.fit(&expected, &actual, value.span);
                }
            }
            StmtKind::For(f) => {
                let iter_type = self.expr(&f.iter, scope);
                let mut local = scope.clone();
                let element = if let Ty::Aggregate(_, types, _) = iter_type {
                    types.first().cloned().unwrap_or(Ty::Unknown)
                } else {
                    Ty::Unknown
                };
                local.insert(f.var.name.clone(), element);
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
            ExprKind::Int(raw) => match fold_source_scalar(e, &self.constants, "") {
                Ok(v) => {
                    if let Some((width, _)) = raw.split_once('\'') {
                        width
                            .parse()
                            .ok()
                            .map(|w| Ty::Scalar(w, false))
                            .unwrap_or(Ty::Error)
                    } else {
                        Ty::Literal(v.exact)
                    }
                }
                Err(_) => Ty::Error,
            },
            ExprKind::Float(_) => Ty::Number,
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
                if self.in_constraint && !scope.contains_key("sum")
                    && matches!(callee.kind.as_ref(), ExprKind::Ident(id) if id.name == "sum")
                {
                    if let [CallArg::Expr(arg)] = args.as_slice() {
                        let list = if let ExprKind::Index { target, index } = arg.kind.as_ref() {
                            self.expr(index, scope);
                            if !matches!(index.kind.as_ref(), ExprKind::RangeLit { .. }) {
                                self.error("E_SUM", "constraint sum requires a list range".into(), index.span, None);
                            }
                            target
                        } else {
                            arg
                        };
                        match self.expr(list, scope) {
                            Ty::Unknown | Ty::Error => {}
                            Ty::Named(name) if matches!(name.as_str(), "list" | "List") => {}
                            _ => self.error("E_SUM", "constraint sum requires a list".into(), list.span, None),
                        }
                        return Ty::Unknown;
                    }
                }
                let mut receiver_type = None;
                if let ExprKind::Field { target, name } = callee.kind.as_ref() {
                    if matches!(name.name.as_str(), "trunc" | "zext" | "sext" | "resize") {
                        let base = self.expr(target, scope);
                        let width = args.first().filter(|_| args.len() == 1).and_then(|a| {
                            fold_source_scalar(arg_expr(a), &self.constants, "")
                                .ok()?
                                .exact
                                .to_u32()
                        });
                        let Some(width) =
                            width.filter(|w| *w > 0 && *w <= crate::MAX_WIDTH_METHOD_BITS)
                        else {
                            self.error(
                                "E_SCALAR",
                                "width method requires a constant width in 1..=1024".into(),
                                e.span,
                                None,
                            );
                            return Ty::Error;
                        };
                        if base == Ty::Error {
                            return Ty::Error;
                        }
                        if let Some((w, _)) = numeric::shape(&base) {
                            if !self.sv_local_stores && ((name.name == "trunc" && width >= w)
                                || (matches!(name.name.as_str(), "zext" | "sext") && width < w))
                            {
                                self.error(
                                    "E_SCALAR",
                                    format!(
                                        "wrong-direction .{}<{width}>() on a {w}-bit value",
                                        name.name
                                    ),
                                    e.span,
                                    None,
                                );
                                return Ty::Error;
                            }
                        }
                        return Ty::Scalar(
                            width,
                            name.name == "sext"
                                || (name.name == "resize"
                                    && numeric::shape(&base).is_some_and(|(_, signed)| signed)),
                        );
                    }
                    let receiver = self.expr(target, scope);
                    receiver_type = Some(receiver.clone());
                    if let Ty::Aggregate(kind, types, _) = &receiver {
                        if matches!(kind.as_str(), "Queue" | "TSeq" | "Vec") {
                            if name.name == "push" {
                                let actual = self.args(args, scope);
                                if let Some(expected) = types.first() {
                                    for (arg, value) in args.iter().zip(actual) {
                                        self.fit(expected, &value, arg_expr(arg).span);
                                    }
                                }
                                return Ty::Unknown;
                            }
                            if matches!(name.name.as_str(), "front" | "pop" | "back") {
                                self.args(args, scope);
                                return types.first().cloned().unwrap_or(Ty::Unknown);
                            }
                            if matches!(name.name.as_str(), "size" | "length") {
                                self.args(args, scope);
                                return Ty::Number;
                            }
                        }
                    }
                }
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
                    ExprKind::Field { target: _, name } => {
                        match receiver_type.unwrap_or(Ty::Unknown) {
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
                        }
                    }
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
                            if p.ty.is_some() {
                                let expected = sig.param_types[index].clone();
                                if self.variant_mismatch(&expected, &actual) {
                                    self.error("E_VARIANT", "component values with different active aspects cannot cross scopes".into(), arg_expr(a).span, Some(sig.site));
                                } else if let Some(message) = numeric::store(&expected, &actual) {
                                    self.error(
                                        "E_ARGUMENT_TYPE",
                                        format!("argument `{}` to `{key}`: {message}", p.name.name),
                                        arg_expr(a).span,
                                        Some(sig.site),
                                    );
                                } else if incompatible(&expected, &actual) {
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
                if self.sv_constraint {
                    // The typed constraint resolver applies widths and sign
                    // after this name/shape walk.
                    return Ty::Unknown;
                }
                if *op == BinaryOp::Ashr {
                    if !self.sv_local_stores {
                        self.error("E_SCALAR", "`>>>` requires --integer-semantics sv".into(), e.span, None);
                        return Ty::Error;
                    }
                    // The source resolver handles literal widths, context,
                    // and full-width counts without legacy constant folding.
                    return match a {
                        Ty::Scalar(..) | Ty::Error => a,
                        _ => Ty::Unknown,
                    };
                }
                match numeric::binary(*op, a, b) {
                    Ok(t) => t,
                    Err(message) => {
                        self.error("E_SCALAR", message, e.span, None);
                        Ty::Error
                    }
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
            ExprKind::Unary { op, expr } => {
                let t = self.expr(expr, scope);
                if self.sv_constraint {
                    return Ty::Unknown;
                }
                // A negated sized literal is a signed literal value, unlike
                // negation of an unsigned variable (which keeps its type).
                let mut operand = expr;
                while let ExprKind::Paren(inner) = operand.kind.as_ref() {
                    operand = inner;
                }
                if *op == UnaryOp::Neg && matches!(operand.kind.as_ref(), ExprKind::Int(_)) {
                    if let Ty::Scalar(width, _) = t {
                        if let Ok(value) = fold_source_scalar(operand, &self.constants, "") {
                            let result = Ty::Scalar(width, true);
                            if let Some(message) =
                                numeric::store(&result, &Ty::Literal(value.exact.neg()))
                            {
                                self.error("E_SCALAR", message, e.span, None);
                                return Ty::Error;
                            }
                            return result;
                        }
                    }
                }
                numeric::unary(*op, t)
            }
            ExprKind::Ref(expr)
            | ExprKind::Paren(expr)
            | ExprKind::ForkCall { call: expr }
            | ExprKind::NamedArg { value: expr, .. } => self.expr(expr, scope),
            ExprKind::HashHash { expr, count } | ExprKind::SeqRepeat { expr, count } => {
                self.count(count, scope);
                self.expr(expr, scope)
            }
            ExprKind::Cast { expr, ty: t } => {
                self.validate_type(t);
                self.expr(expr, scope);
                self.type_of(t)
            }
            ExprKind::Index { target, index } => {
                let t = self.expr(target, scope);
                self.expr(index, scope);
                match t {
                    Ty::Aggregate(_, ts, _) => ts.first().cloned().unwrap_or(Ty::Unknown),
                    Ty::Scalar(_, _) => Ty::Scalar(1, false),
                    _ => Ty::Unknown,
                }
            }
            ExprKind::BitSlice { target, hi, lo } => {
                self.expr(target, scope);
                self.expr(hi, scope);
                self.expr(lo, scope);
                match (
                    fold_source_scalar(hi, &self.constants, "").ok(),
                    fold_source_scalar(lo, &self.constants, "").ok(),
                ) {
                    (Some(h), Some(l)) => h
                        .exact
                        .to_u32()
                        .zip(l.exact.to_u32())
                        .and_then(|(h, l)| h.checked_sub(l)?.checked_add(1))
                        .map(|w| Ty::Scalar(w, false))
                        .unwrap_or(Ty::Unknown),
                    _ => Ty::Unknown,
                }
            }
            ExprKind::Ternary {
                cond,
                then_branch,
                else_branch,
            } => {
                self.expr(cond, scope);
                let a = self.expr(then_branch, scope);
                let b = self.expr(else_branch, scope);
                if a == Ty::Error || b == Ty::Error {
                    Ty::Error
                } else if self.sv_constraint {
                    Ty::Unknown
                } else if let Err(message) = numeric::binary(BinaryOp::Eq, a.clone(), b.clone()) {
                    self.error(
                        "E_SCALAR",
                        format!("incompatible arms of a conditional: {message}"),
                        e.span,
                        None,
                    );
                    Ty::Error
                } else {
                    Ty::Choice(Box::new(a), Box::new(b))
                }
            }
            ExprKind::SetLit(es)
            | ExprKind::SystemCall { args: es, .. }
            | ExprKind::SolveOrder { args: es } => {
                for e in es {
                    self.expr(e, scope);
                }
                Ty::Unknown
            }
            ExprKind::RangeLit { lo, hi, .. } => {
                for e in [lo, hi].into_iter().flatten() {
                    self.expr(e, scope);
                }
                Ty::Unknown
            }
            ExprKind::StructLit { ty: t, fields } => {
                let result = self.type_of(t);
                for f in fields {
                    let actual = self.expr(&f.value, scope);
                    if let Ty::Named(name) = &result {
                        if let Some(expected) = self
                            .members
                            .get(name)
                            .and_then(|m| m.get(&f.name.name))
                            .cloned()
                        {
                            self.fit(&expected, &actual, f.value.span);
                        }
                    }
                }
                result
            }
            ExprKind::Membership { expr, set } => {
                let expected = self.expr(expr, scope);
                self.membership_bounds(&expected, set, scope);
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
                let iter_type = self.expr(iter, scope);
                let mut local = scope.clone();
                let element = if let Ty::Aggregate(_, types, _) = iter_type {
                    types.first().cloned().unwrap_or(Ty::Unknown)
                } else {
                    Ty::Unknown
                };
                local.insert(var.name.clone(), element);
                for e in body {
                    self.expr(e, &local);
                }
                Ty::Unknown
            }
            ExprKind::Time(_) | ExprKind::ImplicitSelf => Ty::Unknown,
        }
    }
}
// Relation declarations are type-checked through their calls, but the legacy
// mode gate also applies to the syntax in an unused relation.
fn relation_arithmetic_shift(expr: &Expr) -> Option<Span> {
    let find = relation_arithmetic_shift;
    match expr.kind.as_ref() {
        ExprKind::Binary {
            op: BinaryOp::Ashr, ..
        } => Some(expr.span),
        ExprKind::Binary { lhs, rhs, .. } => find(lhs).or_else(|| find(rhs)),
        ExprKind::Paren(inner)
        | ExprKind::Unary { expr: inner, .. }
        | ExprKind::Cast { expr: inner, .. }
        | ExprKind::Field { target: inner, .. } => find(inner),
        ExprKind::Index { target, index } => find(target).or_else(|| find(index)),
        ExprKind::BitSlice { target, hi, lo } => {
            find(target).or_else(|| find(hi)).or_else(|| find(lo))
        }
        ExprKind::Call { callee, args } => {
            find(callee).or_else(|| args.iter().find_map(|a| find(arg_expr(a))))
        }
        ExprKind::Ternary {
            cond,
            then_branch,
            else_branch,
        } => find(cond)
            .or_else(|| find(then_branch))
            .or_else(|| find(else_branch)),
        ExprKind::Membership { expr, set } => find(expr).or_else(|| find(set)),
        ExprKind::SetLit(items) => items.iter().find_map(find),
        ExprKind::RangeLit { lo, hi, .. } => lo
            .as_ref()
            .and_then(find)
            .or_else(|| hi.as_ref().and_then(find)),
        ExprKind::SoftConstraint(soft) => {
            find(&soft.expr).or_else(|| soft.weight.as_ref().and_then(find))
        }
        ExprKind::ForEachConstraint { iter, body, .. } => {
            find(iter).or_else(|| body.iter().find_map(find))
        }
        ExprKind::DistDirective { target, entries } => find(target).or_else(|| {
            entries
                .iter()
                .find_map(|e| find(&e.value).or_else(|| find(&e.weight)))
        }),
        ExprKind::SolveOrder { args } | ExprKind::SystemCall { args, .. } => {
            args.iter().find_map(find)
        }
        _ => None,
    }
}

fn arg_expr(a: &CallArg) -> &Expr {
    match a {
        CallArg::Expr(e) | CallArg::Named { value: e, .. } => e,
    }
}
fn incompatible(a: &Ty, b: &Ty) -> bool {
    if let Ty::Choice(x, y) = b {
        return incompatible(a, x) || incompatible(a, y);
    }
    if matches!(a, Ty::Number) && numeric::shape(b).is_some() {
        return false;
    }
    if matches!(a, Ty::Scalar(_, _) | Ty::Literal(_) | Ty::Bool)
        && matches!(b, Ty::Scalar(_, _) | Ty::Literal(_) | Ty::Bool | Ty::Number)
    {
        return numeric::store(a, b).is_some();
    }
    if let (Ty::Aggregate(ak, at, ad), Ty::Aggregate(bk, bt, bd)) = (a, b) {
        return ak != bk
            || at.len() != bt.len()
            || at
                .iter()
                .zip(bt)
                .any(|(a, b)| incompatible(a, b) || incompatible(b, a))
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
            | "past"
            | "rose"
            | "fell"
            | "stable"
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
