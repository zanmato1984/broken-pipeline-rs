//! Per-group worker pool driving task instances as resumable units.

use std::marker::PhantomData;
use std::sync::Arc;
use std::thread;

use broken_pipeline::{BpResult, SharedAwaiter, SharedResumer, TaskContext, TaskGroup, TaskStatus};

use crate::async_dual_pool_scheduler::on_ready;
use crate::detail::{CoroAwaiter, CoroResumer};
use crate::group::{AsyncGroup, Executor, GroupCore, Lane, TaskGroupHandle};
use crate::pool::{Job, WorkerPool};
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
#[derive(Clone)]
pub struct ParallelCoroScheduler<T: ScheduleTypes>
where
    T::Error: Send + 'static,
{
    max_workers: Option<usize>,
    record_statuses: bool,
    _marker: PhantomData<fn() -> T>,
}

impl<T: ScheduleTypes> Default for ParallelCoroScheduler<T>
where
    T::Error: Send + 'static,
{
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
}

impl<T: ScheduleTypes> ParallelCoroScheduler<T>
where
    T::Error: Send + 'static,
{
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

    /// Creates a task context whose resumers/awaiters this scheduler understands.
    pub fn make_task_context(&self, context: T::Context) -> TaskContext<T> {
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
    pub fn schedule_task_group(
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
