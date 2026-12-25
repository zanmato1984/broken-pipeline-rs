//! Compiled pipeline stages and the reference small-step runtime ([`PipeExec`]).
//!
//! [`crate::compile()`] turns a [`crate::Pipeline`] into a [`PipelineExec`]: an ordered
//! list of [`Pipelinexe`] stages plus the sink's frontend/backend task groups. Each
//! stage exposes a [`PipeExec`], whose [`PipeExec::task_group`] runs the stage as
//! `dop` independent task instances.
//!
//! # Concurrency
//!
//! Every task instance (`task_id` in `0..dop`) owns its own runtime state, so
//! different task instances of the same [`PipeExec`] run fully in parallel. The only
//! state shared between instances is the cancellation flag. A scheduler must not run
//! the *same* task instance concurrently (the protocol contract); if it does anyway,
//! the calls are serialized rather than racing.
//!
//! # Shared pipes
//!
//! Several channels of a stage may list the same pipe operator (the same `Arc`), as
//! long as they also list the same pipes after it ([`crate::compile()`] checks this).
//! On each lane the runtime then keeps the pipe's per-lane contract:
//!
//! - Once the pipe leaves output pending for one channel (`SourcePipeHasMore`,
//!   `Blocked`, `PipeYield` or `PipeYieldBack`), no other channel feeds it on that lane
//!   until the pipe has been re-entered for that output.
//! - The pipe is drained once per lane, after every input of the pipe (a channel's
//!   source, or the pipe before it) has delivered all of its batches. Channels that get
//!   there earlier finish at the pipe; the last one drains it and carries on.
//!
//! A pipe can also run in several stages: the pipes after one whose implicit source
//! roots a later stage run in both. Such a pipe is drained only in the last of those
//! stages ([`Pipelinexe::drains`]).

use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use crate::arc_map::{arc_id, ArcMap};
use crate::operator::{OpOutput, SharedPipeOp, SharedSinkOp, SharedSourceOp};
use crate::pipeline::PipelineChannel;
use crate::task::{SharedResumer, Task, TaskContext, TaskGroup, TaskHint, TaskStatus};
use crate::types::{BpResult, PipelineTypes, TaskId, ThreadId};

/// Frontend/backend task groups contributed by one channel source.
pub struct SourceExec<T: PipelineTypes> {
    /// Task groups to schedule before the stage that calls the source.
    pub frontend: Vec<TaskGroup<T>>,
    /// Optional IO-readiness task group, typically scheduled ahead of the stage.
    pub backend: Option<TaskGroup<T>>,
}

impl<T: PipelineTypes> Clone for SourceExec<T> {
    fn clone(&self) -> Self {
        Self {
            frontend: self.frontend.clone(),
            backend: self.backend.clone(),
        }
    }
}

/// Frontend/backend task groups contributed by the pipeline sink.
pub struct SinkExec<T: PipelineTypes> {
    /// Task groups to schedule after every stage feeding the sink has finished.
    pub frontend: Vec<TaskGroup<T>>,
    /// Optional IO-readiness task group, typically scheduled ahead of the stages.
    pub backend: Option<TaskGroup<T>>,
}

impl<T: PipelineTypes> Clone for SinkExec<T> {
    fn clone(&self) -> Self {
        Self {
            frontend: self.frontend.clone(),
            backend: self.backend.clone(),
        }
    }
}

/// One compiled pipeline stage: a set of channels sharing the pipeline sink.
pub struct Pipelinexe<T: PipelineTypes> {
    name: Arc<str>,
    channels: Vec<PipelineChannel<T>>,
    implicit_sources: Vec<SharedSourceOp<T>>,
    /// Per channel and pipe position: whether this stage drains the pipe.
    drains: Vec<Vec<bool>>,
    sink: SharedSinkOp<T>,
    dop: usize,
}

impl<T: PipelineTypes> Clone for Pipelinexe<T> {
    fn clone(&self) -> Self {
        Self {
            name: self.name.clone(),
            channels: self.channels.clone(),
            implicit_sources: self.implicit_sources.to_vec(),
            drains: self.drains.clone(),
            sink: Arc::clone(&self.sink),
            dop: self.dop,
        }
    }
}

