//! Identifiers, the [`PipelineTypes`] binding that parameterizes the protocol, and the
//! [`MaybeSend`] / [`MaybeSync`] bounds controlled by the `send` feature.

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
    ///
    /// It must be `Send + Sync` when the `send` feature is on (see [`MaybeSend`]).
    type Context: MaybeSend + MaybeSync + 'static;

    /// Turns a broken operator protocol into an error: an operator returned an output
    /// its role does not allow (see [`crate::OpOutput`]), such as a sink returning
    /// `PipeEven` or any operator returning `Cancelled`.
    ///
    /// The default returns `None` and the runtime panics with `message`, because
    /// carrying on would drop or misroute batches. Return `Some(error)` to fail the
    /// plan with `error` instead, exactly as if the operator had returned it.
    fn protocol_error(message: &str) -> Option<Self::Error> {
        let _ = message;
        None
    }
}

/// `Result` whose error type is the pipeline's [`PipelineTypes::Error`].
pub type BpResult<T, Types> = std::result::Result<T, <Types as PipelineTypes>::Error>;

/// `Send` when the `send` feature is on (the default), nothing otherwise.
///
/// Broken Pipeline bounds operators, resumers, awaiters, their factories, task and
/// continuation functions and [`PipelineTypes::Context`] by `MaybeSend + MaybeSync`
/// instead of `Send + Sync`, so a host whose lanes all run on one thread can turn
/// `send` off and use types holding an `Rc` or a `Cell`.
///
/// The feature is global to a build: if any crate in the dependency graph enables
/// `broken-pipeline/send` (`broken-pipeline-schedule` does), the bounds are
/// `Send + Sync` everywhere. Every type implements this trait whenever it implements
/// `Send`, so there is nothing to implement by hand.
#[cfg(feature = "send")]
pub trait MaybeSend: Send {}

#[cfg(feature = "send")]
impl<X: Send + ?Sized> MaybeSend for X {}

/// `Send` when the `send` feature is on (the default), nothing otherwise.
///
/// Broken Pipeline bounds operators, resumers, awaiters, their factories, task and
/// continuation functions and [`PipelineTypes::Context`] by `MaybeSend + MaybeSync`
/// instead of `Send + Sync`, so a host whose lanes all run on one thread can turn
/// `send` off and use types holding an `Rc` or a `Cell`.
///
/// The feature is global to a build: if any crate in the dependency graph enables
/// `broken-pipeline/send` (`broken-pipeline-schedule` does), the bounds are
/// `Send + Sync` everywhere. The `send` feature is off in this build, so every type
/// implements this trait.
#[cfg(not(feature = "send"))]
pub trait MaybeSend {}

#[cfg(not(feature = "send"))]
impl<X: ?Sized> MaybeSend for X {}

/// `Sync` when the `send` feature is on (the default), nothing otherwise.
///
/// The counterpart of [`MaybeSend`]; see there. Every type implements this trait
/// whenever it implements `Sync`, so there is nothing to implement by hand.
#[cfg(feature = "send")]
pub trait MaybeSync: Sync {}

#[cfg(feature = "send")]
impl<X: Sync + ?Sized> MaybeSync for X {}

/// `Sync` when the `send` feature is on (the default), nothing otherwise.
///
/// The counterpart of [`MaybeSend`]; see there. The `send` feature is off in this
/// build, so every type implements this trait.
#[cfg(not(feature = "send"))]
pub trait MaybeSync {}

#[cfg(not(feature = "send"))]
impl<X: ?Sized> MaybeSync for X {}
