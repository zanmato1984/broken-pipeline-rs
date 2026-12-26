# Changelog

All notable changes to this workspace are recorded here. Both crates share one
version. Releases are tagged on GitHub; neither crate is published to crates.io.

## Unreleased

### Added

- `ChannelLane` and `LaneProgress`: the step rules of `PipeExec` for one lane of a
  channel, with the progress held by the caller. A host that has each batch in its hand
  can offer it to the pipes and take the results back, without a source that waits for
  it, a compiled pipeline or a task group. `PipeExec` steps its lanes through the same
  code.
- `LaneProgress::source_ended`: a host that reads a source through `ChannelLane::pull`
  knows with the last batch that no other follows.
- `TaskContext::with_functions`, for a scheduler whose resumers and awaiters need nothing
  of it, and `Task`, `Continuation` and `TaskGroup::with_static_name`. A host that builds
  a context and groups per request saves the two factories and two copies of each name.

### Changed

- Compiling a pipeline and starting its stages costs less, which matters to a host that
  compiles one per request. A pipeline of one channel and two pipes goes to the heap 12
  times from `Pipeline::new` to its task group, for any number of lanes; it was 24 times,
  and 30 for four lanes. Nothing about when an operator is called, or how often, changes.

## 0.2.0 (2026-12-09)

First tagged on 2026-12-05 at `842df7c`; tagged again on 2026-12-09 to include Arrow 60.2,
the Rust 1.88 minimum and the `RecordBatch` transport tests.

Broken Pipeline lets any host, new or existing, adopt pipelined, non-blocking execution
without reshaping its scheduler, threading model or async model. This release states
that positioning in the documentation, makes the core's `Send + Sync` bounds optional,
and describes `broken-pipeline-schedule` as what it is: a harness that validates the
protocol under four very different host models, not a component to adopt.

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
- The MSRV CI job tested the stable toolchain; it now runs Rust 1.88, the MSRV.
- Every `PipeExec` step cloned the one `Arc` all lanes share (to tag the context with
  the channel's input id), so lanes contended on its reference count and 8 lanes
  moved fewer batches in total than one. The tagged context is now kept per lane and
  channel, and per-lane state is cache-padded: time per batch of a lane stays flat
  from 1 to 8 lanes (`benches/lane_scaling.rs`).
- `run_pipeline` could report a failure that another one caused instead of the root
  cause, when the root cause occurred while the scheduler was still starting its group
  (a large group, or a wrapper that meters `schedule_task_group`). Failures are now
  numbered process-wide the moment their group records them, and the run reports the
  one with the smallest number.
- A resumer callback (`add_callback`) or awaiter callback (`on_ready`) that panicked
  kept the blocked task from ever being woken. Resuming now wakes the awaiters first,
  then runs the callbacks; every callback runs even if one panics, and the first panic
  then reaches the thread that resumed.
- A panic in user code a scheduler runs outside any task step
  (`ScheduleTypes::from_schedule_error`, a `Drop` impl) left the group never
  completing. The group now fails with `ScheduleError::TaskGroupThreadPanicked`, which
  nothing returned before.
- The `TaskGroupHandle::cancel` docs said `wait` then returns `Cancelled` unless a task
  failed. It returns `Finished` when every task instance finishes the step it was in
  and the group has no continuation, as with the C++ schedulers; the docs now say so.
- `cargo doc -p broken-pipeline --no-default-features` failed on the link to
  `traits::arrow`.

### Changed

- Both crates depend on Arrow 60.2 (`arrow-array` and `arrow-schema` `"60.2"`, was
  `"58"`). The Arrow binding's `Batch` and `Error` are Arrow 60's `RecordBatch` and
  `ArrowError`, so a host that uses the binding needs Arrow 60 too.
- The minimum supported Rust version is 1.88 (was 1.85), that of Arrow 60.
- The core's `Send + Sync` bounds (operator traits, `Resumer`, `Awaiter`, the resumer
  and awaiter factories, task and continuation functions, `PipelineTypes::Context`)
  are now `MaybeSend + MaybeSync`. These are `Send` / `Sync` with the new `send`
  feature (on by default) and nothing without it, so a host whose lanes all run on one
  thread can use types that are not `Send`. The feature is global to a build: if any
  crate in the graph enables it (`broken-pipeline-schedule` does), the bounds apply
  everywhere. `ResumerFactory<T>` / `AwaiterFactory<T>` are now
  `Arc<dyn ResumerFactoryFn<T>>` / `Arc<dyn AwaiterFactoryFn<T>>`. Closures coerce as
  before (`Arc::new(|resumers| ...)`), but an existing `Arc<dyn Fn(..) + Send + Sync>`
  value no longer does.
- The README and crate docs state Broken Pipeline's positioning, and describe the
  schedule crate's schedulers and `run_pipeline` as the protocol's validation harness
  instead of ready-made schedulers.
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

- Guides in the core crate's docs (`broken_pipeline::guide`, also under
  `crates/broken-pipeline/docs`): the protocol (terms, contracts between operators,
  runtime and host), adoption (how a host maps its types, scheduler, threads and
  wake-up primitives onto the protocol, with a complete host that runs as a doc test)
  and design (the tradeoffs made on purpose, including the early-termination convention
  for a `LIMIT`, with an example that runs as a doc test).
- The `send` feature, `MaybeSend` / `MaybeSync`, and `task::ResumerFactoryFn` /
  `task::AwaiterFactoryFn`. CI checks the core crate without `send`.
- Tests that prove a `LIMIT` can end a run early by a flag in the host context: with
  several lanes, channels and stages, shared pipes, output in flight, blocked sources
  and source backends. They run on `PipeExec` and on every bundled scheduler, and end
  `Finished` with exactly the limit's rows.
- Deterministic tests for pipes shared by several channels, one rule each: output
  pending in a shared pipe keeps the other channels from feeding it on that lane; a
  shared pipe is drained once per lane, by the last channel to end; an implicit source
  after a shared pipe starts only after every feeding channel, and a pipe spanning
  stages is drained only in the last one.
- `Scheduler` trait implemented by all four schedulers, and
  `TaskGroupHandle::cancel`. Only these schedulers create handles: the trait is for
  choosing among them or wrapping one.
- `run_pipeline`, in the validation harness, runs a whole compiled pipeline: every
  stage, and the frontends and backends of its sources and sink, in order. It reports
  the first failure to occur, recorded the moment a task fails: a failure that one
  causes is not reported instead, even if its group ends sooner. A backend that fails
  cancels the group running at the time; the backends still running are cancelled and
  waited for before it returns.
  `run_pipeline_with` and `CancellationToken` stop a run from another thread (a query
  abort); one token stops every run using it (both sides of a join, say).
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
- Regression tests for Arrow `RecordBatch` transport (`arrow_compat_tests.rs`): nullable
  `Int32` and `Utf8` batches, sliced at nonzero offsets, including an empty slice and
  one whose validity is not byte-aligned, pass through a compiled source, pipe and sink,
  ending with `Finished(Some(batch))` or with a separate `Finished(None)`. The sink gets
  every batch once, in order, as the same `Arc` over the same buffers, with the values
  and null counts of the slice.
