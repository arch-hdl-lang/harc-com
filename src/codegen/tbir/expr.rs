//! TB-IR expression → C++ text.

use crate::codegen::emission::EmitError;
use crate::ir::{
    BinOp, CallTarget, Expr, FmtArg, FunctionId, PortRef, Stmt, TbFunction, UnOp, WidthCastKind,
};
use std::collections::{BTreeSet, HashMap};

#[derive(Clone, Debug)]
pub(super) struct TestbenchComponentRenderBinding {
    pub field: String,
    pub component: crate::ir::ComponentId,
    pub receiver: String,
}

#[derive(Clone, Debug)]
pub(super) struct TestbenchTransactorStateRenderBinding {
    pub field: String,
    pub transactor: crate::ir::TransactorId,
    pub receiver: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct BusSignalAdapterPlan {
    pub field: String,
    pub channel: String,
    pub signal: String,
    pub ty: crate::ir::IrType,
    pub symbol: String,
}

impl BusSignalAdapterPlan {
    pub fn matches(&self, field: &str, channel: &str, signal: &str) -> bool {
        self.field == field && self.channel == channel && self.signal == signal
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct TestbenchBusAdapterPlan {
    pub function: crate::ir::FunctionId,
    pub signals: Vec<BusSignalAdapterPlan>,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct BusAdapterRenderBindings<'a> {
    pub current: Option<&'a TestbenchBusAdapterPlan>,
    pub callables: &'a [TestbenchBusAdapterPlan],
}

#[derive(Clone, Copy, Debug)]
pub(super) struct RuntimeCellRenderBinding<'a> {
    pub plan: &'a crate::ir::passes::runtime_cells::RuntimeCellPlan,
    pub test: &'a crate::ir::TestSchema,
    pub receiver: &'a str,
}

impl<'a> RuntimeCellRenderBinding<'a> {
    fn test_cell(
        self,
        kind: &crate::ir::passes::runtime_cells::RuntimeCellKind,
    ) -> Result<&'a crate::ir::passes::runtime_cells::RuntimeCell, EmitError> {
        self.plan.find_for_test(self.test.id, kind).ok_or_else(|| {
            EmitError(format!(
                "tbir: test `{}` has no planned runtime cell {kind:?}",
                self.test.name
            ))
        })
    }

    pub fn require(
        self,
        kind: &crate::ir::passes::runtime_cells::RuntimeCellKind,
    ) -> Result<&'a str, EmitError> {
        self.test_cell(kind)?;
        Ok(self.receiver)
    }

    pub fn field(
        self,
        kind: &crate::ir::passes::runtime_cells::RuntimeCellKind,
    ) -> Result<String, EmitError> {
        Ok(format!(
            "{}.{}",
            self.receiver,
            self.test_cell(kind)?.symbol()
        ))
    }

    pub fn constraint_field(self, site: crate::ir::ConstraintRef) -> Result<String, EmitError> {
        let kind = crate::ir::passes::runtime_cells::RuntimeCellKind::ConstraintState { site };
        let cell = self
            .plan
            .find_for_test(self.test.id, &kind)
            .or_else(|| self.plan.find_for_testbench(self.test.testbench, &kind))
            .ok_or_else(|| {
                EmitError(format!(
                    "tbir: test `{}` has no planned constraint runtime cell c{}",
                    self.test.name, site.0
                ))
            })?;
        Ok(format!("{}.{}", self.receiver, cell.symbol()))
    }

    pub fn persistent_local(
        self,
        function: &TbFunction,
        local: crate::ir::LocalId,
    ) -> Result<String, EmitError> {
        let member = match function.kind {
            crate::ir::FunctionKind::TestBody { member, .. } => member,
            _ => {
                return Err(EmitError(format!(
                    "tbir: persistent local %{} belongs to non-test function `{}`",
                    local.0, function.name
                )))
            }
        };
        let kind =
            crate::ir::passes::runtime_cells::RuntimeCellKind::PersistentLocal { member, local };
        let cell = self
            .plan
            .find_for_test(self.test.id, &kind)
            .or_else(|| {
                self.plan.find_for_test(
                    self.test.id,
                    &crate::ir::passes::runtime_cells::RuntimeCellKind::LocalEventSubscribers {
                        member,
                        event: local,
                    },
                )
            })
            .ok_or_else(|| {
                EmitError(format!(
                    "tbir: test `{}` has no planned persistent local fn{} %{}",
                    self.test.name, function.id.0, local.0
                ))
            })?;
        Ok(format!("{}.{}", self.receiver, cell.symbol()))
    }

    pub fn test_hook(self, function: FunctionId) -> Result<String, EmitError> {
        let member = self
            .plan
            .cells()
            .iter()
            .find_map(|cell| match cell.kind() {
                crate::ir::passes::runtime_cells::RuntimeCellKind::TestHookClosure {
                    function: owner,
                    member,
                } if *owner == function => Some(member.clone()),
                _ => None,
            })
            .ok_or_else(|| {
                EmitError(format!(
                    "tbir: test `{}` has no planned callback body fn{}",
                    self.test.name, function.0
                ))
            })?;
        let kind =
            crate::ir::passes::runtime_cells::RuntimeCellKind::TestHookClosure { function, member };
        let planned = match &kind {
            crate::ir::passes::runtime_cells::RuntimeCellKind::TestHookClosure {
                member:
                    crate::ir::TestHookMember::EventSubscription(_)
                    | crate::ir::TestHookMember::MethodSubscription(_)
                    | crate::ir::TestHookMember::StatementCycle(_),
                ..
            } => self.plan.find_for_test(self.test.id, &kind),
            _ => self.plan.find_for_testbench(self.test.testbench, &kind),
        };
        let planned = planned.ok_or_else(|| {
            EmitError(format!(
                "tbir: test `{}` has no planned callback body fn{}",
                self.test.name, function.0
            ))
        })?;
        Ok(format!("{}.{}", self.receiver, planned.symbol()))
    }

    pub fn testbench_field(
        self,
        kind: &crate::ir::passes::runtime_cells::RuntimeCellKind,
    ) -> Result<String, EmitError> {
        let cell = self
            .plan
            .find_for_testbench(self.test.testbench, kind)
            .ok_or_else(|| {
                EmitError(format!(
                    "tbir: test `{}` has no planned testbench runtime cell {kind:?}",
                    self.test.name
                ))
            })?;
        Ok(format!("{}.{}", self.receiver, cell.symbol()))
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct CallableRenderBindings<'a> {
    /// Explicit suite runtime parameter for out-of-line common callables.
    pub run_context: Option<&'a str>,
    /// Explicit DUT receiver for common callables. Self-contained emission
    /// may retain its lexical `dut` binding, while common code must name the
    /// run-owned receiver deliberately.
    pub dut_receiver: Option<&'a str>,
    /// Explicit component receiver substitution for bodies rendered outside
    /// their lexical `self` scope.
    pub self_receiver: Option<&'a str>,
    /// Concrete per-test schema used while rendering a canonical testbench
    /// method into a self-contained test body.
    pub testbench_owner: Option<crate::ir::TestbenchId>,
    /// Explicit receiver for record-valued testbench-field locals.
    pub testbench_receiver: Option<&'a str>,
    /// Concrete per-test adapter for `PortOrigin::BoundBus` references in a
    /// reusable component/transactor body.
    pub bound_bus: Option<&'a crate::ir::BusBindingSchema>,
    /// Canonical logical-field adapters for an out-of-line reusable
    /// testbench method. Common emission must resolve bus-relative ports from
    /// this closed plan instead of selecting an arbitrary implementation.
    pub testbench_bus_bindings: Option<&'a [crate::ir::BusBindingSchema]>,
    /// Logical signal adapters used by a shared reusable method and by its
    /// callers. Each capsule supplies physical DUT members explicitly.
    pub bus_adapters: Option<BusAdapterRenderBindings<'a>>,
    /// The current test's ordered clock bindings for a canonical callable
    /// containing a clock-qualified wait.
    pub clocks: Option<&'a [crate::ir::ClockSpec]>,
    /// Scheduler slot owned by the coroutine currently rendering this body.
    /// Nested blocking bus calls suspend this slot instead of advancing the
    /// DUT from an actor worker.
    pub actor_slot: Option<&'a str>,
    /// Canonical testbench component members passed as explicit receivers to
    /// an out-of-line common method.
    pub testbench_components: Option<&'a [TestbenchComponentRenderBinding]>,
    /// Per-instance transactor state passed explicitly to an out-of-line
    /// common testbench method.
    pub testbench_transactor_states: Option<&'a [TestbenchTransactorStateRenderBinding]>,
    /// Explicit testcase-owned persistent-cell block for statement callbacks.
    pub runtime_cells: Option<RuntimeCellRenderBinding<'a>>,
    /// Persistent callbacks in a common capsule capture only the run-owned
    /// state and context, never coroutine-local aliases.
    pub durable_callbacks: bool,
}

/// Per-function emission context: the function (for diagnostics), the
/// emitted local names, and the `--sv` packed-lane width table
/// (`EmitOpts::vec_lane_widths`) that routes `dut.<port>[i]` lane
/// accesses through `harc_rt::harc_vec_lane_*<W>` (v1's
/// `dut_packed_lane` split).
#[derive(Clone, Copy)]
pub(super) struct ECx<'a> {
    pub func: &'a TbFunction,
    pub names: &'a [String],
    pub lanes: &'a HashMap<String, u32>,
    /// The whole program, for schema-driven type lookups —
    /// `expr_is_signed` resolves record fields, `_tb` scalar fields,
    /// transactor state, and component fields through it so `sint`
    /// host state gets an arithmetic `>>` (#524 adversarial-review
    /// finding 6 + residual). `None` only in contexts that are
    /// scalar-only by construction (pure helpers).
    pub prog: Option<&'a crate::ir::TbProgram>,
    /// Simple name of the DUT type (`CpuPipe`). Used to form a
    /// Verilator-mangled probe accessor in self-contained emission. Common
    /// emission takes the DUT type and probe identity from `dut_access`.
    /// Empty (`""`) only in callable contexts that cannot access the DUT.
    pub dut_type: &'a str,
    /// Immutable verified DUT/probe access plan. Common emission requires it
    /// for every direct DUT access so probe identity is resolved by ProbeId,
    /// never reconstructed from a source spelling.
    pub dut_access: Option<&'a crate::ir::passes::dut_access::DutAccessPlan>,
    /// When `Some`, a `ComponentField`/`ComponentIdle` with a `SelfField`
    /// base renders against this instance path instead of the literal
    /// `self`. Used when a watchdog/periodic clause expr (lowered in the
    /// component-self context) is emitted inside a per-instance
    /// `_checkers` closure, which has no `self` in scope.
    pub bindings: CallableRenderBindings<'a>,
    /// Component-instance context for `tlm_call` trace events emitted by
    /// a bus-call edge inside this body (v1's
    /// `current_component_instance`). Empty (`""`) at test-run scope; the
    /// responder-instance name (`"target"`) when emitting a bound-to
    /// target responder body, so a downstream forwarded `back.read(...)`
    /// initiator trace event carries the same `component` field v1
    /// records. Most ECx sites can never host such an edge and leave it
    /// `""`.
    pub trace_component: &'a str,
    /// State-receiver name (#494 P1b) for empty-instance
    /// `TransactorState`/`TransactorStateWrite` nodes inside a type-shared
    /// stateful-transactor method body. `Some("self_state")` while
    /// emitting such a body so `self.<field>` renders against the
    /// per-instance struct the caller passed by reference; `None`
    /// everywhere else (an empty instance is then a lowering/pass bug).
    pub state_receiver: Option<&'a str>,
    /// Widths of the current concurrent check's temporal latch slots.
    /// Empty outside property/cover emission.
    pub temporal_widths: &'a [Option<u32>],
    /// Explicit previous-value field prefix for the current concurrent check.
    pub temporal_cell_prefix: Option<&'a str>,
    /// `Some` only while emitting the common-object layout. Every tseq call
    /// then targets its externally linked `harc_tseq_*` symbol; membership
    /// means the callee's verified body needs the explicit per-run context.
    pub common_contextual_tseqs: Option<&'a BTreeSet<FunctionId>>,
}

/// C++ symbol for a lowered pure-helper function. Prefixed so a HARC
/// helper name can never collide with scaffolding identifiers or C++
/// keywords.
pub(super) fn helper_cpp_name(name: &str) -> String {
    format!("harc_helper_{name}")
}

pub(super) fn tseq_cpp_name(name: &str) -> String {
    format!("harc_tseq_{name}")
}

/// C-escape a string for placement inside a C++ string literal.
pub(super) fn escape_c(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\r' => out.push_str("\\r"),
            other => out.push(other),
        }
    }
    out
}

/// Resolve one verified DUT signal against the current callable's typed DUT
/// receiver. The immutable access plan owns the emitted path spelling,
/// including flattened bundle members and aggregate member paths. Lane
/// handling remains per call site (`port_read` and `func.rs`).
///
/// For a `PortAccess::Probe`/`Force` reference, the signal is NOT a
/// top-level DUT port but a DUT-internal value surfaced through the SV
/// `bind` stub: it routes through `dut->rootp-><DutType>__DOT__
/// harc_probes__DOT__<name>` (the read-side accessor; force probes
/// additionally carry `_drv`/`_en` siblings handled in `func.rs`).
/// Mirrors v1's `Emitter::probes` lowering. See docs/probe-signals.md.
pub(super) fn port_signal(cx: &ECx<'_>, p: &PortRef) -> Result<String, EmitError> {
    match p.access {
        crate::ir::PortAccess::Port => {
            let bus_binding = match &p.origin {
                crate::ir::PortOrigin::Dut => None,
                crate::ir::PortOrigin::BusBinding { binding, field } => {
                    if let Some((channel, signal)) = bus_port_logical_signal(p, field) {
                        if let Some(symbol) = bus_adapter_signal(cx, field, channel, signal) {
                            return Ok(symbol.to_string());
                        }
                    }
                    let planned = cx.bindings.testbench_bus_bindings.and_then(|bindings| {
                        bindings.iter().find(|candidate| candidate.field == *field)
                    });
                    let resolved = if planned.is_some() {
                        planned
                    } else {
                        let owner = owner_tb(cx).ok_or_else(|| {
                            EmitError(format!(
                                "tbir: bus-bound port in {} has no owning testbench or planned adapter",
                                cx.func.name
                            ))
                        })?;
                        let by_field = owner
                            .bus_bindings
                            .iter()
                            .find(|candidate| candidate.field == *field);
                        if matches!(
                            cx.func.kind,
                            crate::ir::FunctionKind::TestbenchMethod { .. }
                        ) {
                            by_field
                        } else {
                            owner
                                .bus_bindings
                                .get(binding.index())
                                .filter(|candidate| candidate.field == *field)
                        }
                    };
                    Some(resolved.ok_or_else(|| {
                        EmitError(format!(
                            "tbir: bus-bound port in {} references missing typed binding `{field}` (bb{})",
                            cx.func.name, binding.0
                        ))
                    })?)
                }
                crate::ir::PortOrigin::BoundBus => {
                    if let Some((channel, signal)) = bound_bus_logical_signal(p) {
                        if let Some(symbol) = bus_adapter_signal(cx, "bus", channel, signal) {
                            return Ok(symbol.to_string());
                        }
                    }
                    Some(cx.bindings.bound_bus.ok_or_else(|| {
                        EmitError(format!(
                            "tbir: bound-bus port in {} has no callable bus adapter",
                            cx.func.name
                        ))
                    })?)
                }
            };
            if let Some(binding) = bus_binding {
                let receiver = match (cx.bindings.dut_receiver, cx.dut_access) {
                    (Some(receiver), _) => receiver,
                    (None, None) => "dut",
                    (None, Some(_)) => {
                        return Err(EmitError(format!(
                            "tbir: bus-bound DUT access in {} has no typed receiver binding",
                            cx.func.name
                        )))
                    }
                };
                let logical = match p.port_path.as_slice() {
                    [only] if only != &binding.field && only != "bus" => only.clone(),
                    [_, channel, signal] => binding.wire_name(channel, signal),
                    [_, tail @ ..] if !tail.is_empty() => {
                        format!("{}_{}", binding.field, tail.join("_"))
                    }
                    _ => {
                        return Err(EmitError(format!(
                            "tbir: bus-bound port in {} has an empty logical path",
                            cx.func.name
                        )))
                    }
                };
                return Ok(format!("{receiver}->{logical}"));
            }
            let receiver = port_dut_receiver(cx, p)?;
            let resolved = cx
                .dut_access
                .map(|plan| plan.resolve(p))
                .transpose()
                .map_err(|error| EmitError(format!("tbir: {error}")))?;
            let (path, aggregate) = resolved
                .map(|access| (access.path(), access.aggregate()))
                .unwrap_or((&p.port_path, p.aggregate_path));
            let sep = if aggregate { "." } else { "_" };
            Ok(format!("{receiver}->{}", path.join(sep)))
        }
        crate::ir::PortAccess::Probe | crate::ir::PortAccess::Force => {
            let receiver = port_dut_receiver(cx, p)?;
            Ok(format!(
                "{receiver}->rootp->{}",
                probe_read_accessor(cx, p)?
            ))
        }
    }
}

fn bus_port_logical_signal<'a>(port: &'a PortRef, field: &str) -> Option<(&'a str, &'a str)> {
    match port.port_path.as_slice() {
        [root, channel, signal] if root == field => Some((channel, signal)),
        [root, signal] if root == field => Some(("", signal)),
        [signal] => Some(("", signal)),
        _ => None,
    }
}

fn bound_bus_logical_signal(port: &PortRef) -> Option<(&str, &str)> {
    match port.port_path.as_slice() {
        [root, channel, signal] if root == "bus" => Some((channel, signal)),
        [root, signal] if root == "bus" => Some(("", signal)),
        [signal] => Some(("", signal)),
        _ => None,
    }
}

pub(super) fn bus_adapter_signal<'a>(
    cx: &'a ECx<'_>,
    field: &str,
    channel: &str,
    signal: &str,
) -> Option<&'a str> {
    cx.bindings
        .bus_adapters?
        .current?
        .signals
        .iter()
        .find(|candidate| candidate.matches(field, channel, signal))
        .map(|candidate| candidate.symbol.as_str())
}

pub(super) fn dut_receiver<'a>(cx: &'a ECx<'_>) -> Result<&'a str, EmitError> {
    if let Some(receiver) = cx.bindings.dut_receiver {
        return Ok(receiver);
    }
    if cx.dut_access.is_none() && !cx.dut_type.is_empty() {
        return Ok("dut");
    }
    Err(EmitError(format!(
        "tbir: DUT access in {} has no typed receiver binding",
        cx.func.name
    )))
}

fn port_dut_receiver(cx: &ECx<'_>, port: &PortRef) -> Result<String, EmitError> {
    let Some(prog) = cx.prog else {
        return dut_receiver(cx).map(str::to_string);
    };
    match cx.func.kind {
        crate::ir::FunctionKind::TestbenchMethod {
            testbench, method, ..
        } => {
            let schema = prog.testbench_types.get(testbench.index()).ok_or_else(|| {
                EmitError(format!(
                    "tbir: DUT access in {} references missing testbench type tbt{}",
                    cx.func.name, testbench.0
                ))
            })?;
            let method = schema.methods.get(method.index()).ok_or_else(|| {
                EmitError(format!(
                    "tbir: DUT access in {} references missing testbench method tbm{}",
                    cx.func.name, method.0
                ))
            })?;
            if let Some((index, _)) = method
                .param_names
                .iter()
                .zip(&method.module_param_types)
                .enumerate()
                .find(|(_, (name, module))| *name == &port.testbench_field && module.is_some())
            {
                return cx.names.get(index).cloned().ok_or_else(|| {
                    EmitError(format!(
                        "tbir: DUT access in {} references missing module parameter {}",
                        cx.func.name,
                        index + 1
                    ))
                });
            }
        }
        crate::ir::FunctionKind::ComponentMethod { component, .. } => {
            let schema = prog.components.get(component.index()).ok_or_else(|| {
                EmitError(format!(
                    "tbir: DUT access in {} references missing component c{}",
                    cx.func.name, component.0
                ))
            })?;
            if schema.fields.iter().any(|field| {
                field.name == port.testbench_field
                    && matches!(field.kind, crate::ir::ComponentFieldKind::Dut { .. })
            }) {
                let receiver = cx.bindings.self_receiver.ok_or_else(|| {
                    EmitError(format!(
                        "tbir: component DUT access in {} has no typed component receiver",
                        cx.func.name
                    ))
                })?;
                return Ok(format!("{receiver}.{}", port.testbench_field));
            }
        }
        _ => {}
    }
    dut_receiver(cx).map(str::to_string)
}

