# Adoption guide

This guide is for a host, a new engine or an existing one, that wants to run its
operators through Broken Pipeline. It says what the host maps onto the protocol and
what the host must guarantee, and ends with a complete host written against the
protocol alone. The terms are defined in the protocol guide (`guide::protocol`).

The host keeps its own scheduler, threads, async model and types. Adopting the protocol
means writing a thin layer between them and the protocol, not replacing them.

## 1. Types: `PipelineTypes`

Implement `PipelineTypes` for a marker type that names the host's own batch type, its
error type and its query-level context type. The protocol never looks inside batches or
errors; it only moves them.

Implement `PipelineTypes::protocol_error` so an operator that breaks the protocol fails
its plan with the host's own error instead of panicking.

Query-level state (the query's memory budget, its configuration, flags shared by its
operators) goes into `PipelineTypes::Context`. Operators reach it through
`TaskContext::context`.

## 2. Scheduling: task groups

Everything the host runs is a `TaskGroup`: `num_tasks` instances of one `Task` plus an
optional `Continuation`. The host's scheduler, whatever it is, drives them:

- Call `task.run(ctx, task_id)` for each task instance, and react to what it returns:
  - `Continue`: call it again, now or later. A host may run a few steps in place before
    going back to its queue.
  - `Blocked(awaiter)`: do not call it again until the awaiter says so (section 4).
  - `Yield`: the next step is a long synchronous one. A host with separate pools can
    run that step on its IO pool, then move the task back.
  - `Finished`: this instance is done.
  - `Cancelled`, or an error: the instance is done; the host decides what the group's
    result is.
- After every instance has finished, run the continuation the same way, if there is
  one.
- Use `TaskHint` (CPU or IO) to route tasks if the host has more than one pool.

A host that already has a task abstraction usually wraps one task instance as one of
its own tasks, and the group as a set of them with a join.

## 3. Threads: lanes and DOP

Pick the DOP when compiling: `compile(&pipeline, dop)`. Every stage then runs as a task
group of `dop` instances, and instance `i` is lane `i`.

A lane is not a thread. The host decides how lanes map onto its threads: one thread per
lane, a fixed pool shared by every lane of every query, one thread that interleaves all
lanes, or tasks of an async runtime. The only rule is that one lane never runs on two
threads at once.

A host that runs everything on one thread can build the core without the default
`send` feature; operators, contexts and the host's resumers then need not be `Send` or
`Sync`.

## 4. Waiting and waking: resumers and awaiters

The host provides two factories in the `TaskContext`:

- the resumer factory returns a new `Resumer`. It wraps whatever the host wakes things
  with: a flag and a condition variable, a callback that resubmits the task, the waker
  of an async runtime;
- the awaiter factory, given the resumers of a blocked lane, returns an `Awaiter`. It
  wraps whatever the host waits with.

When a task returns `Blocked(awaiter)`, the host recovers its own awaiter type with
`Awaiter::as_any` and waits on it in its own way. When any one of the resumers is
resumed, the host runs the task again.

Requirements:

- `Resumer::resume` may be called from any thread, more than once, and before the task
  has even returned `Blocked`. It must not be lost in any of those cases.
- The awaiter must release the task when **any** of its resumers is resumed, not all
  of them. Releasing it early is harmless: the task finds no channel ready and returns
  `Blocked` again.

## 5. Operators

Implement `SourceOperator`, `PipeOperator` and `SinkOperator` for the host's operators,
or adapt existing ones:

- Keep state per lane, indexed by `ThreadId`. Different lanes call an operator at the
  same time; one lane never does.
- Do a bounded amount of work per call. Where an existing operator would block a thread
  (waiting for IO, for memory, for a downstream consumer), return `Blocked(resumer)`
  with a resumer from `TaskContext::make_resumer`, and resume it from wherever the wait
  used to end.
- Before a long synchronous step (spilling, a large sort), return `PipeYield`; do the
  step on the next call and return `PipeYieldBack`.
- Put work that is not per-lane streaming into task groups: preparation into a source's
  `frontend`, post-processing into a sink's `frontend`, IO into backends.
- For a phase that produces output only after all input (such as unmatched rows after a
  join probe), return an implicit source from the pipe.

## 6. Running a pipeline

Build a `Pipeline`, compile it, and run its task groups in this order:

1. Start the sink's backend, if any (`PipelineExec::sink`).
2. For each stage, in the order `compile` returned them (`PipelineExec::pipelinexes`):
   1. start its sources' backends (`Pipelinexe::source_execs`);
   2. run its sources' frontends;
   3. run the stage: `Pipelinexe::pipe_exec().task_group()`;
   4. wait for the sources' backends.
3. Run the sink's frontends.
4. Wait for the sink's backend.

What runs in parallel, on which pools and with which priority is the host's choice. A
host that runs several pipelines of one query decides their order itself.

