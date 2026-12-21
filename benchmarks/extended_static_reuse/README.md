# Extended static-constraint reuse

Follow-up to #946 and #973. Baseline `fd42a0dfe31d2f23a1fa351dfa8ec8875c265f24`
retains solvers but rebuilds assertions for lists, non-random fields and guarded
fields. This change retains their invariant domains and capture-free constraints.
Current non-random values remain call-local pins. Guarded formulas are cached as
Z3 expressions and applied inside each call only after discriminator selection;
they never enter the permanent base.

## Reproduce

Build baseline and changed binaries in separate target directories. Build the
optional compatibility-renderer driver against each matching library:

```sh
CARGO_TARGET_DIR=/tmp/changed-target cargo build --offline --lib --bin harc
rustc --edition=2021 benchmarks/extended_static_reuse/emit_native.rs \
  --extern harc=/tmp/changed-target/debug/libharc.rlib \
  -L dependency=/tmp/changed-target/debug/deps -o /tmp/changed-emitter
python3 benchmarks/extended_static_reuse/run.py \
  --harc /tmp/changed-target/debug/harc --native-emitter /tmp/changed-emitter \
  --runtime runtime --outdir /tmp/extended-after --label changed
```

Repeat against the baseline checkout, passing its binary, emitter and runtime
header directory to the harness in the changed checkout. Omit `--native-emitter`
and `--runtime` to run only the three public-frontend cases. `--measure-only`
reuses previously built binaries in the selected output directory; use it only
when those binaries match the compiler, sources and runtime being measured.

After building and checking both versions, collect the reported paired samples:

```sh
python3 benchmarks/extended_static_reuse/compare.py \
  --before /tmp/extended-before --after /tmp/extended-after
```

This writes `paired-result.json` in each directory without replacing the initial
build/run results. Baseline and changed samples alternate order within each case
to reduce host drift. The committed `before.json` and `after.json` contain these
paired results. Earlier unpaired measurements varied substantially with host load.

Each sample times ten fresh simulation processes, each making 500 draws with
seed 7. Five samples are collected per case; compilation is excluded. Process
startup, assertions and final logging are included. All 50 processes per case
must pass and produce identical checksums within one version. JSON files retain
all sample times, compiler versions, host and Z3 versions. The changed compiler
was built before committing the seed correction `bb2535d8`, so its version
includes `+dirty`. These samples predate the subsequent merge of main's scheduler
and coverage-range changes.

- `lists`: bounded list domains and a capture-free foreach constraint, with
  changing call-local length constraints.
- `pinned`: scalar domains and constraints, with a changing non-random bound.
- `guarded`: public-frontend guarded expressions with a changing discriminator.
- `guarded_fields`: direct compatibility-renderer `when` fields and branch ranges.
  TB-IR currently rejects subtype declarations; this benchmark and its regression
  test exercise the existing renderer without widening frontend support.

On macOS arm64 with Z3 4.15.4, paired medians were:

| Workload | Before ms/draw | After ms/draw | Speedup |
| --- | ---: | ---: | ---: |
| lists | 0.451463 | 0.169156 | 2.67x |
| pinned | 0.473380 | 0.179399 | 2.64x |
| guarded | 0.351650 | 0.240244 | 1.46x |
| guarded_fields | 0.257728 | 0.157697 | 1.63x |

These are local microbenchmarks, not cross-platform performance guarantees.
Guard caching still requires per-call assertion after discriminator selection;
its benefit is distinct from asserting unguarded formulas once. More retained
Z3 expressions increase per-site memory until the run ends.

## Correctness and stream stability

Captures, preferences, soft constraints, non-random pins and unique-history
exclusions remain scoped to each call. Captured foreach clauses remain dynamic.
A failed initializer resets both solver and guarded-expression cache. Nested
calls use private state; the existing lock serializes access to a site's cache.

Fallback sites retain their semantic seed IDs even when typed lowering rejects
their shape. Direct identity comparisons complement replay checks, since different
seeds can coincidentally produce identical models.

Regression tests cover changing scalar and list pins, captured foreach values,
all four generated solver layouts, actual guarded fields, staged SAT/UNSAT,
cache reset and nested calls, renderer parity, and exact replay under unrelated
source edits. The seed-stability suite now includes lists, non-random fields and
guarded expressions. Replay is guaranteed within a version, not across compiler
or Z3 versions: changed solver history can select different legal models.
