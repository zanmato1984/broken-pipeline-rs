mod support;

use std::sync::Arc;

use broken_pipeline::{compile, CompileError, Pipeline, PipelineChannel};

use support::{
    shared_pipe, shared_sink, shared_source, trace_log, ScriptedPipe, ScriptedSink, ScriptedSource,
    TestTypes,
};

#[test]
fn compile_empty_pipeline_keeps_layout_non_invasive() {
    let traces = trace_log();
    let sink = shared_sink(ScriptedSink::new("Sink", vec![vec![]], traces));
    let pipeline = Pipeline::<TestTypes>::new("EmptyPipeline", vec![], sink);
    let exec = compile(&pipeline, 1).expect("valid pipeline");

    assert_eq!(exec.name(), "EmptyPipeline");
    assert_eq!(exec.dop(), 1);
    assert!(exec.pipelinexes().is_empty());
}

#[test]
fn compile_single_channel_pipeline_preserves_original_channel() {
    let traces = trace_log();
    let source = shared_source(ScriptedSource::new(
        "Source",
        vec![vec![]],
        Arc::clone(&traces),
    ));
    let pipe = shared_pipe(ScriptedPipe::new(
        "Pipe",
        vec![vec![]],
        vec![],
        None,
        Arc::clone(&traces),
    ));
    let sink = shared_sink(ScriptedSink::new("Sink", vec![vec![]], traces));
    let pipeline = Pipeline::<TestTypes>::new(
        "SingleChannelPipeline",
        vec![PipelineChannel::new(
            Arc::clone(&source),
            vec![Arc::clone(&pipe)],
        )],
        Arc::clone(&sink),
    );

    let exec = compile(&pipeline, 2).expect("valid pipeline");
    let stage = &exec.pipelinexes()[0];

    assert_eq!(exec.pipelinexes().len(), 1);
    assert_eq!(stage.dop(), 2);
    assert_eq!(stage.channels().len(), 1);
    assert_eq!(stage.num_implicit_sources(), 0);
    assert!(Arc::ptr_eq(stage.channels()[0].source(), &source));
    assert!(Arc::ptr_eq(&stage.channels()[0].pipes()[0], &pipe));
    assert!(Arc::ptr_eq(pipeline.sink(), &sink));
}

#[test]
fn compile_triple_stage_pipeline_matches_cpp_stage_splitting() {
    let traces = trace_log();
    let source1 = shared_source(ScriptedSource::new(
        "Source1",
        vec![vec![]],
        Arc::clone(&traces),
    ));
    let source2 = shared_source(ScriptedSource::new(
        "Source2",
        vec![vec![]],
        Arc::clone(&traces),
    ));
    let implicit1 = shared_source(ScriptedSource::new(
        "ImplicitSource1",
        vec![vec![]],
        Arc::clone(&traces),
    ));
    let implicit2 = shared_source(ScriptedSource::new(
        "ImplicitSource2",
        vec![vec![]],
        Arc::clone(&traces),
    ));
    let implicit3 = shared_source(ScriptedSource::new(
        "ImplicitSource3",
        vec![vec![]],
        Arc::clone(&traces),
    ));

    let pipe1 = shared_pipe(ScriptedPipe::new(
        "Pipe1",
        vec![vec![]],
        vec![],
        Some(Arc::clone(&implicit1)),
        Arc::clone(&traces),
    ));
    let pipe2 = shared_pipe(ScriptedPipe::new(
        "Pipe2",
        vec![vec![]],
        vec![],
        Some(Arc::clone(&implicit2)),
        Arc::clone(&traces),
    ));
    let pipe3 = shared_pipe(ScriptedPipe::new(
        "Pipe3",
        vec![vec![]],
        vec![],
        Some(Arc::clone(&implicit3)),
        Arc::clone(&traces),
    ));
    let sink = shared_sink(ScriptedSink::new("Sink", vec![vec![]], traces));

    let pipeline = Pipeline::<TestTypes>::new(
        "TriplePhysicalPipeline",
        vec![
            PipelineChannel::new(
                Arc::clone(&source1),
                vec![Arc::clone(&pipe1), Arc::clone(&pipe3)],
            ),
            PipelineChannel::new(
                Arc::clone(&source2),
                vec![Arc::clone(&pipe2), Arc::clone(&pipe3)],
            ),
        ],
        sink,
    );

    let exec = compile(&pipeline, 1).expect("valid pipeline");

    assert_eq!(exec.pipelinexes().len(), 3);

    let stage0 = &exec.pipelinexes()[0];
    assert_eq!(stage0.channels().len(), 2);
    assert_eq!(stage0.num_implicit_sources(), 0);
    assert!(Arc::ptr_eq(stage0.channels()[0].source(), &source1));
    assert!(Arc::ptr_eq(stage0.channels()[1].source(), &source2));

    let stage1 = &exec.pipelinexes()[1];
    assert_eq!(stage1.channels().len(), 2);
    assert_eq!(stage1.num_implicit_sources(), 2);
    assert!(Arc::ptr_eq(stage1.channels()[0].source(), &implicit1));
    assert!(Arc::ptr_eq(stage1.channels()[1].source(), &implicit2));
    assert_eq!(stage1.channels()[0].pipes().len(), 1);
    assert_eq!(stage1.channels()[1].pipes().len(), 1);
    assert!(Arc::ptr_eq(&stage1.channels()[0].pipes()[0], &pipe3));
    assert!(Arc::ptr_eq(&stage1.channels()[1].pipes()[0], &pipe3));

    let stage2 = &exec.pipelinexes()[2];
    assert_eq!(stage2.channels().len(), 1);
    assert_eq!(stage2.num_implicit_sources(), 1);
    assert!(Arc::ptr_eq(stage2.channels()[0].source(), &implicit3));
    assert!(stage2.channels()[0].pipes().is_empty());
}

