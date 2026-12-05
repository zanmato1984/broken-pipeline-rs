//! Single-threaded, deterministic scheduler.

use std::marker::PhantomData;
use std::sync::Arc;

use broken_pipeline::{BpResult, SharedAwaiter, SharedResumer, TaskContext, TaskGroup, TaskStatus};

use crate::async_dual_pool_scheduler::on_ready;
use crate::detail::{SingleThreadAwaiter, SingleThreadResumer};
use crate::group::{AsyncGroup, Executor, GroupCore, Lane, TaskGroupHandle};
use crate::pool::{Job, WorkerPool};
use crate::traits::ScheduleTypes;

/// Runs all task instances of a group on one driver thread, round-robin.
///
/// Every step (including after `Continue` and `Yield`) re-queues the task instance
/// behind the others, so task instances that wait on each other with `Continue` still
/// make progress. `Blocked` parks the task on a [`SingleThreadAwaiter`]; the driver
/// thread sleeps while nothing is ready. Useful for tests and debugging because task
/// steps never overlap.
#[derive(Clone)]
pub struct SequentialCoroScheduler<T: ScheduleTypes>
where
    T::Error: Send + 'static,
{
    record_statuses: bool,
    _marker: PhantomData<fn() -> T>,
}

impl<T: ScheduleTypes> Default for SequentialCoroScheduler<T>
where
    T::Error: Send + 'static,
{
    fn default() -> Self {
        Self {
            record_statuses: false,
            _marker: PhantomData,
        }
    }
}

struct DriverThread {
    pool: WorkerPool,
}

impl Executor for DriverThread {
    fn submit(&self, _lane: Lane, job: Job) {
        self.pool.submit(job);
    }

    fn inline_continue_budget(&self) -> usize {
        0
    }
}

impl<T: ScheduleTypes> SequentialCoroScheduler<T>
where
    T::Error: Send + 'static,
{
    /// Records every status returned by every task step, exposed through
    /// [`TaskGroupHandle::statuses`]. Intended for tests and debugging.
    pub fn with_status_log(mut self) -> Self {
        self.record_statuses = true;
        self
    }

    /// Creates a task context whose resumers/awaiters this scheduler understands.
    pub fn make_task_context(&self, context: T::Context) -> TaskContext<T> {
        TaskContext::new(
            context,
            Arc::new(|| Ok(Arc::new(SingleThreadResumer::default()) as SharedResumer)),
            Arc::new(|resumers| {
                SingleThreadAwaiter::new(1, resumers)
                    .map(|awaiter| awaiter as SharedAwaiter)
                    .map_err(T::from_schedule_error)
            }),
        )
    }

    /// Starts the group's driver thread and returns immediately.
    pub fn schedule_task_group(
        &self,
        group: TaskGroup<T>,
        task_ctx: TaskContext<T>,
    ) -> TaskGroupHandle<T> {
        match WorkerPool::new("bp-seq", 1) {
            Ok(pool) => AsyncGroup::launch(
                GroupCore::new(group, task_ctx, self.record_statuses),
                Arc::new(DriverThread { pool }) as Arc<dyn Executor>,
                on_ready::<SingleThreadAwaiter, T>,
            ),
            Err(error) => {
                let core = GroupCore::new(group, task_ctx, self.record_statuses);
                core.fail(error);
                core.handle()
            }
        }
    }

    /// Waits for a group scheduled by this scheduler.
    pub fn wait_task_group(&self, handle: TaskGroupHandle<T>) -> BpResult<TaskStatus, T> {
        handle.wait()
    }

    /// Schedules `group` with a fresh task context and waits for it.
    pub fn schedule_and_wait(
        &self,
        group: TaskGroup<T>,
        context: T::Context,
    ) -> BpResult<TaskStatus, T> {
        let ctx = self.make_task_context(context);
        self.wait_task_group(self.schedule_task_group(group, ctx))
    }
}
