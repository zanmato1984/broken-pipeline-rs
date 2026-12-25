//! What a compiled stage owns, and when it asks an operator for its hooks.

use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Weak};

use broken_pipeline::{
    compile, BpResult, OpOutput, PipeOperator, Pipeline, PipelineChannel, PipelineTypes,
    SharedSourceOp, SinkOperator, SourceOperator, TaskContext, ThreadId,
};

struct Types;
impl PipelineTypes for Types {
    type Batch = ();
    type Error = String;
    type Context = ();
}

struct Empty;
impl SourceOperator<Types> for Empty {
    fn name(&self) -> &str {
        "Empty"
    }
    fn source(&self, _: &TaskContext<Types>, _: ThreadId) -> BpResult<OpOutput<()>, Types> {
        Ok(OpOutput::Finished(None))
    }
}

/// Splits the pipeline and counts how often it is asked whether it has a drain.
#[derive(Default)]
struct Split {
    has_drain: AtomicUsize,
    implicit_source: AtomicUsize,
}
impl PipeOperator<Types> for Split {
    fn name(&self) -> &str {
        "Split"
    }
    fn pipe(
        &self,
        _: &TaskContext<Types>,
        _: ThreadId,
        _: Option<()>,
    ) -> BpResult<OpOutput<()>, Types> {
        Ok(OpOutput::PipeSinkNeedsMore)
    }
    fn has_drain(&self) -> bool {
        self.has_drain.fetch_add(1, SeqCst);
        false
    }
    fn implicit_source(&self) -> Option<SharedSourceOp<Types>> {
        self.implicit_source.fetch_add(1, SeqCst);
        Some(Arc::new(Empty))
    }
}

struct Discard;
impl SinkOperator<Types> for Discard {
    fn name(&self) -> &str {
        "Discard"
    }
    fn sink(
        &self,
        _: &TaskContext<Types>,
        _: ThreadId,
        _: Option<()>,
    ) -> BpResult<OpOutput<()>, Types> {
        Ok(OpOutput::PipeSinkNeedsMore)
    }
}

fn two_stages() -> (Pipeline<Types>, Weak<Empty>, Weak<Split>) {
    let source = Arc::new(Empty);
    let split = Arc::new(Split::default());
    let weak = (Arc::downgrade(&source), Arc::downgrade(&split));
    let channel = PipelineChannel::new(source, vec![split]);
    (
        Pipeline::new("two", vec![channel], Arc::new(Discard)),
        weak.0,
        weak.1,
    )
}

#[test]
fn a_task_group_keeps_only_the_operators_of_its_stage() {
    let (pipeline, source, split) = two_stages();
    let exec = compile(&pipeline, 2).unwrap();
    assert_eq!(exec.pipelinexes().len(), 2);
    let last = exec.pipelinexes()[1].pipe_exec().task_group();
    drop((pipeline, exec));
    assert!(
        source.upgrade().is_none(),
        "the last stage keeps the first stage's source"
    );
    assert!(
        split.upgrade().is_none(),
        "the last stage keeps the first stage's pipe"
    );
    drop(last);
}

#[test]
fn a_stage_asks_for_the_drain_when_its_runtime_is_created() {
    let (pipeline, _source, split) = two_stages();
    let split = split.upgrade().unwrap();
    let exec = compile(&pipeline, 1).unwrap();
    assert_eq!(split.implicit_source.load(SeqCst), 1);
    assert_eq!(split.has_drain.load(SeqCst), 0, "compile must not ask");
    for runtimes in 1..=2 {
        let _run = exec.pipelinexes()[0].pipe_exec();
        assert_eq!(split.has_drain.load(SeqCst), runtimes);
    }
    assert_eq!(split.implicit_source.load(SeqCst), 1);
}
