# Independent range-only preference fast path

This is a generated-simulator prototype. It specializes the `WideRanges`
and `ExtremeRanges` sites in the existing `randomize_range_boundary_test`.
Each field at those sites has independent bounds, and the existing sampler
and automatic coverage chooser supply candidates within those bounds.
The overlay adds those candidates directly to the current preference frame
in the existing rotated order. It skips the per-candidate push, assertion,
feasibility check, pop and reassert sequence. The final solve, retry paths,
model extraction, coverage updates and site-local Z3 lifetime are retained.
The two audited sites make 500 preference trials in a baseline run.

The experiment changes generated C++ only. It does not add production
eligibility logic. The runner requires the audited fixture and compiler
revision, and the overlay checks each selected solver body's digest.
A change to a generated constraint therefore fails the overlay even if
the transaction name and candidate count stay the same.

## Reproduce

Requires macOS, Python, Clang, pkg-config, Z3 and Verilator.

```sh
git worktree add --detach /tmp/harc-range-fixtures bdaa3769
CARGO_TARGET_DIR=/tmp/harc-range-build cargo build \
  --manifest-path /tmp/harc-range-fixtures/Cargo.toml --bin harc
python3 -m unittest discover -s benchmarks/range_preference_fast_path
python3 benchmarks/range_preference_fast_path/run.py \
  --repo /tmp/harc-range-fixtures --harc /tmp/harc-range-build/debug/harc \
  --out /tmp/harc-range-results
```

The ten registered fixtures and the 1,500-draw conflict workload are the
same workloads as the warm preference profile. The synthetic source is
copied into this directory, so its generated randomize site identity can
differ from the previous profile. The comparison uses the same binary,
source path and seed in both arms. Only the range-boundary binary contains
a fast path. The other fixtures, including the conflict workload, serve
as controls for timing variation and replay.

Replay compares full semantic traces from baseline, fast, and a second
fast run at seeds 7, 19 and 73. It also compares automatic coverage output
from both range-boundary arms. Fifteen wall-clock sweeps alternate arm
order and cycle through the three seeds. These sweeps exclude replay and
coverage output.

## Results

macOS arm64, Z3 4.15.4 and Verilator 5.048. All functional assertions
passed, all 33 workload-and-seed trace sets matched byte for byte, and
all three range-boundary coverage reports matched byte for byte between
baseline and fast. The five overlay tests include rejection of an
unexpected hard assertion and acceptance of relocated site identifiers.

| Workload | Baseline median | Fast median | Median paired wall-time reduction |
| --- | ---: | ---: | ---: |
| Range-boundary fixture | 81.37 ms | 57.61 ms | 28.49% |
| Ten-fixture suite | 201.87 ms | 177.78 ms | 11.25% |
| Conflict workload, unchanged solver | 1,685.12 ms | 1,612.78 ms | 0.28% |

The range fixture and ten-fixture suite were faster in 13 of 15 pairs.
The unchanged conflict control was faster in 8 of 15 pairs. The paired
reduction is the median of each pair's relative change, so it can differ
from the ratio of the two elapsed-time medians.

See [results.json](results.json) for measured process timings and replay
checks. This establishes a candidate for a production eligibility proof
and codegen change. It does not test a general range classifier.
