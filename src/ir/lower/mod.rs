//! AST → TB-IR lowering (docs/tb-ir-design.md §"AST → IR lowering rules").
//!
//! MVP scope: classic-form and impl-for testbench-bound tests with a
//! single DUT, declared clocks, and the core statement subset (DUT
//! port read/write, `let`/assign, `log`/`logf`, inline `assert ...
//! else fail`, `fail`, `wait N cycles`, `wait until` in its single
//! and `all of` forms with optional `timeout`, `if`/`for`/`while`/
//! `repeat`/`loop`/`break`/`continue`). Constructs outside the implemented
//! surface are rejected with a precise `LowerError::NotImplemented` or
//! `LowerError::Invalid` classification — lowering never silently
//! mis-lowers, and the retired v1 backend is not presented as a fallback.

/// The widest scalar that is still a builtin C++ integer type.
/// Past this, `local_scalar_cty` renders the value as
/// `harc_rt::HarcWide<N>` — a struct, whose operator set is what a
/// binary expression on it can use, and whose conversions are what a
/// `connect` bridge can carry. Named here rather than imported from
/// codegen so lowering does not depend on the emitter, and kept in
/// step with `wide_scalar_words`.
///
/// It lived on `FuncBuilder` until the `connect` payload-width rule
/// needed it too. Every site in `lower` shares it now —
/// `exprs.rs::wide_scalar_words`, `exprs.rs::cast_relabel_width`,
/// `stmts.rs::reject_wide_narrowing_into` and
/// `components_impl.rs::scalar_storage_rank`. Three of those had
/// hand-rolled the boundary, two with the same `div_ceil(32)` beside
/// it — and "every site shares it now" was written one commit before
/// `cast_relabel_width` turned up still holding its own copy.
///
/// `codegen/tbir/mod.rs` still spells 128 itself, in FOUR places:
/// `wide_scalar_words` and three cast/decl sites. (An earlier version
/// of this comment said three; the `w <= 128` at `mod.rs:1579` was
/// missed — a small demonstration of why counting copies by hand is
/// not a substitute for sharing one.) Those are NOT folded in here:
/// lowering deliberately does not depend on the emitter, which is the
/// reason this constant exists rather than an import. It is a real
/// remaining duplication, and the rule it duplicates is the one
/// `scalar_storage_rank` is defined against, so a move on the codegen
/// side would make the `connect` rule stale with no compile error.
pub(crate) const BUILTIN_SCALAR_BITS: u32 = 128;

mod addrmap;
mod bus;
pub(crate) mod components;
pub(crate) use components::endpoint_label;
mod control;
pub(crate) mod covergroups;
mod exprs;
pub(crate) use exprs::cast_relabel_width;
pub(crate) use exprs::parse_int_literal;
pub(crate) use exprs::untyped_literal_exact;
pub(crate) mod helpers;
mod records;
mod regblock;
mod scoreboards;
mod stmts;
pub(crate) mod sv_constants;
mod transactors;
mod tseqs;

use crate::ast::{
    AddrmapDecl, Block, BuiltinTy, BusDecl, CallArg, ClockDecl, ComponentDecl, ComponentItem,
    ExprKind, HookableMethod, Item, OnPhase, ScopeDecl, SourceFile, SourceId, SourceSite,
    Stmt as AstStmt, StmtKind, TestDecl, TestItem, TransactorMode, TypeExpr,
};
use crate::exact_int::ExactInt;
use crate::ir::{
    self, BasicBlock, BlockId, ClockSpec, ComponentSchema, ConstraintRef, ConstraintSite,
    CovgroupId, CovgroupSchema, FunctionId, FunctionKind, IrType, LocalId, ProbeId, ProbeSchema,
    RecordId, RecordSchema, RegblockId, ScoreboardId, ScoreboardSchema, TbFunction, TbProgram,
    Terminator, TestSchema, TestbenchId, TestbenchMethodSchema, TestbenchSchema, TestbenchTypeId,
    TestbenchTypeSchema, TransactorId, TransactorSchema, TypedLocal, TypedParam,
};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::rc::Rc;

#[derive(Debug, Clone)]
pub enum LowerError {
    /// The construct is outside the TB-IR MVP subset, but the legacy v1
    /// emitter implements it — so `--codegen v1` is a real escape hatch.
    Unsupported { construct: String, detail: String },
    /// No backend implements the construct. `--codegen v1` is NOT an
    /// escape hatch here: it rejects the construct, emits C++ that does
    /// not compile, or silently mis-lowers it. Naming v1 in the
    /// diagnostic would send the user down a dead end, so this variant
    /// says what v1 actually does instead.
    NotImplemented {
        construct: String,
        detail: String,
        v1: V1Status,
    },
    /// Structurally invalid input — a program error under every
    /// backend (v1 either rejects it too or silently mis-evaluates
    /// it), never a TB-IR subset gap, so no `--codegen v1` suggestion.
    Invalid(String),
    /// A reachable access to an explicit component handle before binding.
    UnboundComponentRef(String),
}

/// What `--codegen v1` does with a construct TB-IR does not implement.
/// Each value is a claim about observed v1 behavior, not a guess — see
/// the call sites for which one applies where.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum V1Status {
    /// v1 raises its own error ("statement/expression not supported in
    /// v0 cpp_tb").
    Rejects,
    /// v1 emits C++ that does not compile (an out-of-scope symbol, a
    /// call to a function it never defines).
    EmitsUncompilable,
    /// v1 emits code that compiles but does not mean what the source
    /// says — the worst outcome, and the reason TB-IR refuses rather
    /// than matching it.
    SilentlyMisLowers,
    /// v1 never validates the declaration itself: it ignores the construct
    /// while its owner is unreachable, but fails once that owner is
    /// instantiated. This is not a usable backend fallback.
    ReachabilityDependent,
    /// v1 implements this particular source shape, but it is a retired
    /// backend and is no longer offered as an escape hatch for a missing
    /// TB-IR feature.
    WorksButRetired,
    /// v1's behavior depends on control-flow reachability or runtime
    /// re-entry: some instances happen to run, while neighboring shapes
    /// hang, recurse, or fail to compile. It is not a dependable fallback.
    Unreliable,
}

impl V1Status {
    fn clause(self) -> &'static str {
        match self {
            V1Status::Rejects => "`--codegen v1` does not implement it either",
            V1Status::EmitsUncompilable => {
                "`--codegen v1` accepts it but emits C++ that does not compile"
            }
            V1Status::SilentlyMisLowers => {
                "`--codegen v1` accepts it but silently emits something else"
            }
            V1Status::ReachabilityDependent => {
                "`--codegen v1` only ignores it while its owner is unreachable and fails once the owner is instantiated"
            }
            V1Status::WorksButRetired => {
                "the retired `--codegen v1` backend implemented this shape, but is no longer a supported fallback"
            }
            V1Status::Unreliable => {
                "the retired `--codegen v1` backend is control-flow/runtime dependent for this shape and is not a reliable fallback"
            }
        }
    }
}

impl std::fmt::Display for LowerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LowerError::Unsupported { construct, detail } => {
                write!(f, "TB-IR lowering does not support {construct} yet")?;
                if !detail.is_empty() {
                    write!(f, " ({detail})")?;
                }
                write!(f, "; re-run with `--codegen v1`")
            }
            LowerError::NotImplemented {
                construct,
                detail,
                v1,
            } => {
                write!(f, "HARC does not implement {construct} yet")?;
                if !detail.is_empty() {
                    write!(f, " ({detail})")?;
                }
                write!(f, "; {}", v1.clause())
            }
            LowerError::Invalid(msg) | LowerError::UnboundComponentRef(msg) => write!(f, "{msg}"),
        }
    }
}

impl std::error::Error for LowerError {}

#[derive(Debug, thiserror::Error, miette::Diagnostic)]
#[error("{error}")]
pub struct LowerDiagnostic {
    error: LowerError,
    source_id: SourceId,
    #[label("lowering failed here")]
    span: Option<miette::SourceSpan>,
}

impl LowerDiagnostic {
    pub fn error(&self) -> &LowerError {
        &self.error
    }

    pub fn source_id(&self) -> SourceId {
        self.source_id
    }
}

#[derive(Clone, Default)]
pub(crate) struct LowerDiagnosticRecorder(Rc<Cell<Option<(SourceId, crate::lexer::Span)>>>);

impl LowerDiagnosticRecorder {
    fn record(&self, source_id: SourceId, span: crate::lexer::Span) {
        // An empty span locates nothing (`finish` drops it), so it must not
        // claim the slot ahead of an enclosing construct's real span.
        if span.end > span.start && self.0.get().is_none() {
            self.0.set(Some((source_id, span)));
        }
    }

    fn finish(&self, error: LowerError) -> LowerDiagnostic {
        let (source_id, span) = self.0.get().unwrap_or_default();
        LowerDiagnostic {
            error,
            source_id,
            span: (span.end > span.start).then(|| crate::diagnostics::span_to_source_span(span)),
        }
    }
}

/// A construct the current backend does not implement. `v1` records the
/// measured legacy behavior without presenting the retired backend as an
/// escape hatch.
pub(crate) fn not_implemented(
    construct: &str,
    detail: impl Into<String>,
    v1: V1Status,
) -> LowerError {
    LowerError::NotImplemented {
        construct: construct.to_string(),
        detail: detail.into(),
        v1,
    }
}

/// Program-wide accumulators shared by reference across every function
/// lowered for one program, so the handles they mint are globally-unique
/// indices. Drained into the matching `TbProgram` fields at the end of
/// `lower_program`.
#[derive(Debug, Default)]
pub(crate) struct SideTables {
    /// One entry per lowered `randomize` site; the index is the
    /// `Terminator::Randomize` `ConstraintRef`.
    pub constraint_sites: Vec<ConstraintSite>,
    /// One entry per lowered concurrent `assert`/`assume`; the index is
    /// the `Stmt::PropertyCheck` id.
    pub property_checks: Vec<ir::PropertyCheckSchema>,
    /// One entry per lowered `cover` statement; the index is the
    /// `Stmt::CoverCheck` id.
    pub cover_checks: Vec<ir::CoverCheckSchema>,
    /// One entry per lowered statement-position `on` handler; the index
    /// is the `Stmt::CycleHandler` id. Each `function` field holds an
    /// index into `pending_functions` until `lower_program` drains both.
    pub cycle_handlers: Vec<ir::CycleHandlerSchema>,
    /// Function bodies lowered OUT OF LINE from the statement stream —
    /// today, statement-position `on` handler bodies. A handler is
    /// discovered mid-body, where no `FunctionId` can be reserved (the
    /// builder does not see `TbProgram::functions`), so the body parks
    /// here with its slot index as a placeholder id and `lower_program`
    /// assigns real ids once every source-order function is pushed.
    pub pending_functions: Vec<TbFunction>,
    /// Owner-local identity sources for statement-owned callback sites.
    /// Separating run/check bodies by stable test name prevents unrelated
    /// tests from renumbering each other's callback artifacts.
    pub next_test_hook_site: BTreeMap<ir::TestHookSiteOwner, u32>,
    synchronous_callbacks: Vec<SynchronousCallbackSite>,
}

#[derive(Debug, Clone, Copy)]
enum SynchronousCallbackKind {
    StatementCycle,
    TestbenchPeriodic,
    TestbenchCycle,
    ComponentPeriodic,
    ComponentCycle,
    ComponentWatchdog,
}

impl SynchronousCallbackKind {
    fn label(self) -> &'static str {
        match self {
            Self::StatementCycle => "statement-position cycle handler",
            Self::TestbenchPeriodic => "testbench periodic service",
            Self::TestbenchCycle => "testbench cycle-trigger service",
            Self::ComponentPeriodic => "component periodic handler",
            Self::ComponentCycle => "component cycle-trigger handler",
            Self::ComponentWatchdog => "component watchdog",
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct SynchronousCallbackSite {
    function: FunctionId,
    pending: bool,
    kind: SynchronousCallbackKind,
    source_id: SourceId,
    span: crate::lexer::Span,
}

impl SideTables {
    /// Move every parked out-of-line function into `prog.functions`,
    /// assigning dense ids, and rewrite the placeholder ids the
    /// referencing schemas carry. Call once, after all source-order
    /// functions are pushed.
    fn drain_pending_functions(&mut self, prog: &mut TbProgram) {
        let base = prog.functions.len() as u32;
        for (i, mut f) in std::mem::take(&mut self.pending_functions)
            .into_iter()
            .enumerate()
        {
            f.id = FunctionId(base + i as u32);
            prog.functions.push(f);
        }
        for h in &mut self.cycle_handlers {
            h.function = FunctionId(base + h.function.0);
        }
        for callback in &mut self.synchronous_callbacks {
            if callback.pending {
                callback.function = FunctionId(base + callback.function.0);
                callback.pending = false;
            }
        }
        // Subscription statements carry their handler's placeholder id
        // inline in a function body rather than in a schema, so the
        // rewrite is a walk over every body — including the ones just
        // pushed, since an `on` handler may itself subscribe.
        for f in &mut prog.functions {
            for b in &mut f.blocks {
                for s in &mut b.stmts {
                    match s {
                        ir::Stmt::EventSubscribe { handler, .. }
                        | ir::Stmt::MethodHookSubscribe { handler, .. } => {
                            *handler = FunctionId(base + handler.0);
                        }
                        _ => {}
                    }
                }
            }
        }
    }
}

/// Provenance of a folded file-scope constant. A typed declaration keeps its
/// exact IR scalar type; intentionally untyped constants and enum variants
/// remain distinguishable because their width policy is different at value
/// use sites.
#[derive(Clone)]
pub(crate) enum ConstProvenance {
    Typed(IrType),
    Untyped,
    UntypedBool,
    EnumVariant,
}

/// A folded file-scope constant. `exact` is its exact value (constants are
/// evaluated at their ARCH result width, like runtime values, so a 65-bit
/// difference keeps its carry); `bits` is the low 64 bits of its
/// two's-complement pattern, the view scalar consumers (lengths, indices,
/// solver literals) use. `width` is the ARCH result width of a value built
/// from typed operands, or the declared width of a typed constant; `None`
/// for an untyped literal value, whose width is the bits of its value.
#[derive(Clone)]
pub(crate) struct ConstVal {
    pub(crate) bits: u64,
    pub(crate) exact: ExactInt,
    pub(crate) width: Option<u32>,
    pub(crate) signed: bool,
    pub(crate) provenance: ConstProvenance,
}

impl ConstVal {
    fn from_exact(
        exact: ExactInt,
        width: Option<u32>,
        signed: bool,
        provenance: ConstProvenance,
    ) -> Self {
        Self {
            bits: exact.low_u64(),
            exact,
            width,
            signed,
            provenance,
        }
    }

    pub(crate) fn untyped(bits: u64, signed: bool) -> Self {
        Self::from_exact(
            ExactInt::from_bits(bits, signed),
            None,
            signed,
            ConstProvenance::Untyped,
        )
    }

    pub(crate) fn typed(bits: u64, ty: IrType) -> Self {
        let signed = matches!(ty, IrType::SInt(_));
        let width = match ty {
            IrType::UInt(w) | IrType::SInt(w) => w,
            _ => None,
        };
        Self::from_exact(
            ExactInt::from_bits(bits, signed),
            width,
            signed,
            ConstProvenance::Typed(ty),
        )
    }

    pub(crate) fn enum_variant(bits: u64) -> Self {
        Self::from_exact(
            ExactInt::from_bits(bits, true),
            None,
            true,
            ConstProvenance::EnumVariant,
        )
    }

    fn boolean(value: bool) -> Self {
        Self::from_exact(
            ExactInt::from_bits(value as u64, true),
            None,
            true,
            ConstProvenance::UntypedBool,
        )
    }

    /// The ARCH operand width of this value inside a constant expression:
    /// a typed value's width, or the bits of an untyped literal value.
    fn operand_width(&self) -> u32 {
        self.width.unwrap_or_else(|| self.exact.literal_width())
    }

    /// Whether the value adapts to its peer like an untyped literal (an
    /// untyped constant contributes its value's bits, spec D2).
    fn is_literal(&self) -> bool {
        self.width.is_none() && !self.is_boolean_kind()
    }

    pub(crate) fn is_boolean_kind(&self) -> bool {
        matches!(
            self.provenance,
            ConstProvenance::Typed(IrType::Bool) | ConstProvenance::UntypedBool
        )
    }

    pub(crate) fn value_type(&self) -> IrType {
        match &self.provenance {
            ConstProvenance::Typed(ty) => ty.clone(),
            ConstProvenance::Untyped
            | ConstProvenance::UntypedBool
            | ConstProvenance::EnumVariant => {
                if self.signed {
                    IrType::SInt(None)
                } else {
                    IrType::UInt(None)
                }
            }
        }
    }

    fn declared_width(&self) -> Option<u32> {
        match &self.provenance {
            ConstProvenance::Typed(IrType::UInt(width) | IrType::SInt(width)) => *width,
            ConstProvenance::Typed(IrType::Bool) => Some(1),
            _ => None,
        }
    }

    pub(crate) fn is_negative(&self) -> bool {
        self.exact.is_negative()
    }
}

/// A const-initializer fold failure (issue #521): `Unsupported` is a
/// construct outside the constant-expression subset, while `Invalid` is a
/// well-formed constant expression whose evaluation is illegal — division by
/// zero, an out-of-range shift, an unknown or cyclic constant reference, or a
/// value that violates the declared width. Callers classify the former using
/// measured legacy behavior; the latter is a program error under every
/// backend (v1 would hit C++ UB or silently mis-evaluate), so it surfaces as
/// `LowerError::Invalid` with a precise diagnostic.
pub(crate) enum ConstFoldErr {
    Unsupported(String),
    Invalid(String),
}

use ConstFoldErr::Invalid as FoldInvalid;

/// Best-effort width of a wrapping operator's operand inside a `const`
/// initializer: a literal is self-sized to its minimum unsigned width, an
/// `as uint<W>`-family cast carries W, parens recurse. Everything else —
/// notably a reference to another `const`, whose declared type the fold
/// table does not carry — is unknown.
///
/// Deliberately the same shape as v1's `wrap_operand_width`, so the two
/// backends fold the same set of constant wraps.
fn const_operand_width(e: &crate::ast::Expr, consts: &HashMap<String, ConstVal>) -> Option<u32> {
    match &*e.kind {
        ExprKind::Paren(inner) => const_operand_width(inner, consts),
        // A nested wrap composes: `(1 +% 2) +% 3` masks at each step's own
        // operand width. v1's `wrap_operand_width` has this arm; without
        // it TB-IR rejected chains v1 folds.
        ExprKind::Binary {
            op:
                crate::ast::BinaryOp::AddWrap
                | crate::ast::BinaryOp::SubWrap
                | crate::ast::BinaryOp::MulWrap,
            lhs,
            rhs,
        } => Some(const_operand_width(lhs, consts)?.max(const_operand_width(rhs, consts)?)),
        ExprKind::Cast { ty, .. } => exprs::cast_relabel_width(ty),
        ExprKind::Ident(id) => consts.get(&id.name)?.declared_width(),
        ExprKind::Int(s) => {
            let v = exprs::parse_int_literal(s.as_str())?;
            Some(if v == 0 { 1 } else { 64 - v.leading_zeros() })
        }
        _ => None,
    }
}

/// The exact declared width of a constant shift's left operand, by the
/// runtime rule (`shift_declared_width` in `codegen/tbir/expr.rs`): a typed
/// constant, an `as` cast, `~` of one, `& | ^` of them (a width-less
/// literal takes the other side's width), or a nested shift. A literal, or
/// arithmetic, has none (it shifts in the 64-bit domain, like a
/// width-erased runtime value).
fn const_shift_declared_width(
    e: &crate::ast::Expr,
    consts: &HashMap<String, ConstVal>,
) -> Option<u32> {
    let is_int = |e: &crate::ast::Expr| {
        let mut e = e;
        while let ExprKind::Paren(inner) = &*e.kind {
            e = inner;
        }
        matches!(&*e.kind, ExprKind::Int(_))
    };
    match &*e.kind {
        ExprKind::Paren(inner) => const_shift_declared_width(inner, consts),
        ExprKind::Cast { ty, .. } => exprs::cast_relabel_width(ty),
        ExprKind::Unary {
            op: crate::ast::UnaryOp::BitNot,
            expr,
        } => const_shift_declared_width(expr, consts),
        ExprKind::Binary {
            op: crate::ast::BinaryOp::Shl | crate::ast::BinaryOp::Shr,
            lhs,
            ..
        } => const_shift_declared_width(lhs, consts),
        ExprKind::Binary {
            op: crate::ast::BinaryOp::BitAnd | crate::ast::BinaryOp::BitOr | crate::ast::BinaryOp::BitXor,
            lhs,
            rhs,
        } => match (is_int(lhs), is_int(rhs)) {
            (true, true) => None,
            (true, false) => const_shift_declared_width(rhs, consts),
            (false, true) => const_shift_declared_width(lhs, consts),
            (false, false) => Some(
                const_shift_declared_width(lhs, consts)?
                    .max(const_shift_declared_width(rhs, consts)?),
            ),
        },
        ExprKind::Ident(id) => match &consts.get(&id.name)?.provenance {
            ConstProvenance::Typed(IrType::UInt(Some(w)) | IrType::SInt(Some(w))) => Some(*w),
            _ => None,
        },
        _ => None,
    }
}

/// Declared signedness of a `const` initializer operand, for the
/// mixed-signedness rule (owner decision D1, R16 hunt 1): `Some` only for
/// an `as uint/sint<N>` cast, a reference to a TYPED constant, and
/// arithmetic over such operands. Untyped literals and untyped constants
/// have no declared signedness and adapt to their peer.
fn const_declared_signedness(
    e: &crate::ast::Expr,
    consts: &HashMap<String, ConstVal>,
) -> Option<bool> {
    // An untyped literal tree adapts to its peer unless it is negative,
    // which makes it a signed value (owner decision, R16 review).
    if let Some(value) = const_untyped_value(e, consts) {
        return (value < 0).then_some(true);
    }
    const_typed_signedness(e, consts)
}

/// The exact value of an untyped literal tree in a constant expression
/// (integer literals, untyped constants, `-`, `~`, and the arithmetic,
/// bitwise and shift operators over them); `None` when any leaf is typed or
/// the tree is not of that shape. Its sign decides D1 (a negative one is a
/// signed value), and it must fit the typed peer it adapts to.
fn const_untyped_exact(
    e: &crate::ast::Expr,
    consts: &HashMap<String, ConstVal>,
) -> Option<ExactInt> {
    use crate::ast::{BinaryOp, UnaryOp};
    match &*e.kind {
        ExprKind::Paren(inner) => const_untyped_exact(inner, consts),
        ExprKind::Int(text) => match exprs::parse_int_literal(text) {
            Some(v) => Some(ExactInt::from_bits(v, v <= i64::MAX as u64)),
            None => exprs::parse_wide_int_literal(text).map(|w| ExactInt::from_words(&w)),
        },
        ExprKind::Ident(id) => {
            let c = consts.get(&id.name)?;
            matches!(c.provenance, ConstProvenance::Untyped).then(|| c.exact.clone())
        }
        ExprKind::Unary {
            op: UnaryOp::Neg,
            expr,
        } => Some(const_untyped_exact(expr, consts)?.neg()),
        ExprKind::Unary {
            op: UnaryOp::BitNot,
            expr,
        } => Some(const_untyped_exact(expr, consts)?.not()),
        ExprKind::Binary { op, lhs, rhs } => {
            let (x, y) = (
                const_untyped_exact(lhs, consts)?,
                const_untyped_exact(rhs, consts)?,
            );
            Some(match op {
                BinaryOp::Add => x.add(&y),
                BinaryOp::Sub => x.sub(&y),
                BinaryOp::Mul => x.mul(&y),
                BinaryOp::Div => x.div_rem(&y)?.0,
                BinaryOp::Mod => x.div_rem(&y)?.1,
                BinaryOp::BitAnd => x.and(&y),
                BinaryOp::BitOr => x.or(&y),
                BinaryOp::BitXor => x.xor(&y),
                BinaryOp::Shl => x.shl(y.to_u32().filter(|n| *n <= crate::MAX_WIDTH_METHOD_BITS)?),
                BinaryOp::Shr => x.shr(y.to_u32()?),
                _ => return None,
            })
        }
        _ => None,
    }
}

fn const_untyped_value(e: &crate::ast::Expr, consts: &HashMap<String, ConstVal>) -> Option<i128> {
    const_untyped_exact(e, consts)?.to_i128()
}

/// Strict fit in a constant expression: an untyped literal operand (or
/// conditional arm) adapts to a typed peer only when its exact value fits
/// the peer's type.
fn const_reject_literal_misfit(
    what: &str,
    l: &crate::ast::Expr,
    r: &crate::ast::Expr,
    consts: &HashMap<String, ConstVal>,
) -> Result<(), ConstFoldErr> {
    for (lit, peer) in [(l, r), (r, l)] {
        let Some(v) = const_untyped_exact(lit, consts) else {
            continue;
        };
        if const_untyped_exact(peer, consts).is_some() {
            continue;
        }
        let (Some(signed), Some((w, true))) = (
            const_typed_signedness(peer, consts),
            const_arch_width(peer, consts, true),
        ) else {
            continue;
        };
        // `+ - *` widen per ARCH: the literal contributes its own value
        // bits and need only match the peer's signedness (D1 judges that).
        if ["`+`", "`-`", "`*`"]
            .iter()
            .any(|op| what == format!("operator {op}"))
        {
            continue;
        }
        if !v.fits(w, signed) {
            return Err(FoldInvalid(format!(
                "{what}: the untyped literal value {v} does not fit its operand's type {} in \
                 a constant expression. An untyped literal adapts to its peer only when its \
                 value fits — write a value that fits, or convert explicitly with `as sint<N>` \
                 / `as uint<N>`.",
                exprs::scalar_range_spelling(w, signed)
            )));
        }
    }
    Ok(())
}

fn const_typed_signedness(
    e: &crate::ast::Expr,
    consts: &HashMap<String, ConstVal>,
) -> Option<bool> {
    use crate::ast::{BinaryOp, BuiltinTy, TypeExpr, UnaryOp};
    let const_declared_signedness = const_typed_signedness;
    match &*e.kind {
        ExprKind::Paren(inner) => const_declared_signedness(inner, consts),
        ExprKind::Cast { ty, .. } => match ty {
            TypeExpr::Builtin {
                name: BuiltinTy::SInt | BuiltinTy::SIntCap,
                ..
            } => Some(true),
            TypeExpr::Builtin {
                name: BuiltinTy::UInt | BuiltinTy::UIntCap | BuiltinTy::Bits,
                ..
            } => Some(false),
            _ => None,
        },
        ExprKind::Ident(id) => match &consts.get(&id.name)?.provenance {
            ConstProvenance::Typed(IrType::SInt(_)) => Some(true),
            ConstProvenance::Typed(IrType::UInt(_)) => Some(false),
            _ => None,
        },
        ExprKind::Unary {
            op: UnaryOp::Neg | UnaryOp::BitNot,
            expr,
        } => const_declared_signedness(expr, consts),
        ExprKind::Binary {
            op: BinaryOp::Shl | BinaryOp::Shr,
            lhs,
            ..
        } => const_declared_signedness(lhs, consts),
        ExprKind::Binary {
            op:
                BinaryOp::Add
                | BinaryOp::Sub
                | BinaryOp::Mul
                | BinaryOp::Div
                | BinaryOp::Mod
                | BinaryOp::BitAnd
                | BinaryOp::BitOr
                | BinaryOp::BitXor,
            lhs,
            rhs,
        } => const_declared_signedness(lhs, consts).or(const_declared_signedness(rhs, consts)),
        ExprKind::Binary {
            op: BinaryOp::AddWrap | BinaryOp::SubWrap | BinaryOp::MulWrap,
            ..
        } => Some(false),
        _ => None,
    }
}

/// ARCH-style static width of a `const` initializer (owner decision D2):
/// `Some((width, typed))`, where `typed` is false for an untyped literal
/// tree (its width is the bits of its value). `None` when a leaf has no
/// declared width (an untyped constant reference, a call).
fn const_arch_width(
    e: &crate::ast::Expr,
    consts: &HashMap<String, ConstVal>,
    widen: bool,
) -> Option<(u32, bool)> {
    use crate::ast::BinaryOp;
    let const_arch_width = |e, consts| const_arch_width(e, consts, widen);
    match &*e.kind {
        ExprKind::Paren(inner) => const_arch_width(inner, consts),
        ExprKind::Int(s) => {
            let v = exprs::parse_int_literal(s.as_str())?;
            Some(((64 - v.leading_zeros()).max(1), false))
        }
        ExprKind::Cast { ty, .. } => exprs::cast_relabel_width(ty).map(|w| (w, true)),
        ExprKind::Ident(id) => consts.get(&id.name)?.declared_width().map(|w| (w, true)),
        ExprKind::Unary {
            op: crate::ast::UnaryOp::Neg | crate::ast::UnaryOp::BitNot,
            expr,
        } => const_arch_width(expr, consts),
        ExprKind::Binary { op, lhs, rhs } => {
            let (lw, lt) = const_arch_width(lhs, consts)?;
            if matches!(op, BinaryOp::Shl | BinaryOp::Shr) {
                return Some((lw, lt));
            }
            let (rw, rt) = const_arch_width(rhs, consts)?;
            let width = match op {
                BinaryOp::Add | BinaryOp::Sub if widen => lw.max(rw) + 1,
                BinaryOp::Mul if widen => lw + rw,
                BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul => lw.max(rw),
                BinaryOp::Div | BinaryOp::Mod => lw,
                BinaryOp::BitOr
                | BinaryOp::BitXor
                | BinaryOp::AddWrap
                | BinaryOp::SubWrap
                | BinaryOp::MulWrap => lw.max(rw),
                BinaryOp::BitAnd => lw.min(rw),
                _ => return None,
            };
            Some((width, lt || rt))
        }
        _ => None,
    }
}

/// Const-fold a file-scope `const` initializer expression, resolving
/// identifiers against `consts` (earlier `const` values and enum-
/// variant indices, both in source order; `self_name` is the constant
/// being defined, for cycle diagnostics). Evaluation is 64-bit two's-
/// complement with per-node signedness — integer literals are 64-bit
/// (HARC semantics; unlike C++'s 32-bit `int` literals), references
/// carry their declared signedness, and a binary op is signed only
/// when both operands are (C++'s usual-arithmetic-conversion rule at
/// rank 64, which is what v1's emitted `constexpr` initializers
/// evaluate under). Supports: integer literals, booleans, identifiers
/// (const/enum names), parentheses, `as uint/sint/bits<≤64>` relabel
/// casts, unary `-`/`~`/`!`/`not`, and the binary arithmetic
/// (`+ - * / %`), shift (`<< >>`), bitwise (`& | ^`), comparison, and
/// logical operators, and the wrapping `+% -% *%` spellings, which fold
/// at `max(W(lhs), W(rhs))` when both operand widths are statically
/// known (see `const_operand_width`) and are rejected when they are not.
pub(crate) fn fold_const(
    e: &crate::ast::Expr,
    consts: &HashMap<String, ConstVal>,
    self_name: &str,
) -> Result<ConstVal, ConstFoldErr> {
    // Constants fold exactly, but these callers (lengths, addresses,
    // bounds, field defaults) consume a 64-bit scalar, so a value outside
    // the 64-bit carrier stays outside their domain.
    let v = fold_const_inner(e, consts, self_name, None, &mut Vec::new())?;
    if !(v.exact.fits_i64() || v.exact.fits_u64()) {
        return Err(ConstFoldErr::Unsupported(format!(
            "the value {} is outside the 64-bit constant-evaluation domain",
            v.exact
        )));
    }
    Ok(v)
}

/// `fold_const` without the 64-bit domain gate: the exact value of a
/// `const` initializer, however wide.
pub(crate) fn fold_const_exact(
    e: &crate::ast::Expr,
    consts: &HashMap<String, ConstVal>,
    self_name: &str,
) -> Result<ConstVal, ConstFoldErr> {
    fold_const_inner(e, consts, self_name, None, &mut Vec::new())
}

/// Source scalar literals retain their declared width. Dimension expressions
/// use literal values without changing the backend constant evaluator's scope.
pub(crate) fn fold_source_scalar(
    e: &crate::ast::Expr,
    consts: &HashMap<String, ConstVal>,
    name: &str,
) -> Result<ConstVal, ConstFoldErr> {
    if let crate::ast::ExprKind::Int(s) = e.kind.as_ref() {
        if let Some((width, bits)) = exprs::parse_sized_int_literal_with_width(s) {
            return Ok(ConstVal::typed(bits, IrType::UInt(Some(width))));
        }
    }
    fold_const_exact(&sized_literals_as_values(e), consts, name)
}

/// Evaluate a source constant without constructing or validating backend IR.
pub(crate) fn fold_source_const(
    e: &crate::ast::Expr,
    consts: &HashMap<String, ConstVal>,
    name: &str,
    functions: &HashMap<String, crate::ast::FunctionDecl>,
) -> Result<ConstVal, ConstFoldErr> {
    let registry = helpers::HelperRegistry::for_source_constants(functions.values());
    // Constants treat sized literal spellings as values, matching the
    // existing constant declaration rules; procedural literals retain widths.
    let value = sized_literals_as_values(e);
    fold_const_with_helpers(&value, consts, name, &registry)
}

fn fold_const_with_helpers(
    e: &crate::ast::Expr,
    consts: &HashMap<String, ConstVal>,
    self_name: &str,
    helpers: &helpers::HelperRegistry<'_>,
) -> Result<ConstVal, ConstFoldErr> {
    fold_const_inner(e, consts, self_name, Some(helpers), &mut Vec::new())
}

fn const_expr_contains_call(e: &crate::ast::Expr) -> bool {
    match &*e.kind {
        ExprKind::Call { .. } => true,
        ExprKind::Paren(inner)
        | ExprKind::Unary { expr: inner, .. }
        | ExprKind::Cast { expr: inner, .. } => const_expr_contains_call(inner),
        ExprKind::Binary { lhs, rhs, .. } => {
            const_expr_contains_call(lhs) || const_expr_contains_call(rhs)
        }
        ExprKind::Ternary {
            cond,
            then_branch,
            else_branch,
        } => {
            const_expr_contains_call(cond)
                || const_expr_contains_call(then_branch)
                || const_expr_contains_call(else_branch)
        }
        _ => false,
    }
}

/// Whether a helper ABI type fits the constant evaluator's scalar,
/// 64-bit domain. Untyped parameters use the ordinary helper ABI's
/// scalar default; a return type must be explicit so a returned value
/// has the same meaning when the helper is called outside a `const`.
fn const_helper_scalar_type(ty: Option<&crate::ast::TypeExpr>, allow_untyped: bool) -> bool {
    use crate::ast::{BuiltinTy, TypeArg, TypeExpr};
    let Some(TypeExpr::Builtin { name, args, .. }) = ty else {
        return allow_untyped && ty.is_none();
    };
    match name {
        BuiltinTy::UInt
        | BuiltinTy::UIntCap
        | BuiltinTy::SInt
        | BuiltinTy::SIntCap
        | BuiltinTy::Bits => matches!(
            args.as_slice(),
            [TypeArg::Expr(width)]
                if matches!(&*width.kind, ExprKind::Int(text)
                    if text.replace('_', "").parse::<u32>().is_ok_and(|w| (1..=64).contains(&w)))
        ),
        BuiltinTy::Bool
        | BuiltinTy::BoolLower
        | BuiltinTy::Bit
        | BuiltinTy::Int
        | BuiltinTy::Time => args.is_empty(),
        _ => false,
    }
}

#[derive(Clone, Copy)]
struct ConstScalarShape {
    signed: bool,
    boolean: bool,
}

fn const_type_scalar_shape(ty: Option<&crate::ast::TypeExpr>) -> Option<ConstScalarShape> {
    use crate::ast::{BuiltinTy, TypeExpr};
    let Some(TypeExpr::Builtin { name, args, .. }) = ty else {
        return ty.is_none().then_some(ConstScalarShape {
            signed: true,
            boolean: false,
        });
    };
    match name {
        BuiltinTy::Bool | BuiltinTy::BoolLower | BuiltinTy::Bit if args.is_empty() => {
            Some(ConstScalarShape {
                signed: true,
                boolean: true,
            })
        }
        BuiltinTy::SInt | BuiltinTy::SIntCap => Some(ConstScalarShape {
            signed: true,
            boolean: false,
        }),
        BuiltinTy::UInt
        | BuiltinTy::UIntCap
        | BuiltinTy::Bits
        | BuiltinTy::Int
        | BuiltinTy::Time => Some(ConstScalarShape {
            signed: false,
            boolean: false,
        }),
        _ => None,
    }
}

fn validate_const_helper_call_contract(
    helper_name: &str,
    args: &[CallArg],
    params: &[crate::ast::Param],
) -> Result<(), ConstFoldErr> {
    if args.len() != params.len() {
        return Err(FoldInvalid(format!(
            "helper `{helper_name}` takes {} argument(s), call passes {}",
            params.len(),
            args.len()
        )));
    }
    let declared: Vec<&str> = params
        .iter()
        .map(|param| param.name.name.as_str())
        .collect();
    let mut unknown_name: Option<&str> = None;
    let mut misplaced: Option<(&str, usize, usize)> = None;
    for (index, arg) in args.iter().enumerate() {
        let CallArg::Named { name: written, .. } = arg else {
            continue;
        };
        if declared
            .get(index)
            .is_some_and(|name| *name == written.name)
        {
            continue;
        }
        if let Some(expected) = declared.iter().position(|name| *name == written.name) {
            misplaced.get_or_insert((written.name.as_str(), expected, index));
        } else {
            unknown_name.get_or_insert(written.name.as_str());
        }
    }
    if let Some((written, expected, found)) = misplaced {
        return Err(ConstFoldErr::Unsupported(format!(
            "`{written}` is parameter {} of helper `{helper_name}` but was written in position {}; argument names are dropped and values bind strictly by position",
            expected + 1,
            found + 1,
        )));
    }
    if let Some(written) = unknown_name {
        return Err(FoldInvalid(format!(
            "`{written}` names no parameter of helper `{helper_name}` (expected {})",
            declared
                .iter()
                .map(|name| format!("`{name}`"))
                .collect::<Vec<_>>()
                .join(", "),
        )));
    }
    Ok(())
}

/// Determine the scalar type participating in a constant conditional without
/// evaluating the expression. C++ type-checks both `?:` arms but evaluates
/// only the selected one; keeping those operations separate is what permits
/// `true ? 7 : (1 / 0)` while still applying mixed-signedness conversion.
fn const_expr_scalar_shape(
    e: &crate::ast::Expr,
    consts: &HashMap<String, ConstVal>,
    helpers: Option<&helpers::HelperRegistry<'_>>,
) -> Result<ConstScalarShape, ConstFoldErr> {
    use crate::ast::{BinaryOp, TypeExpr, UnaryOp};
    let common = |lhs: ConstScalarShape, rhs: ConstScalarShape| ConstScalarShape {
        signed: lhs.signed && rhs.signed,
        boolean: lhs.boolean && rhs.boolean,
    };
    match &*e.kind {
        ExprKind::Paren(inner) => const_expr_scalar_shape(inner, consts, helpers),
        ExprKind::Int(text) => match exprs::parse_int_literal(text) {
            Some(value) => Ok(ConstScalarShape {
                signed: value <= i64::MAX as u64,
                boolean: false,
            }),
            None if exprs::parse_wide_int_literal(text).is_some() => Ok(ConstScalarShape {
                signed: false,
                boolean: false,
            }),
            None => Err(ConstFoldErr::Unsupported(format!(
                "the integer literal `{text}` is not a constant integer"
            ))),
        },
        ExprKind::Bool(_) => Ok(ConstScalarShape {
            signed: true,
            boolean: true,
        }),
        ExprKind::Ident(id) => consts
            .get(&id.name)
            .map(|value| ConstScalarShape {
                signed: value.signed,
                boolean: value.is_boolean_kind(),
            })
            .ok_or_else(|| FoldInvalid(format!("references unknown constant `{}`", id.name))),
        ExprKind::Cast { expr, ty } => {
            // Casts do not evaluate their operand in an unselected arm,
            // but C++ still resolves and type-checks it.
            const_expr_scalar_shape(expr, consts, helpers)?;
            if exprs::cast_relabel_width(ty).is_none() {
                return Err(ConstFoldErr::Unsupported(
                    "`as` casts outside scalar uint/sint/bits in a constant expression".into(),
                ));
            };
            Ok(ConstScalarShape {
                signed: matches!(
                    ty,
                    TypeExpr::Builtin {
                        name: crate::ast::BuiltinTy::SInt | crate::ast::BuiltinTy::SIntCap,
                        ..
                    }
                ),
                boolean: false,
            })
        }
        ExprKind::Unary { op, expr } => {
            let shape = const_expr_scalar_shape(expr, consts, helpers)?;
            if matches!(op, UnaryOp::Not | UnaryOp::NotKw) {
                Ok(ConstScalarShape {
                    signed: true,
                    boolean: true,
                })
            } else {
                Ok(shape)
            }
        }
        ExprKind::Binary { op, lhs, rhs } => {
            if *op == BinaryOp::Ashr {
                return Err(FoldInvalid("`>>>` requires --integer-semantics sv".into()));
            }
            let lhs = const_expr_scalar_shape(lhs, consts, helpers)?;
            let rhs = const_expr_scalar_shape(rhs, consts, helpers)?;
            if matches!(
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
            ) {
                Ok(ConstScalarShape {
                    signed: true,
                    boolean: true,
                })
            } else if matches!(op, BinaryOp::Shl | BinaryOp::Shr) {
                Ok(lhs)
            } else if matches!(op, BinaryOp::AddWrap | BinaryOp::SubWrap | BinaryOp::MulWrap) {
                // Wrapping arithmetic is an unsigned low-width residue even
                // when both operands originate as signed literals. Keep this
                // in the shape pass so a surrounding constant ternary uses
                // the same common type as numeric folding.
                Ok(ConstScalarShape {
                    signed: false,
                    boolean: false,
                })
            } else {
                Ok(common(lhs, rhs))
            }
        }
        ExprKind::Ternary {
            then_branch,
            else_branch,
            ..
        } => Ok(common(
            const_expr_scalar_shape(then_branch, consts, helpers)?,
            const_expr_scalar_shape(else_branch, consts, helpers)?,
        )),
        ExprKind::Call { callee, args } => {
            let ExprKind::Ident(name) = &*callee.kind else {
                return Err(ConstFoldErr::Unsupported(
                    "only a direct pure-helper call has a scalar constant type".into(),
                ));
            };
            let Some(registry) = helpers else {
                return Err(ConstFoldErr::Unsupported(format!(
                    "the call to `{}` is not part of this constant-expression subset",
                    name.name
                )));
            };
            let Some(entry) = registry.get(&name.name) else {
                return Err(ConstFoldErr::Unsupported(format!(
                    "`{}` is not a declared pure helper",
                    name.name
                )));
            };
            if !entry.pure
                || !const_helper_scalar_type(entry.decl.return_ty.as_ref(), false)
                || entry
                    .decl
                    .params
                    .iter()
                    .any(|param| !const_helper_scalar_type(param.ty.as_ref(), true))
            {
                return Err(ConstFoldErr::Unsupported(format!(
                    "helper `{}` must be pure and use only scalar parameter and return types within the 64-bit constant-evaluation domain",
                    name.name
                )));
            }
            validate_const_helper_call_contract(&name.name, args, &entry.decl.params)?;
            for arg in args {
                let expr = match arg {
                    CallArg::Expr(expr) | CallArg::Named { value: expr, .. } => expr,
                };
                const_expr_scalar_shape(expr, consts, helpers)?;
            }
            const_type_scalar_shape(entry.decl.return_ty.as_ref()).ok_or_else(|| {
                ConstFoldErr::Unsupported(format!(
                    "helper `{}` has no scalar constant return type",
                    name.name
                ))
            })
        }
        _ => Err(ConstFoldErr::Unsupported(
            "expression has no scalar constant type".into(),
        )),
    }
}

/// Apply the scalar conversion used at an ordinary pure-helper ABI
/// boundary after validating the declared width. This differs from a
/// file-scope const declaration: helper slots emit untyped, `int`, and
/// `time` values as `uint64_t`, so signedness must not leak from the
/// caller or return expression into subsequent constant folding.
fn check_const_helper_abi_type(
    ty: Option<&crate::ast::TypeExpr>,
    value: ConstVal,
) -> Result<ConstVal, String> {
    use crate::ast::{BuiltinTy, TypeExpr};
    let value = check_const_decl_type(ty, value)?;
    // An untyped helper slot is a `uint64_t`; the value must fit it
    // (strict fit — no pattern is reinterpreted).
    let Some(TypeExpr::Builtin { name, .. }) = ty else {
        if !value.exact.fits(64, false) {
            return Err(format!(
                "value {} does not fit the helper's untyped slot (`uint64`, range 0..={})",
                value.exact,
                u64::MAX
            ));
        }
        return Ok(ConstVal::from_exact(
            value.exact,
            None,
            false,
            value.provenance,
        ));
    };
    let signed = match name {
        BuiltinTy::UInt
        | BuiltinTy::UIntCap
        | BuiltinTy::Bits
        | BuiltinTy::Int
        | BuiltinTy::Time
        | BuiltinTy::Bool
        | BuiltinTy::BoolLower
        | BuiltinTy::Bit => false,
        BuiltinTy::SInt | BuiltinTy::SIntCap => true,
        _ => return Ok(value),
    };
    // The value already fits the slot (strict fit), so no pattern is
    // reinterpreted at the helper ABI.
    Ok(ConstVal::from_exact(
        value.exact,
        value.width,
        signed,
        value.provenance,
    ))
}

fn fold_const_inner(
    e: &crate::ast::Expr,
    consts: &HashMap<String, ConstVal>,
    self_name: &str,
    helpers: Option<&helpers::HelperRegistry<'_>>,
    call_stack: &mut Vec<String>,
) -> Result<ConstVal, ConstFoldErr> {
    use crate::ast::{BinaryOp, TypeExpr, UnaryOp};
    // Preserve the source-level boolean result kind even though v1 stores
    // untyped constants in an integer carrier. Metadata such as an OOO tag
    // count must distinguish an integer expression from a boolean one.
    let boolean = |x: bool| Ok(ConstVal::boolean(x));
    match &*e.kind {
        ExprKind::Paren(inner) => fold_const_inner(inner, consts, self_name, helpers, call_stack),
        ExprKind::Int(s) => match exprs::parse_int_literal(s) {
            // Decimal literals above i64::MAX are unsigned, like C++.
            Some(v) => Ok(ConstVal::untyped(v, v <= i64::MAX as u64)),
            None => match exprs::parse_wide_int_literal(s) {
                Some(words) => Ok(ConstVal::from_exact(
                    ExactInt::from_words(&words),
                    None,
                    false,
                    ConstProvenance::Untyped,
                )),
                None => Err(ConstFoldErr::Unsupported(format!(
                    "the integer literal `{s}` is not a constant integer"
                ))),
            },
        },
        ExprKind::Bool(b) => boolean(*b),
        ExprKind::Ident(id) => match consts.get(&id.name) {
            Some(v) => Ok(match &v.provenance {
                // An untyped constant (or enum value) contributes its
                // value's bits, like a literal (spec D2).
                ConstProvenance::Untyped | ConstProvenance::EnumVariant => ConstVal {
                    width: None,
                    ..v.clone()
                },
                _ => v.clone(),
            }),
            None if id.name == self_name => Err(FoldInvalid(format!(
                "references itself — `const {self_name}` is a dependency cycle",
            ))),
            // The declaration-order caveat applies only when folding a
            // `const` INITIALIZER (`self_name` names it): those fold in
            // file order against a table still being built. Every other
            // caller — field defaults, addrmap/regblock addresses —
            // folds against the COMPLETE table, where a forward
            // reference resolves fine and an unknown name is simply
            // unknown. Saying otherwise sent users looking for an
            // ordering problem they did not have.
            None if self_name.is_empty() => Err(FoldInvalid(format!(
                "references `{}`, which is not a `const` or enum variant",
                id.name
            ))),
            None => Err(FoldInvalid(format!(
                "references `{}`, which is not an earlier `const` or enum variant \
                 (constants resolve in declaration order, so forward or cyclic \
                 references cannot be evaluated)",
                id.name
            ))),
        },
        // `expr as uint<W>` / `as sint<W>` / `as bits<W>` (W ≤ 64) is the
        // `W`-bit value of the operand's bit pattern — the same semantics
        // the runtime lowering gives casts (`cast_relabel_width`): `as
        // uint<W>` keeps the low `W` bits, `as sint<W>` keeps them and
        // sign-extends from bit `W - 1`.
        ExprKind::Cast { expr, ty } => {
            let Some(width) = exprs::cast_relabel_width(ty) else {
                return Err(ConstFoldErr::Unsupported(
                    "`as` casts outside scalar uint/sint/bits in a constant expression".into(),
                ));
            };
            let v = fold_const_inner(expr, consts, self_name, helpers, call_stack)?;
            let signed = matches!(
                ty,
                TypeExpr::Builtin {
                    name: crate::ast::BuiltinTy::SInt | crate::ast::BuiltinTy::SIntCap,
                    ..
                }
            );
            Ok(ConstVal::from_exact(
                v.exact.normalize(width, signed),
                Some(width),
                signed,
                ConstProvenance::Untyped,
            ))
        }
        ExprKind::Unary { op, expr } => {
            let v = fold_const_inner(expr, consts, self_name, helpers, call_stack)?;
            // A typed value is normalized at its width; an untyped literal is
            // an exact integer (negating one gives a negative, signed value).
            let finish = |exact: ExactInt, provenance| {
                Ok(match v.width {
                    Some(w) => ConstVal::from_exact(
                        exact.normalize(w, v.signed),
                        v.width,
                        v.signed,
                        provenance,
                    ),
                    None => {
                        let signed = v.signed || exact.is_negative();
                        ConstVal::from_exact(exact, None, signed, provenance)
                    }
                })
            };
            match op {
                UnaryOp::Neg => finish(v.exact.neg(), ConstProvenance::Untyped),
                UnaryOp::Not | UnaryOp::NotKw => boolean(v.exact.is_zero()),
                UnaryOp::BitNot if v.is_boolean_kind() => Ok(ConstVal::from_exact(
                    v.exact.not(),
                    None,
                    v.signed,
                    ConstProvenance::UntypedBool,
                )),
                UnaryOp::BitNot => finish(v.exact.not(), ConstProvenance::Untyped),
            }
        }
        ExprKind::Binary { op, lhs, rhs } => {
            if *op == BinaryOp::Ashr {
                return Err(FoldInvalid("`>>>` requires --integer-semantics sv".into()));
            }
            let a = fold_const_inner(lhs, consts, self_name, helpers, call_stack)?;
            // Logical operators are short-circuiting expressions. Validate the
            // RHS shape before deciding whether to evaluate it, so unresolved
            // names and unsupported forms still produce diagnostics while
            // arithmetic errors in an unreachable arm remain unobservable.
            if matches!(
                op,
                BinaryOp::AndAnd | BinaryOp::AndKw | BinaryOp::OrOr | BinaryOp::OrKw
            ) {
                const_expr_scalar_shape(rhs, consts, helpers)?;
                let lhs_true = !a.exact.is_zero();
                let short_circuits = match op {
                    BinaryOp::AndAnd | BinaryOp::AndKw => !lhs_true,
                    BinaryOp::OrOr | BinaryOp::OrKw => lhs_true,
                    _ => unreachable!(),
                };
                if short_circuits {
                    return boolean(matches!(op, BinaryOp::OrOr | BinaryOp::OrKw));
                }
            }
            let b = fold_const_inner(rhs, consts, self_name, helpers, call_stack)?;
            if !matches!(
                op,
                BinaryOp::Shl
                    | BinaryOp::Shr
                    | BinaryOp::AndAnd
                    | BinaryOp::AndKw
                    | BinaryOp::OrOr
                    | BinaryOp::OrKw
            ) {
                if let (Some(ls), Some(rs)) = (
                    const_declared_signedness(lhs, consts),
                    const_declared_signedness(rhs, consts),
                ) {
                    if ls != rs {
                        let side = |signed: bool| if signed { "signed" } else { "unsigned" };
                        return Err(FoldInvalid(format!(
                            "operator `{}` mixes signed and unsigned operands in a \
                                 constant expression (left is {}, right is {}). Signed and \
                                 unsigned values never combine implicitly — convert one \
                                 operand explicitly with `as sint<N>` or `as uint<N>`.",
                            crate::pretty::binary_op_str(*op),
                            side(ls),
                            side(rs),
                        )));
                    }
                }
            }
            if !matches!(
                op,
                BinaryOp::Shl
                    | BinaryOp::Shr
                    | BinaryOp::AndAnd
                    | BinaryOp::AndKw
                    | BinaryOp::OrOr
                    | BinaryOp::OrKw
                    | BinaryOp::AddWrap
                    | BinaryOp::SubWrap
                    | BinaryOp::MulWrap
            ) {
                const_reject_literal_misfit(
                    &format!("operator `{}`", crate::pretty::binary_op_str(*op)),
                    lhs,
                    rhs,
                    consts,
                )?;
            }
            let wrap_width = if matches!(
                op,
                BinaryOp::AddWrap | BinaryOp::SubWrap | BinaryOp::MulWrap
            ) {
                let (wl, wr) = (
                    const_operand_width(lhs, consts),
                    const_operand_width(rhs, consts),
                );
                let (Some(wl), Some(wr)) = (wl, wr) else {
                    return Err(FoldInvalid(format!(
                        "the wrapping `{}` operator needs both operands to have a \
                             statically known bit-width so its §2.4 mask is defined \
                             (left is {}, right is {}). Use an integer literal or an \
                             `as uint<N>` cast for the operand(s), or spell the mask \
                             explicitly with the plain operator.",
                        match op {
                            BinaryOp::SubWrap => "-%",
                            BinaryOp::MulWrap => "*%",
                            _ => "+%",
                        },
                        if wl.is_some() { "known" } else { "unknown" },
                        if wr.is_some() { "known" } else { "unknown" },
                    )));
                };
                Some(wl.max(wr))
            } else {
                None
            };
            // A shift keeps its left operand's declared width (the runtime
            // rule): a `<<` whose left operand is a typed constant or a cast
            // of `W < 64` bits drops the bits shifted past `W`.
            let shl_width = matches!(op, BinaryOp::Shl)
                .then(|| const_shift_declared_width(lhs, consts))
                .flatten();
            fold_const_binary(*op, &a, &b, wrap_width, shl_width)
        }

        ExprKind::Ternary {
            cond,
            then_branch,
            else_branch,
        } => {
            // Match C++ constexpr `?:`: evaluate the condition first and
            // only fold the selected arm. Besides preserving ordinary
            // truthiness, this keeps an invalid expression in the unchosen
            // arm (for example division by zero) from becoming observable.
            if let (Some(ts), Some(es)) = (
                const_declared_signedness(then_branch, consts),
                const_declared_signedness(else_branch, consts),
            ) {
                if ts != es {
                    return Err(FoldInvalid(
                        "the arms of a conditional `? :` mix signed and unsigned values in a \
                         constant expression. Signed and unsigned values never combine \
                         implicitly — convert one arm explicitly with `as sint<N>` or \
                         `as uint<N>`."
                            .to_string(),
                    ));
                }
            }
            const_reject_literal_misfit("a conditional `? :`", then_branch, else_branch, consts)?;
            let then_shape = const_expr_scalar_shape(then_branch, consts, helpers)?;
            let else_shape = const_expr_scalar_shape(else_branch, consts, helpers)?;
            let result_shape = ConstScalarShape {
                signed: then_shape.signed && else_shape.signed,
                boolean: then_shape.boolean && else_shape.boolean,
            };
            let cond = fold_const_inner(cond, consts, self_name, helpers, call_stack)?;
            let selected = if !cond.exact.is_zero() {
                then_branch
            } else {
                else_branch
            };
            let mut value = fold_const_inner(selected, consts, self_name, helpers, call_stack)?;
            // The conditional's width is the wider arm's (a typed arm keeps
            // the result typed); the unselected arm is sized, not evaluated.
            let other = if std::ptr::eq(selected, then_branch) {
                else_branch
            } else {
                then_branch
            };
            let other_width =
                const_arch_width(other, consts, true).and_then(|(w, typed)| typed.then_some(w));
            value.width = match (value.width, other_width) {
                (Some(a), Some(b)) => Some(a.max(b)),
                (Some(a), None) => Some(a),
                (None, Some(b)) => Some(b.max(value.exact.literal_width())),
                (None, None) => None,
            };
            value.signed = result_shape.signed;
            if !value.signed && !result_shape.boolean {
                if let Some(w) = value.width {
                    value.exact = value.exact.mod_pow2(w);
                    value.bits = value.exact.low_u64();
                }
            }
            value.provenance = if result_shape.boolean {
                ConstProvenance::UntypedBool
            } else {
                ConstProvenance::Untyped
            };
            Ok(value)
        }
        ExprKind::Call { callee, args } => {
            let ExprKind::Ident(name) = &*callee.kind else {
                return Err(ConstFoldErr::Unsupported(
                    "only a direct call to a pure scalar helper can be evaluated in a `const`"
                        .into(),
                ));
            };
            let Some(registry) = helpers else {
                return Err(ConstFoldErr::Unsupported(format!(
                    "the call to `{}` is not part of this constant-expression subset",
                    name.name
                )));
            };
            let Some(entry) = registry.get(&name.name) else {
                return Err(ConstFoldErr::Unsupported(format!(
                    "`{}` is not a declared pure helper",
                    name.name
                )));
            };
            if !entry.pure {
                return Err(ConstFoldErr::Unsupported(format!(
                    "helper `{}` is not a pure scalar helper",
                    name.name
                )));
            }
            if !const_helper_scalar_type(entry.decl.return_ty.as_ref(), false)
                || entry
                    .decl
                    .params
                    .iter()
                    .any(|param| !const_helper_scalar_type(param.ty.as_ref(), true))
            {
                return Err(ConstFoldErr::Unsupported(format!(
                    "helper `{}` must use only scalar parameter and return types within the 64-bit constant-evaluation domain",
                    name.name
                )));
            }
            validate_const_helper_call_contract(&name.name, args, &entry.decl.params)?;
            if call_stack.contains(&name.name) {
                return Err(FoldInvalid(format!(
                    "constant helper call cycle: {} -> {}",
                    call_stack.join(" -> "),
                    name.name
                )));
            }
            let [stmt] = entry.decl.body.stmts.as_slice() else {
                return Err(ConstFoldErr::Unsupported(format!(
                    "pure helper `{}` must consist of one `return <expr>` statement to be used in a `const` initializer",
                    name.name
                )));
            };
            let StmtKind::Return(Some(ret_expr)) = &stmt.kind else {
                return Err(ConstFoldErr::Unsupported(format!(
                    "pure helper `{}` must consist of one `return <expr>` statement to be used in a `const` initializer",
                    name.name
                )));
            };

            let mut env = consts.clone();
            for (param, arg) in entry.decl.params.iter().zip(args) {
                let arg = match arg {
                    CallArg::Expr(value) | CallArg::Named { value, .. } => value,
                };
                let value = fold_const_inner(arg, consts, self_name, helpers, call_stack)?;
                let value =
                    check_const_helper_abi_type(param.ty.as_ref(), value).map_err(FoldInvalid)?;
                env.insert(param.name.name.clone(), value);
            }
            call_stack.push(name.name.clone());
            let value = fold_const_inner(ret_expr, &env, self_name, helpers, call_stack);
            call_stack.pop();
            check_const_helper_abi_type(entry.decl.return_ty.as_ref(), value?).map_err(FoldInvalid)
        }
        // Same `self_name` split as the unknown-name arm above: only a
        // `const` initializer is restricted to EARLIER names.
        _ => Err(ConstFoldErr::Unsupported(format!(
            "does not fold to a compile-time integer constant (only integer \
             literals, {}`const`/enum-variant names, `as` relabel casts, \
             and the arithmetic/bitwise/shift operators are supported)",
            if self_name.is_empty() { "" } else { "earlier " }
        ))),
    }
}

/// One binary operator of the constant evaluator, exact at ARCH result
/// widths (spec: result widths of binary operators), so a constant agrees
/// with the same expression evaluated at runtime. `+ - *` never wrap; an
/// unsigned result is its result-width pattern (`uint<64>(0) - 15` is
/// `2**65 - 15`); an untyped literal operand contributes its value's bits
/// and adapts to its peer's signedness.
fn fold_const_binary(
    op: crate::ast::BinaryOp,
    a: &ConstVal,
    b: &ConstVal,
    wrap_width: Option<u32>,
    shl_width: Option<u32>,
) -> Result<ConstVal, ConstFoldErr> {
    use crate::ast::BinaryOp;
    let boolean = |x: bool| Ok(ConstVal::boolean(x));
    let (x, y) = (&a.exact, &b.exact);
    let (la, lb) = (a.is_literal(), b.is_literal());
    let (wa, wb) = (a.operand_width(), b.operand_width());
    let label = if matches!(op, BinaryOp::Div) {
        "division"
    } else {
        "modulo"
    };
    match op {
        BinaryOp::Eq => return boolean(x == y),
        BinaryOp::Ne => return boolean(x != y),
        BinaryOp::Lt => return boolean(x < y),
        BinaryOp::Le => return boolean(x <= y),
        BinaryOp::Gt => return boolean(x > y),
        BinaryOp::Ge => return boolean(x >= y),
        BinaryOp::AndAnd | BinaryOp::AndKw => return boolean(!x.is_zero() && !y.is_zero()),
        BinaryOp::OrOr | BinaryOp::OrKw => return boolean(!x.is_zero() || !y.is_zero()),
        BinaryOp::AddWrap | BinaryOp::SubWrap | BinaryOp::MulWrap => {
            let w = wrap_width.expect("validated by the caller");
            let (p, q) = (x.mod_pow2(w), y.mod_pow2(w));
            let raw = match op {
                BinaryOp::SubWrap => p.sub(&q),
                BinaryOp::MulWrap => p.mul(&q),
                _ => p.add(&q),
            };
            return Ok(ConstVal::from_exact(
                raw.mod_pow2(w),
                Some(w),
                false,
                ConstProvenance::Untyped,
            ));
        }
        BinaryOp::Shl | BinaryOp::Shr => {
            if y.is_negative() {
                return Err(FoldInvalid(format!("negative shift amount ({y})")));
            }
            // A literal-only shift is exact (lowering folds the same tree
            // to the same value), up to the width-method bound; a typed
            // left operand shifts at its width.
            let carrier = if la {
                crate::MAX_WIDTH_METHOD_BITS + 1
            } else if a.is_boolean_kind() {
                64
            } else {
                wa.max(64)
            };
            let Some(n) = y.to_u32().filter(|n| *n < carrier) else {
                return Err(FoldInvalid(format!(
                    "shift amount {y} is out of range (shift amounts must be 0..={})",
                    carrier - 1
                )));
            };
            let (exact, width) = if matches!(op, BinaryOp::Shl) && la {
                // Exact: `3 << 63` is 3 * 2**63 and `(0 - 3) << 62` stays
                // negative; strict fit then judges the destination.
                let exact = x.shl(n);
                let signed = exact.is_negative() || exact.fits_i64();
                return Ok(ConstVal::from_exact(
                    exact,
                    None,
                    signed,
                    ConstProvenance::Untyped,
                ));
            } else if matches!(op, BinaryOp::Shl) {
                let w = shl_width.filter(|w| *w < 64).unwrap_or(carrier);
                (x.shl(n).normalize(w, a.signed), Some(w))
            } else {
                // `>>` is arithmetic for a signed value, logical for an
                // unsigned one (whose exact value is non-negative).
                (x.shr(n), a.width)
            };
            return Ok(ConstVal::from_exact(
                exact,
                width,
                a.signed,
                ConstProvenance::Untyped,
            ));
        }
        _ => {}
    }
    // Arithmetic and bitwise: the ARCH result shape.
    let (sa, sb) = ((!la).then_some(a.signed), (!lb).then_some(b.signed));
    let width = match op {
        BinaryOp::Add | BinaryOp::Sub => wa.max(wb) + 1,
        BinaryOp::Mul => wa + wb,
        BinaryOp::Div | BinaryOp::Mod => wa,
        BinaryOp::BitOr | BinaryOp::BitXor => wa.max(wb),
        BinaryOp::BitAnd => {
            if wa < wb && sa != Some(true) {
                wa
            } else if wb < wa && sb != Some(true) {
                wb
            } else {
                wa.max(wb)
            }
        }
        _ => {
            return Err(ConstFoldErr::Unsupported(format!(
                "the `{op:?}` operator in a constant expression"
            )))
        }
    };
    let narrowing_mask = matches!(op, BinaryOp::BitAnd)
        && ((wa < wb && sa != Some(true)) || (wb < wa && sb != Some(true)))
        && (sa.is_some() || sb.is_some());
    let signed = if narrowing_mask {
        false
    } else {
        match (sa, sb) {
            (Some(l), Some(r)) => l && r,
            (Some(s), None) | (None, Some(s)) => s,
            (None, None) => a.signed && b.signed,
        }
    };
    let exact = match op {
        BinaryOp::Add => x.add(y),
        BinaryOp::Sub => x.sub(y),
        BinaryOp::Mul => x.mul(y),
        BinaryOp::Div | BinaryOp::Mod => {
            if !la && signed && *x == ExactInt::pow2(wa - 1).neg() && *y == ExactInt::from_i128(-1)
            {
                return Err(FoldInvalid(format!(
                    "signed {label} overflow (-2^{} / -1 does not fit `sint<{wa}>`)",
                    wa - 1
                )));
            }
            let Some((q, r)) = x.div_rem(y) else {
                return Err(FoldInvalid(format!("{label} by zero")));
            };
            if matches!(op, BinaryOp::Div) {
                q
            } else {
                r
            }
        }
        BinaryOp::BitAnd => x.and(y),
        BinaryOp::BitOr => x.or(y),
        _ => x.xor(y),
    };
    let boolean_result = a.is_boolean_kind()
        && b.is_boolean_kind()
        && matches!(op, BinaryOp::BitAnd | BinaryOp::BitOr | BinaryOp::BitXor);
    if boolean_result {
        return Ok(ConstVal::from_exact(
            exact,
            None,
            true,
            ConstProvenance::UntypedBool,
        ));
    }
    if la && lb {
        // An untyped literal tree is an exact integer.
        let signed = signed || exact.is_negative();
        return Ok(ConstVal::from_exact(
            exact,
            None,
            signed,
            ConstProvenance::Untyped,
        ));
    }
    Ok(ConstVal::from_exact(
        exact.normalize(width, signed),
        Some(width),
        signed,
        ConstProvenance::Untyped,
    ))
}

/// Owner decision D2 for a typed `const`: an initializer built from typed
/// operands carries its ARCH result width, and a declared type narrower
/// than that is the ordinary narrowing error. An untyped literal
/// initializer is range-checked by `check_const_decl_type` instead.
fn check_const_result_width(
    ty: Option<&crate::ast::TypeExpr>,
    value: &crate::ast::Expr,
    consts: &HashMap<String, ConstVal>,
) -> Result<(), ConstFoldErr> {
    let Some(dw) = ty.and_then(exprs::cast_relabel_width) else {
        return Ok(());
    };
    match const_arch_width(value, consts, true) {
        Some((rw, true)) if rw > dw => Err(FoldInvalid(format!(
            "the initializer is a {rw}-bit value (spec §2.4 result widths: `+`/`-` add \
             one bit to the wider operand, `*` sums the operand widths), but the constant \
             is declared {dw} bits. Widths must not shrink implicitly — use a wrapping \
             operator (`+%`, `-%`, `*%`), an explicit `as uint<{dw}>` / `as sint<{dw}>` \
             cast, or widen the declaration."
        ))),
        _ => Ok(()),
    }
}

/// Check the folded value against the declared type and retain that exact
/// scalar type for later substitution. The value is exact (constants fold at
/// their ARCH result width), and it must fit the declared `uint<W>` /
/// `sint<W>` exactly (strict fit, owner decision): a value that does not —
/// `uint<64> = ~0`, `sint<63> = 0xFFFF_FFFF_FFFF_FFFF` — is a precise
/// compile-time error, never a masked or reinterpreted pattern. Runtime
/// stores apply the same rule (`check_literal_store_fits`).
pub(crate) fn check_const_decl_type(
    ty: Option<&crate::ast::TypeExpr>,
    v: ConstVal,
) -> Result<ConstVal, String> {
    use crate::ast::{BuiltinTy, TypeArg, TypeExpr};
    let Some(TypeExpr::Builtin { name, args, .. }) = ty else {
        if ty.is_none() && v.is_boolean_kind() {
            return Ok(v);
        }
        // An untyped constant keeps its exact value: signed while it fits
        // the signed 64-bit carrier (or is negative), unsigned above that.
        let signed = v.exact.is_negative() || v.exact.fits_i64();
        return Ok(ConstVal::from_exact(
            v.exact,
            v.width,
            signed,
            ConstProvenance::Untyped,
        ));
    };
    let width: Option<u32> = args.first().and_then(|a| match a {
        TypeArg::Expr(e) => match &*e.kind {
            ExprKind::Int(s) => s.replace('_', "").parse().ok(),
            _ => None,
        },
        _ => None,
    });
    match name {
        BuiltinTy::UInt
        | BuiltinTy::UIntCap
        | BuiltinTy::Bits
        | BuiltinTy::Int
        | BuiltinTy::Time
            if width.is_none() =>
        {
            // A widthless unsigned slot (`int`, `uint`) is the unsigned
            // 64-bit carrier; the value must fit it (strict fit).
            if !v.exact.fits(64, false) {
                return Err(format!(
                    "value {} does not fit `{}` (range 0..={})",
                    v.exact,
                    type_keyword(name),
                    u64::MAX
                ));
            }
            Ok(ConstVal::from_exact(
                v.exact,
                None,
                false,
                ConstProvenance::Typed(IrType::UInt(None)),
            ))
        }
        BuiltinTy::UInt | BuiltinTy::UIntCap | BuiltinTy::Bits | BuiltinTy::Int => {
            if let Some(w) = width.filter(|w| *w > 0) {
                if !v.exact.fits(w, false) {
                    return Err(strict_fit_message(&v.exact, type_keyword(name), w, false));
                }
            }
            Ok(ConstVal::from_exact(
                v.exact,
                width,
                false,
                ConstProvenance::Typed(IrType::UInt(width)),
            ))
        }
        BuiltinTy::SInt | BuiltinTy::SIntCap => {
            if let Some(w) = width.filter(|w| *w > 0) {
                if !v.exact.fits(w, true) {
                    return Err(strict_fit_message(&v.exact, "sint", w, true));
                }
            }
            Ok(ConstVal::from_exact(
                v.exact,
                width,
                true,
                ConstProvenance::Typed(IrType::SInt(width)),
            ))
        }
        BuiltinTy::Bool | BuiltinTy::BoolLower | BuiltinTy::Bit => Ok(ConstVal::typed(
            // v1 emits `static constexpr bool` — C++ bool conversion.
            (!v.exact.is_zero()) as u64,
            IrType::Bool,
        )),
        _ => Ok(v),
    }
}

/// The strict-fit diagnostic for a declared constant or field default — the
/// same wording a runtime store of the value gets.
fn strict_fit_message(v: &ExactInt, keyword: &str, w: u32, signed: bool) -> String {
    let one = ExactInt::from_i128(1);
    let range = if signed {
        format!(
            "{}..={}",
            ExactInt::pow2(w - 1).neg(),
            ExactInt::pow2(w - 1).sub(&one)
        )
    } else {
        format!("0..={}", ExactInt::pow2(w).sub(&one))
    };
    format!(
        "value {v} does not fit `{keyword}<{w}>` (range {range}; it is {}). An untyped literal \
         must fit its destination exactly — write the intended value (e.g. a hex literal), \
         or convert explicitly with `as {}<{w}>`.",
        exprs::literal_width_spelling(v),
        if signed { "sint" } else { "uint" },
    )
}

/// Surface keyword for an unsigned builtin scalar, for diagnostics.
fn type_keyword(name: &crate::ast::BuiltinTy) -> &'static str {
    use crate::ast::BuiltinTy;
    match name {
        BuiltinTy::UIntCap => "UInt",
        BuiltinTy::Bits => "bits",
        BuiltinTy::Int => "int",
        _ => "uint",
    }
}

/// The constraint lowerer's diagnostics for one randomize site, turned
/// into a `LowerError` — or `None` when nothing in `errs` is worth
/// surfacing.
///
/// Relation errors and String literals surface. The four relation errors are
/// program errors under either backend: an unknown relation, wrong arity,
/// recursive expansion, or expansion past the shared size limit. A misplaced
/// named argument is classified separately because v1 binds it positionally.
///
/// Other `DisallowedInConstraint` variants are constraint-IR capability gaps,
/// not necessarily invalid programs, so they remain available to backend
/// paths that can represent them.
fn surface_constraint_lower_error(
    errs: &[crate::constraints::typed_lower::LowerError],
) -> Option<LowerError> {
    for e in errs {
        use crate::constraints::typed_lower::LowerError as CErr;
        let detail = match e {
            CErr::UnknownRelation { name, .. } => {
                format!("`{name}` names no `relation` declared in this file")
            }
            CErr::RelationArityMismatch {
                name,
                expected,
                found,
                ..
            } => {
                format!("`{name}` takes {expected} argument(s) but was called with {found}")
            }
            CErr::RecursiveRelation { name, .. } => {
                format!("`{name}` expands into itself, so the constraint has no finite form")
            }
            // Both backends enforce the same expansion budget and reject a
            // relation call left after that limit, so this is a program error.
            CErr::RelationExpansionTooLarge { name, .. } => {
                format!(
                    "expanding `{name}` exceeds the relation-expansion limit; the form \
                     is finite but astronomical — a chain of relations each calling the \
                     previous one more than once doubles at every level"
                )
            }
            // v1 binds named relation arguments positionally and can silently
            // swap values, so this is a mis-lowering rather than an invalid
            // program or a usable backend escape hatch.
            CErr::RelationNamedArgMisplaced {
                name,
                arg,
                expected,
                found,
                ..
            } => {
                let detail = match expected {
                    Some(e) => format!(
                        "`{name}` binds arguments by position, and `{arg}` is parameter {} \
                         but was written in position {}; v1 substitutes it positionally \
                         anyway, silently swapping the values",
                        e + 1,
                        found + 1
                    ),
                    None => format!(
                        "`{arg}` names no parameter of `{name}`; v1 substitutes it \
                         positionally anyway"
                    ),
                };
                return Some(not_implemented(
                    "a misplaced named argument in a relation call",
                    detail,
                    V1Status::SilentlyMisLowers,
                ));
            }
            CErr::DisallowedInConstraint {
                what: "string literal",
                ..
            } => "String values are not supported in randomize constraints".to_string(),
            // Owner decision D1 (R16 hunt 1): a sign mix between two
            // operands of declared signedness is a program error in a
            // constraint exactly as in procedural code. Before, this error
            // was swallowed and the native solver silently picked a
            // signedness by its own width rule.
            CErr::SignednessMismatch {
                op,
                lhs_sign,
                rhs_sign,
                declared: true,
                ..
            } => {
                let side = |sign: &crate::constraints::typed::Sign| match sign {
                    crate::constraints::typed::Sign::Signed => "signed",
                    crate::constraints::typed::Sign::Unsigned => "unsigned",
                };
                let msg = format!(
                    "in a randomize constraint: operator `{op}` mixes signed and unsigned \
                     operands (left is {}, right is {}). Signed and unsigned values never \
                     combine implicitly — convert one operand explicitly with `as sint<N>` \
                     or `as uint<N>`.",
                    side(lhs_sign),
                    side(rhs_sign),
                );
                return Some(LowerError::Invalid(msg));
            }
            // Must stay in step with `LowerError::is_relation_error`,
            // which decides when the constraint walk may stop. A
            // relation variant that reaches here unhandled would be
            // dropped silently, so it trips under `cargo test` instead.
            _ => {
                debug_assert!(
                    !e.is_relation_error(),
                    "relation error not handled by surface_constraint_lower_error: {e:?}"
                );
                continue;
            }
        };
        // Not "`randomize ... with`": a relation call also appears in a
        // transaction-level `keep` (spec §4), and naming a `with` clause
        // that is not in the file sends the reader looking for the
        // wrong line.
        return Some(LowerError::Invalid(format!(
            "in a randomize constraint: {detail}"
        )));
    }
    None
}

/// The bare identifier on the right of `= bind <name>`, for the five
/// bindings that all require one: a regblock, an addrmap, an
/// initiator-BFM instance, a bound-to event-driven transactor instance,
/// and a target-TLM responder.
///
/// It was five copies of the same four-line match with five different
/// messages, and all five said "re-run with `--codegen v1`". v1 REJECTS
/// a non-identifier RHS itself, with its own diagnostic — measured on
/// `bind helper.x`, `bind helper()`, `bind (helper)` and `bind 5` at
/// each of the five landings:
///
///   "let regs : DmaRegs = bind <expr>: regblock binding RHS must be a
///    helper transactor identifier"
///   "let helper : AxilHelper = bind <expr>: rhs must be a bare
///    bus-binding name in v0"
///
/// So none of them is an escape hatch; the suggestion sent the user to
/// an identical refusal.
/// Every `regblock` and `addrmap` DECLARATION name in the file. A `let`
/// whose declared type names one of these is an INSTANTIATION and
/// requires `= bind <helper>` — see the guard in `stmts::lower_let`.
///
/// Every `LowerCtx` gets this, not just the test one: the hole it closes
/// is reachable from a hookable method body and a `tseq` body too, and
/// leaving those contexts with an empty set is what left it half open.
fn regblock_instance_names(
    regblock_ids: &HashMap<String, RegblockId>,
    addrmap_decls: &HashMap<String, &AddrmapDecl>,
) -> HashSet<String> {
    regblock_ids
        .keys()
        .chain(addrmap_decls.keys())
        .cloned()
        .collect()
}

/// Resolve a `bound to <Ty>` clause to the bus name, classifying the
/// two out-of-subset type shapes.
///
/// `subject` is the complete phrase naming the declaration, backticks
/// included — "transactor `AxilHelper`", "event-driven transactor
/// `AxilXactor`". Three call sites held byte-identical copies of this
/// match — the event-driven consumer BFM in `components.rs`, and the
/// bound TARGET responder and bound INITIATOR BFM in `transactors.rs`
/// — so each of its two arms made the same wrong promise three times,
/// six copies in all.
pub(crate) fn bound_bus_name(bound_to: &TypeExpr, subject: &str) -> Result<String, LowerError> {
    match bound_to {
        TypeExpr::Named { name, generics, .. } => {
            if !generics.is_empty() {
                // Measured on all three paths (event-driven consumer,
                // bound initiator, bound target): v1's `type_simple_name`
                // reads the LAST PATH SEGMENT and never looks at the
                // argument list, so
                //
                //   bound to BusAxiLite#(ADDR_W=12, DATA_W=64)
                //   bound to BusAxiLite#(ADDR_W=32, DATA_W=32)
                //
                // emit BYTE-IDENTICAL C++ — and identical to the bare
                // `bound to BusAxiLite` modulo the source byte offset in
                // an auto-coverage solver-site id. The transactor gets
                // the bus decl's DEFAULT widths, and nothing says so.
                return Err(not_implemented(
                    &format!("{subject} bound to a generic-applied bus type"),
                    "v1 drops the argument list: `bound to BusAxiLite#(ADDR_W=12, DATA_W=64)` \
                     emits byte-identical C++ to `#(ADDR_W=32, DATA_W=32)` and to the bare \
                     `bound to BusAxiLite`, so the transactor silently gets the bus \
                     declaration's default widths",
                    V1Status::SilentlyMisLowers,
                ));
            }
            Ok(name
                .segments
                .last()
                .map(|s| s.name.clone())
                .unwrap_or_default())
        }
        // A `Builtin` bound type (`bound to uint<8>`). `type_simple_name`
        // answers `None` for it, so every v1 instantiation path
        // diagnoses it: `let h : T = bind axil` reports "transactor is
        // bound to `?`, but `axil` is a `BusAxiLite`", and a testbench
        // field reports the `bound to` clause itself. Only a
        // NEVER-INSTANTIATED declaration gets through v1, and there it
        // emits an inert `struct T { … };` that harms nothing — so
        // `Rejects` is the worst thing v1 does under this arm, and the
        // arm is not `Invalid`.
        _ => Err(not_implemented(
            &format!("{subject} bound to a non-named bus type"),
            "v1 rejects it at every instantiation — \"transactor is bound to `?`, but \
             `axil` is a `BusAxiLite`\" at a `= bind` site, and the `bound to` clause \
             itself at a testbench field; only a never-instantiated declaration gets \
             through, and there v1 emits an inert struct",
            V1Status::Rejects,
        )),
    }
}

fn bind_rhs_ident(
    value: Option<&crate::ast::Expr>,
    what: &str,
    // The COMPLETE phrase, backticks included — "`= bind <helper>` (a
    // transactor instance)". Passing a fragment to be wrapped by the
    // template is how the first version rendered an unbalanced
    // backtick at two of the five call sites.
    expected: &str,
) -> Result<String, LowerError> {
    match value.map(|v| &*v.kind) {
        Some(ExprKind::Ident(id)) => Ok(id.name.clone()),
        _ => Err(not_implemented(
            what,
            format!("only {expected} is lowered, and v1 rejects the rest too"),
            V1Status::Rejects,
        )),
    }
}

/// #619 M4a sub-step 4 part 2: native out-of-line testbench-lifecycle
/// lowering — impl-for tests with SHARED testbench lifecycle desugar to a
/// once-per-testbench `FunctionKind::TestbenchLifecycle` (marker calls
/// lowered to `Terminator::TbLifecycleCall`) instead of the historical
/// per-test inlining. This is now the **default** for `--codegen tbir`,
/// removing tbir's dependency on v1's lifecycle-copying desugar for the
/// default path (the core #619 "Required IR Changes" goal).
///
/// A debug opt-OUT is retained for the transition (issue M8): set
/// `HARC_TBIR_NATIVE_LIFECYCLE=0` to restore the historical inlining. Any
/// other value (or unset) keeps native lowering on. Ineligible bodies
/// (clock/method/time waits, side-table registrants, unshareable
/// testbenches) still fall back to re-inline / historical inlining inside
/// the native path — this switch only chooses the desugar, not the
/// per-body emitter decision. See the call site in `lower_program`,
/// docs/619-m4a-ir-ownership.md, and docs/619-m4b-outofline.md.
fn native_lifecycle_enabled() -> bool {
    // Default ON (unset). Explicit `=0` is the debug opt-out; any other
    // value (including non-UTF8) keeps native lowering on.
    match std::env::var_os("HARC_TBIR_NATIVE_LIFECYCLE") {
        Some(v) => v.to_str() != Some("0"),
        None => true,
    }
}

/// Lower a merged source file (post `merge_for_sim`) into a verified-
/// shape `TbProgram`. Callers should run `verify::verify_program` on
/// the result before emission.
pub fn lower_program(file: &SourceFile) -> Result<TbProgram, LowerError> {
    lower_program_impl(file, LowerDiagnosticRecorder::default(), false, true)
}

/// Lower a merged source file while retaining the narrowest source location
/// recorded for a rejected construct. CLI entry points use this form so the
/// existing `LowerError` classification is rendered against the right input.
pub fn lower_program_diagnostic(file: &SourceFile) -> Result<TbProgram, LowerDiagnostic> {
    let diagnostics = LowerDiagnosticRecorder::default();
    lower_program_impl(file, diagnostics.clone(), false, true).map_err(|error| diagnostics.finish(error))
}

/// Lower for experimental SV preparation, deferring scalar local storage
/// conversions to the source-typed resolver. After structural IR verification,
/// callers must emit through `codegen::tbir::emit` with SV `EmitOpts`, which
/// performs mandatory fail-closed source sizing and conversion preparation.
/// The result must never be emitted using legacy integer semantics.
pub fn lower_program_sv(file: &SourceFile) -> Result<TbProgram, LowerError> {
    lower_program_impl(file, LowerDiagnosticRecorder::default(), true, true)
}

/// Diagnostic-preserving form of `lower_program_sv`, with the same mandatory
/// SV preparation contract.
pub fn lower_program_sv_diagnostic(file: &SourceFile) -> Result<TbProgram, LowerDiagnostic> {
    let diagnostics = LowerDiagnosticRecorder::default();
    lower_program_impl(file, diagnostics.clone(), true, true).map_err(|error| diagnostics.finish(error))
}

/// Lower for read-only sizing inspection, including helper-only input.
pub fn lower_program_sv_preview(file: &SourceFile) -> Result<TbProgram, LowerDiagnostic> {
    let diagnostics = LowerDiagnosticRecorder::default();
    lower_program_impl(file, diagnostics.clone(), true, false)
        .map_err(|error| diagnostics.finish(error))
}

fn lower_program_impl(
    file: &SourceFile,
    diagnostics: LowerDiagnosticRecorder,
    sv_semantics: bool,
    require_test: bool,
) -> Result<TbProgram, LowerError> {
    let mut prepared = file.clone();
    if let Err(error) = crate::component_namespace::normalize(std::slice::from_mut(&mut prepared)) {
        return Err(LowerError::Invalid(error.render(std::slice::from_ref(file))));
    }
    if let Err(error) = crate::component_privacy::validate(std::slice::from_ref(&prepared)) {
        return Err(LowerError::Invalid(error.render(std::slice::from_ref(&prepared))));
    }
    crate::component_namespace::fold_associated(&mut prepared);
    if let Err(error) = crate::component_namespace::specialize_component_aspects(&mut prepared, false) {
        return Err(LowerError::Invalid(error.render(std::slice::from_ref(&prepared))));
    }
    let file = &prepared;
    // Testbench desugaring turns fields into test-owned storage and does not
    // retain handle qualifiers. Reject unsupported qualifiers before that
    // transformation, rather than silently constructing an owned value.
    let testbench_names: std::collections::HashSet<&str> = file.items.iter().filter_map(|item| {
        match item {
            Item::Env(c) if c.kind == crate::ast::ComponentKind::Testbench => Some(c.name.name.as_str()),
            _ => None,
        }
    }).collect();
    for item in &file.items {
        let fields = match item {
            Item::Env(c) if c.kind == crate::ast::ComponentKind::Testbench => Some(&c.items),
            Item::Extend(e) if e.target.segments.last().is_some_and(|n| testbench_names.contains(n.name.as_str())) => {
                match &e.body { crate::ast::ExtendBody::Component(items) => Some(items), _ => None }
            }
            _ => None,
        };
        if let Some(fields) = fields {
            for field in fields {
                if let crate::ast::ComponentItem::Field(f) = field {
                    if f.is_ref {
                        return Err(LowerError::Invalid(format!("testbench ref field `{}` is not supported; keep testbench-owned storage and declare ref fields in a child component", f.name.name)));
                    }
                }
            }
        }
    }

    // Capture impl-form testbench bindings BEFORE desugaring clears
    // `for_testbench`.
    let mut tb_of_test: HashMap<String, String> = HashMap::new();
    for it in &file.items {
        if let Item::Test(t) = it {
            if let Some(tb) = &t.for_testbench {
                tb_of_test.insert(t.name.name.clone(), tb.name.clone());
            }
        }
    }

    // Reuse v1's impl-for desugaring so both codegens see the exact
    // same classic-form AST (synthesized `let dut` / `let _tb`, merged
    // lifecycle blocks, `_tb.<field>` rewrites).
    //
    // #619 M4a/M4b: by DEFAULT (unless `HARC_TBIR_NATIVE_LIFECYCLE=0`),
    // use the lifecycle-SHARING desugaring — it leaves a
    // `__harc_tb_lifecycle_<phase>()` marker call where each testbench
    // lifecycle body would have been inlined, so lowering lowers the body
    // once (`FunctionKind::TestbenchLifecycle`) and calls it
    // (`Terminator::TbLifecycleCall`). The emitter then emits eligible
    // bodies out of line (once) and re-inlines the rest. Set
    // `HARC_TBIR_NATIVE_LIFECYCLE=0` to restore the historical per-test
    // inlining during the transition. See docs/619-m4a-ir-ownership.md and
    // docs/619-m4b-outofline.md.
    // #619 M4a: `shared_lifecycle_bodies` is the per-testbench rewritten
    // phase bodies captured by the sharing desugar, for the once-per-
    // testbench `TestbenchLifecycle` lowering below. Empty when the switch
    // is off (historical inlining folds the bodies into each test instead).
    let (file, shared_lifecycle_bodies) = if native_lifecycle_enabled() {
        crate::codegen::lifecycle_transform::desugar_impl_for_test_sharing_lifecycle(file)
    } else {
        (
            crate::codegen::lifecycle_transform::desugar_impl_for_test_in_file(file),
            crate::codegen::source_transform::SharedLifecycleBodies::new(),
        )
    };

    // Component bodies are lowered once, before any individual test. Their
    // DUT accesses therefore need the suite's validated probe contract, not
    // an empty test-local map. The same catalog drives the generated SV bind
    // stub, preventing a probe from being classified one way in IR and
    // surfaced another way at emission time.
    let suite_probe_catalog =
        crate::codegen::sv_stub::collect_suite_probes(&file).map_err(|error| {
            diagnostics.record(error.source_id(), error.span());
            if error.is_unsupported_type() {
                not_implemented(
                    "a DUT probe declaration with a non-scalar type",
                    format!(
                        "{}; v1 rejects the same unsupported probe spelling before emission",
                        error
                    ),
                    V1Status::Rejects,
                )
            } else {
                LowerError::Invalid(error.to_string())
            }
        })?;
    let shared_probe_names: HashSet<&str> = suite_probe_catalog
        .shared_component_probes
        .iter()
        .map(|probe| probe.name.name.as_str())
        .collect();
    let program_probes: Vec<ProbeSchema> = suite_probe_catalog
        .probes
        .iter()
        .enumerate()
        .map(|(index, probe)| {
            let ty = suite_probe_catalog.probe_types[&probe.name.name];
            ProbeSchema {
                id: ProbeId(index as u32),
                dut_type: suite_probe_catalog
                    .dut_type
                    .clone()
                    .expect("a non-empty probe catalog always has a DUT type"),
                name: probe.name.name.clone(),
                sv_path: probe.path.clone(),
                ty,
                force: probe.force,
                shared: shared_probe_names.contains(probe.name.name.as_str()),
            }
        })
        .collect();
    let all_probe_meta: HashMap<String, ProbeMeta> = program_probes
        .iter()
        .map(|probe| {
            (
                probe.name.clone(),
                ProbeMeta {
                    id: probe.id,
                    force: probe.force,
                    ty: probe.ty.ir_type(),
                },
            )
        })
        .collect();
    let suite_probes: HashMap<String, ProbeMeta> = all_probe_meta
        .iter()
        .filter(|(name, _)| shared_probe_names.contains(name.as_str()))
        .map(|(name, meta)| (name.clone(), meta.clone()))
        .collect();

    // Domain table: `domain D freq_mhz: N` → period_ps = 1_000_000 / N.
    // A declared domain whose `freq_mhz` is not a positive integer literal
    // records the reason instead of a period, so a clock that references
    // it reports the bad value rather than "no `domain D` declaration".
    // The error is deferred to the referencing clock: an unused domain
    // stays inert, as before.
    let mut domains: HashMap<String, Result<i64, String>> = HashMap::new();
    for it in &file.items {
        if let Item::Domain(d) = it {
            for f in &d.fields {
                if f.name.name == "freq_mhz" {
                    let parsed = match &*f.value.kind {
                        ExprKind::Int(s) => s.replace('_', "").parse::<i64>().ok(),
                        _ => None,
                    };
                    let period = match parsed {
                        // Above 1 THz the 1 ps-resolution period rounds
                        // to zero, which would never advance time.
                        Some(n) if n > 0 && n <= 1_000_000 => Ok(1_000_000 / n),
                        _ => {
                            let mut value = String::new();
                            crate::pretty::print_expr(&mut value, &f.value);
                            Err(format!(
                                "domain `{}` has `freq_mhz: {value}`; `freq_mhz` must be a \
                                 positive integer literal (MHz) no greater than 1000000",
                                d.name.name
                            ))
                        }
                    };
                    domains.insert(d.name.name.clone(), period);
                }
            }
        }
    }

    // Testbench components referenced by impl-form tests.
    let mut components: HashMap<String, &ComponentDecl> = HashMap::new();
    for it in &file.items {
        // Scoreboards are NOT in this map — they lower to their own
        // schema table (`scoreboard_ids`) and bind as testbench fields,
        // not as `impl ... for`-bound composite components.
        if let Item::Env(c) | Item::Agent(c) | Item::Sequencer(c) = it {
            components.insert(c.name.name.clone(), c);
        }
    }

    // Bus declarations (inline or `use`-imported — the import resolver
    // appended the parsed stdlib file before merge_for_sim, so both
    // arrive here as plain items). Declarations are inert until a test
    // binds them; unsupported bus features are rejected at the bind /
    // access site, not here.
    let mut buses: HashMap<String, &BusDecl> = HashMap::new();
    for it in &file.items {
        if let Item::Bus(b) = it {
            buses.insert(b.name.name.clone(), b);
        }
    }
    // Names requested via `use Name;` that never resolved to a live `bus`
    // declaration — either the search in `resolve_use_imports` (main.rs)
    // found no `Name.arch`/`Name.harc`, or `use` targeted something that
    // was never a bus. `use` can only ever bring in `Item::Bus` items (see
    // `resolve_use_imports`'s doc comment), so "not in `buses`" is a
    // reliable "this use never resolved" signal. Threaded into
    // `lower_test` so a downstream `let x: Name = bind ...` can name the
    // failed import directly instead of falling through to the generic
    // "let with a bind" rejection (see issue #493).
    let mut unresolved_use_names: HashSet<String> = HashSet::new();
    for it in &file.items {
        if let Item::Use(u) = it {
            if let Some(last) = u.path.segments.last() {
                if !buses.contains_key(&last.name) {
                    unresolved_use_names.insert(last.name.clone());
                }
            }
        }
    }
    let used_tbs: HashSet<&String> = tb_of_test.values().collect();

    // Pre-scan of test-scope bus bindings (`let <name> : <Bus> = bind
    // ...`) across every (desugared) test, keyed by binding name. A
    // bound-to target responder body may re-issue a downstream blocking
    // TLM call (`let raw = back.read(addr)` — nested forwarding) against
    // a bus binding that the test, not the transactor, declares. The
    // transactor is lowered before any test (so its responder bodies are
    // ready when a test binds the actor), so the downstream binding's
    // bus type is not yet in scope at responder-lowering time. This
    // pre-scan makes those bindings visible to the responder body so the
    // downstream call lowers to a `TransactorMethod` call edge (resolved
    // against the test's `bus_bindings` at emit), instead of falling
    // through to the generic transactor-method rejection.
    //
    // First binding name wins on a cross-test collision (the responder
    // body is shared, so its downstream bus type must be unambiguous; a
    // genuine type clash surfaces as a wire-resolution error at emit).
    let mut downstream_bus_binds: HashMap<String, BusDecl> = HashMap::new();
    for it in &file.items {
        let Item::Test(t) = it else { continue };
        for ti in &t.items {
            let TestItem::Let(l) = ti else { continue };
            if !l.bind {
                continue;
            }
            let Some(bus_name) = type_simple_name(l.ty.as_ref()) else {
                continue;
            };
            let Some(decl) = buses.get(bus_name) else {
                continue;
            };
            downstream_bus_binds
                .entry(l.name.name.clone())
                .or_insert_with(|| (*decl).clone());
        }
    }

    // Helper classification is also needed by callable `const`
    // initializers below. Build it before the const table; the same registry
    // is reused later for ordinary helper lowering and covergroup calls.
    let helper_registry = helpers::HelperRegistry::build(&file, &diagnostics)?;

    // File-scope named integer constants: `const NAME : Ty = <expr>`
    // (v1: `static constexpr <cty> NAME = <expr>;`) and `enum Color {
    // RED, ... }` variant names (v1: variant index, first definition
    // wins). Both substitute as plain integer literals at use sites —
    // observably identical to v1's constexpr/index emission. The
    // initializer expression is const-folded in the 64-bit two's-
    // complement domain with declared-type signedness (issue #521; see
    // `fold_const`), validated against the declared width, and may
    // reference earlier `const` names and enum-variant names (both
    // live in the same map, processed in source order). An initializer
    // outside the constant-expression subset is rejected structurally;
    // an illegal evaluation (division by zero, out-of-range shift,
    // unknown/cyclic reference, width violation) gets a precise
    // `Invalid` diagnostic.
    let mut const_vals: HashMap<String, ConstVal> = HashMap::new();
    for (item_index, it) in file.items.iter().enumerate() {
        match it {
            Item::Const(c) => {
                // A sized literal (`const C : uint<8> = 8'h3`) is a value in
                // a `const` initializer exactly as in a general expression,
                // where it lowers to its numeric value. Normalized here, at
                // the declaration, rather than inside `fold_const`, whose
                // other callers classify a sized literal by role.
                let folded = if sv_semantics {
                    sv_constants::fold(c, &const_vals)
                } else {
                    let value = sized_literals_as_values(&c.value);
                    fold_const_with_helpers(&value, &const_vals, &c.name.name, &helper_registry)
                        .and_then(|v| check_const_decl_type(c.ty.as_ref(), v).map_err(FoldInvalid))
                        .and_then(|v| {
                            check_const_result_width(c.ty.as_ref(), &value, &const_vals)?;
                            Ok(v)
                        })
                };
                let v = match folded {
                    Ok(v) => v,
                    Err(ConstFoldErr::Unsupported(detail)) => {
                        diagnostics.record(file.item_source(item_index), c.value.span);
                        if const_expr_contains_call(&c.value) {
                            return Err(not_implemented(
                                &format!("`const {}` initializer", c.name.name),
                                format!(
                                    "{detail}; v1 emits the call before helper declarations, so its generated C++ does not compile"
                                ),
                                V1Status::EmitsUncompilable,
                            ));
                        }
                        return Err(not_implemented(
                            &format!("`const {}` initializer", c.name.name),
                            format!(
                                "{detail}; v1 pastes the expression into a C++ `static constexpr`, \
                                 where this non-constant form cannot compile"
                            ),
                            V1Status::EmitsUncompilable,
                        ));
                    }
                    Err(ConstFoldErr::Invalid(detail)) => {
                        diagnostics.record(file.item_source(item_index), c.value.span);
                        return Err(LowerError::Invalid(format!(
                            "`const {}` initializer: {detail}",
                            c.name.name
                        )));
                    }
                };
                const_vals.insert(c.name.name.clone(), v);
            }
            Item::Enum(e) => {
                for (i, v) in e.variants.iter().enumerate() {
                    // First definition wins across enums — v1's
                    // `enum_variants.entry(..).or_insert(i)`. Variant
                    // indices are small non-negative values; v1 emits
                    // them as plain (signed) `int` literals.
                    const_vals
                        .entry(v.name.clone())
                        .or_insert_with(|| ConstVal::enum_variant(i as u64));
                }
            }
            _ => {}
        }
    }
    // File-scope `property NAME ... end property` bodies (spec §5), the
    // table a bare-identifier `assert`/`assume`/`cover` resolves against.
    // First declaration wins on a duplicate name, matching v1's
    // `properties` map insertion order.
    let mut properties: HashMap<String, crate::ast::Expr> = HashMap::new();
    for it in &file.items {
        if let Item::Property(pd) = it {
            properties
                .entry(pd.name.name.clone())
                .or_insert_with(|| pd.body.clone());
        }
    }
    // Variant names more than one `enum` declares. `const_vals` folds every
    // variant into one flat, name-keyed table with `or_insert`, so the first
    // enum to declare a name wins and the second silently inherits its
    // index: given `enum RdResp { OKAY, SLVERR }` and
    // `enum WrResp { SLVERR, OKAY }`, a bare `OKAY` substitutes 0 when
    // `WrResp.OKAY` is 1. That first-wins rule is inherited from v1's
    // `enum_variants` map and its v0 "variant names are globally unique"
    // assumption, which is tolerable for a constraint-solver token — the
    // constraint is at least self-consistent — but not for a VALUE, where
    // it is a wrong number with no diagnostic (harc#666).
    //
    // The owning enum is known here and thrown away by the flat table, so
    // record the ambiguity instead and reject a value use of one of these
    // names. Only value position: constraint lowering resolves through its
    // own path and keeps the documented first-wins behaviour, so a program
    // whose only use of an ambiguous name is inside a `keep` still lowers,
    // and both backends still agree about it.
    //
    // A name a `const` claims is NOT ambiguous — `Item::Const` uses a plain
    // `insert` while variants use `or_insert`, so the `const` wins whatever
    // the source order, and that is a defined answer rather than a guess.
    let mut variant_owners: HashMap<&str, Vec<&str>> = HashMap::new();
    for it in &file.items {
        if let Item::Enum(e) = it {
            // A name repeated WITHIN one enum is a malformed enum, not an
            // ambiguity between two of them; an index is still well defined.
            let mut seen: std::collections::HashSet<&str> = std::collections::HashSet::new();
            for v in &e.variants {
                if seen.insert(v.name.as_str()) {
                    variant_owners
                        .entry(v.name.as_str())
                        .or_default()
                        .push(e.name.name.as_str());
                }
            }
        }
    }
    let const_names: std::collections::HashSet<&str> = file
        .items
        .iter()
        .filter_map(|it| match it {
            Item::Const(c) => Some(c.name.name.as_str()),
            _ => None,
        })
        .collect();
    let ambiguous_variants: HashMap<String, String> = variant_owners
        .into_iter()
        .filter(|(name, owners)| owners.len() > 1 && !const_names.contains(name))
        .map(|(name, owners)| (name.to_string(), owners.join("`, `")))
        .collect();

    // Keep each folded value with its declaration provenance so substitutions
    // preserve the declared width and signedness in every lowering context.
    let consts = const_vals.clone();
    // `extern function name(...) -> ret` (spec §9) names — calls to
    // these lower to `CallTarget::ExternFn`; the file-scope `extern "C"`
    // forward declarations are emitted by `emit_extern_fn_decls`. Shared
    // across every lowering context (an extern fn is a PURE call,
    // callable wherever a pure helper is — its parameters are not
    // restricted to scalars; see `lower_extern_fn_call`).
    let extern_fn_decls: HashMap<String, &crate::ast::ExternFnDecl> = file
        .items
        .iter()
        .filter_map(|it| match it {
            Item::ExternFn(f) => Some((f.name.name.clone(), f)),
            _ => None,
        })
        .collect();

    // Enum names, so transaction fields of enum type lower as scalars
    // (v1 flattens them to `int64_t` members with index values).
    let enum_names: HashSet<String> = file
        .items
        .iter()
        .filter_map(|it| match it {
            Item::Enum(e) => Some(e.name.name.clone()),
            _ => None,
        })
        .collect();

    // Covergroup schemas, in file order. An uninstantiated declaration has
    // no observable state or sampler registration, so do not make an inert
    // declaration block the whole TB-IR program. v1 emits a struct for every
    // declaration, but defers hook validation until an instance is created;
    // it likewise never runs an impure sampler without an instance. Keep the
    // same semantic boundary by requiring successful lowering only for
    // referenced covergroup types. Keep every inert declaration that already
    // lowers cleanly: common-object planning still owns those structural types
    // even when no test instantiates them.
    let referenced_covgroups = referenced_covergroup_names(&file);
    let mut covgroup_ids: HashMap<String, CovgroupId> = HashMap::new();
    let mut covgroups: Vec<CovgroupSchema> = Vec::new();
    for it in &file.items {
        if let Item::Covergroup(g) = it {
            let lowered = covergroups::lower_covergroup(
                g,
                &helper_registry,
                &extern_fn_decls,
                &const_vals,
                &ambiguous_variants,
            );
            let schema = match lowered {
                Ok(schema) => schema,
                Err(LowerError::Unsupported { .. } | LowerError::NotImplemented { .. })
                    if !referenced_covgroups.contains(&g.name.name) =>
                {
                    continue;
                }
                Err(error) => return Err(error),
            };
            covgroup_ids.insert(g.name.name.clone(), CovgroupId(covgroups.len() as u32));
            covgroups.push(schema);
        }
    }
    // Record schemas (`transaction` declarations), in file order. All
    // declarations lower (even unreferenced ones — v1 emits a struct
    // for each), so unsupported transaction shapes are rejected here
    // rather than dropped.
    let mut record_ids: HashMap<String, RecordId> = HashMap::new();
    // PRE-SCAN: assign a `RecordId` to every transaction (file order) then
    // every struct (file order) BEFORE lowering any field body. A struct
    // field may name another struct declared later (forward reference) or a
    // transaction, so the full name→id map must exist before `field_ir_type`
    // resolves a nested-record field type. Ids are stable: the second pass
    // pushes schemas in exactly this order, so `RecordId(k)` indexes
    // `record_schemas[k]`. A struct sharing a name with a transaction (or
    // another struct) resolves ambiguously, so reject the collision.
    let mut record_order: Vec<(SourceId, &Item)> = Vec::new();
    for (item_index, it) in file.items.iter().enumerate() {
        if let Item::Transaction(t) = it {
            record_ids.insert(t.name.name.clone(), RecordId(record_order.len() as u32));
            record_order.push((file.item_source(item_index), it));
        }
    }
    for (item_index, it) in file.items.iter().enumerate() {
        if let Item::Struct(s) = it {
            let name = &s.name.name;
            if record_ids.contains_key(name) {
                return Err(LowerError::Invalid(format!(
                    "struct `{name}` collides with a transaction or struct of the same name"
                )));
            }
            record_ids.insert(name.clone(), RecordId(record_order.len() as u32));
            record_order.push((file.item_source(item_index), it));
        }
    }
    // Second pass: lower each transaction/struct body's fields with the full
    // `record_ids` map in scope, so a nested-record field type resolves to
    // `IrType::Record(rid)` (native nested records — v1 parity). A struct is
    // the shared value-record shape (v1's `emit_struct_record` routes through
    // `emit_record_struct`, exactly as transactions do), so a `let r : S`
    // resolves `S` via `record_ids` and every record-local op (`RecordInit`
    // / `RecordFieldWrite` / `Expr::RecordField`) works for free.
    let guarded_transactions: HashSet<_> = record_order
        .iter()
        .filter_map(|(_, item)| match item {
            Item::Transaction(t)
                if t.body.iter().any(|item| matches!(item, crate::ast::TxnBodyItem::When(_))) =>
            {
                record_ids.get(&t.name.name).copied()
            }
            _ => None,
        })
        .collect();
    let mut record_schemas: Vec<RecordSchema> = Vec::new();
    for (source_id, it) in record_order {
        let schema = match it {
            Item::Transaction(t) => records::lower_transaction(
                t,
                &enum_names,
                &record_ids,
                &const_vals,
                &diagnostics,
                source_id,
            )?,
            Item::Struct(s) => records::lower_struct(
                s,
                &enum_names,
                &record_ids,
                &const_vals,
                &diagnostics,
                source_id,
            )?,
            _ => unreachable!("record_order holds only transactions and structs"),
        };
        for field in &schema.fields {
            if matches!(field.ty, IrType::Record(id) if guarded_transactions.contains(&id)) {
                return Err(not_implemented(
                    &format!("nested transaction with `when` subtype blocks in field `{}.{}`", schema.name, field.name),
                    "guarded transactions must be randomized directly; v1 drops guards when randomizing an enclosing record",
                    V1Status::SilentlyMisLowers,
                ));
            }
        }
        record_schemas.push(schema);
    }
    // Reject recursive / mutually-recursive nested records: an outer struct
    // that transitively contains itself would emit an infinite C++ struct.
    records::check_no_record_cycles(&record_schemas)?;
    // Regblock schemas (`regblock` declarations), in file order. The
    // mirror is a synthetic value-record (one scalar field per
    // register), pushed into the records table right after the
    // transactions so its `RecordId` is stable; the `RegblockSchema`
    // carries the offset/width/access metadata access lowering needs.
    // The regblock name doubles as the mirror record's name, so a
    // `let regs : R` resolves `R` to the synthetic record via
    // `record_ids` exactly like a transaction local.
    // `record_ids` restricted to transactions and structs — exactly
    // `Emitter::is_record_type`. Taken before the regblock loop below
    // adds every regblock's mirror record to `record_ids`.
    let declared_record_names: std::collections::HashSet<String> =
        record_ids.keys().cloned().collect();
    let mut regblock_ids: HashMap<String, RegblockId> = HashMap::new();
    let mut regblock_schemas: Vec<ir::RegblockSchema> = Vec::new();
    for it in &file.items {
        if let Item::Regblock(r) = it {
            let name = &r.name.name;
            if record_ids.contains_key(name) {
                return Err(LowerError::Invalid(format!(
                    "regblock `{name}` collides with a transaction or struct of the same name"
                )));
            }
            let rec_id = RecordId(record_schemas.len() as u32);
            let (rec, schema) = regblock::lower_regblock(r, rec_id, &const_vals)?;
            // A regblock's MIRROR record joins `record_ids` here, which
            // makes that map a superset of `Emitter::is_record_type`
            // (transactions ∪ structs) from this point on. Anything
            // asking "is this a declared record?" the way v1 asks it —
            // `record_leaf_fate`'s `is_record` — must use
            // `declared_record_names`, captured above, or it answers yes
            // for a regblock and calls a flattened `int64_t l;` a
            // faithful member.
            record_ids.insert(name.clone(), rec_id);
            record_schemas.push(rec);
            regblock_ids.insert(name.clone(), RegblockId(regblock_schemas.len() as u32));
            regblock_schemas.push(schema);
        }
    }

    // Name -> declared parameter names, parameter types, and return type.
    // The names are carried (not just membership) so `lower_extern_fn_call` can check a named
    // argument against the DECLARATION rather than against an invented
    // list; the types so the call site can check each argument against
    // the slot it is entering.
    let extern_fns: ExternFnTable = extern_fn_decls
        .iter()
        .map(|(k, d)| {
            (
                k.clone(),
                (
                    d.params.iter().map(|p| p.name.name.clone()).collect(),
                    d.params
                        .iter()
                        .map(|p| helpers::slot_ir_type(p.ty.as_ref(), &record_ids))
                        .collect(),
                    helpers::slot_ir_type(d.return_ty.as_ref(), &record_ids),
                ),
            )
        })
        .collect();
    // Extern declarations are emitted even when never called. A named
    // signature type classified as a Verilated handle becomes `V{name}*`,
    // but only the DUT model's header is in scope. Reject every other
    // handle at its declaration, using the emitter's classifier so the
    // preflight rule stays aligned with the generated ABI.
    let dut_types: std::collections::HashSet<&str> = file
        .items
        .iter()
        .filter_map(|it| match it {
            Item::Test(t) => Some(t),
            _ => None,
        })
        .flat_map(|t| t.items.iter())
        .filter_map(|ti| match ti {
            TestItem::Let(l) if l.name.name == "dut" => match l.ty.as_ref() {
                Some(TypeExpr::Named { name, .. }) => name.segments.last().map(|s| s.name.as_str()),
                _ => None,
            },
            _ => None,
        })
        .collect();
    let bad_handle = |t: Option<&TypeExpr>| -> Option<String> {
        let t = t?;
        // A top-level handle is valid only for the DUT model itself.
        if let Some(n) = crate::codegen::source_transform::verilated_handle_name(t) {
            if !dut_types.contains(n) {
                return Some(n.to_string());
            }
        }
        // Container element names are pasted directly into their C++
        // types, so only emitted record schemas are valid. The DUT is not
        // an exception here: a container uses `Top`, while the available
        // model type is `VTop`.
        let n = crate::codegen::source_transform::element_type_name(t)?;
        (!record_ids.contains_key(n)).then(|| n.to_string())
    };
    // File order, not `extern_fn_decls` order: that is a `HashMap`, so
    // iterating it named a different offender run to run on the same
    // input. `emit_extern_fn_decls` walks `file.items`; so does this.
    for (item_index, it) in file.items.iter().enumerate() {
        let Item::ExternFn(decl) = it else { continue };
        if let Some((param, span)) = decl.params.iter().find_map(|param| {
            helpers::nested_string_type_span(param.ty.as_ref()).map(|span| (param, span))
        }) {
            diagnostics.record(file.item_source(item_index), span);
            return Err(not_implemented(
                &format!(
                    "extern function `{}` parameter `{}` whose type contains `String`",
                    decl.name.name, param.name.name
                ),
                "String containers and aggregates are not supported; v1 erases a nested String leaf to `uint64_t` for queue, event, and fixed-vector extern parameters",
                V1Status::SilentlyMisLowers,
            ));
        }
        if let Some(span) = helpers::nested_string_type_span(decl.return_ty.as_ref()) {
            diagnostics.record(file.item_source(item_index), span);
            return Err(not_implemented(
                &format!(
                    "extern function `{}` return type containing `String`",
                    decl.name.name
                ),
                "String containers and aggregates are not supported; v1 erases a nested String leaf to `uint64_t` for queue, event, and fixed-vector extern returns",
                V1Status::SilentlyMisLowers,
            ));
        }
        let bad = decl
            .params
            .iter()
            .find_map(|p| {
                bad_handle(p.ty.as_ref()).map(|ty| (format!("parameter `{}`", p.name.name), ty))
            })
            .or_else(|| {
                bad_handle(decl.return_ty.as_ref()).map(|ty| ("return type".to_string(), ty))
            });
        if let Some((where_, ty)) = bad {
            return Err(LowerError::Invalid(format!(
                "`extern function {}` names `{ty}` in its {where_}; both backends paste \
                 that name into the generated C++ with no declaration behind it, so the \
                 translation unit does not compile. Across the extern boundary pass \
                 scalars, a `list`/`Vec` of them, or a sequence of a declared \
                 `transaction`/`struct`",
                decl.name.name
            )));
        }
    }

    // Addrmap declarations (`addrmap A via H { instance ... }`), in file
    // order. Resolved per-binding at the `let chip : A = bind helper`
    // site (each instance becomes its own shifted-offset mirror local).
    // No `TbProgram`-level schema: the binding context carries everything
    // access lowering and the Run-function mirror inits need, and dump-ir
    // surfaces it through the regblock binding list. See
    // `src/ir/lower/addrmap.rs`.
    let mut addrmap_decls: HashMap<String, &AddrmapDecl> = HashMap::new();
    for it in &file.items {
        if let Item::Addrmap(a) = it {
            let name = &a.name.name;
            if regblock_ids.contains_key(name) || record_ids.contains_key(name) {
                return Err(LowerError::Invalid(format!(
                    "addrmap `{name}` collides with a regblock, transaction, or struct of \
                     the same name"
                )));
            }
            if addrmap_decls.insert(name.clone(), a).is_some() {
                return Err(LowerError::Invalid(format!(
                    "addrmap `{name}` is declared more than once"
                )));
            }
        }
    }

    // Every `regblock` and `addrmap` DECLARATION name. A `let` whose
    // declared type names one of these is an INSTANTIATION and requires
    // `= bind <helper>`; see the guard in `stmts::lower_let`. Built once
    // and handed to EVERY `LowerCtx`, because the hole it closes is
    // reachable from a hookable method and a `tseq` body, not just from
    // test scope.
    let regblock_instance_names = regblock_instance_names(&regblock_ids, &addrmap_decls);

    // `tseq` (transaction-sequence) declarations: name → element record
    // type. Validated up front (the element type must be a declared
    // record); the bodies lower to `FunctionKind::Tseq` functions after
    // the pure helpers (so FunctionIds stay sequential). Threaded into
    // every `LowerCtx` so a `let txns = Name(...)` resolves the call edge
    // and a `for t in txns` resolves the iteration.
    let tseq_records = tseqs::collect_tseq_records(
        &file,
        &record_ids,
        &consts,
        &diagnostics,
        FunctionId(helper_registry.pure_count() as u32),
    )?;

    // Type names referenced as a by-value sub-component FIELD of some
    // `env`/`agent` declaration. A purely-structural DUT-poking BFM
    // transactor routes to the composite-component table ONLY when it
    // appears here (an env must hold it by value); standalone it stays a
    // `TransactorSchema`. (Other component-routed transactor shapes —
    // event-driven / reactive-monitor — route regardless of placement, so
    // this set only changes the BFM trailing arm of
    // `transactor_is_component`.) Computed once and reused at every
    // `transactor_is_component(t, env_held)` site below.
    let env_held_type_names: HashSet<String> = file
        .items
        .iter()
        .filter_map(|it| match it {
            // NB: a `testbench` parses as `Item::Env` with
            // `ComponentKind::Testbench` — exclude it. A testbench FIELD
            // (`xt : Xt active`) is a top-level instance binding, NOT an
            // env holding the transactor by value; the BFM there stays a
            // `TransactorSchema`. Only true `env`/`agent` sub-fields force
            // the component routing.
            Item::Env(c)
                if matches!(
                    c.kind,
                    crate::ast::ComponentKind::Env | crate::ast::ComponentKind::Agent
                ) =>
            {
                Some(c)
            }
            Item::Agent(c) => Some(c),
            _ => None,
        })
        .flat_map(|c| c.items.iter())
        .filter_map(|ci| match ci {
            crate::ast::ComponentItem::Field(f) => match &f.ty {
                TypeExpr::Named { name, .. } => name.segments.last().map(|s| s.name.clone()),
                _ => None,
            },
            _ => None,
        })
        .collect();
    let env_held = |t: &crate::ast::TransactorDecl| env_held_type_names.contains(&t.name.name);

    // Transactor names, for the file gate + testbench-field validation
    // (schemas lower after pure helpers so FunctionIds line up).
    let mut transactor_ids: HashMap<String, TransactorId> = HashMap::new();
    let mut n_transactors = 0u32;
    for it in &file.items {
        if let Item::Transactor(t) = it {
            // A pure analysis-source transactor (event port + no DUT
            // field) routes to the composite-component table instead of
            // the DUT-poking `TransactorSchema` (classified below).
            if components::transactor_is_component(t, env_held(t), &record_ids)
                && !components::transactor_has_target_threads(t)
            {
                continue;
            }
            if transactor_ids
                .insert(t.name.name.clone(), TransactorId(n_transactors))
                .is_some()
            {
                return Err(LowerError::Invalid(format!(
                    "duplicate transactor declaration `{}`",
                    t.name.name
                )));
            }
            n_transactors += 1;
        }
    }

    // Scoreboard schemas (`scoreboard` declarations), in file order. All
    // declarations lower (even unreferenced ones — v1 emits a struct for
    // each), so unsupported scoreboard shapes are rejected here rather
    // than dropped. The ids feed the testbench-field validation below.
    let mut scoreboard_ids: HashMap<String, ScoreboardId> = HashMap::new();
    let mut scoreboard_schemas: Vec<ScoreboardSchema> = Vec::new();
    for (item_index, it) in file.items.iter().enumerate() {
        if let Item::Scoreboard(c) = it {
            // A method-bearing scoreboard needs per-instance state, so it
            // routes to the composite-component table instead of the
            // data-only `ScoreboardSchema` (classified below).
            if components::scoreboard_is_component(c) {
                continue;
            }
            let schema = scoreboards::lower_scoreboard(
                c,
                &record_ids,
                &declared_record_names,
                &enum_names,
                &const_vals,
                &diagnostics,
                file.item_source(item_index),
            )?;
            if scoreboard_ids
                .insert(
                    c.name.name.clone(),
                    ScoreboardId(scoreboard_schemas.len() as u32),
                )
                .is_some()
            {
                return Err(LowerError::Invalid(format!(
                    "duplicate scoreboard declaration `{}`",
                    c.name.name
                )));
            }
            scoreboard_schemas.push(schema);
        }
    }

    // The set of every composite-component type that lowers to a
    // `ComponentSchema` (env, method-bearing scoreboard, analysis-source
    // transactor, agent). A field of one of these types is a
    // composite-component binding — valid both as a test-scope `let` and
    // (since the testbench-field-binding slice) as a `testbench` field.
    // Must stay in lockstep with the `comp_sources` classification below.
    let component_type_names: HashSet<String> = file
        .items
        .iter()
        .filter_map(|it| match it {
            Item::Scoreboard(c) if components::scoreboard_is_component(c) => {
                Some(c.name.name.clone())
            }
            Item::Transactor(t)
                if components::transactor_is_component(t, env_held(t), &record_ids) =>
            {
                Some(t.name.name.clone())
            }
            Item::Env(c) if matches!(c.kind, crate::ast::ComponentKind::Env) => {
                Some(c.name.name.clone())
            }
            Item::Agent(c) if matches!(c.kind, crate::ast::ComponentKind::Agent) => {
                Some(c.name.name.clone())
            }
            Item::Sequencer(c) => Some(c.name.name.clone()),
            _ => None,
        })
        .collect();

    // Analysis-source transactors deliberately route through the composite
    // component table, but unlike envs and scoreboards they retain the
    // transactor mode contract at a direct testbench binding.
    let mode_sensitive_analysis_source_names: HashSet<String> = file
        .items
        .iter()
        .filter_map(|it| match it {
            Item::Transactor(t)
                if components::transactor_has_mode_sensitive_analysis_surface(t, &record_ids) =>
            {
                Some(t.name.name.clone())
            }
            _ => None,
        })
        .collect();

    // Always-on analysis monitors have no active surface to select. Keep the
    // #538 compatibility policy even when another shape classifier also sees
    // them (for example, because they have a periodic observation handler):
    // modeless and `passive` are valid, while `active` is meaningless.
    let always_on_analysis_source_names: HashSet<String> = file
        .items
        .iter()
        .filter_map(|it| match it {
            Item::Transactor(t)
                if components::transactor_is_analysis_source(t, &record_ids)
                    && !components::transactor_has_mode_sensitive_analysis_surface(
                        t,
                        &record_ids,
                    ) =>
            {
                Some(t.name.name.clone())
            }
            _ => None,
        })
        .collect();

    // Consumers whose subscribing `on` handler is active-only. Their
    // `passive` instance registers no subscriber at all, so an `emit`
    // into its `in event` is silently dropped — checked ahead of the
    // analysis-source gates, which accept `passive` and would otherwise
    // claim such a type first (a consumer that also declares an `out
    // event` is an analysis source too).
    let active_only_consumer_names: HashSet<String> = file
        .items
        .iter()
        .filter_map(|it| match it {
            Item::Transactor(t) if components::transactor_is_active_only_consumer(t) => {
                Some(t.name.name.clone())
            }
            _ => None,
        })
        .collect();

    // Preserve the source declaration kind after shape-based routing into the
    // component table. This distinguishes always-on transactor monitors (where
    // `passive` is a compatible ownership annotation) from actual structural
    // env/agent/scoreboard/sequencer fields, which reject transactor modes.
    let component_transactor_names: HashSet<String> = file
        .items
        .iter()
        .filter_map(|it| match it {
            Item::Transactor(t)
                if components::transactor_is_component(t, env_held(t), &record_ids) =>
            {
                Some(t.name.name.clone())
            }
            _ => None,
        })
        .collect();

    // The subset of composite-component types that are event-driven
    // *transactors* (`in event<T>` + `on <ev>` consumer BFM). They route
    // to a `ComponentSchema` but, being transactors, accept an
    // explicit `active`/`passive` instance mode at a binding site. A passive
    // instance retains the always-on surface; active-only member access stays
    // rejected and active-only handler registration is omitted.
    let event_driven_transactor_names: HashSet<String> = file
        .items
        .iter()
        .filter_map(|it| match it {
            Item::Transactor(t) if components::transactor_is_event_driven(t) => {
                Some(t.name.name.clone())
            }
            _ => None,
        })
        .collect();
    // Reactive monitor / checker transactors (cycle-trigger / periodic
    // `on` handlers, no `in event` consumer pipe). These route to the
    // composite-component table AND accept a `passive` instance mode (the
    // observation half is always-on, with no `when active` registration to
    // suppress). A subset of `event_driven_transactor_names`.
    let reactive_monitor_names: HashSet<String> = file
        .items
        .iter()
        .filter_map(|it| match it {
            Item::Transactor(t) if components::transactor_is_reactive_monitor(t) => {
                Some(t.name.name.clone())
            }
            _ => None,
        })
        .collect();
    // DUT-poking hookable BFM transactors (hookable methods + a DUT
    // handle, no `on`/bound). They route to a `ComponentSchema` when an
    // `env` holds one by value or when an event field needs component event
    // lowering, but remain
    // transactors at a binding site, so an instance requires an explicit
    // mode (same as `event_driven_transactor_names`). A passive instance
    // retains always-on state and handlers while methods inside `when active`
    // stay unavailable. A disjoint subset of `component_type_names`.
    let dut_poking_bfm_names: HashSet<String> = file
        .items
        .iter()
        .filter_map(|it| match it {
            Item::Transactor(t)
                if components::transactor_is_dut_poking_bfm(t, env_held(t), &record_ids) =>
            {
                Some(t.name.name.clone())
            }
            _ => None,
        })
        .collect();
    // Handler-less DUT-attached event hosts with no `when active` surface.
    // Both explicit modes preserve their always-on event field, while v1
    // rejects a missing mode because the host is still a transactor.
    let always_on_dut_event_host_names: HashSet<String> = file
        .items
        .iter()
        .filter_map(|it| match it {
            Item::Transactor(t)
                if components::transactor_is_always_on_dut_event_host(t, &record_ids) =>
            {
                Some(t.name.name.clone())
            }
            _ => None,
        })
        .collect();

    // Function-library transactors (pure methods, no DUT/event/`on`). They
    // route to a `ComponentSchema` and, being transactors, tolerate an
    // `active`/`passive` mode at a binding site — the mode is inert (a
    // function library has no `when active` registration to gate), so any
    // mode (or none) is accepted, exactly as a reactive monitor is.
    let function_library_names: HashSet<String> = file
        .items
        .iter()
        .filter_map(|it| match it {
            Item::Transactor(t) if components::transactor_is_function_library(t) => {
                Some(t.name.name.clone())
            }
            _ => None,
        })
        .collect();
    // DUT-attached passive helper / monitor transactors. Their hookables
    // live in the always-on body rather than `when active`, so `passive`
    // instances keep the same callable monitor surface.
    let passive_helper_names: HashSet<String> = file
        .items
        .iter()
        .filter_map(|it| match it {
            Item::Transactor(t) if components::transactor_is_passive_helper(t) => {
                Some(t.name.name.clone())
            }
            _ => None,
        })
        .collect();

    // File-level construct gate: anything outside the MVP subset is an
    // explicit Unsupported, never silently dropped.
    for (item_index, it) in file.items.iter().enumerate() {
        match it {
            Item::Use(_)
            | Item::Domain(_)
            | Item::Test(_)
            | Item::Covergroup(_)
            | Item::Function(_)
            | Item::Transaction(_)
            | Item::Const(_)
            | Item::Enum(_)
            // Struct declarations already lowered to record schemas above
            // (with their own Unsupported rejections); inert here.
            | Item::Struct(_)
            | Item::Bus(_)
            // Free-standing `relation` declarations (spec §4.2) are
            // reusable constraint sets. They are inert at this gate: a
            // relation only contributes constraints when a
            // `randomize(t) with R(t)` call inlines its body, and that
            // inlining happens entirely in the typed constraint backend
            // (`constraints::typed_lower` expands relation calls — block
            // and alias forms, recursively — before Z3). The TB-IR
            // randomize lowering keys off the solver problem table
            // (`randomize_problem_ids`), which is built from the same
            // expanded constraints v1 sees, so the relation declaration
            // itself needs no IR shape — only acceptance here.
            | Item::Relation(_)
            // SVA-style `property NAME ... end property` declarations
            // (spec). A property is inert until referenced by an
            // `assert property NAME` / `cover property NAME` site; v1
            // builds a name→body table up front and only emits an
            // executable concurrent check at the reference site. The
            // TB-IR test-body lowering rejects `assert property` and
            // named-property `assert` (see `stmts.rs`), so an accepted
            // property declaration can only be observed via a reference
            // that is itself still rejected — i.e. an unreferenced
            // property is observably inert under both codegens. Accept
            // the declaration here; the reference gate stays closed.
            | Item::Property(_)
            // `extern function name(...) -> ret` (spec §9) — a C
            // reference model linked via `--ref-src`. Inert at this
            // gate: the file-scope `extern "C"` forward declaration is
            // emitted by `emit_extern_fn_decls`, and call sites resolve
            // through `extern_fns` to a `CallTarget::ExternFn` (raw
            // symbol name). The declaration itself carries no IR shape.
            | Item::ExternFn(_)
            | Item::Transactor(_)
            // Scoreboard declarations already lowered to schemas above
            // (with their own Unsupported rejections); they are inert
            // until a testbench binds one as a field.
            | Item::Scoreboard(_)
            | Item::Regblock(_)
            // Addrmap declarations are collected into `addrmap_decls`
            // above and resolved per `let chip : A = bind helper`
            // binding (each instance becomes its own shifted-offset
            // mirror local); inert at this gate.
            | Item::Addrmap(_)
            // `package Name ... end package` — an aspect container (spec
            // §3.6). Inert under BOTH backends: `merge_for_sim` passes a
            // package through whole (it does not hoist the `extend`
            // blocks inside), and a package's contents only take effect
            // at an `apply` site, which no backend lowers. v1 has no
            // `Item::Package` arm at all, so it ignores the declaration
            // outright; accepting it here matches that exactly, and the
            // `apply` gate below is what actually reports the gap.
            | Item::Package(_) => {}
            // `extend` was already folded by merge_for_sim; a survivor
            // means the merge didn't apply (e.g. dump-ir on a lone
            // extension file).
            Item::Extend(_) => {
                return Err(LowerError::Invalid(
                    "an unmerged `extend` block reached TBIR lowering; pass the base test file alongside the extension"
                        .to_string(),
                ));
            }
            // A `sequencer` is a composite component (analysis-source
            // shape: `out event<T>` + hookable `emit` methods). It is
            // lowered through the component-cluster path below and binds
            // only as a test-scope component or an env/agent sub-component
            // (a sequencer testbench field is rejected via
            // `component_type_names`); inert at this gate.
            Item::Sequencer(_) => {}
            // `tseq` declarations are validated by `collect_tseq_records`
            // (element type must be a declared record) and lowered to
            // `FunctionKind::Tseq` functions below — inert at this gate.
            Item::Tseq(_) => {}
            Item::Env(c) | Item::Agent(c) => {
                if used_tbs.contains(&c.name.name) {
                    for item in &c.items {
                        if let ComponentItem::Field(field) = item {
                            if let Some(span) =
                                helpers::nested_string_type_span(Some(&field.ty))
                            {
                                diagnostics.record(file.item_source(item_index), span);
                                return Err(not_implemented(
                                    &format!(
                                        "testbench `{}` field `{}` whose type contains `String`",
                                        c.name.name, field.name.name
                                    ),
                                    "String containers and aggregates are not supported in persistent fields; v1 erases nested String leaves to `uint64_t` storage",
                                    V1Status::SilentlyMisLowers,
                                ));
                            }
                        }
                        let ComponentItem::Hookable(method) = item else {
                            continue;
                        };
                        if let Some((param, span)) = method.params.iter().find_map(|param| {
                            helpers::nested_string_type_span(param.ty.as_ref())
                                .map(|span| (param, span))
                        }) {
                            diagnostics.record(file.item_source(item_index), span);
                            return Err(not_implemented(
                                &format!(
                                    "testbench `{}` method `{}` parameter `{}` whose type contains `String`",
                                    c.name.name, method.name.name, param.name.name
                                ),
                                "String containers and aggregates are not supported; v1 erases nested String leaves to `uint64_t` in testbench-method parameters",
                                V1Status::SilentlyMisLowers,
                            ));
                        }
                        if let Some(span) =
                            helpers::nested_string_type_span(method.return_ty.as_ref())
                        {
                            diagnostics.record(file.item_source(item_index), span);
                            return Err(not_implemented(
                                &format!(
                                    "testbench `{}` method `{}` return type containing `String`",
                                    c.name.name, method.name.name
                                ),
                                "String containers and aggregates are not supported; v1 erases nested String leaves to `uint64_t` in testbench-method returns",
                                V1Status::SilentlyMisLowers,
                            ));
                        }
                    }
                    validate_testbench_component(
                        c,
                        &components,
                        &covgroup_ids,
                        &record_ids,
                        &enum_names,
                        &transactor_ids,
                        &scoreboard_ids,
                        &component_type_names,
                        &mode_sensitive_analysis_source_names,
                        &always_on_analysis_source_names,
                        &active_only_consumer_names,
                        &component_transactor_names,
                        &event_driven_transactor_names,
                        &reactive_monitor_names,
                        &dut_poking_bfm_names,
                        &always_on_dut_event_host_names,
                        &function_library_names,
                        &passive_helper_names,
                    )?;
                } else if matches!(
                    c.kind,
                    crate::ast::ComponentKind::Env | crate::ast::ComponentKind::Agent
                ) {
                    // A composite `env`/`agent` used as a test-scope
                    // component (`let env : AnalysisEnv` / `let tagger :
                    // Tagger`) is lowered through the component-cluster
                    // path below — inert at this gate (its items are
                    // validated by the component schema builder).
                } else {
                    // An unreferenced testbench declaration is inert. v1 emits
                    // only the selected test/impl, and no call site can observe
                    // this declaration, so it need not poison the suite.
                }
            }
            // Declarations are inert until referenced. Their executable
            // reference sites retain the precise diagnostic.
            Item::Pseq(_) | Item::CoverSequence(_) | Item::ExternalModule(_) => {}
            Item::Apply(_) => {
                return Err(not_implemented(
                    "a file-scope `apply` item",
                    "v1 drops the aspect activation without resolving its name",
                    V1Status::SilentlyMisLowers,
                ));
            }
        }
    }

    let mut prog = TbProgram {
        requires_sv_preparation: sv_semantics,
        sv_relations: if sv_semantics {
            file.items.iter().filter_map(|item| match item {
                Item::Relation(relation) => Some((relation.name.name.clone(), relation.clone())),
                _ => None,
            }).collect()
        } else {
            Default::default()
        },
        sv_constants: sv_semantics.then(|| {
            const_vals.iter().filter_map(|(name, value)| {
                Some((name.clone(), sv_constants::as_expr(value)?))
            }).collect()
        }),
        probes: program_probes,
        covgroups,
        records: record_schemas,
        scoreboards: scoreboard_schemas,
        regblocks: regblock_schemas,
        ..TbProgram::default()
    };

    // Program-wide side tables. Shared by reference across every
    // function lowered below so the handles they mint (a
    // `Terminator::Randomize`'s `ConstraintRef`, a `Stmt::PropertyCheck`'s
    // `PropertyCheckId`, a `Stmt::CoverCheck`'s `CoverCheckId`) are
    // globally-unique indices into one table each. Drained into `prog`
    // once all functions are lowered.
    let side_tables: RefCell<SideTables> = RefCell::new(SideTables::default());
    // Typed solver problem table (constraint-IR layer) — the source of
    // the per-site `problem_id` handle. Built from the SAME desugared
    // `file` v1 uses (`cpp_tb` desugars, then builds the table), so the
    // randomize-target spans this table is keyed by match the spans the
    // lowering sees. Drives `ConstraintSite::problem_id`.
    let solver_table = if sv_semantics {
        crate::solver::problem_table::TypedSolverProblemTable { entries: Vec::new() }
    } else {
        crate::solver::problem_table::build_typed_solver_problem_table(&file)
    };

    // Randomize-target source site → problem-id, keyed exactly like v1's
    // `runtime_randomize_problem_ids` (only Z3-ready sites populate).
    let mut randomize_problem_ids: HashMap<SourceSite, u64> = HashMap::new();
    for entry in &solver_table.entries {
        let crate::solver::problem_table::TypedSolverProblemSource::RandomizeSite {
            source_id,
            span,
            ..
        } = entry.source
        else {
            continue;
        };
        match &entry.build {
            crate::solver::problem_table::TypedSolverProblemBuild::Z3 { typed, .. } => {
                randomize_problem_ids.insert(SourceSite::new(source_id, span), typed.problem_id.0);
            }
            crate::solver::problem_table::TypedSolverProblemBuild::LowerError(errs) => {
                if let Some(err) = surface_constraint_lower_error(errs) {
                    let error_span = errs
                        .iter()
                        .find(|error| {
                            error.is_relation_error()
                                || matches!(
                                    error,
                                    crate::constraints::typed_lower::LowerError::DisallowedInConstraint {
                                        what: "string literal",
                                        ..
                                    } | crate::constraints::typed_lower::LowerError::SignednessMismatch {
                                        declared: true,
                                        ..
                                    }
                                )
                        })
                        .map(|error| error.span())
                        .unwrap_or(span);
                    diagnostics.record(source_id, error_span);
                    return Err(err);
                }
            }
            _ => {}
        }
    }

    // The table above only collects randomize sites in `test` and
    // `tseq` bodies, so the check just above never saw a
    // `randomize ... with` written inside a component method body, an
    // `on` handler, a lifecycle phase, a transactor body or a free
    // function. Those sites are not skipped at EMISSION — both
    // backends route them through `cpp_tb::emit_randomize_for_site`,
    // which lowers the constraint itself — so the identical
    // `Band(r, hi = 2000, lo = 1000)` that a test body now refuses was
    // reaching C++ with the bounds swapped, from TB-IR as much as from
    // v1. `build_component_scope_problem_table` covers those bodies; it
    // is read for its diagnostics and nothing else, so no `problem_id`
    // from it is ever observable. It is not a strict complement of the
    // emission table — a `testbench` lifecycle phase lands in BOTH,
    // because `desugar_impl_for_test_in_file` (run above) folds those
    // blocks into the bound test while leaving the component intact.
    // The duplicate costs nothing: both tables produce the same error
    // and the first one wins.
    let component_table = if sv_semantics {
        crate::solver::problem_table::TypedSolverProblemTable { entries: Vec::new() }
    } else {
        crate::solver::problem_table::build_component_scope_problem_table(&file)
    };
    for entry in &component_table.entries {
        if let crate::solver::problem_table::TypedSolverProblemBuild::LowerError(errs) =
            &entry.build
        {
            if let Some(err) = surface_constraint_lower_error(errs) {
                let (source_id, fallback_span) = match entry.source {
                    crate::solver::problem_table::TypedSolverProblemSource::TransactionTemplate {
                        source_id,
                        span,
                        ..
                    }
                    | crate::solver::problem_table::TypedSolverProblemSource::RandomizeSite {
                        source_id,
                        span,
                        ..
                    } => (source_id, span),
                };
                let error_span = errs
                    .iter()
                    .find(|error| {
                        error.is_relation_error()
                            || matches!(
                                error,
                                crate::constraints::typed_lower::LowerError::DisallowedInConstraint {
                                    what: "string literal",
                                    ..
                                } | crate::constraints::typed_lower::LowerError::SignednessMismatch {
                                    declared: true,
                                    ..
                                }
                            )
                    })
                    .map(|error| error.span())
                    .unwrap_or(fallback_span);
                diagnostics.record(source_id, error_span);
                return Err(err);
            }
        }
    }

    // Record-level `keep` clauses as AST exprs, by transaction/struct
    // name. Spec §4: these are part of every `randomize(t)` of that
    // type, merged ahead of any call-site `with {...}` body (v1's
    // record-keep merge in `StmtKind::Randomize`).
    let mut record_bodies: HashMap<String, Vec<crate::ast::TxnBodyItem>> = HashMap::new();
    let mut record_fields: HashMap<String, Vec<crate::ast::Field>> = HashMap::new();
    for it in &file.items {
        match it {
            Item::Transaction(t) => {
                record_bodies.insert(t.name.name.clone(), t.body.clone());
                record_fields.insert(
                    t.name.name.clone(),
                    t.body
                        .iter()
                        .filter_map(|item| match item {
                            crate::ast::TxnBodyItem::Field(field) => Some(field.clone()),
                            _ => None,
                        })
                        .collect(),
                );
            }
            Item::Struct(s) => {
                record_bodies.insert(s.name.name.clone(), s.body.clone());
                record_fields.insert(s.name.name.clone(), s.fields.clone());
            }
            _ => {}
        }
    }
    let mut record_keeps: HashMap<String, Vec<crate::ast::Expr>> = HashMap::new();
    for (name, body) in &record_bodies {
        let keeps =
            crate::codegen::source_transform::collect_record_keeps(body, &record_bodies, &record_fields);
        if !keeps.is_empty() {
            record_keeps.insert(name.clone(), keeps);
        }
    }

    // Eagerly lower pure helpers (declaration order) so call sites can
    // stay `ir::Expr::Call` and backends emit them as plain C++ functions.
    // Records are visible so scalar-valued pure helpers can hold host-side
    // record locals in their file-scope C++ bodies.
    let mut helper_ctx = LowerCtx {
        source_id: SourceId::default(),
        diagnostics: diagnostics.clone(),
        sv_semantics,
        dut_field: "dut".to_string(),
        tb_field: None,
        cov_fields: HashMap::new(),
        covgroups: Vec::new(),
        clock_names: Vec::new(),
        allow_scheduler_time_waits: false,
        record_ids: record_ids.clone(),
        records: prog.records.clone(),
        // Deliberately empty: bus bindings and transactor fields are
        // test-scope, so a pure helper body can never resolve one —
        // which structurally enforces the design seam rule that
        // `TransactorMethod` call edges never appear in pure-helper
        // bodies.
        bus_bindings: HashMap::new(),
        bus_origins: HashMap::new(),
        transactor_fields: HashMap::new(),
        target_transactor_fields: HashMap::new(),
        passive_transactor_fields: HashSet::new(),
        transactors: Vec::new(),
        heartbeat_transactor_fields: Default::default(),
        heartbeat_transactor_storage: HashMap::new(),
        scoreboard_fields: HashMap::new(),
        scoreboards: Vec::new(),
        consts: consts.clone(),
        properties: properties.clone(),
        owner: None,
        ambiguous_variants: ambiguous_variants.clone(),
        enum_names: HashSet::new(),
        tb_scalar_fields: HashMap::new(),
        tb_queue_fields: HashMap::new(),
        tb_record_fields: Vec::new(),
        regblock_callbacks: HashMap::new(),
        tb_methods: HashMap::new(),
        tb_method_functions: HashMap::new(),
        test_scope_lets: HashSet::new(),
        regblock_instance_types: regblock_instance_names.clone(),
        regblock_bindings: HashMap::new(),
        regblock_init_order: Vec::new(),
        addrmap_bindings: HashMap::new(),
        addrmap_init_order: Vec::new(),
        bare_transactor_fields: HashSet::new(),
        target_state: HashMap::new(),
        components: Vec::new(),
        component_fields: HashMap::new(),
        component_modes: HashMap::new(),
        // Pure helpers cannot randomize records (that statement is outside
        // the pure scan subset), but declaration lowerers reuse this context
        // when constructing method contexts that can host `randomize`.
        record_keeps: record_keeps.clone(),
        randomize_problem_ids: HashMap::new(),
        tseqs: HashMap::new(),
        // Pure helpers never access the DUT (probes are test-scope only).
        probes: HashMap::new(),
        partial_probe_names: HashSet::new(),
        // Extern fns are PURE calls — callable from a pure helper body.
        extern_fns: extern_fns.clone(),
        // Marker calls never appear in helper/tseq/method bodies — only in
        // the shared-lifecycle desugar output for run/check (#619 M4a).
        tb_lifecycle_fns: HashMap::new(),
    };
    for (item_index, it) in file.items.iter().enumerate() {
        let Item::Function(fd) = it else { continue };
        let Some(entry) = helper_registry.get(&fd.name.name) else {
            continue;
        };
        // On duplicate names the registry keeps the last declaration;
        // only lower that one (single definition per name downstream).
        if !entry.pure || !std::ptr::eq(entry.decl, fd) {
            continue;
        }
        let id = FunctionId(prog.functions.len() as u32);
        debug_assert_eq!(entry.function, Some(id));
        let f = helper_ctx.with_source(file.item_source(item_index), |item_ctx| {
            helpers::lower_pure_helper(id, fd, &helper_registry, item_ctx, &side_tables)
        })?;
        prog.functions.push(f);
    }

    // `tseq` bodies, in file order: one `FunctionKind::Tseq` function
    // each, recorded as `name → FunctionId` so the test body can resolve
    // a `let txns = Name(...)` call edge. A tseq body holds record locals
    // and `randomize`, so its ctx carries the records / keep / problem-id
    // / tseq tables — but no test-scope bindings (a tseq cannot poke the
    // DUT, a bus, or a transactor field; those are test-scope only).
    let mut tseq_ctx = LowerCtx {
        source_id: SourceId::default(),
        diagnostics: diagnostics.clone(),
        sv_semantics,
        dut_field: "dut".to_string(),
        tb_field: None,
        cov_fields: HashMap::new(),
        covgroups: Vec::new(),
        clock_names: Vec::new(),
        allow_scheduler_time_waits: true,
        record_ids: record_ids.clone(),
        records: prog.records.clone(),
        bus_bindings: HashMap::new(),
        bus_origins: HashMap::new(),
        transactor_fields: HashMap::new(),
        target_transactor_fields: HashMap::new(),
        passive_transactor_fields: HashSet::new(),
        transactors: Vec::new(),
        heartbeat_transactor_fields: Default::default(),
        heartbeat_transactor_storage: HashMap::new(),
        scoreboard_fields: HashMap::new(),
        scoreboards: Vec::new(),
        consts: consts.clone(),
        properties: properties.clone(),
        owner: None,
        ambiguous_variants: ambiguous_variants.clone(),
        enum_names: HashSet::new(),
        tb_scalar_fields: HashMap::new(),
        tb_queue_fields: HashMap::new(),
        tb_record_fields: Vec::new(),
        regblock_callbacks: HashMap::new(),
        tb_methods: HashMap::new(),
        tb_method_functions: HashMap::new(),
        test_scope_lets: HashSet::new(),
        regblock_instance_types: regblock_instance_names.clone(),
        regblock_bindings: HashMap::new(),
        regblock_init_order: Vec::new(),
        addrmap_bindings: HashMap::new(),
        addrmap_init_order: Vec::new(),
        bare_transactor_fields: HashSet::new(),
        target_state: HashMap::new(),
        components: Vec::new(),
        component_fields: HashMap::new(),
        component_modes: HashMap::new(),
        record_keeps: record_keeps.clone(),
        randomize_problem_ids: randomize_problem_ids.clone(),
        tseqs: tseq_records.clone(),
        // tseq generator bodies never access the DUT.
        probes: HashMap::new(),
        partial_probe_names: HashSet::new(),
        extern_fns: extern_fns.clone(),
        // Marker calls never appear in helper/tseq/method bodies — only in
        // the shared-lifecycle desugar output for run/check (#619 M4a).
        tb_lifecycle_fns: HashMap::new(),
    };
    for (item_index, it) in file.items.iter().enumerate() {
        let Item::Tseq(decl) = it else { continue };
        let (expected_id, elem, _, _) = &tseq_records[&decl.name.name];
        let id = FunctionId(prog.functions.len() as u32);
        debug_assert_eq!(id, *expected_id);
        let f = tseq_ctx.with_source(file.item_source(item_index), |item_ctx| {
            tseqs::lower_tseq(
                id,
                decl,
                elem.clone(),
                item_ctx,
                &helper_registry,
                &side_tables,
            )
        })?;
        prog.functions.push(f);
    }

    // Transactor declarations, in file order: one schema each plus one
    // `TbFunction` (kind `TransactorBody`) per method. All declarations
    // lower (even unreferenced ones), so unsupported transactor shapes
    // are rejected here rather than dropped.
    for (item_index, it) in file.items.iter().enumerate() {
        let Item::Transactor(t) = it else { continue };
        if components::transactor_is_component(t, env_held(t), &record_ids)
            && !components::transactor_has_target_threads(t)
        {
            continue;
        }
        let id = TransactorId(prog.transactors.len() as u32);
        debug_assert_eq!(Some(&id), transactor_ids.get(&t.name.name));
        let saved_probes = std::mem::replace(&mut helper_ctx.probes, suite_probes.clone());
        let saved_partial_probe_names = std::mem::replace(
            &mut helper_ctx.partial_probe_names,
            suite_probe_catalog.partial_component_probe_names.clone(),
        );
        let lowered = helper_ctx.with_source(file.item_source(item_index), |item_ctx| {
            transactors::lower_transactor(
                id,
                t,
                FunctionId(prog.functions.len() as u32),
                &helper_registry,
                item_ctx,
                &buses,
                &downstream_bus_binds,
                &side_tables,
            )
        });
        helper_ctx.probes = saved_probes;
        helper_ctx.partial_probe_names = saved_partial_probe_names;
        let (schema, funcs) = lowered?;
        prog.transactors.push(schema);
        prog.functions.extend(funcs);
    }

    // Composite-component declarations (env/agent cluster, flat-struct
    // subset): method-bearing scoreboards, analysis-source transactors,
    // and the `env`s that compose them. Classified in file order; an
    // `env`'s sub-component fields and `connect` edges resolve against
    // the component ids assigned here.
    //
    // Two passes, like transactors: (1) build schemas (fields + method
    // signatures, reserving FunctionIds), (2) lower method bodies with a
    // ctx that knows the component table. `agent`/`sequencer` decls are
    // rejected precisely (they need the event-handler / sequencer slices,
    // out of this subset).
    let mut comp_sources: Vec<components::CompSource<'_>> = Vec::new();
    let mut comp_source_ids = Vec::new();
    let mut component_ids: HashMap<String, ir::ComponentId> = HashMap::new();
    for (item_index, it) in file.items.iter().enumerate() {
        let (name, src) = match it {
            Item::Scoreboard(c) if components::scoreboard_is_component(c) => {
                (&c.name.name, components::CompSource::Scoreboard(c))
            }
            Item::Transactor(t)
                if components::transactor_is_component(t, env_held(t), &record_ids) =>
            {
                (&t.name.name, components::CompSource::Transactor(t))
            }
            Item::Env(c) if matches!(c.kind, crate::ast::ComponentKind::Env) => {
                (&c.name.name, components::CompSource::Env(c))
            }
            Item::Agent(c) if matches!(c.kind, crate::ast::ComponentKind::Agent) => {
                (&c.name.name, components::CompSource::Agent(c))
            }
            Item::Sequencer(c) => (&c.name.name, components::CompSource::Sequencer(c)),
            _ => continue,
        };
        let cid = ir::ComponentId(comp_sources.len() as u32);
        if component_ids.insert(name.clone(), cid).is_some() {
            return Err(LowerError::Invalid(format!(
                "duplicate component declaration `{name}`"
            )));
        }
        comp_sources.push(src);
        comp_source_ids.push(file.item_source(item_index));
    }
    // Pass 1: schemas. FunctionIds count up from the current function
    // count (after pure helpers + transactor methods).
    let mut next_fn = prog.functions.len() as u32;
    // Every type NAME the file declares, in one set. `lower_field` uses it
    // for exactly one decision — telling a typo (`weird : NoSuchThing`,
    // which v1 turns into an undeclared `VNoSuchThing*`) from a declared
    // type that simply is not a supported sub-component kind (a
    // `covergroup`, which v1 handles correctly).
    //
    // Deliberately over-inclusive: a missing declaration can turn a supported
    // type into a false typo error, while an extra declaration only routes to
    // the normal unsupported-component-kind diagnostic.
    let declared_types: HashSet<String> = file
        .items
        .iter()
        .filter_map(|it| match it {
            Item::Env(c) => Some(c.name.name.clone()),
            Item::Agent(c) => Some(c.name.name.clone()),
            Item::Sequencer(c) => Some(c.name.name.clone()),
            Item::Scoreboard(c) => Some(c.name.name.clone()),
            Item::Transactor(t) => Some(t.name.name.clone()),
            Item::Transaction(r) => Some(r.name.name.clone()),
            Item::Struct(r) => Some(r.name.name.clone()),
            Item::Enum(e) => Some(e.name.name.clone()),
            Item::Covergroup(g) => Some(g.name.name.clone()),
            Item::Regblock(r) => Some(r.name.name.clone()),
            Item::Bus(b) => Some(b.name.name.clone()),
            Item::Addrmap(a) => Some(a.name.name.clone()),
            Item::Tseq(t) => Some(t.name.name.clone()),
            Item::Pseq(p) => Some(p.name.name.clone()),
            Item::CoverSequence(c) => Some(c.name.name.clone()),
            Item::Relation(r) => Some(r.name.name.clone()),
            Item::Property(p) => Some(p.name.name.clone()),
            Item::Domain(d) => Some(d.name.name.clone()),
            Item::Package(p) => Some(p.name.name.clone()),
            Item::ExternalModule(m) => Some(m.name.name.clone()),
            // Not type names under any spelling: consts, functions,
            // extern fns, tests, `use`, `apply`, `extend`.
            _ => None,
        })
        .collect();
    for (src, source_id) in comp_sources.iter().zip(comp_source_ids.iter().copied()) {
        let schema = components::lower_component_schema(
            src,
            source_id,
            &diagnostics,
            &component_ids,
            &scoreboard_ids,
            &record_ids,
            &covgroup_ids,
            &mut next_fn,
            &const_vals,
            &declared_types,
            &enum_names,
            &declared_record_names,
        )?;
        prog.components.push(schema);
    }
    components::validate_mode_metadata(&prog.components)?;
    components::validate_owned_component_cycles(&prog.components)?;
    // Pass 1b: resolve `connect` edges (env + agent components — both carry
    // a `connect` block wiring their sub-components), now that every
    // component schema (fields + methods) exists. An agent's
    // `sequencer.dispatched -> drv.req` bridge is the canonical case.
    let comp_snapshot = prog.components.clone();
    for (i, src) in comp_sources.iter().enumerate() {
        if let components::CompSource::Env(decl) | components::CompSource::Agent(decl) = src {
            let connects = components::resolve_connects(
                decl,
                ir::ComponentId(i as u32),
                &comp_snapshot[i],
                &comp_snapshot,
            )?;
            prog.components[i].connects = connects;
        }
    }
    // Pass 2: method bodies. A method ctx knows the component table (for
    // self-relative field access + sub-component method resolution) but
    // no test-scope fields. Bodies are lowered into placeholder
    // FunctionIds reserved in pass 1, then sorted into the functions
    // table (their ids are already contiguous from `start_fn`).
    let start_fn = prog.functions.len();
    let mut method_ctx = LowerCtx {
        source_id: SourceId::default(),
        diagnostics: diagnostics.clone(),
        sv_semantics,
        dut_field: "dut".to_string(),
        tb_field: None,
        cov_fields: HashMap::new(),
        covgroups: Vec::new(),
        clock_names: Vec::new(),
        allow_scheduler_time_waits: true,
        record_ids: record_ids.clone(),
        records: prog.records.clone(),
        bus_bindings: HashMap::new(),
        bus_origins: HashMap::new(),
        transactor_fields: HashMap::new(),
        target_transactor_fields: HashMap::new(),
        passive_transactor_fields: HashSet::new(),
        transactors: Vec::new(),
        heartbeat_transactor_fields: Default::default(),
        heartbeat_transactor_storage: HashMap::new(),
        scoreboard_fields: HashMap::new(),
        // A transactor body that pokes its own sub-scoreboard (`sb.writes =
        // ...` inside a cycle-trigger / on-handler) validates the scalar
        // field against the scoreboard schema, so the table must be visible
        // here even though method bodies are not bound at testbench scope.
        scoreboards: prog.scoreboards.clone(),
        consts: consts.clone(),
        properties: properties.clone(),
        owner: None,
        ambiguous_variants: ambiguous_variants.clone(),
        enum_names: HashSet::new(),
        tb_scalar_fields: HashMap::new(),
        tb_queue_fields: HashMap::new(),
        tb_record_fields: Vec::new(),
        regblock_callbacks: HashMap::new(),
        tb_methods: HashMap::new(),
        tb_method_functions: HashMap::new(),
        test_scope_lets: HashSet::new(),
        regblock_instance_types: regblock_instance_names.clone(),
        regblock_bindings: HashMap::new(),
        regblock_init_order: Vec::new(),
        addrmap_bindings: HashMap::new(),
        addrmap_init_order: Vec::new(),
        bare_transactor_fields: HashSet::new(),
        target_state: HashMap::new(),
        components: prog.components.clone(),
        component_fields: HashMap::new(),
        component_modes: HashMap::new(),
        // Component method bodies are not cataloged in the constraint-IR
        // problem table; a `randomize` inside one still merges declared
        // keeps, but lowers with no problem-id (v1's nullptr-descriptor
        // fallback).
        record_keeps: record_keeps.clone(),
        randomize_problem_ids: HashMap::new(),
        tseqs: tseq_records.clone(),
        // Shared component methods may access probes declared by every
        // test's `let dut` binding. Conflicts were rejected when the
        // canonical suite catalog was built above.
        probes: suite_probes.clone(),
        partial_probe_names: suite_probe_catalog.partial_component_probe_names.clone(),
        extern_fns: extern_fns.clone(),
        // Marker calls never appear in helper/tseq/method bodies — only in
        // the shared-lifecycle desugar output for run/check (#619 M4a).
        tb_lifecycle_fns: HashMap::new(),
    };
    let mut method_funcs: Vec<TbFunction> = Vec::new();
    for (i, src) in comp_sources.iter().enumerate() {
        let cid = ir::ComponentId(i as u32);
        let schema = prog.components[i].clone();
        // A bound-bus event-driven transactor's `on <ev>` handler bodies
        // drive the bound bus's handshake channels (`bus.<ch>.send/recv`,
        // `bus.<ch>.<sig>`). They lower exactly like the bound-initiator
        // BFM: the bound `BusDecl` is visible under the logical `bus` name and
        // lowered ports retain `BoundBus` provenance. Only that exceptional
        // bound-bus context needs a copy; ordinary component methods borrow
        // the reusable lowering context directly.
        let bodies = method_ctx.with_source(comp_source_ids[i], |source_ctx| {
            let bound_ctx;
            let body_ctx: &LowerCtx = if let Some(bus_name) = schema.bound_bus.as_deref() {
                let Some(bus) = buses.get(bus_name) else {
                    // The THIRD copy of this check — the consumer-BFM path.
                    // Same verdict as the two in `transactors.rs`: a
                    // NEVER-INSTANTIATED `transactor T bound to RegOp`
                    // emits an inert struct under v1 and the file compiles,
                    // so `Invalid` is too strong. Measured: v1's output for
                    // `bound to RegOp` and `bound to uint<8>` differ only in
                    // an auto-coverage solver-site id, and both compile.
                    return Err(not_implemented(
                        &format!(
                            "event-driven transactor `{}` bound to `{bus_name}`, which is \
                             not a `bus` declaration",
                            schema.name
                        ),
                        "v1 rejects it at every instantiation; only a never-instantiated \
                         declaration gets through, and there it emits an inert struct",
                        V1Status::Rejects,
                    ));
                };
                let mut bb = source_ctx.clone();
                bb.bus_bindings.insert(
                    transactors::INITIATOR_BUS_PLACEHOLDER.to_string(),
                    (*bus).clone(),
                );
                bb.bus_origins.insert(
                    transactors::INITIATOR_BUS_PLACEHOLDER.to_string(),
                    ir::PortOrigin::BoundBus,
                );
                bound_ctx = bb;
                &bound_ctx
            } else {
                source_ctx
            };
            components::lower_component_bodies(
                src,
                cid,
                &schema,
                body_ctx,
                &helper_registry,
                &side_tables,
            )
        })?;
        // Patch the schema's pass-1 clause placeholders with the
        // resolved period/max_idle expressions (they could only lower
        // once a body context existed).
        debug_assert_eq!(
            bodies.periodic_periods.len(),
            prog.components[i].periodic_handlers.len()
        );
        for (ph, period) in prog.components[i]
            .periodic_handlers
            .iter_mut()
            .zip(bodies.periodic_periods)
        {
            ph.period = period;
        }
        debug_assert_eq!(
            bodies.cycle_triggers.len(),
            prog.components[i].cycle_handlers.len()
        );
        for (ch, trigger) in prog.components[i]
            .cycle_handlers
            .iter_mut()
            .zip(bodies.cycle_triggers)
        {
            ch.trigger = trigger;
        }
        if let (Some(ws), Some((period, max_idle))) = (
            prog.components[i].watchdog.as_mut(),
            bodies.watchdog_clauses,
        ) {
            ws.period = period;
            ws.max_idle = max_idle;
        }
        method_funcs.extend(bodies.funcs);
    }
    // The reserved FunctionIds must be contiguous from `start_fn`.
    debug_assert_eq!(
        method_funcs.first().map(|f| f.id.0),
        if method_funcs.is_empty() {
            None
        } else {
            Some(start_fn as u32)
        }
    );
    let _ = start_fn;
    prog.functions.extend(method_funcs);

    // Reserve one canonical callable set for every source testbench type.
    // Test lowering may encounter multiple `impl` blocks for the same type;
    // their calls all target these FunctionIds rather than cloning/inlining
    // the method body into each test flow.
    let mut testbench_type_ids: HashMap<String, TestbenchTypeId> = HashMap::new();
    let mut testbench_type_for_test: HashMap<String, TestbenchTypeId> = HashMap::new();
    for it in &file.items {
        let Item::Test(test) = it else { continue };
        let type_name = tb_of_test
            .get(&test.name.name)
            .cloned()
            .unwrap_or_else(|| format!("{}_tb", test.name.name));
        let type_id = if let Some(id) = testbench_type_ids.get(&type_name) {
            *id
        } else {
            let id = TestbenchTypeId(prog.testbench_types.len() as u32);
            let mut methods = Vec::new();
            let mut declared_component_fields = Vec::new();
            if let Some(decl) = components.get(&type_name) {
                for item in &decl.items {
                    if let ComponentItem::Field(field) = item {
                        if let TypeExpr::Named { name, .. } = &field.ty {
                            if let Some(component) = name
                                .segments
                                .last()
                                .and_then(|segment| component_ids.get(&segment.name))
                            {
                                declared_component_fields
                                    .push((field.name.name.clone(), *component));
                            }
                        }
                    }
                    let ComponentItem::Hookable(method) = item else {
                        continue;
                    };
                    let method_id = ir::TestbenchMethodId(methods.len() as u32);
                    let param_tys = method
                        .params
                        .iter()
                        .map(|param| {
                            components::testbench_method_schema_ir_type(
                                &method.name.name,
                                &format!("parameter `{}`", param.name.name),
                                param.ty.as_ref(),
                                &component_ids,
                                &record_ids,
                                true,
                            )
                        })
                        .collect::<Result<Vec<_>, _>>()?;
                    let ret_ty = method
                        .return_ty
                        .as_ref()
                        .map(|ty| {
                            components::testbench_method_schema_ir_type(
                                &method.name.name,
                                "return type",
                                Some(ty),
                                &component_ids,
                                &record_ids,
                                true,
                            )
                        })
                        .transpose()?;
                    let module_param_types = method
                        .params
                        .iter()
                        .zip(&param_tys)
                        .map(|(param, ty)| {
                            if !matches!(ty, IrType::Unknown) {
                                return None;
                            }
                            match &param.ty {
                                Some(TypeExpr::Named { name, .. }) => {
                                    name.segments.last().map(|segment| segment.name.clone())
                                }
                                _ => None,
                            }
                        })
                        .collect::<Vec<_>>();
                    if method.return_ty.as_ref().is_some_and(|ty| {
                        matches!(ty, TypeExpr::Named { .. })
                            && matches!(ret_ty, Some(IrType::Unknown))
                    }) {
                        return Err(not_implemented(
                            &format!(
                                "testbench method `{}` returning a module value",
                                method.name.name
                            ),
                            "return a scalar, record, component value, or sequence instead",
                            V1Status::EmitsUncompilable,
                        ));
                    }
                    let function = FunctionId(prog.functions.len() as u32);
                    let param_names = method
                        .params
                        .iter()
                        .map(|param| param.name.name.clone())
                        .collect::<Vec<_>>();
                    let mut locals = param_names
                        .iter()
                        .cloned()
                        .zip(param_tys.iter().cloned())
                        .map(|(name, ty)| TypedLocal { name, ty })
                        .collect::<Vec<_>>();
                    let ret = ret_ty.as_ref().map(|ty| {
                        let local = LocalId(locals.len() as u32);
                        locals.push(TypedLocal {
                            name: "__ret".to_string(),
                            ty: ty.clone(),
                        });
                        local
                    });
                    prog.functions.push(TbFunction {
                        assignment_sources: Vec::new(),
                        condition_sources: Vec::new(),
                        sv_assignments: None,
                        sv_conditions: None,
                        write_sources: Vec::new(),
                        port_snapshots: std::collections::BTreeSet::new(),
                        sv_writes: None,
                        id: function,
                        name: format!("tb_method_{}_{}", id.0, method.name.name),
                        kind: FunctionKind::TestbenchMethod {
                            testbench: id,
                            method: method_id,
                            name: method.name.name.clone(),
                        },
                        params: param_names
                            .iter()
                            .cloned()
                            .zip(param_tys.iter().cloned())
                            .map(|(name, ty)| TypedParam { name, ty })
                            .collect(),
                        locals,
                        blocks: vec![BasicBlock {
                            stmts: Vec::new(),
                            terminator: Terminator::Return,
                        }],
                        entry: BlockId(0),
                        owner: None,
                        testbench_record_locals: Vec::new(),
                        ret,
                        implicit_returns: vec![BlockId(0)],
                    });
                    methods.push(TestbenchMethodSchema {
                        name: method.name.name.clone(),
                        function,
                        param_names,
                        param_tys,
                        module_param_types,
                        ret_ty,
                        hookable: method.is_hookable,
                        readonly: method.is_readonly,
                    });
                }
            }
            prog.testbench_types.push(TestbenchTypeSchema {
                name: type_name.clone(),
                methods,
                component_fields: declared_component_fields,
            });
            testbench_type_ids.insert(type_name.clone(), id);
            id
        };
        testbench_type_for_test.insert(test.name.name.clone(), type_id);
    }
    let mut lowered_testbench_types = HashSet::new();
    let mut testbench_method_heartbeat_fields = HashMap::new();

    // Preserve the native lifecycle representation added on main. These
    // functions coexist with canonical testbench methods and are used only
    // when HARC_TBIR_NATIVE_LIFECYCLE is enabled.
    let mut shared_lifecycle_fns: HashMap<String, HashMap<crate::ast::LifecyclePhase, FunctionId>> =
        HashMap::new();
    // Clone a bound initiator only when one test owns multiple *different*
    // bindings for that source type. The pristine template makes every clone
    // independent, while normal one-binding-per-test use retains the shared
    // source callable required by common-object planning.
    let mut bound_initiator_templates = HashMap::new();
    for (index, schema) in prog.transactors.iter().enumerate() {
        if schema.bound_bus.is_none()
            || schema.methods.is_empty()
            || !schema.target_methods.is_empty()
        {
            continue;
        }
        let functions = schema
            .methods
            .iter()
            .map(|method| prog.function(method.function).clone())
            .collect();
        bound_initiator_templates.insert(
            TransactorId(index as u32),
            BoundInitiatorTemplate {
                schema: schema.clone(),
                functions,
            },
        );
    }
    let mut bound_component_templates = HashMap::new();
    for (index, schema) in prog.components.iter().enumerate() {
        if schema.bound_bus.is_none() {
            continue;
        }
        let function_ids = component_function_ids(schema);
        let functions = function_ids
            .iter()
            .map(|function| prog.function(*function).clone())
            .collect();
        bound_component_templates.insert(
            ir::ComponentId(index as u32),
            BoundComponentTemplate {
                source: ir::ComponentId(index as u32),
                schema: schema.clone(),
                functions,
            },
        );
    }
    for (item_index, it) in file.items.iter().enumerate() {
        let Item::Test(t) = it else { continue };
        let testbench_type = testbench_type_for_test[&t.name.name];
        lower_test(
            t,
            testbench_type,
            &mut lowered_testbench_types,
            &mut testbench_method_heartbeat_fields,
            &tb_of_test,
            &components,
            &component_ids,
            &domains,
            &covgroup_ids,
            &record_ids,
            &regblock_ids,
            &addrmap_decls,
            &buses,
            &unresolved_use_names,
            &enum_names,
            &consts,
            file.item_source(item_index),
            diagnostics.clone(),
            sv_semantics,
            &ambiguous_variants,
            &properties,
            &extern_fns,
            &helper_registry,
            &record_keeps,
            &randomize_problem_ids,
            &tseq_records,
            &side_tables,
            &dut_poking_bfm_names,
            &always_on_dut_event_host_names,
            &shared_lifecycle_bodies,
            &mut shared_lifecycle_fns,
            &bound_initiator_templates,
            &bound_component_templates,
            &all_probe_meta,
            &mut prog,
        )?;
    }

    if require_test && prog.tests.is_empty() {
        return Err(LowerError::Invalid(
            "no `test` declaration found".to_string(),
        ));
    }
    let mut side_tables = side_tables.into_inner();
    side_tables.drain_pending_functions(&mut prog);
    prog.constraint_sites = side_tables.constraint_sites;
    prog.property_checks = side_tables.property_checks;
    prog.cover_checks = side_tables.cover_checks;
    prog.cycle_handlers = side_tables.cycle_handlers;
    reject_recursive_transactor_methods(&prog)?;
    // Resolve hook-triggered covergroups (`covergroup G @(drv.send(t) post)`)
    // now that transactor method tables exist; records the subscription
    // on the target method's `cov_hook_subs`.
    crate::ir::passes::covergroup_hooks::run(&mut prog)?;
    reject_suspending_synchronous_callbacks(
        &prog,
        &side_tables.synchronous_callbacks,
        &diagnostics,
    )?;
    crate::ir::component_ref_binding::validate(&prog)
        .map_err(LowerError::UnboundComponentRef)?;
    Ok(prog)
}

fn reject_suspending_synchronous_callbacks(
    prog: &TbProgram,
    callbacks: &[SynchronousCallbackSite],
    diagnostics: &LowerDiagnosticRecorder,
) -> Result<(), LowerError> {
    // The placement catalog is only needed to trace a callback's reachable
    // call graph. Avoid its whole-program SCC/fixpoint analysis for suites
    // that declare no synchronous callback at all.
    if callbacks.is_empty() {
        return Ok(());
    }
    let catalog = crate::ir::passes::callable_placement::analyze(prog)
        .map_err(|error| LowerError::Invalid(error.to_string()))?;
    for callback in callbacks {
        let body = prog.function(callback.function);
        let applicable_tests = match &body.kind {
            FunctionKind::TestHook {
                member:
                    ir::TestHookMember::StatementCycle(site)
                    | ir::TestHookMember::EventSubscription(site)
                    | ir::TestHookMember::MethodSubscription(site),
            } => prog
                .tests
                .iter()
                .filter(|test| test.name == site.owner.test)
                .collect::<Vec<_>>(),
            FunctionKind::TestHook { .. } => body
                .owner
                .into_iter()
                .flat_map(|owner| {
                    prog.tests
                        .iter()
                        .filter(move |test| test.testbench == owner)
                })
                .collect::<Vec<_>>(),
            FunctionKind::ComponentMethod { .. } => prog.tests.iter().collect::<Vec<_>>(),
            _ => prog.tests.iter().collect::<Vec<_>>(),
        };
        for test in applicable_tests {
            let Some(chain) = catalog
                .advance_time_chain_for_test(prog, callback.function, test)
                .map_err(|error| LowerError::Invalid(error.to_string()))?
            else {
                continue;
            };
            // Statement-position cycle handlers own scheduler slots. Their
            // directly lowered waits therefore suspend the handler coroutine
            // safely. A longer chain (or an intrinsic effect appended to the
            // root name) still denotes a synchronous callee such as a
            // blocking TLM method and must remain rejected.
            if matches!(callback.kind, SynchronousCallbackKind::StatementCycle)
                && chain.len() == 1
            {
                continue;
            }
            diagnostics.record(callback.source_id, callback.span);
            let names = chain.join(" -> ");
            return Err(LowerError::Invalid(format!(
                "{} `{}` may advance simulation time through `{names}` in test `{}`; synchronous lifecycle callbacks run inside checker dispatch and must complete without waiting",
                callback.kind.label(),
                body.name,
                test.name
            )));
        }
    }
    Ok(())
}

/// Reject recursive transactor-method call cycles.
///
/// A sibling call (`m()` inside another method of the same DUT-poking
/// transactor) lowers to a `Stmt::TransactorSelfCall` and emits as a
/// *synchronous* `<Transactor>_<method>(args)` invocation inside the
/// enclosing method's `std::function` lambda (see `codegen::tbir::func`,
/// "v1 hookables run synchronously — their waits advance the clock
/// directly instead of yielding to the scheduler"). A direct (`a -> a`)
/// or mutual (`a -> b -> a`) cycle therefore has no base case: each call
/// pushes a new C++ stack frame, so the program recurses one frame per
/// simulated cycle until the stack overflows — a runtime segfault with
/// no diagnostic.
///
/// The legacy v1 emitter declares method lambdas with `auto`, so a
/// self-reference fails to compile at the C++ level (a name used in its
/// own initializer has an incomplete type). The TB-IR emitter
/// predeclares each method as a `std::function` slot before assigning
/// the lambda (so forward sibling references compile) — which also lets
/// a recursive cycle compile cleanly and then crash. Catch the cycle
/// here, at lowering, mirroring the phase-call recursion guard in
/// `expand_phase_calls`.
fn reject_recursive_transactor_methods(prog: &TbProgram) -> Result<(), LowerError> {
    for x in &prog.transactors {
        let methods: Vec<(&str, FunctionId)> = x
            .methods
            .iter()
            .map(|m| (m.name.as_str(), m.function))
            .collect();
        reject_recursive_method_cycle_set(prog, &x.name, &methods)?;
    }
    // Env-held / function-library transactors route through the component
    // path, where sibling method calls appear as `ComponentCall {
    // base: SelfField, .. }`. Walk those method sets too, or a recursive
    // `env.drv.ping()` chain slips past the guard and recreates the
    // original stack-overflow-at-runtime bug.
    for c in &prog.components {
        let methods: Vec<(&str, FunctionId)> = c
            .methods
            .iter()
            .map(|m| (m.name.as_str(), m.function))
            .collect();
        if methods
            .iter()
            .any(|(_, f)| !sibling_callees(prog.function(*f)).is_empty())
        {
            reject_recursive_method_cycle_set(prog, &c.name, &methods)?;
        }
    }
    Ok(())
}

fn reject_recursive_method_cycle_set(
    prog: &TbProgram,
    owner_name: &str,
    methods: &[(&str, FunctionId)],
) -> Result<(), LowerError> {
    let names: Vec<&str> = methods.iter().map(|(name, _)| *name).collect();
    // Adjacency by method index: method -> sibling methods it calls.
    // Unknown callees (already rejected upstream by
    // `verify::check_transactor_self_call`) are skipped here.
    let adj: Vec<Vec<usize>> = methods
        .iter()
        .map(|(_, f)| {
            sibling_callees(prog.function(*f))
                .iter()
                .filter_map(|callee| names.iter().position(|&n| n == callee))
                .collect()
        })
        .collect();
    // DFS with white/gray/black coloring; a gray back-edge is a cycle.
    let mut color = vec![0u8; names.len()];
    let mut path: Vec<usize> = Vec::new();
    for start in 0..names.len() {
        if color[start] != 0 {
            continue;
        }
        if let Some(cycle) = find_method_cycle(start, &adj, &mut color, &mut path) {
            let rendered = cycle
                .iter()
                .map(|&i| names[i])
                .collect::<Vec<_>>()
                .join(" -> ");
            return Err(LowerError::Invalid(format!(
                "transactor `{owner_name}` has a recursive method-call cycle: {rendered}; \
                 transactor methods lower to synchronous calls and cannot recurse \
                 (it would overflow the C++ stack at runtime)"
            )));
        }
    }
    Ok(())
}

/// Sibling-method names called from a method body. DUT-poking transactor
/// methods use `Stmt::TransactorSelfCall`; component-path transactors use
/// `Stmt::ComponentCall { base: SelfField, .. }`. Both are synchronous
/// sibling-call edges, so scanning block statements is sufficient — no
/// nested-expression walk is needed.
fn sibling_callees(func: &TbFunction) -> Vec<String> {
    let mut out = Vec::new();
    for b in &func.blocks {
        for s in &b.stmts {
            match s {
                ir::Stmt::TransactorSelfCall { call, .. } => {
                    if let ir::Expr::Call(ir::CallTarget::TransactorSelfMethod { method, .. }, _) =
                        call
                    {
                        out.push(method.clone());
                    }
                }
                ir::Stmt::ComponentCall {
                    base: ir::ComponentBase::SelfField,
                    method,
                    ..
                } => out.push(method.clone()),
                _ => {}
            }
        }
    }
    out
}

/// DFS back-edge search. On a cycle, returns the node indices on the
/// cycle with the closing node repeated at the end (e.g. `[a, b, a]`,
/// or `[a, a]` for a direct self-call), so the caller can render the
/// loop. Method counts per transactor are tiny, so recursion is fine.
fn find_method_cycle(
    node: usize,
    adj: &[Vec<usize>],
    color: &mut [u8],
    path: &mut Vec<usize>,
) -> Option<Vec<usize>> {
    color[node] = 1; // gray (on the current DFS path)
    path.push(node);
    for &next in &adj[node] {
        if color[next] == 1 {
            let pos = path.iter().position(|&p| p == next).unwrap();
            let mut cyc = path[pos..].to_vec();
            cyc.push(next);
            return Some(cyc);
        }
        if color[next] == 0 {
            if let Some(c) = find_method_cycle(next, adj, color, path) {
                return Some(c);
            }
        }
    }
    path.pop();
    color[node] = 2; // black (fully explored)
    None
}

/// MVP testbench-component validation: every field must be the DUT
/// field (a non-HARC type, i.e. a Verilator module type), a covergroup
/// instance, an `active` transactor instance, or a scalar
/// (uint/sint/bits/bool) member — run/check-shared host state on the
/// `_tb` struct. Scoreboard / agent / env fields are post-MVP.
fn validate_testbench_component(
    c: &ComponentDecl,
    components: &HashMap<String, &ComponentDecl>,
    covgroup_ids: &HashMap<String, CovgroupId>,
    record_ids: &HashMap<String, RecordId>,
    // Every `enum` NAME in the file, for the shared
    // `v1_leaves_the_type_name_undeclared` rule at the queue-element seam.
    enum_names: &HashSet<String>,
    transactor_ids: &HashMap<String, TransactorId>,
    scoreboard_ids: &HashMap<String, ScoreboardId>,
    component_type_names: &HashSet<String>,
    mode_sensitive_analysis_source_names: &HashSet<String>,
    always_on_analysis_source_names: &HashSet<String>,
    active_only_consumer_names: &HashSet<String>,
    component_transactor_names: &HashSet<String>,
    event_driven_transactor_names: &HashSet<String>,
    reactive_monitor_names: &HashSet<String>,
    dut_poking_bfm_names: &HashSet<String>,
    always_on_dut_event_host_names: &HashSet<String>,
    function_library_names: &HashSet<String>,
    passive_helper_names: &HashSet<String>,
) -> Result<(), LowerError> {
    // The SEVENTH landing of the dropped-parameter-list construct, and
    // the only one that was not a mislabelled diagnostic but a hole:
    // nothing rejected it, so TB-IR silently mis-lowered it too.
    //
    // `ComponentDecl` has a `Testbench` kind, and it escapes every other
    // parameter check — `comp_sources` admits `Item::Env` only when the
    // kind is `Env`, so a testbench never reaches the composite arm in
    // `components.rs`. With a file-scope `const N = 9` in scope,
    // `testbench Tb #(N: int = 3)` lowered, VERIFIED and emitted, with
    // the reference bound to the const's 9 and byte-identical to the
    // same source with the parameter list deleted. (Without a const to
    // shadow, the unresolved-name path already caught it, which is why
    // only half the shape leaked.)
    //
    // That is the exact behaviour `V1Status::SilentlyMisLowers` is
    // documented as "the worst outcome, and the reason TB-IR refuses
    // rather than matching it" — and TB-IR was matching it.
    if !c.params.is_empty() {
        return Err(not_implemented(
            &format!("parameters on testbench `{}`", c.name.name),
            "v1 drops the parameter list entirely: a reference to one either fails to \
             resolve or silently picks up a same-named file-scope `const`, and the \
             parameter's own default is never used",
            V1Status::SilentlyMisLowers,
        ));
    }
    for ci in &c.items {
        match ci {
            ComponentItem::Field(f) => {
                if let TypeExpr::Named { name, mode, .. } = &f.ty {
                    let simple = name.segments.last().map(|s| s.name.as_str()).unwrap_or("");
                    if covgroup_ids.contains_key(simple) {
                        continue;
                    }
                    // Ahead of the analysis-source gates, and ONLY for the
                    // types they would otherwise claim: an analysis source
                    // that is also an active-only consumer. Both explicit
                    // modes are legal. A passive instance retains its
                    // always-on surface while activation-aware lowering
                    // blocks the `when active` event and registration omits
                    // its handler.
                    if active_only_consumer_names.contains(simple)
                        && (mode_sensitive_analysis_source_names.contains(simple)
                            || always_on_analysis_source_names.contains(simple))
                    {
                        continue;
                    }
                    if mode_sensitive_analysis_source_names.contains(simple) {
                        match mode {
                            Some(TransactorMode::Active) | Some(TransactorMode::Passive) => {
                                continue;
                            }
                            None => {
                                return Err(LowerError::Invalid(format!(
                                    "analysis-source transactor field `{}.{} : {simple}` has no \
                                     effective active/passive mode",
                                    c.name.name, f.name.name
                                )));
                            }
                        }
                    }
                    if always_on_analysis_source_names.contains(simple) {
                        if matches!(mode, Some(TransactorMode::Active)) {
                            return Err(LowerError::Invalid(format!(
                                "an `active` mode on composite-component testbench field \
                                 `{}.{} : {simple}` is invalid: only the passive ownership \
                                 annotation is accepted for an always-on analysis-source \
                                 component field",
                                c.name.name, f.name.name
                            )));
                        }
                        continue;
                    }
                    // A reactive monitor / checker transactor field (`mon :
                    // MemXactor passive`) routes to a `ComponentSchema`;
                    // its always-on cycle-trigger / periodic handlers
                    // register regardless of mode, so BOTH `active` and
                    // `passive` are accepted (and an unannotated instance
                    // defaults to the observation-only behavior). Checked
                    // before the event-driven gate (a monitor is a subset).
                    if reactive_monitor_names.contains(simple) {
                        continue;
                    }
                    if always_on_dut_event_host_names.contains(simple) {
                        match mode {
                            Some(TransactorMode::Active | TransactorMode::Passive) => continue,
                            None => {
                                return Err(LowerError::Invalid(format!(
                                    "always-on event transactor field `{}.{} : {simple}` needs \
                                     an `active`/`passive` mode annotation",
                                    c.name.name, f.name.name
                                )));
                            }
                        }
                    }
                    // A function-library transactor field (`model :
                    // ProtocolModel active`) routes to a `ComponentSchema`
                    // but is still a transactor: it tolerates an
                    // `active`/`passive` mode (inert — no `when active`
                    // registration to gate), so any mode (or none) is
                    // accepted. Checked before the composite-component gate,
                    // which otherwise rejects a mode on a component field.
                    if function_library_names.contains(simple) {
                        continue;
                    }
                    // A passive helper / monitor transactor has a DUT
                    // handle but no `when active` body, so its always-on
                    // hookables exist on passive instances.
                    if passive_helper_names.contains(simple) {
                        continue;
                    }
                    // An event-driven transactor field (`drv : SeqXactor
                    // active`) routes to a `ComponentSchema` but is still a
                    // transactor: it requires an explicit mode. A passive
                    // instance is still useful through its always-on state;
                    // activation-aware lowering blocks its `when active`
                    // surface and registration omits its handler.
                    if event_driven_transactor_names.contains(simple) {
                        match mode {
                            Some(TransactorMode::Active | TransactorMode::Passive) => continue,
                            None => {
                                // MEASURED: v1 refuses this too, with
                                // "transactor field `_tb.drv :
                                // CounterDrv` has no mode and ...", so
                                // the old `Unsupported` sent the user to
                                // a second error. A missing annotation
                                // is a program error under both
                                // backends.
                                //
                                return Err(LowerError::Invalid(format!(
                                    "event-driven transactor field `{}.{} : {simple}` needs \
                                     an `active`/`passive` mode annotation",
                                    c.name.name, f.name.name
                                )));
                            }
                        }
                    }
                    // A DUT-poking hookable BFM transactor field (`drv :
                    // CounterDriver active`). It routes to a
                    // `ComponentSchema` (so an env can hold one by value)
                    // but is still a transactor: its methods live under
                    // `when active`, so it requires an explicit mode —
                    // exactly like the event-driven gate above. A
                    // `passive` instance structurally lacks every active-only method,
                    // but retains its always-on state and handlers.
                    // Checked before the composite-component gate (which
                    // rejects any mode), since a BFM IS in
                    // `component_type_names`.
                    if dut_poking_bfm_names.contains(simple) {
                        match mode {
                            Some(TransactorMode::Active | TransactorMode::Passive) => continue,
                            None => {
                                // MEASURED, after a previous batch left
                                // this arm alone saying its shape had
                                // "no probe built for it". The probe is
                                // ten lines: a `when active` hookable
                                // transactor with a `dut` field, held by
                                // an `env` (which is what puts it in
                                // `dut_poking_bfm_names`), plus a
                                // mode-less testbench field of the same
                                // type. v1 refuses it with "transactor
                                // field `_tb.p : Poker` has no mode and
                                // no parent specifies one" — the exact
                                // error that made its two siblings
                                // above `Invalid`.
                                //
                                // "Not probed" is a reason to go and
                                // probe, not a reason to leave a false
                                // suggestion in place.
                                return Err(LowerError::Invalid(format!(
                                    "DUT-poking transactor field `{}.{} : {simple}` needs \
                                     an `active`/`passive` mode annotation",
                                    c.name.name, f.name.name
                                )));
                            }
                        }
                    }
                    // A composite-component type (method-bearing
                    // scoreboard, always-on analysis monitor, env, or
                    // agent) bound as a testbench field. A mode is not a
                    // property of these structural fields. `passive` stays
                    // accepted for the legacy analysis-monitor ownership
                    // annotation; `active` remains a loud rejection. Mode
                    // inheritance for nested transactors starts at a
                    // test-scope `let`, not at a reusable testbench field.
                    if component_type_names.contains(simple) {
                        if component_transactor_names.contains(simple) {
                            if matches!(mode, Some(TransactorMode::Active)) {
                                return Err(LowerError::Invalid(format!(
                                    "an `active` mode on composite-component testbench field \
                                     `{}.{} : {simple}` is invalid; only the passive ownership \
                                     annotation is accepted for an analysis-source component field",
                                    c.name.name, f.name.name
                                )));
                            }
                            continue;
                        }
                        if mode.is_some() {
                            return Err(LowerError::Invalid(format!(
                                "a transactor mode on structural component field `{}.{} : \
                                 {simple}`",
                                c.name.name, f.name.name
                            )));
                        }
                        continue;
                    }
                    if scoreboard_ids.contains_key(simple) {
                        // A scoreboard testbench field — data-only host
                        // state. Always accepted (no mode); the schema's
                        // own lowering already rejected unsupported field
                        // shapes.
                        continue;
                    }
                    if transactor_ids.contains_key(simple) {
                        // Mode rules mirror v1: a mode-less transactor
                        // field has nothing to inherit from at testbench
                        // scope. An `active` instance exposes its `when
                        // active` methods; a `passive` instance exposes
                        // only its passive surface — persistent state
                        // fields (kept, with their `default` initializer)
                        // and any always-on `on` handlers. The `when
                        // active` methods structurally do not exist on a
                        // passive instance (they are simply never callable
                        // — a call site would fail to resolve), so v1
                        // lowers a passive instance by keeping the state
                        // and omitting the active methods (#494 P0a/P1b).
                        // Multiple passive instances each get their own
                        // per-instance state struct (see `lower_test`).
                        match mode {
                            Some(TransactorMode::Active) | Some(TransactorMode::Passive) => {
                                continue
                            }
                            None => {
                                // MEASURED, same as the event-driven
                                // arm above: v1 refuses too, with
                                // "transactor field `_tb.p : Poker` has
                                // no mode and ...". The comment above
                                // already says the mode rules "mirror
                                // v1" — including this one, so pointing
                                // at v1 was never going to help.
                                return Err(LowerError::Invalid(format!(
                                    "transactor field `{}.{} : {simple}` needs an \
                                     `active`/`passive` mode annotation",
                                    c.name.name, f.name.name
                                )));
                            }
                        }
                    }
                    // Transaction/struct-typed testbench fields are
                    // shared host record state; validation only accepts
                    // the field type here. The concrete field list is
                    // collected in `lower_test`, where the per-testbench
                    // schema is available.
                    if record_ids.contains_key(simple) {
                        continue;
                    }
                    // env/agent component types are accepted by the
                    // `component_type_names` gate above; the only remaining
                    // entry in `components` here is a `sequencer`, which is
                    // out of the lowered subset entirely.
                    if components.contains_key(simple) {
                        return Err(LowerError::Invalid(format!(
                            "internal: component type `{simple}` for testbench field `{}` was \
                             catalogued but not assigned a component schema",
                            f.name.name
                        )));
                    }
                } else if let TypeExpr::Builtin {
                    name: BuiltinTy::Queue,
                    args,
                    ..
                } = &f.ty
                {
                    if f.default.is_some() {
                        // v1 emits the default into the member
                        // initializer (`HarcQueue<uint64_t> q = 0;`),
                        // and `HarcQueue` has no such constructor.
                        return Err(not_implemented(
                            &format!("a default on testbench queue field `{}`", f.name.name),
                            "queues default-construct empty; drop the `default`",
                            V1Status::EmitsUncompilable,
                        ));
                    }
                    components::lower_queue_elem(
                        &c.name.name,
                        &f.name.name,
                        args.first(),
                        record_ids,
                        enum_names,
                    )?;
                } else if matches!(
                    components::fixed_vec_elem_ir_type(&f.ty),
                    Some(IrType::FixedVec { .. })
                ) {
                    // A fixed-vector host field (`mem : Vec<T, N>`). v1
                    // emits `std::array<cty, N> mem{};` and `_tb.mem[i]`
                    // element access; tbir matches through the shared
                    // `field_scalar_cty` seam. A `default` is refused: v1
                    // emits `std::array<...> mem = <lit>;`, and `std::array`
                    // has no such constructor (measured).
                    if f.default.is_some() {
                        return Err(not_implemented(
                            &format!(
                                "a `default` on testbench fixed-vector field `{}`",
                                f.name.name
                            ),
                            "fixed vectors default-construct zero-filled; drop the `default`",
                            V1Status::EmitsUncompilable,
                        ));
                    }
                } else if tb_scalar_field_ir_type(&f.ty).is_none() {
                    return Err(not_implemented(
                        &format!(
                            "testbench field `{}` with a non-scalar, non-named type",
                            f.name.name
                        ),
                        "only nonzero-width uint/sint/bits/bool fields up to 1024 bits are lowered; v1 erases other builtin spellings to a scalar carrier",
                        V1Status::SilentlyMisLowers,
                    ));
                }
            }
            // Lifecycle blocks were folded into the test's scope by the
            // impl-for desugaring; the declaration itself is inert here.
            ComponentItem::Lifecycle(..) => {}
            // Helper methods are inert unless called; calls surface as
            // `Unsupported` at the call site during body lowering.
            ComponentItem::Hookable(_) => {}
            // Testbench-scoped `on ... end on` handler (issues #485, #494).
            // The periodic form (`on <N> cycles [phase post_eval]`) and the
            // cycle-trigger form (`on <bool-expr> [phase post_eval]`) both
            // lower to flow-owned services (see `lower_test`). The
            // event-subscription form (`on <ev>(arg)`) and pre/post method
            // hooks are not lowered at testbench scope — reject them by
            // their exact kind so the diagnostic points at the real gap.
            ComponentItem::OnHandler(h) => {
                if h.hook.is_some() {
                    // Same two-input shape as `components.rs`'s
                    // cycle-trigger hook arm, and the same verdict. v1
                    // drops the hook side and lowers the trigger as an
                    // ordinary testbench-scope cycle trigger:
                    //
                    //   * `on <bool-expr> pre` and `on <N> cycles pre` —
                    //     byte-identical to the same handler written
                    //     without the hook, so the ordering is silently
                    //     lost. (Anchored: deleting the handler does
                    //     change v1's output.) Note the periodic form
                    //     stays a PERIODIC handler under v1, not a cycle
                    //     trigger — the detail below says "a plain
                    //     handler of the same kind" for that reason.
                    //   * `on <obj>.<method> pre` — v1 emits
                    //     `(bool)(_tb.s.send)` against a `struct Sender`
                    //     whose members are `dut`, `_last_in_cycle` and
                    //     `_last_out_cycle`, which does not compile.
                    //
                    // `SilentlyMisLowers` is the worse of these and so
                    // the arm's label. The construct name says "handler
                    // hook" rather than "`<obj>.<method>` method hook"
                    // because two of the three inputs have no method in
                    // them.
                    return Err(not_implemented(
                        &format!(
                            "a testbench-scoped `pre`/`post` hook on an `on` handler in `{}`",
                            c.name.name
                        ),
                        "only periodic `on <N> cycles` and cycle-trigger `on <bool-expr>` \
                         handlers are lowered at testbench scope; v1 accepts a hook side, \
                         drops it and lowers the trigger as a plain handler of the same kind",
                        V1Status::SilentlyMisLowers,
                    ));
                }
                // Event subscriptions are registered at the beginning of the bound test's
                // run flow, through the same statement-position `on` lowering used inside
                // an impl body. The component declaration supplies ownership; the run flow
                // supplies the runtime lifetime and captures.
                // A periodic handler (`on <N> cycles`) or a cycle-trigger
                // handler (`on <bool-expr>`) is accepted; its period /
                // predicate is validated when `lower_test` lowers it.
            }
            // Testbench-level analysis wiring is resolved after its field
            // bindings have been collected in `lower_test`.
            ComponentItem::Connect(_) => {}
            _ => {
                return Err(not_implemented(
                    &format!(
                        "a `{}` item in testbench `{}`",
                        item_component_label(ci),
                        c.name.name
                    ),
                    "only fields, lifecycle phases, helper methods, and periodic `on <N> cycles` \
                     handlers are lowered at testbench scope; v1 either discards this item or emits \
                     it without a runnable registration",
                    V1Status::SilentlyMisLowers,
                ));
            }
        }
    }
    Ok(())
}

/// Human-readable kind for a `ComponentItem`, for testbench-scope
/// diagnostics (issue #485).
fn item_component_label(it: &ComponentItem) -> &'static str {
    match it {
        ComponentItem::Field(_) => "field",
        ComponentItem::Connect(_) => "connect",
        ComponentItem::OnHandler(_) => "on-handler",
        ComponentItem::TargetTlmThread(_) => "target thread",
        ComponentItem::Hookable(_) => "method",
        ComponentItem::Lifecycle(..) => "lifecycle phase",
        ComponentItem::Apply(_) => "apply",
        ComponentItem::Watchdog(_) => "watchdog",
    }
}

struct ResolvedTestMethodHook {
    params: Vec<TypedParam>,
}

/// Resolve a test-scope method hook against either a direct transactor field
/// or an arbitrarily nested composite-component path. This is the static
/// counterpart of the statement-position resolver in `stmts.rs`.
fn resolve_test_method_hook<'a>(
    prog: &TbProgram,
    transactor_fields: &HashMap<String, TransactorId>,
    passive_transactor_fields: &HashSet<String>,
    component_fields: &HashMap<String, ir::ComponentId>,
    component_modes: &HashMap<String, Option<ir::ComponentInstanceMode>>,
    handler: &crate::ast::OnHandler,
) -> Result<Option<ResolvedTestMethodHook>, LowerError> {
    let Some(mut path) = strict_method_hook_path(&handler.event) else {
        return Ok(None);
    };
    if path.first().map(String::as_str) == Some("_tb") {
        path.remove(0);
    }
    if path.len() < 2 {
        return Ok(None);
    }
    let method = path.pop().expect("method-hook path has a method");
    let receiver = path;
    let root = &receiver[0];

    if receiver.len() == 1 {
        if let Some(&xid) = transactor_fields.get(root) {
            let schema = prog.transactor(xid);
            let Some(target_method) = schema.method(&method) else {
                return Ok(None);
            };
            if !target_method.hookable
                || (target_method.active_only && passive_transactor_fields.contains(root))
            {
                return Ok(None);
            }
            let params = prog.function(target_method.function).params.clone();
            return Ok(Some(ResolvedTestMethodHook { params }));
        }
    }

    let Some(&head) = component_fields.get(root) else {
        return Ok(None);
    };
    let tail = &receiver[1..];
    let resolved = ir::resolve_component_path_mode(
        &prog.components,
        head,
        component_modes.get(root).copied().flatten(),
        tail,
    )
    .map_err(|err| {
        LowerError::Invalid(format!(
            "`on {}.{method}` hook has an invalid component path: {err}",
            receiver.join(".")
        ))
    })?;
    let schema = &prog.components[resolved.component.index()];
    let Some(target_method) = schema.method(&method) else {
        return Ok(None);
    };
    if !target_method.hookable {
        return Ok(None);
    }
    if matches!(target_method.activation, ir::Activation::ActiveOnly)
        && !matches!(
            resolved.effective_mode,
            Some(ir::ComponentInstanceMode::Active)
        )
    {
        return Err(LowerError::Invalid(format!(
            "active-only method hook `{}.{method}` is used through a passive component path",
            receiver.join(".")
        )));
    }
    let params = prog.function(target_method.function).params.clone();
    Ok(Some(ResolvedTestMethodHook { params }))
}

#[allow(clippy::too_many_arguments)]
fn lower_test(
    t: &TestDecl,
    testbench_type: TestbenchTypeId,
    lowered_testbench_types: &mut HashSet<TestbenchTypeId>,
    testbench_method_heartbeat_fields: &mut HashMap<TestbenchTypeId, HashSet<String>>,
    tb_of_test: &HashMap<String, String>,
    components: &HashMap<String, &ComponentDecl>,
    component_ids: &HashMap<String, ir::ComponentId>,
    domains: &HashMap<String, Result<i64, String>>,
    covgroup_ids: &HashMap<String, CovgroupId>,
    record_ids: &HashMap<String, RecordId>,
    regblock_ids: &HashMap<String, RegblockId>,
    addrmap_decls: &HashMap<String, &AddrmapDecl>,
    buses: &HashMap<String, &BusDecl>,
    unresolved_use_names: &HashSet<String>,
    // Every `enum` NAME in the file — the discriminator v1's payload
    // type mapping keys on (see `lower_event_payload`).
    enum_names: &HashSet<String>,
    consts: &HashMap<String, ConstVal>,
    source_id: SourceId,
    diagnostics: LowerDiagnosticRecorder,
    sv_semantics: bool,
    ambiguous_variants: &HashMap<String, String>,
    properties: &HashMap<String, crate::ast::Expr>,
    extern_fns: &ExternFnTable,
    helpers: &helpers::HelperRegistry<'_>,
    record_keeps: &HashMap<String, Vec<crate::ast::Expr>>,
    randomize_problem_ids: &HashMap<SourceSite, u64>,
    tseq_records: &tseqs::TseqTable,
    side_tables: &RefCell<SideTables>,
    dut_poking_bfm_names: &HashSet<String>,
    always_on_dut_event_host_names: &HashSet<String>,
    // #619 M4a: rewritten reusable-testbench lifecycle bodies (per
    // source-testbench name + phase), and the dedup map of the once-
    // lowered `TestbenchLifecycle` FunctionIds shared across binding tests.
    // Both empty when `HARC_TBIR_NATIVE_LIFECYCLE` is off.
    shared_lifecycle_bodies: &crate::codegen::source_transform::SharedLifecycleBodies,
    shared_lifecycle_fns: &mut HashMap<String, HashMap<crate::ast::LifecyclePhase, FunctionId>>,
    bound_initiator_templates: &HashMap<TransactorId, BoundInitiatorTemplate>,
    bound_component_templates: &HashMap<ir::ComponentId, BoundComponentTemplate>,
    suite_probe_meta: &HashMap<String, ProbeMeta>,
    prog: &mut TbProgram,
) -> Result<(), LowerError> {
    let test_id = ir::TestId(prog.tests.len() as u32);
    if !t.params.is_empty() {
        // The SIXTH landing of the dropped-parameter-list construct, and
        // the only one whose surface syntax is paren params
        // (`test T(N: int = 3)`) rather than `#(...)` — `parse_test`
        // accepts them, so this is reachable, while `impl X for Tb`
        // hard-codes an empty list.
        //
        // v1 behaves exactly as it does at the other five: with a
        // file-scope `const N = 9` in scope, the emitted C++ is
        // BYTE-IDENTICAL to the same test with the parameter list
        // deleted — `harc_assign(dut->rst, N)` binds to the const's 9
        // and the parameter's own default 3 appears nowhere. Rename the
        // parameter so nothing shadows it and v1 emits
        // `harc_assign(dut->rst, WIDE)` with `WIDE` declared on no line.
        return Err(not_implemented(
            "test parameters",
            "v1 drops the parameter list entirely: a reference to one either fails to \
             resolve or silently picks up a same-named file-scope `const`, and the \
             parameter's own default is never used",
            V1Status::SilentlyMisLowers,
        ));
    }

    let mut dut_type: Option<String> = None;
    // DUT-internal probe declarations on `let dut` (name → metadata).
    // Threaded into `LowerCtx::probes` so `dut.<probe>` accesses lower to
    // a `Probe`/`Force` `PortRef`. See docs/probe-signals.md.
    let mut probes: HashMap<String, ProbeMeta> = HashMap::new();
    let mut testbench_probes: Vec<ProbeId> = Vec::new();
    let mut clocks: Vec<&ClockDecl> = Vec::new();
    let mut scope: Option<&ScopeDecl> = None;
    let mut bare_stmts: Vec<SourcedStmt<'_>> = Vec::new();
    // Count of bare statements collected *before* the `scope` block was
    // seen, in test-item order. v1 emits the whole test (bare stmts +
    // scope phases) into one coroutine in source order, so a bare
    // statement that precedes the `scope` runs before setup/run, and one
    // that follows it runs after teardown. The run/check IR split (Run =
    // setup+run, Check = check+teardown, emitted back-to-back) preserves
    // that ordering by routing the pre-scope bare stmts to the front of
    // the run list and the post-scope ones to the tail of the check list.
    let mut n_bare_before_scope: usize = 0;
    // Test-scope `on <obj>.<method> pre/post` method hooks, retained in
    // `bare_stmts` so registration executes in exact test-item order. This
    // separate list exists only for early target validation and captured-let
    // promotion before the run/check functions are lowered.
    let mut method_hook_asts: Vec<&crate::ast::OnHandler> = Vec::new();
    // Candidate `on regs.REG` per-register write callbacks (`on
    // <ident>.<name>`, no hook side / period), carried as whole
    // statements so a non-regblock candidate can fall back to the
    // bare-statement path. Resolved against the regblock bindings +
    // lowered as `FunctionKind::TestHook` callbacks.
    let mut reg_cb_asts: Vec<SourcedStmt<'_>> = Vec::new();
    // Named `phase <name> ... end phase <name>` blocks (spec §7.2). Each
    // is callable by `<name>()` from the run/check body; the call site is
    // INLINED with the phase block's statements (v1 emits a `[&]() ->
    // void` lambda + a plain call — identical observable behavior, since
    // the body runs at the call site inside the run coroutine). Collected
    // in declaration order so a redeclaration is rejected.
    let mut phases: HashMap<String, &Block> = HashMap::new();
    let mut bus_bindings: Vec<ir::BusBindingSchema> = Vec::new();
    let mut bound_bus_instances: Vec<ir::BoundBusInstanceSchema> = Vec::new();
    let mut bus_binding_decls: HashMap<String, BusDecl> = HashMap::new();
    // Regblock bindings (`let regs : R = bind <helper>`), collected here
    // and validated after the testbench's transactor fields are known
    // (the `<helper>` must be an active transactor field). Each tuple is
    // (binding name, regblock id, helper field name).
    let mut regblock_binds: Vec<(String, RegblockId, String)> = Vec::new();
    // Addrmap bindings (`let chip : A = bind <helper>`), collected here
    // and resolved after the testbench's transactor fields are known.
    // Each tuple is (binding name, addrmap type name, helper field name).
    let mut addrmap_binds: Vec<(String, String, String)> = Vec::new();
    // Test-scope unbound-transactor instances (`let h : Xactor active`),
    // accessed by bare name. Merged into `transactor_fields` after the
    // testbench-field walk; collected here as (name, transactor id,
    // passive). Keeping the mode lets the shared call resolver expose
    // always-on state while rejecting methods declared in `when active`.
    let mut test_scope_xactors: Vec<(String, TransactorId, bool)> = Vec::new();
    // Test-scope covergroup instances are declaration markers rather than
    // function-local values. Collect them into the testbench coverage field
    // table so sampler lowering and diagnostics run exactly as they do for a
    // covergroup-typed testbench field.
    let mut test_scope_cov_fields: Vec<(String, CovgroupId)> = Vec::new();
    // Test-scope composite-component instances (`let env : AnalysisEnv`),
    // collected as (name, component id). Emitted as plain run-scope
    // locals + their `connect` push_backs.
    let mut test_scope_components: Vec<(
        String,
        ir::ComponentId,
        Option<ir::ComponentInstanceMode>,
    )> = Vec::new();
    // Bound-to target-side TLM responder instances (`let target : X
    // passive = bind <busbinding>`), collected as (instance, transactor
    // id, bus-binding field). Validated after the bus bindings are known.
    let mut target_tlm_binds: Vec<(String, TransactorId, String, Option<ir::ComponentId>, bool)> =
        Vec::new();
    // Bound-to initiator-side BFM instances (`let helper : H active =
    // bind <busbinding>`), collected as (instance, transactor id, bus-
    // binding field). The helper's `hookable` methods drive the bound
    // bus's channels; it is registered as a transactor field so the
    // regblock `via` frontdoor and bare `helper.method(...)` calls
    // resolve. Validated after the bus bindings are known.
    let mut initiator_bfm_binds: Vec<(String, TransactorId, String)> = Vec::new();
    // Bound-to event-driven component instances (`let xact : X active =
    // bind <busbinding>`), collected as (instance, component id, bus-
    // binding field). The component's `on <ev>` handler bodies drive the
    // bound bus's channels through a typed per-instance adapter, and the
    // instance is registered as a component field. Validated after the bus
    // bindings are known.
    // `(instance, component, bus_field, active)` — `active` distinguishes
    // the `on <ev>` driver instance (re-lowered into a queue-fed worker
    // coroutine under `--mt`) from a `passive` monitor-only instance.
    let mut bound_event_component_binds: Vec<(String, ir::ComponentId, String, bool)> = Vec::new();
    // Test-scope `let`s (beyond `dut`/`_tb`/bus binds), hoisted to the
    // head of the run body in item order — v1 hoists them to `main`
    // scope before the coroutine, initialized once, and the coroutine
    // captures by reference; the IR lowers them as run-function locals
    // initialized at entry. Names are recorded so a check-phase
    // reference gets a precise rejection (run and check are separate
    // IR functions, so the shared-state form is not representable).
    let mut test_let_stmts: Vec<AstStmt> = Vec::new();
    let mut test_let_sources: Vec<SourceId> = Vec::new();
    let mut test_let_names: HashSet<String> = HashSet::new();
    let tb_name = tb_of_test.get(&t.name.name).cloned();

    for (item_index, it) in t.items.iter().enumerate() {
        let item_source = t.item_source(item_index);
        let item_source = if item_source.is_known() {
            item_source
        } else {
            source_id
        };
        match it {
            TestItem::Let(l) if l.name.name == "dut" => {
                if !l.bind_remap.is_empty() {
                    // v1 parses the `with { … }` clause and then emits
                    // nothing for it — the remap is silently dropped, so
                    // the TB drives the un-remapped port name.
                    return Err(not_implemented(
                        "bind remaps on `let dut`",
                        "name the DUT port directly",
                        V1Status::SilentlyMisLowers,
                    ));
                }
                // Collect DUT-internal probe declarations. Each becomes a
                // `Probe`/`Force` access class in `LowerCtx::probes`,
                // consulted when lowering `dut.<probe>` reads/writes and
                // `release dut.<probe>`. The probe type must be a scalar
                // (uint<N>/sint<N>/bits<N>/bit/bool) — the SV bind stub
                // only surfaces scalar logic; reject aggregates precisely
                // (v1's `sv_type_decl` errors at SV-emit time).
                for p in &l.probes {
                    let meta = suite_probe_meta.get(&p.name.name).cloned().ok_or_else(|| {
                        LowerError::Invalid(format!(
                            "probe `{}` is missing from the validated suite catalog",
                            p.name.name
                        ))
                    })?;
                    testbench_probes.push(meta.id);
                    if probes.insert(p.name.name.clone(), meta).is_some() {
                        return Err(LowerError::Invalid(format!(
                            "duplicate probe `{}` on `let dut`",
                            p.name.name
                        )));
                    }
                }
                let simple = match l.ty.as_ref() {
                    Some(TypeExpr::Named { name, .. }) => {
                        name.segments.last().map(|s| s.name.clone())
                    }
                    _ => None,
                };
                dut_type = Some(simple.ok_or_else(|| {
                    LowerError::Invalid(
                        "`let dut : <Type>` must use a simple named type".to_string(),
                    )
                })?);
            }
            // The desugared impl-form synthesizes `let _tb : <TbType>`;
            // the TB instance is scaffolding-owned in the IR backend.
            TestItem::Let(l) if l.name.name == "_tb" => {}
            // Bus binding: `let axil : BusAxiLite = bind dut`.
            TestItem::Let(l)
                if l.bind
                    && type_simple_name(l.ty.as_ref()).is_some_and(|n| buses.contains_key(n)) =>
            {
                let bus_name = type_simple_name(l.ty.as_ref()).unwrap();
                let decl = buses[bus_name];
                let binding_id = ir::BusBindingId(bus_bindings.len() as u32);
                let (schema, owned) =
                    bus::lower_bus_binding(l, decl, binding_id, record_ids, consts)?;
                if bus_binding_decls.contains_key(&l.name.name) {
                    // Two bindings with one name would resolve
                    // ambiguously (v1's map silently keeps the last;
                    // the IR schema would keep both) — reject.
                    return Err(LowerError::Invalid(format!(
                        "duplicate bus binding `{}` in test `{}`",
                        l.name.name, t.name.name
                    )));
                }
                bus_bindings.push(schema);
                bus_binding_decls.insert(l.name.name.clone(), owned);
            }
            // Regblock binding: `let regs : DmaRegs = bind <helper>`.
            TestItem::Let(l)
                if l.bind
                    && type_simple_name(l.ty.as_ref())
                        .is_some_and(|n| regblock_ids.contains_key(n)) =>
            {
                if !l.probes.is_empty() {
                    return Err(not_implemented(
                        "probe declarations on a regblock binding",
                        "declare probes on `let dut` — no other binding gets a probe accessor, so \
                         the declaration is inert and any read of it fails to compile",
                        V1Status::EmitsUncompilable,
                    ));
                }
                if !l.bind_remap.is_empty() {
                    return Err(not_implemented(
                        "bind remaps on a regblock binding",
                        "v1 parses the `with { … }` clause and emits nothing for it",
                        V1Status::SilentlyMisLowers,
                    ));
                }
                let rb_name = type_simple_name(l.ty.as_ref()).unwrap();
                let rbid = regblock_ids[rb_name];
                // RHS must be a bare helper-instance identifier (the
                // transactor field the frontdoor routes through).
                let helper_field = bind_rhs_ident(
                    l.value.as_ref(),
                    &format!(
                        "regblock binding `{}` to a non-identifier helper",
                        l.name.name
                    ),
                    "`= bind <helper>` (a transactor instance)",
                )?;
                regblock_binds.push((l.name.name.clone(), rbid, helper_field));
            }
            // Addrmap binding: `let chip : Soc = bind <helper>`.
            TestItem::Let(l)
                if l.bind
                    && type_simple_name(l.ty.as_ref())
                        .is_some_and(|n| addrmap_decls.contains_key(n)) =>
            {
                if !l.probes.is_empty() {
                    return Err(not_implemented(
                        "probe declarations on an addrmap binding",
                        "declare probes on `let dut` — no other binding gets a probe accessor, so \
                         the declaration is inert and any read of it fails to compile",
                        V1Status::EmitsUncompilable,
                    ));
                }
                if !l.bind_remap.is_empty() {
                    return Err(not_implemented(
                        "bind remaps on an addrmap binding",
                        "v1 parses the `with { … }` clause and emits nothing for it",
                        V1Status::SilentlyMisLowers,
                    ));
                }
                let amap_name = type_simple_name(l.ty.as_ref()).unwrap().to_string();
                // RHS must be a bare helper-instance identifier.
                let helper_field = bind_rhs_ident(
                    l.value.as_ref(),
                    &format!(
                        "addrmap binding `{}` to a non-identifier helper",
                        l.name.name
                    ),
                    "`= bind <helper>` (a transactor instance)",
                )?;
                addrmap_binds.push((l.name.name.clone(), amap_name, helper_field));
            }
            // Bound-to initiator-side BFM: `let helper : AxilHelper
            // active = bind <busbinding>`. The helper's `hookable`
            // methods drive the bound bus's handshake channels; it is
            // registered as an active transactor field so the regblock
            // `via <helper>` frontdoor (#369) and bare
            // `helper.method(...)` calls resolve through the same
            // `CallTarget::TransactorMethod` dispatch. The bind RHS must
            // be a bus binding declared earlier in the test, of the bus
            // the transactor is `bound to` (validated after the binding
            // walk). Distinguished from the target-responder form below
            // by carrying `methods` (initiator) rather than
            // `target_methods` (responder).
            TestItem::Let(l)
                if l.bind
                    && type_simple_name(l.ty.as_ref()).is_some_and(|n| {
                        prog.transactors
                            .iter()
                            .any(|x| x.name == n && x.bound_bus.is_some() && !x.methods.is_empty())
                    }) =>
            {
                if !l.probes.is_empty() {
                    return Err(not_implemented(
                        "probe declarations on an initiator-BFM instance",
                        "declare probes on `let dut` — no other binding gets a probe \
                         accessor, so the declaration is inert and any read of it \
                         fails to compile",
                        V1Status::EmitsUncompilable,
                    ));
                }
                if !l.bind_remap.is_empty() {
                    return Err(not_implemented(
                        "bind remaps on an initiator-BFM instance",
                        "the default `<binding>_<ch>_<sig>` wire convention is lowered; \
                         custom signal remaps are a follow-up slice",
                        V1Status::SilentlyMisLowers,
                    ));
                }
                let simple = type_simple_name(l.ty.as_ref()).unwrap();
                // An initiator BFM must be active because its test-called
                // methods drive the bus. A missing mode is invalid; a passive
                // mode is a distinct unsupported request because v1 ignores
                // that annotation and emits an active driver. The AST preserves
                // this distinction as `None` versus `Some(Passive)`.
                match l.ty.as_ref() {
                    Some(TypeExpr::Named {
                        mode: Some(TransactorMode::Active),
                        ..
                    }) => {}
                    Some(TypeExpr::Named { mode: None, .. }) | None => {
                        return Err(LowerError::Invalid(format!(
                            "transactor instance `let {} : {simple}` needs an \
                             `active`/`passive` mode annotation",
                            l.name.name
                        )));
                    }
                    _ => {
                        return Err(not_implemented(
                            &format!(
                                "initiator-BFM instance `let {} : {simple}` declared \
                                 `passive`",
                                l.name.name
                            ),
                            "its hookable methods are test-called, not request-served; v1 \
                             drops the annotation and emits the same code it emits for \
                             `active`, so the instance drives the bus anyway",
                            V1Status::SilentlyMisLowers,
                        ));
                    }
                }
                // RHS must be a bare bus-binding identifier.
                let bus_field = bind_rhs_ident(
                    l.value.as_ref(),
                    &format!(
                        "initiator-BFM instance `{}` bound to a non-identifier",
                        l.name.name
                    ),
                    "`= bind <bus-binding>`",
                )?;
                let xid = ir::TransactorId(
                    prog.transactors
                        .iter()
                        .position(|x| x.name == simple)
                        .unwrap() as u32,
                );
                initiator_bfm_binds.push((l.name.name.clone(), xid, bus_field));
            }
            // Bound-to event-driven component instance: `let xact :
            // AxilXactor active = bind axil`. The transactor routes to a
            // `ComponentSchema` (event-driven consumer BFM) AND carries a
            // `bound_bus`; its `on <ev>` handler bodies drive the bound
            // bus's handshake channels. The bind RHS must be a bus binding
            // declared earlier in the test (validated after the walk). A
            // mode is required: the `on req` handler lives under `when
            // active`, so a `passive` instance has no driver. (The passive
            // monitor-only form — `on bus.<ch>.handshake` observers — is a
            // follow-up slice.)
            TestItem::Let(l)
                if l.bind
                    && type_simple_name(l.ty.as_ref()).is_some_and(|n| {
                        component_ids
                            .get(n)
                            .is_some_and(|cid| prog.components[cid.index()].bound_bus.is_some())
                    }) =>
            {
                if !l.probes.is_empty() {
                    return Err(not_implemented(
                        "probe declarations on a bound-to event-driven transactor instance",
                        "declare probes on `let dut` — no other binding gets a probe \
                         accessor, so the declaration is inert and any read of it \
                         fails to compile",
                        V1Status::EmitsUncompilable,
                    ));
                }
                if !l.bind_remap.is_empty() {
                    return Err(not_implemented(
                        "bind remaps on a bound-to event-driven transactor instance",
                        "the default `<binding>_<ch>_<sig>` wire convention is lowered; custom \
                         signal remaps are a follow-up slice",
                        V1Status::SilentlyMisLowers,
                    ));
                }
                let simple = type_simple_name(l.ty.as_ref()).unwrap();
                // Mode rules:
                //   * `active`  — the `on <ev>` driver (under `when active`)
                //     fires on `emit <inst>.<ev>`. Always permitted.
                //   * `passive` — no driver. Always-on cycle/handshake
                //     observers and target responders still register when
                //     present; without either half the instance is simply
                //     inert, matching v1's binding semantics.
                let instance_active = match l.ty.as_ref() {
                    Some(TypeExpr::Named {
                        mode: Some(TransactorMode::Active),
                        ..
                    }) => true,
                    Some(TypeExpr::Named {
                        mode: Some(TransactorMode::Passive),
                        ..
                    }) => false,
                    _ => {
                        return Err(LowerError::Invalid(format!(
                            "bound-to event-driven transactor instance `let {} : {simple}` \
                             needs an `active`/`passive` mode annotation",
                            l.name.name
                        )));
                    }
                };
                // RHS must be a bare bus-binding identifier.
                let bus_field = bind_rhs_ident(
                    l.value.as_ref(),
                    &format!(
                        "bound-to event-driven transactor `{}` bound to a non-identifier",
                        l.name.name
                    ),
                    "`= bind <bus-binding>`",
                )?;
                let cid = component_ids[simple];
                bound_event_component_binds.push((
                    l.name.name.clone(),
                    cid,
                    bus_field.clone(),
                    instance_active,
                ));
                // Mixed monitor + target responder: bind the target actor
                // view to the same source instance. Component IR owns the
                // storage; the explicit host id makes the join verifiable.
                if let Some((xidx, _)) = prog
                    .transactors
                    .iter()
                    .enumerate()
                    .find(|(_, x)| x.name == simple && !x.target_methods.is_empty())
                {
                    target_tlm_binds.push((
                        l.name.name.clone(),
                        TransactorId(xidx as u32),
                        bus_field,
                        Some(cid),
                        instance_active,
                    ));
                }
            }
            // Bound-to target-side TLM responder: `let target : MemTarget
            // passive = bind <busbinding>`. The instance is a passive
            // responder host for a `transactor X bound to <Bus>`; its
            // `thread bus.<m>(...)` bodies serve the bound bus binding's
            // req/rsp wires. The bind RHS must be a bus binding declared
            // earlier in the test (validated after the binding walk).
            TestItem::Let(l)
                if l.bind
                    && type_simple_name(l.ty.as_ref()).is_some_and(|n| {
                        prog.transactors
                            .iter()
                            .any(|x| x.name == n && x.bound_bus.is_some())
                    }) =>
            {
                if !l.probes.is_empty() {
                    return Err(not_implemented(
                        "probe declarations on a target-TLM responder instance",
                        "declare probes on `let dut` — no other binding gets a probe \
                         accessor, so the declaration is inert and any read of it \
                         fails to compile",
                        V1Status::EmitsUncompilable,
                    ));
                }
                if !l.bind_remap.is_empty() {
                    return Err(not_implemented(
                        "bind remaps on a target-TLM responder instance",
                        "the default `<binding>_<method>_<sig>` wire convention is lowered; \
                         custom signal remaps are a follow-up slice",
                        V1Status::SilentlyMisLowers,
                    ));
                }
                let simple = type_simple_name(l.ty.as_ref()).unwrap();
                // The responder host must be `passive` — its methods are
                // request-served, never test-called. Split for the same
                // reason as the initiator-BFM arm above, and measured
                // the same way: with no annotation v1 refuses ("let
                // target: transactor instantiation requires a mode
                // annotation"); with `active` it emits output
                // byte-identical to the `passive` program, dropping the
                // annotation.
                match l.ty.as_ref() {
                    Some(TypeExpr::Named {
                        mode: Some(TransactorMode::Passive),
                        ..
                    }) => {}
                    Some(TypeExpr::Named { mode: None, .. }) | None => {
                        return Err(LowerError::Invalid(format!(
                            "transactor instance `let {} : {simple}` needs an \
                             `active`/`passive` mode annotation",
                            l.name.name
                        )));
                    }
                    _ => {
                        return Err(not_implemented(
                            &format!(
                                "target-TLM responder instance `let {} : {simple}` declared \
                                 `active`",
                                l.name.name
                            ),
                            "the responder serves bus requests; its methods are not \
                             test-called, and v1 drops the annotation and emits the same \
                             code it emits for `passive`",
                            V1Status::SilentlyMisLowers,
                        ));
                    }
                }
                // RHS must be a bare bus-binding identifier.
                let bus_field = bind_rhs_ident(
                    l.value.as_ref(),
                    &format!(
                        "target-TLM responder `{}` bound to a non-identifier",
                        l.name.name
                    ),
                    "`= bind <bus-binding>`",
                )?;
                let xid = ir::TransactorId(
                    prog.transactors
                        .iter()
                        .position(|x| x.name == simple)
                        .unwrap() as u32,
                );
                target_tlm_binds.push((l.name.name.clone(), xid, bus_field, None, false));
            }
            // Test-scope composite-component instance: `let env :
            // AnalysisEnv`. Emitted as a plain run-scope local (v1's
            // `AnalysisEnv env;`), default-constructed, with its env
            // `connect` push_backs wired right after. Accessed by bare
            // dotted path (`env.source.publish(..)`, `env.sb.count`).
            TestItem::Let(l)
                if !l.bind
                    && type_simple_name(l.ty.as_ref())
                        .is_some_and(|n| component_ids.contains_key(n)) =>
            {
                if !l.probes.is_empty() {
                    return Err(not_implemented(
                        "probe declarations on a component instance",
                        "declare probes on `let dut` — no other binding gets a probe \
                         accessor, so the declaration is inert and any read of it \
                         fails to compile",
                        V1Status::EmitsUncompilable,
                    ));
                }
                if l.value.is_some() {
                    // Not `unsupported`: v1 is no escape hatch here. It
                    // types the local through `c_type_for`'s "Verilator
                    // DUT handle" rule and emits `V<Name>* x = ...` for
                    // a type no DUT defines, so pointing at `--codegen
                    // v1` sent the user to a clang error about generated
                    // code. v1 now rejects the form outright.
                    return Err(not_implemented(
                        &format!(
                            "component instance `let {}` with an initializer",
                            l.name.name
                        ),
                        "components default-construct — drop the initializer, or use \
                         `= bind <bus-binding>` for a bound component/transactor",
                        V1Status::Rejects,
                    ));
                }
                components::reject_component_generic_args(
                    l.ty.as_ref(),
                    &format!("`let {}`", l.name.name),
                )?;
                let simple = type_simple_name(l.ty.as_ref()).unwrap();
                if always_on_dut_event_host_names.contains(simple)
                    && !matches!(
                        l.ty.as_ref(),
                        Some(TypeExpr::Named {
                            mode: Some(TransactorMode::Active | TransactorMode::Passive),
                            ..
                        })
                    )
                {
                    return Err(LowerError::Invalid(format!(
                        "always-on event transactor instance `let {} : {simple}` needs \
                         an `active`/`passive` mode annotation",
                        l.name.name
                    )));
                }
                // A DUT-poking hookable BFM transactor routes to a
                // `ComponentSchema`, so it lands in this component-let
                // branch — but it is still a transactor: its methods live
                // under `when active`, so a test-scope `let drv : X active`
                // requires an explicit mode. A passive instance retains
                // its always-on state while activation-aware lowering hides
                // methods declared in `when active`. A genuine composite component (env /
                // agent / scoreboard / sequencer) takes no mode.
                if dut_poking_bfm_names.contains(simple) {
                    match l.ty.as_ref() {
                        Some(TypeExpr::Named {
                            mode: Some(TransactorMode::Active),
                            ..
                        }) => {}
                        Some(TypeExpr::Named {
                            mode: Some(TransactorMode::Passive),
                            ..
                        }) => {}
                        _ => {
                            return Err(LowerError::Invalid(format!(
                                "DUT-poking transactor instance `let {} : {simple}` needs an \
                                 `active`/`passive` mode annotation",
                                l.name.name
                            )));
                        }
                    }
                }
                let cid = component_ids[simple];
                test_scope_components.push((
                    l.name.name.clone(),
                    cid,
                    component_mode_from_type(l.ty.as_ref()),
                ));
            }
            // Test-scope unbound-transactor instance: `let h : MemHelper
            // active` (no `= bind`). v1 routes regblock frontdoor calls
            // and bare `h.method(...)` through a test-scope-let helper
            // (it lives in v1's `let_types`), so the IR registers it as a
            // transactor instance accessed by its BARE name (not
            // `_tb.h` — test-scope lets aren't rewritten by the impl-for
            // desugaring). The DUT bind `h.dut = dut` and method calls
            // resolve through the same `transactor_fields` machinery as a
            // testbench-field instance.
            TestItem::Let(l)
                if !l.bind
                    && type_simple_name(l.ty.as_ref())
                        .is_some_and(|n| prog.transactors.iter().any(|x| x.name == n)) =>
            {
                if !l.probes.is_empty() {
                    // v1 emits no probe accessor for a non-`dut` instance
                    // — the declaration is silently inert, so a read of
                    // the probe name resolves to something else or fails
                    // to compile far from the declaration.
                    return Err(not_implemented(
                        "probe declarations on a transactor instance",
                        "declare probes on `let dut` — no other binding gets a probe accessor, \
                         so the declaration is inert and any read of it fails to compile",
                        V1Status::EmitsUncompilable,
                    ));
                }
                if l.value.is_some() {
                    return Err(not_implemented(
                        &format!(
                            "transactor instance `let {}` with an initializer",
                            l.name.name
                        ),
                        "transactor instances default-construct; bind the DUT with \
                         `{}.dut = dut` in the body; v1 rejects a transactor initializer \
                         because the type has no value form",
                        V1Status::Rejects,
                    ));
                }
                let simple = type_simple_name(l.ty.as_ref()).unwrap();
                // Require an explicit mode. Passive instances keep their
                // always-on state; the shared resolver rejects calls to
                // methods declared in `when active`.
                let passive = match l.ty.as_ref() {
                    Some(TypeExpr::Named {
                        mode: Some(TransactorMode::Active),
                        ..
                    }) => false,
                    Some(TypeExpr::Named {
                        mode: Some(TransactorMode::Passive),
                        ..
                    }) => true,
                    _ => {
                        return Err(LowerError::Invalid(format!(
                            "transactor instance `let {} : {simple}` needs an \
                             `active`/`passive` mode annotation",
                            l.name.name
                        )));
                    }
                };
                let xid = ir::TransactorId(
                    prog.transactors
                        .iter()
                        .position(|x| x.name == simple)
                        .unwrap() as u32,
                );
                let xdut = &prog.transactors[xid.index()].dut_type;
                if let Some(dt) = &dut_type {
                    if xdut != dt {
                        return Err(LowerError::Invalid(format!(
                            "transactor instance `{}` has DUT field type `{xdut}`, which \
                             differs from the test DUT type `{dt}`",
                            l.name.name
                        )));
                    }
                }
                test_scope_xactors.push((l.name.name.clone(), xid, passive));
            }
            TestItem::Let(l)
                if !l.bind
                    && l.value.is_none()
                    && type_simple_name(l.ty.as_ref())
                        .is_some_and(|name| covgroup_ids.contains_key(name)) =>
            {
                let name = type_simple_name(l.ty.as_ref()).expect("matched covergroup type");
                test_scope_cov_fields.push((l.name.name.clone(), covgroup_ids[name]));
            }
            TestItem::Let(l) => {
                if !l.probes.is_empty() || l.bind {
                    // A bind whose type name matches a `use` that never
                    // resolved gets a targeted diagnostic instead of the
                    // generic "let with a bind" rejection below — the type
                    // is not unsupported, it's simply missing (see #493).
                    if l.bind {
                        if let Some(name) = type_simple_name(l.ty.as_ref()) {
                            if unresolved_use_names.contains(name) {
                                return Err(LowerError::Invalid(format!(
                                    "test-scope `let {} : {name} = bind ...` references type \
                                     `{name}`, but `use {name};` never resolved — no \
                                     `{name}.arch` or `{name}.harc` was found in \
                                     $HARC_LIB_PATH, <input dir>/stdlib/, ./stdlib/, or \
                                     ../arch-com/{{stdlib,examples}}/. Check the import name/path, \
                                     or declare `bus {name} ... end bus {name}` locally.",
                                    l.name.name
                                )));
                            }
                        }
                    }
                    if !l.probes.is_empty() {
                        return Err(not_implemented(
                            &format!("probe declarations on test-scope `let {}`", l.name.name),
                            "v1 only materializes probes declared on `let dut`; probes on any other local are silently inert",
                            V1Status::SilentlyMisLowers,
                        ));
                    }
                    return Err(not_implemented(
                        &format!("unresolved test-scope bind `let {}`", l.name.name),
                        "all supported bus, transactor, component, regblock, and addrmap binds are resolved before this gate; v1 cannot materialize the remaining unknown binding",
                        V1Status::Rejects,
                    ));
                }
                test_let_names.insert(l.name.name.clone());
                test_let_stmts.push(AstStmt {
                    kind: StmtKind::Let(Box::new(l.clone())),
                    span: l.span,
                });
                test_let_sources.push(item_source);
            }
            TestItem::Clock(c) => clocks.push(c),
            TestItem::Scope(s) => {
                if scope.is_some() {
                    return Err(LowerError::Invalid(format!(
                        "test `{}` declares multiple `scope` blocks; exactly one is allowed",
                        t.name.name
                    )));
                }
                scope = Some(s);
                // Everything in `bare_stmts` so far precedes the scope.
                n_bare_before_scope = bare_stmts.len();
            }
            TestItem::Stmt(s) => {
                // Test-scope pre/post method hook (`on drv.send pre ...
                // end on`): retain the statement in the executable item
                // stream. The handler body still lowers out of line, but the
                // subscription itself must remain between the surrounding
                // calls exactly where v1 emits it.
                if let StmtKind::On(h) = &s.kind {
                    if h.hook.is_some() {
                        if h.phase == OnPhase::PostEval {
                            // v1 refuses this by name ("`on
                            // <obj>.<method> phase post_eval` is not
                            // supported; use `pre`/`post` method hooks
                            // or a cycle-trigger `on <expr> phase
                            // post_eval`"), so it is not an escape
                            // hatch. Same construct as the hook sites in
                            // `components.rs` and `stmts.rs`; a phase
                            // modifier is the one axis that turns a
                            // wired hook into a refused one.
                            return Err(not_implemented(
                                "a test-scope `on <obj>.<method> phase post_eval` hook",
                                "only `pre`/`post` method hooks are lowered; v1 refuses a \
                                 phase modifier on a method hook and suggests a cycle-trigger \
                                 `on <expr> phase post_eval` instead",
                                V1Status::Rejects,
                            ));
                        }
                        method_hook_asts.push(h);
                    }
                    // Candidate per-register `on regs.REG` write callback
                    // (`on <ident>.<name>`, no hook side / period): collect
                    // for resolution once regblock bindings are known. A
                    // non-regblock `<ident>.<name>` cycle-trigger falls back
                    // to bare_stmts (it never matches a regblock binding).
                    if h.hook.is_none() && !h.periodic {
                        if let ExprKind::Field { target, .. } = &*h.event.kind {
                            if matches!(&*target.kind, ExprKind::Ident(_)) {
                                reg_cb_asts.push(SourcedStmt::new(s, item_source));
                                continue;
                            }
                        }
                    }
                }
                bare_stmts.push(SourcedStmt::new(s, item_source))
            }
            TestItem::Phase(name, body) => {
                if phases.insert(name.name.clone(), body).is_some() {
                    return Err(LowerError::Invalid(format!(
                        "test `{}` declares phase `{}` more than once",
                        t.name.name, name.name
                    )));
                }
            }
            TestItem::Apply(_) => {
                return Err(not_implemented(
                    "a test-scope `apply` item",
                    "v1 drops the aspect activation without resolving its name or changing the generated test",
                    V1Status::SilentlyMisLowers,
                ));
            }
            TestItem::Use(_) => {}
        }
    }

    let dut_type = dut_type.ok_or_else(|| {
        LowerError::Invalid(format!(
            "test `{}` has no `let dut : <Type>` declaration",
            t.name.name
        ))
    })?;

    // Resolve clocks.
    let mut clock_specs = Vec::new();
    for c in &clocks {
        let (period_ps, domain) = match &*c.period.kind {
            ExprKind::Time(s) => (time_literal_to_ps(s).map_err(LowerError::Invalid)?, None),
            ExprKind::Ident(id) => {
                let p = domains.get(&id.name).ok_or_else(|| {
                    LowerError::Invalid(format!(
                        "clock {} references domain `{}` but no `domain {}` declaration was found",
                        c.name.name, id.name, id.name
                    ))
                })?;
                let p = p.as_ref().map_err(|why| {
                    LowerError::Invalid(format!("clock {}: {why}", c.name.name))
                })?;
                (*p, Some(id.name.clone()))
            }
            _ => {
                return Err(LowerError::Invalid(format!(
                    "clock {} period must be a time literal or a domain name",
                    c.name.name
                )));
            }
        };
        if period_ps <= 0 || period_ps % 2 != 0 {
            return Err(LowerError::Invalid(format!(
                "clock {} resolves to an invalid period of {period_ps} ps; clock periods must be positive and even so both half-cycles advance simulated time",
                c.name.name
            )));
        }
        clock_specs.push(ClockSpec {
            name: c.name.name.clone(),
            period_ps,
            domain,
        });
    }

    // Testbench schema.
    let synthetic = tb_name.is_none();
    let tb_schema_name = tb_name
        .clone()
        .unwrap_or_else(|| format!("{}_tb", t.name.name));
    if let Some(tbn) = &tb_name {
        // Validated at the file gate; double-check it resolved.
        if !components.contains_key(tbn) {
            return Err(LowerError::Invalid(format!(
                "test `{}` is bound to unknown testbench `{tbn}`",
                t.name.name
            )));
        }
    }
    // Covergroup- and transactor-typed testbench fields, in declaration
    // order — cov order is the sampler registration order (must match
    // v1); transactor order is the method-lambda emission order. Scalar
    // member fields and helper methods (`function`/`hookable`) are
    // collected in the same walk.
    let mut cov_fields: Vec<(String, CovgroupId)> = test_scope_cov_fields;
    let mut transactor_fields: Vec<(String, TransactorId)> = Vec::new();
    // Testbench-field transactor instances declared `passive` (`a :
    // Poker passive`). A passive instance exposes only its passive
    // surface (persistent state + always-on `on` handlers); its `when
    // active` methods are never callable. Each instance still owns its
    // independent state; keyed by field name (a subset of
    // `transactor_fields` keys).
    let mut passive_transactor_fields: HashSet<String> = HashSet::new();
    let mut scoreboard_fields: Vec<(String, ScoreboardId)> = Vec::new();
    let mut scalar_fields: Vec<ir::TbScalarFieldSchema> = Vec::new();
    let mut queue_fields: Vec<ir::TbQueueFieldSchema> = Vec::new();
    let mut state_fields: Vec<ir::TbStateFieldSchema> = Vec::new();
    let mut testbench_component_fields: Vec<(String, ir::ComponentId)> = Vec::new();
    let mut record_fields: Vec<(String, RecordId)> = Vec::new();
    let mut tb_methods: HashMap<String, HookableMethod> = HashMap::new();
    // Testbench-scoped `on <N> cycles [phase post_eval]` periodic
    // handlers (issue #485). Collected here in declaration order; their
    // bodies are lowered as flow-owned `TestHook` functions after the
    // test ctx is built (alongside run/check), then registered on the
    // testbench schema.
    let mut tb_periodic_asts: Vec<&crate::ast::OnHandler> = Vec::new();
    // Testbench-scoped `on <bool-expr> [phase post_eval]` cycle-trigger
    // handlers (issue #494 P2b). Same treatment as the periodic form: the
    // body lowers to a flow-owned `TestHook` function and the predicate is
    // re-evaluated every cycle in a registration closure.
    let mut tb_cycle_asts: Vec<&crate::ast::OnHandler> = Vec::new();
    // Testbench-declaration event subscriptions. Keep owned, rewritten
    // handlers because bare testbench fields in their bodies need the same
    // `_tb.<field>` rewrite as declaration-scoped helper methods.
    let mut tb_event_asts: Vec<crate::ast::OnHandler> = Vec::new();
    if let Some(tbn) = &tb_name {
        if let Some(c) = components.get(tbn) {
            for ci in &c.items {
                match ci {
                    ComponentItem::Field(f) => {
                        if let TypeExpr::Named { name, mode, .. } = &f.ty {
                            let simple =
                                name.segments.last().map(|s| s.name.as_str()).unwrap_or("");
                            if let Some(id) = covgroup_ids.get(simple) {
                                cov_fields.push((f.name.name.clone(), *id));
                            }
                            if let Some(idx) =
                                prog.scoreboards.iter().position(|s| s.name == simple)
                            {
                                scoreboard_fields
                                    .push((f.name.name.clone(), ScoreboardId(idx as u32)));
                            }
                            if let Some(idx) =
                                prog.transactors.iter().position(|t| t.name == simple)
                            {
                                let xid = TransactorId(idx as u32);
                                // The transactor's module-typed field must
                                // drive the same DUT type this test
                                // instantiates — the IR's single-DUT model
                                // makes the bind static.
                                let xdut = &prog.transactors[idx].dut_type;
                                if *xdut != dut_type {
                                    // The sibling of the multi-handle arm
                                    // in `transactors.rs`, and it takes the
                                    // same verdict for the same measured
                                    // reason: v1 emits `V<xdut>* <field>`
                                    // while including only the TESTBENCH
                                    // DUT's Verilated header, so the type is
                                    // undeclared. Measured on `d1 : Foo`
                                    // against a `dut : Top` testbench —
                                    // "'VFoo' does not name a type", plus
                                    // "'struct Drv' has no member named
                                    // 'd1'" at the poke site. An enum-typed
                                    // field is the same failure with a
                                    // different shape: v1 emits `Color
                                    // mode;` and never emits a C++ enum at
                                    // all.
                                    return Err(not_implemented(
                                        &format!(
                                            "transactor field `{tbn}.{} : {simple}` whose \
                                             `{}` field type `{xdut}` differs from the test \
                                             DUT type `{dut_type}`",
                                            f.name.name, prog.transactors[idx].dut_field
                                        ),
                                        "a transactor drives the DUT the test instantiates; \
                                         v1 emits a `V<Name>*` member for the mismatched \
                                         type while including only the test DUT's Verilated \
                                         header, so the emitted C++ does not compile",
                                        V1Status::EmitsUncompilable,
                                    ));
                                }
                                transactor_fields.push((f.name.name.clone(), xid));
                                if matches!(mode, Some(TransactorMode::Passive)) {
                                    passive_transactor_fields.insert(f.name.name.clone());
                                }
                            }
                            if let Some(&rid) = record_ids.get(simple) {
                                record_fields.push((f.name.name.clone(), rid));
                            }
                            // Composite-component testbench field (`prod :
                            // Producer` / `top : HeartbeatEnv`). Routes to
                            // the SAME `test_scope_components` collector a
                            // test-scope `let env : <Env>` uses — the IR
                            // models both identically (a default-constructed
                            // run-scope instance plus its `connect`/`on`
                            // wiring). v1 instead holds the field on the
                            // `_tb` struct (`_tb.prod`); this is a recorded
                            // C++-shape divergence with identical trace
                            // behavior (docs/tbir-mvp.md). A method-bearing
                            // scoreboard / analysis-source transactor is in
                            // `component_ids` (NOT `prog.scoreboards` /
                            // `prog.transactors`), so it lands here and not
                            // in the data-only routes above.
                            if let Some(cid) = component_ids.get(simple) {
                                components::reject_component_generic_args(
                                    Some(&f.ty),
                                    &format!("testbench field `{}`", f.name.name),
                                )?;
                                test_scope_components.push((
                                    f.name.name.clone(),
                                    *cid,
                                    component_mode_from_type(Some(&f.ty)),
                                ));
                                testbench_component_fields.push((f.name.name.clone(), *cid));
                            }
                        } else if let TypeExpr::Builtin {
                            name: BuiltinTy::Queue,
                            args,
                            ..
                        } = &f.ty
                        {
                            if f.default.is_some() {
                                // As above: `HarcQueue<T> q = <default>;`
                                // names a constructor that does not exist.
                                return Err(not_implemented(
                                    &format!(
                                        "a default on testbench queue field `{}`",
                                        f.name.name
                                    ),
                                    "queues default-construct empty; drop the `default`",
                                    V1Status::EmitsUncompilable,
                                ));
                            }
                            let elem = components::lower_queue_elem(
                                tbn,
                                &f.name.name,
                                args.first(),
                                record_ids,
                                enum_names,
                            )?;
                            let queue = ir::TbQueueFieldSchema {
                                name: f.name.name.clone(),
                                elem,
                            };
                            queue_fields.push(queue.clone());
                            state_fields.push(ir::TbStateFieldSchema::Queue(queue));
                        } else if let Some(ty @ IrType::FixedVec { .. }) =
                            components::fixed_vec_elem_ir_type(&f.ty)
                        {
                            // Fixed-vector host field. Stored as a `Scalar`
                            // state field carrying a `FixedVec` `ty`; the
                            // emitter renders `std::array<cty, N> mem{};`
                            // through `field_scalar_cty` (the same seam v1
                            // uses). `default` was refused at validation.
                            // `default` carried as 0 — the member is
                            // zero-filled `{}` regardless, matching v1.
                            let scalar = ir::TbScalarFieldSchema {
                                name: f.name.name.clone(),
                                ty,
                                default: ir::ScalarDefault::Narrow(0),
                            };
                            scalar_fields.push(scalar.clone());
                            state_fields.push(ir::TbStateFieldSchema::Scalar(scalar));
                        } else if let Some(ty) = tb_scalar_field_ir_type(&f.ty) {
                            // Same rule as the component / scoreboard /
                            // transactor-state field defaults: folded
                            // through the file's constant table, so
                            // `default K` means the same thing on a
                            // testbench field as on an `env` field in
                            // the same source.
                            let default = match &f.default {
                                None => ir::ScalarDefault::Narrow(0),
                                Some(d) => components::fold_field_default_full(
                                    d,
                                    Some(&f.ty),
                                    consts,
                                    &format!("testbench field `{}`", f.name.name),
                                )?,
                            };
                            let scalar = ir::TbScalarFieldSchema {
                                name: f.name.name.clone(),
                                ty,
                                default,
                            };
                            scalar_fields.push(scalar.clone());
                            state_fields.push(ir::TbStateFieldSchema::Scalar(scalar));
                        }
                    }
                    ComponentItem::Hookable(h) => {
                        // Rewrite the method body's bare references to
                        // testbench fields/siblings into `_tb.<name>` form,
                        // the same shape the impl-for desugaring gives the
                        // bound test body — so a helper that touches a
                        // testbench field (`_tb.count = ...`) or calls a
                        // sibling (`_tb.other()`) resolves when CFG-inlined
                        // (issue #485). `dut` and the method's own params are
                        // shadowed (left bare). A method touching only `dut`
                        // (the pre-#485 corpus) is unaffected by the rewrite.
                        let mut hm = h.clone();
                        let params: HashSet<String> =
                            h.params.iter().map(|p| p.name.name.clone()).collect();
                        crate::codegen::lifecycle_transform::rewrite_testbench_scope_body(
                            &mut hm.body,
                            c,
                            &params,
                        );
                        tb_methods.insert(h.name.name.clone(), hm);
                    }
                    // Testbench-scoped periodic `on <N> cycles` handler
                    // (issue #485). Validated by `validate_testbench_component`
                    // to be the periodic form; collect it here for body
                    // lowering below. Non-periodic testbench on-handlers are
                    // rejected there, so anything reaching this arm that is
                    // NOT periodic is a bug in the validator — skip it
                    // defensively rather than mis-lower.
                    ComponentItem::OnHandler(h) if h.periodic => tb_periodic_asts.push(h),
                    // Testbench-scoped cycle-trigger `on <bool-expr>` handler
                    // (issue #494 P2b). The validator accepts the non-
                    // periodic, non-call (non-event/handshake), non-hook form;
                    // collect it here for body + predicate lowering below.
                    ComponentItem::OnHandler(h)
                        if !h.periodic
                            && h.hook.is_none()
                            && !matches!(&*h.event.kind, ExprKind::Call { .. }) =>
                    {
                        tb_cycle_asts.push(h)
                    }
                    ComponentItem::OnHandler(h)
                        if !h.periodic
                            && h.hook.is_none()
                            && matches!(&*h.event.kind, ExprKind::Call { .. }) =>
                    {
                        let mut handler = h.clone();
                        // The call argument is the event payload binding and
                        // shadows an equally named testbench field in the
                        // handler body. Preserve it as a bare local while the
                        // ordinary testbench-field rewrite prefixes the rest.
                        let payload_names: HashSet<String> =
                            if let ExprKind::Call { args, .. } = &*h.event.kind {
                                args.iter()
                                    .filter_map(|arg| match arg {
                                        CallArg::Expr(expr) => match &*expr.kind {
                                            ExprKind::Ident(id) => Some(id.name.clone()),
                                            _ => None,
                                        },
                                        _ => None,
                                    })
                                    .collect()
                            } else {
                                HashSet::new()
                            };
                        crate::codegen::lifecycle_transform::rewrite_testbench_scope_body(
                            &mut handler.body,
                            c,
                            &payload_names,
                        );
                        tb_event_asts.push(handler);
                    }
                    _ => {}
                }
            }
        }
    }
    // Merge test-scope-let transactor instances into the transactor
    // field set so the call/bind/regblock machinery resolves them
    // uniformly. They are accessed by their BARE name (test-scope lets
    // aren't `_tb`-prefixed by the desugaring), recorded separately so
    // resolution knows which access shape to expect.
    let mut bare_transactor_fields: HashSet<String> = test_scope_xactors
        .iter()
        .map(|(n, _, _)| n.clone())
        .collect();
    for (name, xid, passive) in &test_scope_xactors {
        if transactor_fields.iter().any(|(f, _)| f == name) {
            return Err(LowerError::Invalid(format!(
                "name `{name}` is both a testbench transactor field and a test-scope \
                 transactor instance in test `{}`",
                t.name.name
            )));
        }
        transactor_fields.push((name.clone(), *xid));
        if *passive {
            passive_transactor_fields.insert(name.clone());
        }
    }
    let tb_method_functions = prog.testbench_types[testbench_type.index()]
        .methods
        .iter()
        .map(|method| (method.name.clone(), method.function))
        .collect::<HashMap<_, _>>();
    // Bound-to initiator-side BFM instances (`let helper : H active =
    // bind axil`). Retain their typed per-test bus associations for codegen.
    // A test that binds one source type to more than one bus receives one
    // adapter-specialized callable per distinct binding.
    let mut bound_initiator_specializations = HashMap::new();
    for (instance, xid, bus_field) in &initiator_bfm_binds {
        if transactor_fields.iter().any(|(f, _)| f == instance) {
            return Err(LowerError::Invalid(format!(
                "name `{instance}` is bound more than once in test `{}`",
                t.name.name
            )));
        }
        // The bound bus binding must be a `let <bus_field> : <Bus> =
        // bind dut` declared in this test, of the bound bus.
        let Some(binding) = bus_bindings.iter().find(|b| &b.field == bus_field) else {
            return Err(LowerError::Invalid(format!(
                "initiator-BFM `{instance}` is bound to `{bus_field}`, which is not a bus \
                 binding in test `{}`",
                t.name.name
            )));
        };
        let xschema = &prog.transactors[xid.index()];
        if xschema.bound_bus.as_deref() != Some(binding.bus.as_str()) {
            return Err(LowerError::Invalid(format!(
                "initiator-BFM `{instance} : {}` is bound to bus binding `{bus_field}` of bus \
                 `{}`, but the transactor is `bound to {}`",
                xschema.name,
                binding.bus,
                xschema.bound_bus.as_deref().unwrap_or("<none>"),
            )));
        }
        let source_owner = ir::BoundBusOwner::Transactor(*xid);
        let specialized =
            if let Some(existing) = bound_initiator_specializations.get(&(*xid, binding.id)) {
                *existing
            } else if !bound_bus_instances
                .iter()
                .any(|instance| instance.owner == source_owner)
            {
                *xid
            } else {
                let template = bound_initiator_templates.get(xid).ok_or_else(|| {
                    LowerError::Invalid(format!(
                        "internal bound-initiator template for `{}` is missing",
                        xschema.name
                    ))
                })?;
                let specialized = specialize_bound_initiator(prog, template, instance)?;
                bound_initiator_specializations.insert((*xid, binding.id), specialized);
                specialized
            };
        bound_initiator_specializations.insert((*xid, binding.id), specialized);
        bound_bus_instances.push(ir::BoundBusInstanceSchema {
            field: instance.clone(),
            owner: ir::BoundBusOwner::Transactor(specialized),
            binding: binding.id,
        });
        transactor_fields.push((instance.clone(), specialized));
        bare_transactor_fields.insert(instance.clone());
    }
    // Bound-to event-driven component instances (`let xact : X active =
    // bind axil`). Validate the bound bus binding matches the component's
    // `bound_bus`, retain the adapter on the testbench schema, and register the
    // instance as a composite-component field so `emit xact.req(t)` and
    // `xact.<state>` read-backs resolve through the component machinery.
    // The first concrete binding retains the source component owner. Each
    // additional binding gets a suite-unique specialized owner and callable
    // set so direct and common layouts can route one adapter per typed owner.
    // Instance names of `active` bound event-driven transactors — their
    // `on <ev>` driver re-lowers into a queue-fed worker coroutine under
    // `--mt`. Carried onto each `ComponentFieldBinding` below.
    let mut bound_component_specializations = HashMap::new();
    for (instance, source_cid, bus_field, active) in &bound_event_component_binds {
        // The bound bus binding must be a `let <bus_field> : <Bus> =
        // bind dut` declared in this test, of the component's bound bus.
        let Some(binding) = bus_bindings.iter().find(|b| &b.field == bus_field) else {
            return Err(LowerError::Invalid(format!(
                "bound-to event-driven transactor `{instance}` is bound to `{bus_field}`, which \
                 is not a bus binding in test `{}`",
                t.name.name
            )));
        };
        let cschema = &prog.components[source_cid.index()];
        for field in &cschema.fields {
            let ir::ComponentFieldKind::Dut {
                dut_type: handle_type,
            } = &field.kind
            else {
                continue;
            };
            if handle_type != &dut_type {
                return Err(not_implemented(
                    &format!(
                        "bound transactor instance `{instance} : {}` whose `{}` DUT handle \
                         type `{handle_type}` differs from the test DUT type `{dut_type}`",
                        cschema.name, field.name
                    ),
                    "v1 emits a `V<Name>*` member for the mismatched type while including \
                     only the test DUT's Verilated header, so the emitted C++ does not compile",
                    V1Status::EmitsUncompilable,
                ));
            }
        }
        if cschema.bound_bus.as_deref() != Some(binding.bus.as_str()) {
            return Err(LowerError::Invalid(format!(
                "bound-to event-driven transactor `{instance} : {}` is bound to bus binding \
                 `{bus_field}` of bus `{}`, but the transactor is `bound to {}`",
                cschema.name,
                binding.bus,
                cschema.bound_bus.as_deref().unwrap_or("<none>"),
            )));
        }
        let source_owner = ir::BoundBusOwner::Component(*source_cid);
        let cid = if let Some(existing) =
            bound_component_specializations.get(&(*source_cid, binding.id))
        {
            *existing
        } else if !bound_bus_instances
            .iter()
            .any(|entry| entry.owner == source_owner)
        {
            *source_cid
        } else {
            let template = bound_component_templates.get(source_cid).ok_or_else(|| {
                LowerError::Invalid(format!(
                    "internal bound-component template for `{}` is missing",
                    cschema.name
                ))
            })?;
            let specialized =
                specialize_bound_component(prog, template, &t.name.name, instance)?;
            bound_component_specializations.insert((*source_cid, binding.id), specialized);
            specialized
        };
        bound_component_specializations.insert((*source_cid, binding.id), cid);
        bound_bus_instances.push(ir::BoundBusInstanceSchema {
            field: instance.clone(),
            owner: ir::BoundBusOwner::Component(cid),
            binding: binding.id,
        });
        // Register as a composite-component instance (same machinery as
        // `let env : AnalysisEnv`): `emit xact.req(t)` fires the handler,
        // `xact.<state>` reads the per-instance state.
        test_scope_components.push((
            instance.clone(),
            cid,
            Some(if *active {
                ir::ComponentInstanceMode::Active
            } else {
                ir::ComponentInstanceMode::Passive
            }),
        ));
    }
    // Composite-component instances → schema bindings (with the env's
    // resolved `connect` edges). A name collision with another binding
    // class would resolve ambiguously, so reject it.
    let mut component_field_map: HashMap<String, ir::ComponentId> = HashMap::new();
    let mut component_field_modes: HashMap<String, Option<ir::ComponentInstanceMode>> =
        HashMap::new();
    let mut component_field_bindings: Vec<ir::ComponentFieldBinding> = Vec::new();
    for (field, cid, mode) in &test_scope_components {
        if transactor_fields.iter().any(|(f, _)| f == field)
            || bus_binding_decls.contains_key(field)
            || component_field_map.contains_key(field)
        {
            return Err(LowerError::Invalid(format!(
                "name `{field}` is bound more than once in test `{}`",
                t.name.name
            )));
        }
        component_field_map.insert(field.clone(), *cid);
        component_field_modes.insert(field.clone(), *mode);
        component_field_bindings.push(ir::ComponentFieldBinding {
            field: field.clone(),
            component: *cid,
            connects: prog.components[cid.index()].connects.clone(),
            mode: *mode,
        });
    }

    let tb_connects = if let Some(tbn) = &tb_name {
        let roots: HashMap<String, ir::ComponentId> =
            testbench_component_fields.iter().cloned().collect();
        components::resolve_testbench_connects(components[tbn], &roots, &prog.components)?
    } else {
        Vec::new()
    };

    for edge in &tb_connects {
        let endpoint_mode = |path: &[String]| -> Result<_, LowerError> {
            let (root, tail) = path.split_first().ok_or_else(|| {
                LowerError::Invalid("empty testbench `connect` component path".to_string())
            })?;
            let binding = component_field_bindings
                .iter()
                .find(|field| field.field == *root)
                .ok_or_else(|| {
                    LowerError::Invalid(format!(
                        "testbench `connect` endpoint `{}` has no component binding",
                        path.join(".")
                    ))
                })?;
            ir::resolve_component_path_mode(&prog.components, binding.component, binding.mode, tail)
                .map(|resolved| resolved.effective_mode)
                .map_err(|err| LowerError::Invalid(format!("invalid testbench `connect`: {err}")))
        };
        let source_mode = endpoint_mode(&edge.src_path)?;
        let sink_mode = endpoint_mode(&edge.sink_path)?;
        if !ir::component_mode_includes_activation(source_mode, edge.src_activation)
            || !ir::component_mode_includes_activation(sink_mode, edge.sink_activation)
        {
            let sink_name = match &edge.sink {
                ir::ConnectSink::Method { method } => method,
                ir::ConnectSink::Event { event } => event,
            };
            return Err(LowerError::Invalid(format!(
                "testbench `connect` edge `{}.{} -> {}.{}` uses a mode-disabled endpoint",
                edge.src_path.join("."),
                edge.src_event,
                edge.sink_path.join("."),
                sink_name,
            )));
        }
    }

    // Bus bindings (test-scope `let`s) and transactor fields (testbench
    // component fields) share the `CallTarget::TransactorMethod`
    // bus_field namespace; a name living in both would dispatch
    // ambiguously, so reject it here rather than shadow.
    for (field, _) in &transactor_fields {
        if bus_binding_decls.contains_key(field) {
            return Err(LowerError::Invalid(format!(
                "name `{field}` is both a bus binding and a transactor field in test `{}` — \
                 rename one; method calls through it would be ambiguous",
                t.name.name
            )));
        }
    }

    // Resolve regblock bindings now the transactor fields and concrete bus
    // bindings are known. The `via <helper>` route may be either an active
    // transactor field or a bound bus; both must declare the frontdoor
    // `write(addr, data)` / `read(addr) -> data` methods. Build the
    // per-binding access context (carried in `LowerCtx`) plus the schema
    // (carried for dump-ir).
    let transactor_field_ids: HashMap<&str, ir::TransactorId> = transactor_fields
        .iter()
        .map(|(f, x)| (f.as_str(), *x))
        .collect();
    let mut regblock_bindings_map: HashMap<String, regblock::RegblockBindingCtx> = HashMap::new();
    let mut regblock_binding_schemas: Vec<ir::RegblockBinding> = Vec::new();
    let mut regblock_init_order: Vec<String> = Vec::new();
    for (binding, rbid, helper_field) in &regblock_binds {
        if regblock_bindings_map.contains_key(binding) {
            return Err(LowerError::Invalid(format!(
                "duplicate regblock binding `{binding}` in test `{}`",
                t.name.name
            )));
        }
        // The binding name doubles as the mirror local; a name shared
        // with a bus binding, a transactor field, or a plain test-scope
        // let would shadow ambiguously at the access site. Reject.
        if bus_binding_decls.contains_key(binding)
            || transactor_fields.iter().any(|(f, _)| f == binding)
            || test_let_names.contains(binding)
        {
            return Err(LowerError::Invalid(format!(
                "name `{binding}` is a regblock binding and also a bus binding, transactor \
                 instance, or test-scope let in test `{}` — rename one",
                t.name.name
            )));
        }
        if let Some(&xid) = transactor_field_ids.get(helper_field.as_str()) {
            // Validate the transactor frontdoor methods at the expected
            // arity so a malformed helper fails at lowering, not C++ compile.
            let xschema = &prog.transactors[xid.index()];
            for (m, n) in [("write", 2usize), ("read", 1usize)] {
                match xschema.method(m) {
                    Some(ms) if ms.param_names.len() == n => {}
                    Some(ms) => {
                        return Err(LowerError::Invalid(format!(
                            "regblock `via` helper `{}` method `{m}` takes {} argument(s), \
                             the frontdoor needs {n}",
                            xschema.name,
                            ms.param_names.len()
                        )));
                    }
                    None => {
                        return Err(LowerError::Invalid(format!(
                            "regblock `via` helper `{}` has no `{m}(addr, data)`-style method",
                            xschema.name
                        )));
                    }
                }
            }
        } else if let Some(bus) = bus_binding_decls.get(helper_field) {
            // A direct bus frontdoor uses the same concrete TLM seam as an
            // ordinary `bus.method(...)` call. Arity is the regblock ABI;
            // payload typing remains checked by the bus access plan/emitter.
            // This is TBIR-first: v1 emits calls with the binding identifier
            // as an undeclared C++ receiver.
            for (m, n) in [("write", 2usize), ("read", 1usize)] {
                match bus.tlm_methods.iter().find(|method| method.name.name == m) {
                    Some(method)
                        if method.args.len() == n
                            && method.mode.name == "blocking"
                            && ((m == "read" && method.ret.is_some())
                                || (m == "write" && method.ret.is_none())) => {}
                    Some(method) if method.args.len() != n => {
                        return Err(LowerError::Invalid(format!(
                            "regblock `via` bus `{}` tlm_method `{m}` takes {} argument(s), \
                             the frontdoor needs {n}",
                            bus.name.name,
                            method.args.len()
                        )));
                    }
                    Some(method) if method.mode.name != "blocking" => {
                        return Err(LowerError::Invalid(format!(
                            "regblock `via` bus `{}` tlm_method `{m}` must be blocking, not `{}`",
                            bus.name.name, method.mode.name
                        )));
                    }
                    Some(method) if m == "write" && method.ret.is_some() => {
                        return Err(LowerError::Invalid(format!(
                            "regblock `via` bus `{}` tlm_method `write` must not return a value",
                            bus.name.name
                        )));
                    }
                    Some(_) => {
                        return Err(LowerError::Invalid(format!(
                            "regblock `via` bus `{}` tlm_method `{m}` must return the register value",
                            bus.name.name
                        )));
                    }
                    None => {
                        return Err(LowerError::Invalid(format!(
                            "regblock `via` bus `{}` has no tlm_method \
                             `{m}(addr, data)`-style frontdoor",
                            bus.name.name
                        )));
                    }
                }
            }
        } else {
            return Err(LowerError::Invalid(format!(
                "regblock binding `{binding}` names unknown `via` helper `{helper_field}`"
            )));
        }
        let rb = &prog.regblocks[rbid.index()];
        regblock_bindings_map.insert(
            binding.clone(),
            regblock::RegblockBindingCtx {
                regblock: *rbid,
                record: rb.record,
                helper_field: helper_field.clone(),
                registers: rb.registers.clone(),
            },
        );
        regblock_binding_schemas.push(ir::RegblockBinding {
            field: binding.clone(),
            regblock: *rbid,
            helper_field: helper_field.clone(),
            // Per-register `on regs.REG` write callbacks are lowered after
            // the run/check bodies (their bodies share the test ctx) and
            // back-patched into this entry; empty until then.
            callbacks: Vec::new(),
        });
        regblock_init_order.push(binding.clone());
    }

    // Resolve addrmap bindings: build one shifted-offset mirror local per
    // (non-aliased) instance, sharing the addrmap's `via` helper. The
    // helper validation mirrors the regblock path (must be an active
    // transactor field declaring `write(addr,data)` / `read(addr)`).
    let mut addrmap_bindings_map: HashMap<String, addrmap::AddrmapBindingCtx> = HashMap::new();
    let mut addrmap_init_order: Vec<(String, RecordId)> = Vec::new();
    let mut addrmap_mirror_helpers: Vec<(String, String)> = Vec::new();
    // Helper maps for instance resolution: regblock type → mirror record
    // id and register table.
    let regblock_record_of: HashMap<String, RecordId> = regblock_ids
        .keys()
        .map(|n| (n.clone(), record_ids[n]))
        .collect();
    let regblock_registers: HashMap<String, Vec<ir::RegRegisterSchema>> = regblock_ids
        .iter()
        .map(|(n, rbid)| (n.clone(), prog.regblocks[rbid.index()].registers.clone()))
        .collect();
    // Hoisted: every binding folds against the same table, and
    // rebuilding it per binding is pure waste.
    let addrmap_consts = consts.clone();
    for (binding, amap_name, helper_field) in &addrmap_binds {
        if regblock_bindings_map.contains_key(binding) || addrmap_bindings_map.contains_key(binding)
        {
            return Err(LowerError::Invalid(format!(
                "duplicate regblock/addrmap binding `{binding}` in test `{}`",
                t.name.name
            )));
        }
        if bus_binding_decls.contains_key(binding)
            || transactor_fields.iter().any(|(f, _)| f == binding)
            || test_let_names.contains(binding)
        {
            return Err(LowerError::Invalid(format!(
                "name `{binding}` is an addrmap binding and also a bus binding, transactor \
                 instance, or test-scope let in test `{}` — rename one",
                t.name.name
            )));
        }
        let Some(&xid) = transactor_field_ids.get(helper_field.as_str()) else {
            return Err(LowerError::Invalid(format!(
                "addrmap binding `{binding}` via `{helper_field}` does not name an active \
                 transactor field of the testbench; the `via` helper must be a transactor \
                 instance that pokes the DUT"
            )));
        };
        let xschema = &prog.transactors[xid.index()];
        for (m, n) in [("write", 2usize), ("read", 1usize)] {
            match xschema.method(m) {
                Some(ms) if ms.param_names.len() == n => {}
                Some(ms) => {
                    return Err(LowerError::Invalid(format!(
                        "addrmap `via` helper `{}` method `{m}` takes {} argument(s), \
                         the frontdoor needs {n}",
                        xschema.name,
                        ms.param_names.len()
                    )));
                }
                None => {
                    return Err(LowerError::Invalid(format!(
                        "addrmap `via` helper `{}` has no `{m}(addr, data)`-style method",
                        xschema.name
                    )));
                }
            }
        }
        let decl = addrmap_decls[amap_name];
        let actx = addrmap::build_binding_ctx(
            binding,
            decl,
            helper_field,
            &regblock_record_of,
            &regblock_registers,
            &addrmap_consts,
        )?;
        for (key, rec) in &actx.mirror_inits {
            addrmap_init_order.push((key.clone(), *rec));
            addrmap_mirror_helpers.push((key.clone(), helper_field.clone()));
        }
        addrmap_bindings_map.insert(binding.clone(), actx);
    }

    // Pre-assign storage for every direct transactor. Stateful instances
    // preserve the established source-name ABI unless that name would
    // collide with an emitted callable/hook-vector slot. Stateless
    // instances reserve their demand-created heartbeat name up front so
    // the allocator can make every generated name fresh against source
    // fields and against every other allocated storage symbol.
    let future_tb_index = prog.testbenches.len();
    let method_slot_names: HashSet<String> = transactor_fields
        .iter()
        .flat_map(|(_, xid)| {
            let schema = &prog.transactors[xid.index()];
            schema.methods.iter().flat_map(|method| {
                let base = format!("{}_{}", schema.name, method.name);
                [base.clone(), format!("{base}_pre"), format!("{base}_post")]
            })
        })
        .collect();
    let component_slot_names: HashSet<String> = prog
        .components
        .iter()
        .flat_map(|schema| {
            schema.methods.iter().flat_map(|method| {
                let base = format!("{}_{}", schema.name, method.name);
                [base.clone(), format!("{base}_pre"), format!("{base}_post")]
            })
        })
        .collect();
    let mut occupied_storage_names = method_slot_names.clone();
    occupied_storage_names.extend(component_slot_names.iter().cloned());
    occupied_storage_names.extend(transactor_fields.iter().map(|(field, _)| field.clone()));
    occupied_storage_names.extend(cov_fields.iter().map(|(field, _)| field.clone()));
    occupied_storage_names.extend(scoreboard_fields.iter().map(|(field, _)| field.clone()));
    occupied_storage_names.extend(scalar_fields.iter().map(|field| field.name.clone()));
    occupied_storage_names.extend(queue_fields.iter().map(|field| field.name.clone()));
    occupied_storage_names.extend(record_fields.iter().map(|(field, _)| field.clone()));
    occupied_storage_names.extend(
        component_field_bindings
            .iter()
            .map(|binding| binding.field.clone()),
    );
    occupied_storage_names.extend(bus_bindings.iter().map(|binding| binding.field.clone()));
    occupied_storage_names.extend(
        target_tlm_binds
            .iter()
            .map(|(instance, _, _, _, _)| instance.clone()),
    );
    occupied_storage_names.extend(regblock_binds.iter().map(|(binding, _, _)| binding.clone()));
    occupied_storage_names.extend(addrmap_binds.iter().map(|(binding, _, _)| binding.clone()));
    occupied_storage_names.extend(test_let_names.iter().cloned());

    let mut transactor_storage_names: HashMap<String, String> = HashMap::new();
    for (index, (field, xid)) in transactor_fields.iter().enumerate() {
        let schema = &prog.transactors[xid.index()];
        let storage = if !schema.state_fields.is_empty()
            && !method_slot_names.contains(field)
            && !component_slot_names.contains(field)
        {
            field.clone()
        } else {
            let base = format!("__harc_transactor_state_tb{future_tb_index}_f{index}");
            let mut candidate = base.clone();
            let mut suffix = 1usize;
            while occupied_storage_names.contains(&candidate) {
                candidate = format!("{base}_{suffix}");
                suffix += 1;
            }
            occupied_storage_names.insert(candidate.clone());
            candidate
        };
        transactor_storage_names.insert(field.clone(), storage);
    }

    // Resolve bound-to target-TLM responder binds: the bound bus binding
    // must exist in this test, its bus type must match the transactor's
    // `bound to` bus, and the instance name must be unique. Build the
    // per-instance state map (for test-scope `target.<field>` access) and
    // the actor schemas, and substitute the instance name into the
    // responder bodies keep their `TransactorState` placeholders empty:
    // target actors supply the concrete per-instance state receiver while
    // emitting the shared type-level body. This lets any number of bindings
    // reuse one responder function without one binding clobbering another.
    let mut target_tlm_actors: Vec<ir::TargetTlmActorSchema> = Vec::new();
    let mut target_state: HashMap<String, HashMap<String, crate::ir::StateFieldKind>> =
        HashMap::new();
    for (instance, xid, bus_field, host_component, active) in &target_tlm_binds {
        if target_state.contains_key(instance) {
            return Err(LowerError::Invalid(format!(
                "duplicate target-TLM responder instance `{instance}` in test `{}`",
                t.name.name
            )));
        }
        // The bound bus binding must be a `let <bus_field> : <Bus> = bind
        // dut` declared in this test.
        let Some(binding) = bus_bindings.iter().find(|b| &b.field == bus_field) else {
            return Err(LowerError::Invalid(format!(
                "target-TLM responder `{instance}` is bound to `{bus_field}`, which is not a \
                 bus binding in test `{}`",
                t.name.name
            )));
        };
        let xschema = &prog.transactors[xid.index()];
        if xschema.bound_bus.as_deref() != Some(binding.bus.as_str()) {
            return Err(LowerError::Invalid(format!(
                "target-TLM responder `{instance} : {}` is bound to bus binding `{bus_field}` \
                 of bus `{}`, but the transactor is `bound to {}`",
                xschema.name,
                binding.bus,
                xschema.bound_bus.as_deref().unwrap_or("<none>"),
            )));
        }
        // State map for test-scope `target.<field>` access.
        target_state.insert(
            instance.clone(),
            xschema
                .state_fields
                .iter()
                .map(|f| (f.name.clone(), f.kind.clone()))
                .collect(),
        );
        target_tlm_actors.push(ir::TargetTlmActorSchema {
            instance: instance.clone(),
            bus_field: bus_field.clone(),
            transactor: *xid,
            host_component: *host_component,
            active: *active,
        });
    }

    // Resolve persistent state for the unbound DUT-poking transactor
    // instances (`drv : SeqXactor active` where `SeqXactor` declares a
    // `last_read : uint<32>` field). Same per-instance state map as the
    // bound-to target form (for test-scope `drv.last_read` reads).
    //
    // Per-instance state uses an EXPLICIT STATE RECEIVER (#494 P1b): the
    // type-shared method lambda takes a leading `<Type>_state& self_state`
    // parameter and its `TransactorState`/`TransactorStateWrite` nodes
    // stay as empty-instance placeholders — codegen renders an empty
    // instance as `self_state.<field>`. Each call site passes the calling
    // instance's own state struct (`Drv_go(a)` / `Drv_go(b)`), so one
    // shared body serves any number of instances with independent state.
    // This replaces the old fill-the-instance-name-into-the-body scheme,
    // which shared one baked-in name per TYPE and therefore rejected a
    // second active instance (a fill would clobber the first's name).
    //
    // Bound-to TARGET responders (`target_tlm_actors`, handled above) use the
    // same receiver principle at actor emission. Bound-to INITIATOR BFMs keep
    // their bus-prefix fill path below, gated on `bound_bus`.
    let mut unbound_state_actors: Vec<ir::UnboundStateActorSchema> = Vec::new();
    for (field, xid) in &transactor_fields {
        let xschema = &prog.transactors[xid.index()];
        // Bound-to TARGET instances are handled above (they appear in
        // `target_state` via `target_tlm_binds`, NOT in
        // `transactor_fields`); a stateless transactor has no per-instance
        // struct. The only `bound_bus.is_some()` entries here are bound-to
        // INITIATOR BFMs (added to `transactor_fields` alongside the bus-
        // prefix fill), so they share this per-instance state machinery
        // with the unbound DUT-poking form.
        if !xschema.requires_runtime_receiver() {
            continue;
        }
        let is_passive = passive_transactor_fields.contains(field);
        if target_state.contains_key(field) {
            return Err(LowerError::Invalid(format!(
                "name `{field}` is both a stateful transactor instance and a target-TLM \
                 responder in test `{}`",
                t.name.name
            )));
        }
        target_state.insert(
            field.clone(),
            xschema
                .state_fields
                .iter()
                .map(|f| (f.name.clone(), f.kind.clone()))
                .collect(),
        );
        // Bound-initiator methods retain their receiver-relative state and
        // logical BoundBus ports. Codegen supplies the per-instance state and
        // bus adapter, which keeps the callable eligible for common layout.
        let _ = is_passive;
        unbound_state_actors.push(ir::UnboundStateActorSchema {
            field: field.clone(),
            transactor: *xid,
            // Existing stateful actors normally retain their source-name ABI;
            // the precomputed map remaps only a generated-slot collision.
            // Demand-created stateless heartbeat storage is generated below.
            storage: transactor_storage_names[field].clone(),
        });
    }

    // ── Closure-hook cluster: `on <obj>.<method> pre/post` method hooks ──
    //
    // Resolve each collected hook to its transactor field + method, then
    // promote the test-scope `let`s the hook bodies capture by reference
    // into `_tb` scalar host fields (host-state promotion). The hook
    // bodies are lowered out of line while their subscription statements
    // remain in the run/check flow, so they share the same
    // resolution (`_tb.<field>` host state, the firing transactor's
    // `_tb.drv.last_read` state, the method's by-value params). v1 emits
    // these as `<Type>_<method>_pre/_post` `[&]`-capturing closures; the
    // promotion is what lets the function-per-CFG IR express them.
    let transactor_field_map: HashMap<String, TransactorId> =
        transactor_fields.iter().cloned().collect();
    let mut promoted_lets: HashSet<String> = HashSet::new();
    for h in &method_hook_asts {
        let Some(resolved) = resolve_test_method_hook(
            prog,
            &transactor_field_map,
            &passive_transactor_fields,
            &component_field_map,
            &component_field_modes,
            h,
        )?
        else {
            if let Some(path) = strict_method_hook_path(&h.event) {
                if path.len() == 2 && path.first().map(String::as_str) == Some("_tb") {
                    return Err(LowerError::Invalid(format!(
                        "`on {}` hook: a `pre`/`post` hook names a method to wrap \
                         (`on <field>.<method> pre`), but this path names only a testbench \
                         field",
                        path[1]
                    )));
                }
            }
            if !is_v1_method_hook_shape(h) {
                return Err(not_implemented(
                    "a `pre`/`post` hook on a non-method-path `on` handler at test scope",
                    "a hook side names a method to wrap; v1 routes every hooked `on` through \
                     its method-hook resolver and refuses a trigger that is not an \
                     `<obj>.<method>` path",
                    V1Status::Rejects,
                ));
            }
            let path = strict_method_hook_path(&h.event)
                .map(|mut segments| {
                    if segments.first().map(String::as_str) == Some("_tb") {
                        segments.remove(0);
                    }
                    segments.join(".")
                })
                .unwrap_or_else(|| "<expression>".to_string());
            return Err(LowerError::Invalid(format!(
                "`on {path}` hook path names no `hookable` method on a known transactor or \
                 component testbench field"
            )));
        };
        // Promote a captured run-scope `let` read (bare, un-shadowed) in the
        // hook body. Scope-aware (issue #458, same class as #452): an inner
        // same-named `let` shadows only its own lexical scope — the read-site
        // lowering resolves an in-scope local first — so a nested shadow must
        // not suppress a genuine top-level capture. The hook also sees the
        // firing method's args by the same names, so seed the scope with the
        // method's param names (a test-let sharing a param name resolves to
        // the param, not the promoted cell).
        let mut hook_scope = HashSet::new();
        for p in &resolved.params {
            hook_scope.insert(p.name.clone());
        }
        collect_promotable_check_reads(&h.body, &test_let_names, &hook_scope, &mut promoted_lets);
    }
    // Resolve `on regs.REG` per-register write callbacks against the
    // regblock bindings. A candidate `on <ident>.<name>` whose `<ident>`
    // is not a regblock binding is NOT a callback — push it back to
    // bare_stmts (it is a cycle-trigger handler, handled there).
    // Resolved callbacks: (binding, register, &OnHandler).
    let mut resolved_reg_cbs: Vec<(String, String, &crate::ast::OnHandler)> = Vec::new();
    for sourced in &reg_cb_asts {
        let s = sourced.stmt;
        let StmtKind::On(h) = &s.kind else {
            unreachable!("collected only StmtKind::On candidates");
        };
        let (binding, reg) = match &*h.event.kind {
            ExprKind::Field { target, name } => match &*target.kind {
                ExprKind::Ident(id) => (id.name.clone(), name.name.clone()),
                _ => unreachable!("collected only `on <ident>.<name>` shapes"),
            },
            _ => unreachable!("collected only `on <ident>.<name>` shapes"),
        };
        let Some(bctx) = regblock_bindings_map.get(&binding) else {
            // Not a regblock binding → a cycle-trigger handler; leave it
            // for the bare-statement path.
            bare_stmts.push(*sourced);
            continue;
        };
        if !bctx.registers.iter().any(|r| r.name == reg) {
            return Err(LowerError::Invalid(format!(
                "`on {binding}.{reg}`: regblock binding `{binding}` declares no register `{reg}`"
            )));
        }
        // A callback body may capture run-scope lets too (host-state
        // promotion, same as method hooks). Scope-aware (issue #458): a
        // nested same-named `let` must not suppress a genuine top-level
        // capture. The callback sees a single `data` param (the observed
        // write value), so seed the scope with it.
        let mut cb_scope = HashSet::new();
        cb_scope.insert("data".to_string());
        collect_promotable_check_reads(&h.body, &test_let_names, &cb_scope, &mut promoted_lets);
        resolved_reg_cbs.push((binding, reg, h));
    }
    // Check-phase host-state promotion: a test-scope `let` that is read
    // (bare) in the `check`/`teardown` body. v1 hoists every test-scope
    // let to `main`-scope so run AND check capture it by reference; the
    // IR splits run and check into separate functions, so a let written
    // in run and read in check needs a shared cell. Promote it to the
    // SAME `_tb` scalar host field the closure-hook path uses (reads →
    // `Expr::TbField`, writes → `Stmt::TbFieldWrite`), so the value
    // persists across the run→check boundary inside the shared `_tb`
    // struct — trace-equivalent, since a `_tb` field write emits no
    // observable trace event, exactly like a v1 shared-scope local
    // mutation. The constant-initializer requirement (enforced below) is
    // a precise narrowing of v1: a non-constant-init check-read let is
    // rejected loudly rather than miscompiled.
    if let Some(s) = scope {
        // Promote a test-scope `let` when the check/teardown phase has at
        // least one *un-shadowed* bare read of it. A same-named `let`
        // declared inside the check body shadows the test-scope let only at
        // read sites within that inner decl's lexical scope — and the
        // read-site lowering (`exprs.rs`) already resolves an in-scope local
        // before the promotion/rejection paths, so a per-site-shadowed read
        // is handled correctly without any promotion. The decision must
        // therefore be scope-aware: the old flat "any nested decl of this
        // name suppresses promotion" rule over-rejected the common case of a
        // top-level check read alongside an unrelated nested shadow (issue
        // #452). Conversely we must NOT promote a name read only where it is
        // shadowed, since promotion drops the run-scope let and would then
        // require a compile-time-constant initializer.
        let empty = HashSet::new();
        if let Some(b) = &s.check {
            collect_promotable_check_reads(b, &test_let_names, &empty, &mut promoted_lets);
        }
        if let Some(b) = &s.teardown {
            collect_promotable_check_reads(b, &test_let_names, &empty, &mut promoted_lets);
        }
    }
    // Promote each captured let: drop its `let` declaration (it becomes a
    // `_tb` field with a default) and register it as a scalar host field.
    // Constant initializers live in the field's `default`; a typed runtime
    // initializer becomes a source-ordered `_tb.<name> = <expr>` at the
    // original declaration position in the run function.
    let mut promoted_runtime_inits: HashMap<String, AstStmt> = HashMap::new();
    let mut test_let_scalar_types: HashMap<String, IrType> = HashMap::new();
    if !promoted_lets.is_empty() {
        // Register one `_tb` scalar field per promoted let, in declaration
        // order (deterministic schema order).
        for s in &test_let_stmts {
            let StmtKind::Let(l) = &s.kind else { continue };
            exprs::reject_untyped_literal_let(l, consts)?;
            if !promoted_lets.contains(&l.name.name) {
                if let Some(ty) = l.ty.as_ref().and_then(tb_scalar_field_ir_type).or_else(|| {
                    l.value.as_ref().and_then(|value| {
                        infer_promoted_scalar_type(
                            value,
                            &test_let_scalar_types,
                            helpers,
                            extern_fns,
                            record_ids,
                        )
                        .filter(|ty| !matches!(ty, IrType::Unknown))
                    })
                }) {
                    test_let_scalar_types.insert(l.name.name.clone(), ty);
                }
                continue;
            }
            let inferred_ty = l.value.as_ref().and_then(|value| {
                infer_promoted_scalar_type(
                    value,
                    &test_let_scalar_types,
                    helpers,
                    extern_fns,
                    record_ids,
                )
                .filter(|ty| !matches!(ty, IrType::Unknown))
            });
            let declared_ty = l.ty.as_ref().and_then(tb_scalar_field_ir_type);
            let ty = declared_ty
                .clone()
                .or_else(|| inferred_ty.clone())
                .unwrap_or(IrType::UInt(None));
            let default = match l.value.as_ref().map(|v| &*v.kind) {
                Some(ExprKind::Int(s)) => {
                    match exprs::parse_int_literal_checked(s) {
                        Ok(v) => v,
                        // Not "non-integer" — the literal IS an integer,
                        // it just has no slot: a promoted `let` becomes a
                        // `_tb` field, and every field schema carries its
                        // default as a `u64`. `Invalid` was the wrong
                        // grade for it as well, and the differential
                        // harness asserts on exactly that pairing: v1
                        // compiles `_harc_u128 w = <literal>;`, which g++
                        // accepts with a `-Woverflow` warning and
                        // evaluates to 0. That is the same measurement
                        // the testbench-field default already carries, so
                        // it gets the same label.
                        Err(exprs::IntLiteralErr::Overflows) => {
                            return Err(not_implemented(
                                &format!(
                                    "a promoted test-scope `let {}` whose initializer \
                                     `{s}` does not fit the 64-bit \
                                     constant-evaluation domain",
                                    l.name.name
                                ),
                                "a test-scope let captured by a closure hook OR read in \
                                 the check phase is promoted to a `_tb` host field, whose \
                                 default is held as a 64-bit value; v1 emits the literal \
                                 into the member initializer, where g++ truncates it to 0 \
                                 with only a warning"
                                    .to_string(),
                                V1Status::SilentlyMisLowers,
                            ));
                        }
                        Err(exprs::IntLiteralErr::NotAnInteger) => {
                            return Err(LowerError::Invalid(format!(
                                "promoted `let {}` has a non-integer initializer",
                                l.name.name
                            )))
                        }
                    }
                }
                Some(ExprKind::Bool(b)) => *b as u64,
                None => 0,
                Some(_) => {
                    // A bare DUT-port initializer has the same host-scalar
                    // fallback as an ordinary untyped port read: until SV
                    // metadata supplies an exact width, v1 stores it in its
                    // default uint64 carrier.  The source-ordered assignment
                    // below still lowers the port through DutRead, so using
                    // UInt(None) here only sizes the persistent `_tb` cell.
                    // Promoted storage already uses the same widthless host-scalar fallback as
                    // ordinary inferred lets. The source-ordered assignment below performs the
                    // actual runtime computation, so a composed initializer needs no special
                    // declaration-time type information beyond `UInt(None)`.
                    promoted_runtime_inits.insert(
                        l.name.name.clone(),
                        AstStmt {
                            kind: StmtKind::Assign {
                                target: crate::ast::Expr::new(
                                    ExprKind::Ident(l.name.clone()),
                                    l.name.span,
                                ),
                                value: l.value.as_ref().expect("matched Some initializer").clone(),
                            },
                            span: l.span,
                        },
                    );
                    0
                }
            };
            test_let_scalar_types.insert(l.name.name.clone(), ty.clone());
            let scalar = ir::TbScalarFieldSchema {
                name: l.name.name.clone(),
                ty,
                default: ir::ScalarDefault::Narrow(default),
            };
            scalar_fields.push(scalar.clone());
            state_fields.push(ir::TbStateFieldSchema::Scalar(scalar));
        }
    }

    let tb_id = TestbenchId(prog.testbenches.len() as u32);
    ir::validate_component_binding_modes(&prog.components, &component_field_bindings).map_err(
        |err| {
            LowerError::Invalid(format!(
                "test `{}` has invalid component instance modes: {err}",
                t.name.name
            ))
        },
    )?;
    prog.testbenches.push(TestbenchSchema {
        type_id: testbench_type,
        name: tb_schema_name,
        dut_field: "dut".to_string(),
        dut_type: dut_type.clone(),
        probes: testbench_probes,
        cov_fields: cov_fields.clone(),
        scalar_fields: scalar_fields.clone(),
        queue_fields: queue_fields.clone(),
        state_fields,
        connects: tb_connects,
        record_fields: record_fields.clone(),
        bus_bindings: bus_bindings.clone(),
        bound_bus_instances,
        transactor_fields: transactor_fields.clone(),
        passive_transactor_fields: passive_transactor_fields.clone(),
        scoreboard_fields: scoreboard_fields.clone(),
        regblock_bindings: regblock_binding_schemas,
        addrmap_mirror_helpers,
        target_tlm_actors: target_tlm_actors.clone(),
        component_fields: component_field_bindings,
        unbound_state_actors,
        synthetic,
        // Back-patched after the handler bodies are lowered (below).
        periodic_services: Vec::new(),
        cycle_services: Vec::new(),
    });

    // Assemble run/check statement lists. Mirrors v1: the coroutine
    // executes setup → run → check → teardown sequentially; the IR
    // splits them into a Run function (setup+run) and a Check function
    // (check+teardown) that backends emit back-to-back.
    // Hoisted test-scope lets first (v1 evaluates them at `main` scope
    // before the coroutine bootstraps — i.e. before any body statement
    // and before the first clock edge), then the body in scope order.
    let tb_event_registration_stmts: Vec<AstStmt> = tb_event_asts
        .into_iter()
        .map(|handler| AstStmt {
            span: handler.span,
            kind: StmtKind::On(handler),
        })
        .collect();
    let mut run_stmts: Vec<SourcedStmt<'_>> = Vec::with_capacity(
        test_let_stmts.len() + tb_event_registration_stmts.len(),
    );
    for (stmt, source) in test_let_stmts.iter().zip(test_let_sources.iter().copied()) {
        let StmtKind::Let(l) = &stmt.kind else {
            run_stmts.push(SourcedStmt::new(stmt, source));
            continue;
        };
        if let Some(init) = promoted_runtime_inits.get(&l.name.name) {
            run_stmts.push(SourcedStmt::new(init, source));
        } else if !promoted_lets.contains(&l.name.name) {
            run_stmts.push(SourcedStmt::new(stmt, source));
        }
    }
    let n_hoisted_lets = run_stmts.len();
    run_stmts.extend(
        tb_event_registration_stmts
            .iter()
            .map(|stmt| SourcedStmt::new(stmt, source_id)),
    );
    let mut check_stmts: Vec<SourcedStmt<'_>> = Vec::new();
    // Bare statements that precede the `scope` block run before its
    // setup/run (matching v1's single-coroutine item-order emission);
    // those that follow it run after teardown.
    let (bare_before_scope, bare_after_scope) = bare_stmts.split_at(n_bare_before_scope);
    if scope.is_some() {
        run_stmts.extend(bare_before_scope.iter().copied());
    }
    if let Some(s) = scope {
        if let Some(b) = &s.setup {
            collect_stmts(b, !synthetic, &mut run_stmts);
        }
        if let Some(b) = &s.run {
            collect_stmts(b, false, &mut run_stmts);
        }
        if let Some(b) = &s.check {
            collect_stmts(b, false, &mut check_stmts);
        }
        if let Some(b) = &s.teardown {
            collect_stmts(b, false, &mut check_stmts);
        }
        check_stmts.extend(bare_after_scope.iter().copied());
    }
    // Precise rejection for the per-register `on regs.REG ... end on`
    // write callback residual at test scope. This is out of the TB-IR
    // subset (see `regblock::detect_regblock_residual`); without this
    // pass a `record_test`-shaped test trips the generic bare-statement/
    // scope mixing error below, which buries the real reason. The passive
    // `record_write`/`record_read` API itself IS lowered. Scan both bare
    // statements and the scope blocks' bodies.
    {
        let binding_names: std::collections::HashSet<&str> =
            regblock_bindings_map.keys().map(|s| s.as_str()).collect();
        let mut scan: Vec<&AstStmt> = bare_stmts.iter().map(|s| s.stmt).collect();
        scan.extend(run_stmts.iter().skip(n_hoisted_lets).map(|s| s.stmt));
        scan.extend(check_stmts.iter().map(|s| s.stmt));
        for s in scan {
            if let Some(detail) = regblock::detect_regblock_residual(s, &binding_names) {
                return Err(LowerError::Invalid(format!(
                    "internal error: extracted regblock callback escaped callback lowering: {detail}"
                )));
            }
        }
    }
    if scope.is_some() && !bare_stmts.is_empty() {
        // Bare statements — including a bare `cover` — are already routed
        // into the run/check lists by item order above (pre-scope → run
        // front, post-scope → check tail); nothing more to append here.
        // TB-IR's file-scope coverage counters make a bare `cover` well-defined
        // even when the same test also declares a scoped run block.
    } else {
        // No scope: every bare statement is the run body, in order.
        run_stmts.extend(bare_stmts.iter().copied());
    }
    if run_stmts.len() == n_hoisted_lets && check_stmts.is_empty() {
        return Err(LowerError::Invalid(format!(
            "test `{}` has no body — add a `scope sim`, `run`, or bare statements",
            t.name.name
        )));
    }

    // Inline `<phase>()` call sites with the phase block's statements. v1
    // emits each phase as a captured `[&]() -> void` lambda + a plain
    // call; the IR splices the body at the call site (observably identical
    // — the phase body runs in the run/check coroutine context). Recurses
    // so a phase may call another; a cycle is rejected.
    if !phases.is_empty() {
        let mut expanded_run = Vec::with_capacity(run_stmts.len());
        for &s in &run_stmts {
            expand_phase_calls(s, &phases, &mut Vec::new(), &mut expanded_run, &t.name.name)?;
        }
        run_stmts = expanded_run;
        let mut expanded_check = Vec::with_capacity(check_stmts.len());
        for &s in &check_stmts {
            expand_phase_calls(
                s,
                &phases,
                &mut Vec::new(),
                &mut expanded_check,
                &t.name.name,
            )?;
        }
        check_stmts = expanded_check;
    }

    // Reserve `FunctionId`s for the `on regs.REG` write callbacks so
    // `try_lower_record_write` (run during run/check/callback lowering)
    // can reference the matching callback that hasn't been lowered yet.
    // Pushes after the ctx, in this order: samplers, run, check?, then reg
    // callbacks. Statement hook bodies are pending functions and therefore
    // do not consume ids until the final side-table drain.
    let mut regblock_callbacks: HashMap<String, Vec<(String, FunctionId)>> = HashMap::new();
    {
        let n_check = if check_stmts.is_empty() { 0 } else { 1 };
        let cb_base = prog.functions.len()
            + cov_fields.len()
            + 1 // run
            + n_check;
        for (i, (binding, reg, _)) in resolved_reg_cbs.iter().enumerate() {
            regblock_callbacks
                .entry(binding.clone())
                .or_default()
                .push((reg.clone(), FunctionId((cb_base + i) as u32)));
        }
    }

    let heartbeat_transactor_fields = Rc::new(RefCell::new(
        testbench_method_heartbeat_fields
            .get(&testbench_type)
            .cloned()
            .unwrap_or_default(),
    ));
    let existing_transactor_storage: HashMap<String, String> = prog.testbenches[tb_id.index()]
        .unbound_state_actors
        .iter()
        .map(|actor| (actor.field.clone(), actor.storage.clone()))
        .collect();
    let heartbeat_transactor_storage: HashMap<String, String> = transactor_fields
        .iter()
        .map(|(field, _)| {
            (
                field.clone(),
                existing_transactor_storage
                    .get(field)
                    .cloned()
                    .unwrap_or_else(|| transactor_storage_names[field].clone()),
            )
        })
        .collect();
    let mut ctx = LowerCtx {
        source_id,
        diagnostics,
        sv_semantics,
        dut_field: "dut".to_string(),
        tb_field: if synthetic {
            None
        } else {
            Some("_tb".to_string())
        },
        enum_names: enum_names.clone(),
        cov_fields: cov_fields.iter().cloned().collect(),
        covgroups: prog.covgroups.clone(),
        clock_names: clock_specs.iter().map(|c| c.name.clone()).collect(),
        allow_scheduler_time_waits: true,
        record_ids: record_ids.clone(),
        records: prog.records.clone(),
        bus_bindings: bus_binding_decls,
        bus_origins: bus_bindings
            .iter()
            .map(|binding| {
                (
                    binding.field.clone(),
                    ir::PortOrigin::BusBinding {
                        binding: binding.id,
                        field: binding.field.clone(),
                    },
                )
            })
            .collect(),
        transactor_fields: transactor_fields.iter().cloned().collect(),
        target_transactor_fields: target_tlm_actors
            .iter()
            .map(|actor| (actor.instance.clone(), actor.transactor))
            .collect(),
        passive_transactor_fields: passive_transactor_fields.clone(),
        transactors: prog.transactors.clone(),
        heartbeat_transactor_fields: Rc::clone(&heartbeat_transactor_fields),
        heartbeat_transactor_storage: heartbeat_transactor_storage.clone(),
        scoreboard_fields: scoreboard_fields.iter().cloned().collect(),
        scoreboards: prog.scoreboards.clone(),
        consts: consts.clone(),
        properties: properties.clone(),
        owner: Some(tb_id),
        ambiguous_variants: ambiguous_variants.clone(),
        tb_scalar_fields: scalar_fields
            .iter()
            .map(|f| (f.name.clone(), f.ty.clone()))
            .collect(),
        tb_queue_fields: queue_fields
            .iter()
            .map(|f| (f.name.clone(), f.elem.clone()))
            .collect(),
        tb_record_fields: record_fields.clone(),
        regblock_callbacks: regblock_callbacks.clone(),
        tb_methods,
        tb_method_functions,
        test_scope_lets: test_let_names,
        regblock_instance_types: regblock_instance_names(regblock_ids, addrmap_decls),
        regblock_bindings: regblock_bindings_map,
        regblock_init_order,
        addrmap_bindings: addrmap_bindings_map,
        addrmap_init_order,
        bare_transactor_fields,
        target_state,
        components: prog.components.clone(),
        component_fields: component_field_map,
        component_modes: component_field_modes,
        record_keeps: record_keeps.clone(),
        randomize_problem_ids: randomize_problem_ids.clone(),
        tseqs: tseq_records.clone(),
        probes: probes.clone(),
        partial_probe_names: HashSet::new(),
        extern_fns: extern_fns.clone(),
        // Populated just below (before run/check lowering) when the
        // native-lifecycle switch is on and the bound testbench declares
        // lifecycle phases; empty otherwise.
        tb_lifecycle_fns: HashMap::new(),
    };

    if lowered_testbench_types.insert(testbench_type) {
        let method_schemas = prog.testbench_types[testbench_type.index()].methods.clone();
        for (method_index, method_schema) in method_schemas.into_iter().enumerate() {
            let method = ctx.tb_methods.get(&method_schema.name).ok_or_else(|| {
                LowerError::Invalid(format!(
                    "testbench type `{}` is missing canonical method `{}`",
                    prog.testbench_types[testbench_type.index()].name,
                    method_schema.name
                ))
            })?;
            let lowered = lower_testbench_method_body(
                method,
                method_schema.function,
                testbench_type,
                ir::TestbenchMethodId(method_index as u32),
                &dut_type,
                &ctx,
                helpers,
                side_tables,
            )?;
            prog.functions[method_schema.function.index()] = lowered;
        }
        testbench_method_heartbeat_fields
            .insert(testbench_type, heartbeat_transactor_fields.borrow().clone());
    }

    // Synthesized auto-sampler functions, one per covergroup field, in
    // declaration order. Sampling is schema-driven (the bin counters
    // live in the emitted covergroup struct, outside IR locals), so
    // the function body is empty — the function records the
    // registration slot and covgroup binding for backends.
    for (field, cg) in &cov_fields {
        let id = FunctionId(prog.functions.len() as u32);
        prog.functions.push(TbFunction {
            assignment_sources: Vec::new(),
            condition_sources: Vec::new(),
            sv_assignments: None,
            sv_conditions: None,
            write_sources: Vec::new(),
            port_snapshots: std::collections::BTreeSet::new(),
            sv_writes: None,
            id,
            name: format!("sample_{}_{}", t.name.name, field),
            kind: FunctionKind::SamplerAuto { covgroup: *cg },
            params: Vec::new(),
            locals: Vec::new(),
            blocks: vec![BasicBlock {
                stmts: Vec::new(),
                terminator: Terminator::Return,
            }],
            entry: BlockId(0),
            owner: Some(tb_id),
            testbench_record_locals: Vec::new(),
            ret: None,
            implicit_returns: Vec::new(),
        });
    }

    // #619 M4a: lower each bound testbench's reusable lifecycle phase body
    // ONCE into a `FunctionKind::TestbenchLifecycle` function (shared
    // across every test that binds the testbench) and expose the
    // FunctionIds to the marker-call lowering below via `ctx`. The bodies
    // were captured pre-rewritten by the sharing desugar. A
    // `__harc_tb_lifecycle_<phase>()` marker in the run/check body then
    // lowers to a `Terminator::TbLifecycleCall` to the mapped function,
    // which the emitter re-inlines — reproducing the historical inlined
    // output. No-op when the switch is off (both maps are empty).
    //
    // NOTE (known limitation): a lifecycle body that registers per-test
    // side-table entries (a concurrent `cover`/property) would be counted
    // for the FIRST binding test only, since the shared function is lowered
    // once. No fixture exercises that today (lifecycle bodies in the corpus
    // hold no cover/property/randomize); see docs/619-m4a-ir-ownership.md.
    if let Some(tbn) = &tb_name {
        for phase in [
            crate::ast::LifecyclePhase::Setup,
            crate::ast::LifecyclePhase::Check,
            crate::ast::LifecyclePhase::Teardown,
        ] {
            let Some(body) = shared_lifecycle_bodies.get(&(tbn.clone(), phase)) else {
                continue;
            };
            let fid =
                if let Some(existing) = shared_lifecycle_fns.get(tbn).and_then(|m| m.get(&phase)) {
                    *existing
                } else {
                    let fid = FunctionId(prog.functions.len() as u32);
                    let f = lower_tb_lifecycle_body(
                        fid,
                        format!("__tb_lifecycle_{tbn}_{phase:?}"),
                        Some(tb_id),
                        tb_id,
                        phase,
                        body,
                        &ctx,
                        helpers,
                        side_tables,
                    )?;
                    prog.functions.push(f);
                    shared_lifecycle_fns
                        .entry(tbn.clone())
                        .or_default()
                        .insert(phase, fid);
                    fid
                };
            ctx.tb_lifecycle_fns.insert(phase, fid);
        }
    }

    // Concurrent `cover` checks minted from here on belong to THIS test:
    // the end-of-test summary reports exactly the ones its own bodies
    // register (v1 clears its per-test `covers` list the same way).
    let cover_base = side_tables.borrow().cover_checks.len();

    let run_id = FunctionId(prog.functions.len() as u32);
    let run_fn = lower_function(
        run_id,
        format!("run_{}", t.name.name),
        FunctionKind::TestBody {
            test: test_id,
            member: ir::TestCallableMember::Run,
            name: t.name.name.clone(),
        },
        Some(tb_id),
        &run_stmts,
        &ctx,
        helpers,
        side_tables,
    )?;
    prog.functions.push(run_fn);

    let check = if check_stmts.is_empty() {
        None
    } else {
        let check_id = FunctionId(prog.functions.len() as u32);
        let check_fn = lower_function(
            check_id,
            format!("check_{}", t.name.name),
            FunctionKind::TestBody {
                test: test_id,
                member: ir::TestCallableMember::Check,
                name: t.name.name.clone(),
            },
            Some(tb_id),
            &check_stmts,
            &ctx,
            helpers,
            side_tables,
        )?;
        prog.functions.push(check_fn);
        Some(check_id)
    };

    // Lower each `on regs.REG` per-register write callback as a
    // `FunctionKind::TestHook` function (single `data` param), then
    // back-patch its FunctionId onto the binding's `callbacks` table.
    // `record_write` dispatches the matching callback after the mirror
    // update, guarded by a per-binding recursion-depth counter.
    for (binding, reg, h) in &resolved_reg_cbs {
        let cb_id = FunctionId(prog.functions.len() as u32);
        // Must match the id reserved into `ctx.regblock_callbacks` so the
        // `RecordWriteCb` firing sites reference this exact callback.
        debug_assert!(
            regblock_callbacks
                .get(binding)
                .is_some_and(|v| v.iter().any(|(r, f)| r == reg && *f == cb_id)),
            "reg callback id drift for {binding}.{reg}"
        );
        let cb_fn = lower_reg_cb_body(
            cb_id,
            ir::TestHookMember::RegblockWrite {
                binding: binding.clone(),
                register: reg.clone(),
            }
            .function_name(&t.name.name),
            Some(tb_id),
            &h.body,
            &ctx,
            helpers,
            side_tables,
            ir::TestHookMember::RegblockWrite {
                binding: binding.clone(),
                register: reg.clone(),
            },
        )?;
        prog.functions.push(cb_fn);
        let tb = &mut prog.testbenches[tb_id.index()];
        let b = tb
            .regblock_bindings
            .iter_mut()
            .find(|b| &b.field == binding)
            .expect("regblock binding resolved above");
        if b.callbacks.iter().any(|(r, _)| r == reg) {
            return Err(LowerError::Invalid(format!(
                "`on {binding}.{reg}`: register `{reg}` already has a write callback"
            )));
        }
        b.callbacks.push((reg.clone(), cb_id));
    }

    // Lower each testbench-scoped `on <N> cycles [phase post_eval]`
    // periodic handler (issue #485). The body is a zero-arg
    // `FunctionKind::TestHook` function (emitted as a free `[&]`-capturing
    // lambda alongside method hooks); the backend registers it into the
    // per-cycle `_checkers` / `_post_eval_services` vector with a
    // last-fire stamp gated on `period`. The period must be a positive
    // integer literal in this subset.
    if !tb_periodic_asts.is_empty() {
        // The testbench decl is needed to rewrite bare field/method refs
        // in the handler body; re-fetch it (the item-walk borrow ended).
        let tb_decl = tb_name
            .as_ref()
            .and_then(|tbn| components.get(tbn).copied())
            .expect("tb_periodic_asts is only populated for an impl-bound testbench");
        let mut periodic_services: Vec<ir::TbPeriodicServiceSchema> = Vec::new();
        for (service_index, h) in tb_periodic_asts.iter().enumerate() {
            // The FOURTH landing of the non-literal periodic period,
            // after the three bound-to transactor arms in
            // `transactors.rs`, and it behaves identically — which is
            // the point of grouping by what a construct DOES rather
            // than where it is spelled.
            //
            // v1 emits the period expression verbatim into a
            // `_checkers` closure registered near the top of the run
            // function, ahead of the impl's own `let`s:
            //
            //   * `on per cycles` with `let per = 2` — `(int64_t)(per)`
            //     at line 161, `int64_t per = 2;` at line 175. Does not
            //     compile.
            //   * the same with a file-scope `const per = 7` as well —
            //     the closure resolves to the `constexpr` at namespace
            //     scope, so it COMPILES, and the rest of the run body
            //     sees the `let` that shadows it. Built and run: 2
            //     firings in 21 cycles where the source asks for a
            //     period of 2.
            //
            // Worst-under-arm, and a silent drop in rate is the worst
            // of the two, so `SilentlyMisLowers`.
            let period = tb_periodic_literal(&h.event).ok_or_else(|| {
                not_implemented(
                    &format!(
                        "a testbench-scoped `on <N> cycles` handler in `{}` with a \
                         non-literal or non-positive period",
                        t.name.name
                    ),
                    "`on 0 cycles` makes v1 emit a handler its own `period > 0` guard \
                     never fires; a period naming one of the impl's own `let` bindings \
                     either fails to compile or silently picks up a same-named file-scope \
                     `const` and runs at the wrong rate. A period naming only a file-scope \
                     `const` does work under v1",
                    V1Status::SilentlyMisLowers,
                )
            })?;
            let fid = FunctionId(prog.functions.len() as u32);
            let f = lower_tb_periodic_service_body(
                fid,
                ir::TestHookMember::TestbenchPeriodic {
                    service: service_index as u32,
                }
                .function_name(&t.name.name),
                Some(tb_id),
                tb_decl,
                h,
                &ctx,
                helpers,
                side_tables,
                ir::TestHookMember::TestbenchPeriodic {
                    service: service_index as u32,
                },
            )?;
            side_tables
                .borrow_mut()
                .synchronous_callbacks
                .push(SynchronousCallbackSite {
                    function: fid,
                    pending: false,
                    kind: SynchronousCallbackKind::TestbenchPeriodic,
                    source_id: ctx.source_id,
                    span: h.span,
                });
            prog.functions.push(f);
            periodic_services.push(ir::TbPeriodicServiceSchema {
                period,
                function: fid,
                phase: ir::HandlerPhase::from_ast(h.phase),
            });
        }
        prog.testbenches[tb_id.index()].periodic_services = periodic_services;
    }

    // Lower each testbench-scoped `on <bool-expr> [phase post_eval]`
    // cycle-trigger handler (issue #494 P2b). The body lowers to a zero-arg
    // `FunctionKind::TestHook` function (like the periodic form); the
    // trigger predicate lowers alongside it as a standalone `ir::Expr` that
    // the backend re-evaluates every cycle in a `_checkers` /
    // `_post_eval_services` registration closure, gated on the recorded
    // edge mode. Mirrors v1's `emit_cycle_trigger`.
    if !tb_cycle_asts.is_empty() {
        let tb_decl = tb_name
            .as_ref()
            .and_then(|tbn| components.get(tbn).copied())
            .expect("tb_cycle_asts is only populated for an impl-bound testbench");
        let mut cycle_services: Vec<ir::TbCycleServiceSchema> = Vec::new();
        for (service_index, h) in tb_cycle_asts.iter().enumerate() {
            let fid = FunctionId(prog.functions.len() as u32);
            let (f, trigger) = lower_tb_cycle_service_body(
                fid,
                ir::TestHookMember::TestbenchCycle {
                    service: service_index as u32,
                }
                .function_name(&t.name.name),
                Some(tb_id),
                tb_decl,
                h,
                &ctx,
                helpers,
                side_tables,
                ir::TestHookMember::TestbenchCycle {
                    service: service_index as u32,
                },
            )?;
            side_tables
                .borrow_mut()
                .synchronous_callbacks
                .push(SynchronousCallbackSite {
                    function: fid,
                    pending: false,
                    kind: SynchronousCallbackKind::TestbenchCycle,
                    source_id: ctx.source_id,
                    span: h.span,
                });
            prog.functions.push(f);
            cycle_services.push(ir::TbCycleServiceSchema {
                trigger,
                edge: ir::CycleEdge::from_ast(h.edge),
                function: fid,
                phase: ir::HandlerPhase::from_ast(h.phase),
            });
        }
        prog.testbenches[tb_id.index()].cycle_services = cycle_services;
    }

    // A stateless direct transactor normally needs no per-instance C++
    // object, but an idle/quiesced predicate reads its auto-injected
    // activity stamps. Materialize storage only for fields that actually
    // lowered such a predicate. Rebuild in declaration order rather than
    // appending the late discoveries: declaration order is observable when
    // generated names collide and was a source-order lesson from the prior
    // method-hook batch.
    {
        let requested = heartbeat_transactor_fields.borrow();
        let already_stateful: HashMap<String, ir::UnboundStateActorSchema> = prog.testbenches
            [tb_id.index()]
        .unbound_state_actors
        .iter()
        .map(|actor| (actor.field.clone(), actor.clone()))
        .collect();
        prog.testbenches[tb_id.index()].unbound_state_actors = transactor_fields
            .iter()
            .filter_map(|(field, xid)| {
                already_stateful.get(field).cloned().or_else(|| {
                    requested
                        .contains(field)
                        .then(|| ir::UnboundStateActorSchema {
                            field: field.clone(),
                            transactor: *xid,
                            storage: heartbeat_transactor_storage[field].clone(),
                        })
                })
            })
            .collect();
    }

    prog.tests.push(TestSchema {
        id: test_id,
        name: t.name.name.clone(),
        testbench: tb_id,
        run: run_id,
        check,
        clock_domain: clock_specs.first().and_then(|c| c.domain.clone()),
        clocks: clock_specs,
        cover_checks: (cover_base..side_tables.borrow().cover_checks.len())
            .map(|i| ir::CoverCheckId(i as u32))
            .collect(),
    });
    Ok(())
}

/// Parse the cycle count of a testbench-scoped `on <N> cycles` periodic
/// handler (issue #485). The parser stashes the period expression in
/// `OnHandler::event`; this subset requires a positive integer literal.
/// Returns `None` for a non-literal or non-positive period.
fn tb_periodic_literal(event: &crate::ast::Expr) -> Option<u64> {
    let v = exprs::parse_int_literal_expr(event)?;
    (v > 0).then_some(v)
}

/// Recognize a bare phase-call statement `<name>()` — `StmtKind::Expr`
/// of a zero-arg `Call` whose callee is a plain identifier naming a
/// declared `phase`. Returns the phase name on a match.
fn phase_call_name<'a>(s: &AstStmt, phases: &HashMap<String, &'a Block>) -> Option<String> {
    let StmtKind::Expr(e) = &s.kind else {
        return None;
    };
    let ExprKind::Call { callee, args } = &*e.kind else {
        return None;
    };
    if !args.is_empty() {
        return None;
    }
    let ExprKind::Ident(id) = &*callee.kind else {
        return None;
    };
    phases.contains_key(&id.name).then(|| id.name.clone())
}

/// Inline a single statement into `out`, expanding any `<phase>()` call
/// site with the phase block's statements (recursively, so a phase may
/// call another). `active` tracks the phase-expansion stack to reject a
/// recursive cycle. A non-phase-call statement is pushed unchanged.
fn expand_phase_calls<'a>(
    sourced: SourcedStmt<'a>,
    phases: &HashMap<String, &'a Block>,
    active: &mut Vec<String>,
    out: &mut Vec<SourcedStmt<'a>>,
    test_name: &str,
) -> Result<(), LowerError> {
    let s = sourced.stmt;
    if let Some(name) = phase_call_name(s, phases) {
        if active.contains(&name) {
            return Err(LowerError::Invalid(format!(
                "phase `{name}` is called recursively in test `{test_name}`"
            )));
        }
        active.push(name.clone());
        let body = phases[&name];
        for (index, inner) in body.stmts.iter().enumerate() {
            let source_id = body.stmt_source(index);
            let source_id = if source_id.is_known() {
                source_id
            } else {
                sourced.source_id
            };
            expand_phase_calls(
                SourcedStmt::new(inner, source_id),
                phases,
                active,
                out,
                test_name,
            )?;
        }
        active.pop();
        return Ok(());
    }
    out.push(sourced);
    Ok(())
}

/// Flatten a block's statements, optionally skipping the synthesized
/// `_tb.dut = dut` wire (it is scaffolding-owned in the IR backend —
/// the emitter wires the TB struct's DUT pointer before the body runs).
fn collect_stmts<'a>(b: &'a Block, skip_tb_wire: bool, out: &mut Vec<SourcedStmt<'a>>) {
    for (index, s) in b.stmts.iter().enumerate() {
        if skip_tb_wire && is_tb_dut_wire(s) {
            continue;
        }
        out.push(SourcedStmt::new(s, b.stmt_source(index)));
    }
}

/// Reject named arguments that would be bound BY POSITION to the wrong
/// parameter.
///
/// Every `CallArg::Named` consumer that simply takes `value` and drops
/// `name` is silently reordering: `bus.w.send(strb = 15, data = t.value)`
/// emitted `axil_w_data = 15` / `axil_w_strb = t.value` under TB-IR
/// itself until this guard existed — the same silent swap v1 performs,
/// which is exactly what `SilentlyMisLowers` documents TB-IR as refusing
/// rather than matching.
///
/// Takes the DECLARED parameter names and refuses only when a name does
/// not match the position it sits in. That matters: the first version of
/// this guard keyed on arity alone, and so refused
/// `bus.w.send(data = t.value, strb = 15)` — names in declaration order,
/// which both backends lower correctly — with a message asserting v1
/// "silently emits something else". **Refusing a correct program with a
/// false explanation is not the safe side of a classification.**
///
/// The three bus callers read `declared` from the channel payload or
/// `m.args`. `record_write` is a BUILTIN with no declaration node, and
/// its list was consequently written from memory as `["reg", "value"]`
/// when the real signature is `(addr, data)` — refusing the documented
/// named form, and unmatchable at position 1 besides, since `reg` is a
/// lexer keyword. A caller without a declaration to read has to check
/// its list against the diagnostic and the docs; do not assume every
/// caller here has one.
pub(crate) fn reject_misplaced_named_args(
    args: &[crate::ast::CallArg],
    declared: &[String],
    construct: &str,
) -> Result<(), LowerError> {
    // Report the WORST argument, not the first. The two classes below
    // are not equally bad and the arguments are not examined in order
    // of badness, so returning on the first one found let the milder
    // verdict hide the graver one: in
    // `f(nosuch = 1, hi = 2, lo = 3)` the unknown name comes first and
    // its `Invalid` was returned, so the genuine swap behind it — a
    // SILENT mis-lowering, the thing this guard exists to catch — was
    // never reported. Fixing the typo then revealed a second error,
    // which is precisely the experience a diagnostic should not give.
    let mut unknown: Option<LowerError> = None;
    for (i, a) in args.iter().enumerate() {
        let crate::ast::CallArg::Named { name, .. } = a else {
            continue;
        };
        // A name that matches its own position binds where the user
        // meant, so the dropped name changes nothing.
        if declared.get(i).is_some_and(|d| *d == name.name) {
            continue;
        }
        // A name that matches NO parameter is a program error, not a
        // subset gap: there is no backend that could honour it, and the
        // value simply lands wherever it was written. Calling it
        // `SilentlyMisLowers` would claim v1 emits something else, and
        // for a typo sitting in a valid position v1 emits exactly the
        // right code — the same false-explanation class this guard was
        // rewritten to stop producing. Held, not returned, so a swap
        // later in the list still wins.
        if !declared.contains(&name.name) {
            unknown.get_or_insert_with(|| {
                LowerError::Invalid(format!(
                    "`{}` names no parameter of {construct} (expected {})",
                    name.name,
                    declared
                        .iter()
                        .map(|d| format!("`{d}`"))
                        .collect::<Vec<_>>()
                        .join(", "),
                ))
            });
            continue;
        }
        // A "swap" claim only makes sense when the positions
        // correspond, i.e. when the call supplies exactly as many
        // arguments as the callee declares. `axil_write(data = t.value)`
        // on a two-parameter method is UNDER-SUPPLIED: v1 emits the same
        // under-supplied call the positional `axil_write(t.value)`
        // emits, so the name changes nothing and there is no swap to
        // describe. Reporting one would be a false explanation of a
        // pre-existing arity gap — the exact failure mode this guard was
        // rewritten to stop producing.
        //
        // The branch IS reachable, and two earlier attempts to say why
        // both got it wrong. The first claimed call sites check arity
        // first, so it is dead. The second claimed the extern path had
        // since been fixed and only the component path still arrives
        // mis-counted, witnessed by `axil_write(t.value)`.
        //
        // The reachability argument is about ORDER, not about which
        // callers check arity at all. Every caller that checks arity
        // does so AFTER calling this: `lower_extern_fn_call` rejects
        // misplaced names at helpers.rs and counts arguments a couple
        // of dozen lines later; the component path calls
        // `lower_component_call_args` before `check_component_call_args`.
        // So a mis-counted call reaches here from both, and
        // `ref_add(b = 2, a = 1, 3)` is the witness — it takes the
        // `continue` above, then gets "extern fn `ref_add` takes 2
        // argument(s), call passes 3" from the later check.
        //
        // `axil_write(t.value)` is not a witness for anything here: it
        // is POSITIONAL, so the loop's `let CallArg::Named { .. } = a
        // else { continue }` skips it before any count is compared. It
        // also no longer lowers — the component-method arity check
        // added earlier in this same sweep rejects it — which made the
        // second attempt false on the day it was written.
        //
        // ("two callers" was inherited from the claim being corrected
        // and is also wrong: this function has fourteen call sites.)
        //
        // Measured before accepting that: the two backends emit the same
        // arguments in the same order for those calls
        // (`ref_add(2, 1, 3)` under both), and both outputs are
        // uncompilable against the emitted signature, so the C++
        // compiler catches it and nothing runs silently wrong. The
        // trade is a diagnostic for a pre-existing SHARED arity gap, not
        // a new v1/TB-IR divergence.
        if args.len() != declared.len() {
            continue;
        }
        return Err(not_implemented(
            &format!("a misplaced named argument in {construct}"),
            format!(
                "`{}` is parameter {} here but was written in position {}; argument names \
                 are dropped and the values bound strictly by position, so this silently \
                 swaps them",
                name.name,
                declared.iter().position(|d| *d == name.name).unwrap() + 1,
                i + 1,
            ),
            V1Status::SilentlyMisLowers,
        ));
    }
    match unknown {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

/// True when a hooked `on` handler has the shape v1's method-hook
/// resolver accepts: a bare `<obj>.<method>` dotted path, the default
/// phase, and no periodic trigger.
///
/// v1 routes EVERY hooked `on` through that resolver and refuses
/// anything else outright — "obj.method must resolve to a `hookable` on
/// a known component type", or "`on <obj>.<method> phase post_eval` is
/// not supported". The distinction is retained as measured legacy behavior
/// in `V1Status`; neither side presents the retired backend as a fallback.
///
/// Deliberately structural, and it does its OWN walk rather than
/// delegating to `components::dotted_path`. Two predicates were tried
/// first and both leaked into the `--codegen v1` branch for programs v1
/// refuses:
///
///   * `dotted_path` alone — it returns `Some` for a bare identifier
///     (`on ok pre`) and unwraps `Paren` (`on (s.send) pre`).
///   * a top-level `ExprKind::Field` guard PLUS `dotted_path` — the
///     guard fixes the outermost node and `dotted_path` still unwraps
///     `Paren` one segment inward, so `on (s).send pre` and
///     `on (e.inner).note pre` leaked too.
///
/// v1 pattern-matches `Field`/`Ident` at every level with no `Paren`
/// arm, so the walk below has none either. `dotted_path` exists to parse
/// `connect` endpoints, where a parenthesised path is fine — borrowing
/// it here was borrowing a different question's answer.
///
/// Note there is no `!h.periodic` clause: a period makes the trigger an
/// integer rather than a path, so the walk already rejects it, and v1's
/// hook branch does not consult `h.periodic` either. Adding the clause
/// made `on s.send cycles pre` disagree with v1 (and with the test-scope
/// arm, which lowers it).
pub(crate) fn is_v1_method_hook_shape(h: &crate::ast::OnHandler) -> bool {
    if h.phase == OnPhase::PostEval {
        return false;
    }
    let Some(p) = strict_method_hook_path(&h.event) else {
        return false;
    };
    // The impl-for desugarer rewrites a bare testbench field to
    // `_tb.<field>`, so a length test alone counts the synthetic root as
    // a real segment and lets `on w pre` — one identifier, no method —
    // through as if it were `<obj>.<method>`. v1 refuses that. Mirror
    // The resolvers' two accepted direct forms exactly:
    // `<field>.<method>` and `_tb.<field>.<method>`.
    let min = if p.first().map(String::as_str) == Some("_tb") {
        3
    } else {
        2
    };
    p.len() >= min
}

/// `<ident>(.<ident>)*` with no parens, indexing or calls anywhere.
pub(crate) fn strict_method_hook_path(event: &crate::ast::Expr) -> Option<Vec<String>> {
    match &*event.kind {
        ExprKind::Ident(id) => Some(vec![id.name.clone()]),
        ExprKind::Field { target, name } => {
            let mut path = strict_method_hook_path(target)?;
            path.push(name.name.clone());
            Some(path)
        }
        _ => None,
    }
}

/// Scope-aware reader-collection for check-phase / closure-hook
/// host-state promotion (issues #452 and #458). Collects the test-scope
/// `let` names (those in `test_let_names`) that have at least one bare read
/// in this block which is NOT lexically shadowed by an inner same-named
/// `let`.
///
/// `in_scope` carries the names declared in enclosing scopes (and, for a
/// nested block, the enclosing block's earlier decls); a fresh copy is
/// extended as we walk this block's statements in order, so a `let` takes
/// effect only for reads that follow it (point-of-declaration), e.g. the
/// RHS of `let acc = acc + 1` still reads the outer `acc`.
///
/// Statement coverage mirrors the AST read positions (the same set a flat
/// ident-collector would visit), but each read is checked against the live
/// scope rather than flattening every read and every decl into two
/// order-free sets — the old approach conflated a top-level outer read with
/// an unrelated nested shadow.
fn collect_promotable_check_reads(
    b: &Block,
    test_let_names: &HashSet<String>,
    in_scope: &HashSet<String>,
    out: &mut HashSet<String>,
) {
    let mut scope = in_scope.clone();
    for s in &b.stmts {
        collect_promotable_check_reads_in_stmt(s, test_let_names, &mut scope, out);
    }
}

/// Mark every test-scope `let` read in `e` that is not currently in scope.
/// Within a single expression there are no binding forms, so all idents are
/// reads evaluated in the same `scope`.
fn note_promotable_reads_in_expr(
    e: &crate::ast::Expr,
    test_let_names: &HashSet<String>,
    scope: &HashSet<String>,
    out: &mut HashSet<String>,
) {
    let mut idents = HashSet::new();
    collect_idents_in_expr(e, &mut idents);
    for name in idents {
        if test_let_names.contains(&name) && !scope.contains(&name) {
            out.insert(name);
        }
    }
}

fn collect_promotable_check_reads_in_stmt(
    s: &AstStmt,
    test_let_names: &HashSet<String>,
    scope: &mut HashSet<String>,
    out: &mut HashSet<String>,
) {
    use crate::ast::CallArg;
    match &s.kind {
        StmtKind::Let(l) => {
            // The initializer is evaluated before the new binding takes
            // effect, so its reads still see the enclosing `scope`.
            if let Some(v) = &l.value {
                note_promotable_reads_in_expr(v, test_let_names, scope, out);
            }
            scope.insert(l.name.name.clone());
        }
        StmtKind::Assign { target, value } | StmtKind::Send { target, value } => {
            note_promotable_reads_in_expr(target, test_let_names, scope, out);
            note_promotable_reads_in_expr(value, test_let_names, scope, out);
        }
        StmtKind::Expr(e) => note_promotable_reads_in_expr(e, test_let_names, scope, out),
        StmtKind::For(f) => {
            note_promotable_reads_in_expr(&f.iter, test_let_names, scope, out);
            let mut body_scope = scope.clone();
            body_scope.insert(f.var.name.clone());
            collect_promotable_check_reads(&f.body, test_let_names, &body_scope, out);
        }
        StmtKind::Repeat(r) => {
            note_promotable_reads_in_expr(&r.count, test_let_names, scope, out);
            collect_promotable_check_reads(&r.body, test_let_names, scope, out);
        }
        StmtKind::Loop(b) => collect_promotable_check_reads(b, test_let_names, scope, out),
        StmtKind::While { cond, body, .. } => {
            note_promotable_reads_in_expr(cond, test_let_names, scope, out);
            collect_promotable_check_reads(body, test_let_names, scope, out);
        }
        StmtKind::If(ifs) => {
            note_promotable_reads_in_expr(&ifs.cond, test_let_names, scope, out);
            collect_promotable_check_reads(&ifs.then_block, test_let_names, scope, out);
            for (c, b) in &ifs.elsifs {
                note_promotable_reads_in_expr(c, test_let_names, scope, out);
                collect_promotable_check_reads(b, test_let_names, scope, out);
            }
            if let Some(b) = &ifs.else_block {
                collect_promotable_check_reads(b, test_let_names, scope, out);
            }
        }
        StmtKind::On(h) => {
            note_promotable_reads_in_expr(&h.event, test_let_names, scope, out);
            collect_promotable_check_reads(&h.body, test_let_names, scope, out);
        }
        StmtKind::Assert(v) | StmtKind::Assume(v) | StmtKind::Cover(v) => {
            if let Some(e) = &v.expr {
                note_promotable_reads_in_expr(e, test_let_names, scope, out);
            }
            if let Some(e) = &v.else_fail {
                note_promotable_reads_in_expr(e, test_let_names, scope, out);
            }
        }
        StmtKind::Log { args, .. } | StmtKind::LogF { args, .. } => {
            for a in args {
                match a {
                    CallArg::Expr(e) | CallArg::Named { value: e, .. } => {
                        note_promotable_reads_in_expr(e, test_let_names, scope, out)
                    }
                }
            }
        }
        StmtKind::Return(opt) => {
            if let Some(e) = opt {
                note_promotable_reads_in_expr(e, test_let_names, scope, out);
            }
        }
        StmtKind::Yield(e) | StmtKind::Release(e) => {
            note_promotable_reads_in_expr(e, test_let_names, scope, out)
        }
        StmtKind::Wait { duration, .. } => {
            note_promotable_reads_in_expr(duration, test_let_names, scope, out)
        }
        StmtKind::WaitUntil { conditions, .. } => {
            for c in conditions {
                note_promotable_reads_in_expr(c, test_let_names, scope, out);
            }
        }
        // Any statement shape not handled above is not a promotion read
        // site in this subset (fork/parallel/schedule/select/randomize/
        // emit). A future shape that becomes one must be added here.
        _ => {}
    }
}

fn collect_idents_in_expr(e: &crate::ast::Expr, out: &mut HashSet<String>) {
    use crate::ast::CallArg;
    match &*e.kind {
        ExprKind::Ident(id) => {
            out.insert(id.name.clone());
        }
        ExprKind::Field { target, .. } => collect_idents_in_expr(target, out),
        ExprKind::Index { target, index } => {
            collect_idents_in_expr(target, out);
            collect_idents_in_expr(index, out);
        }
        ExprKind::BitSlice { target, hi, lo } => {
            collect_idents_in_expr(target, out);
            collect_idents_in_expr(hi, out);
            collect_idents_in_expr(lo, out);
        }
        ExprKind::Binary { lhs, rhs, .. } => {
            collect_idents_in_expr(lhs, out);
            collect_idents_in_expr(rhs, out);
        }
        ExprKind::Unary { expr, .. } | ExprKind::Cast { expr, .. } => {
            collect_idents_in_expr(expr, out)
        }
        ExprKind::Paren(inner) => collect_idents_in_expr(inner, out),
        ExprKind::Ternary {
            cond,
            then_branch,
            else_branch,
        } => {
            collect_idents_in_expr(cond, out);
            collect_idents_in_expr(then_branch, out);
            collect_idents_in_expr(else_branch, out);
        }
        ExprKind::Call { callee, args } => {
            collect_idents_in_expr(callee, out);
            for a in args {
                match a {
                    CallArg::Expr(x) | CallArg::Named { value: x, .. } => {
                        collect_idents_in_expr(x, out)
                    }
                }
            }
        }
        ExprKind::Send { target, value } => {
            collect_idents_in_expr(target, out);
            collect_idents_in_expr(value, out);
        }
        ExprKind::ForkCall { call } => collect_idents_in_expr(call, out),
        // Literals / time / other leaf or out-of-subset forms carry no
        // capturable run-scope ident in a closure-hook body.
        _ => {}
    }
}

/// Scalar IR type of a testbench member field (`expected : uint<32>`),
/// or `None` when the type is outside the scalar subset. Mirrors v1's
/// `component_field_c_type` → `txn_field_c_type` C-type choice, up to
/// `MAX_WIDTH_METHOD_BITS`. Signed widths are NOT capped here — the
/// declared-FIELD rule that does that is `scalar_field_ir_type`.
pub(super) fn tb_scalar_field_ir_type(t: &TypeExpr) -> Option<IrType> {
    let TypeExpr::Builtin { name, args, .. } = t else {
        return None;
    };
    let width = match args.first() {
        Some(crate::ast::TypeArg::Expr(e)) => match &*e.kind {
            ExprKind::Int(s) => Some(s.replace('_', "").parse::<u32>().ok()?),
            _ => return None,
        },
        Some(_) => return None,
        None => None,
    };
    if width == Some(0) {
        return None;
    }
    let ty = match name {
        BuiltinTy::UInt | BuiltinTy::UIntCap | BuiltinTy::Bits => IrType::UInt(width),
        BuiltinTy::SInt | BuiltinTy::SIntCap => IrType::SInt(width),
        BuiltinTy::Bool | BuiltinTy::BoolLower | BuiltinTy::Bit => IrType::Bool,
        _ => return None,
    };
    // The width policy is `components::field_scalar_width_ok`, shared
    // with the other field-type decoder. The two may differ about which
    // SPELLINGS they admit; they must not differ about width.
    components::field_scalar_width_ok(&ty).then_some(ty)
}

/// Infer the scalar storage type needed before a promoted test-scope let's
/// runtime initializer is lowered. This deliberately covers only expression
/// forms whose result type is determined by declarations or operators; an
/// unresolved/aggregate form remains `None` and keeps the actionable
/// unsupported diagnostic instead of guessing a `_tb` ABI.
fn infer_promoted_scalar_type(
    expr: &crate::ast::Expr,
    prior_lets: &HashMap<String, IrType>,
    helpers: &helpers::HelperRegistry<'_>,
    extern_fns: &ExternFnTable,
    record_ids: &HashMap<String, RecordId>,
) -> Option<IrType> {
    use crate::ast::{BinaryOp, UnaryOp};

    // A DUT port has no source-level width metadata in this lowering pass,
    // but it does have the established widthless host-scalar ABI. Recognize
    // the port leaf here so a composed expression (`dut.count + 1`, a
    // comparison, a shift, or a ternary arm) can be typed by the same
    // operator rules as declared locals. The ordinary expression lowering
    // still performs the actual `DutRead` hoist at the declaration's source
    // position; this is type inference only.
    if is_direct_dut_port_initializer(expr) {
        return Some(IrType::UInt(None));
    }

    let inferred = match &*expr.kind {
        ExprKind::Bool(_) => Some(IrType::Bool),
        // General value lowering deliberately erases literal widths to the
        // host-scalar `Unknown` type. The caller filters a bare unsized
        // literal back into the historical promoted-field fallback, while
        // the normalization below preserves sized-literal signed provenance.
        ExprKind::Int(_) => Some(IrType::Unknown),
        ExprKind::Ident(id) => prior_lets.get(&id.name).cloned(),
        ExprKind::Paren(inner) => {
            infer_promoted_scalar_type(inner, prior_lets, helpers, extern_fns, record_ids)
        }
        ExprKind::Cast { ty, .. } => tb_scalar_field_ir_type(ty),
        ExprKind::Unary { op, expr } => match op {
            UnaryOp::Not | UnaryOp::NotKw => Some(IrType::Bool),
            UnaryOp::BitNot if exprs::ast_expr_contains_sized_literal(expr) => {
                Some(IrType::SInt(None))
            }
            UnaryOp::Neg | UnaryOp::BitNot => {
                infer_promoted_scalar_type(expr, prior_lets, helpers, extern_fns, record_ids)
            }
        },
        ExprKind::Binary { op, lhs, rhs } => match op {
            BinaryOp::Eq
            | BinaryOp::Ne
            | BinaryOp::Lt
            | BinaryOp::Le
            | BinaryOp::Gt
            | BinaryOp::Ge
            | BinaryOp::AndAnd
            | BinaryOp::OrOr
            | BinaryOp::AndKw
            | BinaryOp::OrKw => Some(IrType::Bool),
            BinaryOp::Shl | BinaryOp::Shr => {
                infer_promoted_scalar_type(lhs, prior_lets, helpers, extern_fns, record_ids)
            }
            BinaryOp::Add
            | BinaryOp::AddWrap
            | BinaryOp::Sub
            | BinaryOp::SubWrap
            | BinaryOp::Mul
            | BinaryOp::MulWrap
            | BinaryOp::Div
            | BinaryOp::Mod
            | BinaryOp::BitAnd
            | BinaryOp::BitOr
            | BinaryOp::BitXor => {
                let lhs_ty =
                    infer_promoted_scalar_type(lhs, prior_lets, helpers, extern_fns, record_ids);
                let rhs_ty =
                    infer_promoted_scalar_type(rhs, prior_lets, helpers, extern_fns, record_ids);
                let common = match (lhs_ty.clone(), rhs_ty.clone()) {
                    (Some(l), Some(r)) => exprs::common_expr_type(Some(l), Some(r)),
                    _ => None,
                };
                // Owner decision D2: `+ - *` carry their ARCH result width
                // (`middle + 1` on a `uint<32>` is `uint<33>`), within the
                // carrier tier the operands are computed in.
                let width_of = |e: &crate::ast::Expr, ty: &Option<IrType>| match ty {
                    Some(IrType::UInt(Some(w)) | IrType::SInt(Some(w))) => Some(*w),
                    Some(IrType::Unknown) => match &*exprs::unparen_expr(e).kind {
                        ExprKind::Int(text) => {
                            exprs::parse_int_literal(text).map(|v| (64 - v.leading_zeros()).max(1))
                        }
                        _ => None,
                    },
                    _ => None,
                };
                let arch = match (op, width_of(lhs, &lhs_ty), width_of(rhs, &rhs_ty)) {
                    (BinaryOp::Add | BinaryOp::Sub, Some(l), Some(r)) => {
                        Some((l.max(r) + 1, l.max(r)))
                    }
                    (BinaryOp::Mul, Some(l), Some(r)) => Some((l + r, l.max(r))),
                    _ => None,
                };
                let tier = |w: u32| match w {
                    0..=64 => 0,
                    65..=128 => 1,
                    _ => 2,
                };
                match (arch, &common) {
                    (Some((width, operands)), Some(IrType::UInt(Some(_))))
                        if tier(width) == tier(operands) =>
                    {
                        Some(IrType::UInt(Some(width)))
                    }
                    (Some((width, operands)), Some(IrType::SInt(Some(_))))
                        if tier(width) == tier(operands) =>
                    {
                        Some(IrType::SInt(Some(width)))
                    }
                    _ => common,
                }
            }
            _ => None,
        },
        ExprKind::Ternary {
            then_branch,
            else_branch,
            ..
        } => {
            let then_ty = infer_promoted_scalar_type(
                then_branch,
                prior_lets,
                helpers,
                extern_fns,
                record_ids,
            );
            let else_ty = infer_promoted_scalar_type(
                else_branch,
                prior_lets,
                helpers,
                extern_fns,
                record_ids,
            );
            match (then_ty, else_ty) {
                (Some(then_ty), Some(else_ty)) => {
                    exprs::common_expr_type(Some(then_ty), Some(else_ty))
                }
                _ => None,
            }
        }
        ExprKind::Call { callee, args } => {
            // A width method names its result width.
            if let ExprKind::Field { target, name } = &*callee.kind {
                let width = match args.first() {
                    Some(crate::ast::CallArg::Expr(e)) => exprs::const_eval_width(e),
                    _ => None,
                };
                let source =
                    infer_promoted_scalar_type(target, prior_lets, helpers, extern_fns, record_ids);
                return match (name.name.as_str(), width) {
                    ("sext", Some(w)) => Some(IrType::SInt(Some(w))),
                    ("resize", Some(w)) if matches!(source, Some(IrType::SInt(_))) => {
                        Some(IrType::SInt(Some(w)))
                    }
                    ("trunc" | "zext" | "resize", Some(w)) => Some(IrType::UInt(Some(w))),
                    _ => None,
                };
            }
            let ExprKind::Ident(id) = &*callee.kind else {
                return None;
            };
            if let Some(entry) = helpers.get(&id.name) {
                let ty =
                    helpers::ir_type_of_with_records(entry.decl.return_ty.as_ref(), record_ids);
                return matches!(ty, IrType::UInt(_) | IrType::SInt(_) | IrType::Bool)
                    .then_some(ty);
            }
            extern_fns.get(&id.name).and_then(|(_, _, ty)| {
                matches!(ty, IrType::UInt(_) | IrType::SInt(_) | IrType::Bool).then_some(ty.clone())
            })
        }
        _ => None,
    };

    match inferred {
        Some(IrType::Unknown) if exprs::ast_expr_contains_sized_literal(expr) => {
            Some(IrType::SInt(None))
        }
        other => other,
    }
}

/// Whether an initializer is a direct read rooted at the conventional DUT
/// binding (`dut.port`, including indexed/sliced port forms).  This is kept
/// deliberately narrower than arbitrary field access: record/component
/// fields need their declared aggregate type and must not inherit the
/// untyped host-scalar fallback used for DUT ports.
fn is_direct_dut_port_initializer(expr: &crate::ast::Expr) -> bool {
    let mut expr = exprs::unparen_expr(expr);
    // Require at least one accessor: a bare `dut` handle is not a port read
    // and must not inherit the untyped host-scalar fallback.
    let mut saw_accessor = false;
    loop {
        match &*expr.kind {
            ExprKind::Field { target, .. }
            | ExprKind::Index { target, .. }
            | ExprKind::BitSlice { target, .. } => {
                saw_accessor = true;
                expr = exprs::unparen_expr(target);
            }
            ExprKind::Ident(id) => return saw_accessor && id.name == "dut",
            _ => return false,
        }
    }
}

/// Simple (last-segment) name of a `Named` type expression, if any.
fn type_simple_name(t: Option<&TypeExpr>) -> Option<&str> {
    match t? {
        TypeExpr::Named { name, .. } => name.segments.last().map(|s| s.name.as_str()),
        _ => None,
    }
}

/// Covergroup declarations acquire runtime meaning only through a typed
/// instance reachable from a test: a test-scope `let`, a bound testbench, or a
/// field below one of those roots. Walk that component-type graph before
/// lowering schemas so declarations hidden in unused component types remain
/// inert too.
fn referenced_covergroup_names(file: &SourceFile) -> HashSet<String> {
    fn collect_stmt_types(
        stmt: &AstStmt,
        pending: &mut Vec<String>,
        pending_helpers: &mut Vec<String>,
    ) {
        pending_helpers.extend(helpers::direct_callees_in_stmt(stmt));
        match &stmt.kind {
            StmtKind::Let(binding) => {
                if let Some(name) = type_simple_name(binding.ty.as_ref()) {
                    pending.push(name.to_string());
                }
            }
            StmtKind::For(stmt) => collect_block_types(&stmt.body, pending, pending_helpers),
            StmtKind::Repeat(stmt) => collect_block_types(&stmt.body, pending, pending_helpers),
            StmtKind::Loop(body) => collect_block_types(body, pending, pending_helpers),
            StmtKind::While { body, .. } => collect_block_types(body, pending, pending_helpers),
            StmtKind::If(stmt) => {
                collect_block_types(&stmt.then_block, pending, pending_helpers);
                for (_, body) in &stmt.elsifs {
                    collect_block_types(body, pending, pending_helpers);
                }
                if let Some(body) = &stmt.else_block {
                    collect_block_types(body, pending, pending_helpers);
                }
            }
            StmtKind::Fork(stmt) => {
                for body in &stmt.branches {
                    collect_block_types(body, pending, pending_helpers);
                }
            }
            StmtKind::Parallel(blocks) | StmtKind::Schedule(blocks) => {
                for body in blocks {
                    collect_block_types(body, pending, pending_helpers);
                }
            }
            StmtKind::Select(arms) => {
                for arm in arms {
                    collect_block_types(&arm.action, pending, pending_helpers);
                }
            }
            StmtKind::On(handler) => collect_block_types(&handler.body, pending, pending_helpers),
            StmtKind::After { body, .. } => collect_block_types(body, pending, pending_helpers),
            _ => {}
        }
    }

    fn collect_block_types(
        block: &Block,
        pending: &mut Vec<String>,
        pending_helpers: &mut Vec<String>,
    ) {
        for stmt in &block.stmts {
            collect_stmt_types(stmt, pending, pending_helpers);
        }
    }

    let declared: HashSet<&str> = file
        .items
        .iter()
        .filter_map(|item| match item {
            Item::Covergroup(group) => Some(group.name.name.as_str()),
            _ => None,
        })
        .collect();
    let mut referenced = HashSet::new();
    let mut pending_types: Vec<String> = Vec::new();
    let mut pending_helpers: Vec<String> = Vec::new();

    for item in &file.items {
        let Item::Test(test) = item else { continue };
        if let Some(testbench) = &test.for_testbench {
            pending_types.push(testbench.name.clone());
        }
        for item in &test.items {
            match item {
                TestItem::Let(binding) => {
                    if let Some(name) = type_simple_name(binding.ty.as_ref()) {
                        pending_types.push(name.to_string());
                    }
                    if let Some(value) = &binding.value {
                        pending_helpers.extend(helpers::direct_callees_in_expr(value));
                    }
                }
                TestItem::Scope(scope) => {
                    for block in [
                        scope.setup.as_ref(),
                        scope.run.as_ref(),
                        scope.check.as_ref(),
                        scope.teardown.as_ref(),
                    ]
                    .into_iter()
                    .flatten()
                    {
                        collect_block_types(block, &mut pending_types, &mut pending_helpers);
                    }
                }
                TestItem::Stmt(stmt) => {
                    collect_stmt_types(stmt, &mut pending_types, &mut pending_helpers)
                }
                TestItem::Phase(_, body) => {
                    collect_block_types(body, &mut pending_types, &mut pending_helpers)
                }
                TestItem::Apply(_) | TestItem::Use(_) | TestItem::Clock(_) => {}
            }
        }
    }

    let mut visited_types = HashSet::new();
    let mut visited_helpers = HashSet::new();
    while !pending_types.is_empty() || !pending_helpers.is_empty() {
        if let Some(helper) = pending_helpers.pop() {
            if visited_helpers.insert(helper.clone()) {
                if let Some(decl) = file.items.iter().find_map(|item| match item {
                    Item::Function(decl) if decl.name.name == helper => Some(decl),
                    _ => None,
                }) {
                    collect_block_types(
                        &decl.body,
                        &mut pending_types,
                        &mut pending_helpers,
                    );
                }
            }
            continue;
        }
        let Some(name) = pending_types.pop() else { continue };
        if !visited_types.insert(name.clone()) {
            continue;
        }
        if declared.contains(name.as_str()) {
            referenced.insert(name.clone());
            continue;
        }

        let mut visit_items = |items: &[ComponentItem]| {
            for item in items {
                match item {
                    ComponentItem::Field(field) => {
                        if let Some(field_type) = type_simple_name(Some(&field.ty)) {
                            pending_types.push(field_type.to_string());
                        }
                    }
                    ComponentItem::OnHandler(handler) => {
                        collect_block_types(
                            &handler.body,
                            &mut pending_types,
                            &mut pending_helpers,
                        )
                    }
                    ComponentItem::TargetTlmThread(thread) => {
                        collect_block_types(
                            &thread.body,
                            &mut pending_types,
                            &mut pending_helpers,
                        )
                    }
                    ComponentItem::Hookable(method) => {
                        collect_block_types(
                            &method.body,
                            &mut pending_types,
                            &mut pending_helpers,
                        )
                    }
                    ComponentItem::Lifecycle(_, body) => {
                        collect_block_types(body, &mut pending_types, &mut pending_helpers)
                    }
                    ComponentItem::Watchdog(watchdog) => {
                        collect_block_types(
                            &watchdog.body,
                            &mut pending_types,
                            &mut pending_helpers,
                        )
                    }
                    ComponentItem::Connect(_) | ComponentItem::Apply(_) => {}
                }
            }
        };
        for item in &file.items {
            match item {
                Item::Agent(component)
                | Item::Env(component)
                | Item::Scoreboard(component)
                | Item::Sequencer(component)
                    if component.name.name == name =>
                {
                    visit_items(&component.items)
                }
                Item::Transactor(transactor) if transactor.name.name == name => {
                    visit_items(&transactor.items);
                    if let Some(items) = &transactor.when_active {
                        visit_items(items);
                    }
                }
                _ => {}
            }
        }
    }
    referenced
}

fn component_mode_from_type(t: Option<&TypeExpr>) -> Option<ir::ComponentInstanceMode> {
    match t? {
        TypeExpr::Named {
            mode: Some(TransactorMode::Active),
            ..
        } => Some(ir::ComponentInstanceMode::Active),
        TypeExpr::Named {
            mode: Some(TransactorMode::Passive),
            ..
        } => Some(ir::ComponentInstanceMode::Passive),
        _ => None,
    }
}

fn is_tb_dut_wire(s: &AstStmt) -> bool {
    let StmtKind::Assign { target, value } = &s.kind else {
        return false;
    };
    let ExprKind::Field { target: ft, name } = &*target.kind else {
        return false;
    };
    let (ExprKind::Ident(root), ExprKind::Ident(v)) = (&*ft.kind, &*value.kind) else {
        return false;
    };
    root.name == "_tb" && name.name == "dut" && v.name == "dut"
}

pub(crate) fn time_literal_to_ps(s: &str) -> Result<i64, String> {
    let digits: String = s
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '_')
        .collect();
    let unit: String = s.chars().skip(digits.len()).collect();
    let factor: i64 = match unit.as_str() {
        "ps" => 1,
        "ns" => 1_000,
        "us" => 1_000_000,
        "ms" => 1_000_000_000,
        "s" => 1_000_000_000_000,
        other => {
            return Err(format!(
                "unsupported time unit `{other}` in `{s}` (expected ps/ns/us/ms/s)"
            ));
        }
    };
    // i64 picoseconds caps each unit at i64::MAX / factor (e.g. 9_223_372 s).
    let overflow = || {
        format!(
            "time literal `{s}` overflows the picosecond range (max {}{unit})",
            i64::MAX / factor
        )
    };
    let n: i64 = digits.replace('_', "").parse().map_err(|e| {
        if matches!(
            std::num::ParseIntError::kind(&e),
            std::num::IntErrorKind::PosOverflow
        ) {
            overflow()
        } else {
            format!("bad number in time literal `{s}`")
        }
    })?;
    n.checked_mul(factor).ok_or_else(overflow)
}

// ── Function builder ─────────────────────────────────────────────────

/// Per-test lowering context shared by all of the test's functions.
/// extern-fn name -> (declared parameter NAMES, declared parameter
/// TYPES, and declared return TYPE. Named so the tuple can be threaded
/// without tripping clippy's complex-type lint.
pub(crate) type ExternFnTable = HashMap<String, (Vec<String>, Vec<IrType>, IrType)>;

#[derive(Clone)]
pub(crate) struct LowerCtx {
    pub source_id: SourceId,
    pub(crate) diagnostics: LowerDiagnosticRecorder,
    /// Defer scalar conversions to mandatory fail-closed SV preparation.
    pub(crate) sv_semantics: bool,
    /// Test-scope DUT field name (`"dut"`).
    pub dut_field: String,
    /// `Some("_tb")` for impl-form tests (testbench-bound).
    pub tb_field: Option<String>,
    /// Covergroup-typed testbench fields (`cov` → covgroup id).
    pub cov_fields: HashMap<String, ir::CovgroupId>,
    /// Snapshot of the program's covgroup schemas, for point/bin
    /// validation at `cov.<point>.<bin>` lowering sites.
    pub covgroups: Vec<CovgroupSchema>,
    /// Declared clock names in declaration order (index == the
    /// `TestSchema::clocks` / runtime scheduler index). Consulted by
    /// `wait N cycles on <clock>` lowering; empty for clockless tests
    /// and for the file-level pure-helper context (a pure helper can
    /// never contain a wait — waits make a helper impure, so it is
    /// CFG-inlined under the calling test's context instead).
    pub clock_names: Vec<String>,
    /// Method bodies are lowered before binding to a concrete test clock
    /// list, but TBIR emits them as lambdas inside the scheduled test body
    /// where `now_ps` and `eval_clocks_until` are available.
    pub allow_scheduler_time_waits: bool,
    /// Transaction record names → ids, for `let t : TxnType`
    /// resolution (the IR mirror of v1's `transactions` set seeding
    /// let-type resolution).
    pub record_ids: HashMap<String, RecordId>,
    /// Snapshot of the program's record schemas, for field validation
    /// at `t.<field>` lowering sites.
    pub records: Vec<RecordSchema>,
    /// Test-scope bus bindings: binding name → bus declaration (with
    /// any unsupported features already rejected at the bind site).
    /// Empty for the file-level pure-helper context, so a pure helper
    /// can never resolve a bus access — which structurally keeps
    /// `TransactorMethod` call edges out of pure-helper bodies (design
    /// seam rule).
    pub bus_bindings: HashMap<String, crate::ast::BusDecl>,
    /// Semantic origin assigned to ports lowered through each bus name.
    /// Test bodies carry concrete binding ids; reusable bound callable
    /// bodies carry `BoundBus` until a renderer supplies their adapter.
    pub bus_origins: HashMap<String, crate::ir::PortOrigin>,
    /// Transactor-typed testbench fields (`xact` → transactor id), for
    /// `xact.method(...)` call resolution and the `xact.dut = dut`
    /// bind. Disjoint from `bus_bindings` (collision rejected at
    /// testbench-schema construction). Empty for synthetic testbenches,
    /// helper contexts, and transactor method bodies.
    pub transactor_fields: HashMap<String, ir::TransactorId>,
    /// Bound-to target responder instances (`target` → transactor id).
    /// These live outside `transactor_fields` but expose the same built-in
    /// heartbeat predicates through their already-materialized state object.
    pub target_transactor_fields: HashMap<String, ir::TransactorId>,
    /// The subset of `transactor_fields` declared `passive`. A call to an
    /// active-only method (`when active`) on a passive instance is
    /// rejected at the call site (a passive instance has no such method),
    /// mirroring v1's "`<m>` is declared inside `when active`" diagnostic.
    pub passive_transactor_fields: HashSet<String>,
    /// Snapshot of the program's transactor schemas, for method
    /// validation at call sites.
    pub transactors: Vec<TransactorSchema>,
    /// Direct transactor instance fields whose heartbeat predicates were
    /// actually lowered in this test. All out-of-line bodies share this
    /// set through `Rc`, so a predicate in run/check, a closure hook, or a
    /// testbench service requests the same per-instance stamp storage.
    /// Back-patched into `TestbenchSchema::unbound_state_actors` after all
    /// bodies have lowered; keeping it demand-driven avoids adding unused
    /// state structs to every stateless transactor fixture.
    pub heartbeat_transactor_fields: Rc<RefCell<HashSet<String>>>,
    /// Collision-proof C++ state-object name for a direct transactor field.
    /// The mapping is carried into `Expr::TransactorIdle`; target responders
    /// retain their existing per-instance object name.
    pub heartbeat_transactor_storage: HashMap<String, String>,
    /// Scoreboard-typed testbench fields (`sb` → scoreboard id), for
    /// `sb.<field>` / `sb.<queue>.push(...)` resolution. Empty for
    /// synthetic testbenches (no `_tb` to hold the instance), helper
    /// contexts, and transactor method bodies.
    pub scoreboard_fields: HashMap<String, ScoreboardId>,
    /// Snapshot of the program's scoreboard schemas, for field
    /// validation at op/query sites.
    pub scoreboards: Vec<ScoreboardSchema>,
    /// File-scope named integer constants: `const` declarations plus
    /// enum variant names (variant index, first definition wins —
    /// v1's `enum_variants` rule). Substituted as literals at use
    /// sites; locals shadow (lookup order: local, then const — same
    /// effective shadowing as v1's C++ scoping).
    pub consts: HashMap<String, ConstVal>,
    /// File-scope `property NAME ... end property` declarations, name →
    /// body expression (v1's `properties` table). A bare-identifier
    /// `assert`/`assume`/`cover` operand that hits this map is a
    /// CONCURRENT check over the named property's body; anything else is
    /// the immediate point-in-time form. Same table in every lowering
    /// context — a property declaration is file-scope and a check can
    /// appear in a run body, a helper, or a method body alike.
    pub properties: HashMap<String, crate::ast::Expr>,
    /// The testbench this lowering context belongs to, when there is one.
    /// Out-of-line function bodies discovered mid-statement (a
    /// statement-position `on` handler) need it to tag themselves with
    /// the same owner as the enclosing function — emission filters hook
    /// bodies by owner. `None` for file-level helper / tseq / transactor
    /// method contexts, which have no testbench.
    pub owner: Option<TestbenchId>,
    /// Enum-variant names declared by more than one `enum`, mapped to the
    /// owning enum names for the diagnostic. `consts` folds variants into
    /// one flat name-keyed table, so an ambiguous name would silently
    /// resolve to whichever enum was declared first (harc#666). A VALUE use
    /// of one is rejected; constraint position resolves through its own
    /// path and keeps the documented first-wins behaviour.
    pub ambiguous_variants: HashMap<String, String>,
    /// Scalar testbench fields (`TestbenchSchema::scalar_fields`), for
    /// `_tb.<field>` access lowering, with each field's declared IR
    /// type. The type is what tells a binary-operator guard whether an
    /// operand is held as `harc_rt::HarcWide<N>`; a name-only set
    /// could not answer that, and the operand shapes are exactly the
    /// ones a wide declared field made reachable.
    /// Every `enum` NAME in the file, for the payload rule that keys on
    /// enum-ness (see `lower_event_payload`).
    pub enum_names: HashSet<String>,
    pub tb_scalar_fields: HashMap<String, IrType>,
    /// Testbench-owned typed queue fields (`TestbenchSchema::queue_fields`),
    /// for `_tb.<field>.push/pop/size/empty` lowering.
    pub tb_queue_fields: HashMap<String, crate::ir::QueueElem>,
    /// Transaction/struct-typed testbench field names and record ids.
    /// Each owning function declares a synthetic record local with the
    /// same name so existing record-field lowering and verification apply;
    /// the backend skips that local declaration/init and binds the name
    /// to one shared test-scope C++ object instead.
    pub tb_record_fields: Vec<(String, RecordId)>,
    /// Per-register `on regs.REG` write callbacks, keyed by regblock
    /// binding name → `(register, callback-FunctionId)`. Consulted by
    /// `try_lower_record_write`: when a `record_write` targets a binding
    /// in this map it lowers to `Stmt::RecordWriteCb` (mirror update +
    /// recursion-depth guard + callback dispatch) instead of a plain
    /// `RecordFieldWrite`. The callback FunctionIds are reserved before
    /// the run/check/callback bodies are lowered so the firing sites can
    /// reference them; the bodies are lowered (and the schema patched)
    /// afterward at the matching reserved ids.
    pub regblock_callbacks: HashMap<String, Vec<(String, FunctionId)>>,
    /// Testbench helper methods (`function`/`hookable` declared inside the
    /// bound testbench) and their canonical callable identities.
    pub tb_methods: HashMap<String, HookableMethod>,
    /// Canonical callable identity for each reusable testbench method.
    /// Present together with `tb_methods` in testbench-bound contexts.
    pub tb_method_functions: HashMap<String, FunctionId>,
    /// Test-scope let names (hoisted into the run function). Used for
    /// a precise rejection when the check phase references one — run
    /// and check are separate IR functions, so v1's shared-capture
    /// scoping is not representable.
    pub test_scope_lets: HashSet<String>,
    /// Every `regblock` and `addrmap` declaration name in the file. A `let`
    /// whose type names one of these is an instance and requires
    /// `= bind <helper>`; without a binding, register accesses cannot reach a
    /// bus. The set is populated in every context because helper and `tseq`
    /// bodies can declare the same instances.
    pub regblock_instance_types: HashSet<String>,
    /// Register-block bindings (`let regs : R = bind <helper>`) →
    /// per-binding access context (mirror record, helper field,
    /// registers). Empty for helper/method/synthetic contexts.
    pub regblock_bindings: HashMap<String, regblock::RegblockBindingCtx>,
    /// Regblock binding names in declaration order. The Run function
    /// declares + `RecordInit`s each mirror local at entry, in this
    /// order — v1 declares the `<Name>_Mirror` struct once at the
    /// hoisted-let site. The mirror is run-scoped (a check-phase access
    /// is a precise rejection, like a test-scope let).
    pub regblock_init_order: Vec<String>,
    /// Addrmap bindings (`let chip : A = bind <helper>`) → per-binding
    /// access context (per-instance mirror locals + shifted register
    /// tables + alias sharing). Empty for helper/method/synthetic
    /// contexts.
    pub addrmap_bindings: HashMap<String, addrmap::AddrmapBindingCtx>,
    /// Distinct addrmap mirror locals to declare + `RecordInit` at the
    /// head of the Run function, in declaration order: `(mangled local
    /// name, mirror record id)`. Aliased instances are absent (they
    /// share their target's local).
    pub addrmap_init_order: Vec<(String, RecordId)>,
    /// Transactor instances declared as test-scope lets (`let h :
    /// Xactor active`) rather than testbench fields. Accessed by their
    /// BARE name (`h.method(...)`, `h.dut = dut`) — the impl-for
    /// desugaring rewrites testbench-field access to `_tb.<field>` but
    /// leaves test-scope lets unqualified, so resolution must accept
    /// both shapes. A subset of `transactor_fields` keys.
    pub bare_transactor_fields: HashSet<String>,
    /// Bound-to target-transactor instances → their persistent state
    /// fields (name → kind). Populated at test binding for `passive`
    /// instances of `transactor X bound to <Bus>` transactors. Resolves
    /// test-scope reads/writes `target.<field>` to `ir::Expr::
    /// TransactorState` / `ir::Stmt::TransactorStateWrite` (scalar) and
    /// `target.<queue>.size()`/`.empty()`/`.pop()`/`.push()` to the
    /// state-queue ops. Empty everywhere else.
    pub target_state: HashMap<String, HashMap<String, crate::ir::StateFieldKind>>,
    /// Snapshot of the program's component schemas, for path/field/method
    /// resolution at access sites.
    pub components: Vec<ComponentSchema>,
    /// Test-scope composite-component instances (`let env : AnalysisEnv`)
    /// → `ComponentId`. A bare access whose head segment is in this map
    /// resolves through the component path machinery (`env.source.publish`,
    /// `env.sb.count`). Empty in helper/method/transactor contexts.
    pub component_fields: HashMap<String, ir::ComponentId>,
    /// Declared root mode for a component instance. Structural roots use this
    /// only as inherited context for nested transactor fields.
    pub component_modes: HashMap<String, Option<ir::ComponentInstanceMode>>,
    /// Per-record `keep` constraint clauses as AST expressions, by
    /// transaction/struct name. Merged ahead of a `randomize(t)` call-site
    /// `with {...}` body (v1's spec-§4 merge) when building the
    /// `ConstraintSite`. Empty for keep-free transactions and for
    /// contexts that cannot host a `randomize` (pure helpers).
    pub record_keeps: HashMap<String, Vec<crate::ast::Expr>>,
    /// Randomize-target source site → typed constraint-problem id. The handle
    /// (`ConstraintProblemId.0`) the constraint-IR layer assigned to the
    /// site, keyed exactly like v1's `runtime_randomize_problem_ids`.
    /// `None` at a site means no Z3-ready problem (lower/backend error).
    pub randomize_problem_ids: HashMap<SourceSite, u64>,
    /// `tseq` name → element type (`TseqElem::Record`/`TseqElem::Scalar`).
    /// A `let txns = Name(args)` whose callee is in this map lowers to a
    /// `CallTarget::Tseq` whose result types the local as the element's
    /// `RecordSeq`/`Seq` (`TseqElem::seq_type`), and a `for t in txns` over
    /// such a local lowers to a counted loop over `txns`.
    /// tseq name -> (element type, declared parameter NAMES, declared
    /// parameter TYPES).
    ///
    /// The names ride along for the same reason
    /// `TransactorMethodSchema::param_names` carries them: the call site
    /// lowers from this map alone, and without the names it could only
    /// refuse every named argument — including the in-order form v1
    /// emits byte-identically.
    pub tseqs: tseqs::TseqTable,
    /// DUT-internal `probe` declarations on `let dut` (probe name →
    /// metadata). A `dut.<name>` access whose head is the DUT and whose
    /// segment is a probe name lowers to a `PortRef` with
    /// `access = Probe` (read-only) or `Force` (force-capable) instead of
    /// the default `Port`. Per-test contexts carry that test's declarations;
    /// shared component and standalone-transactor methods carry the
    /// suite-wide intersection. See docs/probe-signals.md.
    pub probes: HashMap<String, ProbeMeta>,
    /// Probe names present in only some tests. Shared method contexts reject
    /// these rather than letting them fall through as ordinary DUT ports.
    pub partial_probe_names: HashSet<String>,
    /// `extern function name(...) -> ret` (spec §9) names. A call whose
    /// callee is in this set lowers to `CallTarget::ExternFn` and emits
    /// with the RAW symbol name (resolved at link via `--ref-src`); the
    /// forward declaration is emitted file-scope by
    /// `emit_extern_fn_decls`. Visible in EVERY context (test bodies,
    /// helpers, methods) — an extern fn is callable wherever a pure
    /// helper is. Empty when the program declares no extern fns.
    pub extern_fns: ExternFnTable,
    /// #619 M4a: reusable testbench lifecycle phase → the once-lowered
    /// `FunctionKind::TestbenchLifecycle` function that owns that phase's
    /// body for the bound testbench. Populated ONLY in the test-scope
    /// `ctx` when the `HARC_TBIR_NATIVE_LIFECYCLE` switch is on, after the
    /// shared lifecycle functions are lowered and before the run/check
    /// bodies. A `__harc_tb_lifecycle_<phase>()` marker call in a run/check
    /// body lowers to a `Terminator::TbLifecycleCall` to the mapped
    /// function; the emitter re-inlines it. Empty everywhere else (marker
    /// calls only appear in the shared-lifecycle desugar output).
    pub tb_lifecycle_fns: HashMap<crate::ast::LifecyclePhase, FunctionId>,
}

impl LowerCtx {
    /// Run a declaration lowerer with its originating source ID without
    /// cloning the immutable schema tables carried by this context.
    fn with_source<T>(&mut self, source_id: SourceId, f: impl FnOnce(&Self) -> T) -> T {
        let previous = std::mem::replace(&mut self.source_id, source_id);
        let result = f(self);
        self.source_id = previous;
        result
    }

    /// A dynamic list has no finite DUT-wire representation. Record values
    /// containing one are valid host-side state/randomize values, but cannot
    /// cross a TLM request/response packing boundary (including through a
    /// nested record).
    pub(crate) fn reject_dynamic_list_record_wire(
        &self,
        record: RecordId,
        what: &str,
    ) -> Result<(), LowerError> {
        fn contains_list(records: &[RecordSchema], record: RecordId) -> bool {
            records[record.index()].fields.iter().any(|field| {
                matches!(field.ty, IrType::Seq(_))
                    || matches!(field.ty, IrType::Record(inner) if contains_list(records, inner))
            })
        }
        if !contains_list(&self.records, record) {
            return Ok(());
        }
        Err(not_implemented(
            what,
            "records containing dynamic lists have no finite packed wire layout; v1 also \
             omits their pack/unpack helpers and emits an unresolved `harc_pack_*`, \
             `harc_unpack_*`, or `harc_drive_*` call",
            V1Status::EmitsUncompilable,
        ))
    }

    /// A cloned view for declaration helpers that fold defaults after the
    /// shared lowering context has been constructed.
    pub(crate) fn const_vals(&self) -> HashMap<String, ConstVal> {
        self.consts.clone()
    }
}

/// Fold a compile-time constant as a mathematical integer, keeping its
/// sign: a negative fold is returned negative, a non-negative one as its
/// unsigned value. Used where a negative constant is meaningful (a signed
/// regblock field's reset), unlike [`fold_addr_const`].
pub(crate) fn fold_signed_const(
    e: &crate::ast::Expr,
    consts: &HashMap<String, ConstVal>,
    what: &str,
) -> Result<i128, LowerError> {
    // A (possibly negated, possibly parenthesized) integer literal is
    // read as a mathematical integer directly. The 64-bit fold below
    // cannot represent `-9223372036854775808`: the literal 2^63 folds
    // UNSIGNED (it exceeds i64::MAX), so its negation stays unsigned and
    // came back as +2^63. A sized literal (`4'h3`, `-4'h2`) is a
    // value-bearing literal here exactly as in `fold_addr_const`.
    if let Some(v) = signed_literal_value(e) {
        return Ok(v);
    }
    let v = fold_const(e, consts, "").map_err(|err| match err {
        ConstFoldErr::Unsupported(detail) => not_implemented(
            &format!("a non-constant {what}"),
            detail,
            V1Status::SilentlyMisLowers,
        ),
        ConstFoldErr::Invalid(detail) => LowerError::Invalid(format!("the {what}: {detail}")),
    })?;
    v.exact.to_i128().ok_or_else(|| {
        LowerError::Invalid(format!(
            "the {what} folds to {}, which does not fit 128 bits",
            v.exact
        ))
    })
}

/// A copy of the constant-expression `e` with every sized integer literal
/// that fits 64 bits (`8'h3`) replaced by its plain decimal value. Only the
/// node kinds the constant folder evaluates are descended into.
pub(crate) fn sized_literals_as_values(e: &crate::ast::Expr) -> crate::ast::Expr {
    let kind = match &*e.kind {
        ExprKind::Int(lit) if lit.contains('\'') => match exprs::parse_sized_int_literal(lit) {
            Some(value) => ExprKind::Int(value.to_string()),
            None => ExprKind::Int(lit.clone()),
        },
        ExprKind::Paren(inner) => ExprKind::Paren(sized_literals_as_values(inner)),
        ExprKind::Unary { op, expr } => ExprKind::Unary {
            op: *op,
            expr: sized_literals_as_values(expr),
        },
        ExprKind::Cast { expr, ty } => ExprKind::Cast {
            expr: sized_literals_as_values(expr),
            ty: ty.clone(),
        },
        ExprKind::Binary { op, lhs, rhs } => ExprKind::Binary {
            op: *op,
            lhs: sized_literals_as_values(lhs),
            rhs: sized_literals_as_values(rhs),
        },
        ExprKind::Ternary {
            cond,
            then_branch,
            else_branch,
        } => ExprKind::Ternary {
            cond: sized_literals_as_values(cond),
            then_branch: sized_literals_as_values(then_branch),
            else_branch: sized_literals_as_values(else_branch),
        },
        other => other.clone(),
    };
    crate::ast::Expr::new(kind, e.span)
}

/// `Some(value)` when `e` is an integer literal (plain or sized), under
/// any number of parentheses and unary minus signs.
fn signed_literal_value(e: &crate::ast::Expr) -> Option<i128> {
    match &*e.kind {
        ExprKind::Paren(inner) => signed_literal_value(inner),
        ExprKind::Unary {
            op: crate::ast::UnaryOp::Neg,
            expr,
        } => signed_literal_value(expr).map(|v| -v),
        ExprKind::Int(lit) => exprs::parse_int_literal(lit)
            .or_else(|| exprs::parse_sized_int_literal(lit))
            .map(i128::from),
        _ => None,
    }
}

/// Fold an ADDRESS-like constant expression — an addrmap instance base
/// or window size, a regblock register offset or reset value. These have
/// no declared type to range-check against, only the standing
/// requirement that the value is not negative.
///
/// This is the counterpart to `components::fold_field_default`, and the
/// two differ in exactly the way their call sites do: a field default
/// carries a `TypeExpr` and is checked against it, an address does not
/// and is checked against zero instead.
///
/// A bare sized literal (`32'h18`) is a value-bearing literal here just as it
/// is in a general scalar expression; reuse the shared parser and discard only
/// the declared width because an address slot has no value type. Anything else
/// that will not fold is `SilentlyMisLowers`, because v1 accepts it and yields
/// ZERO. Pointing a user at v1 for `@ dut.count_out` would hand them a register
/// at address 0.
pub(crate) fn fold_addr_const(
    e: &crate::ast::Expr,
    consts: &HashMap<String, ConstVal>,
    what: &str,
) -> Result<u64, LowerError> {
    // Fast path: a plain literal, which is what almost every address is.
    if let crate::ast::ExprKind::Int(lit) = &*e.kind {
        if let Some(bits) = exprs::parse_int_literal(lit) {
            return Ok(bits);
        }
        if let Some(bits) = exprs::parse_sized_int_literal(lit) {
            return Ok(bits);
        }
    }
    // `""` as the self-name: an address has no enclosing `const` to form
    // a cycle with, so no identifier here can be a self-reference — and
    // it also selects the unknown-name message that does NOT blame
    // declaration order, since this table is complete.
    let v = fold_const(e, consts, "").map_err(|err| match err {
        ConstFoldErr::Unsupported(detail) => not_implemented(
            &format!("a non-constant {what}"),
            detail,
            V1Status::SilentlyMisLowers,
        ),
        ConstFoldErr::Invalid(detail) => LowerError::Invalid(format!("the {what}: {detail}")),
    })?;
    // Constants fold exactly, so only a genuinely negative value (or one
    // past 64 bits) is rejected; `@ 0 - 8` is caught here.
    if v.is_negative() {
        return Err(LowerError::Invalid(format!(
            "the {what} folds to {}, and must not be negative.",
            v.exact
        )));
    }
    if !v.exact.fits_u64() {
        return Err(LowerError::Invalid(format!(
            "the {what} folds to {}, which does not fit 64 bits.",
            v.exact
        )));
    }
    Ok(v.bits)
}

/// Lowered metadata for one `probe` / `probe force` declaration on
/// `let dut`. `force` selects `PortAccess::Force` (write-capable via the
/// SV procedural-force stub) vs `PortAccess::Probe` (read-only);
/// `width` is the declared probe type's bit width (for the `PortRef`).
#[derive(Debug, Clone)]
pub(crate) struct ProbeMeta {
    pub id: ProbeId,
    pub force: bool,
    pub ty: IrType,
}

pub(crate) struct LoopFrame {
    pub continue_to: BlockId,
    pub break_to: BlockId,
}

#[derive(Clone, Copy)]
struct SourcedStmt<'a> {
    stmt: &'a AstStmt,
    source_id: SourceId,
}

impl<'a> SourcedStmt<'a> {
    fn new(stmt: &'a AstStmt, source_id: SourceId) -> Self {
        Self { stmt, source_id }
    }
}

/// One in-flight helper inline (innermost last). While a frame is
/// active, name lookup is fenced to scopes opened inside the frame
/// (helpers are free functions — they do not capture caller locals),
/// `break`/`continue` cannot bind to caller loops, and `return e`
/// becomes `Assign(ret_dest, e); Jump(ret_cont)`.
pub(crate) struct InlineFrame {
    /// Helper name, for recursion detection.
    pub(crate) name: String,
    /// Param names bound to a caller DUT receiver. The value is the canonical
    /// receiver name in the enclosing callable, so nested inlining preserves
    /// a module-typed testbench-method parameter instead of collapsing it to
    /// the suite DUT field.
    pub(crate) dut_aliases: HashMap<String, String>,
    pub(crate) ret_dest: LocalId,
    pub(crate) ret_cont: BlockId,
    /// `scopes.len()` at frame entry — lookup floor.
    pub(crate) scope_floor: usize,
    /// `loop_stack.len()` at frame entry — break/continue floor.
    pub(crate) loop_floor: usize,
}

struct BlockInProgress {
    stmts: Vec<ir::Stmt>,
    term: Option<Terminator>,
}

pub(crate) struct FuncBuilder<'a> {
    pub(crate) ctx: &'a LowerCtx,
    pub(crate) current_source_id: SourceId,
    pub(crate) helpers: &'a helpers::HelperRegistry<'a>,
    assignment_sources: Vec<ir::AssignmentSource>,
    condition_sources: Vec<ir::ConditionSource>,
    write_sources: Vec<ir::ConditionSource>,
    pub(crate) port_snapshots: std::collections::BTreeSet<LocalId>,
    locals: Vec<TypedLocal>,
    local_names: HashSet<String>,
    scopes: Vec<HashMap<String, LocalId>>,
    blocks: Vec<BlockInProgress>,
    current: usize,
    pub(crate) loop_stack: Vec<LoopFrame>,
    temp_counter: u32,
    pub(crate) inline_frames: Vec<InlineFrame>,
    /// Module-typed parameters of an out-of-line testbench method. They
    /// resolve as aliases of the owning testbench's DUT handle.
    pub(crate) standalone_dut_aliases: HashSet<String>,
    /// True while lowering one canonical reusable testbench method.
    pub(crate) in_testbench_method: bool,
    /// Owning reusable testbench type while lowering a canonical method.
    /// Bus/TLM references retain this identity instead of one implementation's
    /// declaration-order binding index.
    pub(crate) testbench_method_owner: Option<TestbenchTypeId>,
    /// Synthetic locals for transaction/struct-typed testbench fields.
    /// These are declared in every owning function so record-field IR can
    /// type-check, but codegen binds the names to shared test-scope C++
    /// objects. Kept separate from ordinary lexical scopes so `_tb.cur`
    /// can still name the field when a method parameter/local shadows
    /// bare `cur`.
    tb_record_locals: HashMap<String, LocalId>,
    /// Return slot when lowering a standalone pure-helper body.
    pub(crate) helper_ret: Option<LocalId>,
    /// True only for an out-of-line file helper, whose generated C++ ABI is
    /// scalar even when source type metadata is otherwise unknown.
    pub(crate) pure_helper_abi: bool,
    /// True while lowering `${...}` captures of a log/fail message —
    /// impure helper calls cannot inline there (messages evaluate
    /// lazily at the failure site).
    pub(crate) in_fmt_args: bool,
    /// True while lowering the two operands of an `==`/`!=`, which is
    /// the one landing where a WHOLE-`Vec` record-field read works.
    ///
    /// An ALLOW-list, and deliberately so. The read itself lowers, the
    /// verifier accepts it, and the emitter prints `r.data == s.data` —
    /// byte-identical to v1, which compiles because `std::array` has
    /// `operator==` (and because v1 generates `operator==` for a record
    /// element type, so a `Vec<Kid, N>` compares too). But the same read
    /// landing anywhere else emits C++ that g++ refuses: measured,
    /// `let d = r.data` and `${r.data}` both do, under BOTH backends.
    ///
    /// Refusing at the read and permitting one landing means a landing
    /// nobody enumerated keeps today's clean diagnostic. Permitting at
    /// the read and refusing the known-bad landings would mean a missed
    /// one silently emits uncompilable code instead — worse, and not
    /// checkable by inspection.
    ///
    /// All THREE whole-`Vec` read lanes consult it, because all three
    /// spell the same landing: a record LOCAL (`r.data`, `exprs.rs`), a
    /// bound responder's record STATE field (`t.ba.data`, same file),
    /// and a COMPONENT record field (`a.data` in an agent method,
    /// `components_impl.rs`). Gating one of them left the other two
    /// refusing `assert a.data == b.data` while v1 emitted
    /// `self.a.data == self.b.data` and g++ accepted it.
    pub(crate) vec_read_ok: bool,
    /// Exact AST node whose whole-`Vec` read is authorized while
    /// `vec_read_ok` is set. The landing permission must not leak into a
    /// nested index/call expression within that node.
    pub(crate) vec_read_span: Option<crate::lexer::Span>,
    /// True while lowering a transactor method body. Methods keep v1's
    /// synchronous hookable semantics (waits emit as `tick()` loops),
    /// so the constructs whose sync emission is out of this slice —
    /// clock-qualified waits and timed `wait until` — are rejected
    /// here.
    pub(crate) in_transactor_method: bool,
    /// True while lowering a `wait until` predicate. Sibling-method
    /// arguments in this context must retain inline DUT reads because the
    /// predicate is evaluated again on every scheduler attempt.
    pub(crate) in_reevaluated_predicate: bool,
    /// Name of the DUT-poking transactor whose method body is currently
    /// being lowered. Used to resolve bare sibling method calls like
    /// `idle()` inside `write()`.
    pub(crate) self_transactor: Option<String>,
    /// Stable schema identity of that enclosing transactor.
    pub(crate) self_transactor_id: Option<TransactorId>,
    /// Full sibling method signature table for the current transactor,
    /// including methods declared later in source order.
    /// Sibling methods visible inside a transactor method body:
    /// name -> (declared parameter NAMES, has_ret, active_only).
    ///
    /// The first slot was a bare `usize` count. Carrying the names lets
    /// `lower_transactor_self_call` check a named argument against the
    /// declaration instead of refusing every one of them; it is the
    /// same information `TransactorMethodSchema::param_names` carries
    /// for the bound-instance path, and it was dropped in both places
    /// for the same reason.
    /// Sibling methods callable by bare name inside a transactor body:
    /// `(param_names, param_tys, ret_ty, active_only, function)`. The types are
    /// carried for the same reason `TransactorMethodSchema::param_tys`
    /// is — a call site lowers under a snapshot, with no functions
    /// table, so without them it had nothing to type-check an argument
    /// against.
    pub(crate) self_transactor_methods: HashMap<
        String,
        (
            Vec<String>,
            Vec<crate::ir::IrType>,
            Option<crate::ir::IrType>,
            bool,
            FunctionId,
        ),
    >,
    /// True while lowering a transactor method declared under
    /// `when active`. Used to reject an always-on method that would
    /// backdoor-call an active-only sibling.
    pub(crate) self_transactor_method_active_only: bool,
    /// Name of the function/method body currently being lowered when a
    /// diagnostic wants to cite it directly.
    pub(crate) current_body_name: Option<String>,
    /// State fields visible to a bound-to target-responder body
    /// (`thread bus.<m>(...)`), mapping each field name to its kind
    /// (scalar / queue). A bare ident that hits this map lowers to the
    /// matching state op — a scalar reads/writes `ir::Expr::
    /// TransactorState`/`ir::Stmt::TransactorStateWrite`; a `queue<T>`
    /// field routes `.push`/`.pop`/`.size`/`.empty` to the state-queue
    /// ops — all with an empty `instance` placeholder that the test-
    /// binding stage fills once the passive transactor field is resolved.
    /// Empty in every non-responder context, so the resolution path is
    /// inert.
    pub(crate) target_state_fields: HashMap<String, crate::ir::StateFieldKind>,
    /// State fields declared under `when active` and therefore absent from
    /// an always-present target responder.  Keeping this set separate from
    /// `target_state_fields` lets name resolution distinguish invalid
    /// activation leakage from an ordinary unresolved name, including queue
    /// method calls whose generic fallback diagnostic omits the receiver.
    pub(crate) inactive_target_state_fields: HashSet<String>,
    /// True while lowering a Check-kind function — used for the
    /// precise test-scope-let rejection (see `LowerCtx::
    /// test_scope_lets`).
    pub(crate) in_check: bool,
    /// True only while lowering a test's own `run` / `check` body.
    ///
    /// The registration statements — concurrent checks, statement-position
    /// `on` handlers, event subscriptions — install something that lives
    /// for the rest of the simulation. That is only sound where the
    /// statement runs exactly once, in the test body. In a transactor
    /// method, a helper, or another handler's body it would re-register on
    /// every call (unbounded growth), and its `[&]` capture would outlive
    /// the parameters it captured. `false` in every such nested builder,
    /// which is what closes that door.
    pub(crate) in_test_body: bool,
    /// Stable owner used for statement-position callback-site allocation.
    /// Present only while lowering one named test's run/check body.
    pub(crate) test_hook_site_owner: Option<ir::TestHookSiteOwner>,
    /// Best-effort bit widths of locals with an explicit scalar type
    /// annotation (`let s64 : uint<64> = ...`). Consulted only by the
    /// width-method receiver inference (v1's `let_widths`); the
    /// declared `TypedLocal::ty` deliberately stays `Unknown` (see
    /// docs/tbir-mvp.md divergence 4).
    pub(crate) let_widths: HashMap<LocalId, u32>,
    /// Default-constructed component locals and their root instance mode.
    /// Membership distinguishes a component instance (`Some(None)` for a
    /// modeless root) from a component value local initialized by copying
    /// another instance (`None`).
    pub(crate) component_local_modes: HashMap<LocalId, Option<ir::ComponentInstanceMode>>,
    /// `Some(component)` while lowering a `ComponentMethod` body: a bare
    /// field name that names a field of that component resolves self-
    /// relatively (`Expr::ComponentField { base: SelfField }`), and
    /// `emit <ev>(...)` resolves against the body's `out event` fields.
    pub(crate) self_component: Option<ir::ComponentId>,
    /// Whether the currently lowered component body itself came from
    /// `when active`; prevents an always-on body from backdoor-accessing an
    /// active-only sibling member.
    pub(crate) self_component_active_only: bool,
    /// Program-wide side tables, shared across every function lowered
    /// for one program so the handles minted from them are globally
    /// unique. A `randomize` site appends a `ConstraintSite` and the
    /// resulting index becomes the terminator's `ConstraintRef`; a
    /// concurrent `assert`/`assume`/`cover` appends a check schema and the
    /// index becomes the registration statement's id. `lower_program`
    /// drains all three into `TbProgram` after all functions lower.
    pub(crate) side_tables: &'a RefCell<SideTables>,
    /// Payload-field bindings for `recv()`-captured locals: `let r =
    /// bus.<ch>.recv()` records `r → [(field, captured-local)]` so a
    /// later `r.<field>` read resolves to the per-field captured local
    /// (v1 captures the whole payload struct; the IR captures each
    /// payload signal into its own local). The bare local (`r`) still
    /// holds the FIRST payload signal — preserving scalar `recv()`
    /// reads (`let v = bus.r.recv(); assert v == ...`) — so this map is
    /// consulted only for the dotted `r.<field>` form.
    pub(crate) recv_payloads: HashMap<LocalId, Vec<(String, LocalId)>>,
    /// Active while lowering a concurrent check body (`assert`/`assume`
    /// over a named property or temporal expression, or a `cover`
    /// predicate): maps a temporal system-call's SOURCE SITE to the latch
    /// slot that reading resolves to. `lower_expr` consults it before
    /// dispatching on the expression kind, so `past(x)` inside a check
    /// body becomes `Expr::TemporalSlot` instead of the usual rejection.
    /// Empty everywhere else — the exact shape of v1's `prop_subs` hook,
    /// which keys the same substitution by source site during emission.
    pub(crate) temporal_slots: HashMap<SourceSite, (u32, ir::TemporalFn)>,

    /// The `RecordSeq` accumulator local of the `tseq` body currently
    /// being lowered (`Some` only inside a `FunctionKind::Tseq` body). A
    /// `yield t` lowers to `Stmt::SeqPush { seq: this, value: t }`; a
    /// `yield` reaching lowering with `None` is rejected (yield outside a
    /// tseq), matching v1's "`yield` outside a `tseq` body" error.
    pub(crate) tseq_result: Option<LocalId>,

    /// `fork bus.<method>(...)` descriptors issued since the last
    /// `join_all`, in issue order — drained into the next
    /// `Stmt::TlmJoinAll` (v1's `pending_tlm_forks`). Empty between
    /// join_alls.
    pub(crate) pending_tlm_forks: Vec<crate::ir::TlmForkDesc>,
    /// True while lowering a target responder body that is instantiated once
    /// per `out_of_order tags N` lane. The same IR body can execute
    /// concurrently, so it cannot use compile-time tag-zero reuse for a
    /// downstream direct OOO call.
    pub(crate) concurrent_target_ooo_lanes: bool,
    /// Next OOO request tag per `(bus_field, method)`, allocated when a
    /// fork issues against an `out_of_order tags N` method (v1's
    /// `next_tlm_fork_tag`). Function-scoped — a fresh builder starts at
    /// 0, matching v1's per-test reset.
    pub(crate) next_tlm_fork_tag: HashMap<(String, String), u64>,
}

#[allow(clippy::too_many_arguments)]
fn lower_function<'a>(
    id: FunctionId,
    name: String,
    kind: FunctionKind,
    owner: Option<TestbenchId>,
    stmts: &[SourcedStmt<'_>],
    ctx: &'a LowerCtx,
    helpers: &'a helpers::HelperRegistry<'a>,
    side_tables: &'a RefCell<SideTables>,
) -> Result<TbFunction, LowerError> {
    let mut b = FuncBuilder::new(ctx, helpers, side_tables);
    b.in_check = matches!(
        kind,
        FunctionKind::TestBody {
            member: ir::TestCallableMember::Check,
            ..
        }
    );
    // `lower_function` is only ever called for a test's own run / check
    // body, which is exactly where a once-per-simulation registration is
    // sound. See `FuncBuilder::in_test_body`.
    b.in_test_body = true;
    b.test_hook_site_owner = match &kind {
        FunctionKind::TestBody { member, name, .. } => Some(ir::TestHookSiteOwner {
            test: name.clone(),
            member: *member,
        }),
        _ => None,
    };
    declare_tb_record_fields(&mut b, ctx);
    // Regblock mirror locals: declared + default-constructed (to their
    // reset values) at the head of the Run function, mirroring v1's
    // single `<Name>_Mirror regs;` declaration at the hoisted-let site.
    // Run-scoped — a check-phase regblock access fails the binding
    // lookup and is rejected precisely (like a test-scope let).
    if matches!(
        kind,
        FunctionKind::TestBody {
            member: ir::TestCallableMember::Run,
            ..
        }
    ) {
        for binding in &ctx.regblock_init_order {
            let rec = ctx.regblock_bindings[binding].record;
            let id = b.declare(binding);
            b.set_local_type(id, IrType::Record(rec));
            b.push(ir::Stmt::RecordInit(id, rec));
        }
        // Addrmap per-instance mirror locals: one default-constructed
        // record local per non-aliased instance (alias instances share
        // their target's cell). Declared with the mangled
        // Length-prefixed `__addrmap_<chip-len>_<chip>_<inst-len>_<inst>`
        // names match the access resolution's collision-free keys.
        for (key, rec) in &ctx.addrmap_init_order {
            let id = b.declare(key);
            b.set_local_type(id, IrType::Record(*rec));
            b.push(ir::Stmt::RecordInit(id, *rec));
        }
    }
    for sourced in stmts {
        let prior = b.current_source_id;
        if sourced.source_id.is_known() {
            b.current_source_id = sourced.source_id;
        }
        let result = b.lower_stmt(sourced.stmt);
        b.current_source_id = prior;
        result?;
    }
    if !b.is_terminated() {
        b.terminate(Terminator::Return);
    }
    b.finish(id, name, kind, owner)
}

/// #619 M4a: lower one reusable testbench lifecycle phase body (already
/// rewritten to `_tb.<field>` by the sharing desugar) into a
/// `FunctionKind::TestbenchLifecycle` function. Lowered ONCE per bound
/// testbench and re-inlined by the emitter at each marker call site, so
/// its output must match what the historical per-test inlining produced:
///   * `in_check` follows the phase — `check`/`teardown` historically
///     lowered inside the test's Check function, `setup` inside Run — so
///     any `in_check`-sensitive lowering lands the same way;
///   * `in_test_body` is true (the inlined bodies ran in the test body);
///   * testbench record-field locals are declared exactly as the run/check
///     functions declare them (the backend skips those declarations and
///     binds to the shared `_tb` object at emit).
#[allow(clippy::too_many_arguments)]
fn lower_tb_lifecycle_body<'a>(
    id: FunctionId,
    name: String,
    owner: Option<TestbenchId>,
    testbench: TestbenchId,
    phase: crate::ast::LifecyclePhase,
    body: &Block,
    ctx: &'a LowerCtx,
    helpers: &'a helpers::HelperRegistry<'a>,
    side_tables: &'a RefCell<SideTables>,
) -> Result<TbFunction, LowerError> {
    let mut b = FuncBuilder::new(ctx, helpers, side_tables);
    b.in_check = matches!(
        phase,
        crate::ast::LifecyclePhase::Check | crate::ast::LifecyclePhase::Teardown
    );
    b.in_test_body = true;
    declare_tb_record_fields(&mut b, ctx);
    b.lower_block_stmts(body)?;
    if !b.is_terminated() {
        b.terminate(Terminator::Return);
    }
    b.finish(
        id,
        name,
        FunctionKind::TestbenchLifecycle { testbench, phase },
        owner,
    )
}

/// Lower one closure-hook body (`on <obj>.<method> pre/post`) as a
/// `FunctionKind::TestHook` function. The hook sees the firing method's
/// args by the same names, so `params` are pre-declared as locals before
/// the body; everything else resolves through the TEST scope's `ctx`
/// (promoted `_tb` host fields, the firing transactor's state via the
/// desugared `_tb.<inst>.<field>` form, regblock bindings). Mirrors v1's
/// `<Type>_<method>_pre/_post` `[&]`-capturing closure body.
#[allow(clippy::too_many_arguments)]
pub(crate) fn lower_method_hook_body<'a>(
    id: FunctionId,
    name: String,
    owner: Option<TestbenchId>,
    params: &[TypedParam],
    capture_params: &[TypedParam],
    body: &Block,
    ctx: &'a LowerCtx,
    helpers: &'a helpers::HelperRegistry<'a>,
    side_tables: &'a RefCell<SideTables>,
    member: ir::TestHookMember,
) -> Result<TbFunction, LowerError> {
    let mut b = FuncBuilder::new(ctx, helpers, side_tables);
    reserve_tb_record_names(&mut b, ctx);
    for p in params {
        let local = b.declare(&p.name);
        b.set_local_type(local, p.ty.clone());
    }
    for p in capture_params {
        let local = b.declare(&p.name);
        b.set_local_type(local, p.ty.clone());
    }
    declare_tb_record_fields(&mut b, ctx);
    b.lower_block_stmts(body)?;
    if !b.is_terminated() {
        b.terminate(Terminator::Return);
    }
    let mut f = b.finish(id, name, FunctionKind::TestHook { member }, owner)?;
    f.params = params.iter().chain(capture_params).cloned().collect();
    Ok(f)
}

fn lower_testbench_method_body<'a>(
    method: &HookableMethod,
    id: FunctionId,
    testbench: TestbenchTypeId,
    method_id: ir::TestbenchMethodId,
    dut_type: &str,
    ctx: &'a LowerCtx,
    helpers: &'a helpers::HelperRegistry<'a>,
    side_tables: &'a RefCell<SideTables>,
) -> Result<TbFunction, LowerError> {
    let mut builder = FuncBuilder::new(ctx, helpers, side_tables);
    builder.in_testbench_method = true;
    builder.testbench_method_owner = Some(testbench);
    reserve_tb_record_names(&mut builder, ctx);
    let mut params = Vec::with_capacity(method.params.len());
    for param in &method.params {
        let ty = components::testbench_method_param_ir_type(
            &method.name.name,
            &format!("parameter `{}`", param.name.name),
            param.ty.as_ref(),
            ctx,
        )?;
        let module_type = match (&param.ty, &ty) {
            (Some(TypeExpr::Named { name, .. }), IrType::Unknown) => {
                name.segments.last().map(|segment| segment.name.as_str())
            }
            _ => None,
        };
        let local = if let Some(module_type) = module_type {
            if module_type != dut_type {
                return Err(not_implemented(
                    &format!(
                        "testbench method parameter `{}` of module type `{module_type}`",
                        param.name.name
                    ),
                    "only the owning testbench DUT type is a valid module parameter",
                    V1Status::EmitsUncompilable,
                ));
            }
            let local = LocalId(builder.locals.len() as u32);
            builder.local_names.insert(param.name.name.clone());
            builder.locals.push(TypedLocal {
                name: param.name.name.clone(),
                ty: ty.clone(),
            });
            builder
                .standalone_dut_aliases
                .insert(param.name.name.clone());
            local
        } else {
            builder.declare(&param.name.name)
        };
        builder.set_local_type(local, ty.clone());
        if let Some(source_ty) = &param.ty {
            if let Some(width) = components::scalar_width(source_ty) {
                builder.let_widths.insert(local, width);
            }
        }
        params.push(TypedParam {
            name: param.name.name.clone(),
            ty,
        });
    }
    declare_tb_record_fields(&mut builder, ctx);
    if let Some(return_ty) = &method.return_ty {
        let ret = builder.declare("__ret");
        builder.set_local_type(
            ret,
            components::testbench_method_param_ir_type(
                &method.name.name,
                "return type",
                Some(return_ty),
                ctx,
            )?,
        );
        builder.helper_ret = Some(ret);
    }
    builder.lower_block_stmts(&method.body)?;
    let mut function = builder.finish(
        id,
        format!("tb_method_{}_{}", testbench.0, method.name.name),
        FunctionKind::TestbenchMethod {
            testbench,
            method: method_id,
            name: method.name.name.clone(),
        },
        None,
    )?;
    function.params = params;
    Ok(function)
}

/// Lower one testbench-scoped `on <N> cycles ... end on` periodic-handler
/// body (issue #485) as a zero-param `FunctionKind::TestHook` function.
/// The body is first rewritten (bare testbench field/method references →
/// `_tb.<name>`) so it resolves through the ordinary TEST-scope `ctx`
/// exactly like the bound test body — `_tb.<field>` host state, `dut`
/// pokes/reads, and `_tb.<m>()` callable edges. The firing cadence
/// (`period`) and the phase are recorded on the schema, not here; the
/// registration closure the backend emits gates on `cycle_count`.
#[allow(clippy::too_many_arguments)]
fn lower_tb_periodic_service_body<'a>(
    id: FunctionId,
    name: String,
    owner: Option<TestbenchId>,
    tb: &ComponentDecl,
    h: &crate::ast::OnHandler,
    ctx: &'a LowerCtx,
    helpers: &'a helpers::HelperRegistry<'a>,
    side_tables: &'a RefCell<SideTables>,
    member: ir::TestHookMember,
) -> Result<TbFunction, LowerError> {
    let mut body = h.body.clone();
    crate::codegen::lifecycle_transform::rewrite_testbench_scope_body(
        &mut body,
        tb,
        &HashSet::new(),
    );
    let mut b = FuncBuilder::new(ctx, helpers, side_tables);
    b.lower_block_stmts(&body)?;
    if !b.is_terminated() {
        b.terminate(Terminator::Return);
    }
    b.finish(id, name, FunctionKind::TestHook { member }, owner)
}

/// Lower one testbench-scoped `on <bool-expr> ... end on` cycle-trigger
/// handler (issue #494 P2b) as a zero-param `FunctionKind::TestHook`
/// function PLUS its standalone trigger predicate. Both the body and the
/// trigger are first rewritten (bare testbench field/method refs →
/// `_tb.<name>`) so they resolve through the ordinary TEST-scope `ctx`
/// exactly like the bound test body — `_tb.<field>` host state and `dut`
/// reads. The trigger uses `lower_expr` (NOT `_no_ports`): it renders
/// standalone in the backend's registration closure, never appended to
/// this body, so it must not hoist a port read into a body-only temp local
/// (that local would dangle in the closure). The firing cadence (`edge`,
/// `phase`) is recorded on the schema, not here.
#[allow(clippy::too_many_arguments)]
fn lower_tb_cycle_service_body<'a>(
    id: FunctionId,
    name: String,
    owner: Option<TestbenchId>,
    tb: &ComponentDecl,
    h: &crate::ast::OnHandler,
    ctx: &'a LowerCtx,
    helpers: &'a helpers::HelperRegistry<'a>,
    side_tables: &'a RefCell<SideTables>,
    member: ir::TestHookMember,
) -> Result<(TbFunction, ir::Expr), LowerError> {
    // Rewrite the trigger predicate the same way the body is rewritten:
    // wrap it in a throwaway one-statement block so the shared
    // `rewrite_testbench_scope_body` walker maps bare field refs to
    // `_tb.<field>` and leaves `dut.<sig>` / `_tb` alone.
    let mut trigger_expr = h.event.clone();
    let mut trigger_wrapper = Block::new(
        vec![crate::ast::Stmt {
            kind: StmtKind::Expr(trigger_expr),
            span: h.event.span,
        }],
        h.event.span,
        ctx.source_id,
    );
    crate::codegen::lifecycle_transform::rewrite_testbench_scope_body(
        &mut trigger_wrapper,
        tb,
        &HashSet::new(),
    );
    trigger_wrapper.stmt_sources.remove(0);
    let StmtKind::Expr(rewritten) = trigger_wrapper.stmts.remove(0).kind else {
        unreachable!("trigger wrapper holds exactly the Expr statement we inserted");
    };
    trigger_expr = rewritten;

    let mut body = h.body.clone();
    crate::codegen::lifecycle_transform::rewrite_testbench_scope_body(
        &mut body,
        tb,
        &HashSet::new(),
    );
    let mut b = FuncBuilder::new(ctx, helpers, side_tables);
    let trigger = b.lower_expr(&trigger_expr)?;
    b.validate_truth_expr(&trigger, "testbench cycle-handler trigger")?;
    b.lower_block_stmts(&body)?;
    if !b.is_terminated() {
        b.terminate(Terminator::Return);
    }
    let f = b.finish(id, name, FunctionKind::TestHook { member }, owner)?;
    Ok((f, trigger))
}

/// Lower one `on regs.REG` per-register write callback body as a
/// `FunctionKind::TestHook` function. The callback sees the observed
/// value as a single `data` param (v1's `[&](uint64_t data)` closure).
/// The body calls the passive `record_write`/`record_read` API, so the
/// regblock mirror locals are declared at entry (same as the Run
/// function) — the backend declares the mirror struct + recursion-depth
/// counter ONCE at test scope (shared by `[&]` capture between the run
/// coroutine and every callback), so these per-function mirror locals
/// resolve to that one captured struct by name.
#[allow(clippy::too_many_arguments)]
fn lower_reg_cb_body<'a>(
    id: FunctionId,
    name: String,
    owner: Option<TestbenchId>,
    body: &Block,
    ctx: &'a LowerCtx,
    helpers: &'a helpers::HelperRegistry<'a>,
    side_tables: &'a RefCell<SideTables>,
    member: ir::TestHookMember,
) -> Result<TbFunction, LowerError> {
    let mut b = FuncBuilder::new(ctx, helpers, side_tables);
    reserve_tb_record_names(&mut b, ctx);
    // The callback param `data` — the observed write value. Declared
    // FIRST so it is param index 0.
    let data = b.declare("data");
    b.set_local_type(data, IrType::UInt(None));
    declare_tb_record_fields(&mut b, ctx);
    // Regblock + addrmap mirror locals, same as the Run function — the
    // callback body's `record_write`/`record_read` resolve through them,
    // and the RecordInit defines the local for the def/use verifier. The
    // BACKEND skips emitting both the declaration and the RecordInit for a
    // callback-bearing (shared) mirror: it is declared + default-
    // constructed ONCE at test scope and captured, so re-initializing it
    // on every callback entry would wipe the mirror mid-run.
    for binding in &ctx.regblock_init_order {
        let rec = ctx.regblock_bindings[binding].record;
        let id = b.declare(binding);
        b.set_local_type(id, IrType::Record(rec));
        b.push(ir::Stmt::RecordInit(id, rec));
    }
    for (key, rec) in &ctx.addrmap_init_order {
        let id = b.declare(key);
        b.set_local_type(id, IrType::Record(*rec));
        b.push(ir::Stmt::RecordInit(id, *rec));
    }
    b.lower_block_stmts(body)?;
    if !b.is_terminated() {
        b.terminate(Terminator::Return);
    }
    let mut f = b.finish(id, name, FunctionKind::TestHook { member }, owner)?;
    f.params = vec![TypedParam {
        name: "data".to_string(),
        ty: IrType::UInt(None),
    }];
    Ok(f)
}

fn declare_tb_record_fields(b: &mut FuncBuilder<'_>, ctx: &LowerCtx) {
    for (name, rec) in &ctx.tb_record_fields {
        let id = b.declare_tb_record_field(name, *rec);
        b.push(ir::Stmt::RecordInit(id, *rec));
    }
}

/// A stand-in `TbFunction` occupying a reserved slot in
/// `SideTables::pending_functions` while its real body is being lowered.
/// Reserving the slot up front is what keeps a nested registration from
/// claiming the same index; the placeholder is always overwritten before
/// the tables are drained, so it never reaches a backend.
pub(crate) fn placeholder_function(id: FunctionId) -> TbFunction {
    TbFunction {
        assignment_sources: Vec::new(),
        condition_sources: Vec::new(),
        sv_assignments: None,
        sv_conditions: None,
        write_sources: Vec::new(),
        port_snapshots: std::collections::BTreeSet::new(),
        sv_writes: None,
        id,
        name: format!("_pending_{}", id.0),
        kind: FunctionKind::TestHook {
            member: ir::TestHookMember::Pending,
        },
        params: Vec::new(),
        locals: Vec::new(),
        blocks: vec![BasicBlock {
            stmts: Vec::new(),
            terminator: Terminator::Return,
        }],
        entry: BlockId(0),
        owner: None,
        testbench_record_locals: Vec::new(),
        ret: None,
        implicit_returns: Vec::new(),
    }
}

pub(crate) fn reserve_tb_record_names(b: &mut FuncBuilder<'_>, ctx: &LowerCtx) {
    for (name, _) in &ctx.tb_record_fields {
        b.reserve_local_name(name);
    }
}

impl<'a> FuncBuilder<'a> {
    pub(crate) fn new(
        ctx: &'a LowerCtx,
        helpers: &'a helpers::HelperRegistry<'a>,
        side_tables: &'a RefCell<SideTables>,
    ) -> Self {
        FuncBuilder {
            ctx,
            current_source_id: ctx.source_id,
            helpers,
            assignment_sources: Vec::new(),
            condition_sources: Vec::new(),
            write_sources: Vec::new(),
            port_snapshots: std::collections::BTreeSet::new(),
            locals: Vec::new(),
            // Testbench component instances are emitted in the enclosing C++
            // scope. Reserve their names so a lexically shadowing HARC local
            // receives a distinct C++ spelling and an explicit `_tb.<name>`
            // path can still address the captured instance.
            local_names: ctx.component_fields.keys().cloned().collect(),
            scopes: vec![HashMap::new()],
            blocks: vec![BlockInProgress {
                stmts: Vec::new(),
                term: None,
            }],
            current: 0,
            loop_stack: Vec::new(),
            temp_counter: 0,
            inline_frames: Vec::new(),
            standalone_dut_aliases: HashSet::new(),
            in_testbench_method: false,
            testbench_method_owner: None,
            tb_record_locals: HashMap::new(),
            helper_ret: None,
            pure_helper_abi: false,
            in_fmt_args: false,
            vec_read_ok: false,
            vec_read_span: None,
            in_transactor_method: false,
            in_reevaluated_predicate: false,
            self_transactor: None,
            self_transactor_id: None,
            self_transactor_methods: HashMap::new(),
            self_transactor_method_active_only: false,
            current_body_name: None,
            target_state_fields: HashMap::new(),
            inactive_target_state_fields: HashSet::new(),
            in_check: false,
            in_test_body: false,
            test_hook_site_owner: None,
            let_widths: HashMap::new(),
            component_local_modes: HashMap::new(),
            self_component: None,
            self_component_active_only: false,
            side_tables,
            recv_payloads: HashMap::new(),
            temporal_slots: HashMap::new(),
            tseq_result: None,
            pending_tlm_forks: Vec::new(),
            concurrent_target_ooo_lanes: false,
            next_tlm_fork_tag: HashMap::new(),
        }
    }

    pub(crate) fn source_site(&self, span: crate::lexer::Span) -> SourceSite {
        SourceSite::new(self.current_source_id, span)
    }

    pub(crate) fn record_error_span(&self, span: crate::lexer::Span) {
        self.ctx.diagnostics.record(self.current_source_id, span);
    }

    /// Reject an AST access rooted at state that does not exist in this
    /// responder's activation view. Locals shadow state fields, matching the
    /// ordinary target-state resolution order.
    pub(crate) fn reject_inactive_target_state_root(
        &self,
        expr: &crate::ast::Expr,
    ) -> Result<(), LowerError> {
        let root = match &*expr.kind {
            ExprKind::Ident(id) => Some(id),
            ExprKind::Field { target, .. }
            | ExprKind::Index { target, .. }
            | ExprKind::BitSlice { target, .. } => {
                return self.reject_inactive_target_state_root(target);
            }
            ExprKind::Paren(inner) => return self.reject_inactive_target_state_root(inner),
            _ => None,
        };
        let Some(root) = root else {
            return Ok(());
        };
        if self.lookup(&root.name).is_some()
            || !self.inactive_target_state_fields.contains(&root.name)
        {
            return Ok(());
        }
        let body = self
            .current_body_name
            .as_deref()
            .unwrap_or("always-present target thread");
        Err(LowerError::Invalid(format!(
            "{body} references active-only state field `{}`",
            root.name
        )))
    }

    /// Mark the `RecordSeq` accumulator of the tseq body being lowered, so
    /// `yield` knows its push target.
    pub(crate) fn set_tseq_result(&mut self, acc: LocalId) {
        self.tseq_result = Some(acc);
    }
}

impl FuncBuilder<'_> {
    pub(crate) fn new_block(&mut self) -> BlockId {
        self.blocks.push(BlockInProgress {
            stmts: Vec::new(),
            term: None,
        });
        BlockId((self.blocks.len() - 1) as u32)
    }

    /// Make `b` the current insertion block. The block must not be
    /// terminated yet.
    pub(crate) fn start_block(&mut self, b: BlockId) {
        debug_assert!(self.blocks[b.index()].term.is_none());
        self.current = b.index();
    }

    pub(crate) fn push(&mut self, s: ir::Stmt) {
        debug_assert!(self.blocks[self.current].term.is_none());
        self.blocks[self.current].stmts.push(s);
    }

    pub(crate) fn terminate(&mut self, t: Terminator) {
        debug_assert!(self.blocks[self.current].term.is_none());
        self.blocks[self.current].term = Some(t);
    }

    pub(crate) fn is_terminated(&self) -> bool {
        self.blocks[self.current].term.is_some()
    }

    /// After a `break`/`continue`/`return` mid-block, trailing source
    /// statements are dead code; they lower into a fresh block that the
    /// reachability prune in `finish` removes.
    pub(crate) fn ensure_open_block(&mut self) {
        if self.is_terminated() {
            let b = self.new_block();
            self.start_block(b);
        }
    }

    pub(crate) fn push_scope(&mut self) {
        self.scopes.push(HashMap::new());
    }

    pub(crate) fn pop_scope(&mut self) {
        self.scopes.pop();
    }

    pub(crate) fn scope_depth(&self) -> usize {
        self.scopes.len()
    }

    /// True when `name` refers to the caller's DUT in the current
    /// context: the test-scope DUT field itself (helpers see it the
    /// way v1's `[&]`-capturing lambdas do), or — inside an inline
    /// frame — a helper parameter bound to the DUT at the call site.
    pub(crate) fn is_dut_name(&self, name: &str) -> bool {
        self.resolved_dut_name(name).is_some()
    }

    /// Resolve a source DUT alias to the stable receiver name carried by the
    /// enclosing callable. Inline-helper parameters retain their caller's
    /// receiver; canonical testbench-method module parameters retain their
    /// own declared name.
    pub(crate) fn resolved_dut_name(&self, name: &str) -> Option<String> {
        if let Some(frame) = self.inline_frames.last() {
            if let Some(receiver) = frame.dut_aliases.get(name) {
                return Some(receiver.clone());
            }
        }
        if self.standalone_dut_aliases.contains(name) {
            return Some(name.to_string());
        }
        (name == self.ctx.dut_field).then(|| self.ctx.dut_field.clone())
    }

    pub(crate) fn in_testbench_method_scope(&self) -> bool {
        self.in_testbench_method && self.inline_frames.is_empty()
    }

    /// Declare a new local for a source name. Shadowed / reused names
    /// get a deduplicated stored name so backends can emit them as
    /// identifiers directly.
    pub(crate) fn declare(&mut self, source_name: &str) -> LocalId {
        let base = if source_name == "_" {
            "_anon".to_string()
        } else {
            source_name.to_string()
        };
        let mut candidate = base.clone();
        let mut n = 2;
        while !self.local_names.insert(candidate.clone()) {
            candidate = format!("{base}_{n}");
            n += 1;
        }
        let id = LocalId(self.locals.len() as u32);
        self.locals.push(TypedLocal {
            name: candidate,
            ty: IrType::Unknown,
        });
        self.scopes
            .last_mut()
            .expect("scope stack never empty")
            .insert(source_name.to_string(), id);
        id
    }

    pub(crate) fn declare_tb_record_field(&mut self, source_name: &str, rec: RecordId) -> LocalId {
        self.local_names.insert(source_name.to_string());
        let id = LocalId(self.locals.len() as u32);
        self.locals.push(TypedLocal {
            name: source_name.to_string(),
            ty: IrType::Record(rec),
        });
        if self.lookup(source_name).is_none() {
            self.scopes
                .last_mut()
                .expect("scope stack never empty")
                .insert(source_name.to_string(), id);
        }
        self.tb_record_locals.insert(source_name.to_string(), id);
        id
    }

    pub(crate) fn reserve_local_name(&mut self, source_name: &str) {
        self.local_names.insert(source_name.to_string());
    }

    pub(crate) fn fresh_temp(&mut self) -> LocalId {
        let name = loop {
            let candidate = format!("__t{}", self.temp_counter);
            self.temp_counter += 1;
            if self.local_names.insert(candidate.clone()) {
                break candidate;
            }
        };
        let id = LocalId(self.locals.len() as u32);
        self.locals.push(TypedLocal {
            name,
            ty: IrType::Unknown,
        });
        id
    }

    /// Name resolution, fenced at the innermost inline frame: helpers
    /// are free functions, so an inlined body must not see the caller's
    /// locals — only scopes opened inside the frame (its params and its
    /// own `let`s) resolve.
    pub(crate) fn lookup(&self, name: &str) -> Option<LocalId> {
        let floor = self
            .inline_frames
            .last()
            .map_or(0, |f| f.scope_floor.min(self.scopes.len()));
        for scope in self.scopes[floor..].iter().rev() {
            if let Some(id) = scope.get(name) {
                return Some(*id);
            }
        }
        None
    }

    /// Locals from the enclosing flow that a statement-position method-hook
    /// body reads or writes. Method arguments and declarations inside the
    /// handler shadow outer names; captures retain point-of-registration
    /// lexical scope and are passed to the out-of-line handler by reference.
    pub(crate) fn method_hook_captures(
        &self,
        method_params: &[TypedParam],
        body: &Block,
    ) -> Vec<(String, LocalId)> {
        let mut visible = HashMap::<String, LocalId>::new();
        for scope in self.scopes.iter().rev() {
            for (name, local) in scope {
                visible.entry(name.clone()).or_insert(*local);
            }
        }
        let candidates: HashSet<String> = visible.keys().cloned().collect();
        let method_scope: HashSet<String> = method_params
            .iter()
            .map(|param| param.name.clone())
            .collect();
        let mut captured = HashSet::new();
        collect_promotable_check_reads(body, &candidates, &method_scope, &mut captured);
        let mut result: Vec<(String, LocalId)> = captured
            .into_iter()
            .filter_map(|name| visible.get(&name).copied().map(|local| (name, local)))
            .collect();
        result.sort_by_key(|(_, local)| local.0);
        result
    }

    /// Lookup for transaction/struct-typed testbench fields captured by
    /// `_tb.<method>` bodies. Ordinary `lookup` intentionally fences
    /// inlined helper bodies from caller locals; testbench record fields
    /// are different because they are declared as shared test-scope host
    /// state and must remain visible inside captured testbench methods.
    /// A local declared inside the method body still shadows BARE access
    /// because callers try `lookup` first, while `_tb.<field>` uses this
    /// table directly.
    pub(crate) fn lookup_tb_record_field(&self, name: &str) -> Option<LocalId> {
        self.tb_record_locals.get(name).copied()
    }

    /// Lookup shared transaction/struct-typed testbench fields only from
    /// contexts that model v1's testbench capture: the run/check/hook body
    /// itself, or an inlined `_tb.<method>` body. Free helpers remain
    /// fenced from caller/testbench locals.
    pub(crate) fn lookup_tb_record_field_in_capture_scope(&self, name: &str) -> Option<LocalId> {
        let can_capture = self.inline_frames.is_empty();
        can_capture
            .then(|| self.lookup_tb_record_field(name))
            .flatten()
    }

    pub(crate) fn tb_scalar_field_in_capture_scope(&self, name: &str) -> Option<String> {
        let can_capture = self.inline_frames.is_empty();
        (can_capture && self.ctx.tb_scalar_fields.contains_key(name)).then(|| name.to_string())
    }

    pub(crate) fn set_local_type(&mut self, l: LocalId, ty: IrType) {
        self.locals[l.index()].ty = ty;
    }

    pub(crate) fn local_type(&self, l: LocalId) -> &IrType {
        &self.locals[l.index()].ty
    }

    /// `Some(record)` when the local is record-typed (`let t : Txn`).
    pub(crate) fn record_of_local(&self, l: LocalId) -> Option<ir::RecordId> {
        match self.locals[l.index()].ty {
            IrType::Record(r) => Some(r),
            _ => None,
        }
    }

    /// `Some(component)` when the local is a component value
    /// (a component-typed method parameter, `IrType::Component`).
    pub(crate) fn component_of_local(&self, l: LocalId) -> Option<ir::ComponentId> {
        match self.locals[l.index()].ty {
            IrType::Component(c) => Some(c),
            _ => None,
        }
    }

    /// The root mode of a default-constructed component local. The outer
    /// `Option` distinguishes an instance local from a by-value component
    /// parameter/copy; the inner option is the source's optional mode.
    pub(crate) fn component_local_instance_mode(
        &self,
        l: LocalId,
    ) -> Option<Option<ir::ComponentInstanceMode>> {
        self.component_local_modes.get(&l).copied()
    }

    /// `Some(element type)` when the local is a transaction-sequence
    /// (`let txns = SomeTseq(...)`, typed `RecordSeq`/`Seq`). The element
    /// type is what a `for x in <seq>` loop variable binds to: a record
    /// (`IrType::Record`) for a `RecordSeq`, or the boxed scalar for a `Seq`.
    pub(crate) fn seq_of_local(&self, l: LocalId) -> Option<IrType> {
        match &self.locals[l.index()].ty {
            IrType::RecordSeq(r) => Some(IrType::Record(*r)),
            IrType::Seq(elem) => Some((**elem).clone()),
            _ => None,
        }
    }

    /// Append a constraint site to the program-wide table and return its
    /// `ConstraintRef` handle (the index). Used by `randomize` lowering.
    pub(crate) fn push_constraint_site(&self, site: ConstraintSite) -> ConstraintRef {
        let mut tables = self.side_tables.borrow_mut();
        let id = ConstraintRef(tables.constraint_sites.len() as u32);
        tables.constraint_sites.push(site);
        id
    }

    /// Seal all blocks, prune the ones unreachable from the entry
    /// (block 0), and remap successor ids.
    pub(crate) fn finish(
        self,
        id: FunctionId,
        name: String,
        kind: FunctionKind,
        owner: Option<TestbenchId>,
    ) -> Result<TbFunction, LowerError> {
        // A `fork bus.<m>(...)` with no matching `join_all` would leave
        // its request side hanging forever (the response is never
        // drained). v1 silently drops un-joined forks at test end; the
        // IR rejects precisely instead of mis-lowering.
        if let Some(p) = self.pending_tlm_forks.first() {
            return Err(LowerError::Invalid(format!(
                "`fork {}.{}(...)` has no matching `join_all` before the end of `{name}`",
                p.bus_field, p.method
            )));
        }
        let implicit_return_old: Vec<usize> = self
            .blocks
            .iter()
            .enumerate()
            .filter_map(|(i, b)| b.term.is_none().then_some(i))
            .collect();
        let sealed: Vec<BasicBlock> = self
            .blocks
            .into_iter()
            .map(|b| BasicBlock {
                stmts: b.stmts,
                terminator: b.term.unwrap_or(Terminator::Return),
            })
            .collect();

        // Reachability from block 0.
        let mut reachable = vec![false; sealed.len()];
        let mut work = vec![0usize];
        while let Some(i) = work.pop() {
            if std::mem::replace(&mut reachable[i], true) {
                continue;
            }
            for s in sealed[i].terminator.successors() {
                work.push(s.index());
            }
        }
        let mut remap = vec![BlockId(0); sealed.len()];
        let mut kept = Vec::new();
        for (i, b) in sealed.into_iter().enumerate() {
            if reachable[i] {
                remap[i] = BlockId(kept.len() as u32);
                kept.push(b);
            }
        }
        for b in &mut kept {
            remap_terminator(&mut b.terminator, &remap);
        }
        let implicit_returns = implicit_return_old
            .into_iter()
            .filter(|&i| reachable[i])
            .map(|i| remap[i])
            .collect();
        let mut testbench_record_locals = self
            .tb_record_locals
            .into_iter()
            .map(|(field, local)| {
                let record = match self.locals[local.index()].ty {
                    IrType::Record(record) => record,
                    ref other => panic!(
                        "testbench record local %{0} `{field}` has non-record type {other:?}",
                        local.0
                    ),
                };
                ir::TbRecordLocalBinding {
                    local,
                    field,
                    record,
                }
            })
            .collect::<Vec<_>>();
        testbench_record_locals.sort_by_key(|binding| binding.local);

        let assignment_sources = self
            .assignment_sources
            .into_iter()
            .filter_map(|mut source| {
                if !reachable[source.block.index()] {
                    return None;
                }
                source.block = remap[source.block.index()];
                Some(source)
            })
            .collect();
        let condition_sources = self
            .condition_sources
            .into_iter()
            .filter_map(|mut source| {
                if !reachable[source.block.index()] {
                    return None;
                }
                source.block = remap[source.block.index()];
                Some(source)
            })
            .collect();
        let write_sources = self.write_sources.into_iter().filter_map(|mut source| {
            if !reachable[source.block.index()] { return None; }
            source.block = remap[source.block.index()]; Some(source)
        }).collect();
        Ok(TbFunction {
            condition_sources,
            assignment_sources,
            sv_assignments: None,
            sv_conditions: None,
            write_sources,
            port_snapshots: self.port_snapshots,
            sv_writes: None,
            id,
            name,
            kind,
            params: Vec::<TypedParam>::new(),
            locals: self.locals,
            blocks: kept,
            entry: BlockId(0),
            owner,
            testbench_record_locals,
            ret: self.helper_ret,
            implicit_returns,
        })
    }
}

fn remap_terminator(t: &mut Terminator, remap: &[BlockId]) {
    let m = |b: &mut BlockId| *b = remap[b.index()];
    match t {
        Terminator::Jump(b) => m(b),
        Terminator::Branch(_, a, b) => {
            m(a);
            m(b);
        }
        Terminator::WaitCycles(_, _, b) => m(b),
        Terminator::WaitCyclesSync(_, b) => m(b),
        Terminator::WaitTimePs(_, b) => m(b),
        Terminator::WaitUntil { succ, .. } => m(succ),
        Terminator::WaitUntilTimeout {
            on_fire,
            on_timeout,
            ..
        } => {
            m(on_fire);
            m(on_timeout);
        }
        Terminator::Randomize { succ, .. } => m(succ),
        Terminator::TbLifecycleCall { succ, .. } => m(succ),
        Terminator::Return | Terminator::Fatal(_) => {}
    }
}

/// Fill the concrete storage name into a bound initiator-BFM method body's
/// `TransactorState` / `TransactorStateWrite` placeholders. Target responder
/// bodies no longer use this path: their placeholders stay empty and actor
/// emission supplies the receiver. Initiator bodies still share one function
/// per type, so this is idempotent for the same instance but `Err(prev)` for a
/// different one. The scan-then-fill split keeps the body un-mutated on error.
#[allow(dead_code)]
fn fill_transactor_state_instance(func: &mut TbFunction, instance: &str) -> Result<(), String> {
    if let Some(prev) = existing_state_instance(func) {
        if prev != instance {
            return Err(prev);
        }
    }
    fill_transactor_state_instance_unchecked(func, instance);
    Ok(())
}

/// First non-empty instance name already present on any `TransactorState`
/// / `TransactorStateWrite` node in the body, or `None` (all empty
/// placeholders, the common initiator single-bind case).
fn existing_state_instance(func: &TbFunction) -> Option<String> {
    fn in_expr(e: &ir::Expr) -> Option<String> {
        match e {
            ir::Expr::TransactorState { instance, .. }
            | ir::Expr::TransactorStateQueueQuery { instance, .. }
                if !instance.is_empty() =>
            {
                Some(instance.clone())
            }
            ir::Expr::TransactorStateRecordField {
                instance,
                mid_indices,
                index,
                ..
            } => {
                if !instance.is_empty() {
                    return Some(instance.clone());
                }
                mid_indices
                    .iter()
                    .find_map(|(_, idx)| in_expr(idx))
                    .or_else(|| index.as_deref().and_then(in_expr))
            }
            ir::Expr::Binary(_, a, b) => in_expr(a).or_else(|| in_expr(b)),
            ir::Expr::Unary(_, a) | ir::Expr::WidthCast { inner: a, .. } => in_expr(a),
            ir::Expr::BitSlice { target, .. } => in_expr(target),
            ir::Expr::BitSliceDyn { target, hi, lo } => in_expr(target)
                .or_else(|| in_expr(hi))
                .or_else(|| in_expr(lo)),
            ir::Expr::Ternary(c, t, f) => in_expr(c).or_else(|| in_expr(t)).or_else(|| in_expr(f)),
            ir::Expr::Call(_, args) => args.iter().find_map(in_expr),
            // Component fields never carry a transactor-state instance.
            ir::Expr::ComponentField { .. } => None,
            ir::Expr::ComponentVecElement {
                index, inner_index, ..
            }
            | ir::Expr::TbFieldVecElement {
                index, inner_index, ..
            } => in_expr(index).or_else(|| inner_index.as_deref().and_then(in_expr)),
            _ => None,
        }
    }
    for block in &func.blocks {
        for s in &block.stmts {
            let found = match s {
                ir::Stmt::TransactorStateWrite {
                    instance, value, ..
                }
                => {
                    if !instance.is_empty() {
                        Some(instance.clone())
                    } else {
                        in_expr(value)
                    }
                }
                ir::Stmt::TransactorStateRecordFieldWrite {
                    instance,
                    mid_indices,
                    index,
                    value,
                    ..
                } => {
                    if !instance.is_empty() {
                        Some(instance.clone())
                    } else {
                        mid_indices
                            .iter()
                            .find_map(|(_, idx)| in_expr(idx))
                            .or_else(|| index.as_ref().and_then(in_expr))
                            .or_else(|| in_expr(value))
                    }
                }
                ir::Stmt::TransactorStateQueuePush {
                    instance, value, ..
                } => {
                    if !instance.is_empty() {
                        Some(instance.clone())
                    } else {
                        in_expr(value)
                    }
                }
                ir::Stmt::TransactorStateQueuePop { instance, .. } => {
                    (!instance.is_empty()).then(|| instance.clone())
                }
                ir::Stmt::Assign(_, e)
                | ir::Stmt::DutWrite(_, e)
                | ir::Stmt::RecordRead { addr: e, .. } => in_expr(e),
                ir::Stmt::RecordWrite { addr, value, .. } => {
                    in_expr(addr).or_else(|| in_expr(value))
                }
                ir::Stmt::RecordFieldWrite { value, .. }
                | ir::Stmt::RecordWriteCb { value, .. }
                | ir::Stmt::TbFieldWrite { value, .. }
                | ir::Stmt::TbQueuePush { value, .. } => in_expr(value),
                ir::Stmt::AssertCheck { cond, on_fail }
                | ir::Stmt::AssumeCheck { cond, on_fail } => {
                    in_expr(cond).or_else(|| on_fail.args.iter().find_map(|a| in_expr(&a.expr)))
                }
                ir::Stmt::Log { args, .. } | ir::Stmt::FailDiag { args, .. } => {
                    args.args.iter().find_map(|a| in_expr(&a.expr))
                }
                ir::Stmt::TransactorCall { call, .. }
                | ir::Stmt::TransactorSelfCall { call, .. } => in_expr(call),
                ir::Stmt::HelperCall { call } => in_expr(call),
                ir::Stmt::TestbenchCall { args, .. } => args.iter().find_map(in_expr),
                ir::Stmt::ScoreboardOp { op, .. } => match op {
                    ir::ScoreboardOp::QueuePush { value, .. }
                    | ir::ScoreboardOp::ScalarWrite { value, .. } => in_expr(value),
                    ir::ScoreboardOp::QueuePop { .. } => None,
                },
                // Component-method bodies never reach this TLM target-
                // state filler (they are not bound-to target responders);
                // any expr they carry holds no transactor-state node.
                ir::Stmt::ComponentFieldWrite { value, .. } => in_expr(value),
                ir::Stmt::ComponentVecElementWrite {
                    index,
                    inner_index,
                    value,
                    ..
                } => in_expr(index)
                    .or_else(|| inner_index.as_ref().and_then(in_expr))
                    .or_else(|| in_expr(value)),
                // Fixed-vector testbench-field / test-local element writes
                // are test-scope host state, not per-instance responder
                // state, but scan their index/value exprs for completeness.
                ir::Stmt::TbFieldVecElementWrite {
                    index,
                    inner_index,
                    value,
                    ..
                } => in_expr(index)
                    .or_else(|| inner_index.as_ref().and_then(in_expr))
                    .or_else(|| in_expr(value)),
                ir::Stmt::LocalVecElementWrite {
                    index,
                    inner_index,
                    value,
                    ..
                } => in_expr(index)
                    .or_else(|| inner_index.as_ref().and_then(in_expr))
                    .or_else(|| in_expr(value)),
                ir::Stmt::ComponentEmit { args, .. } => args.iter().find_map(in_expr),
                ir::Stmt::ComponentCall { args, .. } => args.iter().find_map(in_expr),
                // tseq bodies never appear in a bound-to responder body
                // (transactor-method randomize / tseq is out of subset),
                // so the yielded value holds no transactor-state node.
                ir::Stmt::SeqPush { value, .. } | ir::Stmt::ComponentQueuePush { value, .. } => {
                    in_expr(value)
                }
                ir::Stmt::ComponentQueuePop { .. }
                | ir::Stmt::ComponentInit { .. }
                | ir::Stmt::ComponentSubAssign { .. }
                | ir::Stmt::ComponentAssign { .. }
                | ir::Stmt::TbQueuePop { .. } => None,
                // Fork/join descriptors carry their request payload exprs;
                // a responder body never forks, but scan for completeness.
                ir::Stmt::TlmFork(desc) => desc.args.iter().find_map(in_expr),
                ir::Stmt::TlmJoinAll(pending) => {
                    pending.iter().find_map(|p| p.args.iter().find_map(in_expr))
                }
                ir::Stmt::DutRead(_, _)
                | ir::Stmt::RecordInit(_, _)
                | ir::Stmt::AggregateInit(_)
                | ir::Stmt::CovReport(_)
                // Concurrent-check bodies are program-level schemas, not
                // per-instance method state — no transactor instance to find.
                | ir::Stmt::PropertyCheck(_)
                | ir::Stmt::CoverCheck(_)
                | ir::Stmt::CycleHandler(_)
                // A test-scope event channel is a run-function local, not
                // per-instance transactor state.
                | ir::Stmt::EventSubscribe { .. }
                | ir::Stmt::MethodHookSubscribe { .. }
                | ir::Stmt::EventEmit { .. }
                | ir::Stmt::ErrorIncrement
                | ir::Stmt::ProbeRelease(_) => None,
            };
            if found.is_some() {
                return found;
            }
        }
    }
    None
}

fn fill_transactor_state_instance_unchecked(func: &mut TbFunction, instance: &str) {
    fn fill_expr(e: &mut ir::Expr, instance: &str) {
        match e {
            ir::Expr::TransactorState { instance: i, .. }
            | ir::Expr::TransactorStateQueueQuery { instance: i, .. } => {
                debug_assert!(
                    i.is_empty() || i == instance,
                    "target-state instance already filled with a different name"
                );
                *i = instance.to_string();
            }
            ir::Expr::TransactorStateRecordField {
                instance: i,
                mid_indices,
                index,
                ..
            } => {
                debug_assert!(
                    i.is_empty() || i == instance,
                    "target-state instance already filled with a different name"
                );
                *i = instance.to_string();
                for (_, idx) in mid_indices {
                    fill_expr(idx, instance);
                }
                if let Some(idx) = index {
                    fill_expr(idx, instance);
                }
            }
            ir::Expr::Binary(_, a, b) => {
                fill_expr(a, instance);
                fill_expr(b, instance);
            }
            ir::Expr::Unary(_, a) => fill_expr(a, instance),
            ir::Expr::DynamicListQuery { target, .. } => fill_expr(target, instance),
            ir::Expr::BitSlice { target, .. } => fill_expr(target, instance),
            ir::Expr::BitSliceDyn { target, hi, lo } => {
                fill_expr(target, instance);
                fill_expr(hi, instance);
                fill_expr(lo, instance);
            }
            ir::Expr::PortSnapshotLane { index, .. } => fill_expr(index, instance),
            ir::Expr::Ternary(c, t, f) => {
                fill_expr(c, instance);
                fill_expr(t, instance);
                fill_expr(f, instance);
            }
            ir::Expr::WidthCast { inner, .. } => fill_expr(inner, instance),
            ir::Expr::ComponentIdle { n, .. } | ir::Expr::TransactorIdle { n, .. } => {
                fill_expr(n, instance)
            }
            ir::Expr::SeqIndex {
                index,
                inner_index,
                ..
            } => {
                fill_expr(index, instance);
                if let Some(inner) = inner_index {
                    fill_expr(inner, instance);
                }
            }
            ir::Expr::RecordField {
                mid_indices, index, ..
            } => {
                for (_, idx) in mid_indices {
                    fill_expr(idx, instance);
                }
                if let Some(idx) = index {
                    fill_expr(idx, instance);
                }
            }
            ir::Expr::CovHookParam {
                index: Some(idx), ..
            } => fill_expr(idx, instance),
            ir::Expr::ComponentVecElement {
                index, inner_index, ..
            }
            | ir::Expr::TbFieldVecElement {
                index, inner_index, ..
            } => {
                fill_expr(index, instance);
                if let Some(inner) = inner_index {
                    fill_expr(inner, instance);
                }
            }
            ir::Expr::Call(_, args) => {
                for a in args {
                    fill_expr(a, instance);
                }
            }
            ir::Expr::Literal { .. }
            | ir::Expr::StringLiteral(_)
            | ir::Expr::WideLiteral(_)
            | ir::Expr::Local(_)
            | ir::Expr::CycleCount
            | ir::Expr::ErrorCount
            | ir::Expr::Port(_)
            | ir::Expr::CovHookParam { index: None, .. }
            | ir::Expr::CovHookArg { .. }
            | ir::Expr::TbField(_)
            | ir::Expr::TemporalSlot { .. }
            | ir::Expr::TbQueueQuery { .. }
            | ir::Expr::ComponentField { .. }
            | ir::Expr::ComponentValue { .. }
            | ir::Expr::ScoreboardQuery { .. }
            | ir::Expr::ComponentQueueQuery { .. }
            | ir::Expr::SeqLen(_)
            | ir::Expr::RegRead { .. }
            | ir::Expr::CovBin { .. } => {}
        }
    }
    fn fill_term(t: &mut Terminator, instance: &str) {
        match t {
            Terminator::Branch(c, _, _) => fill_expr(c, instance),
            Terminator::WaitCycles(n, _, _) | Terminator::WaitCyclesSync(n, _) => {
                fill_expr(n, instance)
            }
            Terminator::WaitUntil { preds, .. } => {
                for p in preds {
                    fill_expr(&mut p.expr, instance);
                }
            }
            Terminator::WaitUntilTimeout { preds, cycles, .. } => {
                for p in preds {
                    fill_expr(&mut p.expr, instance);
                }
                fill_expr(cycles, instance);
            }
            Terminator::Fatal(args) => {
                for a in &mut args.args {
                    fill_expr(&mut a.expr, instance);
                }
            }
            // Randomize carries no `TransactorState` placeholders, and
            // never appears in a responder body (transactor-method
            // randomize is out of subset) — nothing to fill.
            Terminator::Randomize { .. }
            | Terminator::TbLifecycleCall { .. }
            | Terminator::Jump(_)
            | Terminator::WaitTimePs(_, _)
            | Terminator::Return => {}
        }
    }
    for block in &mut func.blocks {
        for s in &mut block.stmts {
            match s {
                ir::Stmt::TransactorStateWrite {
                    instance: i, value, ..
                }
                | ir::Stmt::TransactorStateQueuePush {
                    instance: i, value, ..
                } => {
                    debug_assert!(
                        i.is_empty() || i == instance,
                        "target-state-write instance already filled with a different name"
                    );
                    *i = instance.to_string();
                    fill_expr(value, instance);
                }
                ir::Stmt::TransactorStateRecordFieldWrite {
                    instance: i,
                    mid_indices,
                    index,
                    value,
                    ..
                } => {
                    debug_assert!(
                        i.is_empty() || i == instance,
                        "target-state-write instance already filled with a different name"
                    );
                    *i = instance.to_string();
                    for (_, idx) in mid_indices {
                        fill_expr(idx, instance);
                    }
                    if let Some(idx) = index {
                        fill_expr(idx, instance);
                    }
                    fill_expr(value, instance);
                }
                ir::Stmt::TransactorStateQueuePop { instance: i, .. } => {
                    debug_assert!(
                        i.is_empty() || i == instance,
                        "target-state-pop instance already filled with a different name"
                    );
                    *i = instance.to_string();
                }
                ir::Stmt::Assign(_, e)
                | ir::Stmt::DutWrite(_, e)
                | ir::Stmt::RecordRead { addr: e, .. } => fill_expr(e, instance),
                ir::Stmt::RecordWrite { addr, value, .. } => {
                    fill_expr(addr, instance);
                    fill_expr(value, instance);
                }
                ir::Stmt::RecordFieldWrite { value, .. }
                | ir::Stmt::RecordWriteCb { value, .. }
                | ir::Stmt::TbFieldWrite { value, .. }
                | ir::Stmt::TbQueuePush { value, .. } => fill_expr(value, instance),
                ir::Stmt::AssertCheck { cond, on_fail }
                | ir::Stmt::AssumeCheck { cond, on_fail } => {
                    fill_expr(cond, instance);
                    for a in &mut on_fail.args {
                        fill_expr(&mut a.expr, instance);
                    }
                }
                ir::Stmt::Log { args, .. } | ir::Stmt::FailDiag { args, .. } => {
                    for a in &mut args.args {
                        fill_expr(&mut a.expr, instance);
                    }
                }
                ir::Stmt::TransactorCall { call, .. }
                | ir::Stmt::TransactorSelfCall { call, .. } => fill_expr(call, instance),
                ir::Stmt::HelperCall { call } => fill_expr(call, instance),
                ir::Stmt::TestbenchCall { args, .. } => {
                    for arg in args {
                        fill_expr(arg, instance);
                    }
                }
                ir::Stmt::ScoreboardOp { op, .. } => match op {
                    ir::ScoreboardOp::QueuePush { value, .. }
                    | ir::ScoreboardOp::ScalarWrite { value, .. } => fill_expr(value, instance),
                    ir::ScoreboardOp::QueuePop { .. } => {}
                },
                ir::Stmt::ComponentFieldWrite { value, .. } => fill_expr(value, instance),
                ir::Stmt::ComponentVecElementWrite {
                    index,
                    inner_index,
                    value,
                    ..
                }
                | ir::Stmt::TbFieldVecElementWrite {
                    index,
                    inner_index,
                    value,
                    ..
                }
                | ir::Stmt::LocalVecElementWrite {
                    index,
                    inner_index,
                    value,
                    ..
                } => {
                    fill_expr(index, instance);
                    if let Some(inner) = inner_index {
                        fill_expr(inner, instance);
                    }
                    fill_expr(value, instance);
                }
                ir::Stmt::ComponentEmit { args, .. } => {
                    for a in args {
                        fill_expr(a, instance);
                    }
                }
                ir::Stmt::ComponentCall { args, .. } => {
                    for a in args {
                        fill_expr(a, instance);
                    }
                }
                ir::Stmt::SeqPush { value, .. } => fill_expr(value, instance),
                ir::Stmt::ComponentQueuePush { value, .. } => fill_expr(value, instance),
                ir::Stmt::ComponentQueuePop { .. }
                | ir::Stmt::ComponentInit { .. }
                | ir::Stmt::ComponentSubAssign { .. }
                | ir::Stmt::ComponentAssign { .. }
                | ir::Stmt::TbQueuePop { .. } => {}
                ir::Stmt::TlmFork(desc) => {
                    for a in &mut desc.args {
                        fill_expr(a, instance);
                    }
                }
                ir::Stmt::TlmJoinAll(pending) => {
                    for p in pending {
                        for a in &mut p.args {
                            fill_expr(a, instance);
                        }
                    }
                }
                ir::Stmt::DutRead(_, _)
                | ir::Stmt::RecordInit(_, _)
                | ir::Stmt::AggregateInit(_)
                | ir::Stmt::CovReport(_)
                // Concurrent-check bodies carry no transactor-state
                // placeholder to fill (see the finder above).
                | ir::Stmt::PropertyCheck(_)
                | ir::Stmt::CoverCheck(_)
                | ir::Stmt::CycleHandler(_)
                | ir::Stmt::EventSubscribe { .. }
                | ir::Stmt::MethodHookSubscribe { .. }
                | ir::Stmt::EventEmit { .. }
                | ir::Stmt::ErrorIncrement
                | ir::Stmt::ProbeRelease(_) => {}
            }
        }
        fill_term(&mut block.terminator, instance);
    }
}

/// Fill the placeholder bus-binding prefix
/// (`transactors::INITIATOR_BUS_PLACEHOLDER`) in an initiator-side BFM
/// method body with the real bus binding name (the arch-com §19.6 flat
/// prefix). The body was lowered before the test's `let helper = bind
/// <binding>` named the binding, so every `bus.<ch>.<sig>` access carries
/// a `PortRef` whose first path segment is the placeholder.
///
/// Idempotent under the same binding (re-filling with the identical name
/// is a no-op). The method bodies are shared per transactor TYPE, so a
/// second bind to a DIFFERENT binding returns the previously filled name
/// (`Err`) — the one-instance-per-type subset gate, mirroring
/// `fill_transactor_state_instance`.
/// Rewrite (or check, when `rewrite == false`) the placeholder bus prefix
/// of a single `PortRef`. Shared by `fill_initiator_bus_prefix` (function
/// bodies) and `fill_initiator_bus_prefix_expr` (schema-resident exprs
/// like a monitor cycle-handler's synthesized trigger). Returns the first
/// conflicting (already-rewritten-to-a-different-binding) prefix it sees
/// via `conflict`.
fn fill_visit_port(
    p: &mut crate::ir::PortRef,
    placeholder: &str,
    binding: &str,
    remap: &[((String, String), String)],
    rewrite: bool,
    conflict: &mut Option<String>,
) {
    let Some(selected) = p.deferred_bus_binding.clone() else {
        return;
    };
    if let crate::ir::DeferredBusBinding::Selected(selected) = selected {
        if selected != binding && conflict.is_none() {
            // The physical path may have collapsed through a remap, so compare
            // the retained logical binding rather than path segment zero.
            *conflict = Some(selected);
        }
        return;
    }
    if !rewrite {
        return;
    }

    // A 3-segment `[placeholder, channel, signal]` handshake path collapses
    // to the `bind ... with { ch.sig: "port" }` override when mapped;
    // otherwise rewrite the placeholder to the logical binding name.
    if p.port_path.len() == 3 {
        if let Some((_, port)) = remap
            .iter()
            .find(|((rch, rsig), _)| rch == &p.port_path[1] && rsig == &p.port_path[2])
        {
            p.port_path = vec![port.clone()];
            p.deferred_bus_binding =
                Some(crate::ir::DeferredBusBinding::Selected(binding.to_string()));
            return;
        }
    }
    if p.port_path.first().is_some_and(|seg| seg == placeholder) {
        p.port_path[0] = binding.to_string();
    }
    p.deferred_bus_binding = Some(crate::ir::DeferredBusBinding::Selected(binding.to_string()));
}

/// Recursively fill/check the placeholder bus prefix of every `PortRef`
/// inside an `Expr`. See `fill_visit_port`.
fn fill_visit_expr(
    e: &mut crate::ir::Expr,
    placeholder: &str,
    binding: &str,
    remap: &[((String, String), String)],
    rewrite: bool,
    conflict: &mut Option<String>,
) {
    use crate::ir::Expr;
    match e {
        Expr::Port(p) => fill_visit_port(p, placeholder, binding, remap, rewrite, conflict),
        Expr::Binary(_, a, b) => {
            fill_visit_expr(a, placeholder, binding, remap, rewrite, conflict);
            fill_visit_expr(b, placeholder, binding, remap, rewrite, conflict);
        }
        Expr::Unary(_, a)
        | Expr::BitSlice { target: a, .. }
        | Expr::WidthCast { inner: a, .. }
        | Expr::DynamicListQuery { target: a, .. }
        | Expr::ComponentIdle { n: a, .. }
        | Expr::TransactorIdle { n: a, .. } => {
            fill_visit_expr(a, placeholder, binding, remap, rewrite, conflict)
        }
        Expr::BitSliceDyn { target, hi, lo } => {
            fill_visit_expr(target, placeholder, binding, remap, rewrite, conflict);
            fill_visit_expr(hi, placeholder, binding, remap, rewrite, conflict);
            fill_visit_expr(lo, placeholder, binding, remap, rewrite, conflict);
        }
        Expr::PortSnapshotLane { port, index, .. } => {
            fill_visit_port(port, placeholder, binding, remap, rewrite, conflict);
            fill_visit_expr(index, placeholder, binding, remap, rewrite, conflict);
        }
        Expr::Ternary(c, t, f) => {
            fill_visit_expr(c, placeholder, binding, remap, rewrite, conflict);
            fill_visit_expr(t, placeholder, binding, remap, rewrite, conflict);
            fill_visit_expr(f, placeholder, binding, remap, rewrite, conflict);
        }
        Expr::Call(_, args) => {
            for a in args {
                fill_visit_expr(a, placeholder, binding, remap, rewrite, conflict);
            }
        }
        Expr::SeqIndex {
            index,
            inner_index,
            ..
        } => {
            fill_visit_expr(index, placeholder, binding, remap, rewrite, conflict);
            if let Some(inner) = inner_index {
                fill_visit_expr(inner, placeholder, binding, remap, rewrite, conflict);
            }
        }
        Expr::RecordField {
            mid_indices, index, ..
        } => {
            for (_, idx) in mid_indices {
                fill_visit_expr(idx, placeholder, binding, remap, rewrite, conflict);
            }
            if let Some(idx) = index {
                fill_visit_expr(idx, placeholder, binding, remap, rewrite, conflict);
            }
        }
        Expr::TransactorStateRecordField {
            mid_indices, index, ..
        } => {
            for (_, idx) in mid_indices {
                fill_visit_expr(idx, placeholder, binding, remap, rewrite, conflict);
            }
            if let Some(idx) = index {
                fill_visit_expr(idx, placeholder, binding, remap, rewrite, conflict);
            }
        }
        Expr::CovHookParam {
            index: Some(idx), ..
        } => fill_visit_expr(idx, placeholder, binding, remap, rewrite, conflict),
        Expr::ComponentVecElement {
            index, inner_index, ..
        }
        | Expr::TbFieldVecElement {
            index, inner_index, ..
        } => {
            fill_visit_expr(index, placeholder, binding, remap, rewrite, conflict);
            if let Some(inner) = inner_index {
                fill_visit_expr(inner, placeholder, binding, remap, rewrite, conflict);
            }
        }
        Expr::Literal { .. }
        | Expr::StringLiteral(_)
        | Expr::WideLiteral(_)
        | Expr::Local(_)
        | Expr::CycleCount
        | Expr::ErrorCount
        | Expr::CovHookParam { index: None, .. }
        | Expr::CovHookArg { .. }
        | Expr::TbField(_)
        | Expr::TemporalSlot { .. }
        | Expr::TbQueueQuery { .. }
        | Expr::TransactorState { .. }
        | Expr::TransactorStateQueueQuery { .. }
        | Expr::ComponentField { .. }
        | Expr::ComponentValue { .. }
        | Expr::ScoreboardQuery { .. }
        | Expr::ComponentQueueQuery { .. }
        | Expr::SeqLen(_)
        | Expr::RegRead { .. }
        | Expr::CovBin { .. } => {}
    }
}

#[allow(dead_code)]
fn retarget_transactor_self_calls(
    func: &mut TbFunction,
    source: TransactorId,
    target: TransactorId,
    functions: &HashMap<FunctionId, FunctionId>,
) {
    let mut rewrite_call = |nested: &mut ir::Expr| {
        if let ir::Expr::Call(
            ir::CallTarget::TransactorSelfMethod {
                transactor,
                function,
                ..
            },
            _,
        ) = nested
        {
            if *transactor == source {
                *transactor = target;
                if let Some(mapped) = functions.get(function) {
                    *function = *mapped;
                }
            }
        }
    };
    let mut rewrite_expr = |expr: &mut ir::Expr| {
        // `walk_expr_mut` visits descendants only, so rewrite the root call
        // first. A `TransactorSelfCall` stores this root expression directly.
        rewrite_call(expr);
        ir::visit::walk_expr_mut(expr, &mut rewrite_call);
    };
    for block in &mut func.blocks {
        for stmt in &mut block.stmts {
            ir::visit::visit_stmt_exprs_mut(stmt, &mut rewrite_expr);
        }
        ir::visit::visit_terminator_exprs_mut(&mut block.terminator, &mut rewrite_expr);
    }
}

#[derive(Clone)]
struct BoundInitiatorTemplate {
    schema: ir::TransactorSchema,
    functions: Vec<TbFunction>,
}

#[derive(Clone)]
struct BoundComponentTemplate {
    source: ir::ComponentId,
    schema: ir::ComponentSchema,
    functions: Vec<TbFunction>,
}

fn component_function_ids(schema: &ir::ComponentSchema) -> Vec<FunctionId> {
    let mut ids = schema
        .methods
        .iter()
        .map(|method| method.function)
        .chain(schema.on_handlers.iter().map(|handler| handler.function))
        .chain(
            schema
                .periodic_handlers
                .iter()
                .map(|handler| handler.function),
        )
        .chain(schema.cycle_handlers.iter().map(|handler| handler.function))
        .collect::<Vec<_>>();
    if let Some(watchdog) = &schema.watchdog {
        ids.push(watchdog.function);
    }
    ids
}

fn retarget_component_type(ty: &mut IrType, source: ir::ComponentId, target: ir::ComponentId) {
    match ty {
        IrType::Component(component) if *component == source => *component = target,
        IrType::Seq(elem) | IrType::FixedVec { elem, .. } => {
            retarget_component_type(elem, source, target)
        }
        _ => {}
    }
}

fn retarget_component_function(
    func: &mut TbFunction,
    source: ir::ComponentId,
    target: ir::ComponentId,
    function_ids: &HashMap<FunctionId, FunctionId>,
) {
    if let FunctionKind::ComponentMethod { component, .. } = &mut func.kind {
        if *component == source {
            *component = target;
        }
    }
    for param in &mut func.params {
        retarget_component_type(&mut param.ty, source, target);
    }
    for local in &mut func.locals {
        retarget_component_type(&mut local.ty, source, target);
    }
    for block in &mut func.blocks {
        for stmt in &mut block.stmts {
            match stmt {
                ir::Stmt::ComponentCall {
                    component,
                    function,
                    ..
                } => {
                    if *component == source {
                        *component = target;
                    }
                    if let Some(mapped) = function_ids.get(function) {
                        *function = *mapped;
                    }
                }
                ir::Stmt::ComponentInit { component, .. } if *component == source => {
                    *component = target;
                }
                ir::Stmt::EventSubscribe {
                    event: ir::EventChannelRef::Component { component, .. },
                    ..
                }
                | ir::Stmt::MethodHookSubscribe {
                    target: ir::MethodHookTarget::Component { component, .. },
                    ..
                } if *component == source => {
                    *component = target;
                }
                _ => {}
            }
        }
    }
}

/// Clone one bus-bound component schema and all of its callable bodies for an
/// additional concrete binding in the same test. Keeping a distinct typed
/// owner lets direct and common C++ layouts select the correct bus adapter
/// without baking one instance's binding into another instance's callables.
fn specialize_bound_component(
    prog: &mut TbProgram,
    template: &BoundComponentTemplate,
    test_name: &str,
    instance: &str,
) -> Result<ir::ComponentId, LowerError> {
    let source_id = template.source;
    let specialized_id = ir::ComponentId(prog.components.len() as u32);
    let mut schema = template.schema.clone();
    schema.name = format!("{}__{test_name}__{instance}", schema.name);
    let function_base = prog.functions.len() as u32;
    let old_ids = component_function_ids(&schema);
    let function_ids = old_ids
        .iter()
        .enumerate()
        .map(|(index, old)| (*old, FunctionId(function_base + index as u32)))
        .collect::<HashMap<_, _>>();

    for method in &mut schema.methods {
        method.function = function_ids[&method.function];
        for ty in &mut method.param_tys {
            retarget_component_type(ty, source_id, specialized_id);
        }
        if let Some(ty) = &mut method.ret_ty {
            retarget_component_type(ty, source_id, specialized_id);
        }
    }
    for handler in &mut schema.on_handlers {
        handler.function = function_ids[&handler.function];
    }
    for handler in &mut schema.periodic_handlers {
        handler.function = function_ids[&handler.function];
    }
    for handler in &mut schema.cycle_handlers {
        handler.function = function_ids[&handler.function];
    }
    if let Some(watchdog) = &mut schema.watchdog {
        watchdog.function = function_ids[&watchdog.function];
    }

    for old_id in old_ids {
        let mut func = template
            .functions
            .iter()
            .find(|func| func.id == old_id)
            .cloned()
            .ok_or_else(|| {
                LowerError::Invalid(format!(
                    "internal bound-component template `{}` is missing fn{}",
                    template.schema.name, old_id.0
                ))
            })?;
        func.id = function_ids[&old_id];
        func.name = format!(
            "{}__{test_name}__{instance}_fn{}",
            template.schema.name, old_id.0
        );
        retarget_component_function(&mut func, source_id, specialized_id, &function_ids);
        prog.functions.push(func);
    }
    prog.components.push(schema);
    Ok(specialized_id)
}

/// Clone one bound initiator schema and its method functions for an additional
/// concrete binding in the same test. Bodies retain logical bus ports and a
/// receiver-relative state placeholder; the emitted call site supplies both
/// instance-specific resources.
fn specialize_bound_initiator(
    prog: &mut TbProgram,
    template: &BoundInitiatorTemplate,
    instance: &str,
) -> Result<TransactorId, LowerError> {
    let specialized_id = TransactorId(prog.transactors.len() as u32);
    let mut schema = template.schema.clone();
    schema.emission_name = Some(format!("{}__{instance}", schema.name));
    let emission_name = schema.emission_name().to_string();
    let function_base = prog.functions.len() as u32;
    let function_ids = schema
        .methods
        .iter()
        .enumerate()
        .map(|(index, method)| (method.function, FunctionId(function_base + index as u32)))
        .collect::<HashMap<_, _>>();

    for method in &mut schema.methods {
        let mut func = template
            .functions
            .iter()
            .find(|func| func.id == method.function)
            .cloned()
            .ok_or_else(|| {
                LowerError::Invalid(format!(
                    "internal bound-initiator template `{}` is missing fn{}",
                    template.schema.name, method.function.0
                ))
            })?;
        let function_id = function_ids[&method.function];
        func.id = function_id;
        func.name = format!("{emission_name}_{}", method.name);
        let FunctionKind::TransactorBody {
            transactor: source,
            member,
            name,
        } = &func.kind
        else {
            return Err(LowerError::Invalid(format!(
                "internal bound-initiator template `{}` has non-transactor fn{}",
                template.schema.name, func.id.0
            )));
        };
        let source = *source;
        func.kind = FunctionKind::TransactorBody {
            transactor: specialized_id,
            member: *member,
            name: name.clone(),
        };
        retarget_transactor_self_calls(&mut func, source, specialized_id, &function_ids);
        prog.functions.push(func);
        method.function = function_id;
    }

    debug_assert!(schema.target_methods.is_empty());
    prog.transactors.push(schema);
    Ok(specialized_id)
}

#[allow(dead_code)]
fn fill_initiator_bus_prefix(
    func: &mut TbFunction,
    binding: &str,
    remap: &[((String, String), String)],
) -> Result<(), String> {
    use crate::ir::Stmt;
    let placeholder = transactors::INITIATOR_BUS_PLACEHOLDER;

    // Every PortRef carried by the body, whether at statement level
    // (`DutWrite`/`DutRead`), inside an expression (`Expr::Port` — bus
    // signal reads in wait predicates / assert conditions / format args
    // / DutWrite values), or in a terminator (a `Branch`/`WaitUntil`
    // condition reading a bus signal), prefixes its flat path with the
    // placeholder. A faithful fill must reach all of them — partial
    // coverage would leave a `bus_<ch>_<sig>` name with the wrong (still-
    // placeholder) prefix in the emitted C++.
    //
    // `run` walks every PortRef the body carries (statements + expressions
    // + terminators) via the shared `fill_visit_*` helpers, over both a
    // check pass (detect a prior fill to a DIFFERENT binding → the one-
    // instance-per-type gate) and the rewrite pass.
    let visit_port = fill_visit_port;
    let visit_expr = fill_visit_expr;
    let mut run = |rewrite: bool| -> Option<String> {
        let mut conflict = None;
        for block in &mut func.blocks {
            for s in &mut block.stmts {
                match s {
                    Stmt::DutWrite(p, e) => {
                        visit_port(p, placeholder, binding, remap, rewrite, &mut conflict);
                        visit_expr(e, placeholder, binding, remap, rewrite, &mut conflict);
                    }
                    Stmt::DutRead(_, p) | Stmt::ProbeRelease(p) => {
                        visit_port(p, placeholder, binding, remap, rewrite, &mut conflict)
                    }
                    Stmt::Assign(_, e)
                    | Stmt::RecordRead { addr: e, .. }
                    | Stmt::RecordFieldWrite { value: e, .. }
                    | Stmt::RecordWriteCb { value: e, .. }
                    | Stmt::TbFieldWrite { value: e, .. }
                    | Stmt::TbQueuePush { value: e, .. }
                    | Stmt::TransactorStateWrite { value: e, .. }
                    | Stmt::ComponentFieldWrite { value: e, .. } => {
                        visit_expr(e, placeholder, binding, remap, rewrite, &mut conflict)
                    }
                    Stmt::RecordWrite { addr, value, .. } => {
                        visit_expr(addr, placeholder, binding, remap, rewrite, &mut conflict);
                        visit_expr(value, placeholder, binding, remap, rewrite, &mut conflict);
                    }
                    Stmt::TransactorStateRecordFieldWrite {
                        mid_indices,
                        index,
                        value,
                        ..
                    } => {
                        for (_, idx) in mid_indices {
                            visit_expr(idx, placeholder, binding, remap, rewrite, &mut conflict);
                        }
                        if let Some(idx) = index {
                            visit_expr(idx, placeholder, binding, remap, rewrite, &mut conflict);
                        }
                        visit_expr(value, placeholder, binding, remap, rewrite, &mut conflict);
                    }
                    Stmt::ComponentVecElementWrite {
                        index,
                        inner_index,
                        value,
                        ..
                    }
                    | Stmt::TbFieldVecElementWrite {
                        index,
                        inner_index,
                        value,
                        ..
                    }
                    | Stmt::LocalVecElementWrite {
                        index,
                        inner_index,
                        value,
                        ..
                    } => {
                        visit_expr(index, placeholder, binding, remap, rewrite, &mut conflict);
                        if let Some(inner) = inner_index {
                            visit_expr(inner, placeholder, binding, remap, rewrite, &mut conflict);
                        }
                        visit_expr(value, placeholder, binding, remap, rewrite, &mut conflict);
                    }
                    Stmt::AssertCheck { cond, on_fail }
                    | Stmt::AssumeCheck { cond, on_fail } => {
                        visit_expr(cond, placeholder, binding, remap, rewrite, &mut conflict);
                        for a in &mut on_fail.args {
                            visit_expr(
                                &mut a.expr,
                                placeholder,
                                binding,
                                remap,
                                rewrite,
                                &mut conflict,
                            );
                        }
                    }
                    Stmt::Log { args, .. } | Stmt::FailDiag { args, .. } => {
                        for a in &mut args.args {
                            visit_expr(
                                &mut a.expr,
                                placeholder,
                                binding,
                                remap,
                                rewrite,
                                &mut conflict,
                            );
                        }
                    }
                    Stmt::TransactorCall { call, .. } | Stmt::TransactorSelfCall { call, .. } => {
                        visit_expr(call, placeholder, binding, remap, rewrite, &mut conflict)
                    }
                    Stmt::HelperCall { call } => {
                        visit_expr(call, placeholder, binding, remap, rewrite, &mut conflict)
                    }
                    Stmt::TestbenchCall { args, .. } => {
                        for arg in args {
                            visit_expr(arg, placeholder, binding, remap, rewrite, &mut conflict);
                        }
                    }
                    Stmt::ScoreboardOp { op, .. } => match op {
                        ir::ScoreboardOp::QueuePush { value, .. }
                        | ir::ScoreboardOp::ScalarWrite { value, .. } => {
                            visit_expr(value, placeholder, binding, remap, rewrite, &mut conflict)
                        }
                        ir::ScoreboardOp::QueuePop { .. } => {}
                    },
                    Stmt::ComponentEmit { args, .. } | Stmt::ComponentCall { args, .. } => {
                        for a in args {
                            visit_expr(a, placeholder, binding, remap, rewrite, &mut conflict);
                        }
                    }
                    Stmt::SeqPush { value, .. }
                    | Stmt::ComponentQueuePush { value, .. }
                    | Stmt::TransactorStateQueuePush { value, .. } => {
                        visit_expr(value, placeholder, binding, remap, rewrite, &mut conflict)
                    }
                    Stmt::ComponentQueuePop { .. }
                    | Stmt::ComponentInit { .. }
                    | Stmt::ComponentSubAssign { .. }
                    | Stmt::ComponentAssign { .. }
                    | Stmt::TransactorStateQueuePop { .. }
                    | Stmt::TbQueuePop { .. } => {}
                    Stmt::TlmFork(desc) => {
                        for a in &mut desc.args {
                            visit_expr(a, placeholder, binding, remap, rewrite, &mut conflict);
                        }
                    }
                    Stmt::TlmJoinAll(pending) => {
                        for p in pending {
                            for a in &mut p.args {
                                visit_expr(a, placeholder, binding, remap, rewrite, &mut conflict);
                            }
                        }
                    }
                    Stmt::RecordInit(_, _)
                    | Stmt::AggregateInit(_)
                    | Stmt::CovReport(_)
                    // A concurrent check registered inside an initiator
                    // BFM body would carry the placeholder bus prefix, but
                    // lowering only admits checks in test/run scope, where
                    // the binding is already concrete.
                    | Stmt::PropertyCheck(_)
                    | Stmt::CoverCheck(_)
                    | Stmt::CycleHandler(_)
                    | Stmt::EventSubscribe { .. }
                    | Stmt::MethodHookSubscribe { .. }
                    | Stmt::ErrorIncrement
                    | Stmt::EventEmit { .. } => {}
                }
            }
            match &mut block.terminator {
                Terminator::Branch(c, _, _) => {
                    visit_expr(c, placeholder, binding, remap, rewrite, &mut conflict)
                }
                Terminator::WaitCycles(n, _, _) | Terminator::WaitCyclesSync(n, _) => {
                    visit_expr(n, placeholder, binding, remap, rewrite, &mut conflict)
                }
                Terminator::WaitUntil { preds, .. } => {
                    for p in preds {
                        visit_expr(
                            &mut p.expr,
                            placeholder,
                            binding,
                            remap,
                            rewrite,
                            &mut conflict,
                        );
                    }
                }
                Terminator::WaitUntilTimeout { preds, cycles, .. } => {
                    for p in preds {
                        visit_expr(
                            &mut p.expr,
                            placeholder,
                            binding,
                            remap,
                            rewrite,
                            &mut conflict,
                        );
                    }
                    visit_expr(cycles, placeholder, binding, remap, rewrite, &mut conflict);
                }
                Terminator::Fatal(args) => {
                    for a in &mut args.args {
                        visit_expr(
                            &mut a.expr,
                            placeholder,
                            binding,
                            remap,
                            rewrite,
                            &mut conflict,
                        );
                    }
                }
                Terminator::Randomize { .. }
                | Terminator::TbLifecycleCall { .. }
                | Terminator::Jump(_)
                | Terminator::WaitTimePs(_, _)
                | Terminator::Return => {}
            }
        }
        conflict
    };
    // Check pass: a prior fill to a different binding is the multi-
    // instance gate. (Idempotent re-fill with the same binding is fine.)
    if let Some(prev) = run(false) {
        return Err(prev);
    }
    // Rewrite pass.
    run(true);
    Ok(())
}

#[cfg(test)]
mod dut_port_init_tests {
    use super::is_direct_dut_port_initializer;
    use crate::ast::{Expr, ExprKind, Ident};
    use crate::lexer::Span;

    fn sp() -> Span {
        Span::new(0, 0)
    }

    fn ident(name: &str) -> Expr {
        Expr::new(
            ExprKind::Ident(Ident {
                name: name.to_string(),
                span: sp(),
            }),
            sp(),
        )
    }

    fn field(target: Expr, name: &str) -> Expr {
        Expr::new(
            ExprKind::Field {
                target,
                name: Ident {
                    name: name.to_string(),
                    span: sp(),
                },
            },
            sp(),
        )
    }

    #[test]
    fn bare_dut_handle_is_not_a_port_initializer() {
        // A bare `dut` (no field/index/slice) must not be treated as a
        // direct port read; otherwise the untyped host-scalar fallback
        // would lower a whole DUT handle into a scalar cell instead of
        // yielding the clean `unsupported` diagnostic.
        assert!(!is_direct_dut_port_initializer(&ident("dut")));
    }

    #[test]
    fn dut_field_and_nested_accessor_are_port_initializers() {
        assert!(is_direct_dut_port_initializer(&field(ident("dut"), "port")));
        assert!(is_direct_dut_port_initializer(&field(
            field(ident("dut"), "bus"),
            "ready"
        )));
    }

    #[test]
    fn non_dut_root_is_not_a_port_initializer() {
        assert!(!is_direct_dut_port_initializer(&ident("other")));
        assert!(!is_direct_dut_port_initializer(&field(
            ident("other"),
            "port"
        )));
    }
}

#[cfg(test)]
mod time_literal_tests {
    use super::time_literal_to_ps;

    /// Largest value per unit whose picosecond conversion still fits in
    /// i64 (i64::MAX / factor), and the smallest rejected (one above).
    #[test]
    fn boundary_per_unit() {
        let cases = [
            ("ps", 9_223_372_036_854_775_807i64, 1i64),
            ("ns", 9_223_372_036_854_775, 1_000),
            ("us", 9_223_372_036_854, 1_000_000),
            ("ms", 9_223_372_036, 1_000_000_000),
            ("s", 9_223_372, 1_000_000_000_000),
        ];
        for (unit, max, factor) in cases {
            let ok = format!("{max}{unit}");
            assert_eq!(
                time_literal_to_ps(&ok),
                Ok(max.checked_mul(factor).unwrap()),
                "largest accepted value for {unit}"
            );
            // Smallest rejected: max+1 (for ps this overflows i64 itself,
            // so build the digit string from u64 instead).
            let over = format!("{}{unit}", (max as u64) + 1);
            let err = time_literal_to_ps(&over).expect_err("must reject");
            assert_eq!(
                err,
                format!("time literal `{over}` overflows the picosecond range (max {max}{unit})")
            );
        }
    }

    #[test]
    fn review_finding_repro_9300000s() {
        let err = time_literal_to_ps("9300000s").expect_err("must reject");
        assert_eq!(
            err,
            "time literal `9300000s` overflows the picosecond range (max 9223372s)"
        );
    }

    #[test]
    fn underscores_and_units_still_accepted() {
        assert_eq!(time_literal_to_ps("1_000ns"), Ok(1_000_000));
        assert_eq!(time_literal_to_ps("5ns"), Ok(5_000));
        assert!(time_literal_to_ps("5cycles").is_err());
    }
}
