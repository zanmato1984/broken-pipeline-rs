//! Protocol coverage for `PipeExec`, ported from the C++ `pipe_exec_test.cpp` suite:
//! error propagation from every callback in every state, multi-pipe/multi-drain
//! chains, drain yields, implicit-source stages and cross-lane cancellation.

mod support;

use std::sync::Arc;

use broken_pipeline::{compile, PipeExec, Pipeline, PipelineChannel, TaskStatus};

use support::{
    awaiter_resumers, shared_pipe, shared_sink, shared_source, test_context, trace, trace_log,
    traces, ScriptOutput, ScriptedPipe, ScriptedSink, ScriptedSource, Step, TestTypes,
};

use ScriptOutput::{
    Finished, PipeEven, PipeSinkNeedsMore, PipeYield, PipeYieldBack, SourcePipeHasMore,
};

fn out(output: ScriptOutput) -> Step {
    Step::output(output)
}

/// Steps lane 0 until it errors, resuming every blocked resumer along the way.
fn step_until_error(exec: &PipeExec<TestTypes>) -> String {
    let ctx = test_context();
    for _ in 0..64 {
        match exec.step(&ctx, 0) {
            Ok(TaskStatus::Blocked(awaiter)) => {
                for resumer in awaiter_resumers(&awaiter) {
                    resumer.resume();
                }
            }
            Ok(TaskStatus::Finished) => panic!("finished without the scripted error"),
            Ok(TaskStatus::Cancelled) => panic!("cancelled before the scripted error"),
            Ok(_) => {}
            Err(error) => return error,
        }
    }
    panic!("no error after 64 steps")
}

/// Steps lane 0 until it finishes, resuming every blocked resumer along the way, and
/// returns the statuses it observed.
fn step_until_finished(exec: &PipeExec<TestTypes>) -> Vec<&'static str> {
    let ctx = test_context();
    let mut labels = Vec::new();
    for _ in 0..64 {
        let status = exec.step(&ctx, 0).expect("unexpected error");
        labels.push(status.label());
        match status {
            TaskStatus::Finished => return labels,
            TaskStatus::Blocked(awaiter) => {
                for resumer in awaiter_resumers(&awaiter) {
                    resumer.resume();
                }
            }
            TaskStatus::Cancelled => panic!("unexpected cancellation"),
            _ => {}
        }
    }
    panic!("not finished after 64 steps: {labels:?}")
}

struct ErrorCase {
    name: &'static str,
    source: Vec<Step>,
    pipe: Option<Vec<Step>>,
    drain: Option<Vec<Step>>,
    sink: Vec<Step>,
}

