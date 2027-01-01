# Integral expression contract for #941

**Status: partially implemented behind an explicit experimental mode.** Legacy
semantics remain the default. The supported scalar runtime subset below is tested;
this is not a claim of complete HARC/SV conformance and does not close #941.

### Experimental code generation

```sh
harc sim --integer-semantics sv --sv tests/dut/top_counter.sv --top Top \
  tests/fixtures/sv_integer_codegen_test.harc --outdir /tmp/harc-sv-integers
```

`--integer-semantics legacy` is the default. SV mode prepares a separate program
with resolved assignment and condition trees and corrected inferred local storage types. TB-IR
renders explicit extensions, truncations and signedness conversions, masks each
operation to its effective width, guards oversized shifts, and implements signed
comparisons/storage without C++ signed overflow or out-of-range signed casts.
The input program is not mutated. Generated C++ identifies `sv-scalar-v1`; the
mode participates in the CLI native build fingerprint to prevent cross-mode
binary reuse.

This stage supports 1–128-bit scalar local assignments, ordinary arithmetic except
`/` and `%`, bitwise/logical/comparison/conditional expressions, immediate
`assert`/`assume`,
`if`/`elsif`/`else`, `while`, `break`/`continue`, logging of local/scalar DUT values, and fixed
cycle waits. Conditions resolve without an assignment context, then test the
entire result for nonzero. Failure messages support literal text and local-value
interpolation (including direct scalar DUT ports); diagnostic expressions must
first be computed in a local. `>>`
is logical in SV mode even for signed values. Use `>>>` for arithmetic
right shift. It fills from the sign bit for a signed resolved left operand and
zero-fills for an unsigned left operand. Counts retain their unsigned bit
pattern, so even a negative or very wide count produces the appropriate
overshift fill. The rule applies to constants, procedural expressions, and
scalar hard constraints.
Fixed waits retain their existing lowered literal scheduling behavior; they are
not an additional source-expression sizing context.

Unresolved assignments or conditions, wider values, division/remainder,
`for`/`repeat` synthetic counters, `wait until`, concurrent assertions,
host state, and other schemas are rejected.
Calls remain outside the source adapter. Direct whole scalar DUT ports of
1–128 bits support reads, writes, predicates and hexadecimal diagnostics. The elaborated
interface catalog supplies width, signedness and direction; missing/unresolved
metadata and writes to outputs fail explicitly. Packed lane selections and
unpacked element accesses support constant and dynamic indices. Packed storage
and individual unpacked elements are limited to 128 bits. Indexed packed lanes
are limited to 64 bits. Unnamed packed selections are unsigned. Elements of a
named signed type and unpacked elements retain their declared signedness.
Declared packed and unpacked index ranges may ascend or descend and may have
nonzero or negative bounds. Endpoints must resolve to signed 64-bit constants;
range lengths must fit 32 bits and agree with the interface shape. Packed indices
are translated relative to the right bound; unpacked indices are translated
relative to the numeric minimum for the Verilator storage layout. Only one
unpacked dimension and direct selection of the outer packed dimension are supported.
Probes and aggregate member paths remain explicitly rejected. Ordinary local reads stay
sampled across waits; later DUT changes do not change the saved local.
Indices are evaluated at their resolved source width before any host narrowing.
Indices outside the declared range read zero and ignore writes, including in log
and failure messages. Negative signed indices are valid inside negative ranges.
Unsigned indices retain their unsigned value and cannot alias negative bounds. This is HARC's deterministic two-state policy, not a claim
of native four-state/OOB simulator parity. The oracle uses explicit guards for
these cases because tested simulators differed. Wide `:x`/`:X` diagnostics keep
all declared bits; non-hexadecimal formatting above 64 bits is rejected.
Values/literals above 128 bits, including wider packed storage even when selecting
a narrow lane, remain unsupported.

Only monolithic TB-IR emission is enabled; native/v1, split/common layouts,
multithreaded emission, cosimulation, and `--check-backends` are rejected. The mode
never falls back silently to legacy expression emission. SV simulation defers
integral local declaration/assignment storage checks to
the resolved sizing pass, allowing narrow counters such as `count = count + 1`.
The opt-in lowering entry also defers local scalar storage and literal-peer
fit rules to SV preparation; direct sized literals in predicates retain their
source width. Other frontend checks remain in force, including legacy
mixed-sign operand restrictions for procedural expressions. The optional sizing diagnostics in
`harc check --integer-semantics sv` cover resolved source expressions.

