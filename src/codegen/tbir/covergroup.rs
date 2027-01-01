//! Covergroup struct + auto-sampler emission for the TB-IR backend.
//!
//! Byte-mirrors v1's `emit_covergroup_struct` / clock-sample
//! registration (cpp_tb.rs) for the schema subset that lowering
//! accepts: clock-triggered groups, value-set/range bins, declared
//! `cross` items, and the implicit pairwise auto-crosses. The
//! `report()` text and the per-cycle sample counts are
//! runtime-observable (log lines + check-phase asserts), so both must
//! match v1 exactly for the trace-equivalence gate.

use crate::codegen::emission::EmitError;
use crate::ir::passes::dut_access::DutAccessPlan;
use crate::ir::{
    BinOp, CallTarget, CovBinBound, CovBinValue, CoverPointSchema, CovgroupSchema, Expr,
    FunctionId, IrType, PortRef, TbProgram, UnOp, WidthCastKind,
};
use std::collections::{BTreeSet, HashMap};
use std::fmt::Write as _;

const INDENT: &str = "    ";
/// Mirrors v1's `COVERGROUP_AUTO_CROSS_BIN_CAP`.
const AUTO_CROSS_BIN_CAP: usize = 64;
/// Mirrors v1's `COVERGROUP_CROSS_MISSING_DETAIL_LIMIT`.
const CROSS_MISSING_DETAIL_LIMIT: usize = 16;

/// Pairwise auto-crosses: indices into `schema.points` of binned-point
/// pairs whose bin product fits the cap. A pair the user crossed
/// explicitly is excluded — same rule as v1's `covergroup_auto_crosses`
/// (only declared crosses of exactly two points suppress an auto pair).
fn auto_cross_pairs(schema: &CovgroupSchema) -> Vec<(usize, usize)> {
    let declared_pairs: BTreeSet<(&str, &str)> = schema
        .crosses
        .iter()
        .filter(|c| c.point_indices.len() == 2)
        .map(|c| {
            let mut names = [
                schema.points[c.point_indices[0]].name.as_str(),
                schema.points[c.point_indices[1]].name.as_str(),
            ];
            names.sort();
            (names[0], names[1])
        })
        .collect();
    let binned: Vec<usize> = schema
        .points
        .iter()
        .enumerate()
        .filter(|(_, p)| !p.bins.is_empty())
        .map(|(i, _)| i)
        .collect();
    let mut pairs = Vec::new();
    for i in 0..binned.len() {
        for j in (i + 1)..binned.len() {
            let (a, b) = (binned[i], binned[j]);
            let mut names = [
                schema.points[a].name.as_str(),
                schema.points[b].name.as_str(),
            ];
            names.sort();
            if declared_pairs.contains(&(names[0], names[1])) {
                continue;
            }
            if schema.points[a].bins.len() * schema.points[b].bins.len() <= AUTO_CROSS_BIN_CAP {
                pairs.push((a, b));
            }
        }
    }
    pairs
}

/// One declared cross, resolved for emission. Storage/label mirror
/// v1's `DeclaredCoverCross` (`_cross_<item_idx>_<p1>__<p2>` flat
/// array, "p1 x p2" label).
struct DeclaredCross<'a> {
    storage: String,
    label: String,
    points: Vec<&'a CoverPointSchema>,
    total_bins: usize,
}

fn declared_crosses(schema: &CovgroupSchema) -> Vec<DeclaredCross<'_>> {
    schema
        .crosses
        .iter()
        .map(|c| {
            let points: Vec<&CoverPointSchema> =
                c.point_indices.iter().map(|&i| &schema.points[i]).collect();
            let names: Vec<&str> = points.iter().map(|p| p.name.as_str()).collect();
            DeclaredCross {
                storage: format!("_cross_{}_{}", c.item_index, names.join("__")),
                label: names.join(" x "),
                total_bins: points.iter().map(|p| p.bins.len()).product(),
                points,
            }
        })
        .collect()
}

/// Row-major flat index expression over the per-point loop variables
/// `_i0.._iN` — v1's `declared_cross_index_expr`.
fn cross_index_expr(cross: &DeclaredCross<'_>) -> String {
    let mut expr = "_i0".to_string();
    for (idx, point) in cross.points.iter().enumerate().skip(1) {
        expr = format!("({expr} * {} + _i{idx})", point.bins.len());
    }
    expr
}

/// `(flat_index, "p1.bin x p2.bin")` for every bin combination, in
/// row-major order — v1's `declared_cross_bin_labels`.
fn cross_bin_labels(cross: &DeclaredCross<'_>) -> Vec<(usize, String)> {
    fn walk(
        cross: &DeclaredCross<'_>,
        depth: usize,
        index: usize,
        labels: &mut Vec<String>,
        out: &mut Vec<(usize, String)>,
    ) {
        if depth == cross.points.len() {
            out.push((index, labels.join(" x ")));
            return;
        }
        let point = cross.points[depth];
        for (bin_idx, bin) in point.bins.iter().enumerate() {
            labels.push(format!("{}.{}", point.name, bin.name));
            walk(
                cross,
                depth + 1,
                index * point.bins.len() + bin_idx,
                labels,
                out,
            );
            labels.pop();
        }
    }

    let mut out = Vec::new();
    walk(cross, 0, 0, &mut Vec::new(), &mut out);
    out
}

/// C++ boolean for "is `_v` in this bin?", mirroring v1's
/// `emit_bin_membership` semantics: `Eq` is `_v == x`, `Range` is the
/// inclusive `_v >= lo && _v <= hi` (open bounds drop their side; a
/// fully open range is `true`), members `||`-joined.
struct CoverWidths<'a> {
    prog: &'a TbProgram,
    lanes: &'a HashMap<String, u32>,
    ports: &'a HashMap<String, u32>,
    dut_access: Option<&'a DutAccessPlan>,
    /// Late-resolved hook argument and record-field types, keyed as `arg`
    /// and `arg.field`. Clock-triggered covergroups pass an empty map.
    hook_types: &'a HashMap<String, IrType>,
}

pub(crate) fn hook_field_key(param: &str, field: &str, indexed: bool) -> String {
    let suffix = if indexed { "[]" } else { "" };
    format!("{param}.{field}{suffix}")
}

fn cover_type_width(ty: &IrType) -> Option<u32> {
    match ty {
        // Widthless scalar types use the compiler's 64-bit host ABI.
        IrType::UInt(width) | IrType::SInt(width) => Some(width.unwrap_or(64)),
        IrType::Bool => Some(1),
        _ => None,
    }
}

fn cover_expr_width(e: &Expr, widths: &CoverWidths<'_>) -> Option<u32> {
    match e {
        Expr::Literal { ty, .. } => cover_type_width(ty),
        Expr::WideLiteral(words) => words
            .len()
            .checked_mul(32)
            .and_then(|width| u32::try_from(width).ok()),
        Expr::Port(port) => match &port.lane {
            Some(_) => cover_lane_width(widths, port),
            None => widths
                .dut_access
                .and_then(|plan| plan.resolve(port).ok())
                .map(|access| access.width_for(port))
                .or(port.width)
                .or_else(|| widths.ports.get(&port.port_path.join("_")).copied())
                .filter(|width| *width != u32::MAX),
        },
        Expr::CovHookArg { param } => widths.hook_types.get(param).and_then(cover_type_width),
        Expr::CovHookParam { param, field, index } => widths
            .hook_types
            .get(&hook_field_key(param, field, index.is_some()))
            .and_then(cover_type_width),
        Expr::Unary(UnOp::Not, _) => Some(1),
        Expr::Unary(UnOp::BitNotHost, _) => None,
        Expr::Unary(_, inner) => cover_expr_width(inner, widths),
        Expr::Binary(op, lhs, rhs) => match op {
            BinOp::Eq
            | BinOp::Ne
            | BinOp::Lt
            | BinOp::Le
            | BinOp::Gt
            | BinOp::Ge
            | BinOp::And
            | BinOp::Or => Some(1),
            // v1 evaluates narrow shifts in its 64-bit host carrier. Keep
            // that effective width in the expression metadata as well as in
            // emission so a later wide composition does not mask the shifted
            // value back to the LHS's declared width.
            BinOp::Shl | BinOp::Shr => cover_expr_width(lhs, widths).map(|width| width.max(64)),
            _ => match (cover_expr_width(lhs, widths), cover_expr_width(rhs, widths)) {
                (Some(lhs), Some(rhs)) => Some(lhs.max(rhs)),
                (width, None) | (None, width) => width,
            },
        },
        Expr::Ternary(_, then_expr, else_expr) => match (
            cover_expr_width(then_expr, widths),
            cover_expr_width(else_expr, widths),
        ) {
            (Some(then_width), Some(else_width)) => Some(then_width.max(else_width)),
            _ => None,
        },
        Expr::BitSlice { hi, lo, .. } => Some(hi - lo + 1),
        Expr::BitSliceDyn { .. } => Some(64),
        Expr::WidthCast { width, .. } => Some(*width),
        Expr::Call(CallTarget::Helper { ret, .. } | CallTarget::ExternFn { ret, .. }, _) => {
            cover_type_width(ret)
        }
        _ => None,
    }
}

