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

    All four implement the `Scheduler` trait (only they can create its
    `TaskGroupHandle`s; a host chooses among them or wraps one). No scheduler polls.
    A failing task cancels its group: sibling task instances, including those blocked
    on an awaiter, are woken and report `Cancelled`. `TaskGroupHandle::cancel` does
    the same on request, and task panics are reported as errors instead of hanging the
    group.
  - `run_pipeline` runs a whole compiled pipeline on any of them

## Quick start

```rust
use broken_pipeline::compile;
use broken_pipeline_schedule::{run_pipeline, AsyncDualPoolScheduler, Scheduler};

// `pipeline` is a broken_pipeline::Pipeline<T> built from your operators, where
// `T: broken_pipeline_schedule::ScheduleTypes`.
let exec = compile(&pipeline, /* dop */ 8)?; // rejects invalid pipelines with a CompileError
let scheduler = AsyncDualPoolScheduler::<T>::new(/* cpu */ 8, /* io */ 2);
let ctx = scheduler.make_task_context(query_context);
let status = run_pipeline(&scheduler, &exec, &ctx)?;
assert!(status.is_finished());
```

`run_pipeline` starts the sink's backend, then runs each stage in order (its sources'
backends start, their frontends run, then the stage's `dop` task instances drive every
channel into the sink), then the sink's frontends (for example building a hash table
from what the sink ingested), and finally waits for the backends. It stops at the
first failure to occur and reports it: the first task to fail, at the moment it fails,
so a failure it causes elsewhere is not reported instead even if that group ends
sooner. A backend that fails while a stage runs cancels that stage (which may be
waiting for the backend's data).
Before returning, it cancels the backends still running and waits for them. Backends
must therefore end on their own: one written as a service that runs until cancelled
keeps a successful run from returning. `run_pipeline_with` takes a
`CancellationToken`, so another thread can stop the run (a query abort, a satisfied
`LIMIT`); one token may stop several runs, such as both sides of a join. A task must
not wait for a group of the `AsyncDualPoolScheduler` that runs it (it would hold a
worker that group may need); such a wait returns `ScheduleError::WaitFromPoolWorker`
instead of deadlocking, and `run_pipeline` called there returns it before starting
anything. A host that wants another policy can schedule the same task groups itself
(`PipelineExec::sink`, `Pipelinexe::source_execs`, `Pipelinexe::pipe_exec`).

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

## Performance

`cargo bench -p broken-pipeline-schedule --no-default-features` measures the cost of a
scheduler round trip (`steps`: 8 task instances x 100k steps returning `Continue`)
and of a one-row batch through `PipeExec` and the scheduler (`pipeline`: an 8-lane
source -> pipe -> sink plan, 100k batches per lane, run with `run_pipeline`). It reports
wall-clock time over all lanes, so parallel schedulers gain from running lanes at once.
On an Apple M4 Max (14 cores):

| Scheduler | ns/step | ns/batch |
|---|---|---|
| `AsyncDualPoolScheduler` (8 CPU, 2 IO threads) | 36 | 56 |
| `ParallelCoroScheduler` | 15 | 20 |
| `NaiveParallelScheduler` | 1 | 14 |
| `SequentialCoroScheduler` | 29 | 45 |

`cargo bench -p broken-pipeline --no-default-features` checks that `PipeExec` scales
with lanes: each lane steps on a thread of its own with clones of one context, and
the time per batch of a lane stays at about 16 ns from 1 to 8 lanes. (Lanes share no
writable state in `PipeExec`; per-lane operator state is the operators' business.)

Numbers vary between runs and machines; treat them as orders of magnitude.

## Notes


- The schedule layer is kept separate from the core crate, mirroring the C++ repository.
- The Rust schedulers reproduce the C++ scheduling semantics (pool routing, yield
  handshake, event-driven wake-ups) with std threads instead of Folly executors or
  C++20 coroutines.
