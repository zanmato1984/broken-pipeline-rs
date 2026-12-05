//! One OS thread per task instance; blocked tasks park their thread.

use std::marker::PhantomData;
use std::sync::Arc;
use std::thread;

use broken_pipeline::{BpResult, SharedAwaiter, SharedResumer, TaskContext, TaskGroup, TaskStatus};

use crate::detail::ready_counter::{downcast, NotifyingAwaiter};
use crate::detail::{CallbackResumer, ConditionalAwaiter};
use crate::group::{GroupCore, Next, Unit};
use crate::traits::{ScheduleError, ScheduleTypes};

pub use crate::group::TaskGroupHandle;

/// Minimal reference scheduler: every task instance gets its own OS thread.
///
/// - `Continue` and `Yield` re-run the task immediately on the same thread.
/// - `Blocked` parks the thread on a [`ConditionalAwaiter`] until a resumer fires.
/// - The continuation runs on the thread of the last task instance to finish.
///
/// Simple and predictable, but it uses `num_tasks` threads per group and ignores
/// [`broken_pipeline::TaskHint`]. Prefer [`crate::AsyncDualPoolScheduler`] for
/// production use.
#[derive(Clone)]
pub struct NaiveParallelScheduler<T: ScheduleTypes>
where
    T::Error: Send + 'static,
{
    record_statuses: bool,
    _marker: PhantomData<fn() -> T>,
}

impl<T: ScheduleTypes> Default for NaiveParallelScheduler<T>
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

impl<T: ScheduleTypes> NaiveParallelScheduler<T>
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
            Arc::new(|| Ok(Arc::new(CallbackResumer::default()) as SharedResumer)),
            Arc::new(|resumers| {
                ConditionalAwaiter::new(1, resumers)
                    .map(|awaiter| awaiter as SharedAwaiter)
                    .map_err(T::from_schedule_error)
            }),
        )
    }

    /// Starts every task instance of `group` and returns immediately.
    pub fn schedule_task_group(
        &self,
        group: TaskGroup<T>,
        task_ctx: TaskContext<T>,
    ) -> TaskGroupHandle<T> {
        let core = GroupCore::new(group, task_ctx, self.record_statuses);
        let handle = core.handle();
        match core.start() {
            Next::Pending => {
                for task_id in 0..core.num_tasks() {
                    let core_for_thread = Arc::clone(&core);
                    let spawned = thread::Builder::new()
                        .name(format!("bp-naive-{task_id}"))
                        .spawn(move || run_unit_blocking(&core_for_thread, Unit::Task(task_id)));
                    if let Err(error) = spawned {
                        core.fail(ScheduleError::ThreadSpawnFailed {
                            reason: error.to_string(),
                        });
                        break;
                    }
                }
            }
            Next::RunContinuation => {
                thread::spawn(move || run_unit_blocking(&core, Unit::Continuation));
            }
            Next::Done => {}
        }
        handle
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

/// Drives `unit` to completion on the current thread, then (if this was the last task)
/// the continuation.
fn run_unit_blocking<T: ScheduleTypes>(core: &GroupCore<T>, mut unit: Unit)
where
    T::Error: Send + 'static,
{
    loop {
        let result = loop {
            match core.run_unit(unit) {
                Ok(TaskStatus::Continue) | Ok(TaskStatus::Yield) => {}
                Ok(TaskStatus::Blocked(awaiter)) => {
                    if let Err(error) = block_on::<ConditionalAwaiter>(&awaiter) {
                        break Err(T::from_schedule_error(error));
                    }
                }
                terminal => break terminal,
            }
        };
        match core.unit_done(unit, result) {
            Next::RunContinuation => unit = Unit::Continuation,
            Next::Pending | Next::Done => return,
        }
    }
}

pub(crate) fn block_on<A: NotifyingAwaiter>(awaiter: &SharedAwaiter) -> Result<(), ScheduleError> {
    downcast::<A>(awaiter)?.block();
    Ok(())
}