fn error_cases() -> Vec<ErrorCase> {
    let boom = || Step::error("boom");
    vec![
        ErrorCase {
            name: "source error",
            source: vec![boom()],
            pipe: None,
            drain: None,
            sink: vec![],
        },
        ErrorCase {
            name: "source error after blocked",
            source: vec![Step::blocked(), boom()],
            pipe: None,
            drain: None,
            sink: vec![],
        },
        ErrorCase {
            name: "source error after has-more",
            source: vec![out(SourcePipeHasMore(1)), boom()],
            pipe: None,
            drain: None,
            sink: vec![out(PipeSinkNeedsMore)],
        },
        ErrorCase {
            name: "pipe error",
            source: vec![out(SourcePipeHasMore(1))],
            pipe: Some(vec![boom()]),
            drain: None,
            sink: vec![],
        },
        ErrorCase {
            name: "pipe error after even",
            source: vec![out(SourcePipeHasMore(1)), out(SourcePipeHasMore(2))],
            pipe: Some(vec![out(PipeEven(1)), boom()]),
            drain: None,
            sink: vec![out(PipeSinkNeedsMore)],
        },
        ErrorCase {
            name: "pipe error after needs-more",
            source: vec![out(SourcePipeHasMore(1)), out(SourcePipeHasMore(2))],
            pipe: Some(vec![out(PipeSinkNeedsMore), boom()]),
            drain: None,
            sink: vec![],
        },
        ErrorCase {
            name: "pipe error after has-more",
            source: vec![out(SourcePipeHasMore(1))],
            pipe: Some(vec![
                out(SourcePipeHasMore(1)),
                boom().with_expected_null_input(),
            ]),
            drain: None,
            sink: vec![out(PipeSinkNeedsMore)],
        },
        ErrorCase {
            name: "pipe error after yield-back",
            source: vec![out(SourcePipeHasMore(1))],
            pipe: Some(vec![
                out(PipeYield),
                out(PipeYieldBack).with_expected_null_input(),
                boom().with_expected_null_input(),
            ]),
            drain: None,
            sink: vec![],
        },
        ErrorCase {
            name: "pipe error after blocked",
            source: vec![out(SourcePipeHasMore(1))],
            pipe: Some(vec![Step::blocked(), boom().with_expected_null_input()]),
            drain: None,
            sink: vec![],
        },
        ErrorCase {
            name: "drain error",
            source: vec![out(Finished(None))],
            pipe: Some(vec![]),
            drain: Some(vec![boom()]),
            sink: vec![],
        },
        ErrorCase {
            name: "drain error after has-more",
            source: vec![out(Finished(None))],
            pipe: Some(vec![]),
            drain: Some(vec![out(SourcePipeHasMore(1)), boom()]),
            sink: vec![out(PipeSinkNeedsMore)],
        },
        ErrorCase {
            name: "drain error after yield-back",
            source: vec![out(Finished(None))],
            pipe: Some(vec![]),
            drain: Some(vec![out(PipeYield), out(PipeYieldBack), boom()]),
            sink: vec![],
        },
        ErrorCase {
            name: "drain error after blocked",
            source: vec![out(Finished(None))],
            pipe: Some(vec![]),
            drain: Some(vec![Step::blocked(), boom()]),
            sink: vec![],
        },
        ErrorCase {
            name: "sink error",
            source: vec![out(SourcePipeHasMore(1))],
            pipe: None,
            drain: None,
            sink: vec![boom()],
        },
        ErrorCase {
            name: "sink error after needs-more",
            source: vec![out(SourcePipeHasMore(1)), out(SourcePipeHasMore(2))],
            pipe: None,
            drain: None,
            sink: vec![out(PipeSinkNeedsMore), boom()],
        },
        ErrorCase {
            name: "sink error after blocked",
            source: vec![out(SourcePipeHasMore(1))],
            pipe: None,
            drain: None,
            sink: vec![Step::blocked(), boom().with_expected_null_input()],
        },
    ]
}

#[test]
fn errors_from_every_callback_and_state_propagate_and_cancel() {
    for case in error_cases() {
        let log = trace_log();
        let source = shared_source(ScriptedSource::new(
            "Source",
            vec![case.source, vec![]],
            Arc::clone(&log),
        ));
        let pipes = match (case.pipe, case.drain) {
            (None, None) => vec![],
            (pipe, drain) => vec![shared_pipe(ScriptedPipe::new(
                "Pipe",
                vec![pipe.unwrap_or_default(), vec![]],
                drain.map(|drain| vec![drain, vec![]]).unwrap_or_default(),
                None,
                Arc::clone(&log),
            ))],
        };
        let sink = shared_sink(ScriptedSink::new(
            "Sink",
            vec![case.sink, vec![]],
            Arc::clone(&log),
        ));
        let pipeline =
            Pipeline::<TestTypes>::new("Errors", vec![PipelineChannel::new(source, pipes)], sink);
        let exec = compile(&pipeline, 2).expect("valid pipeline").pipelinexes()[0].pipe_exec();

        assert_eq!(step_until_error(&exec), "boom", "{}", case.name);
        let ctx = test_context();
        let calls_before = traces(&log).len();
        // Both the failing lane and its sibling are cancelled without touching
        // operators again.
        assert!(exec.step(&ctx, 0).unwrap().is_cancelled(), "{}", case.name);
        assert!(exec.step(&ctx, 1).unwrap().is_cancelled(), "{}", case.name);
        assert_eq!(traces(&log).len(), calls_before, "{}", case.name);
    }
}