/// Resolve a local through its typed testbench-field provenance. Ordinary
/// locals retain their generated name; synthetic record-field locals use the
/// explicit receiver supplied by the callable renderer.
pub(super) fn local_cpp_name(cx: &ECx<'_>, local: crate::ir::LocalId) -> Result<String, EmitError> {
    let name = cx.names.get(local.index()).cloned().ok_or_else(|| {
        EmitError(format!(
            "tbir: dangling local %{} in {}",
            local.0, cx.func.name
        ))
    })?;
    let Some(binding) = cx
        .func
        .testbench_record_locals
        .iter()
        .find(|binding| binding.local == local)
    else {
        return Ok(name);
    };
    match cx.bindings.testbench_receiver {
        Some(receiver) => Ok(format!("{receiver}.{}", binding.field)),
        None => Err(EmitError(format!(
            "tbir: testbench field local %{} `{}` in {} has no typed testbench receiver",
            local.0, binding.field, cx.func.name
        ))),
    }
}

pub(super) fn local_ir_type<'a>(
    cx: &'a ECx<'_>,
    local: crate::ir::LocalId,
) -> Option<&'a crate::ir::IrType> {
    let declared = &cx.func.locals.get(local.index())?.ty;
    if matches!(declared, crate::ir::IrType::Unknown) {
        cx.dut_access
            .and_then(|plan| plan.inferred_local_type(cx.func.id, local))
            .or(Some(declared))
    } else {
        Some(declared)
    }
}

pub(super) fn required_testbench_receiver<'a>(
    cx: &'a ECx<'_>,
    what: &str,
) -> Result<&'a str, EmitError> {
    cx.bindings.testbench_receiver.ok_or_else(|| {
        EmitError(format!(
            "tbir: {what} in {} has no typed testbench receiver",
            cx.func.name
        ))
    })
}

/// Verilator-mangled read-side accessor for a probe (`<DutType>__DOT__
/// harc_probes__DOT__<name>`). `name` is the single-segment probe name
/// in `port_path`. Matches `crate::codegen::sv_stub::mangled_accessor`.
pub(super) fn probe_read_accessor(cx: &ECx<'_>, p: &PortRef) -> Result<String, EmitError> {
    let (dut_type, probe_name) = match cx.dut_access {
        Some(plan) => (
            plan.dut_type(),
            plan.probe_for_port(p)
                .map_err(|error| EmitError(format!("tbir: {error}")))?
                .name(),
        ),
        None => (
            cx.dut_type,
            p.port_path.first().map(String::as_str).ok_or_else(|| {
                EmitError(format!(
                    "tbir: probe access in {} has an empty path",
                    cx.func.name
                ))
            })?,
        ),
    };
    Ok(crate::codegen::sv_stub::mangled_accessor(
        dut_type, probe_name,
    ))
}

pub(super) fn port_read(cx: &ECx<'_>, p: &PortRef) -> Result<String, EmitError> {
    if cx.func.sv_assignments.is_some() {
        let expr = Expr::Port(p.clone());
        let ty = port_value_type(cx,p)?;
        let typed = crate::ir::integer_semantics::resolve(&expr, &|_| ty.clone(), None)
            .map_err(|e| EmitError(e.to_string()))?;
        return super::sv_integer::render_sink(&typed, &|leaf| sv_leaf_cpp(cx,leaf));
    }
    let sig = port_signal(cx, p)?;
    let resolved_type = port_value_type(cx, p)?;
    Ok(match &p.lane {
        None => match resolved_type {
            Some(crate::ir::IrType::Bool) => {
                format!("(harc_rt::harc_read({sig}) != 0)")
            }
            Some(crate::ir::IrType::SInt(Some(width))) if width <= 64 => format!(
                "static_cast<int64_t>(harc_rt::harc_sext_u128(static_cast<_harc_u128>(harc_rt::harc_read({sig})), {width}, 64))"
            ),
            Some(crate::ir::IrType::SInt(Some(width))) if width <= 128 => format!(
                "harc_rt::harc_sext_u128(static_cast<_harc_u128>(harc_rt::harc_read({sig})), {width}, 128)"
            ),
            _ => format!("harc_rt::harc_read({sig})"),
        },
        // Packed multi-lane port: bit-extract through the runtime
        // helper. True unpacked-array port: raw subscript (correct on
        // both backends; v1 emits the same, with no harc_read wrap).
        // The lane index is a constant literal or a runtime expression —
        // v1's `dut_packed_lane` re-renders an arbitrary `&Expr` here.
        Some(lane) => {
            let idx = lane_index_cpp(cx, lane)?;
            let lane = match lane_width(cx, p) {
                Some(w) => {
                    format!("harc_rt::harc_vec_lane_read<{w}>({sig}, (std::size_t)({idx}))")
                }
                None => format!("{sig}[{idx}]"),
            };
            match resolved_type {
                Some(crate::ir::IrType::Bool) => format!("(({lane}) != 0)"),
                Some(crate::ir::IrType::SInt(Some(width))) if width <= 64 => format!(
                    "static_cast<int64_t>(harc_rt::harc_sext_u128(static_cast<_harc_u128>({lane}), {width}, 64))"
                ),
                _ => lane,
            }
        }
    })
}

/// Render a lane index: a constant folds to its literal, a runtime index
/// lowers like any other IR value expression.
pub(super) fn lane_index_cpp(
    cx: &ECx<'_>,
    lane: &crate::ir::LaneIndex,
) -> Result<String, EmitError> {
    match lane {
        crate::ir::LaneIndex::Const(c) => Ok(c.to_string()),
        crate::ir::LaneIndex::Var(e) => expr_cpp(cx, e),
    }
}

/// Lane width when the port is in the packed-lane table (single-
/// segment DUT ports only — the table is keyed by top-level names).
pub(super) fn lane_width(cx: &ECx<'_>, p: &PortRef) -> Option<u32> {
    if matches!(p.origin, crate::ir::PortOrigin::Dut) {
        if let Some(plan) = cx.dut_access {
            return plan.resolve(p).ok()?.packed_lane_width();
        }
    }
    match p.port_path.as_slice() {
        [name] => cx.lanes.get(name).copied(),
        _ => None,
    }
}

pub(super) fn port_value_type<'a>(
    cx: &'a ECx<'_>,
    p: &'a PortRef,
) -> Result<Option<crate::ir::IrType>, EmitError> {
    if matches!(p.origin, crate::ir::PortOrigin::Dut) {
        if let Some(plan) = cx.dut_access {
            return plan
                .resolve(p)
                .map(|entry| entry.value_type_for(p))
                .map_err(|error| EmitError(format!("tbir: {error}")));
        }
    }
    Ok(p.value_type.clone())
}

/// Resolve the C++ receiver for a transactor-state access. A non-empty source
/// instance (`a.calls`) maps through the owning testbench's explicit storage
/// table when collision hygiene renamed its object. An EMPTY instance is a
/// type-shared method-body placeholder (#494 P1b) and renders against the
/// per-call state receiver (`self_state`); reaching an empty instance with no
/// receiver in scope means a lowering/pass bug left a placeholder unbound.
pub(super) fn resolve_state_instance(cx: &ECx<'_>, instance: &str) -> Result<String, EmitError> {
    // A concrete emission context is authoritative. Shared target-responder
    // bodies are rendered once per actor; even malformed/pass-mutated IR that
    // retained a stale non-empty name must not alias another actor's state.
    if let Some(receiver) = cx.state_receiver {
        return Ok(receiver.to_string());
    }
    if !instance.is_empty() {
        if let Some(binding) = cx
            .bindings
            .testbench_transactor_states
            .and_then(|bindings| bindings.iter().find(|binding| binding.field == instance))
        {
            return Ok(binding.receiver.clone());
        }
        if let Some(storage) = owner_tb(cx).and_then(|tb| {
            tb.unbound_state_actors
                .iter()
                .find(|actor| actor.field == instance)
                .map(|actor| actor.storage.clone())
        }) {
            return Ok(storage);
        }
        return Ok(instance.to_string());
    }
    Err(EmitError(format!(
        "tbir: empty-instance transactor-state access in {} with no state receiver \
             in scope (unfilled placeholder — lowering/pass bug)",
        cx.func.name
    )))
}

