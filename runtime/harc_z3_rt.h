// harc_z3_rt.h — Z3 helper routines for generated HARC solver code.
//
// This header is included only by generated testbenches that lower
// randomization constraints through Z3.

#pragma once

#include "harc_thread_rt.h"
#include <cstdint>
#include <cstddef>
#include <z3++.h>
#include <memory>
#include <mutex>

// A cache belongs to one generated call site in one simulation run. A solver
// retains only static assertions; each call scopes its dynamic assertions.
// The lease spans a synchronous
// solve (no coroutine suspension) and serializes workers that share this site.
class HarcZ3ContextLease;
class HarcZ3ContextCache {
    friend class HarcZ3ContextLease;
    std::recursive_mutex mutex_;
    std::unique_ptr<z3::context> context_;
    std::unique_ptr<z3::solver> solver_;
    std::unique_ptr<z3::expr_vector> guarded_;
    bool initialized_ = false;
    bool busy_ = false;
};

class HarcZ3ContextLease {
    HarcZ3ContextCache& cache_;
    std::unique_lock<std::recursive_mutex> lock_;
    std::unique_ptr<z3::context> nested_;
    std::unique_ptr<z3::solver> nested_solver_;
    std::unique_ptr<z3::expr_vector> nested_guarded_;
    bool nested_initialized_ = false;
    bool used_solver_ = false;
public:
    explicit HarcZ3ContextLease(HarcZ3ContextCache& cache)
        : cache_(cache), lock_(cache.mutex_) {
        if (cache_.busy_) nested_ = std::make_unique<z3::context>();
        else {
            if (!cache_.context_) cache_.context_ = std::make_unique<z3::context>();
            cache_.busy_ = true;
        }
    }
    ~HarcZ3ContextLease() {
        if (!nested_) {
            // A failed static initializer must not leave a partial base behind.
            if (used_solver_ && !cache_.initialized_) discard_solver();
            cache_.busy_ = false;
        }
    }
    HarcZ3ContextLease(const HarcZ3ContextLease&) = delete;
    HarcZ3ContextLease& operator=(const HarcZ3ContextLease&) = delete;
    z3::context& context() {
        return nested_ ? *nested_ : *cache_.context_;
    }
    z3::solver& solver() {
        auto& slot = nested_ ? nested_solver_ : cache_.solver_;
        if (!slot) slot = std::make_unique<z3::solver>(context());
        used_solver_ = true;
        return *slot;
    }
    // Branch formulas are built once but applied only after discriminator
    // selection. Keeping them out of the permanent base preserves that phase.
    z3::expr_vector& guarded_assertions() {
        auto& slot = nested_ ? nested_guarded_ : cache_.guarded_;
        if (!slot) slot = std::make_unique<z3::expr_vector>(context());
        return *slot;
    }
    bool initializing() const {
        return !(nested_ ? nested_initialized_ : cache_.initialized_);
    }
    void commit_static() {
        (nested_ ? nested_initialized_ : cache_.initialized_) = true;
    }
    void discard_solver() noexcept {
        (nested_ ? nested_guarded_ : cache_.guarded_).reset();
        (nested_ ? nested_solver_ : cache_.solver_).reset();
        (nested_ ? nested_initialized_ : cache_.initialized_) = false;
    }

};

// Own every scope opened during a call, including accepted soft preferences.
// This guard is declared before call-local expressions/models, which therefore
// die before cleanup. It must also run on UNSAT, exceptions and early returns.
class HarcZ3SolverCall {
    HarcZ3ContextLease& lease_;
    z3::solver& solver_;
    unsigned base_;
public:
    explicit HarcZ3SolverCall(HarcZ3ContextLease& lease)
        : lease_(lease), solver_(lease.solver()),
          base_(Z3_solver_get_num_scopes(lease.context(), solver_)) {
        solver_.push();
        lease_.commit_static();
    }
    ~HarcZ3SolverCall() noexcept {
        try {
            unsigned current = Z3_solver_get_num_scopes(lease_.context(), solver_);
            if (current > base_) solver_.pop(current - base_);
            else lease_.discard_solver(); // caller corrupted the scope boundary
        } catch (...) {
            lease_.discard_solver();
        }
    }
    HarcZ3SolverCall(const HarcZ3SolverCall&) = delete;
    HarcZ3SolverCall& operator=(const HarcZ3SolverCall&) = delete;
};

inline z3::expr harc_z3_bv_words(
    z3::context& ctx,
    const uint32_t* words,
    size_t word_count,
    unsigned width) {
    z3::expr out = ctx.bv_val((uint64_t)0, width);
    for (size_t i = 0; i < word_count; ++i) {
        if (words[i] == 0) continue;
        z3::expr part = ctx.bv_val((uint64_t)words[i], width);
        if (i != 0) part = z3::shl(part, ctx.bv_val((uint64_t)(i * 32), width));
        out = out | part;
    }
    return out;
}

