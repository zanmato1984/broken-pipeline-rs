//! Task-group bookkeeping shared by every scheduler, plus the event-driven driver used
//! by the pool-based schedulers.

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, Weak};

use broken_pipeline::{
    BpResult, Continuation, SharedAwaiter, Task, TaskContext, TaskGroup, TaskHint, TaskHintType,
    TaskId, TaskStatus,
};

use crate::detail::ready_counter::{downcast, NotifyingAwaiter};
use crate::detail::ReadyCallback;
use crate::pool::Job;
use crate::traits::{ScheduleError, ScheduleTypes};

/// Handle to a scheduled task group.
///
/// Obtained from [`crate::Scheduler::schedule_task_group`]; call
/// [`TaskGroupHandle::wait`] (or the scheduler's `wait_task_group`) to get the group
/// result.
///
/// Dropping a handle cancels its group (see [`TaskGroupHandle::cancel`]) unless the
/// group already completed: nobody could observe its result, and a group blocked on a
/// resumer that is never resumed would otherwise stay alive, with its threads, forever.
/// Use [`TaskGroupHandle::detach`] to let a group run on in the background instead.
#[must_use = "dropping a TaskGroupHandle cancels its group; call `wait` or `detach`"]
pub struct TaskGroupHandle<T: ScheduleTypes> {
    completion: Arc<Completion<T>>,
    logs: Arc<StatusLogs>,
    core: Weak<GroupCore<T>>,
    /// The pools that run the group, if a pool-based scheduler does.
    executor: Option<Weak<dyn Executor>>,
    detached: bool,
}

impl<T: ScheduleTypes> TaskGroupHandle<T> {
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

    /// Cancels the group.
    ///
    /// Steps that are already running finish normally. Every later step, including
    /// the next step of a task blocked on an awaiter (which is woken for it) and the
    /// continuation, is reported as `Cancelled` without invoking the task. So
    /// [`TaskGroupHandle::wait`] returns the error of the first task to fail, if one
    /// does; else `Ok(TaskStatus::Cancelled)` if a step was reported `Cancelled`; else
    /// `Ok(TaskStatus::Finished)`: every task instance finished in the step it was
    /// running, and the group has no continuation. Has no effect on a group that
    /// already completed.
    pub fn cancel(&self) {
        if let Some(core) = self.core.upgrade() {
            core.cancel();
        }
    }

    /// Blocks until the group completes and returns its result.
    ///
    /// The result is the first error to occur if any task failed (the error that
    /// cancelled the group), otherwise `Cancelled` if any task was cancelled, otherwise
    /// the continuation's final status (or `Finished` when there is no continuation).
    ///
    /// Waiting from a worker thread of the pools that run the group (a task of an
    /// [`crate::AsyncDualPoolScheduler`] waiting for another group of the same
    /// scheduler, directly or through [`crate::run_pipeline`]) would hold a worker the
    /// group may need, and deadlocks once every worker waits. Such a wait does not
    /// block: it cancels the group and returns [`ScheduleError::WaitFromPoolWorker`].
    /// A task that needs another group's result should block on a resumer the other
    /// group resumes instead.
    pub fn wait(mut self) -> BpResult<TaskStatus, T> {
        if self.waits_from_own_worker() {
            // Dropping `self` cancels the group.
            return Err(T::from_schedule_error(ScheduleError::WaitFromPoolWorker));
        }
        let result = self.completion.wait();
        self.detached = true; // completed: nothing left to cancel
        result
    }

    fn waits_from_own_worker(&self) -> bool {
        self.executor
            .as_ref()
            .and_then(Weak::upgrade)
            .is_some_and(|executor| executor.is_current_worker())
    }

    /// Lets the group run to completion in the background, discarding its result.
    ///
    /// A detached group that never completes (for example one blocked on a resumer
    /// that is never resumed) is never freed.
    pub fn detach(mut self) {
        self.detached = true;
    }