fn cover_expr_signed(e: &Expr, widths: &CoverWidths<'_>) -> bool {
    match e {
        Expr::Literal { ty, .. } => matches!(ty, IrType::SInt(_)),
        Expr::Port(port) => widths
            .dut_access
            .and_then(|plan| plan.resolve(port).ok())
            .and_then(|access| access.value_type_for(port))
            .or_else(|| port.value_type.clone())
            .is_some_and(|ty| matches!(ty, IrType::SInt(_))),
        Expr::Unary(UnOp::Not, _) => false,
        // See `expr_is_signed` (tbir/expr.rs): `BitNotHost`'s signedness
        // follows its operand, not an unconditional signed — so a shift or
        // ordered compare over `~(port & sized)` inside a coverpoint renders
        // logical/unsigned, matching v1.
        Expr::Unary(UnOp::BitNotHost, inner) => cover_expr_signed(inner, widths),
        Expr::Unary(_, inner) => cover_expr_signed(inner, widths),
        Expr::Binary(op, lhs, rhs) => match op {
            BinOp::Eq
            | BinOp::Ne
            | BinOp::Lt
            | BinOp::Le
            | BinOp::Gt
            | BinOp::Ge
            | BinOp::And
            | BinOp::Or => false,
            BinOp::Shl | BinOp::Shr => cover_expr_signed(lhs, widths),
            _ => cover_expr_signed(lhs, widths) && cover_expr_signed(rhs, widths),
        },
        Expr::Ternary(_, then_expr, else_expr) => {
            cover_expr_signed(then_expr, widths) && cover_expr_signed(else_expr, widths)
        }
        Expr::WidthCast {
            kind: WidthCastKind::Sext,
            ..
        } => true,
        Expr::WidthCast {
            kind,
            src_width,
            inner,
            ..
        } => late_signed_resize_source(*kind, *src_width, inner, widths).is_some(),
        Expr::Call(CallTarget::Helper { ret, .. } | CallTarget::ExternFn { ret, .. }, _) => {
            matches!(ret, IrType::SInt(_))
        }
        Expr::CovHookArg { param } => widths
            .hook_types
            .get(param)
            .is_some_and(|ty| matches!(ty, IrType::SInt(_))),
        Expr::CovHookParam { param, field, index } => widths
            .hook_types
            .get(&hook_field_key(param, field, index.is_some()))
            .is_some_and(|ty| matches!(ty, IrType::SInt(_))),
        _ => false,
    }
}

/// Use the same sampler shape in the source checker and the emitter.
pub(crate) fn source_coverpoint_shape(
    target: &Expr,
    hook_types: &HashMap<String, IrType>,
) -> Option<(u32, bool)> {
    if coverpoint_reads_port(target) {
        return None;
    }
    let widths = CoverWidths {
        prog: &TbProgram::default(),
        lanes: &HashMap::new(),
        ports: &HashMap::new(),
        dut_access: None,
        hook_types,
    };
    Some((
        cover_expr_width(target, &widths)?,
        cover_expr_signed(target, &widths),
    ))
}

fn coverpoint_reads_port(target: &Expr) -> bool {
    let mut reads_port = false;
    crate::ir::visit::walk_expr(target, &mut |expr| {
        reads_port |= matches!(expr, Expr::Port(_) | Expr::PortSnapshotLane { .. });
    });
    reads_port
}

fn has_unresolved_arch_width(e: &Expr, widths: &CoverWidths<'_>) -> bool {
    match e {
        Expr::Port(port) => {
            let own = port.lane.is_none()
                && port.width.is_none()
                && widths
                    .ports
                    .get(&port.port_path.join("_"))
                    .is_some_and(|width| *width == u32::MAX);
            let mut nested = false;
            crate::ir::visit::visit_port_lane_expr(port, &mut |index| {
                nested |= has_unresolved_arch_width(index, widths)
            });
            own || nested
        }
        Expr::PortSnapshotLane { port, index, .. } => {
            let mut nested = has_unresolved_arch_width(index, widths);
            crate::ir::visit::visit_port_lane_expr(port, &mut |lane| {
                nested |= has_unresolved_arch_width(lane, widths)
            });
            nested
        }
        Expr::Unary(_, inner) => has_unresolved_arch_width(inner, widths),
        // Truncation, direction-agnostic resize (including `as uint<N>`),
        // and a fixed slice establish a concrete low-bit result without
        // needing the source's parameter-dependent packed width. Other casts
        // (especially sign extension) still need that width.
        Expr::WidthCast {
            kind: WidthCastKind::Trunc | WidthCastKind::TruncMethod | WidthCastKind::Resize,
            ..
        }
        | Expr::BitSlice { .. } => false,
        // `as sint<N>` is represented as Sext with equal source/target
        // widths to preserve signedness without filling. A real `.sext<N>()`
        // over an unresolved port has no source width and must recurse.
        Expr::WidthCast {
            kind: WidthCastKind::Sext,
            width,
            src_width: Some(src_width),
            ..
        } if width == src_width => false,
        Expr::WidthCast { inner, .. } => has_unresolved_arch_width(inner, widths),
        Expr::Binary(_, lhs, rhs) => {
            has_unresolved_arch_width(lhs, widths) || has_unresolved_arch_width(rhs, widths)
        }
        Expr::Ternary(cond, then_expr, else_expr) => {
            has_unresolved_arch_width(cond, widths)
                || has_unresolved_arch_width(then_expr, widths)
                || has_unresolved_arch_width(else_expr, widths)
        }
        Expr::BitSliceDyn { target, hi, lo } => {
            has_unresolved_arch_width(target, widths)
                || has_unresolved_arch_width(hi, widths)
                || has_unresolved_arch_width(lo, widths)
        }
        Expr::CovHookParam {
            index: Some(index), ..
        } => has_unresolved_arch_width(index, widths),
        Expr::Call(_, args) => args
            .iter()
            .any(|arg| has_unresolved_arch_width(arg, widths)),
        _ => false,
    }
}

fn reject_wide_cpp_operand(
    what: &str,
    operands: &[&Expr],
    widths: &CoverWidths<'_>,
) -> Result<(), EmitError> {
    if operands
        .iter()
        .any(|operand| cover_expr_width(operand, widths).is_some_and(|width| width > 64))
    {
        return Err(EmitError(format!(
            "tbir: covergroup {what} uses a DUT value wider than 64 bits without type-directed operand coercion"
        )));
    }
    Ok(())
}

/// Render a covergroup selector into the scalar index expected by the host
/// runtime. Wide carriers saturate at the consumer's maximum instead of
/// relying on a wrapping or unavailable implicit C++ conversion.
fn cover_bounded_index_cpp(
    expr: &Expr,
    widths: &CoverWidths<'_>,
    limit: u64,
) -> Result<String, EmitError> {
    let rendered = cover_expr_cpp(expr, widths)?;
    Ok(match cover_expr_width(expr, widths) {
        Some(width) if width > 128 => {
            format!("harc_rt::harc_wide_shift_count(({rendered}), {limit}ULL)")
        }
        Some(width) if width > 64 => {
            format!("harc_rt::harc_u128_shift_count((_harc_u128)({rendered}), {limit}ULL)")
        }
        _ => rendered,
    })
}

fn cover_coerce_cpp(rendered: String, src_width: Option<u32>, width: u32, signed: bool) -> String {
    if let Some(words) = super::wide_scalar_words(width) {
        if signed {
            if let Some(src_width) = src_width {
                return format!(
                    "harc_rt::harc_wide_sext<{words}>({rendered}, {src_width}, {width})"
                );
            }
        }
        return match src_width {
            Some(src_width) => {
                format!("harc_rt::harc_wide_zext<{words}>({rendered}, {src_width})")
            }
            None => format!("harc_rt::harc_wide_zext<{words}>({rendered})"),
        };
    }
    if width > 64 {
        if signed {
            if let Some(src_width) = src_width {
                return format!(
                    "harc_rt::harc_sext_u128((_harc_u128)({rendered}), {src_width}, {width})"
                );
            }
        }
        format!("((_harc_u128)({rendered}))")
    } else {
        format!("((uint64_t)({rendered}))")
    }
}

fn cover_bool_cpp(e: &Expr, widths: &CoverWidths<'_>) -> Result<String, EmitError> {
    let width = cover_expr_width(e, widths);
    let rendered = cover_expr_cpp(e, widths)?;
    Ok(match width {
        Some(width) if width > 128 => {
            let value =
                cover_coerce_cpp(rendered, Some(width), width, cover_expr_signed(e, widths));
            format!("(!harc_rt::harc_wide_is_zero({value}))")
        }
        Some(width) if width > 64 => format!("(((_harc_u128)({rendered})) != 0)"),
        _ => format!("(({rendered}) != 0)"),
    })
}

fn cover_common_width(lhs: Option<u32>, rhs: Option<u32>) -> Option<u32> {
    match (lhs, rhs) {
        (Some(lhs), Some(rhs)) => Some(lhs.max(rhs)),
        (width, None) | (None, width) => width,
    }
}