impl<T: PipelineTypes> Pipelinexe<T> {
    pub(crate) fn new(
        name: Arc<str>,
        channels: Vec<PipelineChannel<T>>,
        implicit_sources: Vec<SharedSourceOp<T>>,
        drains: Vec<Vec<bool>>,
        sink: SharedSinkOp<T>,
        dop: usize,
    ) -> Self {
        Self {
            name,
            channels,
            implicit_sources,
            drains,
            sink,
            dop,
        }
    }

    /// Stage name, `pipelinexe<N>(<pipeline name>)`.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Degree of parallelism (number of task instances) of this stage.
    pub fn dop(&self) -> usize {
        self.dop
    }

    /// Channels executed by this stage.
    pub fn channels(&self) -> &[PipelineChannel<T>] {
        &self.channels
    }

    /// Whether this stage drains the pipe at `position` of channel `channel` (if the
    /// pipe has a drain). A pipe that also runs in a later stage is drained there
    /// instead, once all of its input has arrived.
    ///
    /// # Panics
    ///
    /// Panics if `channel` or `position` is out of range.
    pub fn drains(&self, channel: usize, position: usize) -> bool {
        self.drains[channel][position]
    }

    /// Number of implicit sources owned (kept alive) by this stage.
    pub fn num_implicit_sources(&self) -> usize {
        self.implicit_sources.len()
    }

    /// Frontend/backend task groups of every channel source, in channel order.
    pub fn source_execs(&self) -> Vec<SourceExec<T>> {
        self.channels
            .iter()
            .map(|channel| SourceExec {
                frontend: channel.source().frontend(),
                backend: channel.source().backend(),
            })
            .collect()
    }

    /// Creates a fresh reference runtime for this stage.
    ///
    /// Each call returns an independent runtime with its own per-task state.
    pub fn pipe_exec(&self) -> PipeExec<T> {
        PipeExec {
            name: Arc::clone(&self.name),
            dop: self.dop,
            exec: Arc::new(ExecState::new(
                &self.channels,
                &self.drains,
                &self.sink,
                self.dop,
            )),
        }
    }
}

/// A compiled pipeline: ordered stages plus the sink's frontend/backend task groups.
pub struct PipelineExec<T: PipelineTypes> {
    name: Arc<str>,
    sink: SinkExec<T>,
    pipelinexes: Vec<Pipelinexe<T>>,
    dop: usize,
}

impl<T: PipelineTypes> Clone for PipelineExec<T> {
    fn clone(&self) -> Self {
        Self {
            name: self.name.clone(),
            sink: self.sink.clone(),
            pipelinexes: self.pipelinexes.clone(),
            dop: self.dop,
        }
    }
}

impl<T: PipelineTypes> PipelineExec<T> {
    pub(crate) fn new(
        name: Arc<str>,
        sink: SinkExec<T>,
        pipelinexes: Vec<Pipelinexe<T>>,
        dop: usize,
    ) -> Self {
        Self {
            name,
            sink,
            pipelinexes,
            dop,
        }
    }

    /// Pipeline name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Degree of parallelism used for every stage.
    pub fn dop(&self) -> usize {
        self.dop
    }

    /// Sink frontend/backend task groups.
    pub fn sink(&self) -> &SinkExec<T> {
        &self.sink
    }

    /// Stages in execution order.
    pub fn pipelinexes(&self) -> &[Pipelinexe<T>] {
        &self.pipelinexes
    }
}

/// Reference small-step runtime for one [`Pipelinexe`].
///
/// Each call to [`PipeExec::step`] does a bounded amount of work for one task instance
/// and reports a [`TaskStatus`]:
///
/// - `Continue` – more work is available; call again.
/// - `Blocked(awaiter)` – every unfinished channel of this task instance is blocked.
/// - `Yield` – an operator asked to yield (for example before spilling); the next call
///   re-enters the yielding operator and expects `PipeYieldBack`.
/// - `Finished` – every channel of this task instance is done.
/// - `Cancelled` – a sibling task instance observed an error.
///
/// Channels are polled in declaration order: a lower-index channel that keeps making
/// progress is preferred over higher-index channels. A channel that yielded is always
/// re-entered first on the following call, so the yield/yield-back handshake runs on
/// the lane the scheduler picked for it. A channel waits while another channel has
/// output pending in a pipe they share (see the module docs on shared pipes).
pub struct PipeExec<T: PipelineTypes> {
    name: Arc<str>,
    dop: usize,
    exec: Arc<ExecState<T>>,
}

