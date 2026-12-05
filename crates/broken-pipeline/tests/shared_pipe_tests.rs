//! Pipes listed in several channels, or run in several stages, keep their per-lane
//! contract.

// Without the `send` feature resumers and contexts are not `Send`, so neither is what
// holds them, yet the API keeps it in an `Arc`.
#![cfg_attr(not(feature = "send"), allow(clippy::arc_with_non_send_sync))]

mod support;

use std::sync::{Arc, Mutex};

use broken_pipeline::{
    compile, OpOutput, PipeExec, PipeOperator, Pipeline, PipelineChannel, SharedResumer,
    SharedSourceOp, SinkOperator, SourceOperator, TaskContext, TaskStatus, ThreadId,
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

/// Passes batches through; its implicit source roots a later stage, as a join's
/// unmatched-rows scan would.
struct JoinLike {
    implicit: SharedSourceOp<TestTypes>,
}

impl PipeOperator<TestTypes> for JoinLike {
    fn name(&self) -> &str {
        "JoinLike"
    }

    fn pipe(&self, _: &TaskContext<TestTypes>, _: ThreadId, input: Option<i32>) -> Output {
        Ok(input.map_or(OpOutput::PipeSinkNeedsMore, OpOutput::PipeEven))
    }

    fn implicit_source(&self) -> Option<SharedSourceOp<TestTypes>> {
        Some(Arc::clone(&self.implicit))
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
    // Channel 0's IO completes while channel 1 is mid-batch.
    run_stage(&exec.pipelinexes()[0].pipe_exec(), DOP, || {
        late.resume_all()
    });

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

// A pipe after a pipe with an implicit source runs in two stages: it gets input in
// stage 0 and again from the implicit source in stage 1. It must be drained once per
// lane, at the end of stage 1, and never fed after that.
#[test]
fn a_pipe_in_two_stages_is_drained_once_after_all_of_its_input() {
    const DOP: usize = 2;
    let source = Arc::new(BlockingListSource::new(DOP, vec![1, 2], false));
    let implicit = Arc::new(BlockingListSource::new(DOP, vec![100], false));
    let join = Arc::new(JoinLike {
        implicit: implicit.clone(),
    });
    let tail = Arc::new(CountingExpandPipe {
        lanes: Mutex::new((0..DOP).map(|_| PipeLane::default()).collect()),
    });
    let sink = Arc::new(RecordingSink {
        lanes: Mutex::new(vec![Vec::new(); DOP]),
    });
    let pipeline = Pipeline::<TestTypes>::new(
        "JoinThenTail",
        vec![PipelineChannel::new(
            source,
            vec![join.clone(), tail.clone()],
        )],
        sink.clone(),
    );
    let exec = compile(&pipeline, DOP).expect("valid pipeline");
    assert_eq!(exec.pipelinexes().len(), 2);
    assert!(!exec.pipelinexes()[0].drains(0, 1), "tail runs again later");
    assert!(exec.pipelinexes()[1].drains(0, 0), "tail's last stage");

    for stage in exec.pipelinexes() {
        run_stage(&stage.pipe_exec(), DOP, || {});
        for lane in tail.lanes.lock().unwrap().iter() {
            assert_eq!(lane.violations, Vec::<String>::new(), "{}", stage.name());
        }
    }

    let tail_lanes = tail.lanes.lock().unwrap();
    let sink_lanes = sink.lanes.lock().unwrap();
    for lane in 0..DOP {
        assert_eq!(tail_lanes[lane].drains, 1, "lane {lane}");
        let mut batches = sink_lanes[lane].clone();
        batches.sort_unstable();
        assert_eq!(
            batches,
            vec![-3, 1, 2, 100, 1001, 1002, 1100],
            "lane {lane}"
        );
    }
}

/// Steps every lane of `stage` until all finish, clearing the sink's backpressure, and
/// calls `between_steps` after each step.
fn run_stage(stage: &PipeExec<TestTypes>, dop: usize, mut between_steps: impl FnMut()) {
    let ctx = test_context();
    let mut done = vec![false; dop];
    for _ in 0..1000 {
        if done.iter().all(|&done| done) {
            return;
        }
        for (lane, done) in done.iter_mut().enumerate() {
            if *done {
                continue;
            }
            match stage.step(&ctx, lane).expect("no error") {
                TaskStatus::Finished => *done = true,
                TaskStatus::Blocked(awaiter) => {
                    for resumer in awaiter_resumers(&awaiter) {
                        resumer.resume();
                    }
                }
                TaskStatus::Continue => {}
                other => panic!("unexpected status {other:?}"),
            }
            between_steps();
        }
    }
    panic!("{} did not finish", stage.name());
}