fn cover_binary_cpp(
    op: BinOp,
    lhs: &Expr,
    rhs: &Expr,
    widths: &CoverWidths<'_>,
) -> Result<String, EmitError> {
    if has_unresolved_arch_width(lhs, widths) || has_unresolved_arch_width(rhs, widths) {
        return Err(EmitError(
            "tbir: covergroup composed expression uses a parameter-dependent ARCH DUT port width; use an elaborated interface with a concrete packed width"
                .to_string(),
        ));
    }
    if matches!(op, BinOp::And | BinOp::Or) {
        let lhs = cover_bool_cpp(lhs, widths)?;
        let rhs = cover_bool_cpp(rhs, widths)?;
        return Ok(format!("({lhs} {} {rhs})", cover_bin_op_cpp(op)));
    }

    let lhs_width = cover_expr_width(lhs, widths);
    let rhs_width = cover_expr_width(rhs, widths);
    let lhs_signed = cover_expr_signed(lhs, widths);
    let rhs_signed = cover_expr_signed(rhs, widths);
    let common_signed = lhs_signed && rhs_signed;
    let lhs_cpp = cover_expr_cpp(lhs, widths)?;
    let rhs_cpp = cover_expr_cpp(rhs, widths)?;

    if matches!(op, BinOp::Shl | BinOp::Shr) {
        // Clamp a full-width RHS to the operation's carrier width. Merely
        // casting a wide count to uint64_t would turn (1 << 100) into zero
        // and incorrectly perform an unshifted operation. v1 evaluates
        // <=64-bit cover shifts in its uint64_t/int64_t host carrier (so a
        // one-bit `en << 1` produces 2); wider values keep their HARC width.
        // A shift keeps its left operand's declared width (spec §2). Below 64
        // bits that width is used when it is exact — a cast, width method or
        // slice; a DUT port read is width-erased and shifts in the 64-bit
        // carrier, as in procedural code.
        let narrow = matches!(lhs, Expr::WidthCast { .. } | Expr::BitSlice { .. })
            .then_some(lhs_width)
            .flatten()
            .filter(|w| *w < 64);
        let lhs_width = lhs_width.unwrap_or(64);
        let shift_width = narrow.unwrap_or(lhs_width.max(64));
        let shift_count = match rhs_width {
            Some(width) if width > 128 => {
                format!("harc_rt::harc_wide_shift_count(({rhs_cpp}), {shift_width})")
            }
            Some(width) if width > 64 => {
                format!("harc_rt::harc_u128_shift_count((_harc_u128)({rhs_cpp}), {shift_width})")
            }
            _ => format!("harc_rt::harc_u64_shift_count((uint64_t)({rhs_cpp}), {shift_width})"),
        };
        if let Some(width) = narrow {
            let helper = match (op, lhs_signed) {
                (BinOp::Shl, false) => "harc_shl_uw",
                (BinOp::Shl, true) => "harc_shl_iw",
                (_, false) => "harc_shr_uw",
                (_, true) => "harc_ashr_iw",
            };
            let carrier = if lhs_signed { "int64_t" } else { "uint64_t" };
            return Ok(format!(
                "harc_rt::{helper}(({carrier})({lhs_cpp}), {shift_count}, {width})"
            ));
        }
        return Ok(match lhs_width {
            width if width > 128 => {
                let lhs = cover_coerce_cpp(lhs_cpp, Some(width), width, lhs_signed);
                let shifted = format!("(({lhs}) {} ({shift_count}))", cover_bin_op_cpp(op));
                if matches!(op, BinOp::Shr) && lhs_signed {
                    format!("harc_rt::harc_wide_ashr(({lhs}), {shift_count}, {width})")
                } else {
                    format!("harc_rt::harc_wide_mask_bits({shifted}, {width})")
                }
            }
            width if width > 64 => {
                let helper = if matches!(op, BinOp::Shl) {
                    "harc_shl_u128"
                } else if lhs_signed {
                    "harc_ashr_u128"
                } else {
                    "harc_shr_u128"
                };
                format!("harc_rt::{helper}((_harc_u128)({lhs_cpp}), {shift_count}, {width})")
            }
            _ => {
                let helper = if matches!(op, BinOp::Shl) {
                    "harc_shl_u128"
                } else if lhs_signed {
                    "harc_ashr_u128"
                } else {
                    "harc_shr_u128"
                };
                format!("((uint64_t)harc_rt::{helper}((_harc_u128)({lhs_cpp}), {shift_count}, 64))")
            }
        });
    }

    let common_width = cover_common_width(lhs_width, rhs_width);
    let (lhs_cpp, rhs_cpp) = match common_width {
        Some(width) if width > 64 => (
            cover_coerce_cpp(lhs_cpp, lhs_width, width, common_signed),
            cover_coerce_cpp(rhs_cpp, rhs_width, width, common_signed),
        ),
        _ => (lhs_cpp, rhs_cpp),
    };
    if common_signed {
        if let Some(width) = common_width.filter(|width| *width > 64) {
            let less = |lhs: &str, rhs: &str| {
                if width > 128 {
                    format!("harc_rt::harc_wide_slt({lhs}, {rhs}, {width})")
                } else {
                    format!("harc_rt::harc_slt_u128({lhs}, {rhs}, {width})")
                }
            };
            return Ok(match op {
                BinOp::Lt => less(&lhs_cpp, &rhs_cpp),
                BinOp::Le => format!("(!{})", less(&rhs_cpp, &lhs_cpp)),
                BinOp::Gt => less(&rhs_cpp, &lhs_cpp),
                BinOp::Ge => format!("(!{})", less(&lhs_cpp, &rhs_cpp)),
                BinOp::Div if width > 128 => {
                    format!("harc_rt::harc_wide_sdiv_checked({lhs_cpp}, {rhs_cpp}, {width})")
                }
                BinOp::Mod if width > 128 => {
                    format!("harc_rt::harc_wide_smod_checked({lhs_cpp}, {rhs_cpp}, {width})")
                }
                BinOp::Div => format!("harc_rt::harc_sdiv_u128_checked({lhs_cpp}, {rhs_cpp}, {width})"),
                BinOp::Mod => format!("harc_rt::harc_smod_u128_checked({lhs_cpp}, {rhs_cpp}, {width})"),
                _ => format!("({lhs_cpp} {} {rhs_cpp})", cover_bin_op_cpp(op)),
            });
        }
    }
    // Division and modulo fault (zero divisor, signed MIN / -1) through the
    // runtime's checked helpers, as in procedural code.
    match op {
        BinOp::Div | BinOp::Mod if common_signed => {
            // The MIN / -1 width follows procedural code: the dividend's
            // width when it is exact (a cast, width method or slice; a DUT
            // port is width-erased), widened by an exact divisor's, else
            // the 64-bit carrier. `cover_common_width` is NOT used here: it
            // lets a known width stand in for an unknown one, which would
            // fault on a width-erased dividend that merely equals the
            // divisor width's MIN.
            let exact = |e: &Expr, w: Option<u32>| {
                matches!(e, Expr::WidthCast { .. } | Expr::BitSlice { .. })
                    .then_some(w)
                    .flatten()
            };
            let width = exact(lhs, lhs_width)
                .map(|lw| lw.max(exact(rhs, rhs_width).unwrap_or(0)))
                .unwrap_or(64)
                .min(64);
            let helper = if matches!(op, BinOp::Div) {
                "harc_sdiv_i64"
            } else {
                "harc_smod_i64"
            };
            return Ok(format!(
                "harc_rt::{helper}((int64_t)({lhs_cpp}), (int64_t)({rhs_cpp}), {width})"
            ));
        }
        BinOp::Div => return Ok(format!("harc_rt::harc_checked_div({lhs_cpp}, {rhs_cpp})")),
        BinOp::Mod => return Ok(format!("harc_rt::harc_checked_mod({lhs_cpp}, {rhs_cpp})")),
        _ => {}
    }
    Ok(format!("({lhs_cpp} {} {rhs_cpp})", cover_bin_op_cpp(op)))
}

fn cover_unary_cpp(op: UnOp, inner: &Expr, widths: &CoverWidths<'_>) -> Result<String, EmitError> {
    if !matches!(op, UnOp::Not) && has_unresolved_arch_width(inner, widths) {
        return Err(EmitError(
            "tbir: covergroup unary expression uses a parameter-dependent ARCH DUT port width; use an elaborated interface with a concrete packed width"
                .to_string(),
        ));
    }
    if matches!(op, UnOp::Not) {
        return Ok(format!("!({})", cover_bool_cpp(inner, widths)?));
    }
    let width = cover_expr_width(inner, widths);
    let rendered = cover_expr_cpp(inner, widths)?;
    Ok(match (op, width) {
        (UnOp::BitNotHost, _) => format!("~({rendered})"),
        (UnOp::Neg, Some(width)) if width > 128 => {
            let words = width.div_ceil(32);
            let value = cover_coerce_cpp(
                rendered,
                Some(width),
                width,
                cover_expr_signed(inner, widths),
            );
            format!(
                "harc_rt::harc_wide_mask_bits((harc_rt::HarcWide<{words}>{{}} - {value}), {width})"
            )
        }
        (UnOp::Neg, Some(width)) if width > 64 => {
            format!("harc_rt::harc_trunc_u128(-((_harc_u128)({rendered})), {width})")
        }
        (UnOp::BitNot, Some(width)) if width > 128 => {
            let value = cover_coerce_cpp(
                rendered,
                Some(width),
                width,
                cover_expr_signed(inner, widths),
            );
            format!("harc_rt::harc_wide_mask_bits(~({value}), {width})")
        }
        (UnOp::BitNot, Some(width)) if width > 64 => {
            format!("harc_rt::harc_trunc_u128(~((_harc_u128)({rendered})), {width})")
        }
        // `BitNot` (unlike `BitNotHost`) is the declared-width complement:
        // `~u` on a `uint<8>` is the 8-bit value `0xFF - u`, not the 64-bit
        // host complement. An unsigned result keeps only its `width` bits;
        // a signed one is the `sint<width>` VALUE, sign-filled into the
        // `int64_t` carrier from bit `width - 1` (correct whether the
        // operand arrived sign-filled or as the raw `width`-bit pattern).
        (UnOp::BitNot, Some(width)) if width < 64 => {
            if cover_expr_signed(inner, widths) {
                let shift = 64 - width;
                format!("((int64_t)(((int64_t)((uint64_t)(~({rendered})) << {shift})) >> {shift}))")
            } else {
                format!(
                    "((uint64_t)(((uint64_t)(~({rendered}))) & 0x{:X}ULL))",
                    (1u64 << width) - 1
                )
            }
        }
        _ => format!("{}({rendered})", cover_un_op_cpp(op)),
    })
}

