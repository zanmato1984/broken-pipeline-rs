// Without the `send` feature resumers and contexts are not `Send`, so neither is what
// holds them, yet the API keeps it in an `Arc`.
#![cfg_attr(not(feature = "send"), allow(clippy::arc_with_non_send_sync))]

mod support;

use std::sync::Arc;
use std::sync::Mutex;

use broken_pipeline::{
    compile, OpOutput, PipeOperator, Pipeline, PipelineChannel, SharedResumer, SinkOperator,
    TaskContext, ThreadId,
};

use support::{
    awaiter_resumers, shared_pipe, shared_sink, shared_source, test_context, trace, trace_log,
    traces, ScriptOutput, ScriptedPipe, ScriptedSink, ScriptedSource, Step, TestResumer, TestTypes,
};

#[test]
fn empty_source_finishes_without_calling_sink() {
    let trace_log = trace_log();
    let source = shared_source(ScriptedSource::new(
        "Source",
        vec![vec![Step::output(ScriptOutput::Finished(None))]],
        Arc::clone(&trace_log),
    ));
    let sink = shared_sink(ScriptedSink::new(
        "Sink",
        vec![vec![]],
        Arc::clone(&trace_log),
    ));
    let pipeline = Pipeline::<TestTypes>::new(
        "EmptySource",
        vec![PipelineChannel::new(source, vec![])],
        sink,
    );

    let exec = compile(&pipeline, 1).expect("valid pipeline");
    let runtime = exec.pipelinexes()[0].pipe_exec();
    let status = runtime.step(&test_context(), 0).unwrap();

    assert!(status.is_finished());
    assert_eq!(
        traces(&trace_log),
        vec![trace("Source", "Source", None, "FINISHED")]
    );
}

#[test]
fn one_pass_with_pipe_matches_source_pipe_sink_flow() {
    let trace_log = trace_log();
    let source = shared_source(ScriptedSource::new(
        "Source",
        vec![vec![
            Step::output(ScriptOutput::SourcePipeHasMore(10)),
            Step::output(ScriptOutput::Finished(None)),
        ]],
        Arc::clone(&trace_log),
    ));
    let pipe = shared_pipe(ScriptedPipe::new(
        "Pipe",
        vec![vec![
            Step::output(ScriptOutput::PipeEven(20)).with_expected_input(Some(10))
        ]],
        vec![],
        None,
        Arc::clone(&trace_log),
    ));
    let sink = shared_sink(ScriptedSink::new(
        "Sink",
        vec![vec![
            Step::output(ScriptOutput::PipeSinkNeedsMore).with_expected_input(Some(20))
        ]],
        Arc::clone(&trace_log),
    ));
    let pipeline = Pipeline::<TestTypes>::new(
        "OnePass",
        vec![PipelineChannel::new(source, vec![pipe])],
        sink,
    );
    let runtime = compile(&pipeline, 1).expect("valid pipeline").pipelinexes()[0].pipe_exec();
    let ctx = test_context();

    assert!(runtime.step(&ctx, 0).unwrap().is_continue());
    assert!(runtime.step(&ctx, 0).unwrap().is_finished());
    assert_eq!(
        traces(&trace_log),
        vec![
            trace("Source", "Source", None, "SOURCE_PIPE_HAS_MORE"),
            trace("Pipe", "Pipe", Some(Some(10)), "PIPE_EVEN"),
            trace("Sink", "Sink", Some(Some(20)), "PIPE_SINK_NEEDS_MORE"),
            trace("Source", "Source", None, "FINISHED"),
        ]
    );
}

