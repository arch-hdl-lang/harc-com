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
member. This includes its explicit, unqualified `extend Counter` component
extensions and access to private members of another `Counter` instance.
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
Private declarations in package-contained components and qualified extensions
are currently rejected because those component implementations are not lowered
as such. No change to value copies or reference bindings is implied.