fn cover_ternary_cpp(
    cond: &Expr,
    then_expr: &Expr,
    else_expr: &Expr,
    widths: &CoverWidths<'_>,
) -> Result<String, EmitError> {
    if has_unresolved_arch_width(then_expr, widths) || has_unresolved_arch_width(else_expr, widths)
    {
        return Err(EmitError(
            "tbir: covergroup ternary branches use a parameter-dependent ARCH DUT port width; use an elaborated interface with a concrete packed width"
                .to_string(),
        ));
    }
    let cond = cover_bool_cpp(cond, widths)?;
    let then_width = cover_expr_width(then_expr, widths);
    let else_width = cover_expr_width(else_expr, widths);
    let signed = cover_expr_signed(then_expr, widths) && cover_expr_signed(else_expr, widths);
    let width = cover_common_width(then_width, else_width);
    let mut then_cpp = cover_expr_cpp(then_expr, widths)?;
    let mut else_cpp = cover_expr_cpp(else_expr, widths)?;
    if let Some(width) = width.filter(|width| *width > 64) {
        then_cpp = cover_coerce_cpp(then_cpp, then_width, width, signed);
        else_cpp = cover_coerce_cpp(else_cpp, else_width, width, signed);
    }
    Ok(format!("({cond} ? {then_cpp} : {else_cpp})"))
}

fn cover_expr_cpp(e: &Expr, widths: &CoverWidths<'_>) -> Result<String, EmitError> {
    Ok(match e {
        Expr::Literal { value, .. } => format!("{value}"),
        Expr::WideLiteral(words) => super::expr::wide_literal_cpp(words),
        Expr::Port(p) => {
            let sig = cover_port_signal(widths, p)?;
            match &p.lane {
                None => format!("harc_rt::harc_read({sig})"),
                Some(lane) => {
                    let idx = match lane {
                        crate::ir::LaneIndex::Const(c) => c.to_string(),
                        crate::ir::LaneIndex::Var(index) => {
                            cover_bounded_index_cpp(index, widths, u64::MAX)?
                        }
                    };
                    match cover_lane_width(widths, p) {
                        Some(w) => {
                            format!("harc_rt::harc_vec_lane_read<{w}>({sig}, (std::size_t)({idx}))")
                        }
                        None => format!("{sig}[{idx}]"),
                    }
                }
            }
        }
        Expr::Binary(BinOp::Ashr, ..) => {
            return Err(EmitError("`>>>` is outside the covergroup sampler subset".into()));
        }
        Expr::Binary(op, a, b) => cover_binary_cpp(*op, a, b, widths)?,
        Expr::Unary(op, a) => cover_unary_cpp(*op, a, widths)?,
        Expr::Ternary(c, t, f) => cover_ternary_cpp(c, t, f, widths)?,
        Expr::BitSlice { target, hi, lo } => {
            let t = cover_expr_cpp(target, widths)?;
            let width = hi - lo + 1;
            if width <= 64 {
                format!("harc_rt::harc_bits(({t}), {hi}, {lo})")
            } else if width <= 128 {
                format!(
                    "static_cast<_harc_u128>(harc_rt::harc_wide_extract_bits<4>(({t}), {lo}, {width}))"
                )
            } else {
                let words = width.div_ceil(32);
                format!("harc_rt::harc_wide_extract_bits<{words}>(({t}), {lo}, {width})")
            }
        }
        Expr::BitSliceDyn { target, hi, lo } => {
            let target = cover_expr_cpp(target, widths)?;
            let hi = cover_bounded_index_cpp(hi, widths, u32::MAX.into())?;
            let lo = cover_bounded_index_cpp(lo, widths, u32::MAX.into())?;
            format!("harc_rt::harc_bits(({target}), (uint32_t)({hi}), (uint32_t)({lo}))")
        }
        Expr::WidthCast {
            kind,
            width,
            src_width,
            inner,
        } => cover_width_cast_cpp(*kind, *width, *src_width, inner, widths)?,
        // Hook-param cover target (`cover t.burst` / `cover t.data[i]`):
        // `param` is the hook-sampler closure's by-value argument, so the
        // sample reads `param.field` directly — same shape as v1 emitting
        // the field access over its by-value param. Only reachable from
        // `hook_sampler_registration`, whose closure binds `param`.
        Expr::CovHookParam {
            param,
            field,
            index,
        } => match index {
            Some(idx) => {
                let i = cover_bounded_index_cpp(idx, widths, u64::MAX)?;
                format!("{param}.{field}[{i}]")
            }
            None => format!("{param}.{field}"),
        },
        Expr::CovHookArg { param } => param.clone(),
        Expr::Call(target, args) => {
            if args
                .iter()
                .any(|arg| has_unresolved_arch_width(arg, widths))
            {
                return Err(EmitError(
                    "tbir: covergroup call argument uses a parameter-dependent ARCH DUT port width; use an elaborated interface with a concrete packed width"
                        .to_string(),
                ));
            }
            let name = match target {
                // A pure helper's declared parameter types are retained and
                // checked during lowering/verification.  They provide the
                // exact C++ carrier context for wide values (`HarcWide<N>`),
                // so rejecting the argument here would discard information
                // the call already has.
                CallTarget::Helper { function, name, .. } => {
                    let helper = widths
                        .prog
                        .functions
                        .get(function.index())
                        .filter(|candidate| {
                            candidate.id == *function
                                && candidate.kind == crate::ir::FunctionKind::Helper
                                && candidate.name == *name
                        })
                        .ok_or_else(|| {
                            EmitError(format!(
                                "tbir: covergroup call references missing or stale helper fn{} `{name}`",
                                function.0
                            ))
                        })?;
                    if helper.params.len() != args.len() {
                        return Err(EmitError(format!(
                            "tbir: covergroup helper fn{} `{name}` expects {} argument(s), got {}",
                            function.0,
                            helper.params.len(),
                            args.len()
                        )));
                    }
                    super::expr::helper_cpp_name(name)
                }
                CallTarget::ExternFn { name, .. } => {
                    // FFI arguments do not yet carry parameter metadata in
                    // CallTarget, so retain the conservative wide gate.
                    reject_wide_cpp_operand(
                        "call argument",
                        &args.iter().collect::<Vec<_>>(),
                        widths,
                    )?;
                    name.clone()
                }
                other => {
                    return Err(EmitError(format!(
                        "tbir: covergroup target call is outside the sampler subset: {other:?}"
                    )))
                }
            };
            let mut rendered = Vec::with_capacity(args.len());
            for arg in args {
                rendered.push(cover_expr_cpp(arg, widths)?);
            }
            format!("{name}({})", rendered.join(", "))
        }
        other => {
            return Err(EmitError(format!(
                "tbir: covergroup target expression is outside the sampler subset: {other:?}"
            )));
        }
    })
}

fn cover_port_signal(widths: &CoverWidths<'_>, port: &PortRef) -> Result<String, EmitError> {
    if let Some(plan) = widths.dut_access {
        let access = plan
            .resolve(port)
            .map_err(|error| EmitError(format!("tbir: {error}")))?;
        if matches!(
            access.access(),
            crate::ir::PortAccess::Probe | crate::ir::PortAccess::Force
        ) {
            let probe = plan
                .probe_for_port(port)
                .map_err(|error| EmitError(format!("tbir: {error}")))?;
            return Ok(format!(
                "dut->rootp->{}",
                crate::codegen::sv_stub::mangled_accessor(plan.dut_type(), probe.name())
            ));
        }
        let separator = if access.aggregate() { "." } else { "_" };
        return Ok(format!("dut->{}", access.path().join(separator)));
    }
    Ok(format!("dut->{}", port.port_path.join("_")))
}

fn cover_lane_width(widths: &CoverWidths<'_>, port: &PortRef) -> Option<u32> {
    widths
        .dut_access
        .and_then(|plan| plan.resolve(port).ok())
        .and_then(|access| access.packed_lane_width())
        .or_else(|| widths.lanes.get(&port.port_path.join("_")).copied())
}

fn cover_bin_op_cpp(op: BinOp) -> &'static str {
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

fn cover_un_op_cpp(op: UnOp) -> &'static str {
    match op {
        UnOp::Neg => "-",
        UnOp::Not => "!",
        UnOp::BitNot | UnOp::BitNotHost => "~",
    }
}

