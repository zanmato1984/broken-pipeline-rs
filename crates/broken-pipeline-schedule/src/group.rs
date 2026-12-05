//! Task-group bookkeeping shared by every scheduler, plus the event-driven driver used
//! by the pool-based schedulers.

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};

use broken_pipeline::{
    BpResult, Continuation, SharedAwaiter, Task, TaskContext, TaskGroup, TaskHint, TaskHintType,
    TaskId, TaskStatus,
};

use crate::detail::ReadyCallback;
use crate::pool::Job;
use crate::traits::{ScheduleError, ScheduleTypes};

/// Handle to a scheduled task group.
///
/// Obtained from a scheduler's `schedule_task_group`; pass it to the same scheduler's
/// `wait_task_group` (or call [`TaskGroupHandle::wait`]) to get the group result.
pub struct TaskGroupHandle<T: ScheduleTypes>
where
    T::Error: Send + 'static,
{
    completion: Arc<Completion<T>>,
    logs: Arc<StatusLogs>,
}

impl<T: ScheduleTypes> TaskGroupHandle<T>
where
    T::Error: Send + 'static,
{
    /// Statuses returned so far by every task instance (in task-id order) followed by
    /// those returned by the continuation.
    ///
    /// Only recorded when the scheduler was built with `with_status_log()`; otherwise
    /// this is always empty (recording every step costs memory proportional to the
    /// number of steps).
    pub fn statuses(&self) -> Vec<TaskStatus> {
        self.logs.snapshot()
    }

    /// Returns whether the group (including its continuation) has completed.
    pub fn is_done(&self) -> bool {
        self.completion.is_done()
    }

    /// Blocks until the group completes and returns its result.
    ///
    /// The result is the first error in task-id order if any task failed, otherwise
    /// `Cancelled` if any task was cancelled, otherwise the continuation's final status
    /// (or `Finished` when there is no continuation).
    pub fn wait(self) -> BpResult<TaskStatus, T> {
        self.completion.wait()
    }
}

struct Completion<T: ScheduleTypes>
where
    T::Error: Send + 'static,
{
    result: Mutex<Option<BpResult<TaskStatus, T>>>,
    done: Condvar,
}

impl<T: ScheduleTypes> Completion<T>
where
    T::Error: Send + 'static,
{
    fn complete(&self, result: BpResult<TaskStatus, T>) {
        let mut slot = self.result.lock().expect("completion mutex poisoned");
        if slot.is_none() {
            *slot = Some(result);
            self.done.notify_all();
        }
    }

    fn is_done(&self) -> bool {
        self.result
            .lock()
            .expect("completion mutex poisoned")
            .is_some()
    }

    fn wait(&self) -> BpResult<TaskStatus, T> {
        let mut slot = self.result.lock().expect("completion mutex poisoned");
        loop {
            if let Some(result) = slot.take() {
                return result;
            }
            slot = self.done.wait(slot).expect("completion mutex poisoned");
        }
    }
}

struct StatusLogs {
    enabled: bool,
    tasks: Vec<Mutex<Vec<TaskStatus>>>,
    continuation: Mutex<Vec<TaskStatus>>,
}

impl StatusLogs {
    fn snapshot(&self) -> Vec<TaskStatus> {
        let mut statuses = Vec::new();
        for log in &self.tasks {
            statuses.extend(log.lock().expect("status log poisoned").iter().cloned());
        }
        statuses.extend(
            self.continuation
                .lock()
                .expect("status log poisoned")
                .iter()
                .cloned(),
        );
        statuses
    }
}

/// A runnable unit of a task group.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Unit {
    Task(TaskId),
    Continuation,
}

/// What a scheduler must do after a unit completed.
pub(crate) enum Next {
    Pending,
    RunContinuation,
    Done,
}

/// Scheduler-independent state of one scheduled task group.
pub(crate) struct GroupCore<T: ScheduleTypes>
where
    T::Error: Send + 'static,
{
    task: Task<T>,
    continuation: Option<Continuation<T>>,
    ctx: TaskContext<T>,
    num_tasks: usize,
    results: Mutex<Vec<Option<BpResult<TaskStatus, T>>>>,
    remaining: AtomicUsize,
    cancelled: AtomicBool,
    logs: Arc<StatusLogs>,
    completion: Arc<Completion<T>>,
}

