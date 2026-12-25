#pragma once

#include <array>
#include <cstdlib>
#include <memory>
#include <mutex>
#include <z3++.h>

namespace harc_z3_detail {

class ContextPool {
    std::mutex mutex_;
    std::array<std::unique_ptr<z3::context>, 8> idle_;
    size_t size_ = 0;

public:
    std::unique_ptr<z3::context> acquire() {
        {
            std::lock_guard<std::mutex> lock(mutex_);
            if (size_) return std::move(idle_[--size_]);
        }
        return std::make_unique<z3::context>();
    }

    void release(std::unique_ptr<z3::context> context) noexcept {
        // The bounded pool performs no allocation on release. If acquiring
        // the pool lock fails, let the owning pointer destroy the context.
        try {
            std::lock_guard<std::mutex> lock(mutex_);
            if (size_ < idle_.size()) idle_[size_++] = std::move(context);
        } catch (...) {
        }
    }
};

inline std::shared_ptr<ContextPool> context_pool() {
    const char* enabled = std::getenv("HARC_EXPERIMENTAL_Z3_CONTEXT_POOL");
    if (!enabled || enabled[0] != '1' || enabled[1] != '\0') return {};
    static const auto pool = std::make_shared<ContextPool>();
    return pool;
}

} // namespace harc_z3_detail