/// The source width of a coverpoint width cast. `src_width` is what
/// lowering could read off the receiver. A hook parameter (`v`), its record
/// field (`t.f`) or a DUT port has no type until the emitter binds it
/// (`hook_types` / the DUT access plan), so fall back to the declared width
/// the emitter can see — for those typed leaves only. A composite
/// receiver's carrier width is an expression-typing question this sampler
/// does not settle, so it keeps the unknown-source shapes. `as sint<N>`
/// records `Some(N)` deliberately and is never overridden.
fn cover_cast_source_width(
    src_width: Option<u32>,
    inner: &Expr,
    widths: &CoverWidths<'_>,
) -> Option<u32> {
    src_width.or_else(|| match inner {
        Expr::CovHookArg { .. } | Expr::CovHookParam { .. } | Expr::Port(_) => {
            cover_expr_width(inner, widths)
        }
        _ => None,
    })
}

/// `.resize<N>()` keeps a signed receiver's signedness, exactly as
/// `lower_width_method` does procedurally. Lowering applies that rule
/// itself (as a `Sext` shape) whenever it can see the receiver is signed;
/// the receivers it cannot see — a `sint` hook parameter, a `sint` record
/// field of one, a signed DUT port — reach the emitter as a `Resize` with
/// no source width. `as uint<N>` / `as bits<N>` over an unknown source
/// lower to `Trunc` (the same emitted shape), so `Resize { src_width: None }`
/// is always the method. Returns the source width when the late signed
/// shape applies.
fn late_signed_resize_source(
    kind: WidthCastKind,
    src_width: Option<u32>,
    inner: &Expr,
    widths: &CoverWidths<'_>,
) -> Option<u32> {
    if kind != WidthCastKind::Resize || src_width.is_some() {
        return None;
    }
    let sw = cover_cast_source_width(None, inner, widths)?;
    cover_expr_signed(inner, widths).then_some(sw)
}

fn cover_width_cast_cpp(
    kind: WidthCastKind,
    width: u32,
    src_width: Option<u32>,
    inner: &Expr,
    widths: &CoverWidths<'_>,
) -> Result<String, EmitError> {
    let effective_src = cover_cast_source_width(src_width, inner, widths);
    if let Some(sw) = late_signed_resize_source(kind, src_width, inner, widths) {
        let shaped = crate::ir::lower::covergroups::signed_resize(inner.clone(), width, sw);
        return cover_expr_cpp(&shaped, widths);
    }
    // Lowering already checked known receiver widths. When the width is
    // only available here, enforce the same rule for source width methods.
    if let (None, Some(sw)) = (src_width, effective_src) {
        if let Some(why) =
            crate::ir::lower::covergroups::late_width_method_direction_violation(kind, width, sw)
        {
            return Err(EmitError(format!("covergroup coverpoint {why}")));
        }
    }
    let e = cover_expr_cpp(inner, widths)?;
    let src_width = match kind {
        WidthCastKind::Zext | WidthCastKind::Sext => effective_src,
        WidthCastKind::Trunc | WidthCastKind::TruncMethod | WidthCastKind::Resize => src_width,
    };
    if let Some(words) = super::wide_scalar_words(width) {
        return Ok(match kind {
            WidthCastKind::Trunc | WidthCastKind::TruncMethod => {
                format!("harc_rt::harc_wide_trunc<{words}>({e}, {width})")
            }
            WidthCastKind::Zext => match src_width {
                Some(sw) => format!("harc_rt::harc_wide_zext<{words}>({e}, {sw})"),
                None => format!("harc_rt::harc_wide_zext<{words}>({e})"),
            },
            WidthCastKind::Sext => match src_width {
                Some(sw) if sw < width => {
                    format!("harc_rt::harc_wide_sext<{words}>({e}, {sw}, {width})")
                }
                Some(sw) => format!("harc_rt::harc_wide_trunc<{words}>({e}, {sw})"),
                None => format!("harc_rt::harc_wide_zext<{words}>({e})"),
            },
            WidthCastKind::Resize => match src_width {
                Some(sw) if width < sw => {
                    format!("harc_rt::harc_wide_trunc<{words}>({e}, {width})")
                }
                Some(sw) => format!("harc_rt::harc_wide_zext<{words}>({e}, {sw})"),
                None => format!("harc_rt::harc_wide_trunc<{words}>({e}, {width})"),
            },
        });
    }
    let c_unsigned = if width > 64 { "_harc_u128" } else { "uint64_t" };
    let mask = |w: u32| (1u64 << w) - 1;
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
    // Zero-extend from the SOURCE width, as procedural `width_cast_cpp`
    // does: a signed source (`sint<8>` -1) lives sign-filled in an
    // `int64_t` carrier, so a bare widening cast sampled 2^64-1, not 0xFF.
    let zext_shape = |e: &str| match src_width {
        Some(sw) => format!("(({c_unsigned})(harc_rt::harc_trunc_u128((_harc_u128)({e}), {sw})))"),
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
            Some(sw) if sw <= width => {
                if width > 64 {
                    format!("harc_rt::harc_sext_u128((_harc_u128)({e}), {sw}, {width})")
                } else {
                    // A sign-extended `sint<N>` value at every N ≤ 64, as
                    // in procedural code (not the masked N-bit pattern).
                    let shift = 64 - sw;
                    format!("((int64_t)(((int64_t)((uint64_t)({e}) << {shift})) >> {shift}))")
                }
            }
            _ if width <= 64 => format!("((int64_t)((uint64_t)({e})))"),
            _ => plain_cast(&e),
        },
        WidthCastKind::Resize => match src_width {
            Some(sw) if width < sw => trunc_shape(&e),
            Some(_) => plain_cast(&e),
            None => trunc_shape(&e),
        },
    })
}

/// Bin membership for a sample wider than 128 bits. `_v` holds the
/// canonical `target_width`-bit pattern (see `sample_body`). Each bound is
/// brought to a common width — the wider of the target and the bound —
/// as a masked `HarcWide` pattern, so only the runtime's homogeneous
/// `HarcWide<N>` operators are used: `==` for exact values, unsigned `<`
/// for an unsigned comparison, and `harc_wide_slt` at the common width
/// when the sample and the bound are both signed (a signed sample against
/// a decimal constant is a signed comparison, as at narrower widths).
fn wide_bin_membership(
    values: &[CovBinValue],
    target: &Expr,
    target_width: u32,
    widths: &CoverWidths<'_>,
) -> Result<String, EmitError> {
    let target_signed = cover_expr_signed(target, widths);
    // (lhs, rhs, common width, signed) for `_v` against one bound.
    let operands = |b: &CovBinBound| -> Result<(String, String, u32, bool), EmitError> {
        let (bound_width, bound_signed) = match b {
            CovBinBound::Const(value) => (64, *value <= i64::MAX as u64),
            CovBinBound::ConstSigned(_) => (64, true),
            CovBinBound::Runtime(expr) => (
                cover_expr_width(expr, widths).unwrap_or(64),
                cover_expr_signed(expr, widths),
            ),
        };
        let signed = target_signed && bound_signed;
        let width = target_width.max(bound_width);
        let words = width.div_ceil(32);
        let masked = |value: String| format!("harc_rt::harc_wide_mask_bits({value}, {width})");
        let lhs = if width == target_width {
            "_v".to_string()
        } else {
            masked(cover_coerce_cpp(
                "_v".to_string(),
                Some(target_width),
                width,
                signed,
            ))
        };
        let rhs = match b {
            // The converting constructor zero-fills an unsigned operand and
            // sign-fills a negative signed one across every word; masking
            // to `width` then leaves the `width`-bit two's-complement
            // pattern of the constant.
            CovBinBound::Const(value) => {
                masked(format!("harc_rt::HarcWide<{words}>((uint64_t){value}ULL)"))
            }
            CovBinBound::ConstSigned(value) if *value == i64::MIN => masked(format!(
                "harc_rt::HarcWide<{words}>((int64_t)(-9223372036854775807LL - 1))"
            )),
            CovBinBound::ConstSigned(value) => {
                masked(format!("harc_rt::HarcWide<{words}>((int64_t)({value}LL))"))
            }
            CovBinBound::Runtime(expr) => {
                let rendered = cover_expr_cpp(expr, widths)?;
                masked(cover_coerce_cpp(
                    rendered,
                    cover_expr_width(expr, widths),
                    width,
                    signed,
                ))
            }
        };
        Ok((lhs, rhs, width, signed))
    };
    let compare = |b: &CovBinBound, op: BinOp| -> Result<String, EmitError> {
        let (lhs, rhs, width, signed) = operands(b)?;
        Ok(match (op, signed) {
            (BinOp::Eq, _) => format!("({lhs} == {rhs})"),
            (BinOp::Lt, true) => format!("harc_rt::harc_wide_slt({lhs}, {rhs}, {width})"),
            (BinOp::Lt, false) => format!("({lhs} < {rhs})"),
            (BinOp::Ge, true) => format!("(!harc_rt::harc_wide_slt({lhs}, {rhs}, {width}))"),
            (BinOp::Le, true) => format!("(!harc_rt::harc_wide_slt({rhs}, {lhs}, {width}))"),
            (BinOp::Ge, false) => format!("({lhs} >= {rhs})"),
            (BinOp::Le, false) => format!("({lhs} <= {rhs})"),
            _ => unreachable!("bin membership compares with ==, >=, < or <="),
        })
    };
    let mut parts = Vec::with_capacity(values.len());
    for v in values {
        parts.push(match v {
            CovBinValue::Eq(x) => compare(x, BinOp::Eq)?,
            CovBinValue::Range {
                lo,
                hi,
                upper_exclusive,
            } => {
                let upper_op = if *upper_exclusive {
                    BinOp::Lt
                } else {
                    BinOp::Le
                };
                match (lo, hi) {
                    (Some(l), Some(h)) => {
                        format!("({} && {})", compare(l, BinOp::Ge)?, compare(h, upper_op)?)
                    }
                    (Some(l), None) => compare(l, BinOp::Ge)?,
                    (None, Some(h)) => compare(h, upper_op)?,
                    (None, None) => "true".to_string(),
                }
            }
        });
    }
    Ok(format!("({})", parts.join(" || ")))
}