thread_local! {
    /// Set while rendering the receiver of a `Trunc` to at most 64 bits:
    /// only the low bits of a `+ - *` chain are observed there, and those
    /// depend only on the operands' low bits, so the ARCH result-carrier
    /// promotion (`arch_arithmetic_cpp`) is unnecessary. This keeps a
    /// wrapping `u64 +% x` a plain 64-bit add. Cleared for any subtree
    /// that is not itself `+ - *` (a quotient, shift or comparison sees
    /// the full value).
    static LOW_BITS_ONLY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Run `f` with `LOW_BITS_ONLY` set to `on`, restoring the previous value.
fn with_low_bits_only<T>(on: bool, f: impl FnOnce() -> T) -> T {
    let prev = LOW_BITS_ONLY.with(|c| c.replace(on));
    let out = f();
    LOW_BITS_ONLY.with(|c| c.set(prev));
    out
}

fn low_bits_only() -> bool {
    LOW_BITS_ONLY.with(std::cell::Cell::get)
}

/// Render an IR expression.
pub(super) fn expr_cpp(cx: &ECx<'_>, e: &Expr) -> Result<String, EmitError> {
    if low_bits_only() && !matches!(e, Expr::Binary(BinOp::Add | BinOp::Sub | BinOp::Mul, ..)) {
        return with_low_bits_only(false, || expr_cpp_node(cx, e));
    }
    expr_cpp_node(cx, e)
}

fn expr_cpp_node(cx: &ECx<'_>, e: &Expr) -> Result<String, EmitError> {
    Ok(match e {
        Expr::Literal { value, ty } => match ty {
            crate::ir::IrType::SInt(_) => signed_literal_cpp(*value),
            // Keep unsigned file-scope constants at uint64_t rank so C++
            // applies the same usual-arithmetic conversions as v1.
            crate::ir::IrType::UInt(_) => format!("((uint64_t)({value}))"),
            _ => format!("{value}"),
        },
        Expr::StringLiteral(value) => crate::codegen::source_transform::string_value_literal_cpp(value),
        // The framework-provided cycle counter — emitted as the in-scope
        // `cycle_count` (a captured `ctx.cycle_count` reference), matching
        // v1's bare-ident emission of `cycle_count`.
        Expr::CycleCount => "(uint64_t)cycle_count".to_string(),
        // The framework error counter. Use the context member directly so
        // source locals named `errors` cannot shadow assertion accounting.
        Expr::ErrorCount => "ctx.errors".to_string(),
        Expr::WideLiteral(words) => wide_literal_cpp(words),
        Expr::Local(l) => local_cpp_name(cx, *l)?,
        Expr::Port(p) => port_read(cx, p)?,
        // Record-field read on a record-typed local: `t.tag`. The
        // lowering validated the field against the schema.
        Expr::RecordField {
            local,
            field,
            path,
            mid_indices,
            index,
        } => {
            let name = local_cpp_name(cx, *local)?;
            record_access_cpp(cx, &name, field, path, mid_indices, index.as_deref())?
        }
        // Register-level frontdoor read in a general expression position
        // (assert condition / format arg). v1's inline assignment-
        // expression: RW/RO does the bus read AND predicts the mirror in
        // one expression (`(regs.NAME = <Helper>_read(off))`); WO serves
        // from the mirror cell. The `read` lambda is a plain C++ call —
        // not the bus wire protocol — so this is a legitimate value.
        Expr::RegRead {
            mirror,
            helper_ty,
            field,
            offset,
            reads_bus,
        } => {
            let name = cx.names.get(mirror.index()).cloned().ok_or_else(|| {
                EmitError(format!(
                    "tbir: dangling mirror local %{} in {}",
                    mirror.0, cx.func.name
                ))
            })?;
            if *reads_bus {
                let prog = cx.prog.ok_or_else(|| {
                    EmitError(format!(
                        "tbir: register read in {} has no program type catalog",
                        cx.func.name
                    ))
                })?;
                let local = cx.func.locals.get(mirror.index()).ok_or_else(|| {
                    EmitError(format!(
                        "tbir: register read in {} references missing mirror local %{}",
                        cx.func.name, mirror.0
                    ))
                })?;
                let owner = owner_tb(cx).ok_or_else(|| {
                    EmitError(format!(
                        "tbir: register read through `{helper_ty}` in {} has no owning testbench",
                        cx.func.name
                    ))
                })?;
                let helper_field = owner
                    .regblock_bindings
                    .iter()
                    .find(|binding| binding.field == local.name)
                    .map(|binding| binding.helper_field.as_str())
                    .or_else(|| {
                        owner
                            .addrmap_mirror_helpers
                            .iter()
                            .find(|(field, _)| (*field) == local.name)
                            .map(|(_, helper)| helper.as_str())
                    })
                    .ok_or_else(|| {
                        EmitError(format!(
                            "tbir: register read in {} has no binding for mirror `{}`",
                            cx.func.name, local.name
                        ))
                    })?;
                let (transactor, schema) = prog
                    .transactors
                    .iter()
                    .enumerate()
                    .find(|(_, schema)| schema.name == *helper_ty)
                    .ok_or_else(|| {
                        EmitError(format!(
                            "tbir: register read in {} references missing helper `{helper_ty}`",
                            cx.func.name
                        ))
                    })?;
                let method = schema.method("read").ok_or_else(|| {
                    EmitError(format!(
                        "tbir: register read in {} references helper `{helper_ty}` without `read`",
                        cx.func.name
                    ))
                })?;
                let mut args = super::func::transactor_call_context_args(
                    cx,
                    helper_field,
                    crate::ir::TransactorId(transactor as u32),
                    method.function,
                )?;
                args.push(offset.to_string());
                let call = format!("{helper_ty}_read({})", args.join(", "));
                // A register read is a `uint<W>` value of the register's
                // own width: a helper whose `read` returns any other type is
                // masked to `W` bits before the mirror prediction stores it,
                // exactly as the `let`-bound read path does, so an inline
                // read and a `let` read of the same register agree.
                let register_ty =
                    record_path_type(cx, local.ty.clone(), std::iter::once(field));
                let call = match register_ty {
                    Some(crate::ir::IrType::UInt(Some(width)))
                        if width < 64 && method.ret_ty != register_ty =>
                    {
                        format!("(({call}) & {:#x}ULL)", (1u64 << width) - 1)
                    }
                    _ => call,
                };
                format!("({name}.{field} = {call})")
            } else {
                format!("{name}.{field}")
            }
        }
        // Scalar testbench field read — a `_tb` struct member (scalar
        // fields exist only on non-synthetic testbenches).
        Expr::TbField(field) => format!(
            "{}.{field}",
            required_testbench_receiver(cx, "testbench field read")?
        ),
        // Fixed-vector testbench field element read — `_tb.mem[i]` (and
        // `_tb.mem[i][j]` for a nested `Vec<Vec<..>>`). Mirrors v1's
        // `_tb.<field>[i]` subscript on the `std::array` member.
        Expr::TbFieldVecElement {
            field,
            index,
            inner_index,
        } => {
            let mut member = format!(
                "{}.{field}[{}]",
                required_testbench_receiver(cx, "testbench vector read")?,
                expr_cpp(cx, index)?
            );
            if let Some(inner) = inner_index {
                member = format!("{member}[{}]", expr_cpp(cx, inner)?);
            }
            member
        }
        // Latch readings use the explicit per-run cell prefix supplied by the
        // concurrent-check emitter. The current-value local remains scoped to
        // the checker closure.
        Expr::TemporalSlot { slot, kind } => {
            let prefix = cx.temporal_cell_prefix.ok_or_else(|| {
                EmitError(format!(
                    "tbir: temporal slot {slot} in {} has no runtime-cell binding",
                    cx.func.name
                ))
            })?;
            let previous = format!("{prefix}_{slot}");
            match kind {
                crate::ir::TemporalFn::Past => previous,
                crate::ir::TemporalFn::Rose
                    if cx
                        .temporal_widths
                        .get(*slot as usize)
                        .copied()
                        .flatten()
                        .is_some_and(|width| width > 128) =>
                {
                    format!(
                    "(harc_rt::harc_wide_is_zero({previous}) && !harc_rt::harc_wide_is_zero(_harc_cur{slot}))"
                )
                }
                crate::ir::TemporalFn::Fell
                    if cx
                        .temporal_widths
                        .get(*slot as usize)
                        .copied()
                        .flatten()
                        .is_some_and(|width| width > 128) =>
                {
                    format!(
                    "(!harc_rt::harc_wide_is_zero({previous}) && harc_rt::harc_wide_is_zero(_harc_cur{slot}))"
                )
                }
                crate::ir::TemporalFn::Rose => format!("(!{previous} && _harc_cur{slot})"),
                crate::ir::TemporalFn::Fell => format!("({previous} && !_harc_cur{slot})"),
                crate::ir::TemporalFn::Stable => format!("({previous} == _harc_cur{slot})"),
            }
        }
        Expr::TbQueueQuery { field, query } => match query {
            crate::ir::ScoreboardQuery::QueueSize { .. } => {
                format!(
                    "((uint64_t){}.{field}.size())",
                    required_testbench_receiver(cx, "testbench queue read")?
                )
            }
            crate::ir::ScoreboardQuery::QueueEmpty { .. } => format!(
                "{}.{field}.empty()",
                required_testbench_receiver(cx, "testbench queue read")?
            ),
            crate::ir::ScoreboardQuery::QueueFront { .. } => format!(
                "{}.{field}.front()",
                required_testbench_receiver(cx, "testbench queue read")?
            ),
            crate::ir::ScoreboardQuery::Scalar { .. } => {
                return Err(EmitError(format!(
                    "tbir: scalar query on testbench queue `{field}`"
                )));
            }
        },
        // Bound-to target transactor instance state — a member of the
        // generated per-instance struct (`<instance>.<field>`), matching
        // v1's `field_subs` substitution at the responder body and the
        // direct struct access at the test-scope read.
        Expr::TransactorState { instance, field } => {
            format!("{}.{field}", resolve_state_instance(cx, instance)?)
        }
        // Bound-to target transactor whole-record state SUBFIELD read —
        // a nested member of the value-record struct on the per-instance
        // struct (`<instance>.<field>.<path…>`). Routed through the same
        // state-receiver resolver as scalar/queue state.
        Expr::TransactorStateRecordField {
            instance,
            field,
            path,
            mid_indices,
            index,
        } => {
            let recv = format!("{}.{field}", resolve_state_instance(cx, instance)?);
            if path.is_empty() {
                let Some(index) = index.as_deref() else {
                    return Err(EmitError(format!(
                        "tbir: fixed-vector state access `{field}` lacks an index"
                    )));
                };
                let mut access = recv;
                for (_, mid) in mid_indices {
                    access.push_str(&format!("[{}]", expr_cpp(cx, mid)?));
                }
                format!("{access}[{}]", expr_cpp(cx, index)?)
            } else {
                record_access_cpp(
                    cx,
                    &recv,
                    &path[0],
                    &path[1..],
                    mid_indices,
                    index.as_deref(),
                )?
            }
        }
        // Bound-to target transactor `queue<T>` state field size/empty
        // read — a `harc_rt::HarcQueue<T>` member of the per-instance
        // struct. Mirrors the scoreboard/component queue-query shapes.
        Expr::TransactorStateQueueQuery {
            instance,
            field,
            query,
        } => {
            use crate::ir::ScoreboardQuery;
            let instance = resolve_state_instance(cx, instance)?;
            match query {
                ScoreboardQuery::QueueSize { .. } => {
                    format!("((uint64_t){instance}.{field}.size())")
                }
                ScoreboardQuery::QueueEmpty { .. } => {
                    format!("{instance}.{field}.empty()")
                }
                ScoreboardQuery::QueueFront { .. } => {
                    format!("{instance}.{field}.front()")
                }
                // Scalar/pop never appear on a state-queue query (lowering
                // routes them elsewhere); render defensively.
                ScoreboardQuery::Scalar { .. } => format!("{instance}.{field}"),
            }
        }
        // Scoreboard read on a `_tb` struct member (scoreboard fields
        // exist only on non-synthetic testbenches). Mirrors v1's direct
        // struct/queue access.
        Expr::ScoreboardQuery {
            field,
            query,
            nested_path,
            ..
        } => {
            use crate::ir::ScoreboardQuery;
            // `None` → testbench field (`_tb.<field>`); `Some(path)` →
            // env-nested data scoreboard, accessed by the run-scope path.
            // A `self`-rooted path re-roots at the running instance via
            // `self_subst` (self-relative sub-scoreboard read in a body).
            let base = match nested_path {
                Some(p) => comp_base_cpp_subst_cx(cx, &crate::ir::ComponentBase::Path(p.clone()))?,
                None => format!(
                    "{}.{}",
                    cx.bindings.testbench_receiver.ok_or_else(|| {
                        EmitError(format!(
                            "tbir: testbench scoreboard read `{field}` in {} has no typed receiver",
                            cx.func.name
                        ))
                    })?,
                    field
                ),
            };
            match query {
                ScoreboardQuery::Scalar { scalar } => format!("{base}.{scalar}"),
                // size() returns size_t — cast to the IR's uint64 model
                // so it composes uniformly in arithmetic/comparisons.
                ScoreboardQuery::QueueSize { queue } => {
                    format!("((uint64_t){base}.{queue}.size())")
                }
                ScoreboardQuery::QueueEmpty { queue } => {
                    format!("{base}.{queue}.empty()")
                }
                ScoreboardQuery::QueueFront { queue, .. } => {
                    format!("{base}.{queue}.front()")
                }
            }
        }
        Expr::Binary(op, a, b) => {
            if *op == BinOp::Ashr {
                return Err(EmitError("unresolved `>>>` requires SV integer sizing".into()));
            }
            // Wide-literal == / != routing: when either operand is a
            // > 128-bit literal, compare word-by-word through
            // `harc_eq_words` (v1's special case — `_harc_u128` would
            // silently truncate the literal).
            if matches!(op, BinOp::Eq | BinOp::Ne) {
                if let Some(s) = wide_eq_cpp(cx, *op, a, b)? {
                    return Ok(s);
                }
            }
            let a_signed = expr_is_signed(cx, a);
            let a_width = shift_lhs_width(cx, a);
            // A SIGNED wide ordered-comparison / division / modulo must
            // use the two's-complement helpers, not the carriers' native
            // operators (which are unsigned — `HarcWide<N>` and
            // `_harc_u128` both answer by magnitude). The runtime already
            // has them; this routes to them. Gated on BOTH operands
            // signed: a signed-vs-unsigned mix is a type error upstream,
            // and the mixed case is not this path's to guess at.
            let b_signed = expr_is_signed(cx, b);
            let signed_wide_cmp_or_div = a_signed
                && b_signed
                && matches!(
                    op,
                    BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge | BinOp::Div | BinOp::Mod
                )
                && expr_binary_operand_width(cx, a)
                    .max(expr_binary_operand_width(cx, b))
                    .is_some_and(|w| w > 64);
            if signed_wide_cmp_or_div {
                return Ok(signed_wide_binary_cpp(cx, *op, a, b)?);
            }
            // Width-aware `==`/`!=` for WIDE operands. Two values are
            // equal iff their low-`width` bits are — the bits above the
            // declared width are padding, not value. The carriers do not
            // agree on that padding (a `harc_wide_sdiv` result masks it
            // to zero; the converting constructor `HarcWide<N>(-4)`
            // sign-extends it to ones), so a plain `operator==` over all
            // N words answered `q != -4` for a `q` that equals `-4`
            // (harc#657). Masking both sides to the width makes the
            // padding irrelevant, which is why signed wide storage does
            // not also need normalizing at every store site. The
            // >128-bit LITERAL case is already handled above by
            // `wide_eq_cpp`.
            // Width-aware `==`/`!=` ONLY when a genuinely signed-typed
            // wide operand is involved. A signed value's padding above
            // the declared width is inconsistent between producers — a
            // `harc_wide_sdiv` result masks it to zero, the converting
            // constructor `HarcWide<N>(-4)` sign-extends it to ones — so
            // a raw `operator==` over all carrier words answered
            // `q != -4` for a `q` that equals `-4` (harc#657). Masking
            // both sides to the width makes the padding irrelevant.
            //
            // UNSIGNED wide equality is left exactly as it was: unsigned
            // stores truncate and unsigned ops mask, so no producer
            // leaves stray high bits, and the carriers' own `==`
            // (word-wise, zero-extending the narrower) is already
            // correct — masking it would only churn output. A widthless
            // literal is not "signed-typed" here even though it promotes
            // as signed, so `u == 1` on an unsigned `u` keeps its form.
            let sint_typed = |e: &Expr| !matches!(e, Expr::Literal { .. }) && expr_is_signed(cx, e);
            if matches!(op, BinOp::Eq | BinOp::Ne) && (sint_typed(a) || sint_typed(b)) {
                let aw = expr_binary_operand_width(cx, a);
                let bw = expr_binary_operand_width(cx, b);
                if let Some(width) = aw.max(bw).filter(|w| *w > 64) {
                    // Each operand is brought to the common width on its
                    // own carrier — sign-extended if signed, zero-extended
                    // if not — which also masks off the padding above the
                    // width. A bare literal (`q == 4`) is coerced the same
                    // way, so no helper ever sees a raw `int`.
                    let a_cpp = wide_operand_to_width(cx, a, aw, width)?;
                    let b_cpp = wide_operand_to_width(cx, b, bw, width)?;
                    let eq = format!("({a_cpp} == {b_cpp})");
                    return Ok(if matches!(op, BinOp::Ne) {
                        format!("(!{eq})")
                    } else {
                        eq
                    });
                }
            }
            // ARCH result widths (spec §2.4): `+ - *` produce a wider
            // value than their operands. When that width crosses the
            // carrier tier the operands live in (`u64 + 1` is 65 bits), the
            // operation runs in the result's carrier so the carry is exact.
            // An unsigned difference is reduced to its result width, so
            // `uint<8>(1) - uint<8>(255)` is the 9-bit value 258, not a
            // wrapped 64-bit carrier pattern.
            if let Some(cpp) = arch_arithmetic_cpp(cx, *op, a, b)? {
                return Ok(cpp);
            }
            let mut a_cpp = expr_cpp(cx, a)?;
            let mut b_cpp = expr_cpp(cx, b)?;

            // `HarcWide<N>` deliberately converts to both native scalar
            // carriers for reads, which makes a mixed expression such as
            // `wide + 1` or `wide & 0xFF` ambiguous to C++. For unsigned
            // arithmetic/bitwise operators, promote both operands to the
            // widest word carrier before spelling the operator. This also
            // widens differently-sized HarcWide operands to one ABI.
            if matches!(
                op,
                BinOp::Add
                    | BinOp::Sub
                    | BinOp::Mul
                    | BinOp::Div
                    | BinOp::Mod
                    | BinOp::Eq
                    | BinOp::Ne
                    | BinOp::Lt
                    | BinOp::Le
                    | BinOp::Gt
                    | BinOp::Ge
                    | BinOp::BitAnd
                    | BinOp::BitOr
                    | BinOp::BitXor
            ) {
                let signed_wide_arithmetic = a_signed
                    && b_signed
                    && expr_binary_operand_width(cx, a)
                        .max(expr_binary_operand_width(cx, b))
                        .is_some_and(|width| width > 64);
                if signed_wide_arithmetic {
                    (a_cpp, b_cpp) = coerce_signed_wide_pair(cx, a, b)?;
                }
                (a_cpp, b_cpp) = coerce_unsigned_wide_pair(cx, a, b, a_cpp, b_cpp);
            }
            // A shift does not widen: its result keeps the left operand's
            // declared width W (ARCH / IEEE 1800 §11.6.1), so a count >= W
            // shifts every bit out — `<<` and logical `>>` give 0, an
            // arithmetic `>>` the sign fill — and a narrow `<<` drops the
            // bits shifted past W. The > 64-bit tiers' helpers already mask
            // to W. Below 64 bits W is used only when the left operand's
            // width is exact (`shift_declared_width`); a width-erased or
            // arithmetic left operand shifts in its 64-bit carrier.
            let narrow_width = shift_declared_width(cx, a).filter(|w| *w < 64);
            let shift_limit = match narrow_width {
                Some(w) => w,
                None => a_width.filter(|w| *w > 64).unwrap_or(64),
            };
            let shift_count = shift_count_cpp(cx, b, &b_cpp, shift_limit);
            // A literal count below 64 cannot reach the saturation case, so
            // the 64-bit tier keeps the plain C++ shift for it.
            let small_literal_count = matches!(
                &**b,
                Expr::Literal { value, ty } if *value < 64 && !matches!(ty, crate::ir::IrType::SInt(_))
            );
            match op {
                BinOp::And => format!(
                    "({} && {})",
                    truthy_cpp(cx, a, a_cpp),
                    truthy_cpp(cx, b, b_cpp)
                ),
                BinOp::Or => format!(
                    "({} || {})",
                    truthy_cpp(cx, a, a_cpp),
                    truthy_cpp(cx, b, b_cpp)
                ),
                BinOp::Shl if a_width.is_some_and(|w| w > 128) => {
                    let width = a_width.unwrap();
                    format!("harc_rt::harc_wide_mask_bits((({a_cpp}) << ({shift_count})), {width})")
                }
                BinOp::Shl if a_width.is_some_and(|w| w > 64) => {
                    let width = a_width.unwrap();
                    format!("harc_rt::harc_shl_u128((_harc_u128)({a_cpp}), (uint64_t)({shift_count}), {width})")
                }
                BinOp::Shl if narrow_width.is_some() => {
                    let width = narrow_width.expect("checked");
                    if a_signed {
                        format!("harc_rt::harc_shl_iw((int64_t)({a_cpp}), (uint64_t)({shift_count}), {width})")
                    } else {
                        format!("harc_rt::harc_shl_uw((uint64_t)({a_cpp}), (uint64_t)({shift_count}), {width})")
                    }
                }
                BinOp::Shl if small_literal_count => {
                    format!("(((uint64_t)({a_cpp})) << {shift_count})")
                }
                BinOp::Shl => format!(
                    "harc_rt::harc_shl_u64((uint64_t)({a_cpp}), (uint64_t)({shift_count}))"
                ),
                BinOp::Shr if a_width.is_some_and(|w| w > 128) && a_signed => {
                    let width = a_width.unwrap();
                    format!("harc_rt::harc_wide_ashr(({a_cpp}), {shift_count}, {width})")
                }
                BinOp::Shr if a_width.is_some_and(|w| w > 128) => {
                    let width = a_width.unwrap();
                    format!("harc_rt::harc_wide_mask_bits((({a_cpp}) >> ({shift_count})), {width})")
                }
                BinOp::Shr if a_width.is_some_and(|w| w > 64) && a_signed => {
                    let width = a_width.unwrap();
                    format!(
                        "harc_rt::harc_ashr_u128((_harc_u128)({a_cpp}), (uint64_t)({shift_count}), {width})"
                    )
                }
                BinOp::Shr if a_width.is_some_and(|w| w > 64) => {
                    let width = a_width.unwrap();
                    format!("harc_rt::harc_shr_u128((_harc_u128)({a_cpp}), (uint64_t)({shift_count}), {width})")
                }
                BinOp::Shr if a_signed && small_literal_count => {
                    format!("(((int64_t)({a_cpp})) >> {shift_count})")
                }
                BinOp::Shr if small_literal_count => {
                    format!("(((uint64_t)({a_cpp})) >> {shift_count})")
                }
                BinOp::Shr if narrow_width.is_some() => {
                    let width = narrow_width.expect("checked");
                    if a_signed {
                        format!("harc_rt::harc_ashr_iw((int64_t)({a_cpp}), (uint64_t)({shift_count}), {width})")
                    } else {
                        format!("harc_rt::harc_shr_uw((uint64_t)({a_cpp}), (uint64_t)({shift_count}), {width})")
                    }
                }
                BinOp::Shr if a_signed => format!(
                    "harc_rt::harc_ashr_i64((int64_t)({a_cpp}), (uint64_t)({shift_count}))"
                ),
                BinOp::Shr => format!(
                    "harc_rt::harc_shr_u64((uint64_t)({a_cpp}), (uint64_t)({shift_count}))"
                ),
                BinOp::Div | BinOp::Mod if a_signed && b_signed => {
                    // Signed <= 64-bit (the wide tiers returned above):
                    // fatal on a zero divisor and on MIN / -1 at the
                    // operation's declared width. Like a shift, that width
                    // is the dividend's only when the dividend's width is
                    // exact (`shift_declared_width`) — widened by an exact
                    // divisor's; a width-erased dividend (`(x + y) / m`)
                    // divides in the 64-bit carrier, where only INT64_MIN
                    // overflows.
                    let width = shift_declared_width(cx, a)
                        .map(|aw| aw.max(shift_declared_width(cx, b).unwrap_or(0)))
                        .unwrap_or(64)
                        .min(64);
                    let helper = if matches!(op, BinOp::Div) {
                        "harc_sdiv_i64"
                    } else {
                        "harc_smod_i64"
                    };
                    format!("harc_rt::{helper}((int64_t)({a_cpp}), (int64_t)({b_cpp}), {width})")
                }
                BinOp::Div => format!("harc_rt::harc_checked_div({a_cpp}, {b_cpp})"),
                BinOp::Mod => format!("harc_rt::harc_checked_mod({a_cpp}, {b_cpp})"),
                _ => format!("({a_cpp} {} {b_cpp})", bin_op_cpp(*op)),
            }
        }
        Expr::Unary(op, a) => {
            let width = expr_static_width(cx, a);
            let signed = expr_is_signed(cx, a);
            let a = expr_cpp(cx, a)?;
            match op {
                UnOp::BitNot => bit_not_cpp(&a, width, signed),
                UnOp::BitNotHost => format!("~({a})"),
                UnOp::Neg if width.is_some_and(|w| w > 128) => {
                    let width = width.unwrap();
                    format!("harc_rt::harc_wide_negate({a}, {width})")
                }
                UnOp::Not if width.is_some_and(|w| w > 128) => {
                    format!("harc_rt::harc_wide_is_zero({a})")
                }
                _ => format!("{}({a})", un_op_cpp(*op)),
            }
        }
        Expr::Ternary(c, t, e2) => {
            // v1 wraps the whole conditional in parens so it cannot
            // bind into a surrounding higher-precedence operator.
            let c = truthy_cpp(cx, c, expr_cpp(cx, c)?);
            let (t_cpp, e2_cpp) = if expr_is_signed(cx, t) && expr_is_signed(cx, e2) {
                // A signed scalar above 64 bits is carried as `_harc_u128`
                // or `HarcWide<N>`, so C++ cannot recover its declared sign
                // bit when the conditional promotes a narrower arm (and
                // differently sized `HarcWide` arms have no common type).
                // Keep the extension in the selected arm to preserve
                // conditional laziness.
                coerce_signed_wide_pair(cx, t, e2)?
            } else {
                let t_cpp = expr_cpp(cx, t)?;
                let e2_cpp = expr_cpp(cx, e2)?;
                coerce_unsigned_wide_pair(cx, t, e2, t_cpp, e2_cpp)
            };
            format!("({c} ? {t_cpp} : {e2_cpp})")
        }
        Expr::BitSlice { target, hi, lo } => {
            let t = match &**target {
                Expr::Port(p) if p.lane.is_none() => {
                    format!("harc_rt::harc_read({})", port_signal(cx, p)?)
                }
                other => format!("({})", expr_cpp(cx, other)?),
            };
            let width = hi - lo + 1;
            if width <= 64 {
                format!("harc_rt::harc_bits({t}, {hi}, {lo})")
            } else if width <= 128 {
                format!(
                    "static_cast<_harc_u128>(harc_rt::harc_wide_extract_bits<4>({t}, {lo}, {width}))"
                )
            } else {
                let words = width.div_ceil(32);
                format!("harc_rt::harc_wide_extract_bits<{words}>({t}, {lo}, {width})")
            }
        }
        // Runtime bounds go through the same helper v1 emits. The target
        // is passed UNCAST so overload resolution picks the right
        // `harc_bits`: a scalar converts to `_harc_u128`, and a
        // `HarcWide<N>` binds the wide overload that slices out of all N
        // words. Casting to `_harc_u128` first would go through
        // `HarcWide::operator _harc_u128`, which keeps only the low four
        // words — `w[200:193]` on a `uint<256>` would read 0. A whole
        // port is the one shape that needs a wrapper: the raw Verilator
        // signal is a `WData` array with no `harc_bits` overload, so it
        // widens through `harc_read` (v1's shape) first.
        Expr::BitSliceDyn { target, hi, lo } => {
            let t = match &**target {
                Expr::Port(p) if p.lane.is_none() => {
                    format!("harc_rt::harc_read({})", port_signal(cx, p)?)
                }
                other => format!("({})", expr_cpp(cx, other)?),
            };
            let hi = expr_cpp(cx, hi)?;
            let lo = expr_cpp(cx, lo)?;
            format!("harc_rt::harc_bits({t}, (uint32_t)({hi}), (uint32_t)({lo}))")
        }
        Expr::PortSnapshotLane {
            snapshot,
            port,
            index,
        } => {
            let sampled = &cx.names[snapshot.index()];
            let idx = expr_cpp(cx, index)?;
            match lane_width(cx, port) {
                Some(w) => {
                    format!("harc_rt::harc_vec_lane_read<{w}>({sampled}, (std::size_t)({idx}))")
                }
                None => format!("{sampled}[(std::size_t)({idx})]"),
            }
        }
        Expr::WidthCast {
            kind,
            width,
            src_width,
            inner,
        } => width_cast_cpp(cx, *kind, *width, *src_width, inner)?,
        // Check-phase bin counter read — the covergroup instance lives
        // in the `_tb` struct (cov fields exist only on non-synthetic
        // testbenches, so `_tb` is always in scope here).
        Expr::CovBin { inst, point, bin } => {
            format!(
                "{}.{}.{point}.{bin}",
                required_testbench_receiver(cx, "covergroup bin read")?,
                inst.tb_field
            )
        }
        // Hook-param cover target (`cover t.burst`). The `param` name is
        // the hookable method's by-value closure argument, so it renders as
        // a plain member access — same shape as `RecordField`. This is only
        // reached from the hook-sampler closure (see `cover_expr_cpp`); a
        // general expression position never carries one.
        Expr::CovHookParam {
            param,
            field,
            index,
        } => match index {
            Some(idx) => {
                let i = expr_cpp(cx, idx)?;
                format!("{param}.{field}[{i}]")
            }
            None => format!("{param}.{field}"),
        },
        Expr::CovHookArg { param } => param.clone(),
        // Composite-component scalar field read: self-relative inside a
        // method body (`self.count`) or a dotted path from a test-scope
        // component local (`env.sb.count`). Both name plain by-value C++
        // struct members (v1's `emit_component_struct` shape).
        Expr::ComponentField { base, field } => {
            format!("{}.{field}", comp_base_cpp_subst_cx(cx, base)?)
        }
        Expr::ComponentVecElement {
            base,
            field,
            index_pos,
            index,
            inner_index,
        } => {
            let index = expr_cpp(cx, index)?;
            let mut member = indexed_member_cpp(field, *index_pos, &index);
            // Nested `v[i][j]`: append the inner subscript after the
            // outer member, matching v1's `self.v[i][j]`.
            if let Some(inner) = inner_index {
                member = format!("{member}[{}]", expr_cpp(cx, inner)?);
            }
            format!("{}.{}", comp_base_cpp_subst_cx(cx, base)?, member)
        }
        // A whole composite-component value passed by value as a method
        // arg (`sb.observe(addr, model)` reads `model` here). Render the
        // receiver — a plain C++ struct value, copied at the call.
        Expr::ComponentValue { base } => comp_base_cpp_subst_cx(cx, base)?,
        // Composite-component `queue<T>` size()/empty() read — mirrors the
        // `ScoreboardQuery` queue reads but resolves the receiver via the
        // component base (self-relative or test-scope path).
        Expr::ComponentQueueQuery { base, query } => {
            use crate::ir::ScoreboardQuery;
            let recv = comp_base_cpp_subst_cx(cx, base)?;
            match query {
                // A scalar query never reaches a queue field — defensive.
                ScoreboardQuery::Scalar { scalar } => format!("{recv}.{scalar}"),
                ScoreboardQuery::QueueSize { queue } => {
                    format!("((uint64_t){recv}.{queue}.size())")
                }
                ScoreboardQuery::QueueEmpty { queue } => {
                    format!("{recv}.{queue}.empty()")
                }
                ScoreboardQuery::QueueFront { queue, .. } => {
                    format!("{recv}.{queue}.front()")
                }
            }
        }
        Expr::DynamicListQuery { target, query } => {
            let recv = expr_cpp(cx, target)?;
            match query {
                crate::ir::DynamicListQuery::Size => {
                    format!("((uint64_t)({recv}).size())")
                }
                crate::ir::DynamicListQuery::Empty => format!("({recv}).empty()"),
            }
        }
        // Heartbeat-idle predicate on a component instance — mirrors v1's
        // `emit_idle_predicate`: compares `cycle_count` minus the
        // `_last_in_cycle`/`_last_out_cycle` stamp against the threshold.
        Expr::ComponentIdle {
            base,
            subpath,
            kind,
            n,
        } => {
            let recv = component_subpath_cpp(cx, base, subpath)?;
            let n = bounded_count_expr_cpp(cx, n, u64::MAX)?;
            let (input_heartbeat, output_heartbeat) =
                component_idle_heartbeat_fields(cx, base, subpath)?;
            match kind {
                crate::ir::IdleKind::In => {
                    format!(
                        "(((uint64_t)cycle_count - {recv}.{input_heartbeat}) >= (uint64_t)({n}))"
                    )
                }
                crate::ir::IdleKind::Out => {
                    format!(
                        "(((uint64_t)cycle_count - {recv}.{output_heartbeat}) >= (uint64_t)({n}))"
                    )
                }
                crate::ir::IdleKind::Both => format!(
                    "((((uint64_t)cycle_count - {recv}.{input_heartbeat}) >= (uint64_t)({n})) \
                     && (((uint64_t)cycle_count - {recv}.{output_heartbeat}) >= (uint64_t)({n})))"
                ),
            }
        }
        Expr::TransactorIdle {
            field,
            transactor,
            storage,
            kind,
            n,
            ..
        } => {
            let n = bounded_count_expr_cpp(cx, n, u64::MAX)?;
            let prog = cx.prog.ok_or_else(|| {
                EmitError("tbir: transactor idle predicate has no program binding".into())
            })?;
            let schema = prog.transactors.get(transactor.index()).ok_or_else(|| {
                EmitError(format!(
                    "tbir: transactor idle predicate references missing transactor t{}",
                    transactor.0
                ))
            })?;
            let input_heartbeat = super::runtime::transactor_heartbeat_field(
                schema,
                crate::ir::passes::runtime_cells::ComponentHeartbeat::Input,
            );
            let output_heartbeat = super::runtime::transactor_heartbeat_field(
                schema,
                crate::ir::passes::runtime_cells::ComponentHeartbeat::Output,
            );
            let storage = cx
                .bindings
                .testbench_transactor_states
                .and_then(|bindings| {
                    bindings.iter().find(|binding| {
                        binding.field == *field && binding.transactor == *transactor
                    })
                })
                .map(|binding| binding.receiver.as_str())
                .unwrap_or(storage);
            match kind {
                crate::ir::IdleKind::In => {
                    format!(
                        "(((uint64_t)cycle_count - {storage}.{input_heartbeat}) >= (uint64_t)({n}))"
                    )
                }
                crate::ir::IdleKind::Out => format!(
                    "(((uint64_t)cycle_count - {storage}.{output_heartbeat}) >= (uint64_t)({n}))"
                ),
                crate::ir::IdleKind::Both => format!(
                    "((((uint64_t)cycle_count - {storage}.{input_heartbeat}) >= (uint64_t)({n})) \
                     && (((uint64_t)cycle_count - {storage}.{output_heartbeat}) >= (uint64_t)({n})))"
                ),
            }
        }
        // `<seq>.size()` — element count of a RecordSeq local. Cast to the
        // uint64 model so it composes in the loop bound comparison.
        Expr::SeqLen(l) => {
            let name = cx.names.get(l.index()).cloned().ok_or_else(|| {
                EmitError(format!("tbir: dangling local %{} in {}", l.0, cx.func.name))
            })?;
            format!("((uint64_t){name}.size())")
        }
        // `<seq>[<index>]` — record value at `index` in a RecordSeq local
        // (v1's `txns[i]` subscript). Record-valued; used as the RHS of the
        // `for t in <seq>` loop-variable copy.
        Expr::SeqIndex {
            seq,
            index,
            inner_index,
        } => {
            let name = cx.names.get(seq.index()).cloned().ok_or_else(|| {
                EmitError(format!(
                    "tbir: dangling local %{} in {}",
                    seq.0, cx.func.name
                ))
            })?;
            let idx = expr_cpp(cx, index)?;
            let mut rendered = format!("{name}[{idx}]");
            if let Some(inner) = inner_index {
                rendered = format!("{rendered}[{}]", expr_cpp(cx, inner)?);
            }
            rendered
        }
        Expr::Call(target, args) => {
            let mut rendered = Vec::with_capacity(args.len() + 1);
            let parameter_types = match target {
                CallTarget::ExternFn { params, .. } => Some(params.clone()),
                CallTarget::Helper { function, .. }
                | CallTarget::Tseq { function, .. }
                | CallTarget::TransactorSelfMethod { function, .. } => cx
                    .prog
                    .and_then(|prog| prog.functions.get(function.index()))
                    .filter(|candidate| candidate.id == *function)
                    .map(|function| {
                        function
                            .params
                            .iter()
                            .map(|parameter| parameter.ty.clone())
                            .collect::<Vec<_>>()
                    }),
                CallTarget::TransactorMethod {
                    method,
                    target:
                        crate::ir::TransactorMethodTarget::Callable {
                            transactor,
                            function,
                        },
                    ..
                } => cx
                    .prog
                    .and_then(|prog| prog.transactors.get(transactor.index()))
                    .and_then(|schema| schema.method(method))
                    .filter(|schema| schema.function == *function)
                    .map(|schema| schema.param_tys.clone()),
                CallTarget::Builtin(_)
                | CallTarget::TransactorMethod {
                    target:
                        crate::ir::TransactorMethodTarget::ConcreteBusBinding { .. }
                        | crate::ir::TransactorMethodTarget::TestbenchBusField { .. }
                        | crate::ir::TransactorMethodTarget::BoundBus,
                    ..
                } => None,
            };
            let name = match target {
                CallTarget::Helper { name, .. } => helper_cpp_name(name),
                // Extern reference functions emit with the RAW symbol
                // name (no `harc_helper_` mangling) so the call binds to
                // the user's `extern "C"` definition supplied via
                // `--ref-src`; the forward decl is emitted file-scope.
                CallTarget::ExternFn { name, .. } => format!("::{name}"),
                CallTarget::Builtin(_) => {
                    return Err(EmitError(
                        "tbir: builtin calls are not emitted yet (lowering should \
                         have rejected them)"
                            .to_string(),
                    ));
                }
                // A tseq generator call — `RandomTxns(5)`. Emitted as a
                // direct lambda call (v1's tseq lambda). The result is a
                // `std::vector<Record>` assigned into a RecordSeq local.
                CallTarget::Tseq { function, name } => match cx.common_contextual_tseqs {
                    Some(contextual) => {
                        if contextual.contains(function) {
                            rendered.push("ctx".to_string());
                        }
                        tseq_cpp_name(name)
                    }
                    None => tseq_cpp_name(name),
                },
                CallTarget::TransactorMethod {
                    bus_field,
                    method,
                    target:
                        crate::ir::TransactorMethodTarget::Callable {
                            transactor,
                            function,
                        },
                } => {
                    let prog = cx.prog.ok_or_else(|| {
                        EmitError(format!(
                            "tbir: transactor predicate call `{bus_field}.{method}` has no program"
                        ))
                    })?;
                    let schema = prog.transactors.get(transactor.index()).ok_or_else(|| {
                        EmitError(format!(
                            "tbir: transactor predicate call `{bus_field}.{method}` references missing transactor x{}",
                            transactor.0
                        ))
                    })?;
                    if schema
                        .method(method)
                        .is_none_or(|candidate| candidate.function != *function)
                    {
                        return Err(EmitError(format!(
                            "tbir: transactor predicate call `{bus_field}.{method}` carries stale callable fn{}",
                            function.0
                        )));
                    }
                    if let Some(context) = cx.bindings.run_context {
                        rendered.push(context.to_string());
                    }
                    if super::func::uses_state_receiver(schema) {
                        let owner = owner_tb(cx).ok_or_else(|| {
                            EmitError(format!(
                                "tbir: transactor predicate call `{bus_field}.{method}` has no owner testbench"
                            ))
                        })?;
                        let explicit = cx
                            .bindings
                            .testbench_transactor_states
                            .and_then(|bindings| {
                                bindings.iter().find(|binding| {
                                    binding.field == *bus_field && binding.transactor == *transactor
                                })
                            })
                            .map(|binding| binding.receiver.clone());
                        let receiver = explicit
                            .or_else(|| {
                                owner
                                    .unbound_state_actors
                                    .iter()
                                    .find(|actor| {
                                        actor.field == *bus_field
                                            && actor.transactor == *transactor
                                    })
                                    .map(|actor| {
                                        if cx.bindings.durable_callbacks {
                                            format!("_harc_run_state.{}", actor.storage)
                                        } else {
                                            actor.storage.clone()
                                        }
                                    })
                            })
                            .ok_or_else(|| {
                                EmitError(format!(
                                    "tbir: stateful transactor predicate call `{bus_field}.{method}` has no typed state receiver"
                                ))
                            })?;
                        rendered.push(receiver);
                    }
                    for arg in args {
                        rendered.push(expr_cpp(cx, arg)?);
                    }
                    return Ok(format!(
                        "{}_{method}({})",
                        schema.emission_name(),
                        rendered.join(", ")
                    ));
                }
                CallTarget::TransactorMethod {
                    bus_field,
                    method,
                    target:
                        crate::ir::TransactorMethodTarget::ConcreteBusBinding { .. }
                        | crate::ir::TransactorMethodTarget::TestbenchBusField { .. }
                        | crate::ir::TransactorMethodTarget::BoundBus,
                } => {
                    return Err(EmitError(format!(
                        "tbir: bus-bound transactor call `{bus_field}.{method}` cannot emit in expression position"
                    )));
                }
                CallTarget::TransactorSelfMethod {
                    transactor,
                    transactor_name,
                    method,
                    function,
                } => {
                    let prog = cx.prog.ok_or_else(|| {
                        EmitError(format!(
                            "tbir: transactor sibling predicate call `{transactor_name}.{method}` has no program"
                        ))
                    })?;
                    let schema = prog.transactors.get(transactor.index()).ok_or_else(|| {
                        EmitError(format!(
                            "tbir: transactor sibling predicate call `{transactor_name}.{method}` references missing transactor x{}",
                            transactor.0
                        ))
                    })?;
                    if schema.name != *transactor_name
                        || schema
                            .method(method)
                            .is_none_or(|candidate| candidate.function != *function)
                    {
                        return Err(EmitError(format!(
                            "tbir: transactor sibling predicate call `{transactor_name}.{method}` carries stale callable fn{}",
                            function.0
                        )));
                    }
                    if let Some(context) = cx.bindings.run_context {
                        rendered.push(context.to_string());
                    }
                    if let Some(receiver) = cx.state_receiver {
                        rendered.push(receiver.to_string());
                    }
                    if cx.bindings.run_context.is_some() && schema.bound_bus.is_some() {
                        rendered.extend(super::func::testbench_bus_adapter_args(
                            cx, *function, None,
                        )?);
                    }
                    let symbol = cx
                        .prog
                        .and_then(|prog| match cx.func.kind {
                            crate::ir::FunctionKind::TransactorBody { transactor, .. } => {
                                prog.transactors.get(transactor.index())
                            }
                            _ => None,
                        })
                        .map(crate::ir::TransactorSchema::emission_name)
                        .unwrap_or(transactor_name);
                    for arg in args {
                        rendered.push(expr_cpp(cx, arg)?);
                    }
                    return Ok(format!("{symbol}_{method}({})", rendered.join(", ")));
                }
            };
            for (index, arg) in args.iter().enumerate() {
                rendered.push(
                    match parameter_types.as_ref().and_then(|types| types.get(index)) {
                        Some(destination) => scalar_assignment_expr_cpp(cx, arg, destination)?,
                        None => expr_cpp(cx, arg)?,
                    },
                );
            }
            format!("{name}({})", rendered.join(", "))
        }
    })
}

/// General-position wide-literal rendering, mirroring v1's
/// `c_value_literal`: ≤ 128 bits → `_harc_u128` shifted-OR composite;
/// above → `harc_rt::HarcWide<N>` brace-init.
pub(super) fn wide_literal_cpp(words: &[u32]) -> String {
    if words.len() <= 4 {
        let mut padded = [0u32; 4];
        padded[..words.len()].copy_from_slice(words);
        let lo = (padded[0] as u64) | ((padded[1] as u64) << 32);
        let hi = (padded[2] as u64) | ((padded[3] as u64) << 32);
        return format!("(((_harc_u128)0x{hi:x}ULL << 64) | (_harc_u128)0x{lo:x}ULL)");
    }
    let mut out = format!("harc_rt::HarcWide<{}>({{", words.len());
    for (i, w) in words.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        out.push_str(&format!("0x{w:x}u"));
    }
    out.push_str("})");
    out
}

