//! The step rules of one channel on one lane, with the progress held by the caller.
//!
//! [`crate::PipeExec`] keeps a [`LaneProgress`] for each channel of each task instance
//! and steps it through a [`ChannelLane`]. A host that brings the batches itself, or
//! that wants them back instead of in a sink, can do the same without compiling a
//! pipeline and without a task group: the rules are this one copy.
//!
//! Such a host takes over what the runtime around the lanes does: it asks each pipe for
//! its drain when the stage starts, waits for the resumer of a `Blocked` output before
//! the next step, runs the task groups of the operators in their order, and runs
//! nothing more after an error or a panic. If an operator reads
//! [`TaskContext::input_id`], the host tags the context it passes
//! ([`TaskContext::with_input_id`]); a lane hands it on as it is.

use crate::operator::{OpOutput, SharedPipeOp, SharedSinkOp, SharedSourceOp};
use crate::pipeline_exec::PipeRun;
use crate::task::TaskContext;
use crate::types::{BpResult, PipelineTypes, ThreadId};

/// How far one lane of a channel has come. A new one has seen no batch.
#[derive(Debug, Default)]
pub struct LaneProgress {
    sinking: bool,
    pipe_stack: Vec<usize>,
    source_done: bool,
    /// The pipe position being drained.
    draining: usize,
    /// Pipe positions `0..arrived` have been told this channel's input is complete.
    arrived: usize,
    yielded: bool,
}

impl LaneProgress {
    /// Whether an operator must be entered again before the lane takes a new batch
    /// ([`ChannelLane::resume`]).
    pub fn is_pending(&self) -> bool {
        self.sinking || !self.pipe_stack.is_empty()
    }

    /// Whether [`ChannelLane::pull`] has read its source to the end. What the lane still
    /// returns then comes from batches that its pipes hold.
    pub fn source_ended(&self) -> bool {
        self.source_done
    }
}

/// One lane of a channel, borrowed for a step.
///
/// Every call does one step: it enters one source or pipe and carries what comes out as
/// far down as it goes. The output says how the step ended:
///
/// - `PipeSinkNeedsMore`: the batch is used up.
/// - `PipeEven(batch)`: a batch of the channel's result. Only a lane without a sink
///   returns it.
/// - `Blocked(resumer)`: take the next step once the resumer is resumed.
/// - `PipeYield`, then `PipeYieldBack`: a scheduling point before and after the next
///   step.
/// - `Finished(None)`: the lane has drained its pipes and is done.
///
/// # Panics
///
/// Every step panics if an operator violates the output contract documented on
/// [`OpOutput`], unless the binding reports it as an error
/// ([`PipelineTypes::protocol_error`]).
pub struct ChannelLane<'a, T: PipelineTypes> {
    pipes: &'a [SharedPipeOp<T>],
    sink: Option<&'a SharedSinkOp<T>>,
    /// The pipes to drain, ascending. `first_pipe` is the number of the first one here.
    draining: &'a [usize],
    first_pipe: usize,
    progress: &'a mut LaneProgress,
    sharing: Option<Sharing<'a>>,
}

/// What a lane's channels keep about the pipes that several of them list.
pub(crate) struct Sharing<'a> {
    /// The channel that steps.
    pub(crate) channel: usize,
    /// Per position of the channel's pipes.
    pub(crate) runs: &'a [PipeRun],
    /// Per shared pipe of the stage ([`PipeRun::shared`]).
    pub(crate) pipes: &'a mut [LanePipe],
}

/// Per-lane state of one pipe that several channels of the stage share.
#[derive(Clone, Default)]
pub(crate) struct LanePipe {
    /// The channel with output pending in the pipe.
    pub(crate) holder: Option<usize>,
    /// How many inputs of the pipe have delivered all of their batches.
    arrivals: usize,
}

impl Sharing<'_> {
    /// Whether the channel may run: no other channel has output pending in a pipe they
    /// share.
    pub(crate) fn may_run(&self) -> bool {
        let shared = self.runs.iter().filter_map(|run| run.shared);
        shared
            .map(|pipe| self.pipes[pipe].holder)
            .all(|holder| holder.is_none_or(|holder| holder == self.channel))
    }

    /// Output the pipe must be re-entered for holds off the other channels.
    fn hold(&mut self, position: usize, pending: bool) {
        if let Some(pipe) = self.runs[position].shared {
            self.pipes[pipe].holder = pending.then_some(self.channel);
        }
    }

    /// The channel's input of the pipe is complete. Whether that was the pipe's last
    /// input on this lane.
    fn arrive(&mut self, position: usize) -> bool {
        let run = &self.runs[position];
        run.shared.is_none_or(|pipe| {
            let arrivals = &mut self.pipes[pipe].arrivals;
            *arrivals += 1;
            *arrivals >= run.num_inputs
        })
    }
}

