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

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use crate::operator::{OpOutput, SharedPipeOp, SharedSinkOp, SharedSourceOp};
use crate::pipeline::PipelineChannel;
use crate::task::{SharedResumer, Task, TaskContext, TaskGroup, TaskStatus};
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
    name: String,
    channels: Vec<PipelineChannel<T>>,
    implicit_sources: Vec<SharedSourceOp<T>>,
    sink: SharedSinkOp<T>,
    dop: usize,
}

impl<T: PipelineTypes> Clone for Pipelinexe<T> {
    fn clone(&self) -> Self {
        Self {
            name: self.name.clone(),
            channels: self.channels.clone(),
            implicit_sources: self.implicit_sources.to_vec(),
            sink: Arc::clone(&self.sink),
            dop: self.dop,
        }
    }
}

impl<T: PipelineTypes> Pipelinexe<T> {
    pub(crate) fn new(
        name: String,
        channels: Vec<PipelineChannel<T>>,
        implicit_sources: Vec<SharedSourceOp<T>>,
        sink: SharedSinkOp<T>,
        dop: usize,
    ) -> Self {
        Self {
            name,
            channels,
            implicit_sources,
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
        PipeExec::new(
            self.name.clone(),
            self.channels.clone(),
            Arc::clone(&self.sink),
            self.dop,
        )
    }
}

/// A compiled pipeline: ordered stages plus the sink's frontend/backend task groups.
pub struct PipelineExec<T: PipelineTypes> {
    name: String,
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
        name: String,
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
/// the lane the scheduler picked for it.
pub struct PipeExec<T: PipelineTypes> {
    name: String,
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
    pub(crate) fn new(
        name: String,
        channels: Vec<PipelineChannel<T>>,
        sink: SharedSinkOp<T>,
        dop: usize,
    ) -> Self {
        Self {
            name,
            dop,
            exec: Arc::new(ExecState::new(channels, sink, dop)),
        }
    }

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
        let task = Task::new(self.name.clone(), move |ctx, task_id| {
            exec.step(ctx, task_id)
        });
        TaskGroup::new(self.name.clone(), task, self.dop)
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
    /// locks are uncontended under a contract-abiding scheduler.
    tasks: Vec<Mutex<TaskLocal>>,
    cancelled: AtomicBool,
}

impl<T: PipelineTypes> ExecState<T> {
    fn new(channels: Vec<PipelineChannel<T>>, sink: SharedSinkOp<T>, dop: usize) -> Self {
        let channels = channels
            .into_iter()
            .enumerate()
            .map(|(channel_index, channel)| {
                let input_id = channel.input_id().unwrap_or(channel_index);
                ChannelRuntime::new(channel, input_id, Arc::clone(&sink))
            })
            .collect::<Vec<_>>();
        let tasks = (0..dop)
            .map(|_| Mutex::new(TaskLocal::new(channels.len())))
            .collect();

        Self {
            channels,
            tasks,
            cancelled: AtomicBool::new(false),
        }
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
            if local.finished[channel_id] {
                continue;
            }

            if let Some(resumer) = local.resumers[channel_id].as_ref() {
                if resumer.is_resumed() {
                    local.resumers[channel_id] = None;
                } else {
                    push_unique(&mut blocked_resumers, resumer);
                    all_finished = false;
                    continue;
                }
            }

            let out = match self.channels[channel_id].step(
                ctx,
                thread_id,
                &mut local.channels[channel_id],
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
                local.finished[channel_id] = true;
            } else {
                all_finished = false;
            }

            if let OpOutput::Blocked(resumer) = &out {
                local.resumers[channel_id] = Some(Arc::clone(resumer));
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

/// State owned by one task instance.
struct TaskLocal {
    finished: Vec<bool>,
    resumers: Vec<Option<SharedResumer>>,
    yielded_channel: Option<usize>,
    channels: Vec<ChannelLocal>,
}

impl TaskLocal {
    fn new(num_channels: usize) -> Self {
        Self {
            finished: vec![false; num_channels],
            resumers: vec![None; num_channels],
            yielded_channel: None,
            channels: (0..num_channels).map(|_| ChannelLocal::default()).collect(),
        }
    }
}

/// Per-task-instance progress of one channel.
#[derive(Default)]
struct ChannelLocal {
    sinking: bool,
    pipe_stack: Vec<usize>,
    source_done: bool,
    draining: usize,
    yielded: bool,
}

/// Immutable description of one channel, shared by all task instances.
struct ChannelRuntime<T: PipelineTypes> {
    input_id: usize,
    source: SharedSourceOp<T>,
    pipes: Vec<SharedPipeOp<T>>,
    sink: SharedSinkOp<T>,
    drain_ids: Vec<usize>,
}

impl<T: PipelineTypes> ChannelRuntime<T> {
    fn new(channel: PipelineChannel<T>, input_id: usize, sink: SharedSinkOp<T>) -> Self {
        let drain_ids = channel
            .pipes()
            .iter()
            .enumerate()
            .filter_map(|(index, pipe)| pipe.has_drain().then_some(index))
            .collect::<Vec<_>>();

        Self {
            input_id,
            source: Arc::clone(channel.source()),
            pipes: channel.pipes().to_vec(),
            sink,
            drain_ids,
        }
    }

    fn step(
        &self,
        ctx: &TaskContext<T>,
        thread_id: ThreadId,
        local: &mut ChannelLocal,
        cancelled: &AtomicBool,
    ) -> BpResult<OpOutput<T::Batch>, T> {
        if cancelled.load(Ordering::Acquire) {
            return Ok(OpOutput::Cancelled);
        }

        let input_ctx = ctx.with_input_id(self.input_id);

        if local.sinking {
            local.sinking = false;
            return self.sink_step(&input_ctx, thread_id, local, None);
        }

        if let Some(pipe_id) = local.pipe_stack.pop() {
            return self.pipe_step(&input_ctx, thread_id, local, pipe_id, None);
        }

        if !local.source_done {
            match self.source.source(&input_ctx, thread_id)? {
                OpOutput::Blocked(resumer) => return Ok(OpOutput::Blocked(resumer)),
                OpOutput::Finished(batch) => {
                    local.source_done = true;
                    if let Some(batch) = batch {
                        return self.pipe_step(&input_ctx, thread_id, local, 0, Some(batch));
                    }
                }
                OpOutput::SourcePipeHasMore(batch) => {
                    return self.pipe_step(&input_ctx, thread_id, local, 0, Some(batch));
                }
                other => {
                    return violation::<T>(format!("invalid source output: {}", other.label()))
                }
            }
        }

        while local.draining < self.drain_ids.len() {
            let drain_id = self.drain_ids[local.draining];
            let drain_out = self.pipes[drain_id].drain(&input_ctx, thread_id)?;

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
                    return self.pipe_step(&input_ctx, thread_id, local, drain_id + 1, Some(batch));
                }
                OpOutput::Finished(batch) => {
                    local.draining += 1;
                    if let Some(batch) = batch {
                        return self.pipe_step(
                            &input_ctx,
                            thread_id,
                            local,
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
        pipe_id: usize,
        mut input: Option<T::Batch>,
    ) -> BpResult<OpOutput<T::Batch>, T> {
        for index in pipe_id..self.pipes.len() {
            let out = self.pipes[index].pipe(ctx, thread_id, input)?;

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