impl<T: PipelineTypes> Clone for PipeExec<T> {
    fn clone(&self) -> Self {
        Self {
            name: self.name.clone(),
            dop: self.dop,
            exec: Arc::clone(&self.exec),
        }
    }
}

impl<T: PipelineTypes> PipeExec<T> {
    /// Name of the stage this runtime executes (also the name of its task group).
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Number of task instances.
    pub fn dop(&self) -> usize {
        self.dop
    }

    /// Wraps the runtime into a task group with `dop` task instances.
    pub fn task_group(&self) -> TaskGroup<T>
    where
        T: 'static,
    {
        let exec = self.clone();
        let task = Task::named(
            Arc::clone(&self.name),
            move |ctx: &TaskContext<T>, task_id| exec.step(ctx, task_id),
            TaskHint::default(),
        );
        TaskGroup::named(Arc::clone(&self.name), task, self.dop)
    }

    /// Runs one small step of task instance `task_id`.
    ///
    /// # Panics
    ///
    /// Panics if `task_id >= dop`, or if an operator violates the output contract
    /// documented on [`OpOutput`] (for example a sink returning a batch).
    pub fn step(&self, ctx: &TaskContext<T>, task_id: TaskId) -> BpResult<TaskStatus, T> {
        self.exec.step(ctx, task_id)
    }
}

struct ExecState<T: PipelineTypes> {
    channels: Vec<ChannelRuntime<T>>,
    /// Per-task-instance state. Only task instance `i` ever locks `tasks[i]`, so the
    /// locks are uncontended under a contract-abiding scheduler; padding keeps lanes
    /// from sharing cache lines.
    tasks: Vec<CachePadded<Mutex<TaskLocal<T>>>>,
    cancelled: AtomicBool,
}

impl<T: PipelineTypes> ExecState<T> {
    fn new(
        channels: &[PipelineChannel<T>],
        drains: &[Vec<bool>],
        sink: &SharedSinkOp<T>,
        dop: usize,
    ) -> Self {
        // Number the stage's distinct pipes and count their inputs. A pipe's inputs are
        // the channels that start with it and the distinct pipes before it. Channels
        // that share a pipe share every pipe after it, so the first channel to list a
        // pipe is also the one that counts it as an input of the next pipe.
        let mut ids = ArcMap::<usize>::default();
        let mut uses = Vec::<PipeUse>::new();
        for channel in channels {
            let mut new_input = true;
            for pipe in channel.pipes() {
                let next = uses.len();
                let id = *ids.get_or_insert_with(arc_id(pipe), || next);
                if id == next {
                    uses.push(PipeUse::default());
                }
                uses[id].channels += 1;
                uses[id].inputs += usize::from(new_input);
                new_input = id == next;
            }
        }
        let num_pipes = uses.len();
        let channels = channels
            .iter()
            .zip(drains)
            .enumerate()
            .map(|(index, (channel, drains))| {
                let pipes = channel
                    .pipes()
                    .iter()
                    .zip(drains)
                    .map(|(pipe, &drains)| {
                        let id = *ids.get(arc_id(pipe)).expect("numbered above");
                        PipeRuntime {
                            has_drain: drains && pipe.has_drain(),
                            pipe: Arc::clone(pipe),
                            id,
                            shared: uses[id].channels > 1,
                            num_inputs: uses[id].inputs,
                        }
                    })
                    .collect::<Vec<_>>();
                ChannelRuntime {
                    index,
                    input_id: channel.input_id().unwrap_or(index),
                    source: Arc::clone(channel.source()),
                    shares_pipes: pipes.iter().any(|pipe| pipe.shared),
                    pipes,
                    sink: Arc::clone(sink),
                }
            })
            .collect::<Vec<_>>();
        let tasks = (0..dop)
            .map(|_| CachePadded(Mutex::new(TaskLocal::new(channels.len(), num_pipes))))
            .collect();

        Self {
            channels,
            tasks,
            cancelled: AtomicBool::new(false),
        }
    }

