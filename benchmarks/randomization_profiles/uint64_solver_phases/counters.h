#pragma once
#include <array>
#include <chrono>
#include <cstdio>
#include <map>

namespace warm_profile {
using Clock = std::chrono::steady_clock;
using Ns = unsigned long long;
inline Ns between(Clock::time_point a, Clock::time_point b) {
    return std::chrono::duration_cast<std::chrono::nanoseconds>(b-a).count();
}
struct Trial {
    // push, assert, check, pop, retain accepted assertion
    std::array<Ns,5> ns{};
    Ns count=0;
    void add(const Trial& x) {
        count+=x.count;
        for (unsigned i=0; i<ns.size(); ++i) ns[i]+=x.ns[i];
    }
};
enum Phase { HistoryScope, HistoryAssertions, FinalFirst, FinalRepeat, PreferenceRecovery,
             HistoryRecovery, ModelGet, ModelEval, ModelExtract, ScopeCleanup, PhaseCount };
inline constexpr const char* phase_names[] = {
    "history_scope", "history_assertions", "final_first", "final_repeat",
    "preference_recovery", "history_recovery", "model_get", "model_eval", "model_extract", "scope_cleanup"
};
struct PhaseMetric {
    Ns count=0, ns=0;
};
struct Stats {
    Ns draws=0, solver_ns=0, helper_ns=0;
    std::array<Trial,3> trials{};
    std::array<PhaseMetric,PhaseCount> phases{};
    Ns exclusions=0, preference_retries=0, history_retries=0;
    void add(const Stats& x) {
        draws+=x.draws; solver_ns+=x.solver_ns; helper_ns+=x.helper_ns;
        exclusions+=x.exclusions;
        preference_retries+=x.preference_retries;
        history_retries+=x.history_retries;
        for (unsigned i=0; i<phases.size(); ++i) {
            phases[i].count+=x.phases[i].count;
            phases[i].ns+=x.phases[i].ns;
        }
        for (unsigned i=0; i<trials.size(); ++i) trials[i].add(x.trials[i]);
    }
    void print() const {
        std::fprintf(stderr,"{\"draws\":%llu,\"solver_ns\":%llu,\"helper_ns\":%llu",draws,solver_ns,helper_ns);
        const char* names[]={"sat","unsat","unknown"};
        for (unsigned i=0;i<trials.size();++i) {
            const auto& t=trials[i];
            std::fprintf(stderr,",\"%s\":{\"count\":%llu,\"ns\":[%llu,%llu,%llu,%llu,%llu]}",
                names[i],t.count,t.ns[0],t.ns[1],t.ns[2],t.ns[3],t.ns[4]);
        }
        std::fprintf(stderr,",\"exclusions\":%llu,\"preference_retries\":%llu,\"history_retries\":%llu",
                     exclusions,preference_retries,history_retries);
        std::fputs(",\"phases\":{",stderr);
        for (unsigned i=0;i<phases.size();++i)
            std::fprintf(stderr,"%s\"%s\":[%llu,%llu]",i?",":"",phase_names[i],phases[i].count,phases[i].ns);
        std::fputc('}',stderr);
        std::fputc('}',stderr);
    }
};
struct Site { Stats cold,warm; };
inline std::map<int,Site> sites;
inline Ns sim_ns=0;
struct Draw;
inline thread_local Draw* current=nullptr;
struct Draw {
    int site;
    Draw* enclosing=current;
    Clock::time_point start=Clock::now();
    Stats stats;
    bool cold=false;
    bool detailed=false;
    explicit Draw(int line):site(line) {current=this;}
    ~Draw() {
        stats.draws=1;
        stats.solver_ns=between(start,Clock::now());
        (cold?sites[site].cold:sites[site].warm).add(stats);
        current=enclosing;
    }
};
struct Measure {
    Phase phase;
    Clock::time_point start=Clock::now();
    ~Measure() {
        auto& bucket=current->stats.phases[phase];
        bucket.ns+=between(start,Clock::now());
        ++bucket.count;
    }
};
template<class F> decltype(auto) time(Phase phase,F fn) {
    Measure timer{phase};
    return fn();
}
struct Helper {
    Clock::time_point start=Clock::now();
    ~Helper() { if (current) current->stats.helper_ns+=between(start,Clock::now()); }
};
struct Sim {
    Clock::time_point start=Clock::now();
    ~Sim() {sim_ns+=between(start,Clock::now());}
};
struct Report {
    ~Report() {
        std::fprintf(stderr,"PROFILE {\"simulation_ns\":%llu,\"sites\":[",sim_ns);
        bool first=true;
        for (const auto& [line,s]:sites) {
            if (!first) std::fputc(',',stderr);
            first=false;
            std::fprintf(stderr,"{\"line\":%d,\"cold\":",line); s.cold.print();
            std::fputs(",\"warm\":",stderr); s.warm.print(); std::fputc('}',stderr);
        }
        std::fputs("]}\n",stderr);
    }
};
inline Report report;
}
