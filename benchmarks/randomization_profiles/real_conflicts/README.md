# Warm preference solving in a real HARC regression

Profiled the registered `uint64_unique_randomize_test` regression on
`main` at `2b00811cb958`, after the production range-only fast path.
The original HARC fixture, SystemVerilog DUT, and C++ reference helper
were used unchanged. The benchmark instruments generated C++ only. The
fixture has fixed distribution preferences that can conflict with persistent
uniqueness, and an explicit selective-history recycling case.

The profile separates SAT (accepted), UNSAT (rejected), and UNKNOWN
preference trials. A trial includes push, candidate assertion, check, pop,
and, if accepted, the reassertion that retains the candidate. Timing starts
a separate simulation process for each measurement. The first draw at each
of the four sites is excluded from the warm accounting. The 45 paired
rounds alternate baseline and instrumented order, with 15 pairs each for
seeds 7, 19, and 73. Timing runs do not write traces or coverage. The
unmodified-process wall median was 85.44 ms. The instrumented simulation
function took 73.34 ms, and paired instrumentation overhead was 1.23% of
process wall time. The host was macOS arm64 with Verilator 5.048 and Z3
4.15.4.

## Per-site costs

Times are medians across sweeps in microseconds. Total and component
medians are computed independently. Wall share divides trial times by
the simulation-function time for each instrumented run before taking
the median.

| Site | Result | Trials | Push | Assert | Check | Pop | Retain | Total | Simulation wall share |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| TinyUniqueStim | Accepted | 17 | 11.5 | 158.1 | 747.0 | 56.1 | 148.3 | 1,139.6 | 1.57% |
| TinyUniqueStim | Rejected | 1 | 0.4 | 6.6 | 1.5 | 1.2 | 0 | 9.8 | 0.01% |
| RecycleUniqueStim | Accepted | 3 | 1.3 | 25.0 | 86.8 | 5.3 | 23.4 | 142.0 | 0.20% |
| RecycleUniqueStim | Rejected | 1 | 0.4 | 7.9 | 3.0 | 1.0 | 0 | 12.1 | 0.02% |
| MultiRecycleUniqueStim | Accepted | 15 | 10.0 | 102.2 | 727.1 | 55.8 | 129.5 | 1,035.8 | 1.37% |
| MultiRecycleUniqueStim | Rejected | 25 | 265.4 | 152.3 | 232.9 | 41.9 | 0 | 700.0 | 0.91% |
| Uint64UniqueStim | Accepted | 66 | 1,789.7 | 758.4 | 5,722.5 | 354.5 | 706.4 | 9,355.5 | 12.71% |
| Uint64UniqueStim | Rejected | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 0% |

Across 75 warm draws there were a median 101 accepted and 27 rejected
trials. No warm trial returned UNKNOWN. Accepted operations took 11.80 ms
(16.13% of simulation wall, 14.19% of baseline process wall). Rejected
operations took 0.72 ms (0.94% of simulation wall, 0.82% of baseline
process wall).

The conflict-heavy multi-field site accounts for 25 of 27 rejections,
but removing every measured rejection operation could recover less than
1% of this regression's simulation time. The 64-bit site is the better
target. All 66 warm trials at that site were accepted, and checks alone
took 5.72 ms. The site's full warm solver callback took 34.62 ms, versus
9.39 ms in the preference helper. Before changing the trial algorithm,
split the remaining callback time into uniqueness-history assertion
setup, final and recovery checks, and model extraction. The current
instrumentation does not attribute that remainder to individual calls.

## Replay and reproduction

All assertions passed. For each of the three seeds, the complete semantic
trace and coverage JSONL files match byte for byte across the unmodified
run, instrumented run, and an independent unmodified repeat. Each run has
79 randomize events and 85 coverage records.

Run from this directory with Git, Cargo and the benchmark dependencies installed.

```sh
scratch=$(mktemp -d)
git worktree add --detach "$scratch/fixtures" 2b00811cb95852f4463685c02595a7b5e0df15ce
CARGO_TARGET_DIR="$scratch/build" cargo build --manifest-path "$scratch/fixtures/Cargo.toml" --bin harc
python3 run.py --repo "$scratch/fixtures" --harc "$scratch/build/debug/harc" \
  --out "$scratch/results" --rounds 45
python3 summarize.py "$scratch/results"
```

[Results](results.json) contain the raw timing samples and replay comparisons.
[Summary](summary.json) contains the aggregates. The summarizer reads [archived site labels](sites.json) for the archived data and generated C++ for new runs.