impl<T: ScheduleTypes> GroupCore<T>
where
    T::Error: Send + 'static,
{
    pub(crate) fn new(
        group: TaskGroup<T>,
        ctx: TaskContext<T>,
        record_statuses: bool,
    ) -> Arc<Self> {
        let num_tasks = group.num_tasks();
        Arc::new(Self {
            task: group.task().clone(),
            continuation: group.continuation().cloned(),
            ctx,
            num_tasks,
            results: Mutex::new((0..num_tasks).map(|_| None).collect()),
            remaining: AtomicUsize::new(num_tasks),
            cancelled: AtomicBool::new(false),
            logs: Arc::new(StatusLogs {
                enabled: record_statuses,
                tasks: (0..num_tasks).map(|_| Mutex::new(Vec::new())).collect(),
                continuation: Mutex::new(Vec::new()),
            }),
            completion: Arc::new(Completion {
                result: Mutex::new(None),
                done: Condvar::new(),
            }),
        })
    }

    pub(crate) fn handle(&self) -> TaskGroupHandle<T> {
        TaskGroupHandle {
            completion: Arc::clone(&self.completion),
            logs: Arc::clone(&self.logs),
        }
    }

    pub(crate) fn num_tasks(&self) -> usize {
        self.num_tasks
    }

    /// Completes the group immediately with an error (for example when the scheduler
    /// could not start its threads).
    pub(crate) fn fail(&self, error: ScheduleError) {
        self.cancelled.store(true, Ordering::Release);
        self.completion.complete(Err(T::from_schedule_error(error)));
    }

    pub(crate) fn hint(&self, unit: Unit) -> TaskHint {
        match unit {
            Unit::Task(_) => self.task.hint(),
            Unit::Continuation => self
                .continuation
                .as_ref()
                .map(Continuation::hint)
                .unwrap_or_default(),
        }
    }

    /// Called once before any task runs. Returns what to do if there are no tasks.
    pub(crate) fn start(&self) -> Next {
        if self.num_tasks == 0 {
            self.after_tasks()
        } else {
            Next::Pending
        }
    }

    /// Runs one step of `unit`, converting panics into errors and recording statuses.
    ///
    /// Once a sibling task failed, remaining task steps are skipped and reported as
    /// `Cancelled` without invoking the task again.
    pub(crate) fn run_unit(&self, unit: Unit) -> BpResult<TaskStatus, T> {
        if matches!(unit, Unit::Task(_)) && self.cancelled.load(Ordering::Acquire) {
            return Ok(TaskStatus::Cancelled);
        }
        let outcome = catch_unwind(AssertUnwindSafe(|| match unit {
            Unit::Task(task_id) => self.task.run(&self.ctx, task_id),
            Unit::Continuation => self
                .continuation
                .as_ref()
                .expect("continuation unit without a continuation")
                .run(&self.ctx),
        }));
        let result = outcome.unwrap_or_else(|payload| {
            let name = match unit {
                Unit::Task(_) => self.task.name().to_string(),
                Unit::Continuation => self
                    .continuation
                    .as_ref()
                    .map(|cont| cont.name().to_string())
                    .unwrap_or_default(),
            };
            Err(T::from_schedule_error(ScheduleError::TaskPanicked {
                task: name,
                message: panic_message(payload.as_ref()),
            }))
        });
        if let (true, Ok(status)) = (self.logs.enabled, &result) {
            let log = match unit {
                Unit::Task(task_id) => &self.logs.tasks[task_id],
                Unit::Continuation => &self.logs.continuation,
            };
            log.lock()
                .expect("status log poisoned")
                .push(status.clone());
        }
        result
    }

    /// Records the terminal result of `unit` (an error, `Finished` or `Cancelled`).
    pub(crate) fn unit_done(&self, unit: Unit, result: BpResult<TaskStatus, T>) -> Next {
        match unit {
            Unit::Task(task_id) => {
                if result.is_err() {
                    self.cancelled.store(true, Ordering::Release);
                }
                self.results.lock().expect("results mutex poisoned")[task_id] = Some(result);
                if self.remaining.fetch_sub(1, Ordering::AcqRel) == 1 {
                    self.after_tasks()
                } else {
                    Next::Pending
                }
            }
            Unit::Continuation => {
                self.completion.complete(result);
                Next::Done
            }
        }
    }

    fn after_tasks(&self) -> Next {
        let results = std::mem::take(&mut *self.results.lock().expect("results mutex poisoned"));
        let mut any_cancelled = false;
        for result in results.into_iter().flatten() {
            match result {
                Err(error) => {
                    self.completion.complete(Err(error));
                    return Next::Done;
                }
                Ok(status) if status.is_cancelled() => any_cancelled = true,
                Ok(_) => {}
            }
        }
        if any_cancelled {
            self.completion.complete(Ok(TaskStatus::Cancelled));
            Next::Done
        } else if self.continuation.is_some() {
            Next::RunContinuation
        } else {
            self.completion.complete(Ok(TaskStatus::Finished));
            Next::Done
        }
    }
}

fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        (*message).to_string()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "non-string panic payload".to_string()
    }
}

/// Which pool a step should run on.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Lane {
    Cpu,
    Io,
}

impl Lane {
    pub(crate) fn for_hint(hint: TaskHint) -> Self {
        match hint.kind {
            TaskHintType::Cpu => Lane::Cpu,
            TaskHintType::Io => Lane::Io,
        }
    }
}

/// Where the event-driven driver runs steps.
pub(crate) trait Executor: Send + Sync + 'static {
    fn submit(&self, lane: Lane, job: Job);

    /// How many consecutive `Continue` steps a unit may run in place before it is
    /// re-queued behind other ready units.
    fn inline_continue_budget(&self) -> usize;
}

/// Registers a callback on a scheduler-specific awaiter type.
pub(crate) type OnReadyFn<T> = fn(&SharedAwaiter, ReadyCallback) -> BpResult<(), T>;

/// Event-driven driver: steps run as pool jobs, blocked units are re-submitted by
/// awaiter callbacks, and nothing ever polls.
pub(crate) struct AsyncGroup<T: ScheduleTypes>
where
    T::Error: Send + 'static,
{
    core: Arc<GroupCore<T>>,
    executor: Arc<dyn Executor>,
    on_ready: OnReadyFn<T>,
}

impl<T: ScheduleTypes> AsyncGroup<T>
where
    T::Error: Send + 'static,
{
    /// Schedules every task instance of `group` and returns its handle.
    pub(crate) fn launch(
        core: Arc<GroupCore<T>>,
        executor: Arc<dyn Executor>,
        on_ready: OnReadyFn<T>,
    ) -> TaskGroupHandle<T> {
        let handle = core.handle();
        let driver = Arc::new(Self {
            core,
            executor,
            on_ready,
        });
        match driver.core.start() {
            Next::Pending => {
                for task_id in 0..driver.core.num_tasks() {
                    driver.schedule(Unit::Task(task_id), None);
                }
            }
            Next::RunContinuation => driver.schedule(Unit::Continuation, None),
            Next::Done => {}
        }
        handle
    }

    /// Submits the next step of `unit`; `lane` overrides the unit's hint.
    fn schedule(self: &Arc<Self>, unit: Unit, lane: Option<Lane>) {
        let lane = lane.unwrap_or_else(|| Lane::for_hint(self.core.hint(unit)));
        let driver = Arc::clone(self);
        self.executor
            .submit(lane, Box::new(move || driver.drive(unit)));
    }

    fn drive(self: Arc<Self>, unit: Unit) {
        let mut budget = self.executor.inline_continue_budget();
        loop {
            match self.core.run_unit(unit) {
                Ok(TaskStatus::Continue) => {
                    if budget > 0 {
                        budget -= 1;
                        continue;
                    }
                    self.schedule(unit, None);
                }
                // A yield is the operator's request to run its next (long, often
                // IO-heavy) step elsewhere: run exactly that step on the IO lane; the
                // step after it goes back to the unit's own lane.
                Ok(TaskStatus::Yield) => self.schedule(unit, Some(Lane::Io)),
                Ok(TaskStatus::Blocked(awaiter)) => {
                    let driver = Arc::clone(&self);
                    // The callback owns the awaiter so it stays alive until it is ready
                    // (resumers only refer to their awaiter weakly).
                    let keep_alive = Arc::clone(&awaiter);
                    let resubmit: ReadyCallback = Box::new(move || {
                        drop(keep_alive);
                        driver.schedule(unit, None);
                    });
                    if let Err(error) = (self.on_ready)(&awaiter, resubmit) {
                        self.finish(unit, Err(error));
                    }
                }
                terminal => self.finish(unit, terminal),
            }
            return;
        }
    }

    fn finish(self: &Arc<Self>, unit: Unit, result: BpResult<TaskStatus, T>) {
        if let Next::RunContinuation = self.core.unit_done(unit, result) {
            self.schedule(Unit::Continuation, None);
        }
    }
}