#[test]
fn source_can_finish_with_a_final_batch() {
    let log = trace_log();
    let source = shared_source(ScriptedSource::new(
        "Source",
        vec![vec![out(Finished(Some(5)))]],
        Arc::clone(&log),
    ));
    let sink = shared_sink(ScriptedSink::new(
        "Sink",
        vec![vec![out(PipeSinkNeedsMore).with_expected_input(Some(5))]],
        Arc::clone(&log),
    ));
    let pipeline = Pipeline::<TestTypes>::new(
        "DirectFinish",
        vec![PipelineChannel::new(source, vec![])],
        sink,
    );
    let exec = compile(&pipeline, 1).expect("valid pipeline").pipelinexes()[0].pipe_exec();

    assert_eq!(step_until_finished(&exec), ["CONTINUE", "FINISHED"]);
    assert_eq!(
        traces(&log),
        vec![
            trace("Source", "Source", None, "FINISHED"),
            trace("Sink", "Sink", Some(Some(5)), "PIPE_SINK_NEEDS_MORE"),
        ]
    );
}

#[test]
fn multi_pipe_chain_reenters_the_innermost_pending_pipe_first() {
    let log = trace_log();
    let source = shared_source(ScriptedSource::new(
        "Source",
        vec![vec![out(SourcePipeHasMore(1)), out(Finished(None))]],
        Arc::clone(&log),
    ));
    let pipe1 = shared_pipe(ScriptedPipe::new(
        "Pipe1",
        vec![vec![
            out(SourcePipeHasMore(10)).with_expected_input(Some(1)),
            out(PipeEven(11)).with_expected_null_input(),
        ]],
        vec![],
        None,
        Arc::clone(&log),
    ));
    let pipe2 = shared_pipe(ScriptedPipe::new(
        "Pipe2",
        vec![vec![
            out(SourcePipeHasMore(20)).with_expected_input(Some(10)),
            out(PipeSinkNeedsMore).with_expected_null_input(),
            out(PipeEven(21)).with_expected_input(Some(11)),
        ]],
        vec![],
        None,
        Arc::clone(&log),
    ));
    let sink = shared_sink(ScriptedSink::new(
        "Sink",
        vec![vec![
            out(PipeSinkNeedsMore).with_expected_input(Some(20)),
            out(PipeSinkNeedsMore).with_expected_input(Some(21)),
        ]],
        Arc::clone(&log),
    ));
    let pipeline = Pipeline::<TestTypes>::new(
        "MultiPipe",
        vec![PipelineChannel::new(source, vec![pipe1, pipe2])],
        sink,
    );
    let exec = compile(&pipeline, 1).expect("valid pipeline").pipelinexes()[0].pipe_exec();

    step_until_finished(&exec);
    assert_eq!(
        traces(&log),
        vec![
            trace("Source", "Source", None, "SOURCE_PIPE_HAS_MORE"),
            trace("Pipe1", "Pipe", Some(Some(1)), "SOURCE_PIPE_HAS_MORE"),
            trace("Pipe2", "Pipe", Some(Some(10)), "SOURCE_PIPE_HAS_MORE"),
            trace("Sink", "Sink", Some(Some(20)), "PIPE_SINK_NEEDS_MORE"),
            // Pipe2 still has pending output: it is re-entered before Pipe1.
            trace("Pipe2", "Pipe", Some(None), "PIPE_SINK_NEEDS_MORE"),
            trace("Pipe1", "Pipe", Some(None), "PIPE_EVEN"),
            trace("Pipe2", "Pipe", Some(Some(11)), "PIPE_EVEN"),
            trace("Sink", "Sink", Some(Some(21)), "PIPE_SINK_NEEDS_MORE"),
            trace("Source", "Source", None, "FINISHED"),
        ]
    );
}