#[test]
fn pipe_needs_more_reenters_source_not_pipe() {
    let trace_log = trace_log();
    let source = shared_source(ScriptedSource::new(
        "Source",
        vec![vec![
            Step::output(ScriptOutput::SourcePipeHasMore(1)),
            Step::output(ScriptOutput::SourcePipeHasMore(2)),
            Step::output(ScriptOutput::Finished(None)),
        ]],
        Arc::clone(&trace_log),
    ));
    let pipe = shared_pipe(ScriptedPipe::new(
        "Pipe",
        vec![vec![
            Step::output(ScriptOutput::PipeSinkNeedsMore).with_expected_input(Some(1)),
            Step::output(ScriptOutput::PipeSinkNeedsMore).with_expected_input(Some(2)),
        ]],
        vec![],
        None,
        Arc::clone(&trace_log),
    ));
    let sink = shared_sink(ScriptedSink::new(
        "Sink",
        vec![vec![]],
        Arc::clone(&trace_log),
    ));
    let pipeline = Pipeline::<TestTypes>::new(
        "PipeNeedsMore",
        vec![PipelineChannel::new(source, vec![pipe])],
        sink,
    );
    let runtime = compile(&pipeline, 1).expect("valid pipeline").pipelinexes()[0].pipe_exec();
    let ctx = test_context();

    assert!(runtime.step(&ctx, 0).unwrap().is_continue());
    assert!(runtime.step(&ctx, 0).unwrap().is_continue());
    assert!(runtime.step(&ctx, 0).unwrap().is_finished());
    assert_eq!(
        traces(&trace_log),
        vec![
            trace("Source", "Source", None, "SOURCE_PIPE_HAS_MORE"),
            trace("Pipe", "Pipe", Some(Some(1)), "PIPE_SINK_NEEDS_MORE"),
            trace("Source", "Source", None, "SOURCE_PIPE_HAS_MORE"),
            trace("Pipe", "Pipe", Some(Some(2)), "PIPE_SINK_NEEDS_MORE"),
            trace("Source", "Source", None, "FINISHED"),
        ]
    );
}

#[test]
fn pipe_has_more_reenters_pipe_before_source() {
    let trace_log = trace_log();
    let source = shared_source(ScriptedSource::new(
        "Source",
        vec![vec![
            Step::output(ScriptOutput::SourcePipeHasMore(10)),
            Step::output(ScriptOutput::Finished(None)),
        ]],
        Arc::clone(&trace_log),
    ));
    let pipe = shared_pipe(ScriptedPipe::new(
        "Pipe",
        vec![vec![
            Step::output(ScriptOutput::SourcePipeHasMore(20)).with_expected_input(Some(10)),
            Step::output(ScriptOutput::PipeSinkNeedsMore).with_expected_null_input(),
        ]],
        vec![],
        None,
        Arc::clone(&trace_log),
    ));
    let sink = shared_sink(ScriptedSink::new(
        "Sink",
        vec![vec![
            Step::output(ScriptOutput::PipeSinkNeedsMore).with_expected_input(Some(20))
        ]],
        Arc::clone(&trace_log),
    ));
    let pipeline = Pipeline::<TestTypes>::new(
        "PipeHasMore",
        vec![PipelineChannel::new(source, vec![pipe])],
        sink,
    );
    let runtime = compile(&pipeline, 1).expect("valid pipeline").pipelinexes()[0].pipe_exec();
    let ctx = test_context();

    assert!(runtime.step(&ctx, 0).unwrap().is_continue());
    assert!(runtime.step(&ctx, 0).unwrap().is_continue());
    assert!(runtime.step(&ctx, 0).unwrap().is_finished());
    assert_eq!(
        traces(&trace_log),
        vec![
            trace("Source", "Source", None, "SOURCE_PIPE_HAS_MORE"),
            trace("Pipe", "Pipe", Some(Some(10)), "SOURCE_PIPE_HAS_MORE"),
            trace("Sink", "Sink", Some(Some(20)), "PIPE_SINK_NEEDS_MORE"),
            trace("Pipe", "Pipe", Some(None), "PIPE_SINK_NEEDS_MORE"),
            trace("Source", "Source", None, "FINISHED"),
        ]
    );
}

