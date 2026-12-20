//! Shared C++ preference setup for the TBIR and retiring native renderers.

use super::render_support::c_ident;
use std::fmt::Write;

pub(crate) struct PreferenceField<'a> {
    pub name: &'a str,
    pub signed: bool,
    pub width: u32,
}

pub(crate) fn solver_bv_value_call(
    value: &str,
    signed: bool,
    value_width: u32,
    solver_width: u32,
) -> String {
    if signed {
        format!("harc_z3_bv_signed_value(_ctx, {value}, {value_width}, {solver_width})")
    } else {
        format!("harc_z3_bv_value(_ctx, {value}, {solver_width})")
    }
}

/// Emit the preference frame and incremental feasibility calls. The caller
/// supplies fields in sampling order after filtering pinned/non-random fields,
/// and owns the final check and uniqueness-recovery scopes.
pub(crate) fn emit_preference_setup<'a>(
    out: &mut String,
    depth: usize,
    fields: impl IntoIterator<Item = PreferenceField<'a>>,
    cache_tag: &str,
    solver_width: u32,
    explicit_order: bool,
    coverage_state: Option<&str>,
) {
    let pad = "    ".repeat(depth);
    writeln!(
        out,
        "{pad}_s.push();   // seeded candidate preferences (free fields only)"
    )
    .unwrap();
    writeln!(out, "{pad}z3::expr_vector _harc_preferences(_ctx);").unwrap();
    for field in fields {
        let name = c_ident(field.name);
        let value = solver_bv_value_call(
            &format!("_pref_{cache_tag}_{name}"),
            field.signed,
            field.width,
            solver_width,
        );
        writeln!(
            out,
            "{pad}_harc_preferences.push_back(_z_{name} == {value});"
        )
        .unwrap();
    }
    // Explicit solve-order hints override default round-robin scheduling.
    let rotation = if explicit_order {
        "0"
    } else {
        "_harc_rt_iteration"
    };
    writeln!(out, "{pad}bool _harc_preferences_rejected = harc_z3_incremental_preferences(_s, _harc_preferences, {rotation});").unwrap();
    if let Some(state) = coverage_state {
        writeln!(out, "{pad}if (_harc_preferences_rejected) harc_rt::random::harc_auto_cov_defer_selected(_auto_cov_plan_{cache_tag}, {state}, _auto_cov_selection_{cache_tag});").unwrap();
    }
}
