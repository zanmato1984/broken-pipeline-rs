//! Running a whole compiled pipeline.

use std::sync::{Arc, Mutex};

use broken_pipeline::{BpResult, PipelineExec, TaskContext, TaskGroup, TaskStatus};

use crate::group::{Canceller, TaskGroupHandle};
use crate::scheduler::Scheduler;
use crate::traits::ScheduleTypes;

/// Runs every task group of a compiled pipeline on `scheduler`, in the order the
/// protocol prescribes:
///
/// 1. The sink's backend, if any, starts and runs alongside everything else.
/// 2. Each stage in turn: the backends of its sources start; their frontends run one
///    after another; the stage itself ([`broken_pipeline::PipeExec`]) runs; then the
///    source backends are waited for.
/// 3. The sink's frontends run one after another.
/// 4. The sink's backend is waited for.
///
/// Returns `Finished` once every group has finished. Otherwise it stops once a group
/// fails or ends otherwise (for example `Cancelled`), and returns the result of the
/// first group to do so. A backend that fails while other groups run cancels the group
/// being waited for at the time (which may be blocked on the data that backend was to
/// deliver); the backend's result is returned, not that of the group it cancelled.
/// Either way, the backends still running are cancelled and waited for before
/// `run_pipeline` returns.
///
/// Backends must end on their own: `run_pipeline` waits for every backend before it
/// returns `Finished`, so a backend written as a service that runs until cancelled
/// keeps a successful run from returning. (A failing or cancelled run cancels it.)
///
/// A host that needs a different policy (overlapping stages, its own error handling)
/// can follow the same order with [`Scheduler::schedule_task_group`]. To cancel a run
/// from another thread, use [`run_pipeline_with`].
pub fn run_pipeline<T, S>(
    scheduler: &S,
    exec: &PipelineExec<T>,
    ctx: &TaskContext<T>,
) -> BpResult<TaskStatus, T>
where
    T: ScheduleTypes,
    S: Scheduler<T> + ?Sized,
{
    run_pipeline_with(scheduler, exec, ctx, &CancellationToken::new())
}

/// [`run_pipeline`], which [`CancellationToken::cancel`] stops: the group being waited
/// for is cancelled, the backends still running are cancelled and waited for, and the
/// result is `Cancelled` (or an error that a group reported first). Several runs, on
/// different threads, may share one token.
pub fn run_pipeline_with<T, S>(
    scheduler: &S,
    exec: &PipelineExec<T>,
    ctx: &TaskContext<T>,
    cancel: &CancellationToken,
) -> BpResult<TaskStatus, T>
where
    T: ScheduleTypes,
    S: Scheduler<T> + ?Sized,
{
    if cancel.is_cancelled() {
        return Ok(TaskStatus::Cancelled);
    }
    let start = |group: TaskGroup<T>| scheduler.schedule_task_group(group, ctx.clone());
    let mut run = Run::new(cancel.clone());
    // Runs a group to its end; returns from `run_pipeline_with` unless the run goes on.
    macro_rules! run {
        ($group:expr) => {
            if let Some(stop) = run.run(start($group)) {
                return stop;
            }
        };
    }

    if let Some(group) = exec.sink().backend.clone() {
        run.start_backend(start(group));
    }
    for stage in exec.pipelinexes() {
        let sources = stage.source_execs();
        let first_source_backend = run.pending_backends();
        for group in sources.iter().filter_map(|source| source.backend.clone()) {
            run.start_backend(start(group));
        }
        for group in sources.into_iter().flat_map(|source| source.frontend) {
            run!(group);
        }
        run!(stage.pipe_exec().task_group());
        if let Some(stop) = run.wait_backends_from(first_source_backend) {
            return stop;
        }
    }
    for group in exec.sink().frontend.iter().cloned() {
        run!(group);
    }
    run.wait_backends_from(0)
        .unwrap_or(Ok(TaskStatus::Finished))
}

/// Cancels [`run_pipeline_with`] runs from another thread.
///
/// Clones share one token, and one token may stop several runs at once (for example
/// the two sides of a join): [`CancellationToken::cancel`] stops every run using it.
/// Once cancelled, a token stays cancelled: a run started with it returns `Cancelled`
/// at once.
#[derive(Clone, Default)]
pub struct CancellationToken(Arc<Mutex<TokenState>>);

type CancelFn = Box<dyn Fn() + Send>;

#[derive(Default)]
struct TokenState {
    cancelled: bool,
    next_run: u64,
    /// Per run using the token: what cancels the group that run waits for now, if any.
    runs: Vec<(u64, Option<CancelFn>)>,
}

impl CancellationToken {
    /// A token not yet cancelled.
    pub fn new() -> Self {
        Self::default()
    }

    /// Cancels every run using this token, if any (see [`run_pipeline_with`]).
    pub fn cancel(&self) {
        let mut state = self.0.lock().expect("token mutex poisoned");
        state.cancelled = true;
        for cancel in state.runs.iter().filter_map(|(_, cancel)| cancel.as_ref()) {
            cancel();
        }
    }

    /// Whether [`CancellationToken::cancel`] was called.
    pub fn is_cancelled(&self) -> bool {
        self.0.lock().expect("token mutex poisoned").cancelled
    }

    /// Registers a run; it unregisters with [`CancellationToken::unregister`].
    fn register(&self) -> u64 {
        let mut state = self.0.lock().expect("token mutex poisoned");
        let run = state.next_run;
        state.next_run += 1;
        state.runs.push((run, None));
        run
    }

    fn unregister(&self, run: u64) {
        self.0
            .lock()
            .expect("token mutex poisoned")
            .runs
            .retain(|(id, _)| *id != run);
    }