    /// A cancel handle for the group that does not own it (see
    /// [`TaskGroupHandle::cancel`]).
    pub(crate) fn canceller(&self) -> Canceller<T> {
        Canceller(Weak::clone(&self.core))
    }

    /// Calls `watcher` once the group is known not to finish: the moment one of its
    /// tasks fails (while its other task instances may still run), or when it
    /// completes without finishing otherwise, such as `Cancelled`; at once if that
    /// happened already. Never called if the group finishes.
    ///
    /// `watcher` gets the failure's place in the order in which failures were
    /// recorded, process-wide: one recorded before it, in any group, has a smaller
    /// number, however late its own watcher is registered or called.
    pub(crate) fn on_failure(&self, watcher: impl FnOnce(u64) + Send + 'static) {
        self.completion.watch_failure(Box::new(watcher));
    }

    /// The number [`TaskGroupHandle::on_failure`] gives the group's failure, if it
    /// was recorded already.
    pub(crate) fn failure_order(&self) -> Option<u64> {
        self.completion.failure_order()
    }
}

/// Cancels a group without owning it.
pub(crate) struct Canceller<T: ScheduleTypes>(Weak<GroupCore<T>>);

impl<T: ScheduleTypes> Canceller<T> {
    pub(crate) fn cancel(&self) {
        if let Some(core) = self.0.upgrade() {
            core.cancel();
        }
    }
}

impl<T: ScheduleTypes> Clone for Canceller<T> {
    fn clone(&self) -> Self {
        Self(Weak::clone(&self.0))
    }
}

impl<T: ScheduleTypes> Drop for TaskGroupHandle<T> {
    fn drop(&mut self) {
        if !self.detached {
            self.cancel();
        }
    }
}

type FailureWatcher = Box<dyn FnOnce(u64) + Send>;

/// Numbers failures in the order they are recorded, across every group of every
/// scheduler (see [`TaskGroupHandle::on_failure`]).
static NEXT_FAILURE: AtomicU64 = AtomicU64::new(0);

/// Whether a group is known not to finish.
enum Outcome {
    /// Not known yet: the watchers to call if it fails.
    Pending(Vec<FailureWatcher>),
    /// It will not finish; its failure's number from [`NEXT_FAILURE`].
    Failed(u64),
    Finished,
}

struct Completion<T: ScheduleTypes> {
    result: Mutex<Option<BpResult<TaskStatus, T>>>,
    done: Condvar,
    outcome: Mutex<Outcome>,
}

impl<T: ScheduleTypes> Completion<T> {
    fn new() -> Self {
        Self {
            result: Mutex::new(None),
            done: Condvar::new(),
            outcome: Mutex::new(Outcome::Pending(Vec::new())),
        }
    }

    /// Completes the group, once (a group completes once; later calls change
    /// nothing).
    fn complete(&self, result: BpResult<TaskStatus, T>) {
        // Settled first, so that a failure is recorded, and its watchers told, before
        // a thread waiting for the group sees it end.
        self.settle(!matches!(&result, Ok(status) if status.is_finished()));
        let mut slot = self.result.lock().expect("completion mutex poisoned");
        if slot.is_none() {
            *slot = Some(result);
            self.done.notify_all();
        }
    }

    /// A task of the group failed: the group will not finish.
    fn task_failed(&self) {
        self.settle(true);
    }

    /// Records whether the group failed, the first time only; if it did, numbers the
    /// failure and calls the failure watchers.
    fn settle(&self, failed: bool) {
        let (number, watchers) = {
            let mut outcome = self.outcome.lock().expect("outcome mutex poisoned");
            if !matches!(*outcome, Outcome::Pending(_)) {
                return;
            }
            // Taken under the lock: a watcher registered later gets the same number.
            // (Read-modify-writes of one atomic are totally ordered, consistently with
            // happens-before: a failure caused by this one gets a larger number.)
            let number = failed.then(|| NEXT_FAILURE.fetch_add(1, Ordering::AcqRel));
            let settled = number.map_or(Outcome::Finished, Outcome::Failed);
            match std::mem::replace(&mut *outcome, settled) {
                Outcome::Pending(watchers) => (number, watchers),
                Outcome::Failed(_) | Outcome::Finished => unreachable!("settled twice"),
            }
        };
        // A finished group drops its watchers here, outside the lock.
        if let Some(number) = number {
            for watcher in watchers {
                watcher(number);
            }
        }
    }