The range/wide-element regression is `tests/fixtures/sv_integer_ranges_test.harc`:

```sh
harc sim --integer-semantics sv --sv tests/dut/sv_integer_ranges.sv \
  --top SvIntegerRanges tests/fixtures/sv_integer_ranges_test.harc \
  --outdir /tmp/harc-sv-ranges
```

Range translation is confined to SV mode; legacy index emission and the DPI
wrapper's 64-bit unpacked-element limit remain unchanged. SV mode continues to
reject cosimulation. Declarations formerly rejected by SV preparation now execute
using their declared indices; callers must supply source indices, not zero-based
storage offsets. Existing supported zero-based accesses retain their behavior.

The indexed/wide regression is `tests/fixtures/sv_integer_indexed_test.harc`:

```sh
harc sim --integer-semantics sv --sv tests/dut/sv_integer_indexed.sv \
  --top SvIntegerIndexed tests/fixtures/sv_integer_indexed_test.harc \
  --outdir /tmp/harc-sv-indexed
```

The DUT/conversion regression is `tests/fixtures/sv_integer_ports_test.harc`:

```sh
harc sim --integer-semantics sv --sv tests/dut/sv_integer_ports.sv \
  --top SvIntegerPorts tests/fixtures/sv_integer_ports_test.harc \
  --outdir /tmp/harc-sv-ports
```

The control-flow regression is `tests/fixtures/sv_integer_control_test.harc`; run
it with `--sv tests/dut/top_counter.sv --top Top` and that fixture path. Runtime tests
exercise both passing checks and a deliberately failing assertion, including
failure status propagation.

The original reporter must run their regression suite before #941 is closed.
The current subset is sufficient for the issue's small reproducer, not a general
large-testbench migration. Unsupported diagnostics and changed checker results
must be triaged before expanding support or changing defaults. In particular,
narrow complements assigned wide and signed `>>` intentionally change values.

### Constants and scalar constraints

SV mode folds file-scope integral constants using the same effective widths as
procedural expressions. A declared destination supplies context, and assignment
conversions happen after evaluation. An inferred constant keeps the width and
signedness of its self-determined expression. A declared `bool` or `bit` constant
converts to one bit, matching SV-mode local storage. Use a comparison to express
a full-width nonzero test. Earlier constants can be used in later initializers,
procedural expressions, and solver clauses. The scalar limit is 128 bits.
Constant function calls and division/remainder are outside this subset.

SV mode resolves scalar hard `keep` and `randomize ... with` clauses against
transaction field types and these folded constants. The live Z3 solver uses
explicit extensions, truncations and signedness for each resolved operation.
`>>` is logical. Shift counts keep their entire value before Z3 operands are
adapted to the same width. Comparisons supply context to their operands, so
`result == one << 40` with a 64-bit field `result` evaluates the shift at 64 bits.

Call-site clauses can capture scalar locals and direct scalar fields of a local
record, through 128 bits, in either queued or blocking randomize. The compiler
resolves inferred capture types before building the solver expression and
snapshots each referenced value when the call executes. A subsequent call after
a reassignment sees the new value. A DUT read can supply a capture through a
local, for example `let sample = dut.count_out`. Without interface metadata,
`check` and `dump-ir` can report that capture's type as unresolved. Record
`keep` clauses retain their declaration scope.

Direct live DUT references, soft constraints, sets/ranges,
solver directives, field attributes, and aggregate or conditional fields remain
outside the supported subset. The legacy constraint renderer and the legacy solver descriptor table serve legacy mode.
SV clauses go directly to the generated Z3 solver, and are visible under
`dump-ir --pass sv-integer-sizing`.

File-scope relations can be called from hard constraints, including nested
alias and block relations and calls in `keep` clauses. Declared scalar
parameters supply assignment context to the argument. The converted value is
then a sizing boundary in the body. Untyped scalar parameters retain the
argument's self-determined type. Record parameters bind the solver target or a
local record snapshot, with direct scalar fields available in the body. Calls
can pass runtime captures by value, and relation bodies resolve only parameters
and file-scope constants. Named arguments use declaration order, as in legacy
constraints. Calls require every argument, and recursive or overly large
expansions are rejected. The body uses the same scalar hard-constraint subset.

The constants, capture, and relation fixtures run with Verilator and Z3:

```sh
harc sim --integer-semantics sv --sv tests/dut/top_counter.sv --top Top \
  tests/fixtures/sv_integer_constants_constraints_test.harc --outdir /tmp/harc-sv-solver
harc sim --integer-semantics sv --sv tests/dut/top_counter.sv --top Top \
  tests/fixtures/sv_integer_constraint_captures_test.harc --outdir /tmp/harc-sv-captures
harc sim --integer-semantics sv --sv tests/dut/top_counter.sv --top Top \
  tests/fixtures/sv_integer_relation_constraints_test.harc --outdir /tmp/harc-sv-relations
```

### Implemented inspection stage

Run sizing diagnostics and inspect effective operation widths without building a DUT:

```sh
harc check --integer-semantics sv test.harc
harc dump-ir --pass sv-integer-sizing test.harc
```

`check` reports the following warnings with file, line, and column:

- `SV-OVERSHIFT` when a resolvable constant count reaches the shift's effective
  width. An 8-bit operand shifted by 40 in a 64-bit assignment has a 64-bit
  effective width and produces no overshift warning.
- `SV-WIDENED-SHIFT` when an explicit width boundary widens a shift result
  after the shift has already evaluated at a narrower width.
- `SV-UNSIZED-SHIFT` when a directly shifted unsized literal widens beyond its
  self-determined width.
- `SV-WIDE-COMPLEMENT` when context extends an operand before complementing
  it. For example, a 64-bit destination makes `~(one << 1)` operate at
  64 bits even when `one` is an 8-bit local.

Warnings leave the exit status successful. The default `harc check` behavior
uses legacy source checks. The optional preview requires successful TB-IR
lowering and covers captured sites in lowered bodies. Pure helpers can be
inspected without a test declaration. Impure helpers appear where lowering
instantiates them.

`dump-ir` shows the regular IR followed by resolved sizing for ordinary local
declarations, assignments, lowered helper returns, immediate checks, branch
conditions, and DUT writes with available port types. For example,
`Shl:u64(ZeroExtend:u64(%0:u8), Reinterpret:u32(40:s32))` shows extension before the shift;
`ZeroExtend:u64(Shl:u8(...))` shows extension after the shift.
Lowering preserves the original expression AST (including literal spelling and
source spans), lexical local bindings, and declared-versus-inferred status in an
assignment side table. The preview reconstructs source expressions and prints
resolved operation types and explicit value conversions. Executable expressions
and runtime semantics remain unchanged. Retaining ASTs and bindings adds compile-time
memory overhead in normal lowering as well as in the preview; this stage does not
claim a memory or performance improvement.

Declared locals use their declared context. Inferred locals get an SV type from
their source initializer without destination context; subsequent assignments use
that fixed type. Legacy inferred types and folded literals are not substituted.
Binding capture precedes declarations, preserving shadowing and self-shadowing
initializers. Block coordinates are remapped when lowering removes unreachable
blocks. Clients that mutate statements, local types, or block layout must clear
the assignment, condition, and write source tables before running the preview.
The dump runs the preview immediately after lowering and IR verification.

Each captured site is reported as resolved or `UNRESOLVED`; command success
means inspection completed, not full conformance. General calls, wrapping
operators, and non-local destinations remain outside this local inspection pass.
Port expressions require the resolved interface metadata supplied by SV-mode
code generation. Explicit width methods/casts and sized literal values through
128 bits are supported by the source adapter. Unsized literals
are resolved only in the common 32-bit subset: positive decimal values through
`2147483647`, and based literals whose value and digit count fit 32 bits. Larger
unsized values or longer based spellings require explicit size. Local probes on
Icarus 12.0 and Verilator 5.048 found `$bits(2147483648)` to be 33 versus 32 and
`$bits('h0000000001)` to be 40 versus 32. The preview deliberately avoids choosing
one implementation's permitted unsized-width policy; this remains a target
contract decision before enabling the broader literal domain. Implicit default
initialization has no source expression and is reported unresolved, while its
declared type remains available for subsequent assignments. Existing source
lowering restrictions still apply before this pass, including rejection of an
untyped local initialized solely from an unsized literal.

The typed preview shows logical right shift as `Shr` and arithmetic right
shift as `Ashr`. The preview displays the resolved operations. The paired
runtime fixture checks their behavior in generated C++ and Z3:

```sh
harc sim --integer-semantics sv --sv tests/dut/top_counter.sv --top Top \
  tests/fixtures/sv_integer_arithmetic_shift_test.harc --outdir /tmp/harc-sv-ashr
```