fn bin_membership(
    values: &[CovBinValue],
    target: &Expr,
    widths: &CoverWidths<'_>,
) -> Result<String, EmitError> {
    if values.is_empty() {
        return Ok("(false)".to_string());
    }
    if let Some(width) = cover_expr_width(target, widths).filter(|width| *width > 128) {
        return wide_bin_membership(values, target, width, widths);
    }
    // Render one bin bound — an exact value or a range end, which are
    // the same thing here. A constant folds inline; a runtime bound is
    // emitted with the same expression lowerer used for point targets,
    // matching v1's per-sample `emit_expr(bound)`.
    //
    // NOT byte-for-byte, and deliberately so: `cover_expr_cpp`
    // parenthesises a compound expression, v1 does not. For an operator
    // that binds tighter than the comparison (`{dut.en + 4}` ->
    // `_v == harc_read(dut->en) + 4`) the two agree. For one that does
    // not, v1 is WRONG: `{dut.en | 8}` emits `_v == harc_read(dut->en) | 8`,
    // which C++ groups as `(_v == en) | 8` — non-zero always, so the bin
    // hits on every sample. TB-IR emits `_v == (harc_read(dut->en) | 8)`
    // and counts what the user wrote.
    //
    // So a low-precedence operator here is a place TB-IR is AHEAD, and
    // a program using one must not go in `tbir_equiv_fixtures.txt` — the
    // trace diff would fail on v1's bug. `cov_runtime_bin_value_test`
    // uses `+` for exactly that reason; the divergence itself is pinned
    // by `a_low_precedence_bin_value_is_a_place_v1_is_wrong`. The same
    // was already true of range bounds before exact values joined them.
    let bound = |b: &CovBinBound| -> Result<String, EmitError> {
        match b {
            CovBinBound::Const(x) => Ok(x.to_string()),
            CovBinBound::ConstSigned(x) if *x == i64::MIN => {
                // A decimal i64::MIN literal is lexed as an unsigned C++
                // literal before unary minus is applied. Keep the operand
                // signed so comparisons against a signed sample stay signed.
                Ok("(-9223372036854775807LL - 1)".to_string())
            }
            CovBinBound::ConstSigned(x) => Ok(x.to_string()),
            CovBinBound::Runtime(e) => cover_expr_cpp(e, widths),
        }
    };
    // Runtime bounds are emitted as their native carriers (wide values use
    // `_harc_u128`).  C++ would then apply the usual unsigned promotion when
    // comparing them with `_v`, which reverses signed intervals such as
    // `[-1..1]` for a signed 65-bit target.  Preserve HARC's common numeric
    // type: when the sampled target and a runtime bound are both signed,
    // sign-extend both to the widest operand before ordering them.
    let signed_common_width = |b: &CovBinBound| {
        let target_width = cover_expr_width(target, widths).unwrap_or(64);
        let target_signed = cover_expr_signed(target, widths);
        if !target_signed {
            return None;
        }
        match b {
            CovBinBound::ConstSigned(_) => Some(target_width.max(64)),
            // Ordinary positive literals that fit the signed host carrier
            // participate in a signed comparison with a signed sample. Keep
            // larger unsigned constants on the unsigned path.
            CovBinBound::Const(value) if *value <= i64::MAX as u64 => Some(target_width.max(64)),
            CovBinBound::Runtime(expr) if cover_expr_signed(expr, widths) => {
                Some(target_width.max(cover_expr_width(expr, widths).unwrap_or(64)))
            }
            _ => None,
        }
    };
    let signed_operand =
        |rendered: String, expr: Option<&Expr>, source_width: Option<u32>, width: u32| {
            cover_coerce_cpp(
                rendered,
                source_width.or_else(|| expr.and_then(|e| cover_expr_width(e, widths))),
                width,
                true,
            )
        };
    let compare = |lhs: String,
                   rhs: String,
                   rhs_expr: Option<&Expr>,
                   rhs_source_width: Option<u32>,
                   op: BinOp,
                   width: Option<u32>| {
        // Keep the established C++ spelling for narrow signed comparisons.
        // The unsigned carrier only needs width-aware ordering once a common
        // signed operand is wider than the host signed integer range.
        if let Some(width) = width {
            if width <= 64 {
                return match op {
                    BinOp::Eq => format!("({lhs} == {rhs})"),
                    _ => format!("{lhs} {} {rhs}", cover_bin_op_cpp(op)),
                };
            }
            if width > 128 {
                return match op {
                    BinOp::Eq => format!("({lhs} == {rhs})"),
                    _ => format!("{lhs} {} {rhs}", cover_bin_op_cpp(op)),
                };
            }
            let lhs = signed_operand(lhs, Some(target), None, width);
            let rhs = signed_operand(rhs, rhs_expr, rhs_source_width, width);
            let less = |a: &str, b: &str| {
                format!("harc_rt::harc_slt_u128((_harc_u128)({a}), (_harc_u128)({b}), {width})")
            };
            return match op {
                BinOp::Lt => less(&lhs, &rhs),
                BinOp::Le => format!("(!{})", less(&rhs, &lhs)),
                BinOp::Gt => less(&rhs, &lhs),
                BinOp::Ge => format!("(!{})", less(&lhs, &rhs)),
                BinOp::Eq => format!("(({lhs}) == ({rhs}))"),
                _ => format!("({lhs} {} {rhs})", cover_bin_op_cpp(op)),
            };
        }
        match op {
            BinOp::Eq => format!("({lhs} == {rhs})"),
            _ => format!("{lhs} {} {rhs}", cover_bin_op_cpp(op)),
        }
    };
    let mut parts = Vec::with_capacity(values.len());
    for v in values {
        let part = match v {
            CovBinValue::Eq(x) => {
                let x_rendered = bound(x)?;
                let width = signed_common_width(x);
                format!(
                    "{}",
                    compare(
                        "_v".to_string(),
                        x_rendered,
                        match x {
                            CovBinBound::Runtime(expr) => Some(expr),
                            CovBinBound::Const(_) | CovBinBound::ConstSigned(_) => None,
                        },
                        match x {
                            CovBinBound::ConstSigned(_) => Some(64),
                            CovBinBound::Const(value) if *value <= i64::MAX as u64 => Some(64),
                            _ => None,
                        },
                        BinOp::Eq,
                        width,
                    )
                )
            }
            CovBinValue::Range {
                lo,
                hi,
                upper_exclusive,
            } => {
                let upper_op = if *upper_exclusive {
                    BinOp::Lt
                } else {
                    BinOp::Le
                };
                match (lo, hi) {
                    (Some(l), Some(h)) => {
                        let lo = bound(l)?;
                        let hi = bound(h)?;
                        format!(
                            "({} && {})",
                            compare(
                                "_v".to_string(),
                                lo,
                                match l {
                                    CovBinBound::Runtime(expr) => Some(expr),
                                    CovBinBound::Const(_) | CovBinBound::ConstSigned(_) => None,
                                },
                                match l {
                                    CovBinBound::ConstSigned(_) => Some(64),
                                    CovBinBound::Const(value) if *value <= i64::MAX as u64 =>
                                        Some(64),
                                    _ => None,
                                },
                                BinOp::Ge,
                                signed_common_width(l),
                            ),
                            compare(
                                "_v".to_string(),
                                hi,
                                match h {
                                    CovBinBound::Runtime(expr) => Some(expr),
                                    CovBinBound::Const(_) | CovBinBound::ConstSigned(_) => None,
                                },
                                match h {
                                    CovBinBound::ConstSigned(_) => Some(64),
                                    CovBinBound::Const(value) if *value <= i64::MAX as u64 =>
                                        Some(64),
                                    _ => None,
                                },
                                upper_op,
                                signed_common_width(h),
                            )
                        )
                    }
                    (Some(l), None) => format!(
                        "{}",
                        compare(
                            "_v".to_string(),
                            bound(l)?,
                            match l {
                                CovBinBound::Runtime(expr) => Some(expr),
                                CovBinBound::Const(_) | CovBinBound::ConstSigned(_) => None,
                            },
                            match l {
                                CovBinBound::ConstSigned(_) => Some(64),
                                CovBinBound::Const(value) if *value <= i64::MAX as u64 => Some(64),
                                _ => None,
                            },
                            BinOp::Ge,
                            signed_common_width(l),
                        )
                    ),
                    (None, Some(h)) => format!(
                        "{}",
                        compare(
                            "_v".to_string(),
                            bound(h)?,
                            match h {
                                CovBinBound::Runtime(expr) => Some(expr),
                                CovBinBound::Const(_) | CovBinBound::ConstSigned(_) => None,
                            },
                            match h {
                                CovBinBound::ConstSigned(_) => Some(64),
                                CovBinBound::Const(value) if *value <= i64::MAX as u64 => Some(64),
                                _ => None,
                            },
                            upper_op,
                            signed_common_width(h),
                        )
                    ),
                    (None, None) => "(true)".to_string(),
                }
            }
        };
        parts.push(part);
    }
    Ok(format!("({})", parts.join(" || ")))
}