/// The word list when `e` is a > 128-bit wide literal (the
/// `harc_eq_words`/`harc_assign_words` routing threshold — ≤ 128-bit
/// literals flow through the `_harc_u128` composite like v1).
pub(super) fn wide_words_over_128(e: &Expr) -> Option<&[u32]> {
    match e {
        Expr::WideLiteral(words) if words.len() > 4 => Some(words),
        _ => None,
    }
}

/// `harc_eq_words` routing for `==`/`!=` with a > 128-bit literal
/// operand. The signal side passes as an L-value (no `harc_read`
/// wrap) so the helper sees the raw `VlWide<N>` — v1's shape.
fn wide_eq_cpp(
    cx: &ECx<'_>,
    op: BinOp,
    lhs: &Expr,
    rhs: &Expr,
) -> Result<Option<String>, EmitError> {
    let lhs_words = wide_words_over_128(lhs);
    let rhs_words = wide_words_over_128(rhs);
    let Some(words) = lhs_words.or(rhs_words) else {
        return Ok(None);
    };
    // The signal side is whichever operand is not the wide literal
    // (prefer treating rhs as the literal, like v1).
    let sig_side = if rhs_words.is_some() { lhs } else { rhs };
    let sig = match sig_side {
        Expr::Port(p) if p.lane.is_none() => port_signal(cx, p)?,
        other => expr_cpp(cx, other)?,
    };
    let list = words
        .iter()
        .map(|w| format!("0x{w:x}u"))
        .collect::<Vec<_>>()
        .join(", ");
    let eq = format!("harc_rt::harc_eq_words({sig}, {{{list}}})");
    Ok(Some(match op {
        BinOp::Eq => eq,
        _ => format!("(!{eq})"),
    }))
}

/// Width-method emission through the 1024-bit language limit. Casts ≤ 64
/// bits target `uint64_t`; 65..128-bit casts target v1's `_harc_u128`;
/// wider casts target `HarcWide<ceil(width/32)>`. Per kind:
/// - trunc: ≤64 masks (plain cast at width 64), 65..128 routes through
///   `harc_rt::harc_trunc_u128`, wider values through `harc_wide_trunc`.
/// - zext: scalar cast through 128, then width-normalized `harc_wide_zext`.
/// - sext: shift-fills into a sign-extended `int64_t` value (≤64) /
///   `harc_rt::harc_sext_u128` (65..128) when the source width is known
///   and smaller; wider values use `harc_wide_sext`.
/// - resize: narrows via trunc-shape, widens via plain cast (mask-narrow
///   when the source width is unknown); the same choice selects wide
///   truncation or zero-extension above 128.
fn width_cast_cpp(
    cx: &ECx<'_>,
    kind: WidthCastKind,
    width: u32,
    src_width: Option<u32>,
    inner: &Expr,
) -> Result<String, EmitError> {
    let low_bits = matches!(kind, WidthCastKind::Trunc | WidthCastKind::TruncMethod) && width <= 64;
    let e = with_low_bits_only(low_bits, || expr_cpp(cx, inner))?;
    if let Some(words) = super::wide_scalar_words(width) {
        return match kind {
            WidthCastKind::Trunc | WidthCastKind::TruncMethod => {
                Ok(format!("harc_rt::harc_wide_trunc<{words}>({e}, {width})"))
            }
            WidthCastKind::Zext => Ok(match src_width {
                Some(sw) => format!("harc_rt::harc_wide_zext<{words}>({e}, {sw})"),
                None => format!("harc_rt::harc_wide_zext<{words}>({e})"),
            }),
            WidthCastKind::Sext => Ok(match src_width {
                Some(sw) if sw < width => {
                    format!("harc_rt::harc_wide_sext<{words}>({e}, {sw}, {width})")
                }
                Some(sw) => format!("harc_rt::harc_wide_trunc<{words}>({e}, {sw})"),
                None => format!("harc_rt::harc_wide_zext<{words}>({e})"),
            }),
            WidthCastKind::Resize => Ok(match src_width {
                Some(sw) if width < sw => {
                    format!("harc_rt::harc_wide_trunc<{words}>({e}, {width})")
                }
                Some(sw) => format!("harc_rt::harc_wide_zext<{words}>({e}, {sw})"),
                None => format!("harc_rt::harc_wide_trunc<{words}>({e}, {width})"),
            }),
        };
    }
    // The destination C type, mirroring v1's `cpp_uint_for_width`:
    // `_harc_u128` for 65..128-bit casts, `uint64_t` otherwise.
    let c_unsigned = if width > 64 { "_harc_u128" } else { "uint64_t" };
    let mask = |w: u32| (1u64 << w) - 1;
    // Narrow-to-`width` shape (v1's trunc / resize-narrow path). The
    // sub-64 mask narrows to `uint64_t` *before* the `&`: a `HarcWide<N>`
    // receiver converts implicitly to both `uint64_t` and `_harc_u128`,
    // so masking it directly is an ambiguous `operator&`. Narrowing first
    // is value-identical for the `uint64_t` / `_harc_u128` receivers too,
    // since `width < 64` keeps the kept bits inside the low word.
    let trunc_shape = |e: &str| {
        if width > 64 {
            format!("harc_rt::harc_trunc_u128((_harc_u128)({e}), {width})")
        } else if width == 64 {
            format!("((uint64_t)({e}))")
        } else {
            format!("((uint64_t)(((uint64_t)({e}) & 0x{:X}ULL)))", mask(width))
        }
    };
    let plain_cast = |e: &str| format!("(({c_unsigned})({e}))");
    // A scalar carrier can be wider than the logical source bit-vector. In
    // particular, a signed 8-bit -1 is commonly held in int64_t as all ones;
    // zext must retain only the declared source bits before widening. The
    // runtime helper masks 1..=128 safely, including the 128-bit boundary.
    let zext_shape = |e: &str| match src_width {
        Some(sw) => format!(
            "(({c_unsigned})(harc_rt::harc_trunc_u128((_harc_u128)({e}), {sw})))"
        ),
        None => plain_cast(e),
    };
    Ok(match kind {
        WidthCastKind::Trunc | WidthCastKind::TruncMethod => trunc_shape(&e),
        WidthCastKind::Zext => zext_shape(&e),
        WidthCastKind::Sext => match src_width {
            // `sw == width` is the `as sint<W>` cast: take the low `W` bits
            // and sign-extend from bit `W - 1` (a 64-bit tier value; the
            // 65..128 tier masks to the declared width, which is the
            // normalized representation every signed wide op reads).
            Some(sw) if sw == width && width > 64 => {
                format!("harc_rt::harc_trunc_u128((_harc_u128)({e}), {width})")
            }
            Some(64) if width == 64 => format!("((int64_t)((uint64_t)({e})))"),
            Some(sw) if sw <= width => {
                if width > 64 {
                    format!("harc_rt::harc_sext_u128((_harc_u128)({e}), {sw}, {width})")
                } else {
                    // A `sint<N>` result is a sign-extended VALUE in the
                    // `int64_t` carrier at every N ≤ 64, exactly like a
                    // declared `sint<N>` local: `sint<8>(-1).sext<16>()`
                    // is -1, not the 16-bit pattern 0xFFFF. (Sub-64 widths
                    // used to mask to that pattern, so the result compared,
                    // printed and assigned as a large positive number.)
                    let shift = 64 - sw;
                    format!("((int64_t)(((int64_t)((uint64_t)({e}) << {shift})) >> {shift}))")
                }
            }
            // Narrow to `uint64_t` before the signed relabel: a
            // `HarcWide<N>` receiver converts implicitly to both
            // `uint64_t` and `_harc_u128`, so a bare `(int64_t)` on one is
            // an ambiguous conversion. Value-identical for the scalar
            // receivers, which reinterpret the same low 64 bits either way.
            _ if width <= 64 => format!("((int64_t)((uint64_t)({e})))"),
            _ => plain_cast(&e),
        },
        WidthCastKind::Resize => match src_width {
            Some(sw) if width < sw => trunc_shape(&e),
            Some(_) => plain_cast(&e),
            // Unknown source width — default to mask-narrow (v1).
            None => trunc_shape(&e),
        },
    })
}