#[test]
fn multiple_drains_run_in_order_and_flow_through_downstream_pipes() {
    let log = trace_log();
    let source = shared_source(ScriptedSource::new(
        "Source",
        vec![vec![out(Finished(None))]],
        Arc::clone(&log),
    ));
    let pipe1 = shared_pipe(ScriptedPipe::new(
        "Pipe1",
        vec![vec![]],
        vec![vec![out(Finished(Some(1)))]],
        None,
        Arc::clone(&log),
    ));
    let pipe2 = shared_pipe(ScriptedPipe::new(
        "Pipe2",
        vec![vec![out(PipeEven(2)).with_expected_input(Some(1))]],
        vec![vec![out(SourcePipeHasMore(3)), out(Finished(None))]],
        None,
        Arc::clone(&log),
    ));
    let sink = shared_sink(ScriptedSink::new(
        "Sink",
        vec![vec![
            out(PipeSinkNeedsMore).with_expected_input(Some(2)),
            out(PipeSinkNeedsMore).with_expected_input(Some(3)),
        ]],
        Arc::clone(&log),
    ));
    let pipeline = Pipeline::<TestTypes>::new(
        "MultiDrain",
        vec![PipelineChannel::new(source, vec![pipe1, pipe2])],
        sink,
    );
    let exec = compile(&pipeline, 1).expect("valid pipeline").pipelinexes()[0].pipe_exec();

    step_until_finished(&exec);
    assert_eq!(
        traces(&log),
        vec![
            trace("Source", "Source", None, "FINISHED"),
            trace("Pipe1", "Drain", None, "FINISHED"),
            trace("Pipe2", "Pipe", Some(Some(1)), "PIPE_EVEN"),
            trace("Sink", "Sink", Some(Some(2)), "PIPE_SINK_NEEDS_MORE"),
            trace("Pipe2", "Drain", None, "SOURCE_PIPE_HAS_MORE"),
            trace("Sink", "Sink", Some(Some(3)), "PIPE_SINK_NEEDS_MORE"),
            trace("Pipe2", "Drain", None, "FINISHED"),
        ]
    );
}

#[test]
fn drain_yield_handshake_maps_to_task_yield() {
    let log = trace_log();
    let source = shared_source(ScriptedSource::new(
        "Source",
        vec![vec![out(Finished(None))]],
        Arc::clone(&log),
    ));
    let pipe = shared_pipe(ScriptedPipe::new(
        "Pipe",
        vec![vec![]],
        vec![vec![
            out(PipeYield),
            out(PipeYieldBack),
            out(Finished(None)),
        ]],
        None,
        Arc::clone(&log),
    ));
    let sink = shared_sink(ScriptedSink::new("Sink", vec![vec![]], Arc::clone(&log)));
    let pipeline = Pipeline::<TestTypes>::new(
        "DrainYield",
        vec![PipelineChannel::new(source, vec![pipe])],
        sink,
    );
    let exec = compile(&pipeline, 1).expect("valid pipeline").pipelinexes()[0].pipe_exec();

    assert_eq!(
        step_until_finished(&exec),
        ["YIELD", "CONTINUE", "FINISHED"]
    );
}