#[test]
fn channels_report_their_pipeline_index_in_every_stage() {
    let traces = trace_log();
    let implicit = source("Implicit", &traces);
    let splitting = pipe("Splitting", Some(&implicit), &traces);
    let sink = shared_sink(ScriptedSink::new("Sink", vec![vec![]], Arc::clone(&traces)));
    let pipeline = Pipeline::<TestTypes>::new(
        "DefaultInputIds",
        vec![
            PipelineChannel::new(source("Left", &traces), vec![]),
            PipelineChannel::new(source("Right", &traces), vec![splitting]),
        ],
        sink,
    );

    let exec = compile(&pipeline, 1).expect("valid pipeline");

    assert_eq!(exec.pipelinexes().len(), 2);
    let stage0 = exec.pipelinexes()[0].channels();
    assert_eq!(stage0[0].input_id(), Some(0));
    assert_eq!(stage0[1].input_id(), Some(1));
    // Index 0 in its own stage, but derived from the pipeline's channel 1.
    let stage1 = exec.pipelinexes()[1].channels();
    assert!(Arc::ptr_eq(stage1[0].source(), &implicit));
    assert_eq!(stage1[0].input_id(), Some(1));
}

#[test]
fn compile_implicit_source_stage_preserves_input_id() {
    let traces = trace_log();
    let source = shared_source(ScriptedSource::new(
        "Source",
        vec![vec![]],
        Arc::clone(&traces),
    ));
    let implicit = shared_source(ScriptedSource::new(
        "ImplicitSource",
        vec![vec![]],
        Arc::clone(&traces),
    ));
    let pipe = shared_pipe(ScriptedPipe::new(
        "Pipe",
        vec![vec![]],
        vec![],
        Some(Arc::clone(&implicit)),
        Arc::clone(&traces),
    ));
    let sink = shared_sink(ScriptedSink::new("Sink", vec![vec![]], traces));

    let pipeline = Pipeline::<TestTypes>::new(
        "InputIdAcrossImplicitSource",
        vec![PipelineChannel::with_input_id(
            7,
            Arc::clone(&source),
            vec![Arc::clone(&pipe)],
        )],
        sink,
    );

    let exec = compile(&pipeline, 1).expect("valid pipeline");

    assert_eq!(exec.pipelinexes().len(), 2);
    assert_eq!(exec.pipelinexes()[0].channels()[0].input_id(), Some(7));
    assert_eq!(exec.pipelinexes()[1].channels()[0].input_id(), Some(7));
    assert!(Arc::ptr_eq(
        exec.pipelinexes()[1].channels()[0].source(),
        &implicit
    ));
}

