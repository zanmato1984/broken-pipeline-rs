//! A resumer that stays pending while its lane blocks again and again must not keep
//! every awaiter it was part of.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use broken_pipeline::{
    compile, BpResult, OpOutput, Pipeline, PipelineChannel, PipelineTypes, SharedResumer,
    SinkOperator, SourceOperator, TaskContext, ThreadId,
};

use super::{CallbackResumer, CoroResumer, SingleThreadResumer};
use crate::{
    run_pipeline, AsyncDualPoolScheduler, NaiveParallelScheduler, ParallelCoroScheduler,
    ScheduleError, ScheduleTypes, Scheduler, SequentialCoroScheduler,
};

struct Types;

impl PipelineTypes for Types {
    type Batch = i64;
    type Error = String;
    type Context = ();
}

impl ScheduleTypes for Types {
    fn from_schedule_error(error: ScheduleError) -> String {
        error.to_string()
    }
}

type Out = BpResult<OpOutput<i64>, Types>;

fn num_watched(resumer: &SharedResumer) -> usize {
    let any = resumer.as_any();
    if let Some(resumer) = any.downcast_ref::<CallbackResumer>() {
        resumer.num_watched()
    } else if let Some(resumer) = any.downcast_ref::<CoroResumer>() {
        resumer.num_watched()
    } else {
        any.downcast_ref::<SingleThreadResumer>()
            .expect("a resumer of this crate")
            .num_watched()
    }
}

/// Blocks once, on a resumer [`Churn`] resumes at its end.
struct Held(Arc<Mutex<Option<SharedResumer>>>);

impl SourceOperator<Types> for Held {
    fn name(&self) -> &str {
        "Held"
    }
    fn source(&self, ctx: &TaskContext<Types>, _: ThreadId) -> Out {
        let mut slot = self.0.lock().unwrap();
        if slot.is_some() {
            return Ok(OpOutput::Finished(None));
        }
        let resumer = ctx.make_resumer()?;
        *slot = Some(Arc::clone(&resumer));
        Ok(OpOutput::Blocked(resumer))
    }
}

/// Blocks `blocks` times, each time on a resumer resumed already, so that every block
/// makes a new awaiter that also waits on [`Held`]'s pending resumer. Records the most
/// awaiters that resumer tracked.
struct Churn {
    held: Arc<Mutex<Option<SharedResumer>>>,
    blocks: usize,
    done: AtomicUsize,
    peak: Arc<AtomicUsize>,
}

impl SourceOperator<Types> for Churn {
    fn name(&self) -> &str {
        "Churn"
    }
    fn source(&self, ctx: &TaskContext<Types>, _: ThreadId) -> Out {
        let held = self
            .held
            .lock()
            .unwrap()
            .clone()
            .expect("Held blocks first");
        self.peak.fetch_max(num_watched(&held), Ordering::SeqCst);
        if self.done.fetch_add(1, Ordering::SeqCst) < self.blocks {
            let resumer = ctx.make_resumer()?;
            resumer.resume();
            return Ok(OpOutput::Blocked(resumer));
        }
        held.resume();
        Ok(OpOutput::Finished(None))
    }
}

struct Discard;

impl SinkOperator<Types> for Discard {
    fn name(&self) -> &str {
        "Discard"
    }
    fn sink(&self, _: &TaskContext<Types>, _: ThreadId, _: Option<i64>) -> Out {
        Ok(OpOutput::PipeSinkNeedsMore)
    }
}

#[test]
fn a_pending_resumer_forgets_the_awaiters_of_past_blocks() {
    const BLOCKS: usize = 2_000;
    let schedulers: Vec<(&str, Box<dyn Scheduler<Types>>)> = vec![
        ("naive", Box::new(NaiveParallelScheduler::default())),
        (
            "async_dual_pool",
            Box::new(AsyncDualPoolScheduler::new(2, 1)),
        ),
        ("parallel_coro", Box::new(ParallelCoroScheduler::default())),
        (
            "sequential_coro",
            Box::new(SequentialCoroScheduler::default()),
        ),
    ];
    for (name, scheduler) in schedulers {
        let held = Arc::new(Mutex::new(None));
        let peak = Arc::new(AtomicUsize::new(0));
        let pipeline = Pipeline::<Types>::new(
            "Churn",
            vec![
                PipelineChannel::new(Arc::new(Held(Arc::clone(&held))), vec![]),
                PipelineChannel::new(
                    Arc::new(Churn {
                        held,
                        blocks: BLOCKS,
                        done: AtomicUsize::new(0),
                        peak: Arc::clone(&peak),
                    }),
                    vec![],
                ),
            ],
            Arc::new(Discard),
        );
        let exec = compile(&pipeline, 1).expect("valid pipeline");
        let status = run_pipeline(&*scheduler, &exec, &scheduler.make_task_context(()));
        assert!(matches!(status, Ok(s) if s.is_finished()), "{name}");
        // The awaiter of the current block and, at most, that of the previous one
        // (which the scheduler may still be letting go of).
        let peak = peak.load(Ordering::SeqCst);
        assert!(
            peak <= 2,
            "{name}: the pending resumer tracked {peak} awaiters"
        );
    }
}
