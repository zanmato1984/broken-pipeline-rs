//! Operators that break the `OpOutput` protocol, or panic.

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use broken_pipeline::{
    compile, Awaiter, BpResult, OpOutput, Pipeline, PipelineChannel, PipelineTypes, Resumer,
    SharedAwaiter, SharedResumer, SinkOperator, SourceOperator, TaskContext, TaskStatus, ThreadId,
};

/// Turns protocol violations into errors.
struct HookTypes;

impl PipelineTypes for HookTypes {
    type Batch = i32;
    type Error = String;
    type Context = ();

    fn protocol_error(message: &str) -> Option<String> {
        Some(format!("protocol: {message}"))
    }
}

/// Keeps the default: protocol violations panic.
struct PanicTypes;

impl PipelineTypes for PanicTypes {
    type Batch = i32;
    type Error = String;
    type Context = ();
}

struct OneBatch(AtomicBool);

impl<T: PipelineTypes<Batch = i32>> SourceOperator<T> for OneBatch {
    fn name(&self) -> &str {
        "OneBatch"
    }

    fn source(&self, _: &TaskContext<T>, _: ThreadId) -> BpResult<OpOutput<i32>, T> {
        Ok(if self.0.swap(true, Ordering::SeqCst) {
            OpOutput::Finished(None)
        } else {
            OpOutput::SourcePipeHasMore(7)
        })
    }
}

/// Returns `PipeEven`, which a sink must never do.
struct PipeEvenSink;

impl<T: PipelineTypes<Batch = i32>> SinkOperator<T> for PipeEvenSink {
    fn name(&self) -> &str {
        "PipeEvenSink"
    }

    fn sink(
        &self,
        _: &TaskContext<T>,
        _: ThreadId,
        input: Option<i32>,
    ) -> BpResult<OpOutput<i32>, T> {
        Ok(OpOutput::PipeEven(input.unwrap_or_default()))
    }
}

struct PanickingSink;

impl<T: PipelineTypes<Batch = i32>> SinkOperator<T> for PanickingSink {
    fn name(&self) -> &str {
        "PanickingSink"
    }

    fn sink(&self, _: &TaskContext<T>, _: ThreadId, _: Option<i32>) -> BpResult<OpOutput<i32>, T> {
        panic!("sink exploded");
    }
}

#[derive(Default)]
struct NeverResumed;

impl Resumer for NeverResumed {
    fn resume(&self) {}
    fn is_resumed(&self) -> bool {
        false
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

struct NoopAwaiter;

impl Awaiter for NoopAwaiter {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

fn context<T: PipelineTypes<Context = ()>>() -> TaskContext<T> {
    TaskContext::new(
        (),
        Arc::new(|| Ok(Arc::new(NeverResumed) as SharedResumer)),
        Arc::new(|_| Ok(Arc::new(NoopAwaiter) as SharedAwaiter)),
    )
}

fn single_lane_group<T: PipelineTypes<Batch = i32, Context = ()> + 'static>(
    sink: Arc<dyn SinkOperator<T>>,
) -> broken_pipeline::TaskGroup<T> {
    let source: Arc<dyn SourceOperator<T>> = Arc::new(OneBatch(AtomicBool::new(false)));
    let pipeline = Pipeline::new("P", vec![PipelineChannel::new(source, vec![])], sink);
    compile(&pipeline, 1).expect("valid pipeline").pipelinexes()[0]
        .pipe_exec()
        .task_group()
}

#[test]
fn protocol_violation_is_an_error_with_the_hook() {
    let group = single_lane_group::<HookTypes>(Arc::new(PipeEvenSink));
    let ctx = context::<HookTypes>();

    assert_eq!(
        group.task().run(&ctx, 0).unwrap_err(),
        "protocol: invalid sink output: PIPE_EVEN"
    );
    assert!(matches!(
        group.task().run(&ctx, 0),
        Ok(TaskStatus::Cancelled)
    ));
}

#[test]
#[should_panic(expected = "operator protocol violation: invalid sink output: PIPE_EVEN")]
fn protocol_violation_panics_without_the_hook() {
    let group = single_lane_group::<PanicTypes>(Arc::new(PipeEvenSink));
    let _ = group.task().run(&context::<PanicTypes>(), 0);
}

#[test]
fn operator_panic_cancels_the_plan() {
    let group = single_lane_group::<PanicTypes>(Arc::new(PanickingSink));
    let ctx = context::<PanicTypes>();

    let panic = catch_unwind(AssertUnwindSafe(|| group.task().run(&ctx, 0)))
        .expect_err("the sink panic propagates");
    assert_eq!(panic.downcast_ref::<&str>(), Some(&"sink exploded"));
    // The lane's state is poisoned, but the plan is cancelled before it is touched.
    assert!(matches!(
        group.task().run(&ctx, 0),
        Ok(TaskStatus::Cancelled)
    ));
}
