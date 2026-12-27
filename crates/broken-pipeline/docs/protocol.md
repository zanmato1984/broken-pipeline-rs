# Protocol guide

This guide describes the Broken Pipeline protocol as this crate implements it: the
terms, the task and operator protocols, how pipelines compile into stages, what the
reference runtime does, and the contracts between operators, runtime and host. The API
documentation of each module has the details; the adoption guide (`guide::adoption`)
shows how a host plugs in, and the design guide (`guide::design`) explains why the
protocol is shaped this way.

## Terminology

- **Batch**: `PipelineTypes::Batch`, the unit of data that flows between operators. The
  protocol never looks inside it.
- **`PipelineTypes`**: names the host's batch, error and query-context types. The C++
  implementation calls the same binding `Traits` (its concept is named
  `PipelineBreaker`, which has nothing to do with the query-engine notion of a pipeline
  breaker).
- **Task, task group**: a `Task` is a small-step, re-entrant function. A `TaskGroup` is
  `num_tasks` parallel instances of one task, plus an optional `Continuation` that runs
  after all of them finish. Task groups are the only unit of work a host schedules.
- **`TaskId`**: the index of a task instance within its group, `0..num_tasks`.
- **Lane, `ThreadId`**: the execution lane an operator call belongs to. Operators keep
  their state per lane. `PipeExec` uses `ThreadId = TaskId`. A lane is not an OS
  thread: a host may run a lane on any thread, as long as it never runs one lane on two
  threads at once.
- **DOP**: degree of parallelism, the number of lanes. It is fixed by
  `compile(&pipeline, dop)`.
- **Channel**: one source followed by a linear chain of pipes, feeding the stage's
  sink (`PipelineChannel`).
- **`Pipelinexe`** ("pipeline exe"): one executable stage of a compiled pipeline, a set
  of channels feeding one sink. `compile` splits a pipeline into an ordered list of
  them.
- **Implicit source**: a source that a pipe creates to start a downstream stage, such as
  the scan of unmatched rows after a hash join probe.
- **Drain**: a pipe's tail-output callback, called after all of its input has ended.
- **Frontend, backend**: task groups an operator hands to the host to run around a
  stage. They are not about compilers or user interfaces:
  - a source's frontend runs **before** the stage that calls the source (preparation);
  - a sink's frontend runs **after** every stage feeding the sink (for example building
    a hash table from what the sink took in);
  - a backend is a companion group the host typically starts ahead and runs alongside,
    usually IO.
- **Re-entering** an operator: the runtime calls an operator callback again with
  `None` to continue from its internal state. This is different from
  `Resumer::resume`, which only wakes a blocked task.

## `OpOutput`

The variants are named after the operator roles that may return them:

| Variant | Returned by | Meaning |
|---|---|---|
| `PipeSinkNeedsMore` | pipe, sink | needs more input; produced nothing |
| `PipeEven(batch)` | pipe | produced one batch and can take another input now |
| `SourcePipeHasMore(batch)` | source, pipe, drain | produced one batch and has more: re-enter before giving it new input |
| `Blocked(resumer)` | source, pipe, drain, sink | cannot progress until the resumer is resumed |
| `PipeYield` | pipe, drain | asks for a scheduling point before a long synchronous step |
| `PipeYieldBack` | pipe, drain | the long step is done (the next re-entry after `PipeYield`) |
| `Finished(optional batch)` | source, drain | end of stream, optionally with a last batch |
| `Cancelled` | runtime only | used inside the runtime; an operator returning it breaks the protocol |

A sink never returns batches. `Blocked` from a sink does not hand the batch back: the
sink has taken it, and the runtime re-enters the sink with `None` once the resumer is
resumed.

An output a role does not allow fails the plan with `PipelineTypes::protocol_error` if
the binding defines it, and panics otherwise, because carrying on would drop or
misroute batches.

## Tasks, blocking and waking

A scheduler calls a task instance repeatedly until it returns `Finished`, `Cancelled`
or an error. `TaskStatus`:

- `Continue`: runnable; call it again, now or later.
- `Blocked(awaiter)`: cannot make progress; wait on the awaiter (or suspend the task on
  it) before calling it again.
- `Yield`: asks for a scheduling point before a long synchronous step. A scheduler may
  run the next step on another pool.
- `Finished`, `Cancelled`: done.

`TaskHint` marks a task as CPU or IO work. The protocol carries it and never acts on it.

Blocking is built from host-owned primitives, so no thread ever waits inside an
operator:

1. An operator that cannot make progress makes a resumer with
   `TaskContext::make_resumer` and returns `OpOutput::Blocked(resumer)`.
2. When every unfinished channel of a lane is blocked, the runtime groups their
   resumers into one awaiter with `TaskContext::make_awaiter`, and the task returns
   `TaskStatus::Blocked(awaiter)`.
3. Whoever satisfies the condition (an IO callback, another operator, a backend task)
   calls `Resumer::resume`.
4. The host observes that through the awaiter and runs the task again.

`Resumer` and `Awaiter` are opaque to the protocol; the host's factories create them and
the host recovers its own types with `as_any`.

## Operators

`SourceOperator::source`, `PipeOperator::pipe`, `PipeOperator::drain` and
`SinkOperator::sink` are the callbacks the runtime calls, each with the lane's
`ThreadId`. A pipe or sink gets `Some(batch)` for new upstream input and `None` when
the runtime re-enters it: after `SourcePipeHasMore`, after a blocked wake-up, or as
part of the yield handshake.

