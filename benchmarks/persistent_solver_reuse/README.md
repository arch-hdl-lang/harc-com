# Persistent solver and static-constraint reuse

Follow-up to #946 and context reuse in #961. The baseline is main commit
`838cd2692659d49290e16da1ef3926d3a5ac2b8a`: a retained context with a fresh
solver for each call. The changed version retains the solver and a static base.

Reuse the same 500-draw benchmark and harness from the context-reuse change:

```
python3 benchmarks/solver_context_reuse/run.py --harc /path/to/baseline/harc --outdir /tmp/persistent-before --label before
python3 benchmarks/solver_context_reuse/run.py --harc /path/to/changed/harc --outdir /tmp/persistent-after --label after
```

Each build runs five fresh simulation processes with seed 7 and changing
per-call bounds. Compilation is excluded; startup, assertions and final logging
are included. The JSON files preserve the individual timings, environment,
compiler version and checksum. The changed binary was built before committing,
so its version reports `+dirty`.

| Implementation | Median seconds / 500 draws | Median ms / draw |
| --- | ---: | ---: |
| Reused context, fresh solver | 0.242182 | 0.484365 |
| Reused context, solver and static base | 0.073401 | 0.146802 |

Elapsed time fell 69.7% (3.30x throughput) on this macOS arm64 host with Z3
4.15.4. This is a local microbenchmark, not a cross-platform performance claim.

## Scope and stability

Each site/run cache lazily owns its context and solver. Scalar random-field
domains, static ranges, and conservatively classified constraints over solver
variables/literals/constants are asserted once. Captures and unsupported
expression forms stay call-local. Sites with lists, non-random fields, or guarded
fields at this baseline rebuild all assertions inside the call scope; they still
reuse the solver. The [extended reuse follow-up](../extended_static_reuse/README.md)
adds static reuse for those shapes. Dynamic captures, soft constraints, preferences, discriminator pins,
and unique-history exclusions never enter the permanent base.

A call guard removes every scope opened by the call, including accepted soft
constraints, on success, UNSAT, exceptions and early returns. A failed static
initializer discards its partial solver. Reentrant calls receive private context
and solver state. The existing per-site lock serializes worker access.

Streams remain repeatable for a fixed version/seed and stable under unrelated
source edits, unrelated-site execution and fresh runs in one process. Z3 search
history changes valid model choices across versions: the benchmark checksum is
1790 before and 1804 after. Cross-version stream identity is not promised.

Compared with context-only reuse, each used site also retains a solver and its
static assertions/search state until the run ends. Memory may therefore increase
for many-site workloads. We do not bound or reset Z3's internal learned state;
resetting it would change the stream and discard this optimization.