fn covgroup_state_members(out: &mut String, schema: &CovgroupSchema) {
    let crosses = auto_cross_pairs(schema);
    let declared = declared_crosses(schema);
    writeln!(out, "struct {} {{", schema.name).ok();
    for p in &schema.points {
        writeln!(out, "{INDENT}struct {{").ok();
        for b in &p.bins {
            writeln!(out, "{INDENT}{INDENT}uint64_t {} = 0;", b.name).ok();
        }
        writeln!(out, "{INDENT}}} {};", p.name).ok();
    }
    for &(ai, bi) in &crosses {
        let (a, b) = (&schema.points[ai], &schema.points[bi]);
        writeln!(
            out,
            "{INDENT}uint64_t _auto_cross_{}__{}[{}][{}] = {{}};",
            a.name,
            b.name,
            a.bins.len(),
            b.bins.len()
        )
        .ok();
    }
    for cross in &declared {
        writeln!(
            out,
            "{INDENT}uint64_t {}[{}] = {{}};",
            cross.storage, cross.total_bins
        )
        .ok();
    }
    writeln!(out).ok();
}

/// `struct <Name> { ... bin counters ... void report() const { ... } };`
pub(super) fn covgroup_struct(out: &mut String, schema: &CovgroupSchema) {
    covgroup_state_members(out, schema);
    writeln!(
        out,
        "{INDENT}void report(harc_rt::log::HarcLogContext& log_ctx) const {{"
    )
    .ok();
    emit_covgroup_report_body(out, schema, 2);
    writeln!(out, "{INDENT}}}").ok();
    writeln!(out, "}};").ok();
    writeln!(out).ok();
}

pub(super) fn common_covgroup_declaration(out: &mut String, schema: &CovgroupSchema) {
    covgroup_state_members(out, schema);
    writeln!(
        out,
        "{INDENT}void report(harc_rt::log::HarcLogContext& log_ctx) const;"
    )
    .ok();
    writeln!(out, "}};").ok();
    writeln!(out).ok();
}

pub(super) fn common_covgroup_definition(out: &mut String, schema: &CovgroupSchema) {
    writeln!(
        out,
        "void {}::report(harc_rt::log::HarcLogContext& log_ctx) const {{",
        schema.name
    )
    .ok();
    emit_covgroup_report_body(out, schema, 1);
    writeln!(out, "}}").ok();
    writeln!(out).ok();
}

fn emit_covgroup_report_body(out: &mut String, schema: &CovgroupSchema, depth: usize) {
    let crosses = auto_cross_pairs(schema);
    let declared = declared_crosses(schema);
    let pad = INDENT.repeat(depth);
    let pad1 = INDENT.repeat(depth + 1);

    // report() — same ARCH-format coverage dump as v1 (stdout).
    let total_bins: usize = schema.points.iter().map(|p| p.bins.len()).sum();
    writeln!(
        out,
        "{pad}uint64_t _total = {total_bins}; uint64_t _hit = 0;"
    )
    .ok();
    for p in &schema.points {
        for b in &p.bins {
            writeln!(out, "{pad}if ({}.{} > 0) _hit++;", p.name, b.name).ok();
        }
    }
    writeln!(
        out,
        "{pad}harc_rt::log::harc_print_covergroup_summary(\"{}\", _hit, _total);",
        schema.name
    )
    .ok();
    writeln!(
        out,
        "{pad}harc_rt::log::harc_cov_json_summary(log_ctx.coverage_json, \"{}\", _hit, _total);",
        schema.name
    )
    .ok();
    for p in &schema.points {
        for b in &p.bins {
            writeln!(
                out,
                "{pad}harc_rt::log::harc_print_covergroup_bin(\"{0}\", \"{1}\", {0}.{1});",
                p.name, b.name
            )
            .ok();
            writeln!(
                out,
                "{pad}harc_rt::log::harc_cov_json_bin(log_ctx.coverage_json, \"{}\", \"{}\", \"{}\", {}.{});",
                schema.name, p.name, b.name, p.name, b.name
            )
            .ok();
        }
    }
    // Declared crosses report before the auto-crosses — v1 ordering.
    for cross in &declared {
        writeln!(out, "{pad}{{").ok();
        writeln!(out, "{pad1}uint64_t _cross_hit = 0;").ok();
        writeln!(out, "{pad1}uint64_t _cross_missing = 0;").ok();
        writeln!(
            out,
            "{pad1}for (size_t _i = 0; _i < {}; ++_i) if ({}[_i] > 0) _cross_hit++;",
            cross.total_bins, cross.storage
        )
        .ok();
        writeln!(
            out,
            "{pad1}harc_rt::log::harc_print_covergroup_cross_summary(\"{}\", \"cross\", \"{}\", _cross_hit, {});",
            schema.name, cross.label, cross.total_bins
        )
        .ok();
        writeln!(
            out,
            "{pad1}harc_rt::log::harc_cov_json_cross_summary(log_ctx.coverage_json, \"{}\", \"cross\", \"{}\", _cross_hit, {});",
            schema.name, cross.label, cross.total_bins
        )
        .ok();
        for (idx, label) in cross_bin_labels(cross) {
            writeln!(
                out,
                "{pad1}harc_rt::log::harc_cov_json_cross_bin(log_ctx.coverage_json, \"{}\", \"cross\", \"{}\", \"{}\", {}[{idx}]);",
                schema.name, cross.label, label, cross.storage
            )
            .ok();
            writeln!(
                out,
                "{pad1}if ({}[{idx}] == 0) {{ if (_cross_missing < {CROSS_MISSING_DETAIL_LIMIT}) harc_rt::log::harc_print_covergroup_missing_bin(\"{label}\"); _cross_missing++; }}",
                cross.storage
            )
            .ok();
        }
        writeln!(
            out,
            "{pad1}harc_rt::log::harc_print_covergroup_more_missing(_cross_missing, {CROSS_MISSING_DETAIL_LIMIT}, \"cross\");"
        )
        .ok();
        writeln!(out, "{pad}}}").ok();
    }
    for &(ai, bi) in &crosses {
        let (a, b) = (&schema.points[ai], &schema.points[bi]);
        writeln!(out, "{pad}{{").ok();
        writeln!(out, "{pad1}uint64_t _cross_hit = 0;").ok();
        writeln!(out, "{pad1}uint64_t _cross_missing = 0;").ok();
        writeln!(
            out,
            "{pad1}for (size_t _i = 0; _i < {}; ++_i) for (size_t _j = 0; _j < {}; ++_j) if (_auto_cross_{}__{}[_i][_j] > 0) _cross_hit++;",
            a.bins.len(),
            b.bins.len(),
            a.name,
            b.name
        )
        .ok();
        writeln!(
            out,
            "{pad1}harc_rt::log::harc_print_covergroup_cross_summary(\"{}\", \"auto_cross\", \"{} x {}\", _cross_hit, {});",
            schema.name,
            a.name,
            b.name,
            a.bins.len() * b.bins.len()
        )
        .ok();
        writeln!(
            out,
            "{pad1}harc_rt::log::harc_cov_json_cross_summary(log_ctx.coverage_json, \"{}\", \"auto_cross\", \"{} x {}\", _cross_hit, {});",
            schema.name,
            a.name,
            b.name,
            a.bins.len() * b.bins.len()
        )
        .ok();
        for (i, ab) in a.bins.iter().enumerate() {
            for (j, bb) in b.bins.iter().enumerate() {
                writeln!(
                    out,
                    "{pad1}harc_rt::log::harc_cov_json_cross_bin(log_ctx.coverage_json, \"{}\", \"auto_cross\", \"{} x {}\", \"{}.{} x {}.{}\", _auto_cross_{}__{}[{}][{}]);",
                    schema.name, a.name, b.name, a.name, ab.name, b.name, bb.name, a.name, b.name, i, j
                )
                .ok();
                writeln!(
                    out,
                    "{pad1}if (_auto_cross_{}__{}[{}][{}] == 0) {{ if (_cross_missing < {CROSS_MISSING_DETAIL_LIMIT}) harc_rt::log::harc_print_covergroup_missing_bin(\"{}.{} x {}.{}\"); _cross_missing++; }}",
                    a.name, b.name, i, j, a.name, ab.name, b.name, bb.name
                )
                .ok();
            }
        }
        writeln!(
            out,
            "{pad1}harc_rt::log::harc_print_covergroup_more_missing(_cross_missing, {CROSS_MISSING_DETAIL_LIMIT}, \"auto-cross\");"
        )
        .ok();
        writeln!(out, "{pad}}}").ok();
    }
}

/// `_checkers.push_back([&]() { ...sample... });` at depth 1 — same
/// registration point and body shape as v1's clock-sample path, so the
/// per-cycle bin counts are identical. `instance` is the C++ lvalue of
/// the covergroup instance (`_tb.cov`).
pub(super) fn sampler_registration(
    out: &mut String,
    prog: &TbProgram,
    schema: &CovgroupSchema,
    instance: &str,
    lanes: &HashMap<String, u32>,
    ports: &HashMap<String, u32>,
    dut_access: Option<&DutAccessPlan>,
) -> Result<(), EmitError> {
    writeln!(out, "{INDENT}_checkers.push_back([&]() {{").ok();
    let hook_types = HashMap::new();
    sample_body(
        out,
        schema,
        instance,
        &CoverWidths {
            prog,
            lanes,
            ports,
            dut_access,
            hook_types: &hook_types,
        },
        2,
    )?;
    writeln!(out, "{INDENT}}});").ok();
    Ok(())
}

