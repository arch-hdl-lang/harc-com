# Component visibility

Component fields, hookables and component functions are public by default.
Prefix a member declaration with `private` to restrict access:

```harc
agent Counter
    private count : uint<8> default 0

    private hookable increment()
        count = count + 1
    end increment

    function advance()
        increment()
    end function advance

    function get_count() -> uint<8>
        return count
    end function get_count
end agent Counter
```

Only the implementation of the declaring component type may access a private
member. This includes its explicit component extensions and access to private
members of another instance of that same type.
Visibility is checked for reads, writes, calls, reference paths and hook
registrations. A test or testbench-bound test has no special access, even when
it owns the instance. A reference handle and being in the same file or package
do not grant access. Use a public getter or another public method to observe
or update private state. In a bound test, explicit `_tb.member` access follows
these same rules. `_tb` is the compiler's reserved testbench receiver; private
access checking rejects bindings with that name in bound tests, including
locals, loop variables, handler payloads and expanded property or sequence
parameters, rather than treating them as shadows that the backend may ignore. An ordinary unbound test can still
use `_tb` as a local name.

The compiler checks access before testbench expansion and backend emission.
Package components have distinct identities: `P.Counter` and `Q.Counter`
are different types. Use a qualified type name or import it with `use P.Counter`.
A top-level `extend P.Counter` is an associated implementation and may access
that type's private members, even from another file. An extension of
`Q.Counter` cannot access `P.Counter`'s private state. Hook registration
follows the same rules as a method call. Being in the same package grants no
access.

Package-contained extensions are scoped aspects, activated with `apply`.
Source checking uses the extended component's rights within the extension
body only. Both code generators support test-scope and file-scope activation
of package component extensions. A test inherits the file applies from the
source containing its base declaration. This includes execution through a
bound testbench, even if the bench is declared in another file. A test
extension contributes its explicit test-local applies. A file-scope apply
in the extension file does not change the base test's activation set.
Importing a file or combining inputs does not grant its file applies to
other tests. File applies run before test-local applies, and each package
is activated once. Standalone helper declarations do not inherit file
applies.

An `apply` in a component body adds a package's component extensions to
that component and its owned component subgraph. Children inherit the ordered
applies and can add their own. Sibling subgraphs remain independent, even
when they instantiate the same component type. Direct associated extensions
are unconditional and precede applied extensions. Component-local applies
currently accept packages of component extensions only. An apply inside a
`when active` body or an associated or applied extension is unsupported.
Values with different active aspect sets cannot cross component boundaries;
use scalar results or other public data to communicate across those scopes.
A reference retains the target instance’s existing activation set. Binding
a reference requires a target with the same effective activation set.
Private access remains restricted to the declaring type and its associated
or applied extensions.

An applied component extension can add `on Type.method pre/post`
handlers for its own type's hookable methods. Each handler runs on the
receiver instance, with the method's parameters and the declaring type's
private access. Handlers on the same side run in activation order. Post
handlers see the parameter values at fallthrough. Explicit returns bypass
post handlers, as with existing method hooks. Native code generation
rejects cyclic local method dependencies in components with these hooks.
Direct associated extensions are supported by both code generators.
Existing restrictions on reference fields still apply (the v1 backend does
not support them).