/// Render a whole interpolated message: the printf format string and one
/// rendered argument per `${...}` capture, mirroring v1's
/// `emit_interp_arg` (long-long ABI or wide-hex helper) with two
/// type-directed corrections:
///
/// - a decimal capture (`%lld`) of an UNSIGNED value of 64 bits or more
///   prints as `%llu`, so a `uint<64>` at or above 2^63 reads as the
///   unsigned number it is rather than a negative one;
/// - a hex/octal capture of a SIGNED value of declared width `N` prints the
///   `N`-bit two's-complement pattern, so `${s:x}` of a `sint<16>` holding
///   -1 is `ffff`, not the 64-bit carrier's sixteen `f`s.
///
/// The conversion tokens are paired with the captures in order; a format
/// string whose conversions do not line up one-to-one with the captures is
/// emitted unchanged.
pub(super) fn fmt_args_cpp(
    cx: &ECx<'_>,
    args: &crate::ir::FmtArgs,
) -> Result<(String, Vec<String>), EmitError> {
    let tokens = printf_conversion_spans(&args.fmt);
    let aligned = tokens.len() == args.args.len();
    let mut fmt = String::with_capacity(args.fmt.len());
    let mut rendered = Vec::with_capacity(args.args.len());
    let mut cursor = 0;
    for (index, arg) in args.args.iter().enumerate() {
        let span = aligned.then(|| tokens[index]);
        let token = span.map(|(start, end)| &args.fmt[start..end]);
        if cx.func.sv_assignments.is_some() && arg.wide_hex.is_none() {
            if let Some(width @ 65..=128) = expr_static_width(cx, &arg.expr) {
                if let (Some((start,end)), Some(token)) = (span, token) {
                    if token.ends_with('x') || token.ends_with('X') {
                        let mut wide = arg.clone();
                        wide.wide_hex = Some((width.div_ceil(4) as usize, token.ends_with('X')));
                        rendered.push(fmt_arg_value_cpp(cx,&wide,Some("%s"))?.0);
                        fmt.push_str(&args.fmt[cursor..start]);
                        fmt.push_str("%s");
                        cursor = end;
                        continue;
                    }
                }
                return Err(EmitError("SV values wider than64 bits require hexadecimal diagnostic formatting".into()));
            }
        }
        let (value, unsigned_decimal) = fmt_arg_value_cpp(cx, arg, token)?;
        if let (true, Some((start, end))) = (unsigned_decimal, span) {
            let token = &args.fmt[start..end];
            fmt.push_str(&args.fmt[cursor..start]);
            fmt.push_str(&token[..token.len() - 3]);
            fmt.push_str("llu");
            cursor = end;
        }
        rendered.push(value);
    }
    fmt.push_str(&args.fmt[cursor..]);
    Ok((fmt, rendered))
}

/// Byte spans of the printf conversions in `fmt` (a `%%` escape is not a
/// conversion).
fn printf_conversion_spans(fmt: &str) -> Vec<(usize, usize)> {
    let bytes = fmt.as_bytes();
    let mut spans = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'%' {
            i += 1;
            continue;
        }
        if bytes.get(i + 1) == Some(&b'%') {
            i += 2;
            continue;
        }
        let start = i;
        i += 1;
        while i < bytes.len() && !bytes[i].is_ascii_alphabetic() {
            i += 1;
        }
        while i < bytes.len() && matches!(bytes[i], b'l' | b'h' | b'z' | b'j' | b't') {
            i += 1;
        }
        if i < bytes.len() {
            i += 1;
        }
        spans.push((start, i));
    }
    spans
}

/// Render one capture. Returns the argument and whether its `%lld` token
/// must become `%llu`.
fn fmt_arg_value_cpp(
    cx: &ECx<'_>,
    arg: &FmtArg,
    token: Option<&str>,
) -> Result<(String, bool), EmitError> {
    let inner = expr_cpp(cx, &arg.expr)?;
    let is_literal = matches!(arg.expr, Expr::Literal { .. } | Expr::WideLiteral(_));
    let width = if is_literal {
        None
    } else {
        expr_static_width(cx, &arg.expr)
    };
    let signed = !is_literal && expr_is_signed(cx, &arg.expr);
    // The declared-width bit pattern of a signed value, for the radix
    // conversions that show bits rather than a number.
    let signed_pattern = |inner: &str| -> String {
        match width {
            Some(w) if signed && w < 64 => {
                format!("((uint64_t)(((uint64_t)({inner})) & 0x{:X}ULL))", (1u64 << w) - 1)
            }
            Some(64) if signed => format!("((uint64_t)({inner}))"),
            Some(w) if signed && w <= 128 => {
                format!("harc_rt::harc_trunc_u128((_harc_u128)({inner}), {w})")
            }
            Some(w) if signed => format!("harc_rt::harc_wide_mask_bits({inner}, {w})"),
            _ => inner.to_string(),
        }
    };
    if let Some((digits, upper)) = arg.wide_hex {
        let upper_str = if upper { "true" } else { "false" };
        let helper = if digits > 32 {
            "harc_rt::HarcHexBufWide"
        } else {
            "harc_rt::HarcHexBuf128"
        };
        let value = signed_pattern(&inner);
        return Ok((
            format!("(const char*){helper}({value}, {digits}, {upper_str})"),
            false,
        ));
    }
    let unsigned_wide_decimal = token.is_some_and(|t| t.ends_with("lld"))
        && !signed
        && width.is_some_and(|w| w >= 64);
    if unsigned_wide_decimal {
        return Ok((format!("harc_rt::harc_printf_ull({inner})"), true));
    }
    match token.and_then(|t| t.chars().last()) {
        Some('x' | 'X' | 'o') => Ok((
            format!("harc_rt::harc_printf_ll({})", signed_pattern(&inner)),
            false,
        )),
        _ => Ok((format!("harc_rt::harc_printf_ll({inner})"), false)),
    }
}

fn bin_op_cpp(op: BinOp) -> &'static str {
    match op {
        BinOp::Add => "+",
        BinOp::Sub => "-",
        BinOp::Mul => "*",
        BinOp::Div => "/",
        BinOp::Mod => "%",
        BinOp::Eq => "==",
        BinOp::Ne => "!=",
        BinOp::Lt => "<",
        BinOp::Le => "<=",
        BinOp::Gt => ">",
        BinOp::Ge => ">=",
        BinOp::And => "&&",
        BinOp::Or => "||",
        BinOp::BitAnd => "&",
        BinOp::BitOr => "|",
        BinOp::BitXor => "^",
        BinOp::Shl => "<<",
        BinOp::Shr => ">>",
        BinOp::Ashr => ">>>",
    }
}

fn wide_operand_cpp(
    value: String,
    source_width: Option<u32>,
    source_signed: bool,
    target_width: u32,
) -> String {
    let words = target_width.div_ceil(32);
    match source_width {
        Some(width) if width == target_width => value,
        Some(width) if source_signed => {
            format!("harc_rt::harc_wide_sext<{words}>({value}, {width}, {target_width})")
        }
        Some(width) => format!("harc_rt::harc_wide_zext<{words}>({value}, {width})"),
        None if source_signed => {
            format!("harc_rt::harc_wide_sext<{words}>({value}, 64, {target_width})")
        }
        None => format!("harc_rt::harc_wide_zext<{words}>({value})"),
    }
}

/// A signed wide ordered-comparison (`< <= > >=`) or `/` `%`, routed to
/// the two's-complement runtime helpers.
///
/// The carriers are unsigned — `HarcWide<N>` and `_harc_u128` define the
/// six by magnitude, so the plain operator answers `-1 > 0` — but the
/// runtime already carries `harc_wide_slt`/`sdiv`/`smod` and their
/// `_u128` twins (proven by `wide_cast_cpp.rs`). Only `slt`/`sdiv`/`smod`
/// exist; the other three comparisons derive from `slt`:
///   `a <= b` == `!(b < a)`, `a > b` == `b < a`, `a >= b` == `!(a < b)`.
///
/// Both operands are sign-extended to their common width first — the
/// same normalization the unsigned pair does with zero-extension —
/// because the helpers compare at one declared `width`. Same-width
/// operands (the common case) sign-extend to themselves, i.e. unchanged.
fn signed_wide_binary_cpp(
    cx: &ECx<'_>,
    op: BinOp,
    a: &Expr,
    b: &Expr,
) -> Result<String, EmitError> {
    let aw = expr_binary_operand_width(cx, a);
    let bw = expr_binary_operand_width(cx, b);
    let width = aw.max(bw).expect("caller gated on a wide operand width");
    let a_cpp = wide_operand_to_width(cx, a, aw, width)?;
    let b_cpp = wide_operand_to_width(cx, b, bw, width)?;
    // `harc_wide_*` for a `HarcWide<N>` carrier (>128), the `_u128`
    // twin for the 65..=128 tier.
    let (lt, div, rem) = if width > 128 {
        (
            format!("harc_rt::harc_wide_slt({a_cpp}, {b_cpp}, {width})"),
            format!("harc_rt::harc_wide_sdiv_checked({a_cpp}, {b_cpp}, {width})"),
            format!("harc_rt::harc_wide_smod_checked({a_cpp}, {b_cpp}, {width})"),
        )
    } else {
        let a_u = format!("(_harc_u128)({a_cpp})");
        let b_u = format!("(_harc_u128)({b_cpp})");
        (
            format!("harc_rt::harc_slt_u128({a_u}, {b_u}, {width})"),
            format!("harc_rt::harc_sdiv_u128_checked({a_u}, {b_u}, {width})"),
            format!("harc_rt::harc_smod_u128_checked({a_u}, {b_u}, {width})"),
        )
    };
    // `lt(x, y)` is `x < y`; the reversed and negated spellings give the
    // other three comparisons.
    let lt_of = |x: &str, y: &str| {
        if width > 128 {
            format!("harc_rt::harc_wide_slt({x}, {y}, {width})")
        } else {
            format!("harc_rt::harc_slt_u128((_harc_u128)({x}), (_harc_u128)({y}), {width})")
        }
    };
    Ok(match op {
        BinOp::Lt => lt,
        BinOp::Gt => lt_of(&b_cpp, &a_cpp),
        BinOp::Le => format!("(!{})", lt_of(&b_cpp, &a_cpp)),
        BinOp::Ge => format!("(!{})", lt_of(&a_cpp, &b_cpp)),
        BinOp::Div => div,
        BinOp::Mod => rem,
        _ => unreachable!("signed_wide_binary_cpp called for a non-signed-wide operator"),
    })
}

/// Sign-extend one operand of a signed wide comparison/division to the
/// pair's common width. Same width → unchanged; narrower → `sext` on the
/// carrier tier the common width selects.
/// Bring one operand of a signed wide comparison / division / width-aware
/// equality to the pair's common width, on the carrier that width
/// selects — sign-extending a genuinely signed operand, zero-extending
/// otherwise. Both spellings mask off the bits above the width, so the
/// results compare and divide by value.
///
/// The sign decision is NOT `expr_is_signed` alone: that reports a
/// widthless POSITIVE literal as signed (it promotes as `int64_t` in C++
/// arithmetic), but such a literal's minimal width puts a 1 in its top
/// bit — `4` is `0b100`, width 3 — so sign-extending it from that width
/// would read it as negative and turn `q == 4` into `q == -4`. A bare
/// non-negative literal, and a logical-not (always 0/1), zero-extend.
/// The same carve-out `scalar_assignment_expr_cpp` makes for the store
/// side.
fn wide_operand_to_width(
    cx: &ECx<'_>,
    e: &Expr,
    source_width: Option<u32>,
    target_width: u32,
) -> Result<String, EmitError> {
    let cpp = expr_cpp(cx, e)?;
    let signed = match e {
        Expr::Literal {
            ty: crate::ir::IrType::Unknown,
            ..
        }
        | Expr::Unary(UnOp::Not, _) => false,
        _ => expr_is_signed(cx, e),
    };
    Ok(if signed {
        signed_wide_operand_cpp(cpp, source_width, target_width)
    } else {
        unsigned_wide_operand_cpp(cpp, source_width, target_width)
    })
}

/// Zero-extend one operand of a width-aware `==`/`!=` to the pair's
/// common width, on the carrier that width selects. The mirror of
/// `signed_wide_operand_cpp` for an unsigned operand — both mask off the
/// bits above the width, so the resulting carriers compare by value.
fn unsigned_wide_operand_cpp(
    value: String,
    source_width: Option<u32>,
    target_width: u32,
) -> String {
    if target_width > 128 {
        let words = target_width.div_ceil(32);
        return match source_width {
            Some(w) if w == target_width => {
                format!("harc_rt::harc_wide_mask_bits({value}, {target_width})")
            }
            Some(w) => format!("harc_rt::harc_wide_zext<{words}>({value}, {w})"),
            None => format!("harc_rt::harc_wide_zext<{words}>({value})"),
        };
    }
    format!("(((_harc_u128)({value})) & harc_rt::harc_mask_u128({target_width}))")
}

fn signed_wide_operand_cpp(value: String, source_width: Option<u32>, target_width: u32) -> String {
    match source_width {
        // Same width still MASKS to the width, not a pass-through: the
        // operand may carry unmasked padding above the width (an
        // unmasked `0 - q` subtraction, or the full-carrier sign
        // extension of the converting constructor), and a raw
        // `operator==` over all carrier words would see it. `slt`/`sdiv`
        // mask internally so this is only redundant, never wrong, on
        // that path.
        Some(w) if w == target_width && target_width > 128 => {
            format!("harc_rt::harc_wide_mask_bits({value}, {target_width})")
        }
        Some(w) if w == target_width => {
            format!("(((_harc_u128)({value})) & harc_rt::harc_mask_u128({target_width}))")
        }
        Some(w) if target_width > 128 => {
            let words = target_width.div_ceil(32);
            format!("harc_rt::harc_wide_sext<{words}>({value}, {w}, {target_width})")
        }
        Some(w) => format!("harc_rt::harc_sext_u128((_harc_u128)({value}), {w}, {target_width})"),
        None if target_width > 128 => {
            let words = target_width.div_ceil(32);
            format!("harc_rt::harc_wide_sext<{words}>({value}, 64, {target_width})")
        }
        None => format!("harc_rt::harc_sext_u128((_harc_u128)({value}), 64, {target_width})"),
    }
}

fn coerce_unsigned_wide_pair(
    cx: &ECx<'_>,
    lhs: &Expr,
    rhs: &Expr,
    lhs_cpp: String,
    rhs_cpp: String,
) -> (String, String) {
    let lhs_width = expr_binary_operand_width(cx, lhs);
    let rhs_width = expr_binary_operand_width(cx, rhs);
    let Some(target_width) = lhs_width.max(rhs_width).filter(|width| *width > 128) else {
        return (lhs_cpp, rhs_cpp);
    };
    let lhs_signed = expr_is_signed(cx, lhs);
    let rhs_signed = expr_is_signed(cx, rhs);
    let target_is_unsigned = lhs_width.is_some_and(|w| w == target_width && !lhs_signed)
        || rhs_width.is_some_and(|w| w == target_width && !rhs_signed);
    if !target_is_unsigned {
        return (lhs_cpp, rhs_cpp);
    }

    let needs_signed_extension = |expr: &Expr, signed: bool| {
        signed
            && !matches!(
                expr,
                Expr::Literal {
                    ty: crate::ir::IrType::Unknown,
                    ..
                }
            )
    };
    (
        wide_operand_cpp(
            lhs_cpp,
            lhs_width,
            needs_signed_extension(lhs, lhs_signed),
            target_width,
        ),
        wide_operand_cpp(
            rhs_cpp,
            rhs_width,
            needs_signed_extension(rhs, rhs_signed),
            target_width,
        ),
    )
}

/// Sign-extend signed scalar operands to their common carrier width before
/// native arithmetic. Neither the `_harc_u128` nor `HarcWide<N>` carrier
/// retains the source expression's declared sign width when a masked
/// negative result is promoted; without this normalization a narrower
/// signed result is treated as a positive value by the native operator.
fn coerce_signed_wide_pair(
    cx: &ECx<'_>,
    lhs: &Expr,
    rhs: &Expr,
) -> Result<(String, String), EmitError> {
    let lhs_width = expr_binary_operand_width(cx, lhs);
    let rhs_width = expr_binary_operand_width(cx, rhs);
    let Some(target_width) = lhs_width
        .max(rhs_width)
        .filter(|width| *width > 64)
    else {
        return Ok((expr_cpp(cx, lhs)?, expr_cpp(cx, rhs)?));
    };
    Ok((
        wide_operand_to_width(cx, lhs, lhs_width, target_width)?,
        wide_operand_to_width(cx, rhs, rhs_width, target_width)?,
    ))
}

fn truthy_cpp(cx: &ECx<'_>, expr: &Expr, rendered: String) -> String {
    if expr_static_width(cx, expr).is_some_and(|width| width > 128) {
        format!("!harc_rt::harc_wide_is_zero({rendered})")
    } else {
        rendered
    }
}

/// Typed SV trees consume raw port bit patterns; signed interpretation belongs
/// to their explicit conversions, not the backend host carrier.
pub(super) fn sv_index_cpp(
    cx: &ECx<'_>,
    port: &PortRef,
) -> Result<Option<(String, String, Option<u32>)>, EmitError> {
    let Some(lane) = &port.lane else {
        return Ok(None);
    };
    let expr = match lane {
        crate::ir::LaneIndex::Const(n) => Expr::Literal {
            value: *n,
            ty: crate::ir::IrType::UInt(Some(64)),
        },
        crate::ir::LaneIndex::Var(e) => *e.clone(),
    };
    let typed = crate::ir::integer_semantics::resolve(
        &expr,
        &|e| match e {
            Expr::Local(id) => local_ir_type(cx, *id).cloned(),
            Expr::Port(p) => p.value_type.clone(),
            _ => None,
        },
        None,
    )
    .map_err(|e| EmitError(e.to_string()))?;
    let mut index = super::sv_integer::render(&typed, &|leaf| sv_leaf_cpp(cx, leaf))?;
    let packed = lane_width(cx, port);
    let plan = cx
        .dut_access
        .ok_or_else(|| EmitError("SV indexed access requires a DUT access plan".into()))?;
    let entry = plan.resolve(port).map_err(|e| EmitError(e.to_string()))?;
    let metadata = plan
        .interface()
        .port(&port.port_path[0])
        .ok_or_else(|| EmitError("SV indexed port requires interface metadata".into()))?;
    let count = if let Some(width) = packed {
        entry.width() / width
    } else {
        metadata
            .unpacked_elements()
            .ok_or_else(|| EmitError("SV indexed port has no element count".into()))?
    };
    let (left, right) = metadata
        .sv_index_range()
        .unwrap_or((i64::from(count) - 1, 0));
    // Work entirely in unsigned 128-bit arithmetic. Sign extension preserves
    // negative source indices; subtracting the declared minimum maps valid
    // signed bounds into [0,count). Reject huge unsigned values before this
    // subtraction so they cannot alias negative declared indices.
    let sign_extend = if typed.ty.signed && typed.ty.width < 128 {
        format!(
            "n = (n ^ (static_cast<_harc_u128>(1) << {b})) - (static_cast<_harc_u128>(1) << {b});",
            b = typed.ty.width - 1
        )
    } else {
        String::new()
    };
    let unsigned_guard = if typed.ty.signed {
        ""
    } else {
        "if (n > 9223372036854775807ULL) return ~static_cast<_harc_u128>(0);"
    };
    let low = left.min(right) as i128 as u128;
    let low_cpp = format!(
        "((static_cast<_harc_u128>({}ULL) << 64) | {}ULL)",
        low >> 64,
        low as u64
    );
    let offset = if packed.is_some() && left < right {
        format!("{}ULL - delta", count - 1)
    } else {
        "delta".into()
    };
    index = format!("([](_harc_u128 n) -> _harc_u128 {{ {sign_extend} {unsigned_guard} auto delta = n - {low_cpp}; return delta < {count}ULL ? {offset} : ~static_cast<_harc_u128>(0); }}({index}))");
    let bound = format!("{count}ULL");
    Ok(Some((index, bound, packed)))
}

pub(super) fn sv_leaf_cpp(cx: &ECx<'_>, expr: &Expr) -> Result<String, EmitError> {
    match expr {
        Expr::Port(port) => {
            let signal = port_signal(cx,port)?;
            if let Some((index,bound,packed)) = sv_index_cpp(cx,port)? {
                let value = if let Some(width) = packed {
                    format!("(static_cast<_harc_u128>(harc_rt::harc_read(signal)) >> (static_cast<unsigned>(idx) * {width}))")
                } else { "harc_rt::harc_read(signal[static_cast<size_t>(idx)])".into() };
                let bound = if packed.is_some() { bound } else { "std::size(signal)".into() };
                Ok(format!("([](auto& signal, _harc_u128 idx) -> _harc_u128 {{ return idx < {bound} ? static_cast<_harc_u128>({value}) : 0; }}({signal}, {index}))"))
            } else { Ok(format!("harc_rt::harc_read({signal})")) }
        }
        _ => expr_cpp(cx, expr),
    }
}

