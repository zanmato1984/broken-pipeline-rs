//! `ChannelLane`: the runtime's step rules for a host that keeps the progress of a lane
//! itself, brings its batches and may take the results back.

mod support;

use std::sync::Arc;

use broken_pipeline::{
    compile, ChannelLane, LaneProgress, OpOutput, Pipeline, PipelineChannel, SharedPipeOp,
    SharedSinkOp, TaskStatus,
};

use support::{
    awaiter_resumers, shared_pipe, shared_sink, shared_source, test_context, trace_log, traces,
    ScriptOutput, ScriptedPipe, ScriptedSink, ScriptedSource, Step, TestTypes, Trace, TraceLog,
};

use ScriptOutput::{
    Finished, PipeEven, PipeSinkNeedsMore, PipeYield, PipeYieldBack, SourcePipeHasMore,
};

type Pipes = Vec<SharedPipeOp<TestTypes>>;

fn out(output: ScriptOutput) -> Step {
    Step::output(output)
}

/// Two pipes that between them give every output, and drain with a yield and a block.
fn pipes(log: &TraceLog) -> Pipes {
    let pipe = |name: &str, steps, drains| {
        shared_pipe(ScriptedPipe::new(
            name,
            vec![steps],
            vec![drains],
            None,
            Arc::clone(log),
        ))
    };
    let first = pipe(
        "First",
        vec![
            out(SourcePipeHasMore(10)).with_expected_input(Some(1)),
            Step::blocked().with_expected_null_input(),
            out(PipeEven(11)).with_expected_null_input(),
            out(PipeYield).with_expected_input(Some(2)),
            out(PipeYieldBack).with_expected_null_input(),
            out(PipeEven(20)).with_expected_null_input(),
            out(PipeSinkNeedsMore).with_expected_input(Some(3)),
        ],
        vec![
            out(SourcePipeHasMore(90)),
            Step::blocked(),
            out(Finished(Some(91))),
        ],
    );
    let second = pipe(
        "Second",
        vec![
            out(SourcePipeHasMore(100)).with_expected_input(Some(10)),
            out(PipeEven(101)).with_expected_null_input(),
            out(PipeEven(110)).with_expected_input(Some(11)),
            out(PipeEven(200)).with_expected_input(Some(20)),
            out(PipeEven(900)).with_expected_input(Some(90)),
            out(PipeEven(910)).with_expected_input(Some(91)),
        ],
        vec![out(PipeYield), out(PipeYieldBack), out(Finished(Some(999)))],
    );
    vec![first, second]
}

/// Takes every batch, some of them only after a wait.
fn sink(log: &TraceLog) -> SharedSinkOp<TestTypes> {
    let steps = vec![
        Step::blocked().with_expected_input(Some(100)),
        out(PipeSinkNeedsMore).with_expected_null_input(),
        out(PipeSinkNeedsMore).with_expected_input(Some(101)),
        out(PipeSinkNeedsMore).with_expected_input(Some(110)),
        out(PipeSinkNeedsMore).with_expected_input(Some(200)),
        out(PipeSinkNeedsMore).with_expected_input(Some(900)),
        Step::blocked().with_expected_input(Some(910)),
        out(PipeSinkNeedsMore).with_expected_null_input(),
        out(PipeSinkNeedsMore).with_expected_input(Some(999)),
    ];
    shared_sink(ScriptedSink::new("Sink", vec![steps], Arc::clone(log)))
}

/// Offers 1, 2 and 3, each once the one before it is used up, and finishes the lane.
/// Returns how each step ended.
fn drive(pipes: &Pipes, sink: Option<&SharedSinkOp<TestTypes>>) -> Vec<OpOutput<i32>> {
    let ctx = test_context();
    let draining = [0, 1];
    let mut progress = LaneProgress::default();
    let mut batches = [1, 2, 3].into_iter();
    let mut outputs = Vec::new();
    loop {
        let pending = progress.is_pending();
        let mut lane = ChannelLane::new(pipes, sink, &draining, &mut progress);
        let output = if pending {
            lane.resume(&ctx, 0)
        } else if let Some(batch) = batches.next() {
            lane.offer(&ctx, 0, batch)
        } else {
            lane.finish(&ctx, 0)
        };
        outputs.push(output.expect("unexpected error"));
        if let Some(OpOutput::Finished(_)) = outputs.last() {
            return outputs;
        }
    }
}

/// How a task's step ends if its only channel's step ends with `output`.
fn status(output: &OpOutput<i32>) -> &'static str {
    match output {
        OpOutput::Blocked(_) => "BLOCKED",
        OpOutput::PipeYield => "YIELD",
        OpOutput::Finished(_) => "FINISHED",
        _ => "CONTINUE",
    }
}

