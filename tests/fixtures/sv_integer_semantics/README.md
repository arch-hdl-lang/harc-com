# SV integral semantics oracle (#941)

`oracle.sv` uses typed destinations so assignment context is part of expression
evaluation. The default runner checks the SV reference only. With `--harc`, it
also runs `paired.harc` in SV mode and compares the paired subset. `expected.json` records manually specified complete
unsigned result bit patterns and widths, including signed-expression results.

Run from the repository root (or use the script's absolute path elsewhere):

```sh
python3 scripts/test_sv_integer_semantics.py --simulator iverilog
python3 scripts/test_sv_integer_semantics.py --simulator verilator

cargo build --bin harc
python3 scripts/test_sv_integer_semantics.py --simulator iverilog --harc ./target/debug/harc
python3 scripts/test_sv_integer_semantics.py --simulator verilator --harc ./target/debug/harc
```

The explicitly selected simulator must exist; no missing-tool skip is allowed.
Icarus also requires `vvp`; Verilator requires its normal C++ build toolchain.
The runner prints tool versions and builds in a temporary directory. Paired
runs require Verilator to build the HARC simulation even when Icarus runs the
reference. CI runs the paired check with its pinned Verilator image. The runner
rejects mismatched, missing, duplicate, extra, or unknown-valued results.

The 20 paired cases include the filer’s three examples, the same expressions
with narrow destinations, logical and arithmetic right shifts, negative counts,
and left shift counts immediately below and at 64, 65, and 128 bits. HARC logs
each result's declared destination width and complete hexadecimal bit pattern.
The runner compares both fields with the simulator output and checks the SV
output against the fixed expectations first. Width tags describe destinations;
the boundary values test expression sizing through its effects on the result.
The 129-bit cases and the rest of the matrix remain SV-only in this runner.

The 70 cases cover the issue's three examples, narrow destinations, concatenation
boundaries, signed logical and arithmetic right shifts, unsigned arithmetic
right shift, a negative signed shift count (interpreted unsigned), arithmetic,
comparison and conditional contexts, a wide count, and 64/65/128/129-bit width
boundaries. Six predicate/control results additionally cover high-bit truth,
comparison sizing, ternary truth, and counter/sum loop results paired with
`../sv_integer_control_test.harc`. Nine conversion cases pair with
`../sv_integer_ports_test.harc` and record the deliberate difference between a
HARC `as` boundary (SV narrow temporary then conversion) and an SV typed cast
(context propagates into the expression). This is not the full plan's matrix.

Further paired coverage can compare literal rules, casts, constants, function
contexts, constraints, and generated boundary combinations. Do not regenerate expectations
from simulator output without checking the language contract.

Eleven indexed/wide cases pair with `../sv_integer_indexed_test.harc`. Valid
selections and 128-bit expressions use ordinary SV. Out-of-range cases instead
use an **explicitly guarded reference** for HARC's two-state policy (read zero,
ignore writes), not native-simulator parity: Icarus 12.0 aborted on a constant
out-of-range packed multidimensional selection, and Verilator 5.048 truncated a
128-bit index of 2^64 to zero for unguarded packed/unpacked accesses. Do not
replace the guarded expectations with those native results.

The packed-selection signedness reference uses `$unsigned` explicitly because
Icarus 12.0 propagates the aggregate signedness into an unnamed packed lane;
Verilator and the HARC runtime fixture give the specified unsigned result.
IEEE 1800 section 7.4.1 makes unnamed packed elements unsigned and preserves
signedness for elements of a named signed type. See the
[IEEE 1800-2012 text, section 7.4.1](https://ece.uah.edu/~gaede/cpe526/2012%20System%20Verilog%20Language%20Reference%20Manual.pdf).

Ten range cases pair with `../sv_integer_ranges_test.harc`: native legal SV
selections exercise 65/128-bit unpacked elements, signed widening, positive and
negative bounds, and ascending/descending packed reads and writes. The HARC
integration test additionally reverses unpacked declaration directions, checks
invalid full-width indices and exercises failure-message interpolation.

Five localparam cases pair with `../sv_integer_constants_constraints_test.harc`.
They check declarative context, truncation, wide results and logical shift of a
signed value. The HARC fixture checks the same expression rules in the live Z3
solver with hard transaction and call-site constraints.

Five arithmetic right-shift cases pair with `../sv_integer_arithmetic_shift_test.harc`.
They check signed widening, a 128-bit value, unsigned comparison context, and
sign fill for overshifts and a negative count. The HARC fixture also checks
a large 128-bit count in both the procedural backend and the Z3 solver.