    /// Whether `channel` may run on a lane: no other channel has output pending in a
    /// pipe they share.
    fn may_run(channel: &ChannelRuntime<T>, pipes: &[LanePipe]) -> bool {
        !channel.shares_pipes
            || channel.pipes.iter().filter(|pipe| pipe.shared).all(|pipe| {
                pipes[pipe.id]
                    .holder
                    .is_none_or(|holder| holder == channel.index)
            })
    }

    fn step(&self, ctx: &TaskContext<T>, task_id: TaskId) -> BpResult<TaskStatus, T> {
        assert!(
            task_id < self.tasks.len(),
            "task_id {task_id} out of range for dop {}",
            self.tasks.len()
        );
        if self.cancelled.load(Ordering::Acquire) {
            return Ok(TaskStatus::Cancelled);
        }
        // An operator panic cancels the plan, as an error does: later calls return
        // `Cancelled` instead of resuming a lane whose state the panic interrupted.
        let _cancel_on_panic = CancelOnPanic(&self.cancelled);

        let thread_id = task_id as ThreadId;
        let mut guard = self.tasks[task_id]
            .lock()
            .expect("pipe exec task state poisoned by an operator panic");
        let local = &mut *guard;

        let mut all_finished = true;
        let mut all_unfinished_blocked = true;
        let mut blocked_resumers = Vec::new();
        let mut last_outcome = LastOutcome::Continue;

        // Resume the channel whose callback yielded. Its yield-back ends this step
        // before ordinary channel scanning resumes.
        let first_channel = local.yielded_channel.take().unwrap_or(0);
        for channel_id in first_channel..self.channels.len() {
            let channel = &self.channels[channel_id];
            let lane = &mut local.channels[channel_id];
            if lane.finished {
                continue;
            }

            if let Some(resumer) = lane.resumer.as_ref() {
                if resumer.is_resumed() {
                    lane.resumer = None;
                } else {
                    push_unique(&mut blocked_resumers, resumer);
                    all_finished = false;
                    continue;
                }
            }

            // Another channel has output pending in a pipe this one shares: it goes first.
            if !Self::may_run(channel, &local.pipes) {
                all_finished = false;
                continue;
            }

            // Operators see the channel's input id; the tagged context is kept per lane
            // and channel, so a step does not touch the reference count all lanes share.
            let input_ctx = ctx.tagged(channel.input_id, &mut lane.context);
            let out = match channel.step(
                input_ctx,
                thread_id,
                &mut lane.progress,
                &mut local.pipes,
                &self.cancelled,
            ) {
                Ok(out) => out,
                Err(error) => {
                    self.cancelled.store(true, Ordering::Release);
                    return Err(error);
                }
            };

            if let OpOutput::Finished(batch) = &out {
                debug_assert!(
                    batch.is_none(),
                    "channel finished output must not carry a batch"
                );
                lane.finished = true;
            } else {
                all_finished = false;
            }

            if let OpOutput::Blocked(resumer) = &out {
                lane.resumer = Some(Arc::clone(resumer));
                push_unique(&mut blocked_resumers, resumer);
            } else {
                all_unfinished_blocked = false;
            }

            let finished_or_blocked = matches!(&out, OpOutput::Finished(_) | OpOutput::Blocked(_));

            last_outcome = match &out {
                OpOutput::PipeYield => {
                    local.yielded_channel = Some(channel_id);
                    LastOutcome::Yield
                }
                OpOutput::Cancelled => LastOutcome::Cancelled,
                _ => LastOutcome::Continue,
            };

            if !finished_or_blocked {
                break;
            }
        }

        if all_finished {
            return Ok(TaskStatus::Finished);
        }

        if all_unfinished_blocked && !blocked_resumers.is_empty() {
            return match ctx.make_awaiter(blocked_resumers) {
                Ok(awaiter) => Ok(TaskStatus::Blocked(awaiter)),
                Err(error) => {
                    self.cancelled.store(true, Ordering::Release);
                    Err(error)
                }
            };
        }

        match last_outcome {
            LastOutcome::Yield => Ok(TaskStatus::Yield),
            LastOutcome::Cancelled => {
                self.cancelled.store(true, Ordering::Release);
                Ok(TaskStatus::Cancelled)
            }
            LastOutcome::Continue => Ok(TaskStatus::Continue),
        }
    }
}