impl<'a, T: PipelineTypes> ChannelLane<'a, T> {
    /// A lane of a channel that shares no pipe with another one.
    ///
    /// `pipes` are the channel's pipes in this stage, and `draining` the positions in
    /// it, ascending, of those the stage drains: the pipes whose
    /// [`has_drain`](crate::PipeOperator::has_drain) is true when the stage starts and
    /// that do not run again in a later stage. Every step of the stage passes the same
    /// ones. Without a `sink`, the steps return the batches that come out of the last
    /// pipe.
    pub fn new(
        pipes: &'a [SharedPipeOp<T>],
        sink: Option<&'a SharedSinkOp<T>>,
        draining: &'a [usize],
        progress: &'a mut LaneProgress,
    ) -> Self {
        Self {
            pipes,
            sink,
            draining,
            first_pipe: 0,
            progress,
            sharing: None,
        }
    }

    /// The lane as part of a stage: `draining` counts the pipes of every channel, this
    /// one's from `first_pipe`, and `sharing` is given if another channel lists one of
    /// them.
    pub(crate) fn in_stage(self, first_pipe: usize, sharing: Option<Sharing<'a>>) -> Self {
        Self {
            first_pipe,
            sharing,
            ..self
        }
    }

    /// Hands the lane its next batch, as a source would.
    ///
    /// # Panics
    ///
    /// Panics if the lane [is pending](LaneProgress::is_pending), or if
    /// [`finish`](Self::finish) has begun to drain its pipes: what they made of the batch
    /// would never come out.
    pub fn offer(
        &mut self,
        ctx: &TaskContext<T>,
        thread_id: ThreadId,
        batch: T::Batch,
    ) -> BpResult<OpOutput<T::Batch>, T> {
        assert!(
            !self.progress.is_pending(),
            "the lane must be resumed first"
        );
        assert!(
            self.progress.arrived == 0,
            "the lane takes no batch once its pipes are drained"
        );
        self.pipe_step(ctx, thread_id, 0, Some(batch))
    }

    /// Enters the operator that has more to do for an earlier batch: the sink if it was
    /// blocked, else the innermost pipe.
    ///
    /// # Panics
    ///
    /// Panics if the lane is not [pending](LaneProgress::is_pending).
    pub fn resume(
        &mut self,
        ctx: &TaskContext<T>,
        thread_id: ThreadId,
    ) -> BpResult<OpOutput<T::Batch>, T> {
        if std::mem::take(&mut self.progress.sinking) {
            return self.sink_step(ctx, thread_id, None);
        }
        let pipe_id = self.progress.pipe_stack.pop();
        let pipe_id = pipe_id.expect("the lane has nothing to resume");
        self.pipe_step(ctx, thread_id, pipe_id, None)
    }

    /// One step after the last batch: what is still pending, then the drains, in the
    /// order of the pipes.
    pub fn finish(
        &mut self,
        ctx: &TaskContext<T>,
        thread_id: ThreadId,
    ) -> BpResult<OpOutput<T::Batch>, T> {
        if self.progress.is_pending() {
            return self.resume(ctx, thread_id);
        }
        // A pipe with several inputs is drained by the last of them to get here; the
        // channel finishes at the pipe otherwise.
        while self.progress.draining < self.pipes.len() {
            let drain_id = self.progress.draining;
            if self.progress.arrived <= drain_id {
                self.progress.arrived = drain_id + 1;
                // A pipe that is not shared has one input: this channel's.
                let sharing = self.sharing.as_mut();
                if !sharing.is_none_or(|sharing| sharing.arrive(drain_id)) {
                    self.progress.draining = self.pipes.len();
                    return Ok(OpOutput::Finished(None));
                }
            }
            if !self.draining.contains(&(self.first_pipe + drain_id)) {
                self.progress.draining += 1;
                continue;
            }
            let drain_out = self.pipes[drain_id].drain(ctx, thread_id)?;

            if self.progress.yielded {
                if !matches!(drain_out, OpOutput::PipeYieldBack) {
                    return violation::<T>(format!(
                        "drain yield handshake must resume with PIPE_YIELD_BACK, got {}",
                        drain_out.label()
                    ));
                }
                self.progress.yielded = false;
                return Ok(OpOutput::PipeYieldBack);
            }

            match drain_out {
                OpOutput::PipeYield => {
                    self.progress.yielded = true;
                    return Ok(OpOutput::PipeYield);
                }
                OpOutput::Blocked(resumer) => return Ok(OpOutput::Blocked(resumer)),
                OpOutput::SourcePipeHasMore(batch) => {
                    return self.pipe_step(ctx, thread_id, drain_id + 1, Some(batch));
                }
                OpOutput::Finished(batch) => {
                    self.progress.draining += 1;
                    if let Some(batch) = batch {
                        return self.pipe_step(ctx, thread_id, drain_id + 1, Some(batch));
                    }
                }
                other => return violation::<T>(format!("invalid drain output: {}", other.label())),
            }
        }

        Ok(OpOutput::Finished(None))
    }