#[test]
fn pipe_yield_handshake_maps_to_task_yield_then_continue() {
    let trace_log = trace_log();
    let source = shared_source(ScriptedSource::new(
        "Source",
        vec![vec![
            Step::output(ScriptOutput::SourcePipeHasMore(1)),
            Step::output(ScriptOutput::Finished(None)),
        ]],
        Arc::clone(&trace_log),
    ));
    let pipe = shared_pipe(ScriptedPipe::new(
        "Pipe",
        vec![vec![
            Step::output(ScriptOutput::PipeYield).with_expected_input(Some(1)),
            Step::output(ScriptOutput::PipeYieldBack).with_expected_null_input(),
            Step::output(ScriptOutput::PipeSinkNeedsMore).with_expected_null_input(),
        ]],
        vec![],
        None,
        Arc::clone(&trace_log),
    ));
    let sink = shared_sink(ScriptedSink::new(
        "Sink",
        vec![vec![]],
        Arc::clone(&trace_log),
    ));
    let pipeline = Pipeline::<TestTypes>::new(
        "PipeYield",
        vec![PipelineChannel::new(source, vec![pipe])],
        sink,
    );
    let runtime = compile(&pipeline, 1).expect("valid pipeline").pipelinexes()[0].pipe_exec();
    let ctx = test_context();

    assert!(runtime.step(&ctx, 0).unwrap().is_yield());
    assert!(runtime.step(&ctx, 0).unwrap().is_continue());
    assert!(runtime.step(&ctx, 0).unwrap().is_continue());
    assert!(runtime.step(&ctx, 0).unwrap().is_finished());
    assert_eq!(
        traces(&trace_log),
        vec![
            trace("Source", "Source", None, "SOURCE_PIPE_HAS_MORE"),
            trace("Pipe", "Pipe", Some(Some(1)), "PIPE_YIELD"),
            trace("Pipe", "Pipe", Some(None), "PIPE_YIELD_BACK"),
            trace("Pipe", "Pipe", Some(None), "PIPE_SINK_NEEDS_MORE"),
            trace("Source", "Source", None, "FINISHED"),
        ]
    );
}

#[test]
fn yielded_channel_resumes_before_an_earlier_ready_channel() {
    let trace_log = trace_log();
    let earlier = shared_source(ScriptedSource::new(
        "Earlier",
        vec![vec![
            Step::blocked(),
            Step::output(ScriptOutput::SourcePipeHasMore(2)),
            Step::output(ScriptOutput::Finished(None)),
        ]],
        Arc::clone(&trace_log),
    ));
    let later = shared_source(ScriptedSource::new(
        "Later",
        vec![vec![
            Step::output(ScriptOutput::SourcePipeHasMore(1)),
            Step::output(ScriptOutput::Finished(None)),
        ]],
        Arc::clone(&trace_log),
    ));
    let pipe = shared_pipe(ScriptedPipe::new(
        "Pipe",
        vec![vec![
            Step::output(ScriptOutput::PipeYield).with_expected_input(Some(1)),
            Step::output(ScriptOutput::PipeYieldBack).with_expected_null_input(),
            Step::output(ScriptOutput::PipeEven(1)).with_expected_null_input(),
        ]],
        vec![],
        None,
        Arc::clone(&trace_log),
    ));
    let sink = shared_sink(ScriptedSink::new(
        "Sink",
        vec![vec![
            Step::output(ScriptOutput::PipeSinkNeedsMore).with_expected_input(Some(2)),
            Step::output(ScriptOutput::PipeSinkNeedsMore).with_expected_input(Some(1)),
        ]],
        Arc::clone(&trace_log),
    ));
    let pipeline = Pipeline::<TestTypes>::new(
        "YieldAcrossChannels",
        vec![
            PipelineChannel::new(earlier, vec![]),
            PipelineChannel::new(later, vec![pipe]),
        ],
        sink,
    );
    let runtime = compile(&pipeline, 1).expect("valid pipeline").pipelinexes()[0].pipe_exec();
    let resumer: SharedResumer = Arc::new(TestResumer::default());
    let ctx = TaskContext::new(
        0,
        Arc::new({
            let resumer = resumer.clone();
            move || Ok(resumer.clone())
        }),
        Arc::new(|_| panic!("another channel is runnable")),
    );

    assert!(runtime.step(&ctx, 0).unwrap().is_yield());
    resumer.resume();
    assert!(runtime.step(&ctx, 0).unwrap().is_continue());
    assert_eq!(
        traces(&trace_log),
        vec![
            trace("Earlier", "Source", None, "BLOCKED"),
            trace("Later", "Source", None, "SOURCE_PIPE_HAS_MORE"),
            trace("Pipe", "Pipe", Some(Some(1)), "PIPE_YIELD"),
            trace("Pipe", "Pipe", Some(None), "PIPE_YIELD_BACK"),
        ]
    );
    assert!(runtime.step(&ctx, 0).unwrap().is_continue());
    assert!(runtime.step(&ctx, 0).unwrap().is_continue());
    assert!(runtime.step(&ctx, 0).unwrap().is_finished());
}