inline z3::expr harc_z3_bv_value(z3::context& ctx, uint64_t v, unsigned width) {
    uint32_t words[2] = {static_cast<uint32_t>(v), static_cast<uint32_t>(v >> 32)};
    return harc_z3_bv_words(ctx, words, 2, width);
}

inline z3::expr harc_z3_bv_signed_value(z3::context& ctx, int64_t v, unsigned width) {
    // The solver may use an extra sign bit above the 1024-bit value limit.
    if (width > 1024) return z3::sext(ctx.bv_val(v, 64), width - 64);
    uint32_t words[32] = {};
    size_t word_count = (width + 31) / 32;
    if (word_count > 32) word_count = 32;
    uint32_t fill = v < 0 ? 0xffffffffu : 0u;
    for (size_t i = 0; i < word_count; ++i) words[i] = fill;
    uint64_t raw = static_cast<uint64_t>(v);
    if (word_count > 0) words[0] = static_cast<uint32_t>(raw);
    if (word_count > 1) words[1] = static_cast<uint32_t>(raw >> 32);
    unsigned rem = width % 32;
    if (rem != 0 && word_count > 0) words[word_count - 1] &= ((1u << rem) - 1u);
    return harc_z3_bv_words(ctx, words, word_count, width);
}

inline z3::expr harc_z3_bv_value(z3::context& ctx, int64_t v, unsigned width) {
    return harc_z3_bv_signed_value(ctx, v, width);
}

inline z3::expr harc_z3_bv_value(z3::context& ctx, _harc_u128 v, unsigned width) {
    uint32_t words[4] = {
        static_cast<uint32_t>(v),
        static_cast<uint32_t>(v >> 32),
        static_cast<uint32_t>(v >> 64),
        static_cast<uint32_t>(v >> 96),
    };
    return harc_z3_bv_words(ctx, words, 4, width);
}

template<size_t N>
inline z3::expr harc_z3_bv_value(
    z3::context& ctx,
    const harc_rt::HarcWide<N>& v,
    unsigned width) {
    return harc_z3_bv_words(ctx, v.words.data(), v.words.size(), width);
}

inline z3::expr harc_z3_bv_signed_extend(
    z3::context& ctx,
    const z3::expr& value,
    unsigned value_width,
    unsigned solver_width) {
    if (solver_width <= value_width) return value;
    return z3::to_expr(ctx, Z3_mk_sign_ext(ctx, solver_width - value_width, value));
}

template<typename T>
inline z3::expr harc_z3_bv_signed_value(
    z3::context& ctx,
    const T& v,
    unsigned value_width,
    unsigned solver_width) {
    return harc_z3_bv_signed_extend(
        ctx,
        harc_z3_bv_value(ctx, v, value_width),
        value_width,
        solver_width);
}

inline uint64_t harc_z3_bv_low_u64(z3::context& ctx, const z3::expr& value) {
    uint64_t raw = 0;
    z3::expr simplified = value.simplify();
    if (simplified.is_numeral_u64(raw)) return raw;
    const char* bits = Z3_get_numeral_binary_string(ctx, simplified);
    if (!bits) return 0;
    size_t len = 0;
    while (bits[len] != '\0') ++len;
    for (size_t src = 0; src < len && src < 64; ++src) {
        if (bits[len - 1 - src] == '1') raw |= (uint64_t{1} << src);
    }
    return raw;
}

// Retain each candidate only if it has a completion under all hard constraints
// and earlier accepted candidates. Trial frames are always balanced; accepted
// equalities belong to the caller's preference frame. No uniformity guarantee.
inline bool harc_z3_incremental_preferences(
    z3::solver& solver, const z3::expr_vector& preferences, uint64_t iteration) {
    bool rejected = false;
    const unsigned count = preferences.size();
    if (count == 0) return false;
    const unsigned start = iteration % count;
    for (unsigned offset = 0; offset < count; ++offset) {
        const auto candidate = preferences[(start + offset) % count];
        solver.push();
        solver.add(candidate);
        const auto result = solver.check();
        solver.pop();
        if (result == z3::sat) solver.add(candidate);
        else rejected = true; // unknown is never evidence of feasibility
    }
    return rejected;
}

// The caller proves every candidate satisfies its independent field domain,
// then retains the same assertion order as the incremental solver.
inline void harc_z3_assert_preferences(
    z3::solver& solver, const z3::expr_vector& preferences, uint64_t iteration) {
    const unsigned count = preferences.size();
    if (count == 0) return;
    const unsigned start = iteration % count;
    for (unsigned offset = 0; offset < count; ++offset) {
        solver.add(preferences[(start + offset) % count]);
    }
}
