mod support;

use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use broken_pipeline::{
    compile, BpResult, OpOutput, Pipeline, PipelineChannel, SinkOperator, SourceOperator,
    TaskContext, ThreadId,
};

use support::{test_context, TestTypes};

/// Emits `batches_per_lane` batches per thread id, then finishes.
struct CountingSource {
    batches_per_lane: usize,
    emitted: Vec<AtomicUsize>,
}

impl CountingSource {
    fn new(dop: usize, batches_per_lane: usize) -> Self {
        Self {
            batches_per_lane,
            emitted: (0..dop).map(|_| AtomicUsize::new(0)).collect(),
        }
    }
}

impl SourceOperator<TestTypes> for CountingSource {
    fn name(&self) -> &str {
        "CountingSource"
    }

    fn source(
        &self,
        _ctx: &TaskContext<TestTypes>,
        thread_id: ThreadId,
    ) -> BpResult<OpOutput<i32>, TestTypes> {
        let emitted = self.emitted[thread_id].fetch_add(1, Ordering::SeqCst);
        if emitted < self.batches_per_lane {
            Ok(OpOutput::SourcePipeHasMore(1))
        } else {
            Ok(OpOutput::Finished(None))
        }
    }
}

/// Records the peak number of task instances inside `sink()` at the same time. The
/// sink waits (until a shared deadline) for `expected` lanes to be inside at once.
struct ConcurrencyProbeSink {
    expected: usize,
    inside: AtomicUsize,
    peak: AtomicUsize,
    sum: AtomicI64,
    deadline: Instant,
}

impl ConcurrencyProbeSink {
    fn new(expected: usize) -> Self {
        Self {
            expected,
            inside: AtomicUsize::new(0),
            peak: AtomicUsize::new(0),
            sum: AtomicI64::new(0),
            deadline: Instant::now() + Duration::from_secs(5),
        }
    }
}

impl SinkOperator<TestTypes> for ConcurrencyProbeSink {
    fn name(&self) -> &str {
        "ConcurrencyProbeSink"
    }

    fn sink(
        &self,
        _ctx: &TaskContext<TestTypes>,
        _thread_id: ThreadId,
        input: Option<i32>,
    ) -> BpResult<OpOutput<i32>, TestTypes> {
        let now_inside = self.inside.fetch_add(1, Ordering::SeqCst) + 1;
        self.peak.fetch_max(now_inside, Ordering::SeqCst);
        while self.peak.load(Ordering::SeqCst) < self.expected && Instant::now() < self.deadline {
            thread::yield_now();
        }
        self.sum
            .fetch_add(i64::from(input.unwrap_or(0)), Ordering::SeqCst);
        self.inside.fetch_sub(1, Ordering::SeqCst);
        Ok(OpOutput::PipeSinkNeedsMore)
    }
}

#[test]
fn task_instances_of_one_pipe_exec_run_in_parallel() {
    const DOP: usize = 4;
    const BATCHES: usize = 16;

    let source = Arc::new(CountingSource::new(DOP, BATCHES));
    let sink = Arc::new(ConcurrencyProbeSink::new(DOP));
    let pipeline = Pipeline::<TestTypes>::new(
        "Parallel",
        vec![PipelineChannel::new(source, vec![])],
        sink.clone(),
    );
    let exec = compile(&pipeline, DOP)
        .expect("valid pipeline")
        .pipelinexes()[0]
        .pipe_exec();

    let workers = (0..DOP)
        .map(|task_id| {
            let exec = exec.clone();
            thread::spawn(move || {
                let ctx = test_context();
                loop {
                    let status = exec.step(&ctx, task_id).expect("step failed");
                    if status.is_finished() {
                        break;
                    }
                    assert!(status.is_continue(), "unexpected status {status:?}");
                }
            })
        })
        .collect::<Vec<_>>();
    for worker in workers {
        worker.join().expect("worker panicked");
    }

    assert_eq!(sink.peak.load(Ordering::SeqCst), DOP);
    assert_eq!(sink.sum.load(Ordering::SeqCst), (DOP * BATCHES) as i64);
}

#[test]
#[should_panic(expected = "out of range")]
fn step_rejects_out_of_range_task_id() {
    let source = Arc::new(CountingSource::new(1, 0));
    let sink = Arc::new(ConcurrencyProbeSink::new(1));
    let pipeline =
        Pipeline::<TestTypes>::new("Range", vec![PipelineChannel::new(source, vec![])], sink);
    let exec = compile(&pipeline, 2).expect("valid pipeline").pipelinexes()[0].pipe_exec();
    let _ = exec.step(&test_context(), 2);
}
