# Uint64UniqueStim warm solver phases

Profiled the original `uint64_unique_randomize_test` fixture on HARC
`main` at `2b00811cb958`. The HARC source, DUT and reference helper
are unmodified. Phase timers are inserted only into a generated
simulator and detailed probes apply at the `Uint64UniqueStim` site.
The first draw that constructs the site's Z3 context is excluded.

Timing used 45 paired process runs with alternating uninstrumented and
instrumented order, 15 pairs each for seeds 7, 19 and 73. The host
used macOS arm64, Z3 4.15.4 and Verilator 5.048. Timed runs omitted
trace and coverage I/O. The uninstrumented process took a median
77.26 ms, and the instrumented simulation function took 65.10 ms.
Median paired process overhead was 2.82%, with individual changes
between -32.43% and +30.95%.

The 33 warm callbacks at this site took 31.01 ms per run. The
preference helper took 8.77 ms, with 66 accepted and zero rejected
trials. Time outside the helper was 22.42 ms.

| Phase | Executions per run | Median time |
| --- | ---: | ---: |
| Push uniqueness-history scope | 33 | 1.350 ms |
| Read history, construct exclusions, and assert them | 561 exclusions in 33 draws | 2.862 ms |
| **Uniqueness-history setup, combined** | 33 draws | **4.379 ms** |
| First final check | 33 | 1.862 ms |
| Second final check when no retry was needed | 33 | 0.186 ms |
| Preference or history recovery checks | 0 | 0 ms |
| **Final and recovery checks, combined** | 66 | **2.049 ms** |
| Retrieve Z3 model | 33 | 3.052 ms |
| Evaluate and simplify the field expressions | 66 | 0.286 ms |
| Convert evaluated bit vectors to native scalars | 66 | 0.249 ms |
| **Model extraction, combined** | 33 draws | **3.595 ms** |
| Pop call-local solver scopes | 33 | 0.862 ms |
| **Unattributed callback time outside preference helper** | 33 draws | **11.374 ms** |

Groups and residuals are calculated per run before taking medians,
so medians of individual phases do not necessarily sum to the
combined medians. The scopes and assertions measure API boundaries.
Deferred Z3 work may be charged to later operations. The residual
includes callback work outside the timed regions and has not been
attributed to individual operations.

All original assertions passed. For each seed the baseline,
instrumented, and repeated baseline runs matched byte for byte for
the complete semantic trace and coverage JSONL. Each run had 79
randomize events and 85 coverage records. The new baseline files also
matched the earlier real-conflict profile.

## Reproduce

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


The [preliminary samples](first-pass-results.json) and [summary](first-pass-summary.json)
are from the earlier run that omitted the scope-cleanup timer. The archived
runner reproduces the final inventory of probes.
