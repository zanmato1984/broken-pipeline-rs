//! The task protocol between a pipeline runtime and a scheduler.
//!
//! A [`Task`] is a small-step, re-entrant function: a scheduler calls it repeatedly
//! until it returns [`TaskStatus::Finished`], [`TaskStatus::Cancelled`] or an error. A
//! [`TaskGroup`] is `num_tasks` parallel instances of one task plus an optional
//! [`Continuation`] that runs once after all of them finished.
//!
//! Blocking is expressed with scheduler-owned primitives instead of blocked threads:
//! operators return a [`Resumer`] created by [`TaskContext::make_resumer`]; the task
//! groups resumers into an [`Awaiter`] with [`TaskContext::make_awaiter`] and returns
//! [`TaskStatus::Blocked`]; some event source later calls [`Resumer::resume`] and the
//! scheduler runs the task again.

use std::any::Any;
use std::fmt;
use std::sync::Arc;

use crate::name::Name;
use crate::types::{BpResult, MaybeSend, MaybeSync, PipelineTypes, TaskId};

/// Scheduler-owned wake-up primitive for a blocked operator.
///
/// Created through [`TaskContext::make_resumer`]. Whoever satisfies the awaited
/// condition (an IO callback, another operator, ...) calls [`Resumer::resume`].
pub trait Resumer: Any + MaybeSend + MaybeSync {
    /// Marks the resumer as resumed and wakes whatever waits on it. Idempotent.
    fn resume(&self);
    /// Returns whether [`Resumer::resume`] has been called.
    fn is_resumed(&self) -> bool;
    /// Downcasting hook so schedulers can recover their concrete resumer type.
    fn as_any(&self) -> &dyn Any;
}

/// Scheduler-owned wait handle for one or more resumers.
///
/// Opaque to Broken Pipeline: the scheduler that created it (through
/// [`TaskContext::make_awaiter`]) decides how to wait on it.
pub trait Awaiter: Any + MaybeSend + MaybeSync {
    /// Downcasting hook so schedulers can recover their concrete awaiter type.
    fn as_any(&self) -> &dyn Any;
}

/// Shared handle to a [`Resumer`].
pub type SharedResumer = Arc<dyn Resumer>;
/// Shared handle to an [`Awaiter`].
pub type SharedAwaiter = Arc<dyn Awaiter>;

/// Creates scheduler-specific resumers.
///
/// Any closure `Fn() -> BpResult<SharedResumer, T>` that is [`MaybeSend`] and
/// [`MaybeSync`] coerces to it: `Arc::new(|| ...)`.
pub type ResumerFactory<T> = Arc<dyn ResumerFactoryFn<T> + 'static>;
/// Groups resumers into a scheduler-specific awaiter.
///
/// Any closure `Fn(Vec<SharedResumer>) -> BpResult<SharedAwaiter, T>` that is
/// [`MaybeSend`] and [`MaybeSync`] coerces to it: `Arc::new(|resumers| ...)`.
pub type AwaiterFactory<T> = Arc<dyn AwaiterFactoryFn<T> + 'static>;

/// The function behind a [`ResumerFactory`]: `Fn() -> BpResult<SharedResumer, T>`,
/// plus [`MaybeSend`] and [`MaybeSync`].
///
/// A named trait because a trait object can add only auto traits such as `Send` to
/// `dyn Fn`, and `MaybeSend` is not one. Every such function implements it.
pub trait ResumerFactoryFn<T: PipelineTypes>:
    Fn() -> BpResult<SharedResumer, T> + MaybeSend + MaybeSync
{
}

impl<T, F> ResumerFactoryFn<T> for F
where
    T: PipelineTypes,
    F: Fn() -> BpResult<SharedResumer, T> + MaybeSend + MaybeSync,
{
}

/// The function behind an [`AwaiterFactory`]:
/// `Fn(Vec<SharedResumer>) -> BpResult<SharedAwaiter, T>`, plus [`MaybeSend`] and
/// [`MaybeSync`].
///
/// A named trait for the same reason as [`ResumerFactoryFn`]. Every such function
/// implements it.
pub trait AwaiterFactoryFn<T: PipelineTypes>:
    Fn(Vec<SharedResumer>) -> BpResult<SharedAwaiter, T> + MaybeSend + MaybeSync
{
}

