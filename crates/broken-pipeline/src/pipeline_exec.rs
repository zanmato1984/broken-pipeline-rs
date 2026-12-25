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

use crate::name::Name;
use crate::operator::{OpOutput, SharedPipeOp, SharedSinkOp, SharedSourceOp};
use crate::pipeline::PipelineChannel;
use crate::task::{SharedResumer, Task, TaskContext, TaskFn, TaskGroup, TaskStatus};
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
    name: Name,
    stage: Arc<Stage<T>>,
    dop: usize,
}

impl<T: PipelineTypes> Clone for Pipelinexe<T> {
    fn clone(&self) -> Self {
        Self {
            name: self.name.clone(),
            stage: Arc::clone(&self.stage),
            dop: self.dop,
        }
    }
}

/// The immutable description of one stage, shared by its compiled form and every
/// runtime started from it. It owns only the operators its channels run.
pub(crate) struct Stage<T: PipelineTypes> {
    pub(crate) channels: Vec<PipelineChannel<T>>,
    /// Per channel.
    pub(crate) runs: Vec<ChannelRun>,
    /// Per channel and pipe position, in one vector: see [`ChannelRun::first_pipe`].
    pub(crate) pipes: Vec<PipeRun>,
    /// How many distinct pipes are listed by several channels of the stage.
    pub(crate) num_shared: usize,
    pub(crate) sink: SharedSinkOp<T>,
}

/// How a stage runs one of its channels.
#[derive(Clone, Default)]
pub(crate) struct ChannelRun {
    pub(crate) stage: usize,
    /// Whether the channel is rooted at an implicit source.
    pub(crate) implicit: bool,
    /// Where the channel's pipes start in [`Stage::pipes`].
    pub(crate) first_pipe: usize,
    /// Whether another channel of the stage shares any of the pipes.
    pub(crate) shares_pipes: bool,
}

/// How a stage runs one pipe of a channel.
pub(crate) struct PipeRun {
    /// Whether this stage drains the pipe (if the pipe has a drain).
    pub(crate) drained: bool,
    /// The pipe's index among the stage's shared pipes, if several channels list it.
    pub(crate) shared: Option<usize>,
    /// How many inputs must arrive before the pipe is drained.
    pub(crate) num_inputs: usize,
}

impl<T: PipelineTypes> Pipelinexe<T> {
    pub(crate) fn new(name: Name, stage: Stage<T>, dop: usize) -> Self {
        Self {
            name,
            stage: Arc::new(stage),
            dop,
        }
    }

    /// Stage name, `pipelinexe<N>(<pipeline name>)`.
    pub fn name(&self) -> &str {
        self.name.as_str()
    }

    /// Degree of parallelism (number of task instances) of this stage.
    pub fn dop(&self) -> usize {
        self.dop
    }

    /// Channels executed by this stage.
    pub fn channels(&self) -> &[PipelineChannel<T>] {
        &self.stage.channels
    }

    /// Whether this stage drains the pipe at `position` of channel `channel` (if the
    /// pipe has a drain). A pipe that also runs in a later stage is drained there
    /// instead, once all of its input has arrived.
    ///
    /// # Panics
    ///
    /// Panics if `channel` or `position` is out of range.
    pub fn drains(&self, channel: usize, position: usize) -> bool {
        let pipes = self.stage.channels[channel].pipes().len();
        assert!(position < pipes, "position {position} out of range");
        self.stage.pipes[self.stage.runs[channel].first_pipe + position].drained
    }

    /// Number of implicit sources owned (kept alive) by this stage.
    pub fn num_implicit_sources(&self) -> usize {
        self.stage.runs.iter().filter(|run| run.implicit).count()
    }

    /// Frontend/backend task groups of every channel source, in channel order.
    pub fn source_execs(&self) -> Vec<SourceExec<T>> {
        self.stage
            .channels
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
            name: self.name.clone(),
            exec: Arc::new(ExecState::new(Arc::clone(&self.stage), self.dop)),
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
    name: Name,
    exec: Arc<ExecState<T>>,
}

impl<T: PipelineTypes> Clone for PipeExec<T> {
    fn clone(&self) -> Self {
        Self {
            name: self.name.clone(),
            exec: Arc::clone(&self.exec),
        }
    }
}

impl<T: PipelineTypes> PipeExec<T> {
    /// Name of the stage this runtime executes (also the name of its task group).
    pub fn name(&self) -> &str {
        self.name.as_str()
    }