    fn watch_failure(&self, watcher: FailureWatcher) {
        let mut outcome = self.outcome.lock().expect("outcome mutex poisoned");
        match &mut *outcome {
            Outcome::Pending(watchers) => watchers.push(watcher),
            Outcome::Failed(number) => {
                let number = *number;
                drop(outcome);
                watcher(number);
            }
            Outcome::Finished => {}
        }
    }

    fn failure_order(&self) -> Option<u64> {
        match *self.outcome.lock().expect("outcome mutex poisoned") {
            Outcome::Failed(number) => Some(number),
            Outcome::Pending(_) | Outcome::Finished => None,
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

/// Runs a parked unit again; see [`GroupCore::park`].
pub(crate) type Wake = Box<dyn FnOnce() + Send + 'static>;

/// A unit waiting for its awaiter.
struct Parked {
    /// Resumers only refer to their awaiter weakly, so the group keeps it alive while
    /// the unit waits on it.
    _awaiter: SharedAwaiter,
    wake: Wake,
}

/// Scheduler-independent state of one scheduled task group.
pub(crate) struct GroupCore<T: ScheduleTypes> {
    task: Task<T>,
    continuation: Option<Continuation<T>>,
    ctx: TaskContext<T>,
    num_tasks: usize,
    results: Mutex<Vec<Option<BpResult<TaskStatus, T>>>>,
    remaining: AtomicUsize,
    /// The task that failed first (`NO_TASK` until one does); its error is the group's.
    first_failed: AtomicUsize,
    cancelled: AtomicBool,
    /// Units blocked on an awaiter, indexed by [`GroupCore::slot`]. Only written while
    /// holding the lock together with `cancelled`, so a unit is either woken by its
    /// awaiter or by cancellation, never both and never neither.
    parked: Mutex<Vec<Option<Parked>>>,
    logs: Arc<StatusLogs>,
    completion: Arc<Completion<T>>,
}

impl<T: ScheduleTypes> GroupCore<T> {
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
            first_failed: AtomicUsize::new(NO_TASK),
            cancelled: AtomicBool::new(false),
            parked: Mutex::new((0..=num_tasks).map(|_| None).collect()),
            logs: Arc::new(StatusLogs {
                enabled: record_statuses,
                tasks: (0..num_tasks).map(|_| Mutex::new(Vec::new())).collect(),
                continuation: Mutex::new(Vec::new()),
            }),
            completion: Arc::new(Completion::new()),
        })
    }

    pub(crate) fn handle(self: &Arc<Self>) -> TaskGroupHandle<T> {
        TaskGroupHandle {
            completion: Arc::clone(&self.completion),
            logs: Arc::clone(&self.logs),
            core: Arc::downgrade(self),
            executor: None,
            detached: false,
        }
    }

    pub(crate) fn num_tasks(&self) -> usize {
        self.num_tasks
    }

    /// Completes the group immediately with an error (for example when the scheduler
    /// could not start its threads).
    pub(crate) fn fail(&self, error: ScheduleError) {
        self.cancel();
        self.completion.complete(Err(T::from_schedule_error(error)));
    }

