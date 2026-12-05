//! Identifiers and the [`PipelineTypes`] binding that parameterizes the protocol.

/// Index of a task instance within its [`crate::TaskGroup`] (`0..num_tasks`).
pub type TaskId = usize;

/// Execution lane passed to operator callbacks. [`crate::PipeExec`] uses
/// `ThreadId = TaskId`, so operators can keep per-lane state indexed by it.
pub type ThreadId = usize;

/// Binds the protocol to concrete batch, error and query-context types.
///
/// This is the Rust counterpart of the C++ `Traits` / `PipelineBreaker` concept:
/// Broken Pipeline never inspects batches or errors, it only moves them around.
///
/// ```
/// use broken_pipeline::PipelineTypes;
///
/// struct MyTypes;
///
/// impl PipelineTypes for MyTypes {
///     type Batch = Vec<u64>;
///     type Error = String;
///     type Context = (); // query-level state shared by every task
/// }
/// ```
pub trait PipelineTypes {
    /// The unit of data flowing between operators.
    type Batch;
    /// The error type returned by operators and tasks.
    type Error;
    /// Query-level state reachable from every [`crate::TaskContext`].
    type Context: Send + Sync + 'static;
}

/// `Result` whose error type is the pipeline's [`PipelineTypes::Error`].
pub type BpResult<T, Types> = std::result::Result<T, <Types as PipelineTypes>::Error>;