    /// One step of a lane that reads `source`, to its end.
    pub fn pull(
        &mut self,
        ctx: &TaskContext<T>,
        thread_id: ThreadId,
        source: &SharedSourceOp<T>,
    ) -> BpResult<OpOutput<T::Batch>, T> {
        if self.progress.is_pending() {
            return self.resume(ctx, thread_id);
        }
        if !self.progress.source_done {
            match source.source(ctx, thread_id)? {
                OpOutput::Blocked(resumer) => return Ok(OpOutput::Blocked(resumer)),
                OpOutput::Finished(batch) => {
                    self.progress.source_done = true;
                    if batch.is_some() {
                        return self.pipe_step(ctx, thread_id, 0, batch);
                    }
                }
                OpOutput::SourcePipeHasMore(batch) => {
                    return self.pipe_step(ctx, thread_id, 0, Some(batch));
                }
                other => {
                    return violation::<T>(format!("invalid source output: {}", other.label()))
                }
            }
        }
        self.finish(ctx, thread_id)
    }

    fn pipe_step(
        &mut self,
        ctx: &TaskContext<T>,
        thread_id: ThreadId,
        pipe_id: usize,
        mut input: Option<T::Batch>,
    ) -> BpResult<OpOutput<T::Batch>, T> {
        for (index, pipe) in self.pipes.iter().enumerate().skip(pipe_id) {
            let out = pipe.pipe(ctx, thread_id, input)?;
            if let Some(sharing) = &mut self.sharing {
                let pending = matches!(
                    out,
                    OpOutput::SourcePipeHasMore(_)
                        | OpOutput::Blocked(_)
                        | OpOutput::PipeYield
                        | OpOutput::PipeYieldBack
                );
                sharing.hold(index, pending);
            }

            if self.progress.yielded {
                if !matches!(out, OpOutput::PipeYieldBack) {
                    return violation::<T>(format!(
                        "pipe yield handshake must resume with PIPE_YIELD_BACK, got {}",
                        out.label()
                    ));
                }
                self.progress.pipe_stack.push(index);
                self.progress.yielded = false;
                return Ok(OpOutput::PipeYieldBack);
            }

            match out {
                OpOutput::PipeYield => {
                    self.progress.pipe_stack.push(index);
                    self.progress.yielded = true;
                    return Ok(OpOutput::PipeYield);
                }
                OpOutput::Blocked(resumer) => {
                    self.progress.pipe_stack.push(index);
                    return Ok(OpOutput::Blocked(resumer));
                }
                OpOutput::PipeSinkNeedsMore => return Ok(OpOutput::PipeSinkNeedsMore),
                OpOutput::PipeEven(batch) => {
                    input = Some(batch);
                }
                OpOutput::SourcePipeHasMore(batch) => {
                    self.progress.pipe_stack.push(index);
                    input = Some(batch);
                }
                other => return violation::<T>(format!("invalid pipe output: {}", other.label())),
            }
        }

        self.sink_step(ctx, thread_id, input)
    }

    fn sink_step(
        &mut self,
        ctx: &TaskContext<T>,
        thread_id: ThreadId,
        input: Option<T::Batch>,
    ) -> BpResult<OpOutput<T::Batch>, T> {
        let Some(sink) = self.sink else {
            // Only a sink that was blocked is entered without a batch.
            return Ok(OpOutput::PipeEven(input.expect("the last pipe's batch")));
        };
        match sink.sink(ctx, thread_id, input)? {
            OpOutput::PipeSinkNeedsMore => Ok(OpOutput::PipeSinkNeedsMore),
            OpOutput::Blocked(resumer) => {
                self.progress.sinking = true;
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
