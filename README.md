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
  - pipeline compilation with implicit-source stage splitting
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
    | `NaiveParallelScheduler` | one per task instance | ignored | thread parks on a condvar |

    No scheduler polls. A failing task stops its siblings, and task panics are
    reported as errors instead of hanging the group.

## Quick start

```rust
use broken_pipeline::compile;
use broken_pipeline_schedule::AsyncDualPoolScheduler;

// `pipeline` is a broken_pipeline::Pipeline<T> built from your operators.
let exec = compile(&pipeline, /* dop */ 8);
let scheduler = AsyncDualPoolScheduler::<T>::new(/* cpu */ 8, /* io */ 2);
for stage in exec.pipelinexes() {
    let status = scheduler.schedule_and_wait(stage.pipe_exec().task_group(), context)?;
    assert!(status.is_finished());
}
```

A complete, runnable example (operators included) is in the `broken-pipeline` crate
documentation (`cargo doc --open -p broken-pipeline`).

## Features

Both crates enable the `arrow` feature by default. Build without Arrow with
`--no-default-features` if you bring your own `PipelineTypes`.

## Build and test

From the repository root:

```bash
cargo fmt --all
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace
```

The GitHub Actions workflow runs formatting, clippy (with and without default
features), the tests, and `cargo doc` with warnings denied.

## Notes

- The schedule layer is kept separate from the core crate, mirroring the C++ repository.
- The Rust schedulers reproduce the C++ scheduling semantics (pool routing, yield
  handshake, event-driven wake-ups) with std threads instead of Folly executors or
  C++20 coroutines.
