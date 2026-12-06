# Design guide

Broken Pipeline makes a few choices that can look like gaps at first. Each follows from
the same goal: a host, new or existing, must be able to adopt the protocol without
reshaping its scheduler, its threads or its async model. This guide explains those
choices and what they cost.

## The level of abstraction

The protocol could have been simpler to read if it had picked a thread pool, an async
runtime or an error type. Each such pick would also have been a requirement on the
host: a host with a different pool, a different async model or its own error type
would have had to change them, or wrap the whole engine around them.

Instead, every point where a host already has an opinion is an interface:

- data, errors and query state: `PipelineTypes`;
- the unit of scheduling: `TaskGroup`, `Task`, `Continuation` and `TaskStatus`;
- waiting and waking: `Resumer` and `Awaiter`, made by factories the host provides;
- routing hints: `TaskHint`, which the protocol carries but never acts on.

The cost is real: there are more concepts to learn, a host writes some glue (its
factories and the loop that drives task groups), and calls go through trait objects.
The benefit is that nothing in the protocol needs the host to give up something it
already has.

## Small steps instead of blocking calls

An operator call does a bounded amount of work and returns. It never waits: when it
cannot make progress it returns `Blocked` with a resumer, and the task returns
`Blocked` to whoever drives it. The thread that ran the step is free again when the
step returns, so the host decides what to do with it.

## No `Future`, no `Waker`

The core does not build on `Future` and `Waker`. A `Resumer` has two operations
(`resume`, `is_resumed`) and an `Awaiter` has none the protocol uses; the host creates
both.

A host built on an async runtime maps a resumer onto its waker and runs task steps
inside its own futures. A host built on threads maps a resumer onto a condition
variable. A host built on callbacks resubmits the task when the resumer fires. Had the
protocol been built on futures, every host would have had to adopt their polling
contract and an executor model, and a host built on threads would have had to fake one.

## `Send` and `Sync` are a default, not a requirement

With the default `send` feature, operators, resumers, awaiters, task functions and the
query context are `Send + Sync`, so a host can run lanes on any thread. A host that runs
everything on one thread can turn the feature off (`default-features = false`) and use
`Rc`, `RefCell` and other single-threaded types in its operators. The feature is global
to a build: if any crate in the build enables it, the bounds apply everywhere.

## Lanes and a fixed DOP

Operators keep their state per lane, indexed by `ThreadId`, and the number of lanes
(the DOP) is fixed when a pipeline is compiled.

- Per-lane state is never touched by two threads at once, because the runtime never
  calls one lane concurrently.
- A fixed DOP lets an operator size its per-lane state once, and lets a sink's frontend
  merge exactly `dop` partial results.
- A lane is a logical identity, not an OS thread. A host may run eight lanes on two
  threads, or move a lane between threads between steps.

The tradeoff is that parallelism does not change while a stage runs; to run a stage at
another DOP, a host compiles the pipeline again.

## Stages, frontends and backends

A pipeline is split into stages only where a pipe returns an implicit source, and the
stages are ordered by data dependency. Within a stage, every lane runs every channel
into one sink.

Work that does not fit the per-lane streaming path is handed to the host as task groups
instead of being run by the runtime: a source's frontend (before the stage), a sink's
frontend (after it) and backends (alongside it, usually IO). The runtime does not run
these itself because they are where hosts differ most: how much parallelism they get,
which pool they run on, and whether IO is a blocking thread or a completion callback.

## No orchestration across pipelines

The protocol orders the stages of one pipeline and stops there. Which pipelines run in
what order, how a join's build side relates to its probe side, how memory is shared
and when a query is done are host policy. `SinkOperator::implicit_source` is the hook
for chaining a sink's output into a later pipeline; the host decides when to call it.

## Early termination

The protocol has no way for a pipe or sink to end its upstream: `Finished` from a pipe
or sink is a protocol violation. Building that in would mean a downstream operator
reaching back into its sources and into stages that are already running, which is hard
to make composable with shared pipes, drains and blocked operators.

A host can still stop early, such as for a `LIMIT`, with a convention that uses only
what the protocol already has:

1. When the limiting pipe has seen enough input, it sets a "no more input needed" flag
   in host-provided context and emits its last batch normally.
2. Every source that feeds that pipe checks the flag on its next call and returns
   `Finished`.
3. Drains then run as usual, the stage finishes, and the run ends `Finished`, not
   `Cancelled`.

Caveats:

- **Scope the flag** to the sources that feed the limiting pipe, not to the whole
  query: every one of them, including an implicit source of an earlier stage's pipe
  that feeds it, and no other. In a stage with several channels, only the channels
  that feed the pipe stop; the others run to their end. For a shared pipe, every
  source that feeds it checks the flag.
- **Backends check too.** A host waits for source backends before it considers a
  pipeline finished, so a backend that keeps producing for a stopped source has to
  check the flag and end.
- **A blocked source sees the flag only after it is resumed.** Whatever ends its wait
  has to resume it: a backend that stops on the flag wakes the lanes waiting on it.