impl<T, F> AwaiterFactoryFn<T> for F
where
    T: PipelineTypes,
    F: Fn(Vec<SharedResumer>) -> BpResult<SharedAwaiter, T> + MaybeSend + MaybeSync,
{
}

/// Per-group context handed to every task invocation: the query context plus the
/// scheduler's way to make resumers and awaiters.
///
/// Schedulers build it (for example with `make_task_context` in
/// `broken-pipeline-schedule`); Broken Pipeline never constructs one itself.
pub struct TaskContext<T: PipelineTypes> {
    // Everything but the input id lives behind one Arc, so tagging a context with an
    // input id costs a single reference-count update. `PipeExec` keeps the tagged copy
    // of each lane and channel, so steps do not touch that count, which every lane
    // shares.
    shared: Arc<SharedContext<T>>,
    input_id: Option<usize>,
}

struct SharedContext<T: PipelineTypes> {
    context: Arc<T::Context>,
    makers: Makers<T>,
}

/// What makes the scheduler's resumers and awaiters.
enum Makers<T: PipelineTypes> {
    Factories(ResumerFactory<T>, AwaiterFactory<T>),
    Functions(
        fn() -> BpResult<SharedResumer, T>,
        fn(Vec<SharedResumer>) -> BpResult<SharedAwaiter, T>,
    ),
}

impl<T: PipelineTypes> Clone for TaskContext<T> {
    fn clone(&self) -> Self {
        Self {
            shared: Arc::clone(&self.shared),
            input_id: self.input_id,
        }
    }
}

impl<T: PipelineTypes> TaskContext<T> {
    /// Creates a context that owns `context`.
    pub fn new(
        context: T::Context,
        resumer_factory: ResumerFactory<T>,
        awaiter_factory: AwaiterFactory<T>,
    ) -> Self {
        Self::from_shared_context(Arc::new(context), resumer_factory, awaiter_factory)
    }

    /// Creates a context sharing an existing query context.
    pub fn from_shared_context(
        context: Arc<T::Context>,
        resumer_factory: ResumerFactory<T>,
        awaiter_factory: AwaiterFactory<T>,
    ) -> Self {
        Self::with_makers(context, Makers::Factories(resumer_factory, awaiter_factory))
    }

    /// Creates a context that owns `context`, for a scheduler whose resumers and awaiters
    /// need nothing of it. Plain functions are kept in the context itself, where a factory
    /// is an allocation of its own.
    pub fn with_functions(
        context: T::Context,
        make_resumer: fn() -> BpResult<SharedResumer, T>,
        make_awaiter: fn(Vec<SharedResumer>) -> BpResult<SharedAwaiter, T>,
    ) -> Self {
        let makers = Makers::Functions(make_resumer, make_awaiter);
        Self::with_makers(Arc::new(context), makers)
    }

    fn with_makers(context: Arc<T::Context>, makers: Makers<T>) -> Self {
        Self {
            shared: Arc::new(SharedContext { context, makers }),
            input_id: None,
        }
    }

    /// The query-level context.
    pub fn context(&self) -> &T::Context {
        self.shared.context.as_ref()
    }

    /// A shared handle to the query-level context.
    pub fn shared_context(&self) -> Arc<T::Context> {
        Arc::clone(&self.shared.context)
    }

    /// Identity of the channel input currently being executed, if any.
    ///
    /// [`crate::PipeExec`] sets it for every operator callback: the channel's explicit
    /// input id ([`crate::PipelineChannel::with_input_id`]), else its index in the
    /// pipeline; a channel rooted at an implicit source inherits the input id of the
    /// channel it was derived from (see [`crate::compile()`]).
    pub fn input_id(&self) -> Option<usize> {
        self.input_id
    }

    /// Returns a copy of this context tagged with `input_id`.
    pub fn with_input_id(&self, input_id: usize) -> Self {
        Self {
            shared: Arc::clone(&self.shared),
            input_id: Some(input_id),
        }
    }