    /// Runs `drive`, which drives units of the group on a thread of the scheduler.
    ///
    /// A task or continuation that panics fails its unit ([`GroupCore::run_unit`]
    /// catches the panic). A panic that escapes the scheduler's own code anyway, from
    /// user code it runs outside any step (a `Drop` impl of a value the group lets
    /// go of, or [`ScheduleTypes::from_schedule_error`]), would leave the unit, and so
    /// the group, never done: it fails the group with
    /// [`ScheduleError::TaskGroupThreadPanicked`] instead.
    pub(crate) fn guard(&self, drive: impl FnOnce()) {
        if catch_unwind(AssertUnwindSafe(drive)).is_err() {
            self.fail(ScheduleError::TaskGroupThreadPanicked);
        }
    }

    /// Stops the group: every later step reports `Cancelled`, and parked units are
    /// woken so that they take that step.
    pub(crate) fn cancel(&self) {
        let woken: Vec<Parked> = {
            let mut parked = self.parked.lock().expect("parked mutex poisoned");
            self.cancelled.store(true, Ordering::Release);
            parked.iter_mut().filter_map(Option::take).collect()
        };
        for parked in woken {
            (parked.wake)();
        }
    }

    fn slot(&self, unit: Unit) -> usize {
        match unit {
            Unit::Task(task_id) => task_id,
            Unit::Continuation => self.num_tasks,
        }
    }

    /// Parks `unit`, which returned `Blocked(awaiter)`, until the awaiter is ready or
    /// the group is cancelled; whichever happens first runs `wake`, exactly once.
    ///
    /// Callers register an awaiter callback that calls [`GroupCore::wake`] *after*
    /// parking. If the group is already cancelled, `wake` is handed back and the
    /// caller continues the unit itself (its next step reports `Cancelled`).
    pub(crate) fn park(&self, unit: Unit, awaiter: SharedAwaiter, wake: Wake) -> Result<(), Wake> {
        let mut parked = self.parked.lock().expect("parked mutex poisoned");
        if self.cancelled.load(Ordering::Acquire) {
            return Err(wake);
        }
        let slot = &mut parked[self.slot(unit)];
        debug_assert!(slot.is_none(), "{unit:?} parked twice");
        *slot = Some(Parked {
            _awaiter: awaiter,
            wake,
        });
        Ok(())
    }

    /// Takes `unit` out of the parked set; `None` if it was already woken.
    pub(crate) fn unpark(&self, unit: Unit) -> Option<Wake> {
        let parked = self.parked.lock().expect("parked mutex poisoned")[self.slot(unit)].take();
        // The awaiter is released here, outside the lock.
        parked.map(|parked| parked.wake)
    }

    /// Wakes `unit` if it is still parked. Called by awaiter callbacks.
    pub(crate) fn wake(&self, unit: Unit) {
        if let Some(wake) = self.unpark(unit) {
            wake();
        }
    }