- **Check the flag atomically with the wait.** A source that waits on a backend must
  check the flag and register its resumer under the same lock that the backend stops
  under. Otherwise a lane can block just after the backend stopped, and nothing ever
  wakes it.
- **In-flight batches are dropped by the pipe.** Batches already on their way (output
  pending after `SourcePipeHasMore` upstream, a drain's tail) still arrive. The
  limiting pipe keeps taking them and drops them; it never returns `Finished`.

Stopping a whole run from outside, such as for a query abort, is a different thing:
the host cancels the run, and it ends `Cancelled`.

```rust
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use broken_pipeline::{
    compile, BpResult, OpOutput, PipeOperator, Pipeline, PipelineChannel, PipelineTypes,
    SinkOperator, SourceOperator, TaskContext, ThreadId,
};

/// Host-provided query context, with the flag of the one limiting pipe.
#[derive(Default)]
struct Query {
    enough: AtomicBool,
}

struct Types;
impl PipelineTypes for Types {
    type Batch = Vec<u64>;
    type Error = String;
    type Context = Query;
}

/// An endless source: ten rows per call on every lane, until the flag is set.
struct Numbers {
    next: Vec<Mutex<u64>>,
}

impl SourceOperator<Types> for Numbers {
    fn name(&self) -> &str {
        "Numbers"
    }

    fn source(
        &self,
        ctx: &TaskContext<Types>,
        lane: ThreadId,
    ) -> BpResult<OpOutput<Vec<u64>>, Types> {
        if ctx.context().enough.load(Ordering::Acquire) {
            return Ok(OpOutput::Finished(None));
        }
        let mut next = self.next[lane].lock().unwrap();
        let batch = (*next..*next + 10).collect();
        *next += 10;
        Ok(OpOutput::SourcePipeHasMore(batch))
    }
}

/// Passes `remaining` rows across all lanes, then sets the flag and drops the rest.
struct Limit {
    remaining: Mutex<usize>,
}

impl PipeOperator<Types> for Limit {
    fn name(&self) -> &str {
        "Limit"
    }

    fn pipe(
        &self,
        ctx: &TaskContext<Types>,
        _: ThreadId,
        input: Option<Vec<u64>>,
    ) -> BpResult<OpOutput<Vec<u64>>, Types> {
        let Some(mut batch) = input else {
            return Ok(OpOutput::PipeSinkNeedsMore);
        };
        let mut remaining = self.remaining.lock().unwrap();
        if *remaining == 0 {
            return Ok(OpOutput::PipeSinkNeedsMore); // in flight: dropped
        }
        batch.truncate(*remaining);
        *remaining -= batch.len();
        if *remaining == 0 {
            ctx.context().enough.store(true, Ordering::Release);
        }
        Ok(OpOutput::PipeEven(batch)) // the last batch goes out normally
    }
}

#[derive(Default)]
struct CountRows(AtomicUsize);

impl SinkOperator<Types> for CountRows {
    fn name(&self) -> &str {
        "CountRows"
    }

    fn sink(
        &self,
        _: &TaskContext<Types>,
        _: ThreadId,
        input: Option<Vec<u64>>,
    ) -> BpResult<OpOutput<Vec<u64>>, Types> {
        self.0.fetch_add(input.map_or(0, |batch| batch.len()), Ordering::SeqCst);
        Ok(OpOutput::PipeSinkNeedsMore)
    }
}

let dop = 2;
let source = Arc::new(Numbers {
    next: (0..dop).map(|_| Mutex::new(0)).collect(),
});
let limit = Arc::new(Limit {
    remaining: Mutex::new(25),
});
let sink = Arc::new(CountRows::default());
let channel = PipelineChannel::new(source, vec![limit]);
let pipeline = Pipeline::<Types>::new("limit", vec![channel], sink.clone());
let stage = compile(&pipeline, dop).unwrap().pipelinexes()[0].pipe_exec();

// Nothing here blocks, so the factories are never used.
let ctx = TaskContext::<Types>::new(
    Query::default(),
    Arc::new(|| Err("no blocking".to_string())),
    Arc::new(|_| Err("no blocking".to_string())),
);

// A scheduler would do this: step every lane until each one finishes.
let mut finished = vec![false; dop];
while finished.contains(&false) {
    for lane in 0..dop {
        if !finished[lane] {
            let status = stage.step(&ctx, lane).unwrap();
            assert!(!status.is_cancelled());
            finished[lane] = status.is_finished();
        }
    }
}
assert_eq!(sink.0.load(Ordering::SeqCst), 25);
```

This is a choice of composability over convenience, not a missing capability. The
tests in `tests/early_termination_tests.rs` of both crates show the convention working
at several DOPs, with several channels, with shared pipes, with backends and with
blocked sources.

## A reference runtime and a validation harness

This crate ships one reference runtime, `PipeExec`. The C++ implementation has two
(a state machine and a coroutine one) and holds them to identical behavior; this crate
is held to the same tests, ported.

The `broken-pipeline-schedule` crate runs the protocol under four very different host
models: shared CPU and IO pools, one thread per lane, coroutine-style tasks on a pool
per group, and a single-threaded engine driven by whichever thread waits. It exists to
validate the protocol, not as a component to adopt.