Issue: https://github.com/arch-hdl-lang/harc-com/issues/941

## Scope and authority

Adopt SystemVerilog integral sizing and signedness for ordinary, supported
two-state expressions. IEEE 1800 sections 11.6–11.8 define sizing and evaluation;
section 11.4 defines individual operators. The reference edition for this
contract is IEEE 1800-2017, available at
https://rfsoc.mit.edu/6S965/_static/F24/documentation/1800-2017.pdf.
Four-state X/Z propagation, SV scheduling, and unsupported SV syntax are outside
this contract. HARC width methods and wrapping arithmetic remain explicit
extensions. Simulator outputs corroborate the rules; they do not supersede them.

## Resolution algorithm

1. Determine intrinsic operand widths, literal kinds, and signedness bottom-up.
2. Determine expression width from its operator and applicable surrounding
   context, including assignment destinations. A narrow destination does not
   force wider operands to be evaluated narrowly.
3. Determine expression signedness using the operator rules. Destination
   signedness does not simply replace expression signedness.
4. Propagate resolved width and type to context-determined operands, stopping
   at self-determined boundaries. Extend operands before evaluating operators.
5. Evaluate at the resolved operation width, then apply the destination
   conversion. Preserve these decisions explicitly in typed IR.

Parentheses affect grouping, not sizing boundaries. Shift counts do not widen
the shifted value. A count's declared width must not change a result for the
same numerical count. Counts must not be truncated before checking overshifts.
SV treats shift counts as unsigned; a negative signed bit pattern therefore
denotes a large count, not a shift in the opposite direction.

### Operator rules

`L(x)` denotes intrinsic width; context may enlarge the indicated width where
the operator is context-determined. Signed below means the resolved expression
type after the standard's propagation rules, not merely a declaration token.

| Operator family | Intrinsic result width | Signedness and propagation |
| --- | --- | --- |
| Ordinary binary arithmetic and bitwise | `max(L(a), L(b))` | Signed iff both operands signed; propagate applicable result context to both |
| Unary `+`, `-`, `~` | `L(a)` | Operand signedness; propagate applicable context to operand |
| `<<`, `>>`, `<<<`, `>>>` | `L(a)` | Left operand signedness; propagate context to left operand only; count self-determined |
| Equality and relational comparisons | 1 | Unsigned result; compare operands at their common width/type; outer Boolean context does not widen them |
| Logical operators and reductions | 1 | Unsigned result; operands self-determined |
| Integral conditional `c ? a : b` | `max(L(a), L(b))` | Signed iff both branches signed; condition self-determined; propagate context to branches |
| Concatenation | Sum of member widths | Unsigned; each member self-determined |
| Bit/part selects | Selected width | Unsigned; do not propagate destination width into selected source |

This table covers the integral families relevant to HARC; it does not add
unsupported syntax automatically. Function arguments and returns use their
formal assignment contexts. Inferred locals have no artificial destination
width. Known DUT port types supply assignment context; missing type information
must be diagnosed when required rather than silently assumed to be 64 bits.

### Shift spellings

- `<<` is logical left shift; vacated bits are zero.
- `>>` is logical right shift, even on signed data; vacated bits are zero.
- `<<<` is arithmetic left shift, with the same bit behavior as `<<`.
- `>>>` fills from the sign bit when the resolved expression is signed;
  otherwise it zero-fills.
- Logical shifts by at least the effective width yield zero. Signed arithmetic
  right overshifts yield sign fill. No C++ undefined shift behavior is allowed.

Legacy mode retains type-dependent signed `>>` behavior. When opting into SV
mode, migrate intended signed arithmetic `>>` uses to `>>>`. The explicit
`>>>` spelling requires SV mode. Separate a shift from the closing angle
of a cast with whitespace, as in `x as sint<8> >>> 1`. An unsigned context
can change the effective left operand to unsigned, including in a mixed-sign
solver comparison.

### Literals and explicit conversions

Ordinary decimal literals follow SV unsized decimal sizing (at least 32 bits)
and signedness. HARC `0x...` literals map to unsized unsigned based literals,
also at least 32 bits, with enough bits for their value. Unary minus is an
operator, not part of the literal. No X/Z or unbased unsized literal syntax is
introduced by this stage. Literal overflow handling must preserve the value
needed to resolve its width instead of silently narrowing to a host integer.

