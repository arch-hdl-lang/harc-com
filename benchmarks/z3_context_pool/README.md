# Z3 context pooling experiment

The experiment borrows a context from a bounded process-local pool and
returns it when a site cache is destroyed. The site destroys its guard
expressions and solver before returning the context. Simultaneously live
sites borrow distinct contexts, and reentrant solves still use a fresh
context. The pool retains up to eight idle contexts. That caps the number
of idle contexts, with no guarantee on how much memory each retains.

The pool is injected only into generated C++ under the benchmark output
directory. Normal HARC builds use the production runtime and its original
replay behavior. This experiment is unsuitable for production because Z3
retains context history after its solver objects are destroyed.

## Method

Both arms run the same ten registered fixtures used in the cold-setup
profile, at fixture commit `bdaa3769`. The harness compiles each fixture
once per instrumentation level and toggles context pooling at runtime.
Each paired timing sample covers eight consecutive fixture invocations in
the same process, including the first invocation. Seven blocks alternate
which arm runs first and cycle seeds 7, 19, and 73. Timing excludes
compilation, tracing, and instrumentation. A separate pass counts actual
context allocations and measures their construction.

The original HARC sources and DUTs are used. The harness copies the
`uint64_unique_randomize_test` C++ reference helper and clears its two sets
before each fixture invocation in both arms. Those sets were originally
process-wide, so leaving them intact would reject valid repeats across
invocations even with fresh contexts.

Replay compares emitted randomized fields across corresponding fresh and
pooled runs using the seed sequence 7, 7, 7, 19, 7, 73, 7. It also compares
repeated uses of seed 7 against the first run within each arm. An executed
C++ regression checks that a recycled context has a fresh solver, an empty
guard cache, and no open scopes, with distinct contexts for simultaneously
live sites and nested leases.

## Reproduce

Requires macOS, Verilator, clang++, pkg-config, and Z3.

```sh
git worktree add --detach /tmp/harc-pool-fixtures bdaa3769
CARGO_TARGET_DIR=/tmp/harc-pool-build cargo build --manifest-path /tmp/harc-pool-fixtures/Cargo.toml --bin harc
python3 benchmarks/z3_context_pool/run.py --repo /tmp/harc-pool-fixtures \
  --harc /tmp/harc-pool-build/debug/harc --out /tmp/harc-pool-results
```

## Results

macOS arm64 with Z3 4.15.4 and Verilator 5.048. All ten fixtures passed their
functional assertions in both modes. The isolation probe passed.

| Measure | Fresh | Pooled |
| --- | ---: | ---: |
| Context allocations per eight-run suite sweep | 160 | 20 |
| Time constructing contexts in the instrumented sweep | 89.8 ms | 24.9 ms |
| Median end-to-end sweep time (uninstrumented) | 1,024.2 ms | 978.1 ms |
| Seed 7 repetitions matching the first run | 40/40 | 27/40 |

The median paired wall-clock reduction was 5.3%. Because pooled traces
diverge, elapsed time includes changes to the draws and solver search in
addition to setup savings. Allocation counts and construction time measure
the setup improvement more directly.

Pooled traces matched fresh traces in 49 of 70 fixture/run pairs. Four
fixtures diverged after reuse. In `keep_constraints_test`, the second seed-7
run changed draw 10 from `len=2` to `len=1` with the same address. All
fresh-context seed-7 repeats matched the first fresh run.

The result supports leaving the production context lifetime unchanged.
Reusing the context itself saves allocation work but does not satisfy
schedule-independent seed replay. See [results.json](results.json) for
the raw timings, allocation counters, and per-run replay results.