pub(super) fn truthy_expr_cpp(cx: &ECx<'_>, expr: &Expr) -> Result<String, EmitError> {
    if let Some(conditions) = &cx.func.sv_conditions {
        for condition in conditions {
            let block = &cx.func.blocks[condition.block.index()];
            let original = match condition.statement {
                Some(index) => match &block.stmts[index] {
                    Stmt::AssertCheck { cond, .. } | Stmt::AssumeCheck { cond, .. } => Some(cond),
                    _ => None,
                },
                None => match &block.terminator {
                    crate::ir::Terminator::Branch(cond, ..) => Some(cond),
                    _ => None,
                },
            };
            if original.is_some_and(|original| std::ptr::eq(original, expr)) {
                let value =
                    super::sv_integer::render(&condition.expression, &|leaf| sv_leaf_cpp(cx, leaf))?;
                return Ok(format!("(({value}) != 0ULL)"));
            }
        }
        return Err(EmitError(
            "SV integer semantics: condition has no resolved source expression".into(),
        ));
    }
    Ok(truthy_cpp(cx, expr, expr_cpp(cx, expr)?))
}

/// Render an unsigned scalar for a host timing/count API. Wide carriers
/// are narrowed explicitly and saturate at the consumer's maximum instead
/// of relying on ambiguous C++ conversion operators or wrapping casts.
pub(super) fn bounded_count_expr_cpp(
    cx: &ECx<'_>,
    expr: &Expr,
    limit: u64,
) -> Result<String, EmitError> {
    let rendered = expr_cpp(cx, expr)?;
    if let Expr::Literal { value, ty } = expr {
        let negative = match ty {
            crate::ir::IrType::SInt(Some(width @ 1..=64)) => {
                (*value & (1u64 << (width - 1))) != 0
            }
            crate::ir::IrType::SInt(None) => (*value as i64) < 0,
            _ => false,
        };
        if negative {
            return Ok("0ULL".to_string());
        }
        return Ok(if *value <= limit {
            rendered
        } else {
            format!("{limit}ULL")
        });
    }
    let width_fits = |width: u32| match width {
        0 => true,
        1..=63 => (1u64 << width) - 1 <= limit,
        64 => limit == u64::MAX,
        _ => false,
    };
    let width = expr_static_width(cx, expr);
    // A source-level unary minus denotes a signed count even when its
    // magnitude literal is 2^63 and therefore does not itself fit i64.
    // Count conversion clamps that negative boundary to zero instead of
    // reinterpreting it as a huge unsigned wait.
    let signed = expr_is_signed(cx, expr) || matches!(expr, Expr::Unary(UnOp::Neg, _));
    Ok(match (width, signed) {
        (Some(width), true) if width > 128 => {
            format!(
                "([&] {{ auto _harc_count = ({rendered}); return harc_rt::harc_wide_get_bit(_harc_count, {}) ? 0ULL : harc_rt::harc_wide_shift_count(_harc_count, {limit}ULL); }}())",
                width - 1
            )
        }
        (Some(width), false) if width > 128 => {
            format!("harc_rt::harc_wide_shift_count({rendered}, {limit}ULL)")
        }
        (Some(width), true) if width > 64 => {
            format!(
                "([&] {{ _harc_u128 _harc_count = (_harc_u128)({rendered}); return ((_harc_count >> {}) & 1) != 0 ? 0ULL : harc_rt::harc_u128_shift_count(_harc_count, {limit}ULL); }}())",
                width - 1
            )
        }
        (Some(width), false) if width > 64 => {
            format!("harc_rt::harc_u128_shift_count((_harc_u128)({rendered}), {limit}ULL)")
        }
        (Some(width), false) if width_fits(width) => rendered,
        (_, true) => {
            format!("([&] {{ int64_t _harc_count = (int64_t)({rendered}); return _harc_count <= 0 ? 0ULL : harc_rt::harc_u64_shift_count((uint64_t)_harc_count, {limit}ULL); }}())")
        }
        _ => format!("harc_rt::harc_u64_shift_count((uint64_t)({rendered}), {limit}ULL)"),
    })
}

/// Render a value into an explicitly declared scalar destination. This is
/// primarily needed for >128-bit unsigned storage: C++ construction from a
/// negative scalar zero-fills upper words, while HARC assignment uses the
/// destination width and therefore requires sign extension modulo 2^N.
pub(super) fn scalar_assignment_expr_cpp(
    cx: &ECx<'_>,
    value: &Expr,
    destination: &crate::ir::IrType,
) -> Result<String, EmitError> {
    let rendered = expr_cpp(cx, value)?;
    let target_width = match destination {
        crate::ir::IrType::UInt(Some(width)) | crate::ir::IrType::SInt(Some(width)) => width,
        _ => return Ok(rendered),
    };
    let source_width = expr_binary_operand_width(cx, value);
    let source_signed = match value {
        Expr::Literal {
            ty: crate::ir::IrType::Unknown,
            ..
        }
        | Expr::Unary(UnOp::Not, _) => false,
        _ => expr_is_signed(cx, value),
    };
    // A width-erased value (no static width: arithmetic over an untyped
    // loop variable or `let`, say) lives in a 64-bit host carrier. Widened
    // into a signed destination wider than 64 bits it sign-extends from
    // bit 63, exactly as it would into a `sint<N>` of 64 bits or fewer
    // (where the `int64_t` carrier already holds it sign-extended): `0 - i`
    // with `i == 4` is -4 in a `sint<70>`, not 2^64 - 4.
    let (source_width, source_signed) =
        if matches!(destination, crate::ir::IrType::SInt(_)) && source_width.is_none() {
            (Some(64), true)
        } else {
            (source_width, source_signed)
        };
    if *target_width <= 128 {
        if *target_width > 64
            && source_signed
            && source_width.is_some_and(|source_width| source_width < *target_width)
        {
            return Ok(format!(
                "harc_rt::harc_sext_u128(static_cast<_harc_u128>({rendered}), {}, {target_width})",
                source_width.expect("checked")
            ));
        }
        return Ok(rendered);
    }
    let coerced = wide_operand_cpp(rendered, source_width, source_signed, *target_width);
    Ok(format!(
        "harc_rt::harc_wide_mask_bits({coerced}, {target_width})"
    ))
}

/// The carrier tier a scalar width is held in: 64-bit host scalar,
/// `_harc_u128`, or `HarcWide<N>`.
fn carrier_tier(width: u32) -> u8 {
    match width {
        0..=64 => 0,
        65..=128 => 1,
        _ => 2,
    }
}

/// ARCH static width of an operand for result-width arithmetic, and
/// whether it is an untyped literal (which adapts to its peer). Mirrors the
/// lowering's `arch_shape` (spec §2.4): `+ -` add a bit, `*` sums, `/ % <<
/// >>` keep the left width, `| ^` the wider, `&` the narrower unsigned.
fn arch_operand_width(cx: &ECx<'_>, e: &Expr) -> Option<(u32, bool)> {
    match e {
        Expr::Literal {
            value,
            ty: crate::ir::IrType::Unknown,
        } => Some(((64 - value.leading_zeros()).max(1), true)),
        Expr::Literal {
            ty: crate::ir::IrType::UInt(None) | crate::ir::IrType::SInt(None),
            ..
        } => None,
        Expr::Unary(UnOp::Neg | UnOp::BitNot, inner) => arch_operand_width(cx, inner),
        Expr::Binary(op, a, b) => {
            let (aw, al) = arch_operand_width(cx, a)?;
            if matches!(op, BinOp::Shl | BinOp::Shr) {
                return Some((aw, al));
            }
            let (bw, bl) = arch_operand_width(cx, b)?;
            let width = match op {
                BinOp::Add | BinOp::Sub => aw.max(bw) + 1,
                BinOp::Mul => aw + bw,
                BinOp::Div | BinOp::Mod => aw,
                BinOp::BitOr | BinOp::BitXor => aw.max(bw),
                BinOp::BitAnd => aw.min(bw),
                _ => return None,
            };
            Some((width, al && bl))
        }
        Expr::Ternary(_, t, f) => {
            let (tw, tl) = arch_operand_width(cx, t)?;
            let (fw, fl) = arch_operand_width(cx, f)?;
            Some((tw.max(fw), tl && fl))
        }
        _ => expr_static_width(cx, e).map(|w| (w, false)),
    }
}

/// `+ - *` under ARCH result widths, when the width matters: the result
/// crosses its operands' carrier tier (promote both operands to the
/// result's carrier first), or an unsigned difference must be reduced to
/// its result width. `None` leaves the ordinary emission in place.
fn arch_arithmetic_cpp(
    cx: &ECx<'_>,
    op: BinOp,
    a: &Expr,
    b: &Expr,
) -> Result<Option<String>, EmitError> {
    if !matches!(op, BinOp::Add | BinOp::Sub | BinOp::Mul) || low_bits_only() {
        return Ok(None);
    }
    let (Some((aw, a_lit)), Some((bw, b_lit))) =
        (arch_operand_width(cx, a), arch_operand_width(cx, b))
    else {
        return Ok(None);
    };
    if a_lit && b_lit {
        return Ok(None);
    }
    let width = match op {
        BinOp::Mul => aw + bw,
        _ => aw.max(bw) + 1,
    };
    let sym = match op {
        BinOp::Add => "+",
        BinOp::Sub => "-",
        _ => "*",
    };
    let signed = (a_lit || expr_is_signed(cx, a)) && (b_lit || expr_is_signed(cx, b));
    let crosses = needs_result_carrier(width, aw.max(bw), signed);
    let reduce = matches!(op, BinOp::Sub) && !signed && width < 64;
    if !crosses && !reduce {
        return Ok(None);
    }
    if !crosses {
        let (a_cpp, b_cpp) = (expr_cpp(cx, a)?, expr_cpp(cx, b)?);
        return Ok(Some(format!(
            "((uint64_t)(((uint64_t)(({a_cpp}) - ({b_cpp}))) & 0x{:X}ULL))",
            (1u64 << width) - 1
        )));
    }
    let a_cpp = wide_operand_to_width(cx, a, Some(aw), width)?;
    let b_cpp = wide_operand_to_width(cx, b, Some(bw), width)?;
    let raw = format!("(({a_cpp}) {sym} ({b_cpp}))");
    Ok(Some(if signed {
        raw
    } else if width > 128 {
        format!("harc_rt::harc_wide_mask_bits({raw}, {width})")
    } else {
        format!("harc_rt::harc_trunc_u128({raw}, {width})")
    }))
}

/// The ARCH width of a `+ - *` whose result crosses its operands' carrier
/// tier: `arch_arithmetic_cpp` computes it in the result's carrier, so its
/// consumers see that width, not the operands'.
fn arch_crossing_width(cx: &ECx<'_>, e: &Expr) -> Option<u32> {
    let Expr::Binary(BinOp::Add | BinOp::Sub | BinOp::Mul, a, b) = e else {
        return None;
    };
    if low_bits_only() {
        return None;
    }
    let ((aw, a_lit), (bw, b_lit)) = (arch_operand_width(cx, a)?, arch_operand_width(cx, b)?);
    let (width, _) = arch_operand_width(cx, e)?;
    let signed = (a_lit || expr_is_signed(cx, a)) && (b_lit || expr_is_signed(cx, b));
    (!(a_lit && b_lit) && needs_result_carrier(width, aw.max(bw), signed)).then_some(width)
}

/// Does a `width`-bit ARCH result need its operands promoted to the
/// result's carrier first? Yes when the result crosses a carrier tier, when
/// a `HarcWide<N>` result needs more words than its operands, and for a
/// signed operation on wide operands: those hold their declared-width
/// pattern, not a carrier-wide sign extension, so the bits above the
/// operand width are not the sign until the operand is extended.
fn needs_result_carrier(width: u32, operand_width: u32, signed: bool) -> bool {
    carrier_tier(width) > carrier_tier(operand_width)
        || (width > 128 && width.div_ceil(32) > operand_width.div_ceil(32))
        || (signed && operand_width > 64)
}

fn expr_binary_operand_width(cx: &ECx<'_>, value: &Expr) -> Option<u32> {
    if let Some(width) = arch_crossing_width(cx, value) {
        return Some(width);
    }
    if let Expr::Literal { value, ty } = value {
        return match ty {
            crate::ir::IrType::Unknown => Some((64 - value.leading_zeros()).max(1)),
            crate::ir::IrType::Bool => Some(1),
            crate::ir::IrType::UInt(Some(width)) | crate::ir::IrType::SInt(Some(width)) => {
                Some(*width)
            }
            crate::ir::IrType::UInt(None) | crate::ir::IrType::SInt(None) => Some(64),
            _ => None,
        };
    }
    expr_static_width(cx, value).max(expr_shift_width(cx, value))
}

fn shift_lhs_width(cx: &ECx<'_>, lhs: &Expr) -> Option<u32> {
    if let Expr::Literal { ty, .. } = lhs {
        // A widthless literal uses the scalar runtime carrier.  Its value's
        // significant-bit width is useful for arithmetic promotion, but not
        // for shift saturation: `1 << 3` must not clamp at one bit.
        return match ty {
            crate::ir::IrType::UInt(Some(width)) | crate::ir::IrType::SInt(Some(width)) => {
                Some(*width)
            }
            crate::ir::IrType::Bool => Some(1),
            _ => Some(64),
        };
    }
    // A carrier-crossing `+ - *` is held in its result's carrier, also
    // through a conditional or a `-`/`~` over one.
    if let Some(width) = held_crossing_width(cx, lhs) {
        return Some(width);
    }
    expr_shift_width(cx, lhs)
}

/// The carrier width of a value that holds a carrier-crossing `+ - *`
/// result: the operation itself, a conditional with such an arm, or a
/// unary `-`/`~` over one.
fn held_crossing_width(cx: &ECx<'_>, e: &Expr) -> Option<u32> {
    match e {
        Expr::Binary(..) => arch_crossing_width(cx, e),
        Expr::Ternary(_, t, f) => {
            let (tw, fw) = (held_crossing_width(cx, t), held_crossing_width(cx, f));
            if tw.is_none() && fw.is_none() {
                return None;
            }
            tw.max(fw)
                .max(expr_static_width(cx, t))
                .max(expr_static_width(cx, f))
        }
        Expr::Unary(UnOp::Neg | UnOp::BitNot, inner) => held_crossing_width(cx, inner),
        _ => None,
    }
}

/// The left operand's declared width when it is exact — the width the
/// value is known to have, not an upper bound or a carrier width. A typed
/// local, field, cast, width method or slice has one; so do `~`, bitwise
/// `& | ^` of exact operands (width-less literals take the other side's
/// width) and a nested shift. A bare DUT-port read is width-erased in HARC
/// (spec §2, `+%`), and the result width of `+ - * / %` and unary `-` is not
/// tracked here, so those shift in the 64-bit carrier. A `bool` is not a
/// bit-vector operand.
fn shift_declared_width(cx: &ECx<'_>, e: &Expr) -> Option<u32> {
    let is_untyped_literal =
        |e: &Expr| matches!(e, Expr::Literal { ty: crate::ir::IrType::Unknown, .. });
    match e {
        Expr::Literal { ty, .. } => match ty {
            crate::ir::IrType::UInt(Some(w)) | crate::ir::IrType::SInt(Some(w)) => Some(*w),
            _ => None,
        },
        Expr::Port(_) | Expr::PortSnapshotLane { .. } => None,
        Expr::Binary(BinOp::BitAnd | BinOp::BitOr | BinOp::BitXor, a, b) => {
            match (is_untyped_literal(a), is_untyped_literal(b)) {
                (true, true) => None,
                (true, false) => shift_declared_width(cx, b),
                (false, true) => shift_declared_width(cx, a),
                (false, false) => {
                    let (aw, bw) = (shift_declared_width(cx, a)?, shift_declared_width(cx, b)?);
                    Some(aw.max(bw))
                }
            }
        }
        Expr::Binary(BinOp::Shl | BinOp::Shr | BinOp::Ashr, a, _) => shift_declared_width(cx, a),
        Expr::Binary(..) => None,
        Expr::Unary(UnOp::BitNot, inner) => shift_declared_width(cx, inner),
        Expr::Unary(..) => None,
        Expr::Ternary(_, t, f) => {
            let (tw, fw) = (shift_declared_width(cx, t)?, shift_declared_width(cx, f)?);
            (tw == fw).then_some(tw)
        }
        Expr::BitSlice { hi, lo, .. } => Some(hi - lo + 1),
        Expr::WidthCast { width, .. } => Some(*width),
        Expr::Local(id) => match local_ir_type(cx, *id) {
            Some(crate::ir::IrType::UInt(Some(w)) | crate::ir::IrType::SInt(Some(w))) => Some(*w),
            _ => None,
        },
        _ => expr_static_width(cx, e),
    }
}

fn shift_count_cpp(cx: &ECx<'_>, rhs: &Expr, rendered: &str, limit: u32) -> String {
    match expr_static_width(cx, rhs) {
        Some(width) if width > 128 => {
            format!("harc_rt::harc_wide_shift_count({rendered}, {limit})")
        }
        Some(width) if width > 64 => {
            format!("harc_rt::harc_u128_shift_count((_harc_u128)({rendered}), {limit})")
        }
        _ => rendered.to_string(),
    }
}

fn un_op_cpp(op: UnOp) -> &'static str {
    match op {
        UnOp::Neg => "-",
        UnOp::Not => "!",
        UnOp::BitNot | UnOp::BitNotHost => "~",
    }
}

fn bit_not_cpp(e: &str, width: Option<u32>, signed: bool) -> String {
    match width {
        // A `sint<N>` (N < 64) is a sign-extended VALUE in its `int64_t`
        // carrier, so the complement of that carrier is already the
        // sign-extended N-bit complement: `~sint<8>(5)` is -6, not 250.
        Some(w) if w < 64 && signed => format!("((int64_t)(~((int64_t)({e}))))"),
        Some(w) if w < 64 => {
            let mask = (1u64 << w) - 1;
            format!("((uint64_t)((~({e}) & 0x{mask:X}ULL)))")
        }
        Some(64) | None => format!("~({e})"),
        Some(w) if w <= 128 => format!("harc_rt::harc_trunc_u128((~((_harc_u128)({e}))), {w})"),
        Some(w) => format!("harc_rt::harc_wide_mask_bits(~({e}), {w})"),
    }
}

