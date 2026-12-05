//! Running a whole compiled pipeline.

use broken_pipeline::{BpResult, PipelineExec, TaskContext, TaskGroup, TaskStatus};

use crate::group::TaskGroupHandle;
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
/// fails or ends otherwise (for example `Cancelled`) and returns its result; backends
/// still running are then cancelled, as their handles are dropped.
///
/// A host that needs a different policy (overlapping stages, its own error handling)
/// can follow the same order with [`Scheduler::schedule_task_group`].
pub fn run_pipeline<T, S>(
    scheduler: &S,
    exec: &PipelineExec<T>,
    ctx: &TaskContext<T>,
) -> BpResult<TaskStatus, T>
where
    T: ScheduleTypes,
    S: Scheduler<T> + ?Sized,
{
    let start = |group: TaskGroup<T>| scheduler.schedule_task_group(group, ctx.clone());
    // Waits for a group; returns from `run_pipeline` unless it finished.
    macro_rules! finish {
        ($handle:expr) => {
            let status = $handle.wait()?;
            if !status.is_finished() {
                return Ok(status);
            }
        };
    }

    let sink_backend: Option<TaskGroupHandle<T>> = exec.sink().backend.clone().map(start);
    for stage in exec.pipelinexes() {
        let sources = stage.source_execs();
        let source_backends = sources
            .iter()
            .filter_map(|source| source.backend.clone())
            .map(start)
            .collect::<Vec<_>>();
        for group in sources.into_iter().flat_map(|source| source.frontend) {
            finish!(start(group));
        }
        finish!(start(stage.pipe_exec().task_group()));
        for backend in source_backends {
            finish!(backend);
        }
    }
    for group in exec.sink().frontend.iter().cloned() {
        finish!(start(group));
    }
    if let Some(backend) = sink_backend {
        finish!(backend);
    }
    Ok(TaskStatus::Finished)
}
