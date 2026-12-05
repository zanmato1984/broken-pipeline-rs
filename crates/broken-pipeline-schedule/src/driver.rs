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
/// Returns `Finished` once every group has finished. Stops at the first group that
/// fails or ends otherwise (for example `Cancelled`) and returns its result. A backend
/// that fails while other groups run cancels the group being waited for at the time
/// (which may be blocked on the data that backend was to deliver), and its own result
/// is returned. Either way, the backends still running are cancelled and waited for
/// before `run_pipeline` returns.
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
/// result is `Cancelled` (or an error that a group reported first).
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
            let status = run.wait(start($group));
            if let Some(stop) = run.check(status) {
                return stop;
            }
        };
    }

    if let Some(group) = exec.sink().backend.clone() {
        run.start_backend(start(group));
    }
    for stage in exec.pipelinexes() {
        let sources = stage.source_execs();
        let first_source_backend = run.backends.len();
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

/// Cancels a [`run_pipeline_with`] from another thread.
///
/// Clones share one token. Once cancelled, a token stays cancelled: a run started
/// with it returns `Cancelled` at once.
#[derive(Clone, Default)]
pub struct CancellationToken(Arc<Mutex<TokenState>>);

type CancelFn = Box<dyn Fn() + Send>;

#[derive(Default)]
struct TokenState {
    cancelled: bool,
    /// Cancels the group the run waits for at the moment.
    current: Option<CancelFn>,
}

impl CancellationToken {
    /// A token not yet cancelled.
    pub fn new() -> Self {
        Self::default()
    }

    /// Cancels the run using this token, if any (see [`run_pipeline_with`]).
    pub fn cancel(&self) {
        let mut state = self.0.lock().expect("token mutex poisoned");
        state.cancelled = true;
        if let Some(cancel) = &state.current {
            cancel();
        }
    }

    /// Whether [`CancellationToken::cancel`] was called.
    pub fn is_cancelled(&self) -> bool {
        self.0.lock().expect("token mutex poisoned").cancelled
    }

    /// Makes `current` what `cancel` stops (running it at once if cancelled already).
    fn set_current(&self, current: Option<CancelFn>) {
        let mut state = self.0.lock().expect("token mutex poisoned");
        if let (true, Some(cancel)) = (state.cancelled, &current) {
            cancel();
        }
        state.current = current;
    }
}

/// Whether a backend has failed, and the group to cancel when one does.
struct Watch<T: ScheduleTypes> {
    failed: bool,
    current: Option<Canceller<T>>,
}

/// One run: its backends, and what stops it.
struct Run<T: ScheduleTypes> {
    watch: Arc<Mutex<Watch<T>>>,
    cancel: CancellationToken,
    /// Backends started and not yet waited for, in start order.
    backends: Vec<TaskGroupHandle<T>>,
}

impl<T: ScheduleTypes> Run<T> {
    fn new(cancel: CancellationToken) -> Self {
        Self {
            watch: Arc::new(Mutex::new(Watch {
                failed: false,
                current: None,
            })),
            cancel,
            backends: Vec::new(),
        }
    }

    fn start_backend(&mut self, handle: TaskGroupHandle<T>) {
        let watch = Arc::clone(&self.watch);
        handle.on_complete(move |finished| {
            if !finished {
                let mut watch = watch.lock().expect("watch mutex poisoned");
                watch.failed = true;
                if let Some(current) = &watch.current {
                    current.cancel();
                }
            }
        });
        self.backends.push(handle);
    }

    /// Waits for a group, cancelling it if a backend fails or the run is cancelled
    /// meanwhile (or already).
    fn wait(&self, handle: TaskGroupHandle<T>) -> BpResult<TaskStatus, T> {
        let canceller = handle.canceller();
        {
            let mut watch = self.watch.lock().expect("watch mutex poisoned");
            if watch.failed {
                canceller.cancel();
            }
            watch.current = Some(canceller.clone());
        }
        self.cancel
            .set_current(Some(Box::new(move || canceller.cancel())));
        let status = handle.wait();
        self.cancel.set_current(None);
        self.watch.lock().expect("watch mutex poisoned").current = None;
        status
    }

    /// What the run returns if it stops after a group ended with `status`.
    fn check(&mut self, status: BpResult<TaskStatus, T>) -> Option<BpResult<TaskStatus, T>> {
        if self.watch.lock().expect("watch mutex poisoned").failed {
            return Some(self.backend_failure(status));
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
            let handle = self.backends.remove(first);
            let status = self.wait(handle);
            if let Some(stop) = self.check(status) {
                return Some(stop);
            }
        }
        None
    }

    /// The result of a backend that failed, or `otherwise` if none can be found.
    fn backend_failure(&mut self, otherwise: BpResult<TaskStatus, T>) -> BpResult<TaskStatus, T> {
        let mut index = 0;
        while index < self.backends.len() {
            if self.backends[index].is_done() {
                let status = self.backends.remove(index).wait();
                if !matches!(status, Ok(TaskStatus::Finished)) {
                    return status;
                }
            } else {
                index += 1;
            }
        }
        otherwise
    }
}

impl<T: ScheduleTypes> Drop for Run<T> {
    fn drop(&mut self) {
        for handle in &self.backends {
            handle.cancel();
        }
        for handle in self.backends.drain(..) {
            let _ = handle.wait();
        }
    }
}
