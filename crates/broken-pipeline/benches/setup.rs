//! What a pipeline costs before its first batch, std only:
//!
//! ```text
//! cargo bench -p broken-pipeline --no-default-features --bench setup
//! ```
//!
//! A host that compiles a pipeline per request pays this once per request, whatever the
//! number of rows. Every pipeline here delivers no batch. `compile` turns the pipeline
//! into stages; `start` creates the runtime of its one stage; `run` steps every lane to
//! its end; `drop` frees the pipeline, its stages and the runtime. The operators are
//! created outside the measured time.

use std::hint::black_box;
use std::sync::Arc;
use std::time::{Duration, Instant};

use broken_pipeline::{
    compile, BpResult, OpOutput, PipeOperator, Pipeline, PipelineChannel, PipelineTypes,
    SharedPipeOp, SinkOperator, SourceOperator, TaskContext, ThreadId,
};

struct Types;

impl PipelineTypes for Types {
    type Batch = i64;
    type Error = String;
    type Context = ();
}

type Output = BpResult<OpOutput<i64>, Types>;

/// Not zero-sized, nor is [`Forward`]: operators are told apart by address.
struct Empty(#[allow(dead_code)] usize);

impl SourceOperator<Types> for Empty {
    fn name(&self) -> &str {
        "Empty"
    }
    fn source(&self, _: &TaskContext<Types>, _: ThreadId) -> Output {
        Ok(OpOutput::Finished(None))
    }
}

struct Forward(#[allow(dead_code)] usize);

impl PipeOperator<Types> for Forward {
    fn name(&self) -> &str {
        "Forward"
    }
    fn pipe(&self, _: &TaskContext<Types>, _: ThreadId, input: Option<i64>) -> Output {
        Ok(input.map_or(OpOutput::PipeSinkNeedsMore, OpOutput::PipeEven))
    }
}

struct Discard;

impl SinkOperator<Types> for Discard {
    fn name(&self) -> &str {
        "Discard"
    }
    fn sink(&self, _: &TaskContext<Types>, _: ThreadId, _: Option<i64>) -> Output {
        Ok(OpOutput::PipeSinkNeedsMore)
    }
}

/// The time of each phase for one pipeline whose channels share their pipes.
fn phases(channels: usize, pipes: usize, lanes: usize, ctx: &TaskContext<Types>) -> [Duration; 4] {
    let shared: Vec<SharedPipeOp<Types>> = (0..pipes)
        .map(|id| Arc::new(Forward(id)) as SharedPipeOp<Types>)
        .collect();
    let inputs = (0..channels)
        .map(|id| PipelineChannel::new(Arc::new(Empty(id)), shared.clone()))
        .collect();
    let pipeline = Pipeline::<Types>::new("Setup", inputs, Arc::new(Discard));
    let start = Instant::now();
    let exec = compile(&pipeline, lanes).expect("valid pipeline");
    let compiled = Instant::now();
    let stage = exec.pipelinexes()[0].pipe_exec();
    let started = Instant::now();
    for lane in 0..lanes {
        while !black_box(stage.step(ctx, lane).expect("step")).is_finished() {}
    }
    let ran = Instant::now();
    drop((pipeline, exec, stage));
    let end = Instant::now();
    [
        compiled - start,
        started - compiled,
        ran - started,
        end - ran,
    ]
}

fn main() {
    // Nothing blocks, so the factories are never called.
    let ctx = TaskContext::<Types>::new(
        (),
        Arc::new(|| Err("unused".to_string())),
        Arc::new(|_| Err("unused".to_string())),
    );
    println!("mean ns per pipeline; the median of 21 rounds");
    println!(
        "{:<9} {:<6} {:<6} {:>9} {:>9} {:>9} {:>9} {:>9}",
        "channels", "pipes", "lanes", "compile", "start", "run", "drop", "total"
    );
    for (channels, pipes, lanes) in [
        (1, 0, 1),
        (1, 1, 1),
        (1, 2, 1),
        (1, 2, 4),
        (1, 8, 1),
        (2, 2, 1),
        (64, 4, 1),
        (1024, 4, 1),
    ] {
        let pipelines = (20_000 / channels).max(20);
        let mut rounds = (0..21)
            .map(|_| {
                let mut sums = [Duration::ZERO; 4];
                for _ in 0..pipelines {
                    let phases = phases(channels, pipes, lanes, &ctx);
                    sums.iter_mut().zip(phases).for_each(|(sum, t)| *sum += t);
                }
                sums.map(|sum| sum.as_nanos() as f64 / pipelines as f64)
            })
            .collect::<Vec<_>>();
        rounds.sort_by(|a, b| a.iter().sum::<f64>().total_cmp(&b.iter().sum()));
        let [compile, start, run, drop] = rounds[rounds.len() / 2];
        println!(
            "{channels:<9} {pipes:<6} {lanes:<6} {compile:>9.0} {start:>9.0} {run:>9.0} \
             {drop:>9.0} {:>9.0}",
            compile + start + run + drop
        );
    }
}