#[test]
fn compile_rejects_a_source_shared_by_two_channels() {
    let traces = trace_log();
    let source = shared_source(ScriptedSource::new(
        "Shared",
        vec![vec![]],
        Arc::clone(&traces),
    ));
    let sink = shared_sink(ScriptedSink::new("Sink", vec![vec![]], traces));
    let pipeline = Pipeline::<TestTypes>::new(
        "SharedSource",
        vec![
            PipelineChannel::new(Arc::clone(&source), vec![]),
            PipelineChannel::new(Arc::clone(&source), vec![]),
        ],
        sink,
    );
    let error = compile(&pipeline, 1).expect_err("a shared source is rejected");
    assert_eq!(
        error,
        CompileError::SharedSource {
            pipeline: "SharedSource".to_string(),
            source: "Shared".to_string(),
        }
    );
    assert!(error
        .to_string()
        .contains("source 'Shared' feeds more than one channel"));
}

#[test]
fn compiled_plans_clone_and_name_their_task_groups_after_the_stage() {
    let traces = trace_log();
    let source = shared_source(ScriptedSource::new(
        "Source",
        vec![vec![]],
        Arc::clone(&traces),
    ));
    let sink = shared_sink(ScriptedSink::new("Sink", vec![vec![]], traces));
    let pipeline =
        Pipeline::<TestTypes>::new("Named", vec![PipelineChannel::new(source, vec![])], sink);
    // `TestTypes` is not `Clone`; cloning the plan must not require it.
    let exec = compile(&pipeline, 2).expect("valid pipeline").clone();
    let stage = exec.pipelinexes()[0].clone();
    let group = stage.pipe_exec().task_group();

    assert_eq!(stage.name(), "pipelinexe0(Named)");
    assert_eq!(stage.pipe_exec().name(), stage.name());
    assert_eq!(group.name(), stage.name());
    assert_eq!(group.task().name(), stage.name());
    assert_eq!(group.num_tasks(), 2);
    let _sink_groups = exec.sink().clone();
}

/// A source and a pipe whose implicit source is `implicit`, for topology tests.
fn source(name: &str, traces: &support::TraceLog) -> broken_pipeline::SharedSourceOp<TestTypes> {
    shared_source(ScriptedSource::new(name, vec![vec![]], Arc::clone(traces)))
}

fn pipe(
    name: &str,
    implicit: Option<&broken_pipeline::SharedSourceOp<TestTypes>>,
    traces: &support::TraceLog,
) -> broken_pipeline::SharedPipeOp<TestTypes> {
    shared_pipe(ScriptedPipe::new(
        name,
        vec![vec![]],
        vec![],
        implicit.map(Arc::clone),
        Arc::clone(traces),
    ))
}

fn stage_sources(exec: &broken_pipeline::PipelineExec<TestTypes>) -> Vec<Vec<String>> {
    exec.pipelinexes()
        .iter()
        .map(|stage| {
            stage
                .channels()
                .iter()
                .map(|channel| channel.source().name().to_string())
                .collect()
        })
        .collect()
}

