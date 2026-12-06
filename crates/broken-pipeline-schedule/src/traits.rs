//! Scheduler error type, the [`ScheduleTypes`] binding, and protocol re-exports.

use std::fmt;

#[cfg(feature = "arrow")]
use arrow_schema::ArrowError;
#[cfg(feature = "arrow")]
use broken_pipeline::traits::arrow::ArrowTypes;
use broken_pipeline::PipelineTypes;

pub use broken_pipeline::compile;
pub use broken_pipeline::{
    Awaiter, Continuation, OpOutput, PipeExec, PipeOperator, Pipeline, PipelineChannel,
    PipelineExec, Pipelinexe, Resumer, SharedAwaiter, SharedPipeOp, SharedResumer, SharedSinkOp,
    SharedSourceOp, SinkExec, SinkOperator, SourceExec, SourceOperator, Task, TaskHint,
    TaskHintType, TaskId, TaskStatus, ThreadId,
};

/// Errors raised by the schedule layer itself (as opposed to task errors).
///
/// They reach callers through [`ScheduleTypes::from_schedule_error`].
#[derive(Debug, Clone, Eq, PartialEq)]
#[non_exhaustive]
pub enum ScheduleError {
    /// An awaiter was created without resumers.
    EmptyResumers {
        /// Awaiter type name.
        awaiter: &'static str,
    },
    /// An awaiter was created with `num_readies` outside `1..=resumers.len()`: it
    /// could never become ready, or would be ready at once.
    InvalidReadyCount {
        /// Awaiter type name.
        awaiter: &'static str,
        /// The rejected count.
        num_readies: usize,
        /// How many resumers the awaiter was given.
        num_resumers: usize,
    },
    /// An awaiter was given the same resumer twice, which would count it twice.
    DuplicateResumer {
        /// Awaiter type name.
        awaiter: &'static str,
    },
    /// An awaiter received a resumer created by a different scheduler.
    UnexpectedResumerType {
        /// Awaiter type name.
        awaiter: &'static str,
        /// Resumer type the awaiter requires.
        expected: &'static str,
    },
    /// A task returned an awaiter created by a different scheduler.
    UnexpectedAwaiterType {
        /// Awaiter type the scheduler requires.
        expected: &'static str,
    },
    /// A panic escaped a scheduler's own code on one of its threads, outside any task
    /// or continuation step (whose panics are [`ScheduleError::TaskPanicked`]): from
    /// user code it runs there, such as a `Drop` impl of a value the group lets go of,
    /// or [`ScheduleTypes::from_schedule_error`] for another error. The group fails
    /// with this error instead of never completing.
    TaskGroupThreadPanicked,
    /// A task or continuation panicked; the panic was caught.
    TaskPanicked {
        /// Task or continuation name.
        task: String,
        /// Panic message.
        message: String,
    },
    /// The scheduler could not spawn its worker threads.
    ThreadSpawnFailed {
        /// OS error description.
        reason: String,
    },
    /// A worker thread of a pool-based scheduler waited for a group that the same pools
    /// run, which could deadlock. The group was cancelled instead (or, for
    /// [`crate::run_pipeline`], nothing was started).
    WaitFromPoolWorker,
}

impl fmt::Display for ScheduleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyResumers { awaiter } => {
                write!(f, "{awaiter}: empty resumers")
            }
            Self::InvalidReadyCount {
                awaiter,
                num_readies,
                num_resumers,
            } => write!(
                f,
                "{awaiter}: num_readies must be in 1..={num_resumers}, got {num_readies}"
            ),
            Self::DuplicateResumer { awaiter } => {
                write!(f, "{awaiter}: the same resumer was given twice")
            }
            Self::UnexpectedResumerType { awaiter, expected } => {
                write!(f, "{awaiter}: unexpected resumer type, expected {expected}")
            }
            Self::UnexpectedAwaiterType { expected } => {
                write!(f, "unexpected awaiter type, expected {expected}")
            }
            Self::TaskGroupThreadPanicked => write!(f, "task group thread panicked"),
            Self::TaskPanicked { task, message } => {
                write!(f, "task '{task}' panicked: {message}")
            }
            Self::ThreadSpawnFailed { reason } => {
                write!(f, "failed to spawn scheduler thread: {reason}")
            }
            Self::WaitFromPoolWorker => write!(
                f,
                "a pool worker waited for a task group of its own pools (it could \
                 deadlock); the wait was refused"
            ),
        }
    }
}

impl std::error::Error for ScheduleError {}

/// [`PipelineTypes`] that can be driven by the schedulers in this crate.
///
/// Errors must be `Send` (they cross scheduler threads), and there must be a way to
/// turn a [`ScheduleError`] into the pipeline's error type.
pub trait ScheduleTypes: PipelineTypes<Error: Send + 'static> + 'static {
    /// Converts a scheduler-local error into the pipeline error type.
    fn from_schedule_error(error: ScheduleError) -> Self::Error;
}

#[cfg(feature = "arrow")]
impl ScheduleTypes for ArrowTypes {
    fn from_schedule_error(error: ScheduleError) -> Self::Error {
        ArrowError::ComputeError(error.to_string())
    }
}
