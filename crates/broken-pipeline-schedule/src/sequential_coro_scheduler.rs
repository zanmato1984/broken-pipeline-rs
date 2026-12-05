//! Single-threaded, deterministic scheduler.

use std::marker::PhantomData;
use std::sync::Arc;

use broken_pipeline::{SharedAwaiter, SharedResumer, TaskContext, TaskGroup};

use crate::detail::{SingleThreadAwaiter, SingleThreadResumer};
use crate::group::{on_ready, AsyncGroup, Executor, GroupCore, Lane, TaskGroupHandle};
use crate::pool::{Job, WorkerPool};
use crate::scheduler::Scheduler;
use crate::traits::ScheduleTypes;

/// Runs all task instances of a group on one driver thread, round-robin.
///
/// Every step (including after `Continue` and `Yield`) re-queues the task instance
/// behind the others, so task instances that wait on each other with `Continue` still
/// make progress. `Blocked` parks the task on a [`SingleThreadAwaiter`]; the driver
/// thread sleeps while nothing is ready. Useful for tests and debugging because task
/// steps never overlap.
pub struct SequentialCoroScheduler<T: ScheduleTypes> {
    record_statuses: bool,
    _marker: PhantomData<fn() -> T>,
}

impl<T: ScheduleTypes> Clone for SequentialCoroScheduler<T> {
    fn clone(&self) -> Self {
        Self {
            record_statuses: self.record_statuses,
            _marker: PhantomData,
        }
    }
}

impl<T: ScheduleTypes> Default for SequentialCoroScheduler<T> {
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

    // Each group has workers of its own, so only a group's own task could wait from
    // one; waiting for another group of the scheduler is fine.
    fn is_current_worker(&self) -> bool {
        self.pool.is_current()
    }
}

impl<T: ScheduleTypes> SequentialCoroScheduler<T> {
    /// Records every status returned by every task step, exposed through
    /// [`TaskGroupHandle::statuses`]. Intended for tests and debugging.
    pub fn with_status_log(mut self) -> Self {
        self.record_statuses = true;
        self
    }
}

impl<T: ScheduleTypes> Scheduler<T> for SequentialCoroScheduler<T> {
    /// Creates a task context whose resumers/awaiters this scheduler understands.
    fn make_task_context(&self, context: T::Context) -> TaskContext<T> {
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
    fn schedule_task_group(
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
}

impl<T: ScheduleTypes> std::fmt::Debug for SequentialCoroScheduler<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SequentialCoroScheduler")
            .field("record_statuses", &self.record_statuses)
            .finish()
    }
}
