# Changelog

All notable changes to this workspace are recorded here. Both crates share one
version. Releases are tagged on GitHub; neither crate is published to crates.io.

## 0.2.0 (2026-12-05)

### Fixed

- `PipeExec` ran every task instance of a stage under one lock, so a stage with
  `dop = N` executed serially. Each task instance now owns its state.
- Every scheduler ran all task instances of a group on one thread and polled blocked
  tasks. The schedulers now use real thread pools and event-driven wake-ups;
  `AsyncDualPoolScheduler` honors its pool sizes, `TaskHint` and `Yield`.
- A task that failed while a sibling was blocked hung the group forever, and a task
  blocked on an awaiter that never fired leaked its whole group. Cancellation now
  wakes blocked task instances, and finished, failed and cancelled groups are freed.
- `compile` placed stages wrongly when channels share a pipe, so an implicit source
  could run before its pipe had seen all of its input. Stages are now ordered by
  dependency.
- A pipe shared by several channels could be fed while it still had output pending
  for another channel, and was drained once per channel, before the other channels
  were done. The runtime now keeps the pipe's per-lane contract (see `PipeExec`).
- A pipe after a pipe with an implicit source runs in several stages, and was
  drained in each of them, then fed again after its drain. It is now drained once,
  in the last stage it runs in (`Pipelinexe::drains`).
- `compile` accepted an implicit source that was also another channel's source, or
  that two pipes returned.
- `compile` silently dropped all but the first of several channels sharing a source.
- Channels in stages built from implicit sources reported the wrong input id.
- A blocked task waited on the same resumer more than once when several channels
  blocked on it.
- The MSRV CI job tested the stable toolchain; it now runs Rust 1.85.
- Every `PipeExec` step cloned the one `Arc` all lanes share (to tag the context with
  the channel's input id), so lanes contended on its reference count and 8 lanes
  moved fewer batches in total than one. The tagged context is now kept per lane and
  channel, and per-lane state is cache-padded: time per batch of a lane stays flat
  from 1 to 8 lanes (`benches/lane_scaling.rs`).

### Changed

- `compile` returns `Result<PipelineExec, CompileError>` and rejects a pipeline it
  cannot run: `dop` 0, one source feeding two channels, a pipe listed twice in one
  channel, or channels that share a pipe but not every pipe after it.
- The Apache Arrow binding is behind the default `arrow` feature.
- Dropping a `TaskGroupHandle` cancels its group; call `wait` or `detach`.
- A task group reports the error of the first task to fail.
- An operator output that breaks the protocol fails the plan with
  `PipelineTypes::protocol_error` if the binding defines it (the Arrow binding does),
  and panics otherwise. An operator panic cancels the plan.
- Status logging in the schedulers is opt-in (`with_status_log`).
- `AsyncDualPoolScheduler` runs up to 16 consecutive `Continue` steps of a task in
  place before re-submitting it (a step on the IO pool after a `Yield` never does),
  which cut its per-step overhead about fivefold in the benchmark.
- `ScheduleError` is `#[non_exhaustive]`.

### Added

- `Scheduler` trait implemented by all four schedulers, and
  `TaskGroupHandle::cancel`. Only these schedulers create handles: the trait is for
  choosing among them or wrapping one.
- `run_pipeline` runs a whole compiled pipeline: every stage, and the frontends and
  backends of its sources and sink, in order. It reports the first failure to occur,
  recorded the moment a task fails: a failure that one causes is not reported instead,
  even if its group ends sooner. A backend that fails cancels the group running at the
  time; the backends still running are cancelled and waited for before it returns.
  `run_pipeline_with` and `CancellationToken` stop a run from another thread; one
  token stops every run using it (both sides of a join, say).
- A task of an `AsyncDualPoolScheduler` that waits for another group of the same
  scheduler gets `ScheduleError::WaitFromPoolWorker` instead of deadlocking once
  every worker waits; `run_pipeline` called there returns it before starting anything
  (`Scheduler::is_worker_thread`).
- `TaskHint::cpu()` and `TaskHint::io()`; `Display` for `TaskStatus`; `Debug` for
  every public type.
- API documentation for every public item, a runnable crate-level example, the
  `union_all` example of the schedule crate, and a std-only scheduler benchmark
  (`cargo bench`).
- Tests ported from the C++ protocol matrix, scheduler behavior and stress tests,
  and a CI matrix over Linux and macOS, both feature sets, clippy, rustdoc and the
  MSRV.
- Randomized tests (`tests/randomized_tests.rs` of the schedule crate): random
  topologies whose operators check their per-lane contract on every call, run on
  every scheduler plainly, with an injected failure and with a token cancel; and
  `run_pipeline_with` with frontends, feeding backends, random failures and cancels.
  `BP_RANDOMIZED_SEEDS` runs more seeds.
- The docs state that a backend must end on its own (`run_pipeline` waits for it).
