//! How `PipeExec` scales with lanes, without a scheduler, std only:
//!
//! ```text
//! cargo bench -p broken-pipeline --no-default-features
//! ```
//!
//! Each lane steps its task instance on a thread of its own, moving 1M one-row batches
//! through source -> pipe -> sink; the operators keep per-lane state on separate cache
//! lines, and every lane uses clones of one `TaskContext`, as schedulers do. Reports
//! wall time per batch of one lane: flat as lanes are added while the lanes share
//! nothing, which this guards.

use std::hint::black_box;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Instant;

use broken_pipeline::{
    compile, BpResult, OpOutput, PipeOperator, Pipeline, PipelineChannel, PipelineTypes,
    SinkOperator, SourceOperator, TaskContext, ThreadId,
};

const BATCHES: usize = 1_000_000;

struct Types;

impl PipelineTypes for Types {
    type Batch = i64;
    type Error = String;
    type Context = ();
}

#[repr(align(128))]
#[derive(Default)]
struct Padded<V>(V);

struct Rows(Vec<Padded<AtomicUsize>>);

impl SourceOperator<Types> for Rows {
    fn name(&self) -> &str {
        "Rows"
    }
    fn source(&self, _: &TaskContext<Types>, lane: ThreadId) -> BpResult<OpOutput<i64>, Types> {
        let row = self.0[lane].0.fetch_add(1, Ordering::Relaxed);
        Ok(if row < BATCHES {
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
    fn pipe(
        &self,
        _: &TaskContext<Types>,
        _: ThreadId,
        input: Option<i64>,
    ) -> BpResult<OpOutput<i64>, Types> {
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
    fn sink(
        &self,
        _: &TaskContext<Types>,
        lane: ThreadId,
        input: Option<i64>,
    ) -> BpResult<OpOutput<i64>, Types> {
        self.0[lane]
            .0
            .fetch_add(input.unwrap_or(0), Ordering::Relaxed);
        Ok(OpOutput::PipeSinkNeedsMore)
    }
}

/// Nanoseconds per batch of one lane.
fn run(lanes: usize) -> f64 {
    let pipeline = Pipeline::<Types>::new(
        "LaneScaling",
        vec![PipelineChannel::new(
            Arc::new(Rows((0..lanes).map(|_| Padded::default()).collect())),
            vec![Arc::new(Double)],
        )],
        Arc::new(Sum((0..lanes).map(|_| Padded::default()).collect())),
    );
    let exec = compile(&pipeline, lanes).expect("valid pipeline");
    let stage = exec.pipelinexes()[0].pipe_exec();
    // Nothing blocks, so the factories are never called.
    let ctx = TaskContext::<Types>::new(
        (),
        Arc::new(|| Err("unused".to_string())),
        Arc::new(|_| Err("unused".to_string())),
    );
    let start = Instant::now();
    std::thread::scope(|scope| {
        for lane in 0..lanes {
            let (stage, ctx) = (stage.clone(), ctx.clone());
            scope.spawn(
                move || {
                    while !black_box(stage.step(&ctx, lane).expect("step")).is_finished() {}
                },
            );
        }
    });
    start.elapsed().as_nanos() as f64 / BATCHES as f64
}

fn main() {
    let max_lanes = std::thread::available_parallelism().map_or(1, |n| n.get());
    println!("{BATCHES} batches per lane; best of 3 runs");
    println!("{:<6} {:>14}", "lanes", "ns/batch/lane");
    for lanes in [1, 2, 4, 8].into_iter().filter(|&lanes| lanes <= max_lanes) {
        let best = (0..3).map(|_| run(lanes)).fold(f64::MAX, f64::min);
        println!("{lanes:<6} {best:>14.1}");
    }
}