    /// Returns `cache`, set to this context tagged with `input_id` unless it already
    /// is (it shares this context's state and has that input id).
    pub(crate) fn tagged<'a>(&self, input_id: usize, cache: &'a mut Option<Self>) -> &'a Self {
        let fresh = cache.as_ref().is_some_and(|cached| {
            cached.input_id == Some(input_id) && Arc::ptr_eq(&cached.shared, &self.shared)
        });
        if !fresh {
            *cache = Some(self.with_input_id(input_id));
        }
        cache.as_ref().expect("set above")
    }

    /// Creates a resumer understood by the current scheduler.
    pub fn make_resumer(&self) -> BpResult<SharedResumer, T> {
        match &self.shared.makers {
            Makers::Factories(make, _) => make(),
            Makers::Functions(make, _) => make(),
        }
    }

    /// Groups `resumers` into an awaiter understood by the current scheduler.
    pub fn make_awaiter(&self, resumers: Vec<SharedResumer>) -> BpResult<SharedAwaiter, T> {
        match &self.shared.makers {
            Makers::Factories(_, make) => make(resumers),
            Makers::Functions(_, make) => make(resumers),
        }
    }
}

/// What a task step reports back to the scheduler.
#[derive(Clone)]
pub enum TaskStatus {
    /// Still runnable; invoke the task again (now or later).
    Continue,
    /// Cannot make progress until the awaiter is ready; the scheduler must wait or
    /// suspend on it and then invoke the task again.
    Blocked(SharedAwaiter),
    /// The task asks for a scheduling point before its next step, typically before a
    /// long synchronous (often IO-heavy) step such as spilling. A scheduler may run
    /// the next step on another pool.
    Yield,
    /// Completed successfully.
    Finished,
    /// Cancelled, usually because a sibling task failed.
    Cancelled,
}

impl TaskStatus {
    /// Whether this is [`TaskStatus::Continue`].
    pub fn is_continue(&self) -> bool {
        matches!(self, Self::Continue)
    }

    /// Whether this is [`TaskStatus::Blocked`].
    pub fn is_blocked(&self) -> bool {
        matches!(self, Self::Blocked(_))
    }

    /// Whether this is [`TaskStatus::Yield`].
    pub fn is_yield(&self) -> bool {
        matches!(self, Self::Yield)
    }

    /// Whether this is [`TaskStatus::Finished`].
    pub fn is_finished(&self) -> bool {
        matches!(self, Self::Finished)
    }

    /// Whether this is [`TaskStatus::Cancelled`].
    pub fn is_cancelled(&self) -> bool {
        matches!(self, Self::Cancelled)
    }

    /// The awaiter of a [`TaskStatus::Blocked`] status.
    pub fn awaiter(&self) -> Option<&SharedAwaiter> {
        match self {
            Self::Blocked(awaiter) => Some(awaiter),
            _ => None,
        }
    }

    /// Upper-case name of the status, matching the C++ `ToString()`.
    pub fn label(&self) -> &'static str {
        match self {
            Self::Continue => "CONTINUE",
            Self::Blocked(_) => "BLOCKED",
            Self::Yield => "YIELD",
            Self::Finished => "FINISHED",
            Self::Cancelled => "CANCELLED",
        }
    }
}

impl fmt::Debug for TaskStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

impl fmt::Display for TaskStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// Kind of work a task mostly does.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TaskHintType {
    /// CPU-bound work (the default).
    Cpu,
    /// IO-bound work, such as file reads/writes or network RPCs.
    Io,
}

/// Scheduling hint attached to a [`Task`] or [`Continuation`]; schedulers may use it
/// to pick a CPU or IO pool.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TaskHint {
    /// The kind of work.
    pub kind: TaskHintType,
}

impl TaskHint {
    /// CPU-bound work (the default).
    pub const fn cpu() -> Self {
        Self {
            kind: TaskHintType::Cpu,
        }
    }

    /// IO-bound work, such as file reads/writes or network RPCs.
    pub const fn io() -> Self {
        Self {
            kind: TaskHintType::Io,
        }
    }
}

impl Default for TaskHint {
    fn default() -> Self {
        Self::cpu()
    }
}

/// What a task runs: a function, or a stage's runtime, which needs no closure of its own.
pub(crate) trait TaskFn<T: PipelineTypes>: MaybeSend + MaybeSync {
    fn run(&self, ctx: &TaskContext<T>, task_id: TaskId) -> BpResult<TaskStatus, T>;
}

impl<T, F> TaskFn<T> for F
where
    T: PipelineTypes,
    F: Fn(&TaskContext<T>, TaskId) -> BpResult<TaskStatus, T> + MaybeSend + MaybeSync,
{
    fn run(&self, ctx: &TaskContext<T>, task_id: TaskId) -> BpResult<TaskStatus, T> {
        self(ctx, task_id)
    }
}