enum LastOutcome {
    Continue,
    Yield,
    Cancelled,
}

/// Adds `resumer` to the resumers a blocked task waits on, unless it is already there:
/// channels may block on one shared resumer (for example a sink's per-lane
/// backpressure), and an awaiter must count each resumer once.
fn push_unique(resumers: &mut Vec<SharedResumer>, resumer: &SharedResumer) {
    if !resumers.iter().any(|known| Arc::ptr_eq(known, resumer)) {
        resumers.push(Arc::clone(resumer));
    }
}

/// Keeps a value on cache lines of its own (128 bytes covers the line size, or the
/// adjacent-line prefetch pair, of common CPUs).
#[repr(align(128))]
struct CachePadded<V>(V);

impl<V> std::ops::Deref for CachePadded<V> {
    type Target = V;
    fn deref(&self) -> &V {
        &self.0
    }
}

/// State owned by one task instance.
struct TaskLocal<T: PipelineTypes> {
    yielded_channel: Option<usize>,
    channels: Vec<LaneChannel<T>>,
    /// Per distinct pipe of the stage ([`PipeRuntime::id`]).
    pipes: Vec<LanePipe>,
}

impl<T: PipelineTypes> TaskLocal<T> {
    fn new(num_channels: usize, num_pipes: usize) -> Self {
        Self {
            yielded_channel: None,
            channels: (0..num_channels)
                .map(|_| LaneChannel {
                    finished: false,
                    resumer: None,
                    context: None,
                    progress: ChannelLocal::default(),
                })
                .collect(),
            pipes: vec![LanePipe::default(); num_pipes],
        }
    }
}

/// One channel of a task instance.
struct LaneChannel<T: PipelineTypes> {
    finished: bool,
    /// What the channel is blocked on.
    resumer: Option<SharedResumer>,
    /// The step's context tagged with the channel's input id.
    context: Option<TaskContext<T>>,
    progress: ChannelLocal,
}

/// Per-lane state of one distinct pipe of the stage.
#[derive(Clone, Default)]
struct LanePipe {
    /// The channel with output pending in the pipe, if it is shared.
    holder: Option<usize>,
    /// How many inputs of the pipe have delivered all of their batches.
    arrivals: usize,
}

/// How a stage's channels use one distinct pipe, which several of them may share (see
/// the module docs on shared pipes).
#[derive(Default)]
struct PipeUse {
    /// How many channels list the pipe.
    channels: usize,
    /// How many distinct inputs (a channel's source, or the pipe before it) feed it.
    inputs: usize,
}

/// Per-task-instance progress of one channel, written on every step (aligned so that
/// lanes do not share its cache lines).
#[derive(Default)]
#[repr(align(128))]
struct ChannelLocal {
    sinking: bool,
    pipe_stack: Vec<usize>,
    source_done: bool,
    /// The pipe position being drained.
    draining: usize,
    /// Pipe positions `0..arrived` have been told this channel's input is complete.
    arrived: usize,
    yielded: bool,
}

/// Immutable description of one channel, shared by all task instances.
struct ChannelRuntime<T: PipelineTypes> {
    index: usize,
    input_id: usize,
    source: SharedSourceOp<T>,
    pipes: Vec<PipeRuntime<T>>,
    /// Whether another channel shares any of the pipes.
    shares_pipes: bool,
    sink: SharedSinkOp<T>,
}

/// One pipe of a channel.
struct PipeRuntime<T: PipelineTypes> {
    pipe: SharedPipeOp<T>,
    /// The pipe's index among the stage's distinct pipes.
    id: usize,
    /// Whether another channel shares the pipe.
    shared: bool,
    /// How many inputs must arrive before the pipe is drained.
    num_inputs: usize,
    /// Whether the pipe has a drain this stage calls.
    has_drain: bool,
}

