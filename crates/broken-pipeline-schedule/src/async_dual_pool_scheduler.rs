//! Event-driven scheduler with separate CPU and IO worker pools.

use std::marker::PhantomData;
use std::sync::Arc;

use broken_pipeline::{BpResult, SharedAwaiter, SharedResumer, TaskContext, TaskGroup, TaskStatus};

use crate::detail::ready_counter::{downcast, NotifyingAwaiter};
use crate::detail::{CallbackResumer, FutureAwaiter, ReadyCallback};
use crate::group::{AsyncGroup, Executor, GroupCore, Lane, TaskGroupHandle};
use crate::pool::{Job, WorkerPool};
use crate::traits::{ScheduleError, ScheduleTypes};

/// Production scheduler with a CPU pool and an IO pool.
///
/// - Every step runs on the pool selected by the task's [`broken_pipeline::TaskHint`]
///   (`Cpu` or `Io`).
/// - After `TaskStatus::Yield`, exactly the next step runs on the IO pool (the
///   operator's long synchronous step, such as spilling); the step after that returns
///   to the hinted pool. This is the yield / yield-back handshake of the protocol.
/// - `Continue` re-submits the task behind other ready work, so many task groups can
///   share the pools fairly.
/// - `Blocked` parks the task on a [`FutureAwaiter`]; the resumer's callback
///   re-submits it. Nothing polls and no thread blocks.
///
/// The pools are shared by every clone of the scheduler and stay alive while any
/// scheduled group is still running.
pub struct AsyncDualPoolScheduler<T: ScheduleTypes>
where
    T::Error: Send + 'static,
{
    pools: Result<Arc<DualPools>, ScheduleError>,
    record_statuses: bool,
    _marker: PhantomData<fn() -> T>,
}

impl<T: ScheduleTypes> Clone for AsyncDualPoolScheduler<T>
where
    T::Error: Send + 'static,
{
    fn clone(&self) -> Self {
        Self {
            pools: self.pools.clone(),
            record_statuses: self.record_statuses,
            _marker: PhantomData,
        }
    }
}

impl<T: ScheduleTypes> std::fmt::Debug for AsyncDualPoolScheduler<T>
where
    T::Error: Send + 'static,
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AsyncDualPoolScheduler")
            .field("cpu_threads", &self.cpu_threads())
            .field("io_threads", &self.io_threads())
            .finish()
    }
}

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
        0
    }
}

impl<T: ScheduleTypes> Default for AsyncDualPoolScheduler<T>
where
    T::Error: Send + 'static,
{
    /// Four CPU threads and two IO threads.
    fn default() -> Self {
        Self::new(4, 2)
    }
}

impl<T: ScheduleTypes> AsyncDualPoolScheduler<T>
where
    T::Error: Send + 'static,
{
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

    /// Creates a task context whose resumers/awaiters this scheduler understands.
    pub fn make_task_context(&self, context: T::Context) -> TaskContext<T> {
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
    pub fn schedule_task_group(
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

pub(crate) fn on_ready<A: NotifyingAwaiter, T: ScheduleTypes>(
    awaiter: &SharedAwaiter,
    callback: ReadyCallback,
) -> BpResult<(), T>
where
    T::Error: Send + 'static,
{
    downcast::<A>(awaiter)
        .map(|awaiter| awaiter.register(callback))
        .map_err(T::from_schedule_error)
}