// Named for the same reason as `ResumerFactoryFn`: `dyn Fn(..) + MaybeSend` is not a
// valid trait object.
trait ContinuationFn<T: PipelineTypes>:
    Fn(&TaskContext<T>) -> BpResult<TaskStatus, T> + MaybeSend + MaybeSync
{
}

impl<T, F> ContinuationFn<T> for F
where
    T: PipelineTypes,
    F: Fn(&TaskContext<T>) -> BpResult<TaskStatus, T> + MaybeSend + MaybeSync,
{
}

/// A small-step, re-entrant task function.
///
/// The scheduler calls `func(ctx, task_id)` repeatedly until it returns `Finished`,
/// `Cancelled` or an error. Each call should do a bounded amount of work and keep
/// its progress in state indexed by `task_id`. A scheduler never runs the same
/// `task_id` concurrently, but different task ids may run in parallel.
pub struct Task<T: PipelineTypes> {
    name: Name,
    func: Arc<dyn TaskFn<T> + 'static>,
    hint: TaskHint,
}

impl<T: PipelineTypes> Clone for Task<T> {
    fn clone(&self) -> Self {
        Self {
            name: self.name.clone(),
            func: Arc::clone(&self.func),
            hint: self.hint,
        }
    }
}

impl<T: PipelineTypes> Task<T> {
    /// Creates a CPU-hinted task.
    pub fn new<F>(name: impl Into<String>, func: F) -> Self
    where
        F: Fn(&TaskContext<T>, TaskId) -> BpResult<TaskStatus, T> + MaybeSend + MaybeSync + 'static,
    {
        Self::with_hint(name, func, TaskHint::default())
    }

    /// Creates a task with an explicit scheduling hint.
    pub fn with_hint<F>(name: impl Into<String>, func: F, hint: TaskHint) -> Self
    where
        F: Fn(&TaskContext<T>, TaskId) -> BpResult<TaskStatus, T> + MaybeSend + MaybeSync + 'static,
    {
        Self {
            name: name.into().into(),
            func: Arc::new(func),
            hint,
        }
    }

    /// [`Task::new`] for a name that needs no copy.
    pub fn with_static_name<F>(name: &'static str, func: F) -> Self
    where
        F: Fn(&TaskContext<T>, TaskId) -> BpResult<TaskStatus, T> + MaybeSend + MaybeSync + 'static,
    {
        Self::named(Name::Static(name), Arc::new(func))
    }

    /// [`Task::new`] sharing a name and a function the caller keeps.
    pub(crate) fn named(name: Name, func: Arc<dyn TaskFn<T>>) -> Self {
        Self {
            name,
            func,
            hint: TaskHint::default(),
        }
    }

    /// Runs one step of task instance `task_id`.
    pub fn run(&self, ctx: &TaskContext<T>, task_id: TaskId) -> BpResult<TaskStatus, T> {
        self.func.run(ctx, task_id)
    }

    /// Human-readable name (informational only).
    pub fn name(&self) -> &str {
        self.name.as_str()
    }

    /// Scheduling hint.
    pub fn hint(&self) -> TaskHint {
        self.hint
    }
}

/// Barrier work that runs exactly once after every instance of a [`TaskGroup`]
/// finished successfully (merging thread-local state, finalizing shared structures,
/// ...). It follows the same small-step protocol as [`Task`].
pub struct Continuation<T: PipelineTypes> {
    name: Name,
    func: Arc<dyn ContinuationFn<T> + 'static>,
    hint: TaskHint,
}

impl<T: PipelineTypes> Clone for Continuation<T> {
    fn clone(&self) -> Self {
        Self {
            name: self.name.clone(),
            func: Arc::clone(&self.func),
            hint: self.hint,
        }
    }
}

impl<T: PipelineTypes> Continuation<T> {
    /// Creates a CPU-hinted continuation.
    pub fn new<F>(name: impl Into<String>, func: F) -> Self
    where
        F: Fn(&TaskContext<T>) -> BpResult<TaskStatus, T> + MaybeSend + MaybeSync + 'static,
    {
        Self::with_hint(name, func, TaskHint::default())
    }