pub(super) fn expr_static_width(cx: &ECx<'_>, e: &Expr) -> Option<u32> {
    match e {
        Expr::Literal { ty, .. } => ir_type_width(ty),
        Expr::WideLiteral(words) => words.len().checked_mul(32).map(|width| width as u32),
        Expr::Local(id) => local_ir_type(cx, *id).and_then(ir_type_width),
        Expr::Port(p) => cx
            .dut_access
            .and_then(|plan| plan.resolve(p).ok().map(|access| access.width_for(p)))
            .or(p.width),
        Expr::PortSnapshotLane { port, .. } => cx
            .dut_access
            .and_then(|plan| plan.resolve(port).ok())
            .and_then(|access| access.lane_value_type())
            .as_ref()
            .and_then(ir_type_width)
            .or_else(|| lane_width(cx, port)),
        Expr::RecordField {
            local, field, path, ..
        } => cx
            .func
            .locals
            .get(local.index())
            .and_then(|l| {
                record_path_type(cx, l.ty.clone(), std::iter::once(field).chain(path.iter()))
            })
            .and_then(|ty| ir_type_width(&ty)),
        Expr::TbField(field) => owner_tb(cx)
            .and_then(|tb| tb.scalar_fields.iter().find(|f| f.name == *field))
            .and_then(|f| ir_type_width(&f.ty)),
        Expr::TransactorState { instance, field } => state_transactor(cx, instance)
            .and_then(|t| t.state_fields.iter().find(|f| f.name == *field))
            .and_then(|f| match &f.kind {
                crate::ir::StateFieldKind::Scalar { ty, .. } => ir_type_width(ty),
                _ => None,
            }),
        Expr::TransactorStateRecordField {
            instance,
            field,
            path,
            ..
        } => state_transactor(cx, instance)
            .and_then(|t| t.state_fields.iter().find(|f| f.name == *field))
            .and_then(|f| match f.kind {
                crate::ir::StateFieldKind::Record { record } => {
                    record_path_type(cx, crate::ir::IrType::Record(record), path.iter())
                }
                crate::ir::StateFieldKind::FixedVec {
                    ty: crate::ir::IrType::FixedVec { ref elem, .. },
                } if path.is_empty() => Some((**elem).clone()),
                _ => None,
            })
            .and_then(|ty| ir_type_width(&ty)),
        Expr::ComponentField { base, field } => {
            let path: Vec<String> = field.split('.').map(str::to_string).collect();
            let root = path.first().map(String::as_str).unwrap_or_default();
            component_of_base(cx, base)
                .and_then(|c| c.fields.iter().find(|f| f.name == root))
                .and_then(|f| match f.kind {
                    crate::ir::ComponentFieldKind::Scalar { ref ty, .. } => ir_type_width(ty),
                    crate::ir::ComponentFieldKind::Record { record } => {
                        record_path_type(cx, crate::ir::IrType::Record(record), path[1..].iter())
                            .and_then(|ty| ir_type_width(&ty))
                    }
                    _ => None,
                })
        }
        Expr::ComponentVecElement {
            base,
            field,
            inner_index,
            ..
        } => component_vec_elem_type(cx, base, field, inner_index.is_some())
            .as_ref()
            .and_then(ir_type_width),
        Expr::TbFieldVecElement {
            field, inner_index, ..
        } => owner_tb(cx)
            .and_then(|tb| tb.scalar_fields.iter().find(|f| f.name == *field))
            .and_then(|f| fixed_vec_ir_elem(&f.ty, inner_index.is_some()))
            .as_ref()
            .and_then(ir_type_width),
        Expr::ScoreboardQuery {
            sb,
            query: crate::ir::ScoreboardQuery::Scalar { scalar },
            ..
        } => cx
            .prog
            .and_then(|p| p.scoreboards.get(sb.index()))
            .and_then(|s| s.fields.iter().find(|f| f.name == *scalar))
            .and_then(|f| match &f.kind {
                crate::ir::ScoreboardFieldKind::Scalar { ty, .. } => ir_type_width(ty),
                _ => None,
            }),
        Expr::TbQueueQuery { query, .. }
        | Expr::TransactorStateQueueQuery { query, .. }
        | Expr::ComponentQueueQuery { query, .. }
        | Expr::ScoreboardQuery { query, .. } => {
            query.value_type().as_ref().and_then(ir_type_width)
        }
        Expr::SeqIndex {
            seq, inner_index, ..
        } => cx
            .func
            .locals
            .get(seq.index())
            .and_then(|local| match &local.ty {
                crate::ir::IrType::RecordSeq(record) => Some(crate::ir::IrType::Record(*record)),
                crate::ir::IrType::Seq(element) => Some((**element).clone()),
                crate::ir::IrType::FixedVec { .. } => {
                    fixed_vec_ir_elem(&local.ty, inner_index.is_some())
                }
                _ => None,
            })
            .as_ref()
            .and_then(ir_type_width),
        Expr::RegRead { mirror, field, .. } => cx
            .func
            .locals
            .get(mirror.index())
            .and_then(|local| record_path_type(cx, local.ty.clone(), std::iter::once(field)))
            .as_ref()
            .and_then(ir_type_width),
        Expr::TemporalSlot {
            slot,
            kind: crate::ir::TemporalFn::Past,
        } => cx.temporal_widths.get(*slot as usize).copied().flatten(),
        Expr::TemporalSlot { .. } => Some(1),
        Expr::Binary(op, a, b) => match op {
            BinOp::Eq
            | BinOp::Ne
            | BinOp::Lt
            | BinOp::Le
            | BinOp::Gt
            | BinOp::Ge
            | BinOp::And
            | BinOp::Or => Some(1),
            BinOp::Shl | BinOp::Shr | BinOp::Ashr => shift_lhs_width(cx, a),
            // A `+ - *` that crosses its operands' carrier tier is computed
            // in its result's carrier (`arch_arithmetic_cpp`), so that is
            // the width its consumers see.
            _ => arch_crossing_width(cx, e)
                .or_else(|| expr_static_width(cx, a).max(expr_static_width(cx, b))),
        },
        Expr::Unary(UnOp::Not, _) => Some(1),
        Expr::Unary(UnOp::BitNotHost, _) => None,
        Expr::Unary(_, inner) => expr_static_width(cx, inner),
        Expr::Ternary(_, t, f) => expr_static_width(cx, t).max(expr_static_width(cx, f)),
        Expr::BitSlice { hi, lo, .. } => Some(hi - lo + 1),
        Expr::WidthCast { width, .. } => Some(*width),
        Expr::Call(CallTarget::Helper { ret, .. } | CallTarget::ExternFn { ret, .. }, _) => {
            ir_type_width(ret)
        }
        Expr::Call(CallTarget::TransactorSelfMethod { function, .. }, _) => {
            callable_return_ir_type(cx, *function)
                .as_ref()
                .and_then(ir_type_width)
        }
        Expr::CycleCount | Expr::ErrorCount => Some(64),
        _ => None,
    }
}

/// Conservative width propagation for shift operands. Unlike the ordinary
/// expression-width helper, this takes the maximum known operand/branch
/// width so a wide value cannot hide behind a narrow sibling and reach the
/// TB-IR emitter's 64-bit shift implementation. The one narrowing case is
/// `&`: a mask genuinely bounds the result (`wide & 0xFF` is 8 bits no
/// matter how wide the other operand is), so `&` takes the minimum of its
/// known operand bounds, with literal masks bounded by their significant
/// bits rather than their (widthless) type.
fn expr_shift_width(cx: &ECx<'_>, e: &Expr) -> Option<u32> {
    match e {
        Expr::WideLiteral(words) => words.len().checked_mul(32).map(|w| w as u32),
        Expr::Binary(
            BinOp::Eq
            | BinOp::Ne
            | BinOp::Lt
            | BinOp::Le
            | BinOp::Gt
            | BinOp::Ge
            | BinOp::And
            | BinOp::Or,
            _,
            _,
        ) => Some(1),
        Expr::Binary(BinOp::BitAnd, lhs, rhs) => {
            let bound = |e: &Expr| -> Option<u32> {
                if let Expr::Literal { value, ty } = e {
                    if matches!(ty, crate::ir::IrType::Unknown) {
                        return Some((64 - value.leading_zeros()).max(1));
                    }
                }
                expr_shift_width(cx, e)
            };
            match (bound(lhs), bound(rhs)) {
                (Some(a), Some(b)) if a < b && !expr_is_signed(cx, lhs) => Some(a),
                (Some(a), Some(b)) if b < a && !expr_is_signed(cx, rhs) => Some(b),
                (Some(a), Some(b)) => Some(a.max(b)),
                (w, None) | (None, w) => w,
            }
        }
        Expr::Binary(_, lhs, rhs) => expr_shift_width(cx, lhs).max(expr_shift_width(cx, rhs)),
        Expr::Ternary(_, then_expr, else_expr) => {
            expr_shift_width(cx, then_expr).max(expr_shift_width(cx, else_expr))
        }
        Expr::Unary(UnOp::Not, _) => Some(1),
        Expr::Unary(UnOp::BitNotHost, _) => None,
        Expr::Unary(_, inner) => expr_shift_width(cx, inner),
        Expr::BitSlice { hi, lo, .. } => Some(hi - lo + 1),
        _ => expr_static_width(cx, e),
    }
}

pub(super) fn expr_is_signed(cx: &ECx<'_>, e: &Expr) -> bool {
    match e {
        Expr::Literal { value, ty } => {
            matches!(ty, crate::ir::IrType::SInt(_))
                // Untyped literals are emitted as ordinary C++ integer
                // literals. Values that fit signed int64_t therefore
                // participate in signed usual-arithmetic conversions when
                // combined with a signed expression (for example
                // `(signed_value + 0) >> 1`).
                || matches!(ty, crate::ir::IrType::Unknown) && *value <= i64::MAX as u64
        }
        Expr::Local(id) => {
            local_ir_type(cx, *id).is_some_and(|ty| matches!(ty, crate::ir::IrType::SInt(_)))
        }
        Expr::Port(port) => cx
            .dut_access
            .and_then(|plan| plan.resolve(port).ok())
            .and_then(|access| access.value_type_for(port))
            .or_else(|| port.value_type.clone())
            .is_some_and(|ty| matches!(ty, crate::ir::IrType::SInt(_))),
        Expr::PortSnapshotLane { port, .. } => cx
            .dut_access
            .and_then(|plan| plan.resolve(port).ok())
            .and_then(|access| access.lane_value_type())
            .or_else(|| port.value_type.clone())
            .is_some_and(|ty| matches!(ty, crate::ir::IrType::SInt(_))),
        Expr::Call(CallTarget::Helper { ret, .. } | CallTarget::ExternFn { ret, .. }, _) => {
            matches!(ret, crate::ir::IrType::SInt(_))
        }
        Expr::Call(CallTarget::TransactorSelfMethod { function, .. }, _) => {
            callable_return_ir_type(cx, *function)
                .is_some_and(|ty| matches!(ty, crate::ir::IrType::SInt(_)))
        }
        // Host-state member reads are real C++ struct members whose C
        // type already carries the declared signedness (`int64_t` for a
        // `sint` field — every host-state struct emission maps SInt so).
        // Resolve the declared type through the owning schema so the
        // shift emitter picks the arithmetic form v1's raw member access
        // gets (#524 adversarial-review finding 6 + residual: record
        // fields, `_tb` scalar fields, transactor state, component
        // fields).
        Expr::RecordField {
            local, field, path, ..
        } => {
            let ty = cx
                .func
                .locals
                .get(local.index())
                .map(|l| l.ty.clone())
                .unwrap_or(crate::ir::IrType::Unknown);
            record_path_is_sint(cx, ty, std::iter::once(field).chain(path.iter()))
        }
        Expr::TbField(field) => owner_tb(cx)
            .and_then(|tb| tb.scalar_fields.iter().find(|f| f.name == *field))
            .is_some_and(|f| matches!(f.ty, crate::ir::IrType::SInt(_))),
        Expr::TransactorState { instance, field } => state_transactor(cx, instance)
            .and_then(|t| t.state_fields.iter().find(|f| f.name == *field))
            .is_some_and(|f| {
                matches!(
                    f.kind,
                    crate::ir::StateFieldKind::Scalar {
                        ty: crate::ir::IrType::SInt(_),
                        ..
                    }
                )
            }),
        Expr::TransactorStateRecordField {
            instance,
            field,
            path,
            ..
        } => state_transactor(cx, instance)
            .and_then(|t| t.state_fields.iter().find(|f| f.name == *field))
            .is_some_and(|f| match f.kind {
                crate::ir::StateFieldKind::Record { record } => {
                    record_path_is_sint(cx, crate::ir::IrType::Record(record), path.iter())
                }
                crate::ir::StateFieldKind::FixedVec {
                    ty: crate::ir::IrType::FixedVec { ref elem, .. },
                } if path.is_empty() => matches!(**elem, crate::ir::IrType::SInt(_)),
                _ => false,
            }),
        Expr::ComponentField { base, field } => {
            let path: Vec<String> = field.split('.').map(str::to_string).collect();
            let root = path.first().map(String::as_str).unwrap_or_default();
            component_of_base(cx, base)
                .and_then(|c| c.fields.iter().find(|f| f.name == root))
                .is_some_and(|f| match f.kind {
                    crate::ir::ComponentFieldKind::Scalar {
                        ty: crate::ir::IrType::SInt(_),
                        ..
                    } => true,
                    crate::ir::ComponentFieldKind::Record { record } => {
                        record_path_is_sint(cx, crate::ir::IrType::Record(record), path[1..].iter())
                    }
                    _ => false,
                })
        }
        Expr::ComponentVecElement {
            base,
            field,
            inner_index,
            ..
        } => matches!(
            component_vec_elem_type(cx, base, field, inner_index.is_some()),
            Some(crate::ir::IrType::SInt(_))
        ),
        Expr::TbFieldVecElement {
            field, inner_index, ..
        } => owner_tb(cx)
            .and_then(|tb| tb.scalar_fields.iter().find(|f| f.name == *field))
            .and_then(|f| fixed_vec_ir_elem(&f.ty, inner_index.is_some()))
            .is_some_and(|ty| matches!(ty, crate::ir::IrType::SInt(_))),
        Expr::ScoreboardQuery {
            sb,
            query: crate::ir::ScoreboardQuery::Scalar { scalar },
            ..
        } => cx
            .prog
            .and_then(|p| p.scoreboards.get(sb.index()))
            .and_then(|s| s.fields.iter().find(|f| f.name == *scalar))
            .is_some_and(|f| {
                matches!(
                    f.kind,
                    crate::ir::ScoreboardFieldKind::Scalar {
                        ty: crate::ir::IrType::SInt(_),
                        ..
                    }
                )
            }),
        Expr::TbQueueQuery { query, .. }
        | Expr::TransactorStateQueueQuery { query, .. }
        | Expr::ComponentQueueQuery { query, .. }
        | Expr::ScoreboardQuery { query, .. } => query
            .value_type()
            .is_some_and(|ty| matches!(ty, crate::ir::IrType::SInt(_))),
        Expr::SeqIndex {
            seq, inner_index, ..
        } => cx
            .func
            .locals
            .get(seq.index())
            .and_then(|local| match &local.ty {
                crate::ir::IrType::Seq(element) => Some((**element).clone()),
                crate::ir::IrType::FixedVec { .. } => {
                    fixed_vec_ir_elem(&local.ty, inner_index.is_some())
                }
                _ => None,
            })
            .is_some_and(|ty| matches!(ty, crate::ir::IrType::SInt(_))),
        Expr::RegRead { mirror, field, .. } => cx
            .func
            .locals
            .get(mirror.index())
            .and_then(|local| record_path_type(cx, local.ty.clone(), std::iter::once(field)))
            .is_some_and(|ty| matches!(ty, crate::ir::IrType::SInt(_))),
        Expr::Unary(UnOp::Not, _) => false,
        // `BitNotHost` is v1's UNMASKED host `~`; its signedness is that of
        // its operand under C++ usual-arithmetic conversion, exactly like the
        // width-masked `BitNot` below — NOT unconditionally signed. Hardcoding
        // it signed flipped a following right-shift from logical to arithmetic
        // whenever the operand was an unsigned wide/port value (e.g.
        // `(~(port & sized)) >> k`), silently diverging from v1 (harc#630
        // family). A bare sized literal operand is `Literal { ty: Unknown }`,
        // which `expr_is_signed` already scores signed, so the pure
        // `~sized` case (and `~sized < 0`) is unchanged.
        Expr::Unary(UnOp::BitNotHost, inner) => expr_is_signed(cx, inner),
        Expr::Unary(_, inner) => expr_is_signed(cx, inner),
        Expr::Ternary(_, then_expr, else_expr) => {
            expr_is_signed(cx, then_expr) && expr_is_signed(cx, else_expr)
        }
        Expr::WidthCast { kind, .. } => matches!(kind, WidthCastKind::Sext),
        Expr::Binary(op, lhs, rhs) => match op {
            BinOp::Shl | BinOp::Shr | BinOp::Ashr => expr_is_signed(cx, lhs),
            BinOp::Div | BinOp::Mod => expr_is_signed(cx, lhs) && expr_is_signed(cx, rhs),
            _ => expr_is_signed(cx, lhs) && expr_is_signed(cx, rhs),
        },
        _ => false,
    }
}

/// Walk `segs` from `ty` through record-typed fields and report whether
/// the final leaf is a `sint`. Nested paths descend record fields; `Vec`
/// element reads use the element type carried in the field's `ty`.
fn record_path_is_sint<'a>(
    cx: &ECx<'_>,
    ty: crate::ir::IrType,
    segs: impl Iterator<Item = &'a String>,
) -> bool {
    record_path_type(cx, ty, segs).is_some_and(|ty| matches!(ty, crate::ir::IrType::SInt(_)))
}

fn callable_return_ir_type(
    cx: &ECx<'_>,
    function: crate::ir::FunctionId,
) -> Option<crate::ir::IrType> {
    let function = cx.prog?.functions.get(function.index())?;
    let ret = function.ret?;
    match function.locals.get(ret.index())?.ty.clone() {
        crate::ir::IrType::Unknown => cx
            .dut_access
            .and_then(|plan| plan.inferred_local_type(function.id, ret).cloned()),
        ty => Some(ty),
    }
}

/// Peel a `FixedVec` `IrType` to the element type a `TbFieldVecElement`
/// selects — once for `mem[i]`, twice for a nested `mem[i][j]`. Unlike
/// `component_vec_elem_type` the receiver is already a plain
/// `IrType::FixedVec` (a testbench field's `ty`), so there is no
/// component-field indirection to resolve. Getting
/// this right decides the same two things the component path does: `>>`
/// arithmetic-vs-logical and whether a >64-bit element is truncated to
/// `uint64_t` before use.
fn fixed_vec_ir_elem(ty: &crate::ir::IrType, nested: bool) -> Option<crate::ir::IrType> {
    let outer = match ty {
        crate::ir::IrType::FixedVec { elem, .. } => elem.as_ref(),
        _ => return None,
    };
    if !nested {
        return Some(outer.clone());
    }
    match outer {
        crate::ir::IrType::FixedVec { elem, .. } => Some(elem.as_ref().clone()),
        _ => None,
    }
}

/// The ELEMENT type of the `Vec` a `ComponentVecElement` / -`Write`
/// selects from, for either shape its `field` can take.
///
/// `field` is a member SUFFIX, not always one name. A component field
/// declared `Vec<T, N>` gives the single name `own`; a `Vec<T, N>` LEAF
/// inside a component RECORD field gives a dotted path (`a.data`). The
/// arms here used to do `fields.iter().find(|f| f.name == *field)`,
/// which can never match a dotted one — so every dotted element read
/// answered "width unknown, not signed". That is not a missing
/// optimisation: it decided `>>` between an arithmetic and a logical
/// shift, and whether a >64-bit element was truncated to `uint64_t`
/// before use. Both compile; both silently disagree with v1.
fn component_vec_elem_type(
    cx: &ECx<'_>,
    base: &crate::ir::ComponentBase,
    field: &str,
    nested: bool,
) -> Option<crate::ir::IrType> {
    let path: Vec<String> = field.split('.').map(str::to_string).collect();
    let root = path.first()?;
    let f = component_of_base(cx, base)?
        .fields
        .iter()
        .find(|f| f.name == *root)?;
    match &f.kind {
        crate::ir::ComponentFieldKind::FixedVec(vec) if path.len() == 1 => {
            // A nested read `v[i][j]` descends one `FixedVec` to the
            // scalar leaf so width/sign decisions see the element, not
            // the inner array.
            match (nested, &vec.elem) {
                (true, crate::ir::IrType::FixedVec { elem, .. }) => Some((**elem).clone()),
                _ => Some(vec.elem.clone()),
            }
        }
        crate::ir::ComponentFieldKind::Record { record } => {
            // The leaf's own type. `record_path_type` reports a `Vec`
            // field as its element type (`vec_len` rides beside `ty` in
            // the schema), which is exactly what an element selection
            // yields.
            record_path_type(cx, crate::ir::IrType::Record(*record), path[1..].iter())
        }
        _ => None,
    }
}

fn record_path_type<'a>(
    cx: &ECx<'_>,
    mut ty: crate::ir::IrType,
    segs: impl Iterator<Item = &'a String>,
) -> Option<crate::ir::IrType> {
    let prog = cx.prog?;
    for seg in segs {
        let crate::ir::IrType::Record(rid) = ty else {
            return None;
        };
        let Some(f) = prog.records.get(rid.index()).and_then(|r| r.field(seg)) else {
            return None;
        };
        ty = f.ty.clone();
    }
    Some(ty)
}

/// The testbench schema owning the function being emitted, when known.
pub(super) fn owner_tb<'a>(cx: &ECx<'a>) -> Option<&'a crate::ir::TestbenchSchema> {
    let prog = cx.prog?;
    if let Some(owner) = cx.bindings.testbench_owner.or(cx.func.owner) {
        return prog.testbenches.get(owner.index());
    }
    let crate::ir::FunctionKind::TestbenchMethod { testbench, .. } = cx.func.kind else {
        return None;
    };
    prog.testbenches
        .iter()
        .find(|schema| schema.type_id == testbench)
}

/// The transactor schema owning `instance`'s persistent state. An empty
/// instance means we are inside a shared method/responder body (the
/// state-receiver ABI) — resolve by the body's own function id instead
/// of the (not-yet-bound) instance name.
pub(super) fn state_transactor<'a>(
    cx: &ECx<'a>,
    instance: &str,
) -> Option<&'a crate::ir::TransactorSchema> {
    let prog = cx.prog?;
    // Inside a shared method/responder body the state field belongs to
    // the transactor owning the body itself — resolve by function id.
    // This also covers a body whose reads carry a baked-in instance
    // name (single-instance bound targets): the body has no owning
    // testbench, so the named lookup below cannot apply there.
    let by_fn = prog.transactors.iter().find(|t| {
        t.methods.iter().any(|m| m.function == cx.func.id)
            || t.target_methods.iter().any(|m| m.function == cx.func.id)
    });
    if by_fn.is_some() || instance.is_empty() {
        return by_fn;
    }
    if let Some(transactor) = cx
        .bindings
        .testbench_transactor_states
        .and_then(|bindings| bindings.iter().find(|binding| binding.field == instance))
        .map(|binding| binding.transactor)
    {
        return prog.transactors.get(transactor.index());
    }
    let tb = owner_tb(cx)?;
    // A stateful instance can be declared three ways: a transactor-typed
    // testbench field, a passive bound target actor (`let target : X
    // passive = bind mem`), or an unbound state-carrying instance.
    let tid = tb
        .transactor_fields
        .iter()
        .find(|(n, _)| n == instance)
        .map(|(_, t)| *t)
        .or_else(|| {
            tb.target_tlm_actors
                .iter()
                .find(|a| a.instance == *instance)
                .map(|a| a.transactor)
        })
        .or_else(|| {
            tb.unbound_state_actors
                .iter()
                .find(|actor| actor.field == *instance)
                .map(|actor| actor.transactor)
        })?;
    prog.transactors.get(tid.index())
}

