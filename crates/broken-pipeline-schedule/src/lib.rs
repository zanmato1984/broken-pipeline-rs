//! Schedulers that validate the [`broken_pipeline`] protocol.
//!
//! These four schedulers run the protocol under host models that have little in
//! common: shared CPU and IO pools, one thread per task instance, a pool per group,
//! and one thread per group. Running the same operators and the same runtime under all
//! of them checks that the protocol works whatever the host looks like. They exist to
//! validate the protocol, not as components to adopt: a host drives task groups with
//! its own scheduler (see `broken_pipeline::guide::adoption`). They are also worked
//! mappings of the protocol onto those models, for reference.
//!
//! | Scheduler | Threads | `TaskHint` | Blocked tasks |
//! |---|---|---|---|
//! | [`AsyncDualPoolScheduler`] | shared CPU + IO pools | honored; `Yield` hops to IO | re-submitted by resumer callback |
//! | [`ParallelCoroScheduler`] | per-group pool, `min(tasks, cores)` | ignored | re-queued by resumer callback |
//! | [`SequentialCoroScheduler`] | one per group | ignored | re-queued by resumer callback |
//! | [`NaiveParallelScheduler`] | one per task instance | ignored | thread parks until woken |
//!
//! Every scheduler implements [`Scheduler`]:
//!
//! 1. [`Scheduler::make_task_context`] builds a [`broken_pipeline::TaskContext`] whose
//!    resumer/awaiter factories match the scheduler.
//! 2. [`Scheduler::schedule_task_group`] starts the group and returns a
//!    [`TaskGroupHandle`].
//! 3. [`Scheduler::wait_task_group`] returns the first task error to occur, else
//!    `Cancelled` if a task was cancelled, else the continuation's result (`Finished`
//!    without one).
//!
//! [`run_pipeline`] runs a whole compiled pipeline: every stage, and the frontends and
//! backends of its sources and sink, in order.
//!
//! When a task fails, the group is cancelled: the scheduler stops invoking its sibling
//! task instances and reports them as `Cancelled`, waking those that are blocked on
//! an awaiter. [`TaskGroupHandle::cancel`] cancels a group on request, and so does
//! dropping its handle without waiting ([`TaskGroupHandle::detach`] opts out). Task
//! panics are caught and reported as [`ScheduleError::TaskPanicked`].
//!
//! The Apache Arrow binding ([`ScheduleTypes`] for
//! `broken_pipeline::traits::arrow::ArrowTypes`) is behind the default `arrow`
//! feature.

#![warn(missing_docs)]

pub mod async_dual_pool_scheduler;
pub mod detail;
mod driver;
mod group;
pub mod naive_parallel_scheduler;
pub mod parallel_coro_scheduler;
mod pool;
pub mod scheduler;
pub mod sequential_coro_scheduler;
pub mod traits;

pub use async_dual_pool_scheduler::AsyncDualPoolScheduler;
pub use driver::{run_pipeline, run_pipeline_with, CancellationToken};
pub use group::TaskGroupHandle;
pub use naive_parallel_scheduler::NaiveParallelScheduler;
pub use parallel_coro_scheduler::ParallelCoroScheduler;
pub use scheduler::Scheduler;
pub use sequential_coro_scheduler::SequentialCoroScheduler;
pub use traits::*;