#[test]
fn pipe_blocked_reenters_with_null_input_after_resume() {
    let trace_log = trace_log();
    let source = shared_source(ScriptedSource::new(
        "Source",
        vec![vec![
            Step::output(ScriptOutput::SourcePipeHasMore(1)),
            Step::output(ScriptOutput::Finished(None)),
        ]],
        Arc::clone(&trace_log),
    ));
    let pipe = shared_pipe(ScriptedPipe::new(
        "Pipe",
        vec![vec![
            Step::blocked().with_expected_input(Some(1)),
            Step::output(ScriptOutput::PipeSinkNeedsMore).with_expected_null_input(),
        ]],
        vec![],
        None,
        Arc::clone(&trace_log),
    ));
    let sink = shared_sink(ScriptedSink::new(
        "Sink",
        vec![vec![]],
        Arc::clone(&trace_log),
    ));
    let pipeline = Pipeline::<TestTypes>::new(
        "PipeBlocked",
        vec![PipelineChannel::new(source, vec![pipe])],
        sink,
    );
    let runtime = compile(&pipeline, 1).expect("valid pipeline").pipelinexes()[0].pipe_exec();
    let ctx = test_context();

    let blocked = runtime.step(&ctx, 0).unwrap();
    let resumers = awaiter_resumers(blocked.awaiter().expect("missing blocked awaiter"));
    assert!(blocked.is_blocked());
    assert_eq!(resumers.len(), 1);
    resumers[0].resume();

    assert!(runtime.step(&ctx, 0).unwrap().is_continue());
    assert!(runtime.step(&ctx, 0).unwrap().is_finished());
    assert_eq!(
        traces(&trace_log),
        vec![
            trace("Source", "Source", None, "SOURCE_PIPE_HAS_MORE"),
            trace("Pipe", "Pipe", Some(Some(1)), "BLOCKED"),
            trace("Pipe", "Pipe", Some(None), "PIPE_SINK_NEEDS_MORE"),
            trace("Source", "Source", None, "FINISHED"),
        ]
    );
}

