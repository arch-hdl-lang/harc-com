#pragma once
#include <chrono>
#include <cstdio>
#include <map>
#include <z3.h>
namespace cold_profile {
using Clock=std::chrono::steady_clock;
using Ns=unsigned long long;
inline Ns elapsed(Clock::time_point at) {
    return std::chrono::duration_cast<std::chrono::nanoseconds>(Clock::now()-at).count();
}
struct Stats {
    Ns calls=0, total=0, prep=0, context=0, context_allocations=0, solver=0, asserts=0, pushes=0;
    Ns first=0, check=0, checks=0;
    void add(const Stats& x) {
        calls+=x.calls; total+=x.total; prep+=x.prep; context+=x.context;
        context_allocations+=x.context_allocations; solver+=x.solver; asserts+=x.asserts; pushes+=x.pushes;
        first+=x.first; check+=x.check; checks+=x.checks;
    }
    void print() const {
        std::fprintf(stderr,"{\"calls\":%llu,\"total\":%llu,\"prep\":%llu,\"context\":%llu,\"context_allocations\":%llu,\"solver\":%llu,\"asserts\":%llu,\"pushes\":%llu,\"first\":%llu,\"check\":%llu,\"checks\":%llu}",
                     calls,total,prep,context,context_allocations,solver,asserts,pushes,first,check,checks);
    }
};
struct Site {Stats cold,warm;};
inline std::map<int,Site> sites;
inline Ns sim=0;
struct Sim {
    Clock::time_point start=Clock::now();
    ~Sim(){sim+=elapsed(start);}
};
struct Draw;
inline thread_local Draw* current=nullptr;
struct Draw {
    int site;
    Draw* enclosing;
    Clock::time_point start=Clock::now();
    Stats stats;
    bool cold=false;
    explicit Draw(int line):site(line),enclosing(current){current=this;}
    ~Draw(){
        stats.calls=1; stats.total=elapsed(start);
        (cold?sites[site].cold:sites[site].warm).add(stats);
        current=enclosing;
    }
};
enum Piece {Context,Solver};
struct Init {
    Piece what;
    Clock::time_point start=Clock::now();
    ~Init() {
        if (!current) return;
        if (what==Context) {
            ++current->stats.context_allocations;
            current->stats.context+=elapsed(start);
        } else {
            current->cold=true;
            current->stats.solver+=elapsed(start);
        }
    }
};
template<typename F> Z3_lbool checked(F fn) {
    if (!current) return fn();
    auto& stats=current->stats;
    if (!stats.checks) stats.prep=elapsed(current->start);
    auto at=Clock::now();
    Z3_lbool r=fn();
    Ns ns=elapsed(at);
    if (!stats.checks++) stats.first=ns;
    stats.check+=ns;
    return r;
}
inline Z3_lbool check(Z3_context c,Z3_solver s) {
    return checked([&]{return Z3_solver_check(c,s);});
}
inline Z3_lbool assumptions(Z3_context c,Z3_solver s,unsigned n,Z3_ast const* a) {
    return checked([&]{return Z3_solver_check_assumptions(c,s,n,a);});
}
inline void assert_(Z3_context c,Z3_solver s,Z3_ast a) {
    if (!current || current->stats.checks) { Z3_solver_assert(c,s,a); return; }
    auto at=Clock::now();Z3_solver_assert(c,s,a);current->stats.asserts+=elapsed(at);
}
inline void push(Z3_context c,Z3_solver s) {
    if (!current || current->stats.checks) { Z3_solver_push(c,s); return; }
    auto at=Clock::now();Z3_solver_push(c,s);current->stats.pushes+=elapsed(at);
}
struct Report {
    ~Report() {
        std::fprintf(stderr,"PROFILE {\"simulation_ns\":%llu,\"sites\":[",sim);
        bool first=true;
        for (const auto& [line,s]:sites) {
            if (!first) std::fputc(',',stderr);
            first=false;
            std::fprintf(stderr,"{\"line\":%d,\"cold\":",line);s.cold.print();
            std::fputs(",\"warm\":",stderr);s.warm.print();std::fputc('}',stderr);
        }
        std::fputs("]}\n",stderr);
    }
};
inline Report report;
}
#define Z3_solver_check cold_profile::check
#define Z3_solver_check_assumptions cold_profile::assumptions
#define Z3_solver_assert cold_profile::assert_
#define Z3_solver_push cold_profile::push
