#pragma once
#include <z3.h>
#include <cstdio>

static unsigned long long plain, assumptions;

inline Z3_lbool bench_count_check(Z3_context context, Z3_solver solver) {
    ++plain;
    return Z3_solver_check(context, solver);
}

inline Z3_lbool bench_count_assumptions(Z3_context context, Z3_solver solver,
                                      unsigned size, Z3_ast const* args) {
    ++assumptions;
    return Z3_solver_check_assumptions(context, solver, size, args);
}

struct BenchCheckReport {
    ~BenchCheckReport() {
        std::fprintf(stderr, "BENCH_CHECKS %llu %llu\n", plain, assumptions);
    }
};
static BenchCheckReport bench_report;

#define Z3_solver_check bench_count_check
#define Z3_solver_check_assumptions bench_count_assumptions