#[test]
fn sink_backpressure_reenters_with_null_input_after_resume() {
    let trace_log = trace_log();
    let source = shared_source(ScriptedSource::new(
        "Source",
        vec![vec![
            Step::output(ScriptOutput::SourcePipeHasMore(1)),
            Step::output(ScriptOutput::Finished(None)),
        ]],
        Arc::clone(&trace_log),
    ));
    let sink = shared_sink(ScriptedSink::new(
        "Sink",
        vec![vec![
            Step::blocked().with_expected_input(Some(1)),
            Step::output(ScriptOutput::PipeSinkNeedsMore).with_expected_null_input(),
        ]],
        Arc::clone(&trace_log),
    ));
    let pipeline = Pipeline::<TestTypes>::new(
        "SinkBlocked",
        vec![PipelineChannel::new(source, vec![])],
        sink,
    );
    let runtime = compile(&pipeline, 1).expect("valid pipeline").pipelinexes()[0].pipe_exec();
    let ctx = test_context();

    let blocked = runtime.step(&ctx, 0).unwrap();
    let resumers = awaiter_resumers(blocked.awaiter().expect("missing blocked awaiter"));
    assert!(blocked.is_blocked());
    assert_eq!(resumers.len(), 1);
    resumers[0].resume();

    assert!(runtime.step(&ctx, 0).unwrap().is_continue());
    assert!(runtime.step(&ctx, 0).unwrap().is_finished());
    assert_eq!(
        traces(&trace_log),
        vec![
            trace("Source", "Source", None, "SOURCE_PIPE_HAS_MORE"),
            trace("Sink", "Sink", Some(Some(1)), "BLOCKED"),
            trace("Sink", "Sink", Some(None), "PIPE_SINK_NEEDS_MORE"),
            trace("Source", "Source", None, "FINISHED"),
        ]
    );
}

#[test]
fn drain_can_emit_tail_output_after_source_finishes() {
    let trace_log = trace_log();
    let source = shared_source(ScriptedSource::new(
        "Source",
        vec![vec![Step::output(ScriptOutput::Finished(None))]],
        Arc::clone(&trace_log),
    ));
    let pipe = shared_pipe(ScriptedPipe::new(
        "Pipe",
        vec![vec![]],
        vec![vec![
            Step::output(ScriptOutput::SourcePipeHasMore(7)),
            Step::output(ScriptOutput::Finished(None)),
        ]],
        None,
        Arc::clone(&trace_log),
    ));
    let sink = shared_sink(ScriptedSink::new(
        "Sink",
        vec![vec![
            Step::output(ScriptOutput::PipeSinkNeedsMore).with_expected_input(Some(7))
        ]],
        Arc::clone(&trace_log),
    ));
    let pipeline = Pipeline::<TestTypes>::new(
        "Drain",
        vec![PipelineChannel::new(source, vec![pipe])],
        sink,
    );
    let runtime = compile(&pipeline, 1).expect("valid pipeline").pipelinexes()[0].pipe_exec();
    let ctx = test_context();

    assert!(runtime.step(&ctx, 0).unwrap().is_continue());
    assert!(runtime.step(&ctx, 0).unwrap().is_finished());
    assert_eq!(
        traces(&trace_log),
        vec![
            trace("Source", "Source", None, "FINISHED"),
            trace("Pipe", "Drain", None, "SOURCE_PIPE_HAS_MORE"),
            trace("Sink", "Sink", Some(Some(7)), "PIPE_SINK_NEEDS_MORE"),
            trace("Pipe", "Drain", None, "FINISHED"),
        ]
    );
}

#[test]
fn all_blocked_channels_aggregate_resumers_into_task_blocked() {
    let trace_log = trace_log();
    let source1 = shared_source(ScriptedSource::new(
        "Source1",
        vec![vec![Step::blocked()]],
        Arc::clone(&trace_log),
    ));
    let source2 = shared_source(ScriptedSource::new(
        "Source2",
        vec![vec![Step::blocked()]],
        Arc::clone(&trace_log),
    ));
    let sink = shared_sink(ScriptedSink::new(
        "Sink",
        vec![vec![]],
        Arc::clone(&trace_log),
    ));
    let pipeline = Pipeline::<TestTypes>::new(
        "AllBlocked",
        vec![
            PipelineChannel::new(source1, vec![]),
            PipelineChannel::new(source2, vec![]),
        ],
        sink,
    );
    let runtime = compile(&pipeline, 1).expect("valid pipeline").pipelinexes()[0].pipe_exec();
    let blocked = runtime.step(&test_context(), 0).unwrap();

    assert!(blocked.is_blocked());
    assert_eq!(
        awaiter_resumers(blocked.awaiter().expect("missing blocked awaiter")).len(),
        2
    );
    assert_eq!(
        traces(&trace_log),
        vec![
            trace("Source1", "Source", None, "BLOCKED"),
            trace("Source2", "Source", None, "BLOCKED"),
        ]
    );
}

