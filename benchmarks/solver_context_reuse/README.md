# Solver context reuse benchmark

Historical measurements for #961. The subsequent
[persistent solver benchmark](../persistent_solver_reuse/README.md) measures
solver and static-constraint reuse on top of this baseline.

The benchmark performs 500 constrained draws with a changing per-call bound,
asserts each result, and reports a checksum. `run.py` builds once, then measures
five fresh simulation processes. Compilation is excluded; process startup,
assertions, and final logging are included. Use an output directory outside the
checkout. Run from the repository root:

```
python3 benchmarks/solver_context_reuse/run.py --harc /path/to/baseline/harc --outdir /tmp/context-before --label before
python3 benchmarks/solver_context_reuse/run.py --harc /path/to/changed/harc --outdir /tmp/context-after --label after
```

Baseline: main commit `03bf99bf0fbc818d63db3420d18e9408302b3c24`.
After: this PR's per-run/site context cache, with a fresh solver every call.
The preserved JSON records contain all five samples, environment, seed, compiler
version and checksum. The changed compiler reports `+dirty` because it was
built before the implementation commit.

| Mode | Median seconds / 500 draws | Median ms / draw |
| --- | ---: | ---: |
| Fresh context and solver | 0.446755 | 0.893511 |
| Reused site context, fresh solver | 0.265796 | 0.531592 |

This is a 40.5% time reduction (1.68x throughput) on this macOS arm64 host with
Z3 4.15.4. It is a small local benchmark, not a cross-platform performance claim.
The issue's reported 8–10 ms/call was not reproduced on this machine.

Checksums differ between versions (1967 versus 1790): Z3 context history can
change which valid model is selected. Every sample within each version replays
its checksum. Cross-version stream identity is not promised. Regression tests
also check repeated runs in one process and unrelated-site interleaving.

## Ownership and tradeoffs

Each generated site owns a lazy context cache in its per-run state. No context
is retained globally or shared across unrelated sites/runs. A lease locks the
cache for the entire synchronous solve, allowing sequential worker migration;
reentrant calls use a private context. Expressions and the fresh solver are
destroyed before the lease unlocks. The cache dies with the run state.

Only context construction is reused. Constraints, parameters, uniqueness
exclusions and preference scopes are rebuilt on every call. This deliberately
avoids stale captured values and persistent solver search state. Memory cost is
one retained context per used site until that run ends; workloads with many
sites may use more memory than the previous fresh-context implementation.
Static-constraint/solver caching is not implemented by this change.