#[test]
fn blocked_channel_does_not_stall_a_ready_sibling_channel() {
    let log = trace_log();
    let blocked = shared_source(ScriptedSource::new(
        "Blocked",
        vec![vec![Step::blocked(), out(Finished(None))]],
        Arc::clone(&log),
    ));
    let ready = shared_source(ScriptedSource::new(
        "Ready",
        vec![vec![out(SourcePipeHasMore(1)), out(Finished(None))]],
        Arc::clone(&log),
    ));
    let sink = shared_sink(ScriptedSink::new(
        "Sink",
        vec![vec![out(PipeSinkNeedsMore).with_expected_input(Some(1))]],
        Arc::clone(&log),
    ));
    let pipeline = Pipeline::<TestTypes>::new(
        "TwoSources",
        vec![
            PipelineChannel::new(blocked, vec![]),
            PipelineChannel::new(ready, vec![]),
        ],
        sink,
    );
    let exec = compile(&pipeline, 1).expect("valid pipeline").pipelinexes()[0].pipe_exec();
    let ctx = test_context();

    // The ready channel runs to completion while the first channel's resumer is
    // pending; only then does the task report Blocked.
    let mut statuses = Vec::new();
    let blocked_status = loop {
        let status = exec.step(&ctx, 0).unwrap();
        if status.is_blocked() {
            break status;
        }
        statuses.push(status.label());
        assert!(statuses.len() < 4, "never blocked: {statuses:?}");
    };
    assert!(
        statuses.iter().all(|label| *label == "CONTINUE"),
        "{statuses:?}"
    );
    for resumer in awaiter_resumers(blocked_status.awaiter().unwrap()) {
        resumer.resume();
    }
    assert!(exec.step(&ctx, 0).unwrap().is_finished());
    assert_eq!(
        traces(&log),
        vec![
            trace("Blocked", "Source", None, "BLOCKED"),
            trace("Ready", "Source", None, "SOURCE_PIPE_HAS_MORE"),
            trace("Sink", "Sink", Some(Some(1)), "PIPE_SINK_NEEDS_MORE"),
            trace("Ready", "Source", None, "FINISHED"),
            trace("Blocked", "Source", None, "FINISHED"),
        ]
    );
}

#[test]
fn implicit_source_runs_downstream_pipes_in_a_second_stage() {
    let log = trace_log();
    let implicit = shared_source(ScriptedSource::new(
        "Implicit",
        vec![vec![out(SourcePipeHasMore(100)), out(Finished(None))]],
        Arc::clone(&log),
    ));
    let source = shared_source(ScriptedSource::new(
        "Source",
        vec![vec![out(SourcePipeHasMore(1)), out(Finished(None))]],
        Arc::clone(&log),
    ));
    let splitter = shared_pipe(ScriptedPipe::new(
        "Splitter",
        vec![vec![out(PipeSinkNeedsMore).with_expected_input(Some(1))]],
        vec![],
        Some(implicit),
        Arc::clone(&log),
    ));
    let downstream = shared_pipe(ScriptedPipe::new(
        "Downstream",
        vec![vec![out(PipeEven(101)).with_expected_input(Some(100))]],
        vec![],
        None,
        Arc::clone(&log),
    ));
    let sink = shared_sink(ScriptedSink::new(
        "Sink",
        vec![vec![out(PipeSinkNeedsMore).with_expected_input(Some(101))]],
        Arc::clone(&log),
    ));
    let pipeline = Pipeline::<TestTypes>::new(
        "Implicit",
        vec![PipelineChannel::new(source, vec![splitter, downstream])],
        sink,
    );
    let exec = compile(&pipeline, 1).expect("valid pipeline");
    assert_eq!(exec.pipelinexes().len(), 2);

    // Stage 0 runs the original channel up to (and including) the splitter only
    // because the splitter never emits; stage 1 runs the implicit source.
    for stage in exec.pipelinexes() {
        step_until_finished(&stage.pipe_exec());
    }
    assert_eq!(
        traces(&log),
        vec![
            trace("Source", "Source", None, "SOURCE_PIPE_HAS_MORE"),
            trace("Splitter", "Pipe", Some(Some(1)), "PIPE_SINK_NEEDS_MORE"),
            trace("Source", "Source", None, "FINISHED"),
            trace("Implicit", "Source", None, "SOURCE_PIPE_HAS_MORE"),
            trace("Downstream", "Pipe", Some(Some(100)), "PIPE_EVEN"),
            trace("Sink", "Sink", Some(Some(101)), "PIPE_SINK_NEEDS_MORE"),
            trace("Implicit", "Source", None, "FINISHED"),
        ]
    );
}
