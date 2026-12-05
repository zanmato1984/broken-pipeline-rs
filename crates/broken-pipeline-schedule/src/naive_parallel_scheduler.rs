//! One OS thread per task instance; blocked tasks park their thread.

use std::marker::PhantomData;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;

use broken_pipeline::{BpResult, SharedAwaiter, SharedResumer, TaskContext, TaskGroup, TaskStatus};

use crate::detail::{CallbackResumer, ConditionalAwaiter};
use crate::group::{on_ready, GroupCore, Next, TaskGroupHandle, Unit, Wake};
use crate::scheduler::Scheduler;
use crate::traits::{ScheduleError, ScheduleTypes};

/// Minimal reference scheduler: every task instance gets its own OS thread.
///
/// - `Continue` and `Yield` re-run the task immediately on the same thread.
/// - `Blocked` parks the thread until the [`ConditionalAwaiter`] is ready or the group
///   is cancelled.
/// - The continuation runs on the thread of the last task instance to finish.
///
/// Simple and predictable, but it uses `num_tasks` threads per group and ignores
/// [`broken_pipeline::TaskHint`]. Prefer [`crate::AsyncDualPoolScheduler`] for
/// production use.
pub struct NaiveParallelScheduler<T: ScheduleTypes> {
    record_statuses: bool,
    _marker: PhantomData<fn() -> T>,
}

impl<T: ScheduleTypes> Clone for NaiveParallelScheduler<T> {
    fn clone(&self) -> Self {
        Self {
            record_statuses: self.record_statuses,
            _marker: PhantomData,
        }
    }
}

impl<T: ScheduleTypes> Default for NaiveParallelScheduler<T> {
    fn default() -> Self {
        Self {
            record_statuses: false,
            _marker: PhantomData,
        }
    }
}

impl<T: ScheduleTypes> NaiveParallelScheduler<T> {
    /// Records every status returned by every task step, exposed through
    /// [`TaskGroupHandle::statuses`]. Intended for tests and debugging.
    pub fn with_status_log(mut self) -> Self {
        self.record_statuses = true;
        self
    }
}

impl<T: ScheduleTypes> Scheduler<T> for NaiveParallelScheduler<T> {
    fn make_task_context(&self, context: T::Context) -> TaskContext<T> {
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

    fn schedule_task_group(
        &self,
        group: TaskGroup<T>,
        task_ctx: TaskContext<T>,
    ) -> TaskGroupHandle<T> {
        let core = GroupCore::new(group, task_ctx, self.record_statuses);
        let handle = core.handle();
        let units: Vec<Unit> = match core.start() {
            Next::Pending => (0..core.num_tasks()).map(Unit::Task).collect(),
            Next::RunContinuation => vec![Unit::Continuation],
            Next::Done => Vec::new(),
        };
        for unit in units {
            let name = match unit {
                Unit::Task(task_id) => format!("bp-naive-{task_id}"),
                Unit::Continuation => "bp-naive-cont".to_string(),
            };
            let core_for_thread = Arc::clone(&core);
            let spawned = thread::Builder::new().name(name).spawn(move || {
                core_for_thread.guard(|| run_unit_blocking(&core_for_thread, unit));
            });
            if let Err(error) = spawned {
                core.fail(ScheduleError::ThreadSpawnFailed {
                    reason: error.to_string(),
                });
                break;
            }
        }
        handle
    }
}

/// Drives `unit` to completion on the current thread, then (if this was the last task)
/// the continuation.
fn run_unit_blocking<T: ScheduleTypes>(core: &Arc<GroupCore<T>>, mut unit: Unit) {
    loop {
        let result = loop {
            match core.run_unit(unit) {
                Ok(TaskStatus::Continue) | Ok(TaskStatus::Yield) => {}
                Ok(TaskStatus::Blocked(awaiter)) => {
                    if let Err(error) = park_thread(core, unit, awaiter) {
                        break Err(error);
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

/// Blocks the current thread until `awaiter` is ready or the group is cancelled.
fn park_thread<T: ScheduleTypes>(
    core: &Arc<GroupCore<T>>,
    unit: Unit,
    awaiter: SharedAwaiter,
) -> BpResult<(), T> {
    let signal = Arc::new(Signal::default());
    let wake: Wake = {
        let signal = Arc::clone(&signal);
        Box::new(move || signal.set())
    };
    if core.park(unit, Arc::clone(&awaiter), wake).is_err() {
        // Already cancelled: the next step reports it.
        return Ok(());
    }
    if let Err(error) = on_ready::<ConditionalAwaiter, T>(&awaiter, core.ready_callback(unit)) {
        if core.unpark(unit).is_some() {
            return Err(error);
        }
    }
    signal.wait();
    Ok(())
}

/// One-shot flag a thread can sleep on.
#[derive(Default)]
struct Signal {
    set: Mutex<bool>,
    changed: Condvar,
}

impl Signal {
    fn set(&self) {
        *self.set.lock().expect("signal mutex poisoned") = true;
        self.changed.notify_all();
    }

    fn wait(&self) {
        let mut set = self.set.lock().expect("signal mutex poisoned");
        while !*set {
            set = self.changed.wait(set).expect("signal mutex poisoned");
        }
    }
}

impl<T: ScheduleTypes> std::fmt::Debug for NaiveParallelScheduler<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NaiveParallelScheduler")
            .field("record_statuses", &self.record_statuses)
            .finish()
    }
}
