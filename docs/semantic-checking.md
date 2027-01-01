# Source semantic checking

`harc check` parses and composes the input files, resolves imports, then checks
source names, scalar expressions, and user-call signatures without constructing
TB-IR, emitting C++, or invoking a native compiler. Library-only inputs are
supported. `dump-ir` and simulation preparation use the same source checker.

Independent diagnostics retain original file identities and byte spans. Unknown
names, incorrect arity, duplicate/unknown named arguments, non-callable bindings,
unknown component methods, invalid widths, and incompatible arguments are source
errors. Call diagnostics identify the callable declaration. An error type
suppresses dependent diagnostics without stopping checks of later statements.

## Scalar rules

The pass implements the width and signedness rules in spec §2.4. Addition and
subtraction carry an extra bit; multiplication sums operand widths. Bitwise,
shift, wrapping, cast, and width-method results retain their language widths.
Unsigned and signed operands cannot mix implicitly. Untyped literals retain
arbitrary-precision values and must fit the typed value they meet; explicit casts
and width methods express intentional conversions. Conditional alternatives
retain their independent fit requirements. Constants use the existing exact
source evaluator, including supported pure scalar helper calls.

These checks apply to callable arguments and returns, typed initializers,
assignments, component/record fields, collection elements, queue pushes, and
membership bounds. Inferred locals preserve composed expression widths. Scalar
dimensions must resolve to constants in 1..=1024; native `uint`/`sint` spellings
retain their 64-bit default, while `int` is the language's unsigned 32-bit type.

Supported callables include functions, extern functions, component methods and
hookables, and transaction sequences. Signatures are collected before bodies,
allowing forward and cross-file calls. Component bodies use their instantiating
test's capture context. Direct extensions and explicitly applied package aspects
supply signatures without leaking test-local activation to sibling tests.

## Strict imports

An import must name an explicitly supplied declaration (using its full qualified
name), or resolve to a source file. `use pkg.Library` looks for
`pkg/Library.harc` or `pkg/Library.arch`; it never falls back to a matching final
segment. Missing and ambiguous imports are source-located errors, including
imports in packages, tests, and test extensions. Imported parse errors are errors.

Search roots, in precedence order, are the importing file's directory, its
`stdlib` directory, `HARC_LIB_PATH` entries, the working directory's `stdlib`,
and the conventional sibling `arch-com/stdlib` and `arch-com/examples` roots.
The importing file determines the relative roots at every transitive step.
Importing a module does not satisfy another import through an incidental export
name; each import not satisfied by an explicit input resolves its own file.
Canonical paths deduplicate repeated imports and cycles. If both `.harc` and
`.arch` match within one root, resolution reports ambiguity. HARC files expose
source declarations; ARCH files expose bus declarations and their imports.

Unresolved legacy symbolic imports such as `arc.stdlib.*` are no longer silently
ignored. Supply the matching declarations or a library rooted at the qualified
path, or remove an unused placeholder import.

## Boundaries

This pass is not a proof of every language rule or backend capability. Opaque
external interfaces and runtime values without source width metadata remain
unknown rather than receiving guessed types. Backend feature limitations remain
separate. Interpolation diagnostics identify their containing string literal
because decoded escapes do not retain an exact source-offset map.

## Fixture validation

CI runs `python3 tests/check_fixtures.py --harc target/release/harc`. It checks
every fixture with companions from `fixtures.tbl` or an explicit fragment
mapping. Parser/codegen examples documented as invalid must produce their
specified source diagnostic with the normal error exit status; they are not
skipped. The runner fails if an expected rejection becomes accepted, changes
diagnostic, or crashes.

The `--round-trip` mode formats every fixture twice, requires identical output,
and checks the formatted copies with the same companions and expected outcomes.
It preserves relative import paths in a temporary fixture tree.
