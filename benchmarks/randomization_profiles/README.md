# HARC randomization profiling archive

These studies follow the constrained-random work in [#946](https://github.com/arch-hdl-lang/harc-com/issues/946).
The runners instrument or build temporary generated simulators. They
use checked-in HARC fixtures and keep benchmark output in a separate
directory. The compiler and runtime on the current branch are unaffected.

| Study | Archived evidence |
| --- | --- |
| [Warm preference trials](warm_preference/) | Original report on ten fixtures and a synthetic conflict workload |
| [Production range-only fast path](production_range_only/) | Baseline and candidate runner, stress workload and raw paired timings |
| [Warm preferences under real uniqueness conflicts](real_conflicts/) | Per-site instrumentation, raw timing and replay results, and summary |
| [Warm solver phases in Uint64UniqueStim](uint64_solver_phases/) | Phase instrumentation, preliminary and final raw data, and summaries |

The earlier cold-context and first-draw reports were unavailable in the
local workspace when this archive was assembled. Earlier benchmark
artifacts already on main remain under
[Z3 context pooling](../z3_context_pool/) and
[range preference prototype](../range_preference_fast_path/). The
[issue discussion](https://github.com/arch-hdl-lang/harc-com/issues/946)
also retains the first-draw findings.

## Reproduction

The three complete studies have commands in their reports. On the
measurement host they used macOS arm64, Python 3, Clang, pkg-config,
Verilator 5.048 and Z3 4.15.4. Use an empty output directory with Python
assertions enabled. Seed replay compares full traces and coverage
between builds made from the same checkout and source paths. When a
checkout moves, its emitted site identifiers and archived trace bytes
can differ even when replay within a new run passes.

The result JSON files retain individual samples and the original tool
versions. Replay digests record the underlying files for each verified
comparison. Reproduction writes new traces and coverage records beside
the timing data.