// A pipe shared by two channels must hand its implicit source to a stage after every
// stage that feeds it, and everything downstream of that implicit source moves too.
#[test]
fn compile_orders_stages_after_every_feeder_of_a_shared_pipe() {
    let traces = trace_log();
    let (sx, sy, sq, sr) = (
        source("SX", &traces),
        source("SY", &traces),
        source("SQ", &traces),
        source("SR", &traces),
    );
    let px = pipe("PX", Some(&sx), &traces);
    let py = pipe("PY", Some(&sy), &traces);
    let q = pipe("Q", Some(&sq), &traces);
    let r = pipe("R", Some(&sr), &traces);
    let sink = shared_sink(ScriptedSink::new("Sink", vec![vec![]], Arc::clone(&traces)));
    let pipeline = Pipeline::<TestTypes>::new(
        "SharedPipe",
        vec![
            // A: SrcA -> PX -> PY
            PipelineChannel::new(
                source("SrcA", &traces),
                vec![Arc::clone(&px), Arc::clone(&py)],
            ),
            // B: SrcB -> Q -> R -> PX -> PY (sharing PX means sharing what follows it)
            PipelineChannel::new(
                source("SrcB", &traces),
                vec![
                    Arc::clone(&q),
                    Arc::clone(&r),
                    Arc::clone(&px),
                    Arc::clone(&py),
                ],
            ),
        ],
        sink,
    );

    let exec = compile(&pipeline, 1).expect("valid pipeline");

    // PX is fed in stages 0 (A, B), 1 (SQ -> R -> PX -> PY) and 2 (SR -> PX -> PY), so
    // SX runs in stage 3; PY is fed in stages 0 to 3, so SY runs in stage 4.
    assert_eq!(
        stage_sources(&exec),
        vec![
            vec!["SrcA".to_string(), "SrcB".to_string()],
            vec!["SQ".to_string()],
            vec!["SR".to_string()],
            vec!["SX".to_string()],
            vec!["SY".to_string()],
        ]
    );
    let pipes_of = |stage: usize| -> Vec<String> {
        exec.pipelinexes()[stage].channels()[0]
            .pipes()
            .iter()
            .map(|pipe| pipe.name().to_string())
            .collect()
    };
    assert_eq!(pipes_of(1), vec!["R", "PX", "PY"]);
    assert_eq!(pipes_of(2), vec!["PX", "PY"]);
    assert_eq!(pipes_of(3), vec!["PY"]);
    assert!(pipes_of(4).is_empty());
    for (stage_id, stage) in exec.pipelinexes().iter().enumerate() {
        assert_eq!(stage.num_implicit_sources(), usize::from(stage_id > 0));
    }
    // Each pipe is drained in the last stage it runs in: PX in stage 2, PY in stage 3.
    let stage = |id: usize| &exec.pipelinexes()[id];
    assert!(!stage(0).drains(0, 0) && !stage(0).drains(0, 1)); // A: PX, PY
    assert!(!stage(1).drains(0, 1) && !stage(1).drains(0, 2)); // SQ: R, PX, PY
    assert!(stage(1).drains(0, 0)); // R runs in stages 0 and 1 only
    assert!(stage(2).drains(0, 0) && !stage(2).drains(0, 1)); // SR: PX, PY
    assert!(stage(3).drains(0, 0)); // SX: PY
}

// A shared pipe S followed by J, which has an implicit source: J's implicit source
// starts only after every channel feeding J has ended, here one that only starts in a
// later stage. Each pipe is drained in the last stage it runs in.
#[test]
fn compile_starts_an_implicit_source_after_a_shared_pipe_once_every_feeding_channel_ends() {
    let traces = trace_log();
    let (sk, sj) = (source("SK", &traces), source("SJ", &traces));
    let k = pipe("K", Some(&sk), &traces);
    let s = pipe("S", None, &traces);
    let j = pipe("J", Some(&sj), &traces);
    let t = pipe("T", None, &traces);
    let sink = shared_sink(ScriptedSink::new("Sink", vec![vec![]], Arc::clone(&traces)));
    let pipeline = Pipeline::<TestTypes>::new(
        "SharedPipe",
        vec![
            // A: SrcA -> S -> J -> T
            PipelineChannel::new(
                source("SrcA", &traces),
                vec![Arc::clone(&s), Arc::clone(&j), Arc::clone(&t)],
            ),
            // B: SrcB -> K -> S -> J -> T
            PipelineChannel::new(source("SrcB", &traces), vec![k, s, j, t]),
        ],
        sink,
    );

    let exec = compile(&pipeline, 1).expect("valid pipeline");

    // K's implicit source SK feeds S, and so J, in stage 1 (SK -> S -> J -> T). SJ must
    // not start next to it: it runs in stage 2.
    assert_eq!(
        stage_sources(&exec),
        [vec!["SrcA", "SrcB"], vec!["SK"], vec!["SJ"]]
    );
    // S and J run in stages 0 and 1, T in all three.
    let stage = |id: usize| &exec.pipelinexes()[id];
    // A: S, J, T
    assert!(!stage(0).drains(0, 0) && !stage(0).drains(0, 1) && !stage(0).drains(0, 2));
    // B: K, then S, J, T
    assert!(stage(0).drains(1, 0));
    assert!(!stage(0).drains(1, 1) && !stage(0).drains(1, 2) && !stage(0).drains(1, 3));
    assert!(stage(1).drains(0, 0) && stage(1).drains(0, 1)); // SK: S, J
    assert!(!stage(1).drains(0, 2)); // SK: T
    assert!(stage(2).drains(0, 0)); // SJ: T
}