    /// Builds the awaiter callback for a parked `unit`. It only holds the group weakly:
    /// a parked unit keeps its group alive through its own [`Wake`].
    pub(crate) fn ready_callback(self: &Arc<Self>, unit: Unit) -> ReadyCallback {
        let core = Arc::downgrade(self);
        Box::new(move || {
            if let Some(core) = core.upgrade() {
                core.wake(unit);
            }
        })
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
    /// Once the group is cancelled (a task failed or the host cancelled it), steps are
    /// skipped and reported as `Cancelled` without invoking the task again.
    pub(crate) fn run_unit(&self, unit: Unit) -> BpResult<TaskStatus, T> {
        if self.cancelled.load(Ordering::Acquire) {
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
                    // Steps already running when the group is cancelled may still fail,
                    // often because of the first failure; report the root cause.
                    let first = self
                        .first_failed
                        .compare_exchange(NO_TASK, task_id, Ordering::AcqRel, Ordering::Acquire)
                        .is_ok();
                    if first {
                        // Now, not once the task instances still running end; and
                        // before cancelling, so that a failure the cancellation brings
                        // about (elsewhere, once this group lets go of what it held)
                        // is recorded after this one.
                        self.completion.task_failed();
                    }
                    self.cancel();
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
        let mut results =
            std::mem::take(&mut *self.results.lock().expect("results mutex poisoned"));
        let first_failed = self.first_failed.load(Ordering::Acquire);
        if let Some(Some(Err(error))) = results.get_mut(first_failed).map(Option::take) {
            self.completion.complete(Err(error));
            return Next::Done;
        }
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

/// `GroupCore::first_failed` before any task failed.
const NO_TASK: usize = usize::MAX;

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

    /// Whether the calling thread is one of the executor's workers.
    fn is_current_worker(&self) -> bool;
}

/// Registers a callback on a scheduler-specific awaiter type.
pub(crate) type OnReadyFn<T> = fn(&SharedAwaiter, ReadyCallback) -> BpResult<(), T>;

/// [`OnReadyFn`] for the awaiter type `A`.
pub(crate) fn on_ready<A: NotifyingAwaiter, T: ScheduleTypes>(
    awaiter: &SharedAwaiter,
    callback: ReadyCallback,
) -> BpResult<(), T> {
    downcast::<A>(awaiter)
        .map(|awaiter| awaiter.register(callback))
        .map_err(T::from_schedule_error)
}

/// Event-driven driver: steps run as pool jobs, blocked units are re-submitted by
/// awaiter callbacks, and nothing ever polls.
pub(crate) struct AsyncGroup<T: ScheduleTypes> {
    core: Arc<GroupCore<T>>,
    executor: Arc<dyn Executor>,
    on_ready: OnReadyFn<T>,
}

impl<T: ScheduleTypes> AsyncGroup<T> {
    /// Schedules every task instance of `group` and returns its handle.
    pub(crate) fn launch(
        core: Arc<GroupCore<T>>,
        executor: Arc<dyn Executor>,
        on_ready: OnReadyFn<T>,
    ) -> TaskGroupHandle<T> {
        let mut handle = core.handle();
        handle.executor = Some(Arc::downgrade(&executor));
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
        let on_own_lane = lane.is_none();
        let lane = lane.unwrap_or_else(|| Lane::for_hint(self.core.hint(unit)));
        let driver = Arc::clone(self);
        self.executor.submit(
            lane,
            Box::new(move || driver.core.guard(|| driver.drive(unit, on_own_lane))),
        );
    }

    /// Runs steps of `unit`. Consecutive `Continue` steps run in place, up to the
    /// executor's budget, but only on the unit's own lane: the step after the one a
    /// `Yield` moved to the IO lane goes back to its own lane.
    fn drive(self: &Arc<Self>, unit: Unit, on_own_lane: bool) {
        let mut budget = if on_own_lane {
            self.executor.inline_continue_budget()
        } else {
            0
        };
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
                Ok(TaskStatus::Blocked(awaiter)) => self.park(unit, awaiter),
                terminal => self.finish(unit, terminal),
            }
            return;
        }
    }

    /// Re-submits `unit` once `awaiter` is ready or the group is cancelled.
    fn park(self: &Arc<Self>, unit: Unit, awaiter: SharedAwaiter) {
        let driver = Arc::clone(self);
        let wake: Wake = Box::new(move || driver.schedule(unit, None));
        if let Err(wake) = self.core.park(unit, Arc::clone(&awaiter), wake) {
            return wake();
        }
        if let Err(error) = (self.on_ready)(&awaiter, self.core.ready_callback(unit)) {
            // Unless cancellation already took the unit over, report the bad awaiter.
            if self.core.unpark(unit).is_some() {
                self.finish(unit, Err(error));
            }
        }
    }

    fn finish(self: &Arc<Self>, unit: Unit, result: BpResult<TaskStatus, T>) {
        if let Next::RunContinuation = self.core.unit_done(unit, result) {
            self.schedule(Unit::Continuation, None);
        }
    }
}

impl<T: ScheduleTypes> std::fmt::Debug for TaskGroupHandle<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TaskGroupHandle")
            .field("done", &self.is_done())
            .field("detached", &self.detached)
            .finish_non_exhaustive()
    }
}