## 7. Failure and cancellation

- An operator error cancels the plan: the task instance that saw it returns the error,
  and the other instances of that stage return `Cancelled`. Typically the group fails
  with the first error.
- A sibling blocked on a resumer that only the failed instance would have resumed does
  not wake up by itself. When one instance of a group fails, the host should wake the
  blocked siblings so they see the cancellation, and stop scheduling the group.
- To stop a run from outside (a query abort), the host stops scheduling its task groups
  and wakes blocked ones. For stopping early because the result is already complete,
  such as for a `LIMIT`, see the design guide (`guide::design`).
- Backends must end on their own once their work is done. A host that waits for
  backends would wait forever for one written as a service that runs until cancelled.

## What the host must guarantee

- One task instance never runs concurrently with itself.
- Each task instance runs until it returns `Finished`, `Cancelled` or an error; the
  continuation runs after every instance finished.
- A blocked task runs again once any of its resumers is resumed; no wake-up is lost.
- Task groups run in the order of section 6.
- The task group of a `PipeExec` is scheduled once: groups from one `PipeExec` (and its
  clones) share its state. Call `Pipelinexe::pipe_exec` again for a fresh run.

## A complete host

The host below runs one thread per lane, wakes blocked lanes with a condition variable,
and runs task groups in the order of section 6. Its source "does IO" on another thread
and blocks until it completes, without blocking the lane's thread inside the operator.
It leaves out what a real host adds: pools, cancelling the other groups when one fails,
and waking blocked siblings (section 7).