fn runtime() -> (Vec<&'static str>, Vec<Trace>) {
    let log = trace_log();
    let source = shared_source(ScriptedSource::new(
        "Source",
        vec![vec![
            out(SourcePipeHasMore(1)),
            out(SourcePipeHasMore(2)),
            out(Finished(Some(3))),
        ]],
        trace_log(),
    ));
    let channel = PipelineChannel::new(source, pipes(&log));
    let pipeline = Pipeline::<TestTypes>::new("Lane", vec![channel], sink(&log));
    let exec = compile(&pipeline, 1).expect("valid pipeline").pipelinexes()[0].pipe_exec();
    let ctx = test_context();
    let mut statuses = Vec::new();
    loop {
        let status = exec.step(&ctx, 0).expect("unexpected error");
        statuses.push(status.label());
        match status {
            TaskStatus::Finished => return (statuses, traces(&log)),
            TaskStatus::Blocked(awaiter) => {
                awaiter_resumers(&awaiter).iter().for_each(|r| r.resume())
            }
            _ => {}
        }
    }
}

#[test]
fn a_lane_takes_the_steps_of_the_runtime() {
    let log = trace_log();
    let outputs = drive(&pipes(&log), Some(&sink(&log)));
    let statuses = outputs.iter().map(status).collect::<Vec<_>>();
    assert_eq!((statuses, traces(&log)), runtime());
    assert!(outputs
        .iter()
        .all(|output| !matches!(output, OpOutput::PipeEven(_) | OpOutput::Finished(Some(_)))));
}

#[test]
fn a_lane_without_a_sink_returns_its_batches() {
    let log = trace_log();
    let results = |outputs: Vec<OpOutput<i32>>| {
        let batches = outputs.into_iter().filter_map(|output| match output {
            OpOutput::PipeEven(batch) => Some(batch),
            _ => None,
        });
        batches.collect::<Vec<_>>()
    };
    let expected = [100, 101, 110, 200, 900, 910, 999];
    assert_eq!(results(drive(&pipes(&log), None)), expected);
    // The pipes see the same calls as with a sink.
    let (_, mut calls) = runtime();
    calls.retain(|call| call.op != "Sink");
    assert_eq!(traces(&log), calls);
    // A channel of no pipes hands every batch back.
    assert_eq!(results(drive(&vec![], None)), [1, 2, 3]);
}

#[test]
fn a_source_ends_before_its_last_batch_leaves_the_pipes() {
    let log = trace_log();
    let steps = vec![vec![out(SourcePipeHasMore(1)), out(Finished(Some(2)))]];
    let source = shared_source(ScriptedSource::new("Source", steps, Arc::clone(&log)));
    let twice = vec![vec![
        out(PipeEven(10)),
        out(SourcePipeHasMore(20)),
        out(PipeEven(21)),
    ]];
    let pipe = ScriptedPipe::new("Pipe", twice, vec![], None, log);
    let pipes = vec![shared_pipe(pipe)];
    let ctx = test_context();
    let mut progress = LaneProgress::default();
    let mut seen = Vec::new();
    loop {
        let mut lane = ChannelLane::new(&pipes, None, &[], &mut progress);
        match lane.pull(&ctx, 0, &source).expect("unexpected error") {
            OpOutput::PipeEven(batch) => seen.push((batch, progress.source_ended())),
            OpOutput::Finished(None) => break,
            output => panic!("{output:?}"),
        }
    }
    assert_eq!(seen, [(10, false), (20, true), (21, true)]);
}

#[test]
#[should_panic(expected = "the lane must be resumed first")]
fn a_pending_lane_takes_no_batch() {
    let log = trace_log();
    let pipes = pipes(&log);
    let ctx = test_context();
    let mut progress = LaneProgress::default();
    let mut lane = ChannelLane::new(&pipes, None, &[], &mut progress);
    assert!(lane.offer(&ctx, 0, 1).is_ok());
    let _ = lane.offer(&ctx, 0, 2);
}

#[test]
#[should_panic(expected = "the lane takes no batch once its pipes are drained")]
fn a_drained_lane_takes_no_batch() {
    let steps = vec![vec![out(PipeSinkNeedsMore), out(PipeSinkNeedsMore)]];
    let pipe = ScriptedPipe::new("Pipe", steps, vec![], None, trace_log());
    let pipes = vec![shared_pipe(pipe)];
    let ctx = test_context();
    let mut progress = LaneProgress::default();
    let mut lane = ChannelLane::new(&pipes, None, &[], &mut progress);
    assert!(lane.offer(&ctx, 0, 1).is_ok());
    assert!(matches!(lane.finish(&ctx, 0), Ok(OpOutput::Finished(None))));
    let _ = lane.offer(&ctx, 0, 2);
}

#[test]
#[should_panic(expected = "the lane has nothing to resume")]
fn a_lane_that_is_not_pending_cannot_be_resumed() {
    let mut progress = LaneProgress::default();
    let _ = ChannelLane::<TestTypes>::new(&[], None, &[], &mut progress).resume(&test_context(), 0);
}