/// The component schema a `ComponentField` read resolves against.
/// `SelfField` finds the component owning the method/handler body being
/// emitted (by function id); `Local` reads the component-typed param
/// local; `Path` roots at the owning testbench's component field and
/// descends `Sub` fields.
fn component_of_base<'a>(
    cx: &ECx<'a>,
    base: &crate::ir::ComponentBase,
) -> Option<&'a crate::ir::ComponentSchema> {
    let prog = cx.prog?;
    match base {
        crate::ir::ComponentBase::SelfField => prog.components.iter().find(|c| {
            c.methods.iter().any(|m| m.function == cx.func.id)
                || c.on_handlers.iter().any(|h| h.function == cx.func.id)
                || c.periodic_handlers.iter().any(|h| h.function == cx.func.id)
                || c.cycle_handlers.iter().any(|h| h.function == cx.func.id)
                || c.watchdog
                    .as_ref()
                    .is_some_and(|w| w.function == cx.func.id)
        }),
        crate::ir::ComponentBase::Local(l) => {
            let crate::ir::IrType::Component(cid) = cx.func.locals.get(l.index())?.ty else {
                return None;
            };
            prog.components.get(cid.index())
        }
        crate::ir::ComponentBase::LocalPath { local, path } => {
            let crate::ir::IrType::Component(cid) = cx.func.locals.get(local.index())?.ty else {
                return None;
            };
            let mut component = prog.components.get(cid.index())?;
            for segment in path {
                let field = component.fields.iter().find(|field| field.name == *segment)?;
                let crate::ir::ComponentFieldKind::Sub { component: nested, .. } = field.kind else {
                    return None;
                };
                component = prog.components.get(nested.index())?;
            }
            Some(component)
        }
        crate::ir::ComponentBase::Path(path) => {
            let (first, rest) = path.split_first()?;
            let test_root = owner_tb(cx).and_then(|tb| {
                tb.component_fields
                    .iter()
                    .find(|b| b.field == *first)
                    .and_then(|root| prog.components.get(root.component.index()))
            });
            let mut c = if let Some(root) = test_root {
                root
            } else if first == "self" {
                prog.components.iter().find(|c| {
                    c.methods.iter().any(|m| m.function == cx.func.id)
                        || c.on_handlers.iter().any(|h| h.function == cx.func.id)
                        || c.periodic_handlers.iter().any(|h| h.function == cx.func.id)
                        || c.cycle_handlers.iter().any(|h| h.function == cx.func.id)
                        || c.watchdog
                            .as_ref()
                            .is_some_and(|w| w.function == cx.func.id)
                })?
            } else {
                return None;
            };
            for seg in rest {
                let f = c.fields.iter().find(|f| f.name == *seg)?;
                let crate::ir::ComponentFieldKind::Sub { component, .. } = f.kind else {
                    return None;
                };
                c = prog.components.get(component.index())?;
            }
            Some(c)
        }
    }
}

fn component_idle_heartbeat_fields(
    cx: &ECx<'_>,
    base: &crate::ir::ComponentBase,
    subpath: &[String],
) -> Result<(String, String), EmitError> {
    use crate::ir::passes::runtime_cells::ComponentHeartbeat;
    use crate::ir::ComponentFieldKind;

    let prog = cx.prog.ok_or_else(|| {
        EmitError(format!(
            "tbir: component idle predicate in {} has no typed program binding",
            cx.func.name
        ))
    })?;
    let mut component = component_of_base(cx, base).ok_or_else(|| {
        EmitError(format!(
            "tbir: component idle predicate in {} has an unresolved receiver",
            cx.func.name
        ))
    })?;
    for (index, segment) in subpath.iter().enumerate() {
        let terminal = index + 1 == subpath.len();
        let field = component.field(segment).ok_or_else(|| {
            EmitError(format!(
                "tbir: component idle predicate in {} has unresolved path segment `{segment}`",
                cx.func.name
            ))
        })?;
        match field.kind {
            ComponentFieldKind::Sub {
                component: next, ..
            } => {
                component = prog.components.get(next.index()).ok_or_else(|| {
                    EmitError(format!(
                        "tbir: component idle predicate in {} reaches missing component c{}",
                        cx.func.name, next.0
                    ))
                })?;
            }
            ComponentFieldKind::ScoreboardSub { scoreboard } if terminal => {
                let scoreboard = prog.scoreboards.get(scoreboard.index()).ok_or_else(|| {
                    EmitError(format!(
                        "tbir: component idle predicate in {} reaches a missing scoreboard",
                        cx.func.name
                    ))
                })?;
                return Ok((
                    super::runtime::scoreboard_heartbeat_field(
                        scoreboard,
                        ComponentHeartbeat::Input,
                    ),
                    super::runtime::scoreboard_heartbeat_field(
                        scoreboard,
                        ComponentHeartbeat::Output,
                    ),
                ));
            }
            _ => {
                return Err(EmitError(format!(
                    "tbir: component idle predicate in {} has invalid path segment `{segment}`",
                    cx.func.name
                )))
            }
        }
    }
    Ok((
        super::runtime::component_heartbeat_field(component, ComponentHeartbeat::Input),
        super::runtime::component_heartbeat_field(component, ComponentHeartbeat::Output),
    ))
}

fn ir_type_width(ty: &crate::ir::IrType) -> Option<u32> {
    match ty {
        crate::ir::IrType::UInt(w) | crate::ir::IrType::SInt(w) => *w,
        crate::ir::IrType::Bool => Some(1),
        _ => None,
    }
}

fn signed_literal_cpp(value: u64) -> String {
    let value = value as i64;
    if value == i64::MIN {
        "((int64_t)(-9223372036854775807LL - 1))".to_string()
    } else {
        format!("((int64_t)({value}))")
    }
}

/// Render a component base, with `self_subst = Some(inst)` selecting the
/// instance path `inst` instead of `self` for a `SelfField` base — for
/// clause exprs lowered self-relatively but emitted in a `_checkers`
/// closure that has no `self` (watchdog/periodic period + max_idle).
///
/// A `ComponentBase::Local` arises inside a method body (a
/// component-typed parameter receiver) for method calls and predicates. The
/// cx-aware [`comp_base_cpp_subst_cx`] is used to render it via the local-name
/// table. The name-less variant rejects a `Local`; callers that accept local
/// component values use the context-aware renderer.
pub(super) fn comp_base_cpp_subst(
    base: &crate::ir::ComponentBase,
    self_subst: Option<&str>,
) -> Result<String, EmitError> {
    Ok(match base {
        crate::ir::ComponentBase::SelfField => self_subst.unwrap_or("self").to_string(),
        // A `self`-rooted path (`self.sb`) is a self-relative sub-component
        // access lowered inside a component/handler body — re-root the
        // `self` head at the running instance via `self_subst` (the
        // periodic/cycle-handler poke form), exactly as `ScoreboardOp` does
        // for a `self`-rooted scoreboard path.
        crate::ir::ComponentBase::Path(path)
            if path.first().map(String::as_str) == Some("self") =>
        {
            let root = self_subst.unwrap_or("self");
            std::iter::once(root.to_string())
                .chain(path.iter().skip(1).cloned())
                .collect::<Vec<_>>()
                .join(".")
        }
        crate::ir::ComponentBase::Path(path) => path.join("."),
        // Unreachable: a `Local` base requires the local-name table; every
        // emission site that can produce one uses `comp_base_cpp_subst_cx`.
        crate::ir::ComponentBase::Local(local) => {
            return Err(EmitError(format!(
                "tbir: component local %{} reached a renderer without typed local bindings",
                local.0
            )))
        }
        crate::ir::ComponentBase::LocalPath { local, .. } => {
            return Err(EmitError(format!(
                "tbir: component local path rooted at %{} reached a renderer without typed local bindings",
                local.0
            )))
        }
    })
}

/// cx-aware component-base resolver: handles `ComponentBase::Local` by
/// rendering the parameter local's C++ name, and delegates every other
/// base shape to the name-less [`comp_base_cpp_subst`] (carrying the
/// `self_subst` from the emission context).
fn comp_base_cpp_subst_raw_cx(
    cx: &ECx<'_>,
    base: &crate::ir::ComponentBase,
) -> Result<String, EmitError> {
    match base {
        crate::ir::ComponentBase::Local(local) => local_cpp_name(cx, *local),
        crate::ir::ComponentBase::LocalPath { local, path } => Ok(std::iter::once(
            local_cpp_name(cx, *local)?,
        )
        .chain(path.iter().cloned())
        .collect::<Vec<_>>()
        .join(".")),
        crate::ir::ComponentBase::Path(path) => {
            if let Some((head, tail)) = path.split_first() {
                if let Some(binding) = cx
                    .bindings
                    .testbench_components
                    .and_then(|bindings| bindings.iter().find(|binding| binding.field == *head))
                {
                    return Ok(std::iter::once(binding.receiver.clone())
                        .chain(tail.iter().cloned())
                        .collect::<Vec<_>>()
                        .join("."));
                }
                if head == "self" && cx.bindings.self_receiver.is_none() {
                    return Err(EmitError(format!(
                        "tbir: self-relative component path in {} has no typed receiver",
                        cx.func.name
                    )));
                }
                if cx.bindings.run_context.is_some()
                    && matches!(
                        cx.func.kind,
                        crate::ir::FunctionKind::TestbenchMethod { .. }
                    )
                    && cx.prog.is_some_and(|prog| {
                        let crate::ir::FunctionKind::TestbenchMethod { testbench, .. } =
                            cx.func.kind
                        else {
                            return false;
                        };
                        prog.testbench_types
                            .get(testbench.index())
                            .is_some_and(|schema| {
                                schema
                                    .component_fields
                                    .iter()
                                    .any(|(field, _)| field == head)
                            })
                    })
                {
                    return Err(EmitError(format!(
                        "tbir: testbench component field `{head}` in {} has no typed receiver binding",
                        cx.func.name
                    )));
                }
            }
            if let Some((head, tail)) = path.split_first() {
                if owner_tb(cx).is_some_and(|tb| tb.scoreboard_fields.iter().any(|(n, _)| n == head)) {
                    let receiver = cx.bindings.testbench_receiver.unwrap_or("_tb");
                    return Ok(std::iter::once(format!("{receiver}.{head}")).chain(tail.iter().cloned()).collect::<Vec<_>>().join("."));
                }
            }
            comp_base_cpp_subst(base, cx.bindings.self_receiver)
        }
        crate::ir::ComponentBase::SelfField if cx.bindings.self_receiver.is_none() => {
            Err(EmitError(format!(
                "tbir: self-relative component access in {} has no typed receiver",
                cx.func.name
            )))
        }
        other => comp_base_cpp_subst(other, cx.bindings.self_receiver),
    }
}

/// Resolve appended component paths with the same reference checks as base paths.
pub(super) fn component_subpath_cpp(cx: &ECx<'_>, base: &crate::ir::ComponentBase, tail: &[String]) -> Result<String, EmitError> {
    use crate::ir::ComponentBase as B;
    if tail.is_empty() { return comp_base_cpp_subst_cx(cx, base); }
    let extended = match base {
        B::SelfField => B::Path(std::iter::once("self".to_owned()).chain(tail.iter().cloned()).collect()),
        B::Path(path) => B::Path(path.iter().chain(tail).cloned().collect()),
        B::Local(local) => B::LocalPath { local: *local, path: tail.to_vec() },
        B::LocalPath { local, path } => B::LocalPath { local: *local, path: path.iter().chain(tail).cloned().collect() },
    };
    comp_base_cpp_subst_cx(cx, &extended)
}

/// Render every ref edge as a checked dereference, including paths rooted in
/// a component parameter or a self-relative handler receiver.
pub(super) fn comp_base_cpp_subst_cx(cx: &ECx<'_>, base: &crate::ir::ComponentBase) -> Result<String, EmitError> {
    use crate::ir::{ComponentBase as B, ComponentFieldKind as K};
    let (root, path): (B, &[String]) = match base {
        B::Path(path) if !path.is_empty() => (B::Path(vec![path[0].clone()]), &path[1..]),
        B::LocalPath { local, path } => (B::Local(*local), path),
        _ => return comp_base_cpp_subst_raw_cx(cx, base),
    };
    let mut rendered = comp_base_cpp_subst_raw_cx(cx, &root)?;
    if path.is_empty() { return Ok(rendered); }
    let Some(prog) = cx.prog else { return Ok(comp_base_cpp_subst(base, cx.bindings.self_receiver)?); };
    let mut component = super::func::component_base_schema(cx, &root).ok().and_then(|c| prog.components.iter().position(|p| std::ptr::eq(p, c))).map(|i| crate::ir::ComponentId(i as u32));
    if component.is_none() && matches!(&root, B::Path(p) if p.first().map(String::as_str) == Some("self")) {
        component = prog.components.iter().find(|c| c.methods.iter().any(|m| m.function == cx.func.id)
            || c.on_handlers.iter().any(|h| h.function == cx.func.id)
            || c.periodic_handlers.iter().any(|h| h.function == cx.func.id)
            || c.cycle_handlers.iter().any(|h| h.function == cx.func.id)
            || c.watchdog.as_ref().is_some_and(|w| w.function == cx.func.id)).and_then(|c| prog.components.iter().position(|p| std::ptr::eq(p, c))).map(|i| crate::ir::ComponentId(i as u32));
    }
    let mut const_view = false;
    for segment in path {
        let field = component.and_then(|id| prog.components.get(id.index())).and_then(|c| c.field(segment));
        rendered = format!("{rendered}.{segment}");
        if let Some(field) = field {
            if field.is_ref {
                const_view |= field.is_const_ref;
                if const_view {
                    let target = match field.kind {
                        K::Sub { component, .. } => prog.components.get(component.index()).map(|c| c.name.as_str()),
                        K::ScoreboardSub { scoreboard } => prog.scoreboards.get(scoreboard.index()).map(|s| s.name.as_str()),
                        _ => None,
                    }.ok_or_else(|| EmitError(format!("tbir: component ref `{segment}` has no target type")))?;
                    rendered = format!("harc_ref<const {target}>({rendered}, \"{segment}\")");
                } else {
                    rendered = format!("harc_ref({rendered}, \"{segment}\")");
                }
            }
            component = match field.kind { K::Sub { component, .. } => Some(component), _ => None };
        } else {
            component = None;
        }
    }
    Ok(rendered)
}

#[cfg(test)]
mod render_binding_tests {
    use super::*;
    use crate::ir::{
        BasicBlock, BlockId, ComponentBase, FunctionKind, IrType, LocalId, PortAccess, PortOrigin,
        PortRef, RecordId, TbFunction, TbRecordLocalBinding, Terminator, TypedLocal,
    };

    fn function() -> TbFunction {
        TbFunction {
            id: FunctionId(0),
            name: "binding_probe".to_string(),
            kind: FunctionKind::Helper,
            params: Vec::new(),
            locals: vec![TypedLocal {
                name: "saved".to_string(),
                ty: IrType::Record(RecordId(0)),
            }],
            blocks: vec![BasicBlock {
                stmts: Vec::new(),
                terminator: Terminator::Return,
            }],
            entry: BlockId(0),
            owner: None,
            testbench_record_locals: vec![TbRecordLocalBinding {
                local: LocalId(0),
                field: "saved".to_string(),
                record: RecordId(0),
            }],
            ret: None,
            implicit_returns: vec![BlockId(0)],
            assignment_sources: Vec::new(),
            sv_assignments: None,
            condition_sources: Vec::new(),
            sv_conditions: None,
            write_sources: Vec::new(),
            port_snapshots: std::collections::BTreeSet::new(),
            sv_writes: None,
        }
    }

    #[test]
    fn missing_typed_callable_receivers_fail_closed() {
        let function = function();
        let names = vec!["saved".to_string()];
        let lanes = HashMap::new();
        let cx = ECx {
            prog: None,
            func: &function,
            names: &names,
            lanes: &lanes,
            bindings: CallableRenderBindings::default(),
            dut_type: "",
            dut_access: None,
            trace_component: "",
            state_receiver: None,
            temporal_widths: &[],
            temporal_cell_prefix: None,
            common_contextual_tseqs: None,
        };
        assert!(local_cpp_name(&cx, LocalId(0))
            .unwrap_err()
            .0
            .contains("no typed testbench receiver"));
        assert!(comp_base_cpp_subst(&ComponentBase::Local(LocalId(0)), None)
            .unwrap_err()
            .0
            .contains("without typed local bindings"));
        assert!(comp_base_cpp_subst_cx(&cx, &ComponentBase::SelfField)
            .unwrap_err()
            .0
            .contains("no typed receiver"));
        assert!(comp_base_cpp_subst_cx(
            &cx,
            &ComponentBase::Path(vec!["self".to_string(), "child".to_string()])
        )
        .unwrap_err()
        .0
        .contains("no typed receiver"));
        assert!(
            comp_base_cpp_subst_cx(&cx, &ComponentBase::Local(LocalId(99)))
                .unwrap_err()
                .0
                .contains("dangling local")
        );
        assert!(expr_cpp(
            &cx,
            &Expr::TemporalSlot {
                slot: 0,
                kind: crate::ir::TemporalFn::Past,
            },
        )
        .unwrap_err()
        .0
        .contains("no runtime-cell binding"));
        let port = PortRef {
            testbench_field: "dut".to_string(),
            origin: PortOrigin::Dut,
            port_path: vec!["status".to_string()],
            aggregate_path: true,
            deferred_bus_binding: None,
            direction: None,
            width: None,
            value_type: None,
            access: PortAccess::Port,
            probe: None,
            lane: None,
        };
        assert!(port_signal(&cx, &port)
            .unwrap_err()
            .0
            .contains("no typed receiver binding"));
    }

    #[test]
    fn runtime_cell_binding_rejects_an_unplanned_cell() {
        let source = crate::parser::parse_source(
            r#"test BindingProbe
    let dut : Top
    clock clk = 10ns
    run
        wait 1 cycle
    end run
end test BindingProbe
"#,
        )
        .expect("source parses");
        let program = crate::ir::lower::lower_program(&source).expect("source lowers");
        crate::ir::verify::verify_program(&program).expect("program verifies");
        let plan = crate::ir::passes::runtime_cells::analyze(&program).expect("runtime plan");
        let binding = RuntimeCellRenderBinding {
            plan: &plan,
            test: &program.tests[0],
            receiver: "runtime_cells",
        };
        let error = binding
            .require(
                &crate::ir::passes::runtime_cells::RuntimeCellKind::PropertyImplicationPrevious {
                    property: crate::ir::PropertyCheckId(0),
                },
            )
            .expect_err("an unplanned cell must not acquire a generated name");
        assert!(error.0.contains("no planned runtime cell"), "{error}");
    }
}

/// Render a record-field access chain as a C++ member path:
/// `base.field[.path…]`, inserting a `[idx]` element selection after any
/// segment carrying a path index (including repeated nested-vector indexes
/// at the leaf) and after the leaf when `index` is `Some`. Shared by the
/// `Expr::RecordField` read and `Stmt::RecordFieldWrite` store emission,
/// so both sides render one chain shape (`tbl.entries[i].tag`).
pub(super) fn record_access_cpp(
    cx: &ECx<'_>,
    base: &str,
    field: &str,
    path: &[String],
    mid_indices: &[(usize, crate::ir::Expr)],
    index: Option<&crate::ir::Expr>,
) -> Result<String, EmitError> {
    let mut s = format!("{base}.{field}");
    for (pos, seg) in std::iter::once(None)
        .chain(path.iter().map(Some))
        .enumerate()
    {
        if let Some(seg) = seg {
            s.push('.');
            s.push_str(seg);
        }
        for (_, idx) in mid_indices.iter().filter(|(p, _)| *p == pos) {
            let i = expr_cpp(cx, idx)?;
            s.push('[');
            s.push_str(&i);
            s.push(']');
        }
    }
    if let Some(idx) = index {
        let i = expr_cpp(cx, idx)?;
        s.push('[');
        s.push_str(&i);
        s.push(']');
    }
    Ok(s)
}

pub(super) fn indexed_member_cpp(field: &str, index_pos: usize, index: &str) -> String {
    field
        .split('.')
        .enumerate()
        .map(|(pos, seg)| {
            if pos == index_pos {
                format!("{seg}[{index}]")
            } else {
                seg.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join(".")
}