    /// Number of task instances.
    pub fn dop(&self) -> usize {
        self.exec.tasks.len()
    }

    /// Wraps the runtime into a task group with `dop` task instances.
    pub fn task_group(&self) -> TaskGroup<T>
    where
        T: 'static,
    {
        let exec = Arc::clone(&self.exec) as Arc<dyn TaskFn<T>>;
        let task = Task::named(self.name.clone(), exec);
        TaskGroup::named(self.name.clone(), task, self.dop())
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
    stage: Arc<Stage<T>>,
    /// The indices in [`Stage::pipes`] of the pipes this runtime drains, ascending.
    draining: Vec<usize>,
    /// Per-task-instance state, created by the instance's first step. Only task instance
    /// `i` ever locks `tasks[i]`, so the locks are uncontended under a contract-abiding
    /// scheduler; padding keeps lanes from sharing cache lines.
    tasks: Vec<CachePadded<Mutex<Option<TaskLocal<T>>>>>,
    cancelled: AtomicBool,
}

impl<T: PipelineTypes> TaskFn<T> for ExecState<T> {
    fn run(&self, ctx: &TaskContext<T>, task_id: TaskId) -> BpResult<TaskStatus, T> {
        self.step(ctx, task_id)
    }
}

impl<T: PipelineTypes> ExecState<T> {
    fn new(stage: Arc<Stage<T>>, dop: usize) -> Self {
        // A pipe is asked whether it has a drain when a runtime starts, not when the
        // pipeline is compiled: the answer may depend on what earlier stages did.
        let pipes = stage.channels.iter().flat_map(PipelineChannel::pipes);
        let draining = pipes
            .zip(&stage.pipes)
            .enumerate()
            .filter(|(_, (pipe, run))| run.drained && pipe.has_drain())
            .map(|(index, _)| index)
            .collect();
        Self {
            draining,
            tasks: (0..dop).map(|_| CachePadded(Mutex::new(None))).collect(),
            cancelled: AtomicBool::new(false),
            stage,
        }
    }

