# Source semantic checking

`harc check` parses and composes the input files, resolves available imports,
then checks source names and user-call signatures without lowering TB-IR,
emitting C++, or invoking a native compiler. Library-only inputs are supported.
`dump-ir` and simulation preparation use the same source checker before lowering.

The checker collects independent diagnostics and retains original file identities
and byte spans. Unknown identifiers, incorrect call arity, duplicate or unknown
named arguments, non-callable local bindings, unknown component methods, and
known incompatible argument categories are source errors. Call diagnostics also
identify the callable declaration. An erroneous expression carries an error type
to avoid dependent argument-type diagnostics.

Supported callable categories are functions, external functions, component
methods/hookables, and transaction sequences. Declaration collection precedes
body checking, allowing forward and cross-file references. Component bodies are
checked in their instantiating test's capture context. Nested statement blocks
have independent lexical scopes. Interpolation errors point to the containing
string literal because decoded escapes do not retain a byte-for-byte offset map.

## Current boundaries

This is an initial source semantic pass, not a complete language type checker.
Scalar widths, signedness, exact value fit, return types, and all declaration/type
rules are not yet exhaustively checked here. Numeric argument categories permit
numeric conversions; existing lowering checks continue to enforce their more
precise rules in commands that lower. Aggregate kind and known literal dimensions
are checked; dimensions not yet evaluable by this pass remain unknown. Opaque
external interfaces and unknown types do not produce speculative type errors.

`use` retains the existing convention that unresolved symbolic imports are
allowed (notably `arc.stdlib.*`). Available `.harc` libraries are loaded
transitively, and their parse errors are reported. `.arch` imports expose bus
declarations. `HARC_LIB_PATH` and conventional library locations remain supported.
A strict module-resolution policy and complete numeric typing require follow-up
work; this change must not be described as proving that every accepted program
can compile or execute successfully.