#[test]
fn error_cancels_subsequent_calls() {
    let trace_log = trace_log();
    let source = shared_source(ScriptedSource::new(
        "Source",
        vec![vec![Step::error("boom")]],
        Arc::clone(&trace_log),
    ));
    let sink = shared_sink(ScriptedSink::new(
        "Sink",
        vec![vec![]],
        Arc::clone(&trace_log),
    ));
    let pipeline =
        Pipeline::<TestTypes>::new("Error", vec![PipelineChannel::new(source, vec![])], sink);
    let runtime = compile(&pipeline, 1).expect("valid pipeline").pipelinexes()[0].pipe_exec();
    let ctx = test_context();

    let err = runtime.step(&ctx, 0).unwrap_err();
    assert_eq!(err, "boom");
    assert!(runtime.step(&ctx, 0).unwrap().is_cancelled());
    assert_eq!(
        traces(&trace_log),
        vec![trace("Source", "Source", None, "ERROR(boom)")]
    );
}

#[derive(Clone)]
struct InputIdRecordingPipe {
    name: &'static str,
    log: Arc<Mutex<Vec<String>>>,
}

impl PipeOperator<TestTypes> for InputIdRecordingPipe {
    fn name(&self) -> &str {
        self.name
    }

    fn pipe(
        &self,
        ctx: &TaskContext<TestTypes>,
        _thread_id: ThreadId,
        input: Option<i32>,
    ) -> Result<OpOutput<i32>, String> {
        self.log
            .lock()
            .expect("input-id log mutex poisoned")
            .push(format!(
                "{}::Pipe input_id={:?} input={input:?}",
                self.name,
                ctx.input_id()
            ));
        Ok(OpOutput::PipeEven(
            input.expect("recording pipe should receive a batch") * 10,
        ))
    }

    fn has_drain(&self) -> bool {
        true
    }

    fn drain(
        &self,
        ctx: &TaskContext<TestTypes>,
        _thread_id: ThreadId,
    ) -> Result<OpOutput<i32>, String> {
        self.log
            .lock()
            .expect("input-id log mutex poisoned")
            .push(format!(
                "{}::Drain input_id={:?}",
                self.name,
                ctx.input_id()
            ));
        Ok(OpOutput::Finished(None))
    }
}

#[derive(Clone)]
struct InputIdRecordingSink {
    log: Arc<Mutex<Vec<String>>>,
}

impl SinkOperator<TestTypes> for InputIdRecordingSink {
    fn name(&self) -> &str {
        "InputIdSink"
    }

    fn sink(
        &self,
        ctx: &TaskContext<TestTypes>,
        _thread_id: ThreadId,
        input: Option<i32>,
    ) -> Result<OpOutput<i32>, String> {
        self.log
            .lock()
            .expect("input-id log mutex poisoned")
            .push(format!(
                "Sink::Sink input_id={:?} input={input:?}",
                ctx.input_id()
            ));
        Ok(OpOutput::PipeSinkNeedsMore)
    }
}

