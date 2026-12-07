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

/// The operator calls a test made, in order, as "<op>(<input>) -> <output>". A sink
/// call shows only its input: the sinks here always ask for more.
#[derive(Clone, Default)]
struct CallLog(Arc<Mutex<Vec<String>>>);

impl CallLog {
    fn add(&self, call: String) {
        self.0.lock().unwrap().push(call);
    }

    /// The calls made since the last `take`.
    fn take(&self) -> Vec<String> {
        std::mem::take(&mut *self.0.lock().unwrap())
    }
}

/// An output as the log shows it: "PIPE_EVEN 1001", "BLOCKED", ...
fn describe(out: &OpOutput<i32>) -> String {
    match out {
        OpOutput::PipeEven(batch)
        | OpOutput::SourcePipeHasMore(batch)
        | OpOutput::Finished(Some(batch)) => format!("{} {batch}", out.label()),
        _ => out.label().to_string(),
    }
}

/// Emits `values` on every lane; optionally blocks first, on a resumer the test
/// resumes later. Logs its calls if `logged`.
struct BlockingListSource {
    name: String,
    values: Vec<i32>,
    lanes: Mutex<Vec<SourceLane>>,
    log: Option<CallLog>,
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
            name: "BlockingListSource".to_string(),
            values,
            lanes: Mutex::new(lanes),
            log: None,
        }
    }

    /// Names the source and logs its calls to `log`.
    fn logged(self, name: &str, log: &CallLog) -> Self {
        Self {
            name: name.to_string(),
            log: Some(log.clone()),
            ..self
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

impl BlockingListSource {
    fn next(&self, thread_id: ThreadId) -> OpOutput<i32> {
        let mut lanes = self.lanes.lock().unwrap();
        let lane = &mut lanes[thread_id];
        if std::mem::take(&mut lane.block) {
            let resumer: SharedResumer = Arc::new(TestResumer::default());
            lane.resumer = Some(Arc::clone(&resumer));
            return OpOutput::Blocked(resumer);
        }
        match self.values.get(lane.next) {
            Some(&value) => {
                lane.next += 1;
                OpOutput::SourcePipeHasMore(value)
            }
            None => OpOutput::Finished(None),
        }
    }
}

impl SourceOperator<TestTypes> for BlockingListSource {
    fn name(&self) -> &str {
        &self.name
    }

    fn source(&self, _ctx: &TaskContext<TestTypes>, thread_id: ThreadId) -> Output {
        let out = self.next(thread_id);
        if let Some(log) = &self.log {
            log.add(format!("{}() -> {}", self.name, describe(&out)));
        }
        Ok(out)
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
            if batches.len().is_multiple_of(3) {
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

// --- Shared pipes, one rule per case ---------------------------------------------------
//
// Each case steps lanes by hand and checks every operator call each step makes, so it
// reads as the sequence of calls the rule allows. In cases 1 to 3, channel B is listed
// before channel A: a lane runs B first whenever B may run.

/// How a [`LoggingPipe`] holds back output for the pipe to be re-entered for.
#[derive(Clone, Copy)]
enum Hold {
    /// Nothing held: `PipeEven(x)` at once.
    Nothing,
    /// `SourcePipeHasMore(x)` first.
    HasMore,
    /// `Blocked` until [`LoggingPipe::wake`].
    Blocked,
    /// `PipeYield`, then `PipeYieldBack` when first re-entered.
    Yield,
}

/// A pipe that logs its calls. Given x, it holds output x + 1000 back the way `hold`
/// says, and emits it when re-entered. Its drain, if it has one, emits minus the number
/// of inputs the lane got.
struct LoggingPipe {
    name: String,
    log: CallLog,
    hold: Hold,
    has_drain: bool,
    implicit: Option<SharedSourceOp<TestTypes>>,
    lanes: Mutex<Vec<HoldingLane>>,
}

#[derive(Default)]
struct HoldingLane {
    held: Option<i32>,
    yielded: bool,
    inputs: i32,
    resumer: Option<SharedResumer>,
}

impl LoggingPipe {
    fn new(name: &str, dop: usize, log: &CallLog, hold: Hold) -> Self {
        Self {
            name: name.to_string(),
            log: log.clone(),
            hold,
            has_drain: false,
            implicit: None,
            lanes: Mutex::new((0..dop).map(|_| HoldingLane::default()).collect()),
        }
    }

    fn with_drain(self) -> Self {
        Self {
            has_drain: true,
            ..self
        }
    }

    /// Gives the pipe an implicit source that emits `values` on every lane and logs as
    /// "S<name>".
    fn with_implicit_source(self, values: Vec<i32>) -> Self {
        let dop = self.lanes.lock().unwrap().len();
        let source = BlockingListSource::new(dop, values, false)
            .logged(&format!("S{}", self.name), &self.log);
        Self {
            implicit: Some(Arc::new(source)),
            ..self
        }
    }

    /// Whatever the pipe blocked on is ready.
    fn wake(&self) {
        for lane in self.lanes.lock().unwrap().iter() {
            if let Some(resumer) = &lane.resumer {
                resumer.resume();
            }
        }
    }

    fn next(&self, thread_id: ThreadId, input: Option<i32>) -> OpOutput<i32> {
        let mut lanes = self.lanes.lock().unwrap();
        let lane = &mut lanes[thread_id];
        let Some(input) = input else {
            if std::mem::take(&mut lane.yielded) {
                return OpOutput::PipeYieldBack;
            }
            return lane
                .held
                .take()
                .map_or(OpOutput::PipeSinkNeedsMore, OpOutput::PipeEven);
        };
        lane.inputs += 1;
        if !matches!(self.hold, Hold::Nothing) {
            lane.held = Some(input + 1000);
        }
        match self.hold {
            Hold::Nothing => OpOutput::PipeEven(input),
            Hold::HasMore => OpOutput::SourcePipeHasMore(input),
            Hold::Blocked => {
                let resumer: SharedResumer = Arc::new(TestResumer::default());
                lane.resumer = Some(Arc::clone(&resumer));
                OpOutput::Blocked(resumer)
            }
            Hold::Yield => {
                lane.yielded = true;
                OpOutput::PipeYield
            }
        }
    }
}

impl PipeOperator<TestTypes> for LoggingPipe {
    fn name(&self) -> &str {
        &self.name
    }

    fn pipe(
        &self,
        _ctx: &TaskContext<TestTypes>,
        thread_id: ThreadId,
        input: Option<i32>,
    ) -> Output {
        let out = self.next(thread_id, input);
        let input = input.map_or(String::new(), |input| input.to_string());
        self.log
            .add(format!("{}({input}) -> {}", self.name, describe(&out)));
        Ok(out)
    }

    fn has_drain(&self) -> bool {
        self.has_drain
    }

    fn drain(&self, _ctx: &TaskContext<TestTypes>, thread_id: ThreadId) -> Output {
        let out = OpOutput::Finished(Some(-self.lanes.lock().unwrap()[thread_id].inputs));
        self.log
            .add(format!("{}.Drain() -> {}", self.name, describe(&out)));
        Ok(out)
    }

    fn implicit_source(&self) -> Option<SharedSourceOp<TestTypes>> {
        self.implicit.clone()
    }
}

/// Takes every batch, logging it as "Sink(<batch>)".
struct LoggingSink(CallLog);

impl SinkOperator<TestTypes> for LoggingSink {
    fn name(&self) -> &str {
        "Sink"
    }

    fn sink(&self, _: &TaskContext<TestTypes>, _: ThreadId, input: Option<i32>) -> Output {
        let input = input.map_or(String::new(), |input| input.to_string());
        self.0.add(format!("Sink({input})"));
        Ok(OpOutput::PipeSinkNeedsMore)
    }
}

/// Runs one step of `lane`: "CONTINUE", "BLOCKED", "YIELD", "FINISHED", "CANCELLED", or
/// the error.
fn step(stage: &PipeExec<TestTypes>, lane: usize) -> String {
    match stage.step(&test_context(), lane) {
        Ok(status) => status.label().to_string(),
        Err(error) => format!("error: {error}"),
    }
}

/// Channels B then A, each feeding its one batch (2 and 1) into the shared pipe `p`.
/// B's source blocks first, until the test resumes it.
fn channels_b_and_a_sharing(
    p: &Arc<LoggingPipe>,
    log: &CallLog,
) -> (Arc<BlockingListSource>, PipeExec<TestTypes>) {
    let b = Arc::new(BlockingListSource::new(1, vec![2], true).logged("B", log));
    let a = Arc::new(BlockingListSource::new(1, vec![1], false).logged("A", log));
    let pipeline = Pipeline::<TestTypes>::new(
        "SharedPipe",
        vec![
            PipelineChannel::new(b.clone(), vec![p.clone()]),
            PipelineChannel::new(a, vec![p.clone()]),
        ],
        Arc::new(LoggingSink(log.clone())),
    );
    let exec = compile(&pipeline, 1).expect("valid pipeline");
    (b, exec.pipelinexes()[0].pipe_exec())
}

// 1. The shared pipe returns `SourcePipeHasMore` for channel A. B does not feed it until
//    A has taken that output, though B is ready and comes first.
#[test]
fn shared_pipe_with_more_output_for_a_keeps_b_out_until_a_takes_it() {
    let log = CallLog::default();
    let p = Arc::new(LoggingPipe::new("P", 1, &log, Hold::HasMore));
    let (b, stage) = channels_b_and_a_sharing(&p, &log);

    // B waits for its source. A feeds P, which has more output for A.
    assert_eq!(step(&stage, 0), "CONTINUE");
    assert_eq!(
        log.take(),
        [
            "B() -> BLOCKED",
            "A() -> SOURCE_PIPE_HAS_MORE 1",
            "P(1) -> SOURCE_PIPE_HAS_MORE 1",
            "Sink(1)",
        ]
    );
    // B's source is ready, but A takes its output first.
    b.resume_all();
    assert_eq!(step(&stage, 0), "CONTINUE");
    assert_eq!(log.take(), ["P() -> PIPE_EVEN 1001", "Sink(1001)"]);
    // Only then does B feed P.
    assert_eq!(step(&stage, 0), "CONTINUE");
    assert_eq!(
        log.take(),
        [
            "B() -> SOURCE_PIPE_HAS_MORE 2",
            "P(2) -> SOURCE_PIPE_HAS_MORE 2",
            "Sink(2)",
        ]
    );
    assert_eq!(step(&stage, 0), "CONTINUE");
    assert_eq!(log.take(), ["P() -> PIPE_EVEN 1002", "Sink(1002)"]);
    assert_eq!(step(&stage, 0), "FINISHED");
    assert_eq!(log.take(), ["B() -> FINISHED", "A() -> FINISHED"]);
}

// 2. The shared pipe returns `Blocked` for channel A. B does not feed it until A is
//    woken and has taken the output: the lane waits for P, though B is ready.
#[test]
fn shared_pipe_blocked_for_a_keeps_b_out_until_a_is_woken_and_takes_its_output() {
    let log = CallLog::default();
    let p = Arc::new(LoggingPipe::new("P", 1, &log, Hold::Blocked));
    let (b, stage) = channels_b_and_a_sharing(&p, &log);

    // B waits for its source. A feeds P, which blocks holding A's output.
    assert_eq!(step(&stage, 0), "BLOCKED");
    assert_eq!(
        log.take(),
        [
            "B() -> BLOCKED",
            "A() -> SOURCE_PIPE_HAS_MORE 1",
            "P(1) -> BLOCKED"
        ]
    );
    // B's source is ready, but P still holds A's output: the lane calls nothing.
    b.resume_all();
    assert_eq!(step(&stage, 0), "BLOCKED");
    assert_eq!(log.take(), Vec::<String>::new());
    // P wakes. A takes its output first; only then does B feed P (which blocks again).
    p.wake();
    assert_eq!(step(&stage, 0), "CONTINUE");
    assert_eq!(log.take(), ["P() -> PIPE_EVEN 1001", "Sink(1001)"]);
    assert_eq!(step(&stage, 0), "BLOCKED");
    assert_eq!(
        log.take(),
        ["B() -> SOURCE_PIPE_HAS_MORE 2", "P(2) -> BLOCKED"]
    );
    p.wake();
    assert_eq!(step(&stage, 0), "CONTINUE");
    assert_eq!(log.take(), ["P() -> PIPE_EVEN 1002", "Sink(1002)"]);
    assert_eq!(step(&stage, 0), "FINISHED");
    assert_eq!(log.take(), ["B() -> FINISHED", "A() -> FINISHED"]);
}

// 3. The same holds through the `PipeYield` / `PipeYieldBack` handshake: B does not feed
//    the shared pipe until A has finished the handshake and taken the output.
#[test]
fn shared_pipe_yielding_for_a_keeps_b_out_until_a_takes_its_output() {
    let log = CallLog::default();
    let p = Arc::new(LoggingPipe::new("P", 1, &log, Hold::Yield));
    let (b, stage) = channels_b_and_a_sharing(&p, &log);

    // B waits for its source. A feeds P, which yields.
    assert_eq!(step(&stage, 0), "YIELD");
    assert_eq!(
        log.take(),
        [
            "B() -> BLOCKED",
            "A() -> SOURCE_PIPE_HAS_MORE 1",
            "P(1) -> PIPE_YIELD"
        ]
    );
    // B's source is ready. A, which yielded, goes first and yields back...
    b.resume_all();
    assert_eq!(step(&stage, 0), "CONTINUE");
    assert_eq!(log.take(), ["P() -> PIPE_YIELD_BACK"]);
    // ... and still has output in P: A takes it before B feeds P.
    assert_eq!(step(&stage, 0), "CONTINUE");
    assert_eq!(log.take(), ["P() -> PIPE_EVEN 1001", "Sink(1001)"]);
    assert_eq!(step(&stage, 0), "YIELD");
    assert_eq!(
        log.take(),
        ["B() -> SOURCE_PIPE_HAS_MORE 2", "P(2) -> PIPE_YIELD"]
    );
    assert_eq!(step(&stage, 0), "CONTINUE");
    assert_eq!(log.take(), ["P() -> PIPE_YIELD_BACK"]);
    assert_eq!(step(&stage, 0), "CONTINUE");
    assert_eq!(log.take(), ["P() -> PIPE_EVEN 1002", "Sink(1002)"]);
    assert_eq!(step(&stage, 0), "FINISHED");
    assert_eq!(log.take(), ["B() -> FINISHED", "A() -> FINISHED"]);
}

// 4. A shared pipe with a drain is drained once per lane, by the last channel to end:
//    the others stop at the pipe, and only that one carries on downstream (to Q, which
//    channels sharing P share too).
#[test]
fn shared_pipe_is_drained_once_per_lane_by_the_last_channel_to_end() {
    const DOP: usize = 2;
    let log = CallLog::default();
    let a = Arc::new(BlockingListSource::new(DOP, vec![1], false).logged("A", &log));
    let b = Arc::new(BlockingListSource::new(DOP, vec![2], false).logged("B", &log));
    let p = Arc::new(LoggingPipe::new("P", DOP, &log, Hold::Nothing).with_drain());
    let q = Arc::new(LoggingPipe::new("Q", DOP, &log, Hold::Nothing).with_drain());
    let pipeline = Pipeline::<TestTypes>::new(
        "SharedPipe",
        vec![
            PipelineChannel::new(a, vec![p.clone(), q.clone()]),
            PipelineChannel::new(b, vec![p, q]),
        ],
        Arc::new(LoggingSink(log.clone())),
    );
    let stage = compile(&pipeline, DOP)
        .expect("valid pipeline")
        .pipelinexes()[0]
        .pipe_exec();

    // Every lane does the same, on its own: lane 1 drains P although lane 0 has.
    for lane in 0..DOP {
        assert_eq!(step(&stage, lane), "CONTINUE", "lane {lane}");
        assert_eq!(
            log.take(),
            [
                "A() -> SOURCE_PIPE_HAS_MORE 1",
                "P(1) -> PIPE_EVEN 1",
                "Q(1) -> PIPE_EVEN 1",
                "Sink(1)",
            ],
            "lane {lane}"
        );
        // A ends first and stops at P: B may still feed it.
        assert_eq!(step(&stage, lane), "CONTINUE", "lane {lane}");
        assert_eq!(
            log.take(),
            [
                "A() -> FINISHED",
                "B() -> SOURCE_PIPE_HAS_MORE 2",
                "P(2) -> PIPE_EVEN 2",
                "Q(2) -> PIPE_EVEN 2",
                "Sink(2)",
            ],
            "lane {lane}"
        );
        // B ends last: it drains P, after both of P's inputs, and carries on to Q...
        assert_eq!(step(&stage, lane), "CONTINUE", "lane {lane}");
        assert_eq!(
            log.take(),
            [
                "B() -> FINISHED",
                "P.Drain() -> FINISHED -2",
                "Q(-2) -> PIPE_EVEN -2",
                "Sink(-2)",
            ],
            "lane {lane}"
        );
        // ... which it drains too, also once.
        assert_eq!(step(&stage, lane), "CONTINUE", "lane {lane}");
        assert_eq!(
            log.take(),
            ["Q.Drain() -> FINISHED -3", "Sink(-3)"],
            "lane {lane}"
        );
        assert_eq!(step(&stage, lane), "FINISHED", "lane {lane}");
        assert_eq!(log.take(), Vec::<String>::new(), "lane {lane}");
    }
}

// 5. A shared pipe S is followed by J, whose implicit source SJ roots the next stage,
//    and T. SJ's stage comes after every channel feeding J; T runs in both stages and is
//    drained only in the last one, after all of its input.
#[test]
fn a_pipe_after_a_shared_pipe_that_spans_stages_is_drained_only_in_the_last_one() {
    let log = CallLog::default();
    let a = Arc::new(BlockingListSource::new(1, vec![1], false).logged("A", &log));
    let b = Arc::new(BlockingListSource::new(1, vec![2], false).logged("B", &log));
    let s = Arc::new(LoggingPipe::new("S", 1, &log, Hold::Nothing).with_drain());
    let j = Arc::new(LoggingPipe::new("J", 1, &log, Hold::Nothing).with_implicit_source(vec![100]));
    let t = Arc::new(LoggingPipe::new("T", 1, &log, Hold::Nothing).with_drain());
    let pipeline = Pipeline::<TestTypes>::new(
        "SharedPipe",
        vec![
            PipelineChannel::new(a, vec![s.clone(), j.clone(), t.clone()]),
            PipelineChannel::new(b, vec![s, j, t]),
        ],
        Arc::new(LoggingSink(log.clone())),
    );
    let exec = compile(&pipeline, 1).expect("valid pipeline");
    let sources: Vec<Vec<&str>> = exec
        .pipelinexes()
        .iter()
        .map(|stage| {
            stage
                .channels()
                .iter()
                .map(|channel| channel.source().name())
                .collect()
        })
        .collect();
    assert_eq!(sources, [vec!["A", "B"], vec!["SJ"]]);

    // Stage 0: S is drained once both channels have ended; T is not drained.
    let stage0 = exec.pipelinexes()[0].pipe_exec();
    assert_eq!(step(&stage0, 0), "CONTINUE");
    assert_eq!(
        log.take(),
        [
            "A() -> SOURCE_PIPE_HAS_MORE 1",
            "S(1) -> PIPE_EVEN 1",
            "J(1) -> PIPE_EVEN 1",
            "T(1) -> PIPE_EVEN 1",
            "Sink(1)",
        ]
    );
    assert_eq!(step(&stage0, 0), "CONTINUE");
    assert_eq!(
        log.take(),
        [
            "A() -> FINISHED",
            "B() -> SOURCE_PIPE_HAS_MORE 2",
            "S(2) -> PIPE_EVEN 2",
            "J(2) -> PIPE_EVEN 2",
            "T(2) -> PIPE_EVEN 2",
            "Sink(2)",
        ]
    );
    assert_eq!(step(&stage0, 0), "CONTINUE");
    assert_eq!(
        log.take(),
        [
            "B() -> FINISHED",
            "S.Drain() -> FINISHED -2",
            "J(-2) -> PIPE_EVEN -2",
            "T(-2) -> PIPE_EVEN -2",
            "Sink(-2)",
        ]
    );
    // T gets more input in stage 1, so stage 0 ends without draining it.
    assert_eq!(step(&stage0, 0), "FINISHED");
    assert_eq!(log.take(), Vec::<String>::new());

    // Stage 1: SJ feeds T, which is drained at the end, after all four of its inputs.
    let stage1 = exec.pipelinexes()[1].pipe_exec();
    assert_eq!(step(&stage1, 0), "CONTINUE");
    assert_eq!(
        log.take(),
        [
            "SJ() -> SOURCE_PIPE_HAS_MORE 100",
            "T(100) -> PIPE_EVEN 100",
            "Sink(100)",
        ]
    );
    assert_eq!(step(&stage1, 0), "CONTINUE");
    assert_eq!(
        log.take(),
        ["SJ() -> FINISHED", "T.Drain() -> FINISHED -4", "Sink(-4)"]
    );
    assert_eq!(step(&stage1, 0), "FINISHED");
    assert_eq!(log.take(), Vec::<String>::new());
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
