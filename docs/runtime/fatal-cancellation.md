# Fatal cancellation (#945)

A fatal raised while a synchronous helper advances simulation unwinds the helper
and its callers. Both emitters check cancellation at clock advancement entry,
after each post-eval service/checker, and after scheduler execution. An
unreachable polling predicate therefore cannot keep the simulation alive.

The per-test `FatalFlag` publishes cancellation atomically. Each executing OS
thread installs a `FatalScope` referring to that flag. Coroutine promises retain
only `HarcFatalAbort`; `resume()` propagates it across nested coroutine
boundaries. Unexpected exceptions retain the previous terminate behavior.

Schedulers consume cancellation at their execution boundary. In `--mt`, an actor worker
still arrives at the end barrier for the active round. The driver checks fatal
before starting workers and after completing their round; it then performs the
existing start-barrier shutdown handshake and joins every worker before ordinary
reporting/finalization. Never add a cancellation check between the driver's
start and end barrier, or let cancellation bypass a worker's end barrier.

Cancellation is cooperative: another worker already executing can run until its
next cancellation checkpoint. This change does not make arbitrary user code
preemptible or make simultaneous DUT access from synchronous worker helpers safe.

Regression commands (from the repository root):

```sh
cargo test --test fatal_cancellation_cpp --test codegen --test tbir --test tbir_lifecycle_ownership
cargo build --bin harc
HARC=target/debug/harc python3 tests/run_fatal_cancellation.py
```

The C++ probe exercises bootstrap cancellation and 100 two-worker cancellation /
shutdown rounds with a deadline. TB-IR retains its deterministic single actor worker; the legacy emitter retains
its per-actor workers. The simulation matrix covers both emitters,
single-thread and `--mt`, nested polling, nested predicate waits with parked
workers, and fatal originating on a worker. It checks actual worker creation and multiple actor schedulers,
normal failure reporting, and absence of continuation markers.