    /// Whether `channel` may run on a lane: no other channel has output pending in a pipe
    /// they share.
    fn may_run(channel: &ChannelRuntime<'_, T>, lane: &[LanePipe]) -> bool {
        (0..channel.pipes.len())
            .filter_map(|position| channel.shared(position))
            .all(|pipe| {
                lane[pipe]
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
        let stage = &*self.stage;
        let num_channels = stage.channels.len();
        let local = guard.get_or_insert_with(|| TaskLocal::new(num_channels, stage.num_shared));

        let mut all_finished = true;
        let mut all_unfinished_blocked = true;
        let mut blocked_resumers = Vec::new();
        let mut last_outcome = LastOutcome::Continue;

        // Resume the channel whose callback yielded. Its yield-back ends this step
        // before ordinary channel scanning resumes.
        let first_channel = local.yielded_channel.take().unwrap_or(0);
        for channel_id in first_channel..num_channels {
            let lane = match channel_id {
                0 => &mut local.first,
                _ => &mut local.others[channel_id - 1],
            };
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
            let input = &stage.channels[channel_id];
            let channel = ChannelRuntime {
                index: channel_id,
                source: input.source(),
                pipes: input.pipes(),
                run: &stage.runs[channel_id],
                exec: self,
            };
            if channel.run.shares_pipes && !Self::may_run(&channel, &local.shared) {
                all_finished = false;
                continue;
            }

            // Operators see the channel's input id; the tagged context is kept per lane
            // and channel, so a step does not touch the reference count all lanes share.
            let input_id = input.input_id().unwrap_or(channel_id);
            let input_ctx = ctx.tagged(input_id, &mut lane.context);
            let out =
                match channel.step(input_ctx, thread_id, &mut lane.progress, &mut local.shared) {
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
    /// The first channel, in place: most stages have no other.
    first: LaneChannel<T>,
    others: Vec<LaneChannel<T>>,
    /// Per shared pipe of the stage ([`PipeRun::shared`]).
    shared: Vec<LanePipe>,
}

impl<T: PipelineTypes> TaskLocal<T> {
    fn new(num_channels: usize, num_shared: usize) -> Self {
        Self {
            yielded_channel: None,
            first: LaneChannel::default(),
            others: (1..num_channels).map(|_| LaneChannel::default()).collect(),
            shared: vec![LanePipe::default(); num_shared],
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

// Not derived: the context's types need no default.
impl<T: PipelineTypes> Default for LaneChannel<T> {
    fn default() -> Self {
        Self {
            finished: false,
            resumer: None,
            context: None,
            progress: ChannelLocal::default(),
        }
    }
}

/// Per-lane state of one pipe that several channels of the stage share.
#[derive(Clone, Default)]
struct LanePipe {
    /// The channel with output pending in the pipe.
    holder: Option<usize>,
    /// How many inputs of the pipe have delivered all of their batches.
    arrivals: usize,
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

/// One channel of a stage, as its lanes run it.
struct ChannelRuntime<'a, T: PipelineTypes> {
    index: usize,
    source: &'a SharedSourceOp<T>,
    pipes: &'a [SharedPipeOp<T>],
    run: &'a ChannelRun,
    exec: &'a ExecState<T>,
}

impl<T: PipelineTypes> ChannelRuntime<'_, T> {
    fn pipe_run(&self, position: usize) -> &PipeRun {
        &self.exec.stage.pipes[self.run.first_pipe + position]
    }

    /// The pipe's index among the lane's shared pipes, if another channel shares it.
    fn shared(&self, position: usize) -> Option<usize> {
        if self.run.shares_pipes {
            self.pipe_run(position).shared
        } else {
            None
        }
    }

    /// One step of this channel; `input_ctx` is tagged with its input id.
    fn step(
        &self,
        input_ctx: &TaskContext<T>,
        thread_id: ThreadId,
        local: &mut ChannelLocal,
        lane: &mut [LanePipe],
    ) -> BpResult<OpOutput<T::Batch>, T> {
        if self.exec.cancelled.load(Ordering::Acquire) {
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
            if local.arrived <= drain_id {
                local.arrived = drain_id + 1;
                // A pipe that is not shared has one input: this channel's.
                if let Some(pipe) = self.shared(drain_id) {
                    let arrivals = &mut lane[pipe].arrivals;
                    *arrivals += 1;
                    if *arrivals < self.pipe_run(drain_id).num_inputs {
                        local.draining = self.pipes.len();
                        return Ok(OpOutput::Finished(None));
                    }
                }
            }
            if !self
                .exec
                .draining
                .contains(&(self.run.first_pipe + drain_id))
            {
                local.draining += 1;
                continue;
            }
            let drain_out = self.pipes[drain_id].drain(input_ctx, thread_id)?;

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
        for (index, pipe) in self.pipes.iter().enumerate().skip(pipe_id) {
            let out = pipe.pipe(ctx, thread_id, input)?;
            if let Some(shared) = self.shared(index) {
                // Output the pipe must be re-entered for holds off the other channels.
                let pending = matches!(
                    out,
                    OpOutput::SourcePipeHasMore(_)
                        | OpOutput::Blocked(_)
                        | OpOutput::PipeYield
                        | OpOutput::PipeYieldBack
                );
                lane[shared].holder = pending.then_some(self.index);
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
        match self.exec.stage.sink.sink(ctx, thread_id, input)? {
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
        let stage = &self.stage;
        let implicit_sources = stage
            .channels
            .iter()
            .zip(&stage.runs)
            .filter(|(_, run)| run.implicit)
            .map(|(channel, _)| channel.source().name())
            .collect::<Vec<_>>();
        f.debug_struct("Pipelinexe")
            .field("name", &self.name)
            .field("channels", &stage.channels)
            .field("implicit_sources", &implicit_sources)
            .field("sink", &stage.sink.name())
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
            .field("dop", &self.dop())
            .finish_non_exhaustive()
    }
}