    /// Makes `current` what `cancel` stops for `run` (running it at once if cancelled
    /// already). Holding the lock while cancelling lets a run clear its entry before
    /// the group it refers to goes away.
    fn set_current(&self, run: u64, current: Option<CancelFn>) {
        let mut state = self.0.lock().expect("token mutex poisoned");
        if let (true, Some(cancel)) = (state.cancelled, &current) {
            cancel();
        }
        if let Some((_, slot)) = state.runs.iter_mut().find(|(id, _)| *id == run) {
            *slot = current;
        }
    }
}

/// Identifies a group of one run: its backends and the groups it waits for.
type GroupId = usize;

/// The first group of the run to end without finishing, and the group to cancel when
/// a backend does.
struct Watch<T: ScheduleTypes> {
    /// Recorded when the group completes, so a group the run cancels because another
    /// one failed is recorded after it, and never reported in its place.
    first_failure: Option<GroupId>,
    current: Option<Canceller<T>>,
}

/// One run: its backends, and what stops it.
struct Run<T: ScheduleTypes> {
    watch: Arc<Mutex<Watch<T>>>,
    cancel: CancellationToken,
    /// This run's entry in `cancel`.
    registration: u64,
    next_group: GroupId,
    /// Backends started and not yet waited for, in start order.
    backends: Vec<(GroupId, TaskGroupHandle<T>)>,
}

impl<T: ScheduleTypes> Run<T> {
    fn new(cancel: CancellationToken) -> Self {
        let registration = cancel.register();
        Self {
            watch: Arc::new(Mutex::new(Watch {
                first_failure: None,
                current: None,
            })),
            cancel,
            registration,
            next_group: 0,
            backends: Vec::new(),
        }
    }

    /// How many backends were started and not yet waited for.
    fn pending_backends(&self) -> usize {
        self.backends.len()
    }

    /// Records, once `handle`'s group completes, whether it is the run's first group to
    /// end without finishing; a backend that does so cancels the group the run waits
    /// for. Returns the group's id.
    fn watch(&mut self, handle: &TaskGroupHandle<T>, backend: bool) -> GroupId {
        let id = self.next_group;
        self.next_group += 1;
        let watch = Arc::clone(&self.watch);
        handle.on_complete(move |finished| {
            if finished {
                return;
            }
            let current = {
                let mut watch = watch.lock().expect("watch mutex poisoned");
                watch.first_failure.get_or_insert(id);
                if backend {
                    watch.current.clone()
                } else {
                    None
                }
            };
            if let Some(current) = current {
                current.cancel();
            }
        });
        id
    }

    fn start_backend(&mut self, handle: TaskGroupHandle<T>) {
        let id = self.watch(&handle, true);
        self.backends.push((id, handle));
    }

    /// Runs a group to its end; returns what the run returns if it stops there.
    fn run(&mut self, handle: TaskGroupHandle<T>) -> Option<BpResult<TaskStatus, T>> {
        let id = self.watch(&handle, false);
        let status = self.wait(handle);
        self.check(id, status)
    }

    /// Waits for a group, cancelling it if a backend fails or the run is cancelled
    /// meanwhile (or already).
    fn wait(&self, handle: TaskGroupHandle<T>) -> BpResult<TaskStatus, T> {
        let canceller = handle.canceller();
        {
            let mut watch = self.watch.lock().expect("watch mutex poisoned");
            if watch.first_failure.is_some() {
                canceller.cancel();
            }
            watch.current = Some(canceller.clone());
        }
        self.cancel.set_current(
            self.registration,
            Some(Box::new(move || canceller.cancel())),
        );
        let status = handle.wait();
        self.cancel.set_current(self.registration, None);
        self.watch.lock().expect("watch mutex poisoned").current = None;
        status
    }

    /// What the run returns if it stops after group `id` ended with `status`: the
    /// result of the first group to end without finishing if that was a backend still
    /// unwaited for, else `status` if the group did not finish, else `Cancelled` if the
    /// token was cancelled.
    fn check(
        &mut self,
        id: GroupId,
        status: BpResult<TaskStatus, T>,
    ) -> Option<BpResult<TaskStatus, T>> {
        let first_failure = self
            .watch
            .lock()
            .expect("watch mutex poisoned")
            .first_failure;
        if let Some(failed) = first_failure.filter(|&failed| failed != id) {
            if let Some(index) = self.backends.iter().position(|(id, _)| *id == failed) {
                // Completed already: this does not block.
                return Some(self.backends.remove(index).1.wait());
            }
        }
        if !matches!(status, Ok(TaskStatus::Finished)) {
            return Some(status);
        }
        if self.cancel.is_cancelled() {
            return Some(Ok(TaskStatus::Cancelled));
        }
        None
    }

    /// Waits, in start order, for the backends started at `first` or later; returns
    /// what the run returns if it stops.
    fn wait_backends_from(&mut self, first: usize) -> Option<BpResult<TaskStatus, T>> {
        while self.backends.len() > first {
            let (id, handle) = self.backends.remove(first);
            let status = self.wait(handle);
            if let Some(stop) = self.check(id, status) {
                return Some(stop);
            }
        }
        None
    }
}

impl<T: ScheduleTypes> Drop for Run<T> {
    fn drop(&mut self) {
        self.cancel.unregister(self.registration);
        for (_, handle) in &self.backends {
            handle.cancel();
        }
        for (_, handle) in self.backends.drain(..) {
            let _ = handle.wait();
        }
    }
}

impl std::fmt::Debug for CancellationToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CancellationToken")
            .field("cancelled", &self.is_cancelled())
            .finish_non_exhaustive()
    }
}
