# Warm HARC preference trials

The benchmark uses the same ten HARC fixtures as the first-draw study, at fixture and compiler revision `bdaa3769`, plus a synthetic HARC workload. The workload uses one randomize site, 1,500 draws, and 16 fields in four groups. In each group the anchor plus every other field must equal 15. Functional assertions check all 12 relations on every draw.

The runner builds unmodified and instrumented generated simulators, each from the same emitted C++ sources. The generated header instruments the existing call sequence. The trial operations and their order are unchanged. Trials are classified by SAT, UNSAT, or UNKNOWN. An accepted trial's assertion after pop has a separate timing bucket. The full helper timing also includes expression access, bookkeeping and timer overhead. The first draw at each site is identified by context creation and excluded from the warm totals. Contexts remain local to their sites. Each simulation starts a new process.

Replay compares complete JSONL files from the original simulator, a separate repeat, and the instrumented simulator for seeds 7, 19 and 73. The suite's 30 baseline traces were also compared with the preceding study. Timings exclude trace I/O. Fifteen paired timing rounds alternate build order and cycle the three seeds. The stress workload is a targeted synthetic test, so its preference conflict rate should not be generalized to other HARC workloads.

## Archive status

This is the surviving report. The original runner, counter header and raw
timing JSON were no longer available when the archive was assembled.
The conflict-heavy HARC workload also appears in the later
[production comparison](../production_range_only/).

## Results

Medians per sweep, warm draws only. Counts and timing buckets are aggregated independently before taking medians.

| Measure | Ten fixtures | Conflict-heavy workload |
| --- | ---: | ---: |
| Warm draws | 543 | 1,499 |
| Accepted SAT trials | 818 | 7,137 |
| Rejected UNSAT trials | 328 | 16,847 |
| UNKNOWN | 0 | 0 |
| Trial push | 8.46 ms | 186.06 ms |
| Trial assert | 5.17 ms | 104.78 ms |
| Trial check | 23.65 ms | 827.31 ms |
| Trial pop | 1.46 ms | 57.80 ms |
| Reassert accepted candidate after pop | 3.86 ms | 31.23 ms |
| Complete preference helper | 42.68 ms | 1,213.01 ms |
| Plain process wall time | 179.39 ms | 1,468.04 ms |

All 33 fixture-and-seed trace sets matched byte for byte, and all functional assertions passed. Median paired instrumentation overhead was 0.73% on the suite and 0.36% on the stress test.

Checks took about 56% and 68% of the measured trial operations. SAT checks accounted for 22.11 ms of suite time and 525.17 ms of stress time. A SAT check averaged about 27 microseconds in the suite and 74 in the stress workload, based on the median of per-sweep means. The corresponding UNSAT costs were about 5 and 18 microseconds. Stress rejections still consumed about 298 ms in checks because they were frequent.

The strongest suite candidate is the independent range-only case. In `randomize_range_boundary_test`, the `ExtremeRanges` and `WideRanges` sites contributed 26.8 ms of helper time combined. All 495 warm trials at these two sites were accepted in each sweep. A narrow fast-path experiment could target transactions whose emitted constraints are all independent ranges and whose sampled candidates provably satisfy those ranges. The experiment would need to verify exact seeded output and preserve coverage, hard-constraint, and solver-state behavior. The measurements identify the target and do not demonstrate a speedup from such a change. For conflict-heavy workloads, rejected checks are a secondary target, with a separate benchmark needed to show that they are costly in a representative workload.
