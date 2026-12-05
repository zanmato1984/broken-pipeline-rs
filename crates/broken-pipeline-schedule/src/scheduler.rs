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
///    result: the first task error in task-id order, else `Cancelled` if a task was
///    cancelled, else the continuation's result (`Finished` without one).
///
/// [`Scheduler::schedule_and_wait`] does all three.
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
