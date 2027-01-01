# Production range-only preference benchmark

The baseline compiler is from ae674511. The candidate uses the production
changes in 2de4c5c5. Both emitted and compiled the same ten registered HARC
fixtures and the same 1,500-draw conflict workload as the prototype benchmark.
Only the range-boundary fixture's generated C++ differed.

Fifteen paired sweeps rotated seeds 7, 19, and 73 and alternated the order
of baseline and candidate for each fixture. The timing excluded compilation,
trace output, and coverage reports. Each measurement starts a new process.
The reported paired reduction is the median of each pair's relative change.

| Workload | Baseline median | Candidate median | Median paired reduction |
| --- | ---: | ---: | ---: |
| Range-boundary fixture | 153.49 ms | 108.05 ms | 29.91% |
| Ten-fixture suite | 413.20 ms | 353.90 ms | 10.77% |
| Conflict-heavy control | 3,171.56 ms | 3,099.76 ms | 2.72% |

The range fixture and suite were faster in 14 of 15 pairs. The conflict
control used identical generated code and was faster in 9 of 15 pairs,
measuring run-to-run timing variation.

All 33 workload-and-seed cases matched byte for byte across baseline,
candidate, and candidate repeats. The range-boundary coverage reports
matched byte for byte for all three seeds. All fixture assertions passed.

The [raw timing and replay results](results.json) retain the compiler's
version string from the measurement build, which was made before the
candidate commit was recorded. The candidate source is available at
`2de4c5c567a6298392b96bd24bb07614259515dc`.

From this directory, choose a fresh temporary directory for the two
builds and the benchmark output:

```sh
scratch=$(mktemp -d)
git worktree add --detach "$scratch/baseline" ae674511ee1c41088b3cca90f37e54fe9c1151c8
git worktree add --detach "$scratch/candidate" 2de4c5c567a6298392b96bd24bb07614259515dc
CARGO_TARGET_DIR="$scratch/baseline-build" cargo build --manifest-path "$scratch/baseline/Cargo.toml" --bin harc
CARGO_TARGET_DIR="$scratch/candidate-build" cargo build --manifest-path "$scratch/candidate/Cargo.toml" --bin harc
python3 run.py --repo "$scratch/baseline" \
  --baseline-harc "$scratch/baseline-build/debug/harc" \
  --harc "$scratch/candidate-build/debug/harc" --out "$scratch/results"
```
