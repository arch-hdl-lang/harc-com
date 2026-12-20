#include "harc_thread_rt.h"
#include <cassert>

static_assert(!std::is_aggregate_v<harc_rt::HarcThread::promise_type>);

// Both workers enter their coroutine before cancellation is published. One
// cancels inside nested synchronous calls, the other polls a cancellation point.
// Neither may bypass the end barrier, even when its coroutine unwinds.
static void inner(harc_rt::FatalFlag& fatal, std::atomic<int>& entered, bool fail) {
    entered.fetch_add(1);
    while (entered.load() != 2) std::this_thread::yield();
    if (fail) fatal = true;
    for (;;) harc_rt::cancellation_point();
}
static void outer(harc_rt::FatalFlag& fatal, std::atomic<int>& entered, bool fail) {
    inner(fatal, entered, fail);
    assert(false && "continued outer helper");
}
static harc_rt::HarcThread actor(harc_rt::ThreadSlot* slot,
                                harc_rt::FatalFlag& fatal,
                                std::atomic<int>& entered, bool fail) {
    co_await harc_rt::wait_cycles(slot, 1);
    outer(fatal, entered, fail);
    assert(false && "continued coroutine");
}
static harc_rt::HarcThread bootstrap_failure(harc_rt::FatalFlag& fatal) {
    fatal = true;
    fatal.check();
    assert(false && "continued bootstrap");
    co_return;
}
static harc_rt::HarcThread completes_normally(harc_rt::ThreadSlot* slot) {
    (void)slot;
    co_return;
}
int main() {
    {
        harc_rt::FatalFlag fatal;
        harc_rt::FatalScope scope(fatal);
        harc_rt::ThreadSlot slot;
        slot.thread = completes_normally(&slot);
        assert(!slot.thread.fatal_aborted());
        harc_rt::ThreadScheduler scheduler;
        scheduler.slots.push_back(&slot);
        scheduler.bootstrap();
        assert(slot.thread.done() && slot.kind == harc_rt::WaitKind::Done);
        assert(!slot.thread.fatal_aborted() && !fatal);
    }
    {
        harc_rt::FatalFlag fatal;
        harc_rt::FatalScope scope(fatal);
        harc_rt::ThreadSlot slot;
        slot.thread = bootstrap_failure(fatal);
        harc_rt::ThreadScheduler scheduler;
        scheduler.slots.push_back(&slot);
        scheduler.bootstrap();
        assert(fatal && slot.thread.done());
        slot.thread.destroy();
    }
    for (int round = 0; round != 100; ++round) {
        harc_rt::FatalFlag fatal;
        harc_rt::FatalScope main_scope(fatal);
        std::atomic<int> entered{0};
        std::atomic<bool> shutdown{false};
        harc_rt::Barrier start(3), end(3);
        harc_rt::ThreadSlot slots[2];
        harc_rt::ThreadScheduler schedulers[2];
        std::thread workers[2];
        for (int i = 0; i != 2; ++i) {
            slots[i].thread = actor(&slots[i], fatal, entered, i == 0);
            schedulers[i].slots.push_back(&slots[i]);
            schedulers[i].bootstrap();
        }
        for (int i = 0; i != 2; ++i) {
            workers[i] = std::thread([&, i] {
                harc_rt::FatalScope scope(fatal);
                for (;;) {
                    start.wait();
                    if (shutdown.load()) break;
                    schedulers[i].tick();
                    end.wait();
                }
            });
        }
        start.wait();
        end.wait();
        assert(fatal);
        shutdown = true;
        start.wait();
        for (auto& w : workers) w.join();
        for (auto& slot : slots) slot.thread.destroy();
    }
    // A later test must not inherit cancellation from the previous scope.
    harc_rt::FatalFlag fresh;
    harc_rt::FatalScope scope(fresh);
    harc_rt::cancellation_point();
}