// An implicit source is a source like any other: it must not also feed another channel.
#[test]
fn compile_rejects_an_implicit_source_that_feeds_another_channel() {
    let traces = trace_log();
    let reused = source("Reused", &traces);
    let sink = || shared_sink(ScriptedSink::new("Sink", vec![vec![]], Arc::clone(&traces)));

    // The implicit source of a pipe is also a channel's own source.
    let pipeline = Pipeline::<TestTypes>::new(
        "ImplicitIsExplicit",
        vec![
            PipelineChannel::new(Arc::clone(&reused), vec![]),
            PipelineChannel::new(
                source("B", &traces),
                vec![pipe("Join", Some(&reused), &traces)],
            ),
        ],
        sink(),
    );
    assert_eq!(
        compile(&pipeline, 1).err(),
        Some(CompileError::SharedSource {
            pipeline: "ImplicitIsExplicit".to_string(),
            source: "Reused".to_string(),
        })
    );

    // Two pipes hand out the same implicit source.
    let pipeline = Pipeline::<TestTypes>::new(
        "SameImplicit",
        vec![
            PipelineChannel::new(
                source("A", &traces),
                vec![pipe("JoinA", Some(&reused), &traces)],
            ),
            PipelineChannel::new(
                source("B", &traces),
                vec![pipe("JoinB", Some(&reused), &traces)],
            ),
        ],
        sink(),
    );
    assert_eq!(
        compile(&pipeline, 1).err(),
        Some(CompileError::SharedSource {
            pipeline: "SameImplicit".to_string(),
            source: "Reused".to_string(),
        })
    );
}

#[test]
fn compile_rejects_a_pipe_twice_in_one_channel() {
    let traces = trace_log();
    let implicit = source("Implicit", &traces);
    let looped = pipe("Looped", Some(&implicit), &traces);
    let sink = shared_sink(ScriptedSink::new("Sink", vec![vec![]], Arc::clone(&traces)));
    let pipeline = Pipeline::<TestTypes>::new(
        "Loop",
        vec![PipelineChannel::new(
            source("Source", &traces),
            vec![Arc::clone(&looped), Arc::clone(&looped)],
        )],
        sink,
    );
    let error = compile(&pipeline, 1).expect_err("a looped pipe is rejected");
    assert_eq!(
        error,
        CompileError::PipeRepeated {
            pipeline: "Loop".to_string(),
            pipe: "Looped".to_string(),
            channel: 0,
        }
    );
    assert_eq!(
        error.to_string(),
        "pipeline 'Loop': pipe 'Looped' appears twice in channel 0"
    );
}

// A shared pipe with two different downstream paths could not be drained once per lane
// after all of its input, nor hand its output to one implicit source.
#[test]
fn compile_rejects_channels_that_diverge_after_a_shared_pipe() {
    let traces = trace_log();
    let shared = pipe("Shared", None, &traces);
    let (p, q) = (pipe("P", None, &traces), pipe("Q", None, &traces));
    let sink = shared_sink(ScriptedSink::new("Sink", vec![vec![]], Arc::clone(&traces)));
    let pipeline = Pipeline::<TestTypes>::new(
        "Diverging",
        vec![
            PipelineChannel::new(
                source("A", &traces),
                vec![Arc::clone(&shared), Arc::clone(&p)],
            ),
            PipelineChannel::new(source("B", &traces), vec![Arc::clone(&shared)]),
            PipelineChannel::new(
                source("C", &traces),
                vec![Arc::clone(&shared), Arc::clone(&q)],
            ),
        ],
        sink,
    );
    let error = compile(&pipeline, 1).expect_err("diverging channels are rejected");
    assert_eq!(
        error,
        CompileError::SharedPipeDiverges {
            pipeline: "Diverging".to_string(),
            pipe: "Shared".to_string(),
            channels: (0, 1),
        }
    );
    assert!(error
        .to_string()
        .contains("channels that share a pipe must share every pipe after it"));
}

#[test]
fn compile_rejects_zero_dop() {
    let traces = trace_log();
    let sink = shared_sink(ScriptedSink::new("Sink", vec![vec![]], Arc::clone(&traces)));
    let pipeline = Pipeline::<TestTypes>::new(
        "ZeroDop",
        vec![PipelineChannel::new(source("Source", &traces), vec![])],
        sink,
    );
    let error = compile(&pipeline, 0).expect_err("dop 0 is rejected");
    assert_eq!(
        error,
        CompileError::ZeroDop {
            pipeline: "ZeroDop".to_string(),
        }
    );
    assert_eq!(
        error.to_string(),
        "pipeline 'ZeroDop': dop must be at least 1"
    );
}