#[test]
fn explicit_channel_input_id_reaches_pipe_drain_and_sink() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let source1 = shared_source(ScriptedSource::new(
        "Source1",
        vec![vec![
            Step::output(ScriptOutput::SourcePipeHasMore(1)),
            Step::output(ScriptOutput::Finished(None)),
        ]],
        trace_log(),
    ));
    let source2 = shared_source(ScriptedSource::new(
        "Source2",
        vec![vec![Step::output(ScriptOutput::Finished(None))]],
        trace_log(),
    ));
    let pipe1 = shared_pipe(InputIdRecordingPipe {
        name: "Pipe7",
        log: Arc::clone(&log),
    });
    let pipe2 = shared_pipe(InputIdRecordingPipe {
        name: "Pipe9",
        log: Arc::clone(&log),
    });
    let sink = shared_sink(InputIdRecordingSink {
        log: Arc::clone(&log),
    });
    let pipeline = Pipeline::<TestTypes>::new(
        "InputIds",
        vec![
            PipelineChannel::with_input_id(7, source1, vec![pipe1]),
            PipelineChannel::with_input_id(9, source2, vec![pipe2]),
        ],
        sink,
    );
    let runtime = compile(&pipeline, 1).expect("valid pipeline").pipelinexes()[0].pipe_exec();
    let ctx = test_context();

    assert!(runtime.step(&ctx, 0).unwrap().is_continue());
    assert!(runtime.step(&ctx, 0).unwrap().is_finished());
    assert_eq!(
        *log.lock().expect("input-id log mutex poisoned"),
        vec![
            "Pipe7::Pipe input_id=Some(7) input=Some(1)".to_string(),
            "Sink::Sink input_id=Some(7) input=Some(10)".to_string(),
            "Pipe7::Drain input_id=Some(7)".to_string(),
            "Pipe9::Drain input_id=Some(9)".to_string(),
        ]
    );
}

/// The query context and input id of each call.
type ContextLog = Arc<Mutex<Vec<(usize, Option<usize>)>>>;

/// Records the query context and input id each call sees.
struct ContextRecordingSink {
    log: ContextLog,
}

impl SinkOperator<TestTypes> for ContextRecordingSink {
    fn name(&self) -> &str {
        "ContextRecordingSink"
    }

    fn sink(
        &self,
        ctx: &TaskContext<TestTypes>,
        _thread_id: ThreadId,
        input: Option<i32>,
    ) -> Result<OpOutput<i32>, String> {
        if input.is_some() {
            self.log
                .lock()
                .expect("context log mutex poisoned")
                .push((*ctx.context(), ctx.input_id()));
        }
        Ok(OpOutput::PipeSinkNeedsMore)
    }
}

// PipeExec keeps each lane's context tagged with the input id between steps; a step
// with another context must still show operators that context.
#[test]
fn every_step_passes_its_own_context_to_operators() {
    let source = shared_source(ScriptedSource::new(
        "Source",
        vec![vec![
            Step::output(ScriptOutput::SourcePipeHasMore(1)),
            Step::output(ScriptOutput::SourcePipeHasMore(2)),
            Step::output(ScriptOutput::SourcePipeHasMore(3)),
            Step::output(ScriptOutput::Finished(None)),
        ]],
        trace_log(),
    ));
    let log = Arc::new(Mutex::new(Vec::new()));
    let sink = shared_sink(ContextRecordingSink {
        log: Arc::clone(&log),
    });
    let pipeline = Pipeline::<TestTypes>::new(
        "Contexts",
        vec![PipelineChannel::with_input_id(5, source, vec![])],
        sink,
    );
    let runtime = compile(&pipeline, 1).expect("valid pipeline").pipelinexes()[0].pipe_exec();
    let context = |value: usize| {
        let base = test_context();
        TaskContext::new(
            value,
            Arc::new(move || base.make_resumer()),
            Arc::new(|_| Err("no awaiter".to_string())),
        )
    };
    let first = context(1);

    assert!(runtime.step(&first, 0).unwrap().is_continue());
    assert!(runtime.step(&first.clone(), 0).unwrap().is_continue());
    assert!(runtime.step(&context(2), 0).unwrap().is_continue());
    assert!(runtime.step(&context(3), 0).unwrap().is_finished());
    assert_eq!(
        *log.lock().expect("context log mutex poisoned"),
        vec![(1, Some(5)), (1, Some(5)), (2, Some(5))]
    );
}
