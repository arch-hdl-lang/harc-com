// This probe is built against the harness-only header overlay.
#include "harc_z3_rt.h"

#include <cassert>
#include <cstdint>

int main() {
    std::uintptr_t returned_context;
    {
        HarcZ3ContextCache prior_site;
        HarcZ3ContextLease prior(prior_site);
        returned_context = reinterpret_cast<std::uintptr_t>(&prior.context());
        prior.solver().add(prior.context().bool_val(false));
        prior.guarded_assertions().push_back(prior.context().bool_val(false));
        HarcZ3SolverCall call(prior);
        assert(prior.solver().check() == z3::unsat);
    }

    HarcZ3ContextCache next_site, other_site;
    HarcZ3ContextLease next(next_site), other(other_site), reentrant(next_site);
    assert(reinterpret_cast<std::uintptr_t>(&next.context()) == returned_context);
    assert(&next.context() != &other.context());
    assert(&next.context() != &reentrant.context());
    assert(&other.context() != &reentrant.context());
    assert(next.initializing());
    assert(next.solver().assertions().empty());
    assert(next.guarded_assertions().empty());
    assert(Z3_solver_get_num_scopes(next.context(), next.solver()) == 0);

    auto x = next.context().int_const("value");
    next.solver().add(x == 7);
    other.solver().add(other.context().int_const("value") == 11);
    reentrant.solver().add(reentrant.context().bool_val(false));
    assert(reentrant.solver().check() == z3::unsat);
    assert(other.solver().check() == z3::sat);
    assert(next.solver().check() == z3::sat);
    assert(next.solver().get_model().eval(x).get_numeral_int() == 7);
}
