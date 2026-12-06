//! Operator protocol: sources, pipes and sinks, and the [`OpOutput`] signal they
//! return to the pipeline runtime.
//!
//! Callbacks are push-style. A pipe or sink receives `Some(batch)` for new upstream
//! input and `None` when the runtime *re-enters* it to continue from internal state
//! (after [`OpOutput::SourcePipeHasMore`], after a blocked wait, or as part of the
//! yield handshake). Re-entering is distinct from [`crate::Resumer::resume`], which is
//! only the wake-up mechanism for [`OpOutput::Blocked`].
//!
//! Every callback receives a [`ThreadId`] lane; [`crate::PipeExec`] never calls the
//! same lane concurrently, but different lanes run in parallel, so operators must be
//! safe to call from several lanes at once (shared sinks in particular).
//!
//! The operator traits require `Send + Sync` unless the `send` feature is off (see
//! [`crate::MaybeSend`]), in which case the host runs every lane on one thread.

use std::fmt;
use std::sync::Arc;

use crate::task::{SharedResumer, TaskContext, TaskGroup};
use crate::types::{BpResult, MaybeSend, MaybeSync, PipelineTypes, ThreadId};

/// Flow-control and execution-control signal returned by operator callbacks.
///
/// Allowed outputs per callback (enforced by [`crate::PipeExec`]):
///
/// | Callback | Allowed outputs |
/// |---|---|
/// | [`SourceOperator::source`] | `SourcePipeHasMore`, `Finished`, `Blocked` |
/// | [`PipeOperator::pipe`] | `PipeSinkNeedsMore`, `PipeEven`, `SourcePipeHasMore`, `Blocked`, `PipeYield` then `PipeYieldBack` |
/// | [`PipeOperator::drain`] | `SourcePipeHasMore`, `Finished`, `Blocked`, `PipeYield` then `PipeYieldBack` |
/// | [`SinkOperator::sink`] | `PipeSinkNeedsMore`, `Blocked` |
pub enum OpOutput<B> {
    /// Needs more upstream input; produced nothing. The normal result of a sink.
    PipeSinkNeedsMore,
    /// Produced one batch and can accept another input immediately.
    PipeEven(B),
    /// Produced one batch and has more pending: re-enter (with `None`) before giving
    /// it new input.
    SourcePipeHasMore(B),
    /// Cannot progress until the resumer is resumed (IO, backpressure, ...).
    Blocked(SharedResumer),
    /// Requests a scheduling point before a long synchronous step (for example
    /// spilling). Surfaces as [`crate::TaskStatus::Yield`].
    PipeYield,
    /// Returned on the first re-entry after `PipeYield`: the long step is done and
    /// execution can move back to a CPU-oriented pool.
    PipeYieldBack,
    /// End of stream, optionally with a final batch.
    Finished(Option<B>),
    /// Cancellation marker the reference runtime uses internally. Operators must not
    /// return it: doing so is a protocol violation (see
    /// [`PipelineTypes::protocol_error`]).
    Cancelled,
}

/// Batches are printed with their own `Debug`; resumers print as `Blocked(..)`.
impl<B: fmt::Debug> fmt::Debug for OpOutput<B> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PipeSinkNeedsMore => f.write_str("PipeSinkNeedsMore"),
            Self::PipeEven(batch) => f.debug_tuple("PipeEven").field(batch).finish(),
            Self::SourcePipeHasMore(batch) => {
                f.debug_tuple("SourcePipeHasMore").field(batch).finish()
            }
            Self::Blocked(_) => f.write_str("Blocked(..)"),
            Self::PipeYield => f.write_str("PipeYield"),
            Self::PipeYieldBack => f.write_str("PipeYieldBack"),
            Self::Finished(batch) => f.debug_tuple("Finished").field(batch).finish(),
            Self::Cancelled => f.write_str("Cancelled"),
        }
    }
}

impl<B> OpOutput<B> {
    /// Whether this is [`OpOutput::PipeSinkNeedsMore`].
    pub fn is_pipe_sink_needs_more(&self) -> bool {
        matches!(self, Self::PipeSinkNeedsMore)
    }

    /// Whether this is [`OpOutput::PipeEven`].
    pub fn is_pipe_even(&self) -> bool {
        matches!(self, Self::PipeEven(_))
    }

    /// Whether this is [`OpOutput::SourcePipeHasMore`].
    pub fn is_source_pipe_has_more(&self) -> bool {
        matches!(self, Self::SourcePipeHasMore(_))
    }

    /// Whether this is [`OpOutput::Blocked`].
    pub fn is_blocked(&self) -> bool {
        matches!(self, Self::Blocked(_))
    }

    /// Whether this is [`OpOutput::PipeYield`].
    pub fn is_pipe_yield(&self) -> bool {
        matches!(self, Self::PipeYield)
    }

    /// Whether this is [`OpOutput::PipeYieldBack`].
    pub fn is_pipe_yield_back(&self) -> bool {
        matches!(self, Self::PipeYieldBack)
    }

    /// Whether this is [`OpOutput::Finished`].
    pub fn is_finished(&self) -> bool {
        matches!(self, Self::Finished(_))
    }

    /// Whether this is [`OpOutput::Cancelled`].
    pub fn is_cancelled(&self) -> bool {
        matches!(self, Self::Cancelled)
    }

    /// The resumer of an [`OpOutput::Blocked`] output.
    pub fn resumer(&self) -> Option<&SharedResumer> {
        match self {
            Self::Blocked(resumer) => Some(resumer),
            _ => None,
        }
    }