impl<T: PipelineTypes> ChannelRuntime<T> {
    /// One step of this channel; `input_ctx` is tagged with its input id.
    fn step(
        &self,
        input_ctx: &TaskContext<T>,
        thread_id: ThreadId,
        local: &mut ChannelLocal,
        lane: &mut [LanePipe],
        cancelled: &AtomicBool,
    ) -> BpResult<OpOutput<T::Batch>, T> {
        if cancelled.load(Ordering::Acquire) {
            return Ok(OpOutput::Cancelled);
        }

        if local.sinking {
            local.sinking = false;
            return self.sink_step(input_ctx, thread_id, local, None);
        }

        if let Some(pipe_id) = local.pipe_stack.pop() {
            return self.pipe_step(input_ctx, thread_id, local, lane, pipe_id, None);
        }

        if !local.source_done {
            match self.source.source(input_ctx, thread_id)? {
                OpOutput::Blocked(resumer) => return Ok(OpOutput::Blocked(resumer)),
                OpOutput::Finished(batch) => {
                    local.source_done = true;
                    if let Some(batch) = batch {
                        return self.pipe_step(input_ctx, thread_id, local, lane, 0, Some(batch));
                    }
                }
                OpOutput::SourcePipeHasMore(batch) => {
                    return self.pipe_step(input_ctx, thread_id, local, lane, 0, Some(batch));
                }
                other => {
                    return violation::<T>(format!("invalid source output: {}", other.label()))
                }
            }
        }

        // Drain the pipes in order. A pipe with several inputs is drained by the last of
        // them to get here; the channel finishes at the pipe otherwise.
        while local.draining < self.pipes.len() {
            let drain_id = local.draining;
            let pipe = &self.pipes[drain_id];
            if local.arrived <= drain_id {
                local.arrived = drain_id + 1;
                let arrivals = &mut lane[pipe.id].arrivals;
                *arrivals += 1;
                if *arrivals < pipe.num_inputs {
                    local.draining = self.pipes.len();
                    return Ok(OpOutput::Finished(None));
                }
            }
            if !pipe.has_drain {
                local.draining += 1;
                continue;
            }
            let drain_out = pipe.pipe.drain(input_ctx, thread_id)?;

            if local.yielded {
                if !matches!(drain_out, OpOutput::PipeYieldBack) {
                    return violation::<T>(format!(
                        "drain yield handshake must resume with PIPE_YIELD_BACK, got {}",
                        drain_out.label()
                    ));
                }
                local.yielded = false;
                return Ok(OpOutput::PipeYieldBack);
            }

            match drain_out {
                OpOutput::PipeYield => {
                    local.yielded = true;
                    return Ok(OpOutput::PipeYield);
                }
                OpOutput::Blocked(resumer) => return Ok(OpOutput::Blocked(resumer)),
                OpOutput::SourcePipeHasMore(batch) => {
                    return self.pipe_step(
                        input_ctx,
                        thread_id,
                        local,
                        lane,
                        drain_id + 1,
                        Some(batch),
                    );
                }
                OpOutput::Finished(batch) => {
                    local.draining += 1;
                    if let Some(batch) = batch {
                        return self.pipe_step(
                            input_ctx,
                            thread_id,
                            local,
                            lane,
                            drain_id + 1,
                            Some(batch),
                        );
                    }
                }
                other => return violation::<T>(format!("invalid drain output: {}", other.label())),
            }
        }

        Ok(OpOutput::Finished(None))
    }