    /// Creates a continuation with an explicit scheduling hint.
    pub fn with_hint<F>(name: impl Into<String>, func: F, hint: TaskHint) -> Self
    where
        F: Fn(&TaskContext<T>) -> BpResult<TaskStatus, T> + MaybeSend + MaybeSync + 'static,
    {
        Self {
            name: name.into().into(),
            func: Arc::new(func),
            hint,
        }
    }

    /// [`Continuation::new`] for a name that needs no copy.
    pub fn with_static_name<F>(name: &'static str, func: F) -> Self
    where
        F: Fn(&TaskContext<T>) -> BpResult<TaskStatus, T> + MaybeSend + MaybeSync + 'static,
    {
        Self {
            name: Name::Static(name),
            func: Arc::new(func),
            hint: TaskHint::default(),
        }
    }

    /// Runs one step of the continuation.
    pub fn run(&self, ctx: &TaskContext<T>) -> BpResult<TaskStatus, T> {
        (self.func)(ctx)
    }

    /// Human-readable name (informational only).
    pub fn name(&self) -> &str {
        self.name.as_str()
    }

    /// Scheduling hint.
    pub fn hint(&self) -> TaskHint {
        self.hint
    }
}

/// `num_tasks` parallel instances of one [`Task`], plus an optional [`Continuation`].
pub struct TaskGroup<T: PipelineTypes> {
    name: Name,
    task: Task<T>,
    num_tasks: usize,
    continuation: Option<Continuation<T>>,
}

impl<T: PipelineTypes> Clone for TaskGroup<T> {
    fn clone(&self) -> Self {
        Self {
            name: self.name.clone(),
            task: self.task.clone(),
            num_tasks: self.num_tasks,
            continuation: self.continuation.clone(),
        }
    }
}

impl<T: PipelineTypes> TaskGroup<T> {
    /// Creates a group without a continuation.
    pub fn new(name: impl Into<String>, task: Task<T>, num_tasks: usize) -> Self {
        Self {
            name: name.into().into(),
            task,
            num_tasks,
            continuation: None,
        }
    }

    /// [`TaskGroup::new`] sharing a name the caller keeps.
    pub(crate) fn named(name: Name, task: Task<T>, num_tasks: usize) -> Self {
        Self {
            name,
            task,
            num_tasks,
            continuation: None,
        }
    }

    /// [`TaskGroup::new`], or [`TaskGroup::with_continuation`], for a name that needs no
    /// copy.
    pub fn with_static_name(
        name: &'static str,
        task: Task<T>,
        num_tasks: usize,
        continuation: Option<Continuation<T>>,
    ) -> Self {
        Self {
            name: Name::Static(name),
            task,
            num_tasks,
            continuation,
        }
    }

    /// Creates a group whose continuation runs after every task instance finished.
    pub fn with_continuation(
        name: impl Into<String>,
        task: Task<T>,
        num_tasks: usize,
        continuation: Continuation<T>,
    ) -> Self {
        Self {
            name: name.into().into(),
            task,
            num_tasks,
            continuation: Some(continuation),
        }
    }

    /// Human-readable name (informational only).
    pub fn name(&self) -> &str {
        self.name.as_str()
    }

    /// The task run by every instance.
    pub fn task(&self) -> &Task<T> {
        &self.task
    }

    /// Number of task instances.
    pub fn num_tasks(&self) -> usize {
        self.num_tasks
    }

    /// The continuation, if any.
    pub fn continuation(&self) -> Option<&Continuation<T>> {
        self.continuation.as_ref()
    }
}

/// Prints the input id; the query context and factories are left out.
impl<T: PipelineTypes> fmt::Debug for TaskContext<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TaskContext")
            .field("input_id", &self.input_id)
            .finish_non_exhaustive()
    }
}

impl<T: PipelineTypes> fmt::Debug for Task<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Task")
            .field("name", &self.name)
            .field("hint", &self.hint)
            .finish_non_exhaustive()
    }
}

impl<T: PipelineTypes> fmt::Debug for Continuation<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Continuation")
            .field("name", &self.name)
            .field("hint", &self.hint)
            .finish_non_exhaustive()
    }
}

impl<T: PipelineTypes> fmt::Debug for TaskGroup<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TaskGroup")
            .field("name", &self.name)
            .field("task", &self.task)
            .field("num_tasks", &self.num_tasks)
            .field("continuation", &self.continuation)
            .finish()
    }
}