`.trunc<N>()`, `.zext<N>()`, `.sext<N>()`, and `.resize<N>()` explicitly evaluate their input
without an outer destination context and produce a fixed-width result. An
outer expression may then extend that result, but cannot undo bits already
discarded. Width arguments currently must be positive integer literals.
`.trunc` requires a strictly smaller width and returns unsigned; `.zext` widens
or preserves width and returns unsigned; `.sext` widens or preserves width and
interprets the source sign bit, returning signed. `.resize` permits either
direction and preserves source signedness. Direction checks use the resolved
SV source type, not legacy inferred carry widths. Thus a conversion-heavy suite
may now expose wrong-direction operations, especially with unsized literals.

`as uint<N>` / `as sint<N>` / `as bits<N>` retain a HARC explicit-boundary rule:
evaluate the source without destination context, resize with its signedness,
then reinterpret at the requested type. This is a deliberate compatibility
exception, **not SV typed-cast equivalence**. For `one:uint<8> = 1`,
`(one << 40) as uint<64>` yields zero, whereas SV `u64_t'(one << 40)` supplies
64-bit context and preserves bit 40. The oracle records both outcomes. Do not
mechanically translate HARC `as` into an SV typed cast or remove existing width
conversions during regression migration.

Wrapping `+%`, `-%`, and `*%` preserve their documented HARC width rules,
including minimum-significant-width literal treatment. They are intentional
boundaries and must not inherit ordinary SV literal sizing accidentally.

## Required #941 outcomes

With unsigned 8-bit `one = 1`, `m8 = 15`, and `s = 128`, each expression assigned
directly to an unsigned 64-bit destination must produce:

| Expression | Result |
| --- | --- |
| `one << 40` | `0x0000010000000000` |
| `~m8` | `0xfffffffffffffff0` |
| `(s << 1) >> 1` | `0x0000000000000080` |

An explicitly stored 8-bit intermediate changes these results: a narrow
complement widened later is `0xf0`, and a narrow left-shift intermediate loses
the top bit before a following right shift. Warnings must use effective
evaluation widths: the direct 64-bit contextual shift by 40 is legitimate.

## ARCH compatibility

ARCH uses operand-width shifts and makes signed `>>` arithmetic. Its SV emitter
therefore translates signed `>>` to `>>>`. SV-aligned HARC cannot mirror those
expressions by copying their spelling unchanged. Use `>>>` for ARCH arithmetic
right shifts and explicit width boundaries for ARCH fixed-width intermediates.
For a wider ARCH shift, widen the operand before shifting. Neither ARCH's
compiler nor its semantics are changed by #941.
The separate ARCH design decision is tracked in
https://github.com/arch-hdl-lang/arch-com/issues/1199.

## Implementation and migration gates

The subsequent compiler work affects `src/ir/lower/exprs.rs` (typing and context),
`stmts.rs` and call/return lowering (destination types), `src/ir/mod.rs` (resolved
types/conversions), `src/ir/lower/mod.rs` (constant folding), and
`src/ir/display.rs` (typed dumps). `src/codegen/tbir/expr.rs`, `runtime.rs`, and
`func.rs` must consume those decisions consistently across <=64, 65–128, and
larger widths. Audit `src/codegen/cpp_tb.rs` shared/legacy paths as applicable.
Constraint typing in `src/constraints/` and evaluators in `src/solver/` must use
the same rules in supported integral contexts. Arithmetic-shift syntax requires
lexer, AST, parser, and pretty-printer changes.

Introduce an explicit migration mode before changing defaults; include it in
cache keys and generated-artifact provenance. No silent legacy fallback.
Review changed complements, preserved arithmetic carries, mixed signedness,
literal widths, constants, and signed shifts. Keep explicit conversion methods
stable; do not mechanically remove existing conversions. Classify regression
differences rather than bulk-updating snapshots. Release notes must state the
semantic break and a concrete legacy-mode retirement schedule.

Before default switch, validate HARC against paired SV cases across assignment,
argument, return, constant, constraint, and inferred-local contexts. Include
widths around 32/64/128, signed and unsigned operands, overshifts, literal kinds,
and self-determined boundaries. Run runtime/constant/solver parity checks and
scalar undefined-behavior sanitizer checks. The paired runner starts with the
filer’s three expressions and shift boundaries:

```sh
cargo build --bin harc
python3 scripts/test_sv_integer_semantics.py --simulator verilator --harc ./target/debug/harc
```

The runner compares the logged result widths and complete bit patterns with
the SV reference. The wider matrix and the filer’s regressions remain
prerequisites for closing #941.
