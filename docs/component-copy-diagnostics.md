# Component copy diagnostics

Components use value semantics by default. Assigning or passing a component
copies its state; subsequent changes to either value are independent. A
component's `ref` fields retain their bindings when it is copied.

An implicit copy of a verification component can accidentally fork a
scoreboard or checker. `harc check`, `harc dump-ir` and `harc sim` warn at
the source location. Warnings do not make the command fail. For an intentional
value copy, use `copy(source)` at a value site:

```harc
owner.snapshot = copy(owner.current)
owner.load(copy(owner.current))
```

The acknowledgement does not change the copy operation. To share one instance,
declare a `ref` field and bind it to the instance instead. A user defined
function or method named `copy` retains its normal meaning.

The analysis conservatively treats scoreboards, components with assertions,
coverage, fail statements or enabled watchdogs, and components owning such
components or covergroups by value as verification state. It follows owned
fields recursively; a reference alone does not make its owner a verification
component. The warning includes a reason chain. This is a source level
heuristic: a behavioral marker does not prove that a component stores state,
and arbitrary counters or queues cannot be recognized as verification state
from their types alone. Ordinary scalar, record and unmarked component copies
are not warned about.

The pass checks component assignments, initialized locals, argument transfers
and returns when their component types can be resolved from declarations.
The intrinsic is supported at these value sites. It is not a general expression
operator for constructing temporaries. Analysis runs before testbench
desugaring so diagnostics refer to the original source.
