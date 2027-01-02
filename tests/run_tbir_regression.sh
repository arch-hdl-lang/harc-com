#!/bin/bash
# TB-IR semantic regression harness.
#
# For every fixture row in tests/tbir_regression_fixtures.txt, run the HARC
# testbench through the TB-IR C++ emitter against the vendored SV DUT and
# assert the row's expected verdict. This preserves the broad positive and
# deliberate-failure coverage that used to live in the V1 parity harness
# without keeping the retiring emitter executable in the test suite.
#
# Verdicts (registry `expect` column, schema v3):
#   pass — each sim must print "ALL TESTS PASSED".
#   fail — each sim must exit nonzero AND not print "ALL TESTS PASSED"
#          (deliberate-failure fixtures, e.g. the log(fatal, ...) path).
# In both cases the simulator must reach a real HARC verdict rather than fail
# in compilation or infrastructure setup.
#
# Run from harc-com repo root:
#     ./tests/run_tbir_regression.sh
#     SEED=7 ./tests/run_tbir_regression.sh      # override the sim seed
#
# Set HARC=/path/to/harc to override the binary location (default: build
# from `cargo build --release --bin harc`).
#
# Optional ARCH-native-DUT sweep: when ARCH_BIN points at an `arch`
# binary AND the row's arch_dut column names a tests/dut/<file>.arch
# source (rows with `-` self-skip), the same TB-IR fixture also runs
# through `harc sim --dut` (ARCH native sim backend).
# Skipped silently when ARCH_BIN is unset — CI has no arch checkout.
#
# Split-layout sweep: CPP_SPLIT_LAYOUT=common (or self-contained) builds every
# row with `--cpp-split tests --cpp-split-layout <layout>`. harc cannot generate
# code for some programs under the common layout, so
# tests/tbir_common_layout_unsupported.txt names each such row and the error
# that harc must report for it. The list is exact: an unlisted row must reach
# its verdict, and a listed row must stop with the recorded error. A listed row
# that starts to work fails until it is removed.
# The ARCH-native sweep does not run in this mode.
set -uo pipefail

source "$(dirname "${BASH_SOURCE[0]}")/fixture_sharding.sh"
fixture_shard_init || exit 1

HARC="${HARC:-./target/release/harc}"
DUT_DIR="tests/dut"
FIX_DIR="tests/fixtures"
REGISTRY="tests/tbir_regression_fixtures.txt"
SEED="${SEED:-1}"
CPP_SPLIT_LAYOUT="${CPP_SPLIT_LAYOUT:-}"
SPLIT_ARGS=()
UNSUPPORTED=""
case "$CPP_SPLIT_LAYOUT" in
    "") ;;
    common | self-contained)
        SPLIT_ARGS=("--cpp-split" "tests" "--cpp-split-layout" "$CPP_SPLIT_LAYOUT")
        ;;
    *)
        echo "error: CPP_SPLIT_LAYOUT must be common or self-contained, got '$CPP_SPLIT_LAYOUT'" >&2
        exit 1
        ;;
esac
[ "$CPP_SPLIT_LAYOUT" = "common" ] && UNSUPPORTED="tests/tbir_common_layout_unsupported.txt"
OUT="${TBIR_REGRESSION_OUT:-harc_tbir_regression_build${CPP_SPLIT_LAYOUT:+_$CPP_SPLIT_LAYOUT}}"
# MT=1 appends `--mt` so the row exercises TB-IR's multi-thread actor model.
MT_ARGS=()
[ "${MT:-0}" = "1" ] && MT_ARGS=("--mt")
# Parallelism: each row is up to 2 verilator+clang compiles (SV and optional
# ARCH-DUT), dominated by compilation, not simulation. Fan out across
# cores; override with JOBS=N, default to the online CPU count. Each row
# already writes to its own $OUT/<test> subtree, so workers never collide.
JOBS="${JOBS:-$(getconf _NPROCESSORS_ONLN 2>/dev/null || echo 4)}"

if [ ! -x "$HARC" ]; then
    echo "Building harc..."
    cargo build --release --bin harc
fi

