# Skipping inactive nested `when` stages

The harness compares a compiler built from the merge base (`1bdf570d`) with
one built with this change. Use two Cargo target directories to keep their
binaries separate. Requires macOS, Verilator, Clang, pkg-config, and Z3.

```sh
git worktree add --detach /tmp/harc-when-before 1bdf570d
CARGO_TARGET_DIR=/tmp/harc-when-base cargo build --manifest-path /tmp/harc-when-before/Cargo.toml --bin harc
CARGO_TARGET_DIR=/tmp/harc-when-new cargo build --bin harc
python3 benchmarks/nested_when_skip/run.py --repo . \
  --before /tmp/harc-when-base/debug/harc --after /tmp/harc-when-new/debug/harc \
  --out /tmp/harc-when-results
```

Each transaction has the same fields and active constraints. Only the nesting
depth and the pinned outer mode vary. The mixed three-stage case alternates
the outer mode at the same randomize site. The simulator checks the chosen
payload on active draws and the default payload on inactive draws.

Seven timing blocks pair before and after runs of 3,500 draws per case. Case
order is shuffled using a fixed seed. Before/after order alternates between
blocks, with the same draw seed in each pair. Timings exclude compilation and
per-draw logging and include simulator startup, assertions, and shutdown.

A separate generated simulator counts calls to Z3's solver check APIs.
Replay compares all draws from the optimized executable, a fresh process,
a rebuild after an unrelated edit at the same source path, and the
instrumented optimized executable. The baseline trace is recorded for
comparison too. Seeds are 7, 19, and 73.

Measured medians on macOS arm64 with Z3 4.15.4 and Verilator 5.048.

| Workload | Before (μs/draw) | After (μs/draw) | Z3 checks/draw |
| --- | ---: | ---: | ---: |
| 1 stages, active | 180.3 | 181.4 | 4 → 4 |
| 1 stages, inactive | 155.0 | 154.2 | 4 → 4 |
| 2 stages, active | 231.3 | 235.3 | 5 → 5 |
| 2 stages, inactive | 198.2 | 159.7 | 5 → 4 |
| 3 stages, active | 283.0 | 288.6 | 6 → 6 |
| 3 stages, inactive | 239.6 | 163.7 | 6 → 4 |
| 3 stages, mixed | 268.5 | 231.7 | 6 → 5 |

All 21 optimized case/seed traces replayed exactly under unrelated source edits.
12 of 21 also matched the baseline compiler trace in these workloads.
The optimized compiler was built from the implementation before committing,
so its version reports the base SHA with a `+dirty` suffix.