```rust
use std::any::Any;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;

use broken_pipeline::{
    compile, Awaiter, BpResult, OpOutput, Pipeline, PipelineChannel, PipelineExec,
    PipelineTypes, Resumer, SharedAwaiter, SharedResumer, SinkOperator, SourceOperator,
    TaskContext, TaskGroup, TaskStatus, ThreadId,
};

// 1. Types.
struct Types;
impl PipelineTypes for Types {
    type Batch = i64;
    type Error = String;
    type Context = ();
}

// 4. Waking: the host's own primitive, a flag and a condition variable.
#[derive(Default)]
struct Signal {
    ready: Mutex<bool>,
    cv: Condvar,
}

impl Signal {
    fn set(&self) {
        *self.ready.lock().unwrap() = true;
        self.cv.notify_all();
    }

    fn wait(&self) {
        let mut ready = self.ready.lock().unwrap();
        while !*ready {
            ready = self.cv.wait(ready).unwrap();
        }
    }
}

/// Resumed once; wakes every awaiter registered on it, now or later.
#[derive(Default)]
struct HostResumer {
    state: Mutex<(bool, Vec<Arc<Signal>>)>,
}

impl Resumer for HostResumer {
    fn resume(&self) {
        let waiting = {
            let mut state = self.state.lock().unwrap();
            state.0 = true;
            std::mem::take(&mut state.1)
        };
        for signal in waiting {
            signal.set();
        }
    }

    fn is_resumed(&self) -> bool {
        self.state.lock().unwrap().0
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

struct HostAwaiter(Arc<Signal>);

impl Awaiter for HostAwaiter {
    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Released as soon as any of the resumers is resumed, including one resumed already.
fn make_awaiter(resumers: Vec<SharedResumer>) -> Result<SharedAwaiter, String> {
    let signal = Arc::new(Signal::default());
    for resumer in &resumers {
        let resumer = resumer
            .as_any()
            .downcast_ref::<HostResumer>()
            .ok_or("not a host resumer")?;
        let mut state = resumer.state.lock().unwrap();
        if state.0 {
            signal.set();
        } else {
            state.1.push(Arc::clone(&signal));
        }
    }
    Ok(Arc::new(HostAwaiter(signal)))
}

// 2 and 3. Scheduling: one thread per lane. Running lanes on threads of their own
// needs the `send` feature, which is on by default.
#[cfg(feature = "send")]
fn run_group<T: PipelineTypes>(
    group: &TaskGroup<T>,
    ctx: &TaskContext<T>,
) -> BpResult<TaskStatus, T>
where
    T::Error: Send,
{
    let run_lane = |task_id| loop {
        match group.task().run(ctx, task_id)? {
            TaskStatus::Continue | TaskStatus::Yield => {}
            TaskStatus::Blocked(awaiter) => {
                let awaiter = awaiter.as_any().downcast_ref::<HostAwaiter>().unwrap();
                awaiter.0.wait();
            }
            done => return Ok(done),
        }
    };
    let lanes: Vec<BpResult<TaskStatus, T>> = thread::scope(|scope| {
        let lanes: Vec<_> = (0..group.num_tasks())
            .map(|task_id| scope.spawn(move || run_lane(task_id)))
            .collect();
        lanes.into_iter().map(|lane| lane.join().unwrap()).collect()
    });
    for lane in lanes {
        if lane?.is_cancelled() {
            return Ok(TaskStatus::Cancelled);
        }
    }
    match group.continuation() {
        None => Ok(TaskStatus::Finished),
        Some(continuation) => loop {
            match continuation.run(ctx)? {
                TaskStatus::Continue | TaskStatus::Yield => {}
                TaskStatus::Blocked(awaiter) => {
                    let awaiter = awaiter.as_any().downcast_ref::<HostAwaiter>().unwrap();
                    awaiter.0.wait();
                }
                done => return Ok(done),
            }
        },
    }
}

// 6. Running a pipeline, in protocol order. Backends run on threads of their own.
#[cfg(feature = "send")]
fn run_pipeline<T: PipelineTypes + 'static>(
    exec: &PipelineExec<T>,
    ctx: &TaskContext<T>,
) -> BpResult<TaskStatus, T>
where
    T::Error: Send,
{
    thread::scope(|scope| {
        let sink_backend = (exec.sink().backend.clone())
            .map(|group| scope.spawn(move || run_group(&group, ctx)));
        for stage in exec.pipelinexes() {
            let sources = stage.source_execs();
            let backends: Vec<_> = sources
                .iter()
                .filter_map(|source| source.backend.clone())
                .map(|group| scope.spawn(move || run_group(&group, ctx)))
                .collect();
            for frontend in sources.iter().flat_map(|source| &source.frontend) {
                run_group(frontend, ctx)?;
            }
            let status = run_group(&stage.pipe_exec().task_group(), ctx)?;
            for backend in backends {
                backend.join().unwrap()?;
            }
            if !status.is_finished() {
                return Ok(status);
            }
        }
        for frontend in &exec.sink().frontend {
            run_group(frontend, ctx)?;
        }
        if let Some(backend) = sink_backend {
            backend.join().unwrap()?;
        }
        Ok(TaskStatus::Finished)
    })
}

// 5. Operators. Each lane emits 1, 2 and 3, and waits for "IO" before each of them.
#[derive(Default)]
struct Lane {
    emitted: i64,
    waiting: bool,
}

struct IoSource {
    lanes: Vec<Mutex<Lane>>,
}

impl SourceOperator<Types> for IoSource {
    fn name(&self) -> &str {
        "IoSource"
    }

    fn source(
        &self,
        ctx: &TaskContext<Types>,
        lane: ThreadId,
    ) -> BpResult<OpOutput<i64>, Types> {
        let mut lane = self.lanes[lane].lock().unwrap();
        if lane.emitted == 3 {
            return Ok(OpOutput::Finished(None));
        }
        if !lane.waiting {
            // Start the IO and block on it; it completes on another thread.
            lane.waiting = true;
            let resumer = ctx.make_resumer()?;
            #[cfg(feature = "send")]
            {
                let io = Arc::clone(&resumer);
                thread::spawn(move || io.resume());
            }
            #[cfg(not(feature = "send"))]
            resumer.resume();
            return Ok(OpOutput::Blocked(resumer));
        }
        // Called again once the resumer was resumed: the IO is done.
        lane.waiting = false;
        lane.emitted += 1;
        Ok(OpOutput::SourcePipeHasMore(lane.emitted))
    }
}

#[derive(Default)]
struct Sum(AtomicI64);

impl SinkOperator<Types> for Sum {
    fn name(&self) -> &str {
        "Sum"
    }

    fn sink(
        &self,
        _: &TaskContext<Types>,
        _: ThreadId,
        input: Option<i64>,
    ) -> BpResult<OpOutput<i64>, Types> {
        self.0.fetch_add(input.unwrap_or(0), Ordering::SeqCst);
        Ok(OpOutput::PipeSinkNeedsMore)
    }
}

let dop = 4;
let source = Arc::new(IoSource {
    lanes: (0..dop).map(|_| Mutex::default()).collect(),
});
let sink = Arc::new(Sum::default());
let channel = PipelineChannel::new(source, vec![]);
let pipeline = Pipeline::<Types>::new("io", vec![channel], sink.clone());
let exec = compile(&pipeline, dop).unwrap();

let ctx = TaskContext::<Types>::new(
    (),
    Arc::new(|| Ok(Arc::new(HostResumer::default()) as SharedResumer)),
    Arc::new(make_awaiter),
);

#[cfg(feature = "send")]
{
    assert!(run_pipeline(&exec, &ctx).unwrap().is_finished());
    assert_eq!(sink.0.load(Ordering::SeqCst), dop as i64 * (1 + 2 + 3));
}
```

The bundled schedulers of `broken-pipeline-schedule` are fuller mappings of the same
steps onto four different host models. They exist to validate the protocol, not to be
adopted; read them as references, and write the mapping to the host's own scheduler.
