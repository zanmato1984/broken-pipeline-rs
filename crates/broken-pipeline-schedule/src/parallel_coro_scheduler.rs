//! Per-group worker pool driving task instances as resumable units.

use std::marker::PhantomData;
use std::sync::Arc;
use std::thread;

use broken_pipeline::{SharedAwaiter, SharedResumer, TaskContext, TaskGroup};

use crate::detail::{CoroAwaiter, CoroResumer};
use crate::group::{on_ready, AsyncGroup, Executor, GroupCore, Lane, TaskGroupHandle};
use crate::pool::{Job, WorkerPool};
use crate::scheduler::Scheduler;
use crate::traits::ScheduleTypes;

/// Number of consecutive `Continue` steps a task may run before yielding its worker.
const INLINE_CONTINUE_BUDGET: usize = 64;

/// Coroutine-style scheduler: each task group gets `min(num_tasks, cores)` workers
/// that share a ready queue of task instances.
///
/// - `Continue` keeps running the task on the same worker (up to a budget, then it is
///   re-queued so other task instances are not starved).
/// - `Yield` re-queues the task behind other ready task instances.
/// - `Blocked` parks the task on a [`CoroAwaiter`]; the resumer's callback re-queues
///   it. Workers sleep while nothing is ready.
///
/// Mirrors the C++ `ParallelCoroScheduler`, with Rust closures standing in for C++20
/// coroutine handles.
pub struct ParallelCoroScheduler<T: ScheduleTypes> {
    max_workers: Option<usize>,
    record_statuses: bool,
    _marker: PhantomData<fn() -> T>,
}

impl<T: ScheduleTypes> Clone for ParallelCoroScheduler<T> {
    fn clone(&self) -> Self {
        Self {
            max_workers: self.max_workers,
            record_statuses: self.record_statuses,
            _marker: PhantomData,
        }
    }
}

impl<T: ScheduleTypes> Default for ParallelCoroScheduler<T> {
    fn default() -> Self {
        Self {
            max_workers: None,
            record_statuses: false,
            _marker: PhantomData,
        }
    }
}

struct GroupPool {
    pool: WorkerPool,
}

impl Executor for GroupPool {
    fn submit(&self, _lane: Lane, job: Job) {
        self.pool.submit(job);
    }

    fn inline_continue_budget(&self) -> usize {
        INLINE_CONTINUE_BUDGET
    }

    // Each group has workers of its own, so only a group's own task could wait from
    // one; waiting for another group of the scheduler is fine.
    fn is_current_worker(&self) -> bool {
        self.pool.is_current()
    }
}

impl<T: ScheduleTypes> ParallelCoroScheduler<T> {
    /// Caps the number of workers per task group (default: available parallelism).
    pub fn with_max_workers(max_workers: usize) -> Self {
        Self {
            max_workers: Some(max_workers.max(1)),
            record_statuses: false,
            _marker: PhantomData,
        }
    }

    /// Records every status returned by every task step, exposed through
    /// [`TaskGroupHandle::statuses`]. Intended for tests and debugging.
    pub fn with_status_log(mut self) -> Self {
        self.record_statuses = true;
        self
    }
}

impl<T: ScheduleTypes> Scheduler<T> for ParallelCoroScheduler<T> {
    /// Creates a task context whose resumers/awaiters this scheduler understands.
    fn make_task_context(&self, context: T::Context) -> TaskContext<T> {
        TaskContext::new(
            context,
            Arc::new(|| Ok(Arc::new(CoroResumer::default()) as SharedResumer)),
            Arc::new(|resumers| {
                CoroAwaiter::new(1, resumers)
                    .map(|awaiter| awaiter as SharedAwaiter)
                    .map_err(T::from_schedule_error)
            }),
        )
    }

    /// Starts the group's workers and returns immediately.
    fn schedule_task_group(
        &self,
        group: TaskGroup<T>,
        task_ctx: TaskContext<T>,
    ) -> TaskGroupHandle<T> {
        let cores = thread::available_parallelism().map_or(4, |n| n.get());
        let workers = group
            .num_tasks()
            .min(self.max_workers.unwrap_or(cores))
            .max(1);
        match WorkerPool::new("bp-coro", workers) {
            Ok(pool) => AsyncGroup::launch(
                GroupCore::new(group, task_ctx, self.record_statuses),
                Arc::new(GroupPool { pool }) as Arc<dyn Executor>,
                on_ready::<CoroAwaiter, T>,
            ),
            Err(error) => {
                let core = GroupCore::new(group, task_ctx, self.record_statuses);
                core.fail(error);
                core.handle()
            }
        }
    }
}

impl<T: ScheduleTypes> std::fmt::Debug for ParallelCoroScheduler<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ParallelCoroScheduler")
            .field("max_workers", &self.max_workers)
            .field("record_statuses", &self.record_statuses)
            .finish()
    }
}
