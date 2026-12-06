# broken-pipeline-rs

Broken Pipeline is a protocol for batch-at-a-time execution pipelines that are driven
without blocking threads. Operators (sources, pipes, sinks) and the scheduler that runs
them talk only through this protocol. This workspace is its Rust implementation; the
C++ implementation is [broken-pipeline](https://github.com/zanmato1984/broken-pipeline).

See [CHANGELOG.md](CHANGELOG.md) for what changed.

## Positioning

Broken Pipeline exists so that any host can adopt pipelined, non-blocking execution
without major surgery, whether it is a new project or an existing engine being
retrofitted.

A host already has a scheduler, a threading model and an async model, and usually has
good reasons for each. Broken Pipeline respects them and assumes as little about them as
it can:

- It does not own threads, pools or an async runtime, and does not build on `Future`.
- It does not decide when, where or on which thread a step runs.
- It does not decide how a blocked task waits or how it is woken.
- It does not touch batches, errors or results: their types are the host's.

The price is a high level of abstraction. Where a library would normally pick an
implementation, Broken Pipeline defines an interface and lets the host plug in what it
has. This is deliberate: every assumption the protocol made would be one more thing a
host might have to change to adopt it.

## Goals

- Define a small, explicit protocol between operators, a pipeline runtime and a
  scheduler.
- Make operator execution small-step and resumable, so no thread ever blocks inside an
  operator.
- Stay independent of any data structure library, scheduler or async runtime.
- Let operators written once run unchanged under any host that follows the protocol.

## What the host provides

- **`PipelineTypes`**: its batch, error and query-context types.
- **A way to drive task groups**: run each task instance until it finishes, and act on
  what it returns (`Continue`, `Blocked`, `Yield`, `Finished`, `Cancelled`).
- **Resumer and awaiter factories**: its own wake-up primitive, wrapped as a `Resumer`,
  and its own way to wait for one, wrapped as an `Awaiter`.
- **Orchestration**: which task groups run in what order, and how several pipelines
  relate to each other.

What Broken Pipeline leaves to the host on purpose: the scheduler, threads, the async
runtime, and orchestration across pipelines.

## Non-goals

- Concrete operators.
- A scheduler, thread pool or async runtime in the core.
- Orchestration across pipelines. The protocol orders the stages of one pipeline; how
  pipelines depend on each other is host policy.
- Early termination inside the protocol: a pipe or sink cannot end its upstream. A host
  can still stop early by a convention described in the design guide.

## Documentation

The guides are part of the core crate's API documentation (`cargo doc --open -p
broken-pipeline`, module `broken_pipeline::guide`), and their examples are compiled and
run as doc tests. The same text is in [crates/broken-pipeline/docs](crates/broken-pipeline/docs):

- [protocol.md](crates/broken-pipeline/docs/protocol.md): terms, the task and operator
  protocols, stages and shared pipes, the reference runtime, and the contracts between
  operators, runtime and host.
- [adoption.md](crates/broken-pipeline/docs/adoption.md): how a host maps its types,
  scheduler, threads and wake-up primitives onto the protocol, what it must guarantee,
  and a complete host in about 200 lines.
- [design.md](crates/broken-pipeline/docs/design.md): the tradeoffs made on purpose,
  including the convention for early termination (a `LIMIT`), with an example.

## Workspace layout

- `crates/broken-pipeline`: the protocol.
  - `PipelineTypes` binds the protocol to the host's batch, error and context types.
  - The task protocol (`Task`, `TaskGroup`, `TaskStatus`, `Resumer`, `Awaiter`) and the
    operator protocol (`SourceOperator`, `PipeOperator`, `SinkOperator`, `OpOutput`).
  - `compile` splits a pipeline into stages at implicit sources and orders them by
    dependency. It returns a `CompileError` for a pipeline it cannot run.
  - `PipeExec`, the reference small-step runtime: every task instance owns its state,
    so a stage runs `dop` lanes truly in parallel. Pipes shared by several channels keep
    their per-lane contract.
  - An Apache Arrow binding under `broken_pipeline::traits::arrow` (feature `arrow`).
- `crates/broken-pipeline-schedule`: the protocol's validation harness (see
  [Protocol validation](#protocol-validation)).

## A first look

A host compiles a pipeline and drives each stage's task group with its own scheduler.
The smallest possible host steps the lanes itself:

```rust
let exec = broken_pipeline::compile(&pipeline, /* dop */ 1)?;
let stage = exec.pipelinexes()[0].pipe_exec();
while !stage.step(&ctx, /* lane */ 0)?.is_finished() {}
```

The crate documentation has this example complete, with operators; the adoption guide
has a complete host with threads, blocking and wake-ups.

## Protocol validation

`broken-pipeline-schedule` runs the protocol under four host models that have little in
common, to check that it works whatever the host looks like. **It exists to validate
the protocol, not as a component to adopt.** Its schedulers are also worked mappings of
the protocol onto those models, for reference.

| Scheduler | Host model | `TaskHint` / `Yield` | Blocked tasks |
|---|---|---|---|
| `AsyncDualPoolScheduler` | shared CPU + IO pools | hint picks the pool; the step after `Yield` runs on IO | re-submitted by the resumer callback |
| `ParallelCoroScheduler` | per-group pool, `min(tasks, cores)` | ignored | re-queued by the resumer callback |
| `SequentialCoroScheduler` | one thread per group | ignored | re-queued by the resumer callback |
| `NaiveParallelScheduler` | one thread per task instance | ignored | thread parks until woken |

All four implement the `Scheduler` trait and give a task group the same semantics, so
the tests can hold them to one standard:

- A failing task cancels its group: sibling task instances, including those blocked on
  an awaiter, are woken and report `Cancelled`.
- `TaskGroupHandle::cancel` does the same on request.
- A panic, in a task or in user code a scheduler runs for it, is reported as an error
  instead of hanging the group.

`run_pipeline` runs a whole compiled pipeline on any of them, in protocol order:

- the sink's backend starts;
- each stage runs in order: its sources' backends start, their frontends run, then the
  stage's `dop` task instances drive every channel into the sink;
- the sink's frontends run, and the backends are waited for.

It stops at the first failure to occur and reports it: the first task to fail, at the
moment it fails, so a failure it causes elsewhere is not reported instead, even if that
group ends sooner or the first failure occurred while the scheduler was still starting
its group. A backend that fails while a stage runs cancels that stage. Before
returning, it cancels the backends still running and waits for them.

`run_pipeline_with` takes a `CancellationToken`, so another thread can stop the run (a
query abort); one token may stop several runs. For stopping early because the result
is complete, use the early-termination convention instead, which ends the run
`Finished`. A task must not wait for a group of the `AsyncDualPoolScheduler` that runs
it; such a wait returns `ScheduleError::WaitFromPoolWorker` instead of deadlocking.

The schedule crate's `union_all` example runs a two-channel pipeline:

```bash
cargo run -p broken-pipeline-schedule --example union_all --no-default-features
```

## Features

- `arrow` (both crates, on by default): the Apache Arrow binding. Build without Arrow
  with `--no-default-features` if you bring your own `PipelineTypes`.
- `send` (`broken-pipeline`, on by default): operators, resumers, awaiters, their
  factories, task and continuation functions and the query context must be
  `Send + Sync`, so a host can run lanes on any thread. The bounds are spelled
  `MaybeSend + MaybeSync`. A host that runs every lane on one thread can turn the
  feature off (`default-features = false`) and use types that hold an `Rc` or a `Cell`;
  `PipeExec`, `TaskContext`, `Task` and the shared handles are then not `Send` either,
  and clippy's `arc_with_non_send_sync` lint fires where such values go into the API's
  `Arc` handles (allow it).

  The feature is global to a build: if any crate in the dependency graph enables it,
  the bounds apply everywhere. `broken-pipeline-schedule` always enables it, because
  its schedulers are multi-threaded, so every workspace build of this repository has it
  on. Check the core on its own with `cargo test -p broken-pipeline
  --no-default-features`.

## Build and test

The minimum supported Rust version is 1.85 (that of the Arrow crates). From the
repository root:

```bash
cargo fmt --all
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace
cargo test -p broken-pipeline --no-default-features
```

The GitHub Actions workflow runs formatting, clippy (with and without default
features), the tests on Linux and macOS (with and without default features), the core
crate's tests, clippy and docs without the `send` feature, a build with the minimum
supported Rust version, and `cargo doc` with warnings denied.

## Performance

`cargo bench -p broken-pipeline --no-default-features --features send` checks that
`PipeExec` scales with lanes: each lane steps on a thread of its own with clones of one
context, and the time per batch of a lane stays at about 16 ns from 1 to 8 lanes. (Lanes
share no writable state in `PipeExec`; per-lane operator state is the operators'
business.)

`cargo bench -p broken-pipeline-schedule --no-default-features` measures the validation
schedulers: the cost of a scheduler round trip (`steps`: 8 task instances x 100k steps
returning `Continue`) and of a one-row batch through `PipeExec` and the scheduler
(`pipeline`: an 8-lane source -> pipe -> sink plan, 100k batches per lane, run with
`run_pipeline`). It reports wall-clock time over all lanes, so parallel schedulers gain
from running lanes at once. On an Apple M4 Max (14 cores):

| Scheduler | ns/step | ns/batch |
|---|---|---|
| `AsyncDualPoolScheduler` (8 CPU, 2 IO threads) | 36 | 56 |
| `ParallelCoroScheduler` | 15 | 20 |
| `NaiveParallelScheduler` | 1 | 14 |
| `SequentialCoroScheduler` | 29 | 45 |

How much of that a real host pays depends on its own scheduler, not on these. Numbers
vary between runs and machines; treat them as orders of magnitude.