    /// Upper-case name of the output, matching the C++ `ToString()`.
    pub fn label(&self) -> &'static str {
        match self {
            Self::PipeSinkNeedsMore => "PIPE_SINK_NEEDS_MORE",
            Self::PipeEven(_) => "PIPE_EVEN",
            Self::SourcePipeHasMore(_) => "SOURCE_PIPE_HAS_MORE",
            Self::Blocked(_) => "BLOCKED",
            Self::PipeYield => "PIPE_YIELD",
            Self::PipeYieldBack => "PIPE_YIELD_BACK",
            Self::Finished(_) => "FINISHED",
            Self::Cancelled => "CANCELLED",
        }
    }
}

/// Shared handle to a source operator.
pub type SharedSourceOp<T> = Arc<dyn SourceOperator<T>>;
/// Shared handle to a pipe operator.
pub type SharedPipeOp<T> = Arc<dyn PipeOperator<T>>;
/// Shared handle to a sink operator.
pub type SharedSinkOp<T> = Arc<dyn SinkOperator<T>>;

/// Produces batches at the head of a channel.
pub trait SourceOperator<T: PipelineTypes>: MaybeSend + MaybeSync {
    /// Operator name (informational).
    fn name(&self) -> &str;

    /// Produces the next batch for lane `thread_id`: `SourcePipeHasMore(batch)`,
    /// `Finished(optional batch)` at end of stream, or `Blocked(resumer)`.
    fn source(&self, ctx: &TaskContext<T>, thread_id: ThreadId) -> BpResult<OpOutput<T::Batch>, T>;

    /// Task groups the host schedules before the stage that calls [`Self::source`]
    /// (for example preparatory CPU work).
    fn frontend(&self) -> Vec<TaskGroup<T>> {
        Vec::new()
    }

    /// Optional task group the host typically schedules ahead as IO-readiness work.
    ///
    /// It must end on its own once its work is done: a host waits for it before
    /// reporting the pipeline finished (`run_pipeline` in `broken-pipeline-schedule`
    /// does), so a backend written as a service that runs until cancelled keeps a
    /// successful run from ever returning. A failing or cancelled run cancels it.
    fn backend(&self) -> Option<TaskGroup<T>> {
        None
    }
}

/// Transforms batches in the middle of a channel.
pub trait PipeOperator<T: PipelineTypes>: MaybeSend + MaybeSync {
    /// Operator name (informational).
    fn name(&self) -> &str;

    /// Consumes `input` (`Some` for a new upstream batch, `None` on re-entry) and
    /// reports what happened; see [`OpOutput`] for the allowed outputs.
    fn pipe(
        &self,
        ctx: &TaskContext<T>,
        thread_id: ThreadId,
        input: Option<T::Batch>,
    ) -> BpResult<OpOutput<T::Batch>, T>;

    /// Whether [`Self::drain`] must be called after the upstream source finished.
    fn has_drain(&self) -> bool {
        false
    }

    /// Flushes tail output that can only be produced at end of stream. Only called
    /// when [`Self::has_drain`] is `true`, once per lane, after every upstream input
    /// of the pipe on that lane is exhausted: for a pipe shared by several channels,
    /// after all of them; for a pipe that also runs in a later stage (after a pipe with
    /// an implicit source), in the last such stage.
    fn drain(
        &self,
        _ctx: &TaskContext<T>,
        _thread_id: ThreadId,
    ) -> BpResult<OpOutput<T::Batch>, T> {
        let message = format!(
            "pipe '{}' reports has_drain() but does not implement drain()",
            self.name()
        );
        match T::protocol_error(&message) {
            Some(error) => Err(error),
            None => panic!("operator protocol violation: {message}"),
        }
    }

    /// Returning a source splits the pipeline here: the operators after this pipe
    /// become a new stage rooted at the returned source (for example the post-probe
    /// scan of a right outer hash join). Called once by [`crate::compile()`].
    fn implicit_source(&self) -> Option<SharedSourceOp<T>> {
        None
    }
}

/// Consumes the output of every channel of a stage.
pub trait SinkOperator<T: PipelineTypes>: MaybeSend + MaybeSync {
    /// Operator name (informational).
    fn name(&self) -> &str;

    /// Consumes `input` (`Some` for a new batch, `None` on re-entry after a blocked
    /// wait): `PipeSinkNeedsMore` on success or `Blocked(resumer)` for backpressure.
    /// Must not return batches.
    ///
    /// `Blocked` does not hand the batch back: the sink has taken it, and the runtime
    /// re-enters the sink with `None` for that channel once the resumer is resumed.
    /// Every channel of a stage feeds the one sink, interleaved on each lane: while the
    /// sink has one channel blocked, another channel may bring it a batch on the same
    /// lane. A sink applying backpressure per lane blocks that channel too (returning
    /// the same resumer is fine; a blocked task waits on each resumer once).
    fn sink(
        &self,
        ctx: &TaskContext<T>,
        thread_id: ThreadId,
        input: Option<T::Batch>,
    ) -> BpResult<OpOutput<T::Batch>, T>;

    /// Task groups the host schedules after every stage feeding this sink finished
    /// (for example building a hash table from the ingested data).
    fn frontend(&self) -> Vec<TaskGroup<T>> {
        Vec::new()
    }

    /// Optional task group the host typically schedules ahead as IO-readiness work.
    ///
    /// It must end on its own once its work is done: a host waits for it before
    /// reporting the pipeline finished (`run_pipeline` in `broken-pipeline-schedule`
    /// does), so a backend written as a service that runs until cancelled keeps a
    /// successful run from ever returning. A failing or cancelled run cancels it.
    fn backend(&self) -> Option<TaskGroup<T>> {
        None
    }

    /// Host-orchestration hook to chain this sink's output into a later pipeline
    /// (for example emitting aggregation results). Not used by [`crate::compile()`].
    fn implicit_source(&self) -> Option<SharedSourceOp<T>> {
        None
    }
}
