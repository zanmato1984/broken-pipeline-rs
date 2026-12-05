//! Pipes listed in several channels of one stage keep their per-lane contract.

mod support;

use std::sync::{Arc, Mutex};

use broken_pipeline::{
    compile, OpOutput, PipeOperator, Pipeline, PipelineChannel, SharedResumer, SinkOperator,
    SourceOperator, TaskContext, TaskStatus, ThreadId,
};

use support::{awaiter_resumers, test_context, TestResumer, TestTypes};

type Output = broken_pipeline::BpResult<OpOutput<i32>, TestTypes>;

/// Emits `values` on every lane; optionally blocks first, on a resumer the test
/// resumes later.
struct BlockingListSource {
    values: Vec<i32>,
    lanes: Mutex<Vec<SourceLane>>,
}

#[derive(Default)]
struct SourceLane {
    block: bool,
    next: usize,
    resumer: Option<SharedResumer>,
}

impl BlockingListSource {
    fn new(dop: usize, values: Vec<i32>, block_first: bool) -> Self {
        let lanes = (0..dop)
            .map(|_| SourceLane {
                block: block_first,
                ..SourceLane::default()
            })
            .collect();
        Self {
            values,
            lanes: Mutex::new(lanes),
        }
    }

    /// The IO this source waits on completes.
    fn resume_all(&self) {
        for lane in self.lanes.lock().unwrap().iter() {
            if let Some(resumer) = &lane.resumer {
                resumer.resume();
            }
        }
    }
}

impl SourceOperator<TestTypes> for BlockingListSource {
    fn name(&self) -> &str {
        "BlockingListSource"
    }

    fn source(&self, _ctx: &TaskContext<TestTypes>, thread_id: ThreadId) -> Output {
        let mut lanes = self.lanes.lock().unwrap();
        let lane = &mut lanes[thread_id];
        if std::mem::take(&mut lane.block) {
            let resumer: SharedResumer = Arc::new(TestResumer::default());
            lane.resumer = Some(Arc::clone(&resumer));
            return Ok(OpOutput::Blocked(resumer));
        }
        match self.values.get(lane.next) {
            Some(&value) => {
                lane.next += 1;
                Ok(OpOutput::SourcePipeHasMore(value))
            }
            None => Ok(OpOutput::Finished(None)),
        }
    }
}

/// Emits x, then (re-entered) x + 1000; its drain emits minus the number of inputs.
/// Records every call that breaks its per-lane contract.
struct CountingExpandPipe {
    lanes: Mutex<Vec<PipeLane>>,
}

#[derive(Default)]
struct PipeLane {
    pending: Option<i32>,
    inputs: i32,
    drains: u32,
    violations: Vec<String>,
}

impl PipeOperator<TestTypes> for CountingExpandPipe {
    fn name(&self) -> &str {
        "CountingExpandPipe"
    }

    fn pipe(
        &self,
        _ctx: &TaskContext<TestTypes>,
        thread_id: ThreadId,
        input: Option<i32>,
    ) -> Output {
        let mut lanes = self.lanes.lock().unwrap();
        let lane = &mut lanes[thread_id];
        match input {
            Some(input) => {
                if lane.pending.is_some() {
                    lane.violations
                        .push(format!("input {input} while output is pending"));
                }
                if lane.drains > 0 {
                    lane.violations.push(format!("input {input} after drain"));
                }
                lane.inputs += 1;
                lane.pending = Some(input + 1000);
                Ok(OpOutput::SourcePipeHasMore(input))
            }
            None => Ok(match lane.pending.take() {
                Some(output) => OpOutput::PipeEven(output),
                None => OpOutput::PipeSinkNeedsMore,
            }),
        }
    }

    fn has_drain(&self) -> bool {
        true
    }

    fn drain(&self, _ctx: &TaskContext<TestTypes>, thread_id: ThreadId) -> Output {
        let mut lanes = self.lanes.lock().unwrap();
        let lane = &mut lanes[thread_id];
        lane.drains += 1;
        if lane.drains > 1 {
            lane.violations.push("drained twice".to_string());
        }
        Ok(OpOutput::Finished(Some(-lane.inputs)))
    }
}

/// Records batches per lane; applies backpressure after every third batch.
struct RecordingSink {
    lanes: Mutex<Vec<Vec<i32>>>,
}

impl SinkOperator<TestTypes> for RecordingSink {
    fn name(&self) -> &str {
        "RecordingSink"
    }

    fn sink(
        &self,
        _ctx: &TaskContext<TestTypes>,
        thread_id: ThreadId,
        input: Option<i32>,
    ) -> Output {
        let mut lanes = self.lanes.lock().unwrap();
        let batches = &mut lanes[thread_id];
        if let Some(batch) = input {
            batches.push(batch);
            if batches.len() % 3 == 0 {
                return Ok(OpOutput::Blocked(Arc::new(TestResumer::default())));
            }
        }
        Ok(OpOutput::PipeSinkNeedsMore)
    }
}

// Two channels feed one pipe. Channel 0's source is ready only after channel 1 has
// left output pending in the pipe; the runtime must finish that output before channel 0
// feeds the pipe, and drain the pipe once per lane, after both channels.
#[test]
fn channels_sharing_a_pipe_keep_its_contract() {
    const DOP: usize = 2;
    let late = Arc::new(BlockingListSource::new(DOP, vec![100], true));
    let early = Arc::new(BlockingListSource::new(DOP, vec![1, 2], false));
    let pipe = Arc::new(CountingExpandPipe {
        lanes: Mutex::new((0..DOP).map(|_| PipeLane::default()).collect()),
    });
    let sink = Arc::new(RecordingSink {
        lanes: Mutex::new(vec![Vec::new(); DOP]),
    });
    let pipeline = Pipeline::<TestTypes>::new(
        "SharedPipe",
        vec![
            PipelineChannel::new(late.clone(), vec![pipe.clone()]),
            PipelineChannel::new(early.clone(), vec![pipe.clone()]),
        ],
        sink.clone(),
    );
    let exec = compile(&pipeline, DOP).expect("valid pipeline");
    assert_eq!(exec.pipelinexes().len(), 1);
    let stage = exec.pipelinexes()[0].pipe_exec();
    let ctx = test_context();

    let mut done = [false; DOP];
    for _ in 0..1000 {
        if done.iter().all(|&done| done) {
            break;
        }
        for (lane, done) in done.iter_mut().enumerate() {
            if *done {
                continue;
            }
            match stage.step(&ctx, lane).expect("no error") {
                TaskStatus::Finished => *done = true,
                // The sink's backpressure clears.
                TaskStatus::Blocked(awaiter) => {
                    for resumer in awaiter_resumers(&awaiter) {
                        resumer.resume();
                    }
                }
                TaskStatus::Continue => {}
                other => panic!("unexpected status {other:?}"),
            }
            // Channel 0's IO completes while channel 1 is mid-batch.
            late.resume_all();
        }
    }

    assert_eq!(done, [true; DOP]);
    let pipe_lanes = pipe.lanes.lock().unwrap();
    let sink_lanes = sink.lanes.lock().unwrap();
    for lane in 0..DOP {
        assert_eq!(
            pipe_lanes[lane].violations,
            Vec::<String>::new(),
            "lane {lane}"
        );
        assert_eq!(pipe_lanes[lane].drains, 1, "lane {lane}");
        let mut batches = sink_lanes[lane].clone();
        batches.sort_unstable();
        assert_eq!(
            batches,
            vec![-3, 1, 2, 100, 1001, 1002, 1100],
            "lane {lane}"
        );
    }
}