# Absolute HARC so re-exec'd workers resolve the same binary.
case "$HARC" in
    /*) ;;
    *) HARC="$PWD/$HARC" ;;
esac

if [ ! -f "$REGISTRY" ]; then
    echo "error: registry $REGISTRY not found (run from the repo root)" >&2
    exit 1
fi

# NOTE: the shared $OUT tree is wiped only in the MAIN path below, never
# in a worker — a worker that re-cleaned $OUT would delete its siblings'
# build dirs. See the `__worker` dispatch.

if [ -n "$UNSUPPORTED" ] && [ ! -f "$UNSUPPORTED" ]; then
    echo "error: unsupported-row list $UNSUPPORTED not found" >&2
    exit 1
fi

PASS=0
FAIL=0
FAILED_NAMES=()

# row_label <registry row>: the fixture stem, plus ` [<struct>]` for a row that
# selects one test struct. Entries in the unsupported-row list use this label.
row_label() {
    local cols
    IFS='|' read -r -a cols <<<"$1"
    local test test_struct
    test="$(echo "${cols[0]:-}" | xargs)"
    test_struct="$(echo "${cols[7]:-}" | xargs)"
    [ "$test_struct" = "-" ] && test_struct=""
    echo "$test${test_struct:+ [$test_struct]}"
}

# unsupported_entries: the active lines of the list, as `label|diagnostic`.
unsupported_entries() {
    [ -n "$UNSUPPORTED" ] || return 0
    awk -F'|' '
        /^[[:space:]]*(#|$)/ { next }
        {
            for (i = 1; i <= 2; i++) gsub(/^[[:space:]]+|[[:space:]]+$/, "", $i)
            print $1 "|" $2
        }' "$UNSUPPORTED"
}

# unsupported_diagnostic <label>: the diagnostic the row must be refused with,
# or nothing when the row must run.
unsupported_diagnostic() {
    unsupported_entries | LABEL="$1" awk -F'|' '$1 == ENVIRON["LABEL"] { print $2 }'
}

# has_diagnostic <output> <text>: whether harc's own error, which opens with a
# `×`, starts with <text>. Errors wrap at the terminal width behind a `│` gutter,
# sometimes inside a hyphenated word, so compare without spacing.
has_diagnostic() {
    local out text
    out="$(printf '%s' "$1" | sed 's/│//g' | tr -d '[:space:]')"
    text="$(printf '%s' "$2" | tr -d '[:space:]')"
    [[ "$out" == *"×$text"* ]]
}

# run_sim <verdict_tag> <outdir> <dut|sv> <top> <files...>
# Runs one `harc sim` invocation, requiring the verdict named by the
# ROW_EXPECT global (`pass` or `fail`, set by run_one from the registry
# row). Reads the HARC_FILES and ROW_EXTRA_ARGS global arrays (the
# .harc inputs and the row's --ref-src/--test plumbing, set by
# run_one). The SV and optional ARCH-native runs get separate outdirs so
# generated objects and traces cannot collide.
run_sim() {
    local tag="$1" dir="$2" backend="$3" top="$4"
    shift 4
    local backend_args=()
    local f
    for f in "$@"; do backend_args+=("--$backend" "$f"); done
    if [ "$backend" = "dut" ]; then
        backend_args+=("--arch-bin" "$ARCH_BIN")
    fi

    mkdir -p "$dir"
    local out rc
    # `${ROW_EXTRA_ARGS[@]+...}` tolerates an empty array under `set -u`
    # (most rows carry no --ref-src/--test extras).
    out="$("$HARC" sim "${backend_args[@]}" "${HARC_FILES[@]}" --top "$top" \
        ${ROW_EXTRA_ARGS[@]+"${ROW_EXTRA_ARGS[@]}"} \
        ${MT_ARGS[@]+"${MT_ARGS[@]}"} \
        ${SPLIT_ARGS[@]+"${SPLIT_ARGS[@]}"} \
        --codegen tbir --seed "$SEED" --outdir "$dir" \
        --record-trace "$dir/t.jsonl" 2>&1)"
    rc=$?

    if [ -n "$ROW_UNSUPPORTED" ]; then
        if [[ "$out" == *"ALL TESTS PASSED"* || "$out" == *"TESTS FAILED"* ]]; then
            echo "  FAIL  $tag (now runs under the $CPP_SPLIT_LAYOUT layout; remove it from $UNSUPPORTED)"
            return 1
        fi
        # harc also reports a failed build or simulation as its own error. Those
        # are never a refusal, whatever the entry says.
        if [ -e "$dir/obj_dir" ]; then
            echo "  FAIL  $tag (listed in $UNSUPPORTED, but harc generated code and built it)"
            echo "$out" | tail -20 | sed 's/^/      /'
            return 1
        fi
        if [ "$rc" -eq 0 ] || ! has_diagnostic "$out" "$ROW_UNSUPPORTED"; then
            echo "  FAIL  $tag (did not stop with the error in $UNSUPPORTED: $ROW_UNSUPPORTED)"
            echo "$out" | tail -20 | sed 's/^/      /'
            return 1
        fi
        return 0
    fi

    if [ "$ROW_EXPECT" = "fail" ]; then
        # Expect-fail row: the sim must exit nonzero and must NOT claim
        # success. Requiring the "N TESTS FAILED" verdict line separates
        # a deliberate test failure from infrastructure breakage (compile
        # error or Verilator failure).
        if [ "$rc" -eq 0 ] || [[ "$out" == *"ALL TESTS PASSED"* ]]; then
            echo "  FAIL  $tag (TB-IR simulation passed, but registry expects fail)"
            echo "$out" | tail -20 | sed 's/^/      /'
            return 1
        fi
        if [[ "$out" != *"TESTS FAILED"* ]]; then
            echo "  FAIL  $tag (TB-IR simulation broke before reaching a test verdict)"
            echo "$out" | tail -20 | sed 's/^/      /'
            return 1
        fi
        return 0
    fi

    if [ "$rc" -ne 0 ] || [[ "$out" != *"ALL TESTS PASSED"* ]]; then
        echo "  FAIL  $tag (TB-IR simulation did not pass)"
        echo "$out" | tail -20 | sed 's/^/      /'
        return 1
    fi
    return 0
}

run_one() {
    local row="$1"
    # Schema v3: the last three columns are optional (empty when a v2
    # row omits them; `-` = none).
    local test top sv arch_dut expect extra_harc ref_src test_struct
    IFS='|' read -r test top sv arch_dut expect extra_harc ref_src test_struct <<<"$row"
    test="$(echo "$test" | xargs)"
    top="$(echo "$top" | xargs)"
    sv="$(echo "$sv" | xargs)"
    arch_dut="$(echo "$arch_dut" | xargs)"
    expect="$(echo "$expect" | xargs)"
    extra_harc="$(echo "$extra_harc" | xargs)"
    ref_src="$(echo "$ref_src" | xargs)"
    test_struct="$(echo "$test_struct" | xargs)"
    [ "$extra_harc" = "-" ] && extra_harc=""
    [ "$ref_src" = "-" ] && ref_src=""
    [ "$test_struct" = "-" ] && test_struct=""
    [ -z "$test" ] && return 0
    if [ -z "$top" ] || [ -z "$sv" ] || [ -z "$arch_dut" ] \
        || { [ "$expect" != "pass" ] && [ "$expect" != "fail" ]; }; then
        echo "  FAIL  $test (malformed registry row: '$row')"
        echo "__STATUS__ FAIL $test"
        return 0
    fi

    HARC_FILES=("$FIX_DIR/$test.harc")
    local f
    for f in $extra_harc; do HARC_FILES+=("$FIX_DIR/$f"); done
    ROW_EXTRA_ARGS=()
    for f in $ref_src; do ROW_EXTRA_ARGS+=("--ref-src" "$DUT_DIR/$f"); done
    [ -n "$test_struct" ] && ROW_EXTRA_ARGS+=("--test" "$test_struct")
    ROW_EXPECT="$expect"

    local sv_files=()
    for f in $sv; do sv_files+=("$DUT_DIR/$f"); done

    # A fixture file with multiple test structs registers one row per
    # struct — suffix the label/outdir so the runs don't collide.
    local label
    label="$(row_label "$row")"
    ROW_UNSUPPORTED="$(unsupported_diagnostic "$label")"
    local run_dir="$OUT/$test${test_struct:+__$test_struct}/sv"
    if ! run_sim "$label" "$run_dir" sv "$top" "${sv_files[@]}"; then
        echo "__STATUS__ FAIL $label"
        return 0
    fi
    if [ -n "$ROW_UNSUPPORTED" ]; then
        echo "  REFUSED  $label ($ROW_UNSUPPORTED)"
        echo "__STATUS__ REFUSED $label"
        return 0
    fi
    echo "  PASS  $label (TB-IR, expect=$expect)"
    echo "__STATUS__ PASS $label"

    # Optional ARCH-native-DUT sweep. Only when ARCH_BIN is set AND the
    # row names an arch_dut source; skip silently otherwise.
    if [ -z "$CPP_SPLIT_LAYOUT" ] && [ -n "${ARCH_BIN:-}" ] && [ -x "${ARCH_BIN:-}" ] \
        && [ "$arch_dut" != "-" ]; then
        if [ ! -f "$DUT_DIR/$arch_dut" ]; then
            echo "  FAIL  $label [arch-dut] (registry arch_dut '$arch_dut' not found in $DUT_DIR)"
            echo "__STATUS__ FAIL $label [arch-dut]"
            return 0
        fi
        if ! run_sim "$label [arch-dut]" "$OUT/$test${test_struct:+__$test_struct}/arch-dut" dut "$top" "$DUT_DIR/$arch_dut"; then
            echo "__STATUS__ FAIL $label [arch-dut]"
            return 0
        fi
        echo "  PASS  $label [arch-dut] (TB-IR, expect=$expect)"
        echo "__STATUS__ PASS $label [arch-dut]"
    fi
}

# Hidden re-exec entry point: `run_tbir_regression.sh __worker <row>`.
# Lets the parent fan out one process per registry row via xargs -P.
if [ "${1:-}" = "__worker" ]; then
    run_one "$2"
    exit 0
fi

# Main path only: wipe the shared build tree once, before fan-out.
rm -rf "$OUT"
mkdir -p "$OUT"

echo "Running ${PWD}/$REGISTRY TB-IR regression fixtures (seed $SEED, JOBS=$JOBS, shard=$SHARD_INDEX/$SHARD_COUNT${CPP_SPLIT_LAYOUT:+, layout=$CPP_SPLIT_LAYOUT})..."

# Materialize cleaned rows to numbered files so workers can be addressed
# by index without quoting the pipe-delimited row through xargs.
RESDIR="$(mktemp -d "${TMPDIR:-/tmp}/harc_tbir_regression.XXXXXX")"
trap 'rm -rf "$RESDIR"' EXIT
n=0
row_index=0
: >"$RESDIR/labels"
while IFS= read -r row; do
    row="${row%%#*}"
    [ -z "$(echo "$row" | xargs)" ] && continue
    [ -n "$UNSUPPORTED" ] && row_label "$row" >>"$RESDIR/labels"
    selected=0
    fixture_shard_contains "$row_index" && selected=1
    row_index=$((row_index + 1))
    [ "$selected" -eq 1 ] || continue
    printf '%s\n' "$row" >"$RESDIR/$n.row"
    n=$((n + 1))
done < "$REGISTRY"

# Fail closed rather than scheduling row -1 or reporting an empty shard green.
if [ "$n" -eq 0 ]; then
    echo "error: shard $SHARD_INDEX/$SHARD_COUNT has no active fixtures" >&2
    exit 1
fi

# Every shard checks the whole list, so a stale entry cannot hide in a shard
# that does not own it.
bad_entries=0
while IFS='|' read -r label diagnostic; do
    if [ -z "$diagnostic" ]; then
        echo "error: $UNSUPPORTED entry '$label' has no diagnostic" >&2
        bad_entries=1
    fi
    if ! grep -Fxq -- "$label" "$RESDIR/labels"; then
        echo "error: $UNSUPPORTED entry '$label' matches no row in $REGISTRY" >&2
        bad_entries=1
    fi
done < <(unsupported_entries)
duplicates="$(unsupported_entries | cut -d'|' -f1 | sort | uniq -d)"
if [ -n "$duplicates" ]; then
    echo "error: $UNSUPPORTED lists a row more than once: $duplicates" >&2
    bad_entries=1
fi
[ "$bad_entries" -eq 0 ] || exit 1

# Fan out one worker per row, JOBS at a time. Each worker's stdout is
# captured to <idx>.log so aggregated output is ordered, not interleaved.
export HARC DUT_DIR FIX_DIR REGISTRY SEED OUT ARCH_BIN MT CPP_SPLIT_LAYOUT
read -r -d '' WORKER_CMD <<'EOF' || true
idx="$1"; resdir="$2"; self="$3"
bash "$self" __worker "$(cat "$resdir/$idx.row")" \
    >"$resdir/$idx.log" 2>&1
EOF
seq 0 $((n - 1)) | xargs -P "$JOBS" -I {} bash -c "$WORKER_CMD" _ {} "$RESDIR" "$0"

PASS=0
FAIL=0
REFUSED=0
FAILED_NAMES=()
for ((i = 0; i < n; i++)); do
    [ -f "$RESDIR/$i.log" ] && grep -v '^__STATUS__ ' "$RESDIR/$i.log"
    # A row can emit multiple status lines (--sv pair + [arch-dut] pair).
    local_seen=0
    while IFS= read -r status; do
        local_seen=1
        case "$status" in
            "__STATUS__ PASS "*) PASS=$((PASS + 1)) ;;
            "__STATUS__ REFUSED "*) REFUSED=$((REFUSED + 1)) ;;
            "__STATUS__ FAIL "*) FAIL=$((FAIL + 1)); FAILED_NAMES+=("${status#__STATUS__ FAIL }") ;;
        esac
    done < <(grep '^__STATUS__ ' "$RESDIR/$i.log" 2>/dev/null)
    if [ "$local_seen" -eq 0 ]; then
        name="$(head -1 "$RESDIR/$i.row" 2>/dev/null | cut -d'|' -f1 | xargs)"
        echo "  FAIL  ${name:-<row $i>} (worker produced no verdict)"
        FAIL=$((FAIL + 1)); FAILED_NAMES+=("${name:-<row $i>}")
    fi
done

echo
if [ -n "$UNSUPPORTED" ]; then
    echo "Result: $PASS passed, $FAIL failed, $REFUSED refused as listed"
else
    echo "Result: $PASS passed, $FAIL failed"
fi
if [ $FAIL -gt 0 ]; then
    echo "Failed: ${FAILED_NAMES[*]}"
    exit 1
fi
if [ $((PASS + REFUSED)) -eq 0 ]; then
    echo "error: no fixtures ran — registry $REGISTRY has no active rows" >&2
    exit 1
fi
