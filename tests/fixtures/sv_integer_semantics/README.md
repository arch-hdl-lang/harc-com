# SV integral semantics oracle (#941)

These are **SV-only contract tests**, not evidence that HARC implements the
contract. `oracle.sv` uses typed destinations so assignment context is part of
expression evaluation. `expected.json` records manually specified complete
unsigned result bit patterns and widths, including signed-expression results.

Run from the repository root (or use the script's absolute path elsewhere):

```sh
python3 scripts/test_sv_integer_semantics.py --simulator iverilog
python3 scripts/test_sv_integer_semantics.py --simulator verilator
```

The explicitly selected simulator must exist; no missing-tool skip is allowed.
Icarus also requires `vvp`; Verilator requires its normal C++ build toolchain.
The runner prints the simulator version and builds in a temporary directory.
It rejects mismatched, missing, duplicate, extra, or unknown-valued results.

The 39 cases cover the issue's three examples, narrow destinations, concatenation
boundaries, signed logical and arithmetic right shifts, unsigned arithmetic
right shift, a negative signed shift count (interpreted unsigned), arithmetic,
comparison and conditional contexts, a wide count, and 64/65/128/129-bit width
boundaries. Six predicate/control results additionally cover high-bit truth,
comparison sizing, ternary truth, and counter/sum loop results paired with
`../sv_integer_control_test.harc`. Nine conversion cases pair with
`../sv_integer_ports_test.harc` and record the deliberate difference between a
HARC `as` boundary (SV narrow temporary then conversion) and an SV typed cast
(context propagates into the expression). This is not the full plan's matrix.

Next stages must add paired HARC fixtures and compare their complete bit patterns
against this oracle, plus literal rules, casts, constants, function contexts,
constraints, and generated boundary combinations. Do not regenerate expectations
from simulator output without checking the language contract.
