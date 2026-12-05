//! Per-step and per-batch overhead of the schedulers, std only:
//!
//! ```text
//! cargo bench -p broken-pipeline-schedule --no-default-features
//! ```
//!
//! - `steps`: a task group of 8 task instances, each running 100k trivial steps that
//!   return `Continue`: the cost of a scheduler round trip.
//! - `pipeline`: a compiled 8-lane pipeline (source -> pipe -> sink) moving 100k
//!   one-row batches per lane through `PipeExec` with `run_pipeline`: the cost of a
//!   batch through the reference runtime and the scheduler.
//!
//! Both report wall-clock time divided by the number of steps or batches over all
//! lanes, so the parallel schedulers gain from running lanes at once.

use std::hint::black_box;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use broken_pipeline::{
    compile, BpResult, OpOutput, PipeOperator, Pipeline, PipelineChannel, PipelineTypes,
    SinkOperator, SourceOperator, Task, TaskContext, TaskGroup, TaskStatus, ThreadId,
};
use broken_pipeline_schedule::{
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

const LANES: usize = 8;
const STEPS: usize = 100_000;

type Output = BpResult<OpOutput<i64>, Types>;

/// Keeps per-lane state on its own cache line, so lanes do not contend.
#[repr(align(128))]
#[derive(Default)]
struct Padded<T>(T);

struct Rows(Vec<Padded<AtomicUsize>>);

impl SourceOperator<Types> for Rows {
    fn name(&self) -> &str {
        "Rows"
    }
    fn source(&self, _: &TaskContext<Types>, lane: ThreadId) -> Output {
        let row = self.0[lane].0.fetch_add(1, Ordering::Relaxed);
        Ok(if row < STEPS {
            OpOutput::SourcePipeHasMore(row as i64)
        } else {
            OpOutput::Finished(None)
        })
    }
}

struct Double;

impl PipeOperator<Types> for Double {
    fn name(&self) -> &str {
        "Double"
    }
    fn pipe(&self, _: &TaskContext<Types>, _: ThreadId, input: Option<i64>) -> Output {
        Ok(input.map_or(OpOutput::PipeSinkNeedsMore, |row| {
            OpOutput::PipeEven(row * 2)
        }))
    }
}

struct Sum(Vec<Padded<AtomicI64>>);

impl SinkOperator<Types> for Sum {
    fn name(&self) -> &str {
        "Sum"
    }
    fn sink(&self, _: &TaskContext<Types>, lane: ThreadId, input: Option<i64>) -> Output {
        self.0[lane]
            .0
            .fetch_add(input.unwrap_or(0), Ordering::Relaxed);
        Ok(OpOutput::PipeSinkNeedsMore)
    }
}

/// Runs `f` three times and returns the fastest run.
fn best_of_three(mut f: impl FnMut()) -> Duration {
    (0..3)
        .map(|_| {
            let start = Instant::now();
            f();
            start.elapsed()
        })
        .min()
        .unwrap()
}

fn steps(scheduler: &dyn Scheduler<Types>) -> Duration {
    best_of_three(|| {
        let counters = Arc::new(
            (0..LANES)
                .map(|_| Padded(Mutex::new(0usize)))
                .collect::<Vec<_>>(),
        );
        let task = Task::new("Steps", move |_, task_id| {
            let mut count = counters[task_id].0.lock().unwrap();
            *count += 1;
            Ok(if *count < STEPS {
                TaskStatus::Continue
            } else {
                TaskStatus::Finished
            })
        });
        let status = scheduler
            .schedule_and_wait(TaskGroup::new("Steps", task, LANES), ())
            .unwrap();
        assert!(status.is_finished());
    })
}

fn pipeline(scheduler: &dyn Scheduler<Types>) -> Duration {
    best_of_three(|| {
        let sink = Arc::new(Sum((0..LANES).map(|_| Padded::default()).collect()));
        let pipeline = Pipeline::<Types>::new(
            "Bench",
            vec![PipelineChannel::new(
                Arc::new(Rows((0..LANES).map(|_| Padded::default()).collect())),
                vec![Arc::new(Double)],
            )],
            sink.clone(),
        );
        let exec = compile(&pipeline, LANES).unwrap();
        let ctx = scheduler.make_task_context(());
        assert!(run_pipeline(scheduler, &exec, &ctx).unwrap().is_finished());
        let total: i64 = sink
            .0
            .iter()
            .map(|lane| lane.0.load(Ordering::Relaxed))
            .sum();
        black_box(total);
    })
}

fn main() {
    let schedulers: Vec<(&str, Box<dyn Scheduler<Types>>)> = vec![
        (
            "AsyncDualPool(8 cpu, 2 io)",
            Box::new(AsyncDualPoolScheduler::<Types>::new(LANES, 2)),
        ),
        (
            "ParallelCoro",
            Box::new(ParallelCoroScheduler::<Types>::with_max_workers(LANES)),
        ),
        (
            "NaiveParallel",
            Box::new(NaiveParallelScheduler::<Types>::default()),
        ),
        (
            "SequentialCoro",
            Box::new(SequentialCoroScheduler::<Types>::default()),
        ),
    ];
    let total = (LANES * STEPS) as f64;
    println!("{LANES} lanes x {STEPS} steps or batches per lane; best of 3 runs");
    println!("{:<28} {:>12} {:>14}", "scheduler", "ns/step", "ns/batch");
    for (name, scheduler) in &schedulers {
        let step = steps(scheduler.as_ref()).as_nanos() as f64 / total;
        let batch = pipeline(scheduler.as_ref()).as_nanos() as f64 / total;
        println!("{name:<28} {step:>12.1} {batch:>14.1}");
    }
}