/// Emit the per-point bin-membership tests + cross updates that make up
/// one covergroup sample, at indentation `depth`. Shared by the clock
/// (`_checkers`) and hook (`<Type>_<method>_<side>`) registration
/// wrappers; the body is identical so the per-sample bin counts match
/// regardless of trigger (byte-mirrors v1's `emit_covergroup_sample_body`).
fn sample_body(
    out: &mut String,
    schema: &CovgroupSchema,
    instance: &str,
    widths: &CoverWidths<'_>,
    depth: usize,
) -> Result<(), EmitError> {
    let crosses = auto_cross_pairs(schema);
    let declared = declared_crosses(schema);
    let any_cross = !crosses.is_empty() || !declared.is_empty();
    let pad2 = INDENT.repeat(depth);
    let pad3 = INDENT.repeat(depth + 1);
    let pad4 = INDENT.repeat(depth + 2);
    if any_cross {
        for p in schema.points.iter().filter(|p| !p.bins.is_empty()) {
            writeln!(
                out,
                "{pad2}bool _cg_hit_{}[{}] = {{}};",
                p.name,
                p.bins.len()
            )
            .ok();
        }
    }
    for p in &schema.points {
        writeln!(out, "{pad2}{{").ok();
        let target = cover_expr_cpp(&p.target, widths)?;
        let target_width = cover_expr_width(&p.target, widths);
        if let Some(words) = target_width.and_then(super::wide_scalar_words) {
            // A sample wider than 128 bits is held at full width, as the
            // canonical `width`-bit pattern (signed values are compared with
            // `harc_wide_slt` against that same width in `bin_membership`).
            // It used to be cast to a 64-bit scalar: an unsigned sample was
            // silently reduced to its low 64 bits, and a signed one did not
            // compile (`HarcWide` -> `int64_t` is ambiguous).
            let width = target_width.expect("wide sample has a width");
            let value = cover_coerce_cpp(target, Some(width), width, false);
            writeln!(
                out,
                "{pad3}harc_rt::HarcWide<{words}> _v = harc_rt::harc_wide_mask_bits({value}, {width});"
            )
            .ok();
        } else {
            let sample_type = match (cover_expr_signed(&p.target, widths), target_width) {
                (true, Some(width)) if width > 64 => "_harc_u128",
                (true, _) => "int64_t",
                (false, Some(width)) if width > 64 => "_harc_u128",
                (false, _) => "uint64_t",
            };
            writeln!(out, "{pad3}{sample_type} _v = ({sample_type})({target});").ok();
        }
        // Strict fit: a constant bin value or range bound is compared with
        // the sample, so on a coverpoint of known type it must fit that
        // type (`[2..300]` or `{-1}` on a `uint<8>` point is an error).
        // A bare DUT-port read is width-erased (its value can exceed its
        // port width once composed, `(dut.en << 1)`), so only a point
        // that reads no port has a declared type to judge against.
        if let Some(width) = target_width.filter(|_| !coverpoint_reads_port(&p.target)) {
            let signed = cover_expr_signed(&p.target, widths);
            for b in &p.bins {
                for value in &b.values {
                    let bounds: Vec<&CovBinBound> = match value {
                        CovBinValue::Eq(x) => vec![x],
                        CovBinValue::Range { lo, hi, .. } => lo.iter().chain(hi.iter()).collect(),
                    };
                    for bound in bounds {
                        let Some(exact) = crate::ir::lower::covergroups::constant_bin_bound(bound)
                        else {
                            continue;
                        };
                        if let Some(message) = crate::ir::lower::covergroups::bin_fit_error(
                            &schema.name,
                            &p.name,
                            &b.name,
                            &exact,
                            width,
                            signed,
                        ) {
                            return Err(EmitError(message));
                        }
                    }
                }
            }
        }
        for (bin_idx, b) in p.bins.iter().enumerate() {
            let membership = bin_membership(&b.values, &p.target, widths)?;
            if !any_cross {
                writeln!(
                    out,
                    "{pad3}if ({membership}) {instance}.{}.{}++;",
                    p.name, b.name
                )
                .ok();
            } else {
                writeln!(
                    out,
                    "{pad3}if ({membership}) {{ {instance}.{}.{}++; _cg_hit_{}[{bin_idx}] = true; }}",
                    p.name, b.name, p.name
                )
                .ok();
            }
        }
        writeln!(out, "{pad2}}}").ok();
    }
    for &(ai, bi) in &crosses {
        let (a, b) = (&schema.points[ai], &schema.points[bi]);
        writeln!(
            out,
            "{pad2}for (size_t _i = 0; _i < {}; ++_i) {{",
            a.bins.len()
        )
        .ok();
        writeln!(
            out,
            "{pad3}for (size_t _j = 0; _j < {}; ++_j) {{",
            b.bins.len()
        )
        .ok();
        writeln!(
            out,
            "{pad4}if (_cg_hit_{}[_i] && _cg_hit_{}[_j]) {instance}._auto_cross_{}__{}[_i][_j]++;",
            a.name, b.name, a.name, b.name
        )
        .ok();
        writeln!(out, "{pad3}}}").ok();
        writeln!(out, "{pad2}}}").ok();
    }
    // Declared-cross updates: bump the flat cell for every combination
    // of bins hit in THIS sample (v1's nested `_i0.._iN` loops).
    for cross in &declared {
        for (idx, point) in cross.points.iter().enumerate() {
            let pad = INDENT.repeat(depth + idx);
            writeln!(
                out,
                "{pad}for (size_t _i{idx} = 0; _i{idx} < {}; ++_i{idx}) {{",
                point.bins.len()
            )
            .ok();
        }
        let pad_if = INDENT.repeat(depth + cross.points.len());
        let pad_body = INDENT.repeat(depth + 1 + cross.points.len());
        let hit_cond = cross
            .points
            .iter()
            .enumerate()
            .map(|(idx, point)| format!("_cg_hit_{}[_i{idx}]", point.name))
            .collect::<Vec<_>>()
            .join(" && ");
        writeln!(out, "{pad_if}if ({hit_cond}) {{").ok();
        writeln!(
            out,
            "{pad_body}{instance}.{}[{}]++;",
            cross.storage,
            cross_index_expr(cross)
        )
        .ok();
        writeln!(out, "{pad_if}}}").ok();
        for idx in (0..cross.points.len()).rev() {
            let pad = INDENT.repeat(depth + idx);
            writeln!(out, "{pad}}}").ok();
        }
    }
    Ok(())
}

/// Push one hook-triggered covergroup's sample closure onto the resolved
/// method's `<Type>_<method>_<side>` hook vector — the trigger-specific
/// analogue of `sampler_registration`. The closure takes the method's
/// args (so the body could sample them; the shipped target subset reads
/// DUT ports, identical to the clock sampler) and runs the same
/// `sample_body`. Mirrors v1's `emit_covergroup_hook_sample_registration`.
#[allow(clippy::too_many_arguments)]
pub(super) fn hook_sampler_registration(
    out: &mut String,
    prog: &TbProgram,
    schema: &CovgroupSchema,
    vector: String,
    function: FunctionId,
    n_params: usize,
    instance: &str,
    lanes: &HashMap<String, u32>,
    ports: &HashMap<String, u32>,
    dut_access: Option<&DutAccessPlan>,
) -> Result<(), EmitError> {
    // Param decls for the closure signature: `<cty> <name>` per method
    // param, matching the hook-vector element type. Names come from the
    // method's lowered locals (param slots are the leading locals).
    let func = prog.function(function);
    let arg_decls: Vec<String> = (0..n_params)
        .map(|i| {
            let cty = param_cty(prog, &func.locals[i].ty);
            format!("{cty} {}", func.locals[i].name)
        })
        .collect();
    writeln!(
        out,
        "{INDENT}{vector}.push_back([&]({}) {{",
        arg_decls.join(", ")
    )
    .ok();
    let mut hook_types = HashMap::new();
    for param in func.params.iter().take(n_params) {
        hook_types.insert(param.name.clone(), param.ty.clone());
        if let IrType::Record(record) = &param.ty {
            for field in &prog.records[record.index()].fields {
                hook_types.insert(
                    hook_field_key(&param.name, &field.name, field.vec_len.is_some()),
                    field.ty.clone(),
                );
            }
        }
    }
    sample_body(
        out,
        schema,
        instance,
        &CoverWidths {
            prog,
            lanes,
            ports,
            dut_access,
            hook_types: &hook_types,
        },
        2,
    )?;
    writeln!(out, "{INDENT}}});").ok();
    Ok(())
}

/// One param's C-type, mirroring `emit_method`'s mapping (record by
/// value, record-seq as `std::vector`, scalars via `local_scalar_cty`).
fn param_cty(prog: &TbProgram, ty: &IrType) -> String {
    match ty {
        IrType::Record(r) => prog.records[r.index()].name.clone(),
        IrType::RecordSeq(r) => format!("std::vector<{}>", prog.records[r.index()].name),
        IrType::Seq(scalar) => format!("std::vector<{}>", super::field_scalar_cty(scalar)),
        IrType::FixedVec { .. } => super::aggregate_value_cty(ty, &prog.records),
        IrType::Component(c) => prog.components[c.index()].name.clone(),
        other => super::local_scalar_cty(other),
    }
}
