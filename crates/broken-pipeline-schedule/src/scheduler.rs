//! The interface shared by every scheduler in this crate.

use broken_pipeline::{BpResult, TaskContext, TaskGroup, TaskStatus};

use crate::group::TaskGroupHandle;
use crate::traits::ScheduleTypes;

/// Runs [`TaskGroup`]s.
///
/// Every scheduler follows the same flow:
///
/// 1. [`Scheduler::make_task_context`] builds a [`TaskContext`] whose resumer and
///    awaiter factories match the scheduler. Operators must only use resumers and
///    awaiters from that context.
/// 2. [`Scheduler::schedule_task_group`] starts the group and returns a
///    [`TaskGroupHandle`] right away.
/// 3. [`Scheduler::wait_task_group`] (or [`TaskGroupHandle::wait`]) returns the group
///    result: the error of the first task to fail, else `Cancelled` if a task was
///    cancelled, else the continuation's result (`Finished` without one).
///
/// [`Scheduler::schedule_and_wait`] does all three.
///
/// Only this crate's schedulers can build a [`TaskGroupHandle`]: it has no public
/// constructor. The trait is there to choose among them at run time (as a
/// `&dyn Scheduler<T>`) or to wrap one, for example to log or meter
/// [`Scheduler::schedule_task_group`], passing on the handles the wrapped scheduler
/// returns; a wrapper should forward [`Scheduler::is_worker_thread`] too. A scheduler
/// on another runtime cannot implement it; it can run the same task groups by
/// following the protocol [`crate::run_pipeline`] documents.
pub trait Scheduler<T: ScheduleTypes> {
    /// Creates a task context whose resumers and awaiters this scheduler understands.
    fn make_task_context(&self, context: T::Context) -> TaskContext<T>;

    /// Starts every task instance of `group` and returns immediately.
    fn schedule_task_group(
        &self,
        group: TaskGroup<T>,
        task_ctx: TaskContext<T>,
    ) -> TaskGroupHandle<T>;

    /// Waits for a group scheduled by this scheduler and returns its result.
    fn wait_task_group(&self, handle: TaskGroupHandle<T>) -> BpResult<TaskStatus, T> {
        handle.wait()
    }

    /// Whether the calling thread is a worker that groups this scheduler runs may need.
    ///
    /// Waiting for a group from such a thread could deadlock, so [`crate::run_pipeline`]
    /// refuses to start from one and returns
    /// [`crate::ScheduleError::WaitFromPoolWorker`] ([`TaskGroupHandle::wait`] makes
    /// the same check for its own group). `false` unless overridden: of this crate's
    /// schedulers, only [`crate::AsyncDualPoolScheduler`] shares its workers between
    /// groups.
    fn is_worker_thread(&self) -> bool {
        false
    }

    /// Schedules `group` with a fresh task context and waits for it.
    fn schedule_and_wait(
        &self,
        group: TaskGroup<T>,
        context: T::Context,
    ) -> BpResult<TaskStatus, T> {
        let ctx = self.make_task_context(context);
        self.wait_task_group(self.schedule_task_group(group, ctx))
    }
}
