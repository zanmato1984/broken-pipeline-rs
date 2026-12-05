//! Event-driven scheduler with separate CPU and IO worker pools.

use std::marker::PhantomData;
use std::sync::Arc;

use broken_pipeline::{SharedAwaiter, SharedResumer, TaskContext, TaskGroup};

use crate::detail::{CallbackResumer, FutureAwaiter};
use crate::group::{on_ready, AsyncGroup, Executor, GroupCore, Lane, TaskGroupHandle};
use crate::pool::{Job, WorkerPool};
use crate::scheduler::Scheduler;
use crate::traits::{ScheduleError, ScheduleTypes};

/// Production scheduler with a CPU pool and an IO pool.
///
/// - Every step runs on the pool selected by the task's [`broken_pipeline::TaskHint`]
///   (`Cpu` or `Io`).
/// - After `TaskStatus::Yield`, exactly the next step runs on the IO pool (the
///   operator's long synchronous step, such as spilling); the step after that returns
///   to the hinted pool. This is the yield / yield-back handshake of the protocol.
/// - After `Continue`, up to 16 further steps run in place on the same worker; then the
///   task is re-submitted behind other ready work, so many task groups share the pools
///   fairly. (A step on the IO pool because of a `Yield` never continues in place.)
/// - `Blocked` parks the task on a [`FutureAwaiter`]; the resumer's callback
///   re-submits it. Nothing polls and no thread blocks.
///
/// The pools are shared by every clone of the scheduler and stay alive while any
/// scheduled group is still running.
///
/// A task must not wait for another group of the same scheduler (with
/// [`TaskGroupHandle::wait`], [`Scheduler::schedule_and_wait`] or
/// [`crate::run_pipeline`]): the waiting task would hold a worker the other group may
/// need. Such a wait returns [`ScheduleError::WaitFromPoolWorker`] instead of blocking,
/// and `run_pipeline` returns it before it starts anything. Have the task return
/// `Blocked` on a resumer that the other group resumes instead.
pub struct AsyncDualPoolScheduler<T: ScheduleTypes> {
    pools: Result<Arc<DualPools>, ScheduleError>,
    record_statuses: bool,
    _marker: PhantomData<fn() -> T>,
}

impl<T: ScheduleTypes> Clone for AsyncDualPoolScheduler<T> {
    fn clone(&self) -> Self {
        Self {
            pools: self.pools.clone(),
            record_statuses: self.record_statuses,
            _marker: PhantomData,
        }
    }
}

impl<T: ScheduleTypes> std::fmt::Debug for AsyncDualPoolScheduler<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AsyncDualPoolScheduler")
            .field("cpu_threads", &self.cpu_threads())
            .field("io_threads", &self.io_threads())
            .finish()
    }
}

/// How many consecutive `Continue` steps run in place before a task is re-submitted.
/// Each re-submission costs a trip through a shared queue; a small budget keeps that
/// cost off most steps and still bounds how long a task holds a worker.
const INLINE_CONTINUE_BUDGET: usize = 16;

struct DualPools {
    cpu: WorkerPool,
    io: WorkerPool,
}

impl Executor for DualPools {
    fn submit(&self, lane: Lane, job: Job) {
        match lane {
            Lane::Cpu => self.cpu.submit(job),
            Lane::Io => self.io.submit(job),
        }
    }

    fn inline_continue_budget(&self) -> usize {
        INLINE_CONTINUE_BUDGET
    }

    fn is_current_worker(&self) -> bool {
        self.cpu.is_current() || self.io.is_current()
    }
}

impl<T: ScheduleTypes> Default for AsyncDualPoolScheduler<T> {
    /// Four CPU threads and two IO threads.
    fn default() -> Self {
        Self::new(4, 2)
    }
}

impl<T: ScheduleTypes> AsyncDualPoolScheduler<T> {
    /// Creates a scheduler with `cpu_threads` CPU workers and `io_threads` IO workers
    /// (each at least one). Thread names are `bp-cpu-<n>` and `bp-io-<n>`.
    ///
    /// If the threads cannot be spawned, every group scheduled later fails with
    /// [`ScheduleError::ThreadSpawnFailed`].
    pub fn new(cpu_threads: usize, io_threads: usize) -> Self {
        let pools = WorkerPool::new("bp-cpu", cpu_threads).and_then(|cpu| {
            let io = WorkerPool::new("bp-io", io_threads)?;
            Ok(Arc::new(DualPools { cpu, io }))
        });
        Self {
            pools,
            record_statuses: false,
            _marker: PhantomData,
        }
    }

    /// Like [`Self::new`], but reports a failure to spawn the worker threads right
    /// away instead of from every group scheduled later.
    pub fn try_new(cpu_threads: usize, io_threads: usize) -> Result<Self, ScheduleError> {
        let scheduler = Self::new(cpu_threads, io_threads);
        match &scheduler.pools {
            Ok(_) => Ok(scheduler),
            Err(error) => Err(error.clone()),
        }
    }

    /// Number of CPU worker threads (0 if the pools failed to start).
    pub fn cpu_threads(&self) -> usize {
        self.pools.as_ref().map_or(0, |pools| pools.cpu.threads())
    }

    /// Number of IO worker threads (0 if the pools failed to start).
    pub fn io_threads(&self) -> usize {
        self.pools.as_ref().map_or(0, |pools| pools.io.threads())
    }

    /// Records every status returned by every task step, exposed through
    /// [`TaskGroupHandle::statuses`]. Intended for tests and debugging.
    pub fn with_status_log(mut self) -> Self {
        self.record_statuses = true;
        self
    }
}

impl<T: ScheduleTypes> Scheduler<T> for AsyncDualPoolScheduler<T> {
    /// Creates a task context whose resumers/awaiters this scheduler understands.
    fn make_task_context(&self, context: T::Context) -> TaskContext<T> {
        TaskContext::new(
            context,
            Arc::new(|| Ok(Arc::new(CallbackResumer::default()) as SharedResumer)),
            Arc::new(|resumers| {
                FutureAwaiter::new(1, resumers)
                    .map(|awaiter| awaiter as SharedAwaiter)
                    .map_err(T::from_schedule_error)
            }),
        )
    }

    /// Submits every task instance of `group` to the pools and returns immediately.
    fn schedule_task_group(
        &self,
        group: TaskGroup<T>,
        task_ctx: TaskContext<T>,
    ) -> TaskGroupHandle<T> {
        match &self.pools {
            Ok(pools) => AsyncGroup::launch(
                GroupCore::new(group, task_ctx, self.record_statuses),
                Arc::clone(pools) as Arc<dyn Executor>,
                on_ready::<FutureAwaiter, T>,
            ),
            Err(error) => {
                let core = GroupCore::new(group, task_ctx, self.record_statuses);
                core.fail(error.clone());
                core.handle()
            }
        }
    }

    /// Whether the calling thread is one of the scheduler's CPU or IO workers.
    fn is_worker_thread(&self) -> bool {
        self.pools
            .as_ref()
            .is_ok_and(|pools| pools.is_current_worker())
    }
}
