//! Two channels share a filtering pipe and feed one summing sink; the compiled plan
//! runs on `AsyncDualPoolScheduler` with four task instances per stage.
//!
//! ```text
//! cargo run -p broken-pipeline-schedule --example union_all --no-default-features
//! ```

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use broken_pipeline::{
    compile, BpResult, OpOutput, PipeOperator, Pipeline, PipelineChannel, PipelineTypes,
    SinkOperator, SourceOperator, TaskContext, TaskGroup, ThreadId,
};
use broken_pipeline_schedule::{AsyncDualPoolScheduler, ScheduleError, ScheduleTypes, Scheduler};

/// Batches are plain vectors of rows; errors are strings.
struct Types;

impl PipelineTypes for Types {
    type Batch = Vec<i64>;
    type Error = String;
    type Context = ();
}

impl ScheduleTypes for Types {
    fn from_schedule_error(error: ScheduleError) -> String {
        error.to_string()
    }
}

type Output = BpResult<OpOutput<Vec<i64>>, Types>;

/// Emits the rows `start..end` in batches; the lanes take batches in turn.
struct RangeSource {
    name: &'static str,
    next: Mutex<i64>,
    end: i64,
    batch_size: i64,
}

impl RangeSource {
    fn new(name: &'static str, start: i64, end: i64, batch_size: i64) -> Self {
        Self {
            name,
            next: Mutex::new(start),
            end,
            batch_size,
        }
    }
}

impl SourceOperator<Types> for RangeSource {
    fn name(&self) -> &str {
        self.name
    }

    fn source(&self, _: &TaskContext<Types>, _: ThreadId) -> Output {
        let mut next = self.next.lock().unwrap();
        if *next >= self.end {
            return Ok(OpOutput::Finished(None));
        }
        let start = *next;
        *next = (start + self.batch_size).min(self.end);
        Ok(OpOutput::SourcePipeHasMore((start..*next).collect()))
    }
}

/// Keeps the even rows of each batch, and counts the rows it dropped on each lane; its
/// drain reports that count once per lane, after both channels are exhausted.
struct KeepEven {
    dropped: Mutex<Vec<i64>>,
}

impl PipeOperator<Types> for KeepEven {
    fn name(&self) -> &str {
        "KeepEven"
    }

    fn pipe(&self, _: &TaskContext<Types>, lane: ThreadId, input: Option<Vec<i64>>) -> Output {
        let Some(batch) = input else {
            return Ok(OpOutput::PipeSinkNeedsMore);
        };
        let (even, odd): (Vec<i64>, Vec<i64>) = batch.into_iter().partition(|row| row % 2 == 0);
        self.dropped.lock().unwrap()[lane] += odd.len() as i64;
        Ok(OpOutput::PipeEven(even))
    }

    fn has_drain(&self) -> bool {
        true
    }

    fn drain(&self, _: &TaskContext<Types>, lane: ThreadId) -> Output {
        let dropped = self.dropped.lock().unwrap()[lane];
        println!("lane {lane}: dropped {dropped} odd rows");
        Ok(OpOutput::Finished(None))
    }
}

/// Sums every row it receives, from any lane.
#[derive(Default)]
struct SumSink {
    rows: AtomicI64,
    sum: AtomicI64,
}

impl SinkOperator<Types> for SumSink {
    fn name(&self) -> &str {
        "SumSink"
    }

    fn sink(&self, _: &TaskContext<Types>, _: ThreadId, input: Option<Vec<i64>>) -> Output {
        if let Some(batch) = input {
            self.rows.fetch_add(batch.len() as i64, Ordering::Relaxed);
            self.sum
                .fetch_add(batch.iter().sum::<i64>(), Ordering::Relaxed);
        }
        Ok(OpOutput::PipeSinkNeedsMore)
    }
}

fn main() -> Result<(), String> {
    const DOP: usize = 4;
    let keep_even = Arc::new(KeepEven {
        dropped: Mutex::new(vec![0; DOP]),
    });
    let sink = Arc::new(SumSink::default());
    let pipeline = Pipeline::<Types>::new(
        "UnionAll",
        vec![
            PipelineChannel::new(
                Arc::new(RangeSource::new("Low", 0, 10_000, 256)),
                vec![keep_even.clone()],
            ),
            PipelineChannel::new(
                Arc::new(RangeSource::new("High", 10_000, 20_000, 256)),
                vec![keep_even.clone()],
            ),
        ],
        sink.clone(),
    );
    let exec = compile(&pipeline, DOP).map_err(|error| error.to_string())?;

    let scheduler = AsyncDualPoolScheduler::<Types>::new(DOP, 2);
    let ctx = scheduler.make_task_context(());
    let start = |group: TaskGroup<Types>| scheduler.schedule_task_group(group, ctx.clone());

    // The general driving order. These operators have no frontend or backend task
    // groups, but a hash join or a spilling aggregation would.
    let backends: Vec<_> = exec.sink().backend.iter().cloned().map(&start).collect();
    for stage in exec.pipelinexes() {
        for source in stage.source_execs() {
            for group in source.frontend {
                start(group).wait()?;
            }
        }
        let status = start(stage.pipe_exec().task_group()).wait()?;
        assert!(status.is_finished(), "{}: {status:?}", stage.name());
    }
    for group in exec.sink().frontend.iter().cloned() {
        start(group).wait()?;
    }
    for backend in backends {
        backend.wait()?;
    }

    let rows = sink.rows.load(Ordering::Relaxed);
    let sum = sink.sum.load(Ordering::Relaxed);
    println!("{rows} even rows, sum {sum}");
    assert_eq!(rows, 10_000);
    assert_eq!(sum, (0..20_000).filter(|row| row % 2 == 0).sum::<i64>());
    Ok(())
}
