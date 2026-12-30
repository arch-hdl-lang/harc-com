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
struct Stats {
    Ns draws=0, solver_ns=0, helper_ns=0;
    std::array<Trial,3> trials{};
    void add(const Stats& x) {
        draws+=x.draws; solver_ns+=x.solver_ns; helper_ns+=x.helper_ns;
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
    explicit Draw(int line):site(line) {current=this;}
    ~Draw() {
        stats.draws=1;
        stats.solver_ns=between(start,Clock::now());
        (cold?sites[site].cold:sites[site].warm).add(stats);
        current=enclosing;
    }
};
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