    fn pipe_step(
        &self,
        ctx: &TaskContext<T>,
        thread_id: ThreadId,
        local: &mut ChannelLocal,
        lane: &mut [LanePipe],
        pipe_id: usize,
        mut input: Option<T::Batch>,
    ) -> BpResult<OpOutput<T::Batch>, T> {
        for index in pipe_id..self.pipes.len() {
            let pipe = &self.pipes[index];
            let out = pipe.pipe.pipe(ctx, thread_id, input)?;
            if pipe.shared {
                // Output the pipe must be re-entered for holds off the other channels.
                let pending = matches!(
                    out,
                    OpOutput::SourcePipeHasMore(_)
                        | OpOutput::Blocked(_)
                        | OpOutput::PipeYield
                        | OpOutput::PipeYieldBack
                );
                lane[pipe.id].holder = pending.then_some(self.index);
            }

            if local.yielded {
                if !matches!(out, OpOutput::PipeYieldBack) {
                    return violation::<T>(format!(
                        "pipe yield handshake must resume with PIPE_YIELD_BACK, got {}",
                        out.label()
                    ));
                }
                local.pipe_stack.push(index);
                local.yielded = false;
                return Ok(OpOutput::PipeYieldBack);
            }

            match out {
                OpOutput::PipeYield => {
                    local.pipe_stack.push(index);
                    local.yielded = true;
                    return Ok(OpOutput::PipeYield);
                }
                OpOutput::Blocked(resumer) => {
                    local.pipe_stack.push(index);
                    return Ok(OpOutput::Blocked(resumer));
                }
                OpOutput::PipeSinkNeedsMore => return Ok(OpOutput::PipeSinkNeedsMore),
                OpOutput::PipeEven(batch) => {
                    input = Some(batch);
                }
                OpOutput::SourcePipeHasMore(batch) => {
                    local.pipe_stack.push(index);
                    input = Some(batch);
                }
                other => return violation::<T>(format!("invalid pipe output: {}", other.label())),
            }
        }

        self.sink_step(ctx, thread_id, local, input)
    }

    fn sink_step(
        &self,
        ctx: &TaskContext<T>,
        thread_id: ThreadId,
        local: &mut ChannelLocal,
        input: Option<T::Batch>,
    ) -> BpResult<OpOutput<T::Batch>, T> {
        match self.sink.sink(ctx, thread_id, input)? {
            OpOutput::PipeSinkNeedsMore => Ok(OpOutput::PipeSinkNeedsMore),
            OpOutput::Blocked(resumer) => {
                local.sinking = true;
                Ok(OpOutput::Blocked(resumer))
            }
            other => violation::<T>(format!("invalid sink output: {}", other.label())),
        }
    }
}

/// Reports an operator output that breaks the protocol: an error if the binding
/// defines [`PipelineTypes::protocol_error`], a panic otherwise. Either way the caller
/// cancels the plan, as for any operator error.
fn violation<T: PipelineTypes>(message: String) -> BpResult<OpOutput<T::Batch>, T> {
    match T::protocol_error(&message) {
        Some(error) => Err(error),
        None => panic!("operator protocol violation: {message}"),
    }
}

/// Sets the flag if dropped during a panic.
struct CancelOnPanic<'a>(&'a AtomicBool);

impl Drop for CancelOnPanic<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0.store(true, Ordering::Release);
        }
    }
}

impl<T: PipelineTypes> fmt::Debug for SourceExec<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SourceExec")
            .field("frontend", &self.frontend)
            .field("backend", &self.backend)
            .finish()
    }
}

impl<T: PipelineTypes> fmt::Debug for SinkExec<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SinkExec")
            .field("frontend", &self.frontend)
            .field("backend", &self.backend)
            .finish()
    }
}

/// Operators print as their names.
impl<T: PipelineTypes> fmt::Debug for Pipelinexe<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Pipelinexe")
            .field("name", &self.name)
            .field("channels", &self.channels)
            .field(
                "implicit_sources",
                &self
                    .implicit_sources
                    .iter()
                    .map(|source| source.name())
                    .collect::<Vec<_>>(),
            )
            .field("sink", &self.sink.name())
            .field("dop", &self.dop)
            .finish_non_exhaustive()
    }
}

impl<T: PipelineTypes> fmt::Debug for PipelineExec<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PipelineExec")
            .field("name", &self.name)
            .field("dop", &self.dop)
            .field("sink", &self.sink)
            .field("pipelinexes", &self.pipelinexes)
            .finish()
    }
}

impl<T: PipelineTypes> fmt::Debug for PipeExec<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PipeExec")
            .field("name", &self.name)
            .field("dop", &self.dop)
            .finish_non_exhaustive()
    }
}
