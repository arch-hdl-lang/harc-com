//! Executed context-lifetime and isolation regressions for #946.
use std::{fs, process::Command};

#[test]
fn leases_reuse_contexts_without_sharing_solver_state() {
    let dir = std::env::temp_dir().join(format!("harc_context_reuse_{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let source = dir.join("reuse.cpp");
    let binary = dir.join("reuse");
    fs::write(
        &source,
        r#"
#include "harc_random_rt.h"
#include "harc_z3_rt.h"
#include <cassert>
#include <barrier>
#include <stdexcept>
#include <thread>

void exercise() {
    HarcZ3ContextCache cache;
    z3::context* original;
    {
        HarcZ3ContextLease outer(cache);
        original = &outer.context();
        z3::solver solver(*original);
        auto x = original->int_const("x");
        solver.add(x == 7);
        {
            HarcZ3ContextLease inner(cache);
            assert(&inner.context() != original);
            z3::solver nested(inner.context());
            nested.add(inner.context().int_const("x") == 9);
            assert(nested.check() == z3::sat);
        }
        assert(solver.check() == z3::sat);
        assert(solver.get_model().eval(x).get_numeral_int() == 7);
    }
    try {
        HarcZ3ContextLease lease(cache);
        assert(&lease.context() == original);
        z3::solver solver(lease.context());
        solver.push();
        solver.add(lease.context().bool_val(false));
        throw std::runtime_error("early exit");
    } catch (const std::runtime_error&) {}
    for (int value = 0; value < 200; ++value) {
        HarcZ3ContextLease lease(cache);
        assert(&lease.context() == original);
        z3::solver solver(lease.context());
        auto x = lease.context().int_const("x");
        solver.add(x == value);
        assert(solver.check() == z3::sat);
        assert(solver.get_model().eval(x).get_numeral_int() == value);
        solver.push();
        solver.add(x != value); // leave UNSAT and an open scope on destruction
        assert(solver.check() == z3::unsat);
    }
}
std::vector<int> run(bool interleave) {
    HarcZ3ContextCache cache, unrelated;
    std::vector<int> out;
    for (int i = 0; i < 100; ++i) {
        if (interleave) {
            HarcZ3ContextLease other(unrelated);
            auto& noise = other.solver();
            HarcZ3SolverCall call(other);
            noise.add(other.context().int_const("noise") == i);
            assert(noise.check() == z3::sat);
        }
        HarcZ3ContextLease lease(cache);
        auto& c = lease.context();
        auto& s = lease.solver();
        z3::params p(c);
        p.set("random_seed", unsigned(i + 7));
        s.set(p);
        auto x = c.bv_const("a", 64), y = c.bv_const("b", 64);
        if (lease.initializing()) {
            s.add(z3::ule(x, c.bv_val(15, 64)) && z3::ule(y, c.bv_val(15, 64)) && x + y == 15);
        }
        HarcZ3SolverCall call(lease);
        s.add(z3::ule(x, c.bv_val(i % 16, 64)));
        z3::expr_vector prefs(c);
        prefs.push_back(x == c.bv_val(harc_rt::random::harc_prefer_range_u64(i + 7, 0, 0, 15), 64));
        prefs.push_back(y == c.bv_val(harc_rt::random::harc_prefer_range_u64(i + 7, 1, 0, 15), 64));
        harc_z3_incremental_preferences(s, prefs, i);
        assert(s.check() == z3::sat);
        out.push_back(s.get_model().eval(x).get_numeral_int());
    }
    return out;
}
void persistent() {
    HarcZ3ContextCache cache;
    // An exception before initialization commits discards the partial base.
    try {
        HarcZ3ContextLease lease(cache);
        lease.solver().add(lease.context().bool_val(false));
        lease.guarded_assertions().push_back(lease.context().bool_val(false));
        throw std::runtime_error("partial initialization");
    } catch (const std::runtime_error&) {}
    z3::solver* original = nullptr;
    int initializations = 0;
    for (int value = 0; value < 200; ++value) {
        try {
            HarcZ3ContextLease lease(cache);
            auto& c = lease.context();
            auto& s = lease.solver();
            if (!original) original = &s;
            assert(original == &s);
            assert(Z3_solver_get_num_scopes(c, s) == 0);
            auto x = c.int_const("x");
            if (lease.initializing()) {
                assert(lease.guarded_assertions().empty());
                ++initializations;
                s.add(x >= 0 && x < 200);
            }
            HarcZ3SolverCall call(lease);
            s.add(x == value);
            assert(s.check() == z3::sat);
            assert(s.get_model().eval(x).get_numeral_int() == value);
            {
                HarcZ3ContextLease nested(cache);
                auto& other = nested.solver();
                assert(&other != original);
                HarcZ3SolverCall inner(nested);
                other.add(nested.context().bool_val(false));
                assert(other.check() == z3::unsat);
            }
            s.push(); // simulate an accepted soft constraint, left open
            s.add(x != value);
            assert(s.check() == z3::unsat);
            if (value % 2) throw std::runtime_error("dynamic exception");
        } catch (const std::runtime_error&) {}
    }
    assert(initializations == 1);
    HarcZ3ContextLease lease(cache);
    auto& s = lease.solver();
    assert(s.assertions().size() == 1); // only the permanent domain remains
    assert(Z3_solver_get_num_scopes(lease.context(), s) == 0);
}
void guarded_cache() {
    HarcZ3ContextCache cache;
    z3::expr_vector* original = nullptr;
    for (int i = 0; i < 20; ++i) {
        HarcZ3ContextLease lease(cache);
        auto& c = lease.context();
        auto& s = lease.solver();
        auto mode = c.int_const("mode"), value = c.int_const("value");
        auto& guarded = lease.guarded_assertions();
        if (!original) original = &guarded;
        assert(original == &guarded);
        if (lease.initializing()) {
            s.add(mode >= 0 && mode <= 1 && value >= 0 && value <= 3);
            guarded.push_back(z3::implies(mode == 0, value == 2));
            guarded.push_back(z3::implies(mode == 1, value == 9));
        }
        assert(guarded.size() == 2);
        HarcZ3SolverCall call(lease);
        s.add(mode == i % 2);
        assert(s.check() == z3::sat); // branches must not restrict discriminator selection
        s.add(guarded);
        assert(s.check() == (i % 2 ? z3::unsat : z3::sat));
        HarcZ3ContextLease nested(cache);
        assert(nested.guarded_assertions().empty());
        nested.guarded_assertions().push_back(nested.context().bool_val(false));
        assert(guarded.size() == 2);
    }
}
int main() {
    auto first = run(false);
    assert(first == run(false));
    assert(first == run(true));
    exercise();
    persistent();
    guarded_cache();
    std::barrier sync(3);
    z3::context* addresses[2] = {};
    std::thread workers[2];
    HarcZ3ContextCache caches[2];
    for (int i=0; i<2; ++i) workers[i] = std::thread([&, i] {
        {
            HarcZ3ContextLease lease(caches[i]);
            addresses[i] = &lease.context();
            sync.arrive_and_wait();
            sync.arrive_and_wait();
        }
        exercise();
    });
    sync.arrive_and_wait();
    assert(addresses[0] != addresses[1]);
    sync.arrive_and_wait();
    for (auto& worker : workers) worker.join();
    // One site can migrate workers, but its context is never used concurrently.
    HarcZ3ContextCache shared;
    int results[2] = {};
    std::thread a([&] { HarcZ3ContextLease l(shared); auto& s = l.solver(); HarcZ3SolverCall call(l);
        s.add(l.context().int_const("x") == 1); results[0] = s.check() == z3::sat; });
    std::thread b([&] { HarcZ3ContextLease l(shared); auto& s = l.solver(); HarcZ3SolverCall call(l);
        s.add(l.context().int_const("x") == 2); results[1] = s.check() == z3::sat; });
    a.join(); b.join(); assert(results[0] && results[1]);
}
"#,
    )
    .unwrap();
    let flags = Command::new("pkg-config")
        .args(["--cflags", "--libs", "z3"])
        .output()
        .unwrap();
    assert!(flags.status.success(), "Z3 required");
    let result = Command::new("c++")
        .args(["-std=c++20", "-pthread", "-Iruntime"])
        .arg(&source)
        .arg("-o")
        .arg(&binary)
        .args(String::from_utf8(flags.stdout).unwrap().split_whitespace())
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let result = Command::new(&binary).output().unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    fs::remove_dir_all(dir).unwrap();
}