`PipeYield` is a cooperative scheduling point before a long synchronous step, such as
spilling. The task returns `TaskStatus::Yield`, and a scheduler can run the next step
on an IO pool. On that next step the runtime re-enters the same operator, which does
the long step and returns `PipeYieldBack`; the scheduler can then move the task back to
a CPU pool.

Operators may also provide task groups (`frontend`, `backend`) and an
`implicit_source` that starts a new stage.

## Pipelines and stages

A `Pipeline` has a name, a list of channels and one sink. `compile` turns it into a
`PipelineExec`: the sink's frontend and backend (`PipelineExec::sink`), and an ordered
list of stages (`PipelineExec::pipelinexes`).

- Several channels can feed one sink, for example the inputs of a union-all. A lane's
  channels interleave their calls into the shared sink. The runtime polls channels in
  order and prefers the lowest-index channel that can make progress.
- A pipe that returns an implicit source ends a stage: the pipes after it continue in a
  new stage rooted at the implicit source. Stages are ordered by data dependency, so an
  implicit source is read only after every channel feeding its pipe is done.
- A pipe that runs in several stages (one after a pipe with an implicit source) is
  drained only in the last of them (`Pipelinexe::drains`).
- `SinkOperator::implicit_source` is a hook for the host to chain a sink's output into
  a later pipeline; `compile` does not use it.

`compile` returns a `CompileError` for a pipeline it cannot run: a `dop` of 0, one
source feeding two channels, a pipe listed twice in one channel, or channels that
share a pipe but not every pipe after it.

### Shared pipes

Channels may share a pipe (the same `Arc`), for fan-in into one operator. The rules:

- Channels that share a pipe must share every pipe after it.
- On each lane, a channel does not feed a shared pipe while another channel has output
  pending in it (after `SourcePipeHasMore`, `Blocked`, `PipeYield` or `PipeYieldBack`).
- The pipe is drained once per lane, after all of its inputs have ended, and the
  drain's output goes once through the pipes after it.

The runtime enforces these rules; operators do not need to.
The tests in `tests/shared_pipe_tests.rs` walk through each rule call by call.

## The reference runtime: `PipeExec`

`Pipelinexe::pipe_exec` returns a `PipeExec`, and `PipeExec::task_group` runs the stage
as a task group of `dop` instances; `PipeExec::step` runs one step directly.

- Each task instance uses its `TaskId` as `ThreadId` and owns its own state, so the
  lanes of a stage run fully in parallel.
- A step does a bounded amount of work and keeps its state for the next step.
- If every unfinished channel of a lane is blocked, the step returns `Blocked` with an
  awaiter built from the channels' resumers.
- After `PipeYield`, the next step re-enters the yielding channel first, even if a
  lower-index channel became ready, and expects `PipeYieldBack`.
- Every step passes the `TaskContext` it was given to the operators it runs; the
  runtime never keeps one from an earlier step.
- An operator error cancels the plan: the step that sees it returns it, and later steps
  return `Cancelled`. An operator panic cancels the plan the same way and then
  propagates.

### One lane without the runtime: `ChannelLane`

A host whose own loop has each batch in its hand, and that runs a channel on one
thread, needs neither a source that waits for that batch nor a task group. It can keep
the progress of a lane itself, a `LaneProgress`, and step it through a `ChannelLane`:

- `offer` hands the pipes a batch, `resume` enters the operator that has more to do for
  an earlier one (`LaneProgress::is_pending`), and `finish` drains the pipes. `pull`
  does all of it for a lane that reads a source.
- Without a sink, the steps return the batches of the last pipe (`PipeEven`).
- `PipeExec` steps its lanes through the same code, so the operators see the same calls
  in the same order.

The host then keeps the contracts below itself: it runs the operators' task groups, asks
`has_drain` when the stage starts, waits for the resumer of a `Blocked` output, and stops
at an error. An implicit source starts a later stage, which `compile` would have made.
`PipeExec` tags the context of every call with the channel's input id. A lane passes on the
host's context as it is, so for an operator that reads `input_id` the host tags it with
`TaskContext::with_input_id`.

## Contracts

Operators:

- **Lanes run in parallel.** The runtime never calls one lane concurrently, but
  different lanes run at the same time. Operators must be safe under that, especially
  a sink shared by every channel.
- **No blocking.** An operator that has to wait returns `Blocked(resumer)`.
- **Frontends and backends may be asked for more than once.** `SourceOperator::frontend`
  and `backend` are called each time `Pipelinexe::source_execs` is called;
  `SinkOperator::frontend` and `backend` once, by `compile`. Return new task groups on
  every call.
- **`implicit_source`** is called once per pipe, by `compile`.
- **Backends end on their own** once their work is done: a host waits for them.

Hosts:

- **A task instance never runs concurrently with itself.** Different task ids of a
  group may. (`PipeExec` serializes such calls rather than racing, but a host must not
  rely on it.)
- **Run a task instance until it ends**, and the continuation after every instance has
  finished.
- **Wake on any resumer.** An awaiter made from several resumers must let the task run
  again once any one of them is resumed. Waking early is harmless; waiting for all of
  them can deadlock.
- **Schedule a `PipeExec`'s task group once.** Clones of a `PipeExec`, and the task
  groups made from it, share one execution state. Call `Pipelinexe::pipe_exec` again
  for a fresh run of the stage; resetting the operators' own state is up to them.
- **Order the groups**: a source's frontend before the stage that reads the source, the
  sink's frontend after every stage, stages in the order `compile` returned them, and
  every backend waited for before the pipeline counts as finished.
