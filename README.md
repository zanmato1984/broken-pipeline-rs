# broken-pipeline-rs

`broken-pipeline-rs` is a native Rust port of the C++
[Broken Pipeline](https://github.com/zanmato1984/broken-pipeline) project: protocols
for batch-at-a-time execution pipelines that are driven without blocking threads.

It keeps the same layering as the C++ tree:

- `broken-pipeline`: the core task/operator/pipeline protocol, pipeline compilation,
  and the `PipeExec` reference runtime.
- `broken-pipeline-schedule`: optional ready-made schedulers.

## Workspace layout

- `crates/broken-pipeline`
  - generic core protocol modeled after the C++ headers (`PipelineTypes` plays the
    role of the C++ `Traits`)
  - pipeline compilation with implicit-source stage splitting; stages are ordered by
    dependency, so an implicit source runs only after its pipe has seen all of its input
    (also when several channels share the pipe). `compile` returns a `CompileError`
    for a pipeline it cannot run: `dop` 0, one source feeding two channels, a pipe
    listed twice in one channel, or channels that share a pipe but not every pipe
    after it
  - pipes shared by several channels keep their per-lane contract: on each lane, a
    channel waits while another has output pending in a shared pipe, and the pipe is
    drained once, after all of its inputs are exhausted
  - operators that break the output protocol panic, or fail the plan with an error if
    the binding defines `PipelineTypes::protocol_error` (the Arrow binding does); an
    operator panic cancels the plan
  - `PipeExec` small-step runtime: every task instance owns its state, so a stage
    runs `dop` task instances truly in parallel
  - Apache Arrow binding under `broken_pipeline::traits::arrow` (feature `arrow`)
- `crates/broken-pipeline-schedule`
  - resumers/awaiters (`callback`, `conditional`, `future`, `coro`, `single-thread`)
  - schedulers:

    | Scheduler | Threads | `TaskHint` / `Yield` | Blocked tasks |
    |---|---|---|---|
    | `AsyncDualPoolScheduler` | shared CPU + IO pools | hint picks the pool; the step after `Yield` runs on IO | re-submitted by the resumer callback |
    | `ParallelCoroScheduler` | per-group pool, `min(tasks, cores)` | ignored | re-queued by the resumer callback |
    | `SequentialCoroScheduler` | one per group | ignored | re-queued by the resumer callback |
    | `NaiveParallelScheduler` | one per task instance | ignored | thread parks until woken |

    All four implement the `Scheduler` trait. No scheduler polls. A failing task
    cancels its group: sibling task instances, including those blocked on an awaiter,
    are woken and report `Cancelled`. `TaskGroupHandle::cancel` does the same on
    request, and task panics are reported as errors instead of hanging the group.

## Quick start

```rust
use broken_pipeline::{compile, TaskGroup};
use broken_pipeline_schedule::{AsyncDualPoolScheduler, Scheduler};

// `pipeline` is a broken_pipeline::Pipeline<T> built from your operators, where
// `T: broken_pipeline_schedule::ScheduleTypes`.
let exec = compile(&pipeline, /* dop */ 8)?; // rejects invalid pipelines with a CompileError
let scheduler = AsyncDualPoolScheduler::<T>::new(/* cpu */ 8, /* io */ 2);
let ctx = scheduler.make_task_context(query_context);
let start = |group: TaskGroup<T>| scheduler.schedule_task_group(group, ctx.clone());

// IO-readiness backends are started ahead of the stages they serve.
let backends: Vec<_> = exec.sink().backend.iter().cloned().map(&start).collect();
for stage in exec.pipelinexes() {
    for source in stage.source_execs() {
        for group in source.frontend {
            start(group).wait()?; // work the source needs before it is called
        }
        // `source.backend`, if any, is started like the sink backend.
    }
    // The stage itself: `dop` task instances driving every channel into the sink.
    assert!(start(stage.pipe_exec().task_group()).wait()?.is_finished());
}
for group in exec.sink().frontend.iter().cloned() {
    start(group).wait()?; // for example, build a hash table from what the sink ingested
}
for backend in backends {
    backend.wait()?;
}
```

A complete, runnable example (operators included) is in the `broken-pipeline` crate
documentation (`cargo doc --open -p broken-pipeline`). The schedule crate's
`union_all` example runs a two-channel pipeline on `AsyncDualPoolScheduler`:

```bash
cargo run -p broken-pipeline-schedule --example union_all --no-default-features
```

See [CHANGELOG.md](CHANGELOG.md) for what changed.

## Features

Both crates enable the `arrow` feature by default. Build without Arrow with
`--no-default-features` if you bring your own `PipelineTypes`.

## Build and test

The minimum supported Rust version is 1.85 (that of the Arrow crates). From the
repository root:

```bash
cargo fmt --all
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace
```

The GitHub Actions workflow runs formatting, clippy (with and without default
features), the tests on Linux and macOS (with and without default features), a build
with the minimum supported Rust version, and `cargo doc` with warnings denied.

## Notes

- The schedule layer is kept separate from the core crate, mirroring the C++ repository.
- The Rust schedulers reproduce the C++ scheduling semantics (pool routing, yield
  handshake, event-driven wake-ups) with std threads instead of Folly executors or
  C++20 coroutines.
