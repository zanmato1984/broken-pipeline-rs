//! Early termination by convention, with the lanes of [`PipeExec`] driven by hand (no
//! scheduler, no Apache Arrow).
//!
//! The protocol gives a pipe or a sink no way to end its upstream. A host still stops
//! early, on a satisfied LIMIT say, with a convention that the helpers below spell out:
//!
//! 1. The host's query context ([`TaskContext::context`], here [`Query`]) holds a "no
//!    more input needed" flag for each LIMIT-like pipe. The flag is scoped to the
//!    channels feeding that pipe: the host hands its scope to the pipe and to every
//!    source feeding it, and to nothing else.
//! 2. Once the pipe ([`LimitPipe`]) has seen enough input, it sets the flag and emits
//!    its last batch normally. Input still upstream when it does (a pipe's pending
//!    `SourcePipeHasMore` output, a drain's tail) reaches it later, and it drops it.
//! 3. Every source feeding the pipe ([`StoppableSource`]) checks the flag on every call
//!    and returns `Finished` once it is set. Drains then run as usual, and the stage
//!    ends `Finished`, not `Cancelled`.
//!
//! A source that is `Blocked` when the flag is set sees it only once it is resumed. A
//! source fed by a backend needs the backend to check the flag too, since a host waits
//! for backends: `broken-pipeline-schedule/tests/early_termination_tests.rs` has one,
//! and runs whole pipelines on every bundled scheduler.

// Without the `send` feature resumers and contexts are not `Send`, so neither is what
// holds them, yet the API keeps it in an `Arc`.
#![cfg_attr(not(feature = "send"), allow(clippy::arc_with_non_send_sync))]

use std::any::Any;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
#[cfg(feature = "send")]
use std::thread;
#[cfg(feature = "send")]
use std::time::{Duration, Instant};

use broken_pipeline::{
    compile, Awaiter, BpResult, OpOutput, PipeExec, PipeOperator, Pipeline, PipelineChannel,
    PipelineTypes, Resumer, SharedAwaiter, SharedResumer, SharedSourceOp, SinkOperator,
    SourceOperator, TaskContext, TaskStatus, ThreadId,
};

/// A batch: `rows` rows produced by source `source`.
#[derive(Clone, Copy, Debug)]
struct Batch {
    source: usize,
    rows: u64,
}

struct Types;

impl PipelineTypes for Types {
    type Batch = Batch;
    type Error = String;
    type Context = Query;

    fn protocol_error(message: &str) -> Option<String> {
        Some(format!("protocol: {message}"))
    }
}

type Output = BpResult<OpOutput<Batch>, Types>;

// --- The convention ------------------------------------------------------------------

/// Identifies one "no more input needed" flag in the [`Query`].
type Scope = usize;

/// The query context the host passes to every task ([`TaskContext::context`]). It
/// holds one "no more input needed" flag per LIMIT-like pipe, each with a scope of its
/// own: the host hands the scope to the pipe and to every source feeding it when it
/// builds the plan.
struct Query {
    input_stopped: Vec<AtomicBool>,
}

impl Query {
    fn new(num_scopes: usize) -> Self {
        Self {
            input_stopped: (0..num_scopes).map(|_| AtomicBool::new(false)).collect(),
        }
    }

    /// Set by the pipe of `scope` once it has seen enough input.
    fn stop_input(&self, scope: Scope) {
        self.input_stopped[scope].store(true, Ordering::SeqCst);
    }

    /// Checked by every source of `scope` on every call.
    fn input_stopped(&self, scope: Scope) -> bool {
        self.input_stopped[scope].load(Ordering::SeqCst)
    }
}

/// A source that keeps the convention: every call first checks the flag of the pipe it
/// feeds, if any, and returns `Finished` once it is set. Otherwise each call produces a
/// batch of `batch_rows` rows: without end, or up to `num_batches` per lane.
///
/// The first read of each lane in `io_lanes` waits for IO: it returns `Blocked` until
/// the test completes the IO ([`StoppableSource::complete_io`]).
struct StoppableSource {
    id: usize,
    scope: Option<Scope>,
    batch_rows: u64,
    num_batches: Option<u64>,
    lanes: Vec<Mutex<SourceLane>>,
}

#[derive(Default)]
struct SourceLane {
    batches: u64,
    stopped: bool,
    io_pending: bool,
    io: Option<SharedResumer>,
}

impl StoppableSource {
    fn new(id: usize, dop: usize, scope: Option<Scope>, batch_rows: u64) -> Self {
        Self {
            id,
            scope,
            batch_rows,
            num_batches: None,
            lanes: (0..dop).map(|_| Mutex::default()).collect(),
        }
    }

    fn with_num_batches(mut self, num_batches: u64) -> Self {
        self.num_batches = Some(num_batches);
        self
    }

    fn with_io_lanes(self, io_lanes: &[ThreadId]) -> Self {
        for &lane in io_lanes {
            self.lanes[lane].lock().unwrap().io_pending = true;
        }
        self
    }

    /// Batches produced on `lane`.
    fn batches(&self, lane: ThreadId) -> u64 {
        self.lanes[lane].lock().unwrap().batches
    }

    /// Whether `lane` returned `Finished` because the flag was set.
    fn stopped(&self, lane: ThreadId) -> bool {
        self.lanes[lane].lock().unwrap().stopped
    }

    /// Whether `lane` is waiting for its IO.
    fn waiting_for_io(&self, lane: ThreadId) -> bool {
        let lane = self.lanes[lane].lock().unwrap();
        lane.io_pending && lane.io.as_ref().is_some_and(|io| !io.is_resumed())
    }

    /// The IO `lane` is waiting for completes.
    fn complete_io(&self, lane: ThreadId) {
        let lane = self.lanes[lane].lock().unwrap();
        lane.io.as_ref().expect("an IO in flight").resume();
    }
}

impl SourceOperator<Types> for StoppableSource {
    fn name(&self) -> &str {
        "StoppableSource"
    }

    fn source(&self, ctx: &TaskContext<Types>, thread_id: ThreadId) -> Output {
        let mut lane = self.lanes[thread_id].lock().unwrap();
        // The pipe this source feeds needs no more input: there is nothing more to
        // produce. A read still waiting for IO is abandoned.
        if self
            .scope
            .is_some_and(|scope| ctx.context().input_stopped(scope))
        {
            lane.stopped = true;
            return Ok(OpOutput::Finished(None));
        }
        if lane.io_pending {
            let io = match &lane.io {
                Some(io) => Arc::clone(io),
                None => Arc::clone(lane.io.insert(ctx.make_resumer()?)),
            };
            if !io.is_resumed() {
                return Ok(OpOutput::Blocked(io));
            }
            lane.io_pending = false;
        }
        if self.num_batches == Some(lane.batches) {
            return Ok(OpOutput::Finished(None));
        }
        lane.batches += 1;
        Ok(OpOutput::SourcePipeHasMore(Batch {
            source: self.id,
            rows: self.batch_rows,
        }))
    }
}

/// A LIMIT: passes on the first `limit` rows, counted across all lanes, then drops its
/// input.
///
/// It keeps the convention: the call that takes the last row allowed sets the flag of
/// its scope, and emits its batch (cut to the rows still allowed) normally. Input that
/// arrives after that, such as output still pending in a pipe upstream, is dropped.
struct LimitPipe {
    limit: u64,
    scope: Scope,
    taken: AtomicU64,
    dropped_batches: AtomicU64,
    dropped_rows: AtomicU64,
}

impl LimitPipe {
    fn new(limit: u64, scope: Scope) -> Self {
        Self {
            limit,
            scope,
            taken: AtomicU64::new(0),
            dropped_batches: AtomicU64::new(0),
            dropped_rows: AtomicU64::new(0),
        }
    }
}

impl PipeOperator<Types> for LimitPipe {
    fn name(&self) -> &str {
        "LimitPipe"
    }

    fn pipe(&self, ctx: &TaskContext<Types>, _: ThreadId, input: Option<Batch>) -> Output {
        let Some(mut batch) = input else {
            return Ok(OpOutput::PipeSinkNeedsMore); // it never leaves output pending
        };
        // Take as many of the batch's rows as are still allowed.
        let Some((taken, take)) = reserve(&self.taken, self.limit, batch.rows) else {
            self.dropped_batches.fetch_add(1, Ordering::SeqCst);
            self.dropped_rows.fetch_add(batch.rows, Ordering::SeqCst);
            return Ok(OpOutput::PipeSinkNeedsMore);
        };
        if taken + take == self.limit {
            ctx.context().stop_input(self.scope);
        }
        batch.rows = take;
        Ok(OpOutput::PipeEven(batch))
    }
}

/// Takes up to `rows` of the `limit` rows still allowed: returns how many were taken
/// before and how many this call takes, or `None` once all of them are taken. The lanes
/// race for them. (A `compare_exchange` loop: `fetch_update` is deprecated on newer
/// toolchains, and its replacement is newer than the minimum supported Rust.)
fn reserve(taken: &AtomicU64, limit: u64, rows: u64) -> Option<(u64, u64)> {
    let mut before = taken.load(Ordering::SeqCst);
    loop {
        let take = rows.min(limit - before);
        if take == 0 {
            return None;
        }
        match taken.compare_exchange_weak(before, before + take, Ordering::SeqCst, Ordering::SeqCst)
        {
            Ok(_) => return Some((before, take)),
            Err(now) => before = now,
        }
    }
}

// --- Other operators -----------------------------------------------------------------

/// Emits each input `copies` times, all but the last copy with `SourcePipeHasMore`, as
/// a join probe emitting several matches would. Its drain emits a tail of one row per
/// lane, from source `tail_source`. Upstream of a LIMIT, the copies still pending and
/// the tail are input in flight once the flag is set.
struct ExplodePipe {
    copies: u32,
    tail_source: usize,
    lanes: Vec<Mutex<ExplodeLane>>,
}

#[derive(Default)]
struct ExplodeLane {
    pending: Option<Batch>,
    left: u32,
    emitted: u64,
    drains: u32,
}

impl ExplodePipe {
    fn new(dop: usize, copies: u32, tail_source: usize) -> Self {
        Self {
            copies,
            tail_source,
            lanes: (0..dop).map(|_| Mutex::default()).collect(),
        }
    }

    fn emitted(&self, lane: ThreadId) -> u64 {
        self.lanes[lane].lock().unwrap().emitted
    }

    fn drains(&self, lane: ThreadId) -> u32 {
        self.lanes[lane].lock().unwrap().drains
    }
}

impl PipeOperator<Types> for ExplodePipe {
    fn name(&self) -> &str {
        "ExplodePipe"
    }

    fn pipe(&self, _: &TaskContext<Types>, thread_id: ThreadId, input: Option<Batch>) -> Output {
        let mut lane = self.lanes[thread_id].lock().unwrap();
        if let Some(batch) = input {
            lane.pending = Some(batch);
            lane.left = self.copies;
        }
        if lane.left == 0 {
            return Ok(OpOutput::PipeSinkNeedsMore);
        }
        lane.emitted += 1;
        lane.left -= 1;
        let copy = lane.pending.expect("an input to copy");
        Ok(if lane.left > 0 {
            OpOutput::SourcePipeHasMore(copy)
        } else {
            OpOutput::PipeEven(copy)
        })
    }

    fn has_drain(&self) -> bool {
        true
    }

    fn drain(&self, _: &TaskContext<Types>, thread_id: ThreadId) -> Output {
        self.lanes[thread_id].lock().unwrap().drains += 1;
        Ok(OpOutput::Finished(Some(Batch {
            source: self.tail_source,
            rows: 1,
        })))
    }
}

/// Passes batches on and counts its drains per lane. Placed after a LIMIT, it shows
/// that the drains run as usual once the sources have stopped.
struct DrainProbePipe {
    drains: Vec<AtomicUsize>,
}

impl DrainProbePipe {
    fn new(dop: usize) -> Self {
        Self {
            drains: (0..dop).map(|_| AtomicUsize::new(0)).collect(),
        }
    }

    fn drains(&self, lane: ThreadId) -> usize {
        self.drains[lane].load(Ordering::SeqCst)
    }
}

impl PipeOperator<Types> for DrainProbePipe {
    fn name(&self) -> &str {
        "DrainProbePipe"
    }

    fn pipe(&self, _: &TaskContext<Types>, _: ThreadId, input: Option<Batch>) -> Output {
        Ok(input.map_or(OpOutput::PipeSinkNeedsMore, OpOutput::PipeEven))
    }

    fn has_drain(&self) -> bool {
        true
    }

    fn drain(&self, _: &TaskContext<Types>, thread_id: ThreadId) -> Output {
        self.drains[thread_id].fetch_add(1, Ordering::SeqCst);
        Ok(OpOutput::Finished(None))
    }
}

/// Batches held per lane.
type Held = Arc<Vec<Mutex<Vec<Batch>>>>;

/// Holds back all of its input; its implicit source emits it in a later stage, as a
/// pipe building a hash table would. After a LIMIT it does not feed the LIMIT, so its
/// implicit source does not check the LIMIT's flag: the later stage runs to its end.
struct StageBreakPipe {
    held: Held,
}

impl StageBreakPipe {
    fn new(dop: usize) -> Self {
        Self {
            held: Arc::new((0..dop).map(|_| Mutex::default()).collect()),
        }
    }
}

impl PipeOperator<Types> for StageBreakPipe {
    fn name(&self) -> &str {
        "StageBreakPipe"
    }

    fn pipe(&self, _: &TaskContext<Types>, thread_id: ThreadId, input: Option<Batch>) -> Output {
        if let Some(batch) = input {
            self.held[thread_id].lock().unwrap().push(batch);
        }
        Ok(OpOutput::PipeSinkNeedsMore)
    }

    fn implicit_source(&self) -> Option<SharedSourceOp<Types>> {
        Some(Arc::new(HeldSource {
            next: (0..self.held.len()).map(|_| AtomicUsize::new(0)).collect(),
            held: Arc::clone(&self.held),
        }))
    }
}

/// Emits the batches held on each lane, on that lane.
struct HeldSource {
    held: Held,
    next: Vec<AtomicUsize>,
}

impl SourceOperator<Types> for HeldSource {
    fn name(&self) -> &str {
        "HeldSource"
    }

    fn source(&self, _: &TaskContext<Types>, thread_id: ThreadId) -> Output {
        let next = self.next[thread_id].fetch_add(1, Ordering::SeqCst);
        Ok(match self.held[thread_id].lock().unwrap().get(next) {
            Some(&batch) => OpOutput::SourcePipeHasMore(batch),
            None => OpOutput::Finished(None),
        })
    }
}

/// Counts the rows it receives from each source.
#[derive(Default)]
struct CountingSink {
    rows: Mutex<HashMap<usize, u64>>,
}

impl CountingSink {
    fn rows(&self, source: usize) -> u64 {
        self.rows.lock().unwrap().get(&source).copied().unwrap_or(0)
    }
}

impl SinkOperator<Types> for CountingSink {
    fn name(&self) -> &str {
        "CountingSink"
    }

    fn sink(&self, _: &TaskContext<Types>, _: ThreadId, input: Option<Batch>) -> Output {
        if let Some(batch) = input {
            *self.rows.lock().unwrap().entry(batch.source).or_default() += batch.rows;
        }
        Ok(OpOutput::PipeSinkNeedsMore)
    }
}

// --- Driving the lanes by hand -------------------------------------------------------

#[derive(Default)]
struct FlagResumer(AtomicBool);

impl Resumer for FlagResumer {
    fn resume(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    fn is_resumed(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

struct ListAwaiter(Vec<SharedResumer>);

impl Awaiter for ListAwaiter {
    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Whether a resumer `awaiter` waits on was resumed: the task may run again.
fn ready(awaiter: &SharedAwaiter) -> bool {
    let awaiter = awaiter.as_any().downcast_ref::<ListAwaiter>().unwrap();
    awaiter.0.iter().any(|resumer| resumer.is_resumed())
}

fn context(query: &Arc<Query>) -> TaskContext<Types> {
    TaskContext::from_shared_context(
        Arc::clone(query),
        Arc::new(|| Ok(Arc::new(FlagResumer::default()) as SharedResumer)),
        Arc::new(|resumers| Ok(Arc::new(ListAwaiter(resumers)) as SharedAwaiter)),
    )
}

const MAX_ROUNDS: usize = 10_000;
#[cfg(feature = "send")]
const MAX_STEPS: usize = 100_000;

/// Steps the lanes of `stage` round-robin on this thread, as a single-threaded scheduler
/// would, until every lane has finished. A blocked lane is skipped until a resumer it
/// waits on is resumed. `after_step` runs after every step, with the lanes finished so
/// far; tests complete IO there. Panics if a lane errs, is cancelled, or does not finish
/// within `MAX_ROUNDS` rounds.
fn run_round_robin(
    stage: &PipeExec<Types>,
    ctx: &TaskContext<Types>,
    mut after_step: impl FnMut(&[bool]),
) {
    let dop = stage.dop();
    let mut finished = vec![false; dop];
    let mut blocked: Vec<Option<SharedAwaiter>> = vec![None; dop];
    for _ in 0..MAX_ROUNDS {
        if finished.iter().all(|&finished| finished) {
            return;
        }
        for lane in 0..dop {
            if finished[lane]
                || blocked[lane]
                    .as_ref()
                    .is_some_and(|awaiter| !ready(awaiter))
            {
                continue;
            }
            blocked[lane] = None;
            match stage.step(ctx, lane) {
                Ok(TaskStatus::Finished) => finished[lane] = true,
                Ok(TaskStatus::Blocked(awaiter)) => blocked[lane] = Some(awaiter),
                Ok(TaskStatus::Continue) => {}
                Ok(other) => panic!("lane {lane}: unexpected {other}"),
                Err(error) => panic!("lane {lane}: {error}"),
            }
            after_step(&finished);
        }
    }
    panic!(
        "{}: the lanes did not finish within {MAX_ROUNDS} rounds",
        stage.name()
    );
}

// Lanes on threads of their own need the `send` feature.
#[cfg(feature = "send")]
/// Runs each lane of `stage` on a thread of its own, as a thread-per-lane scheduler
/// would; a blocked lane waits until a resumer it waits on is resumed. Panics if a lane
/// errs, is cancelled, or does not finish within `MAX_STEPS` steps.
fn run_on_threads(stage: &PipeExec<Types>, ctx: &TaskContext<Types>) {
    let run_lane = |lane: ThreadId| -> Result<(), String> {
        for _ in 0..MAX_STEPS {
            match stage.step(ctx, lane)? {
                TaskStatus::Finished => return Ok(()),
                TaskStatus::Cancelled => return Err("cancelled".to_string()),
                TaskStatus::Blocked(awaiter) => {
                    let deadline = Instant::now() + Duration::from_secs(5);
                    while !ready(&awaiter) {
                        if Instant::now() > deadline {
                            return Err("blocked for good".to_string());
                        }
                        thread::yield_now();
                    }
                }
                TaskStatus::Continue | TaskStatus::Yield => {}
            }
        }
        Err("did not finish".to_string())
    };
    thread::scope(|scope| {
        let lanes: Vec<_> = (0..stage.dop())
            .map(|lane| scope.spawn(move || run_lane(lane)))
            .collect();
        for (lane, handle) in lanes.into_iter().enumerate() {
            let result = handle.join().expect("lane thread panicked");
            assert_eq!(result, Ok(()), "lane {lane}");
        }
    });
}

const LIMIT_SCOPE: Scope = 0;

// --- The cases -----------------------------------------------------------------------

// dop > 1: the lanes share the LIMIT, so they count against one limit and share its
// flag. Each lane runs on a thread of its own; every lane's source sees the flag,
// whichever lane set it, and the drains run as usual.
#[cfg(feature = "send")]
#[test]
fn lanes_share_the_flag() {
    const DOP: usize = 4;
    const LIMIT: u64 = 10;
    let query = Arc::new(Query::new(1));
    let source = Arc::new(StoppableSource::new(0, DOP, Some(LIMIT_SCOPE), 3)); // endless
    let limit = Arc::new(LimitPipe::new(LIMIT, LIMIT_SCOPE));
    let probe = Arc::new(DrainProbePipe::new(DOP));
    let sink = Arc::new(CountingSink::default());
    let pipeline = Pipeline::<Types>::new(
        "Limit",
        vec![PipelineChannel::new(
            source.clone(),
            vec![limit, probe.clone()],
        )],
        sink.clone(),
    );
    let exec = compile(&pipeline, DOP).expect("a valid pipeline");

    run_on_threads(&exec.pipelinexes()[0].pipe_exec(), &context(&query));

    assert!(query.input_stopped(LIMIT_SCOPE));
    assert_eq!(sink.rows(0), LIMIT);
    for lane in 0..DOP {
        assert!(source.stopped(lane), "lane {lane}");
        assert_eq!(probe.drains(lane), 1, "lane {lane}");
    }
}

// The same, a step at a time: the fourth lane's batch is cut to the one row left and
// sets the flag. The other lanes, which did not set it, stop on their next call too.
#[test]
fn lanes_that_did_not_set_the_flag_stop_on_their_next_call() {
    const DOP: usize = 4;
    const LIMIT: u64 = 10;
    let query = Arc::new(Query::new(1));
    let source = Arc::new(StoppableSource::new(0, DOP, Some(LIMIT_SCOPE), 3)); // endless
    let limit = Arc::new(LimitPipe::new(LIMIT, LIMIT_SCOPE));
    let probe = Arc::new(DrainProbePipe::new(DOP));
    let sink = Arc::new(CountingSink::default());
    let pipeline = Pipeline::<Types>::new(
        "Limit",
        vec![PipelineChannel::new(
            source.clone(),
            vec![limit, probe.clone()],
        )],
        sink.clone(),
    );
    let exec = compile(&pipeline, DOP).expect("a valid pipeline");

    run_round_robin(&exec.pipelinexes()[0].pipe_exec(), &context(&query), |_| {});

    assert_eq!(sink.rows(0), LIMIT);
    for lane in 0..DOP {
        assert_eq!(source.batches(lane), 1, "lane {lane}");
        assert!(source.stopped(lane), "lane {lane}");
        assert_eq!(probe.drains(lane), 1, "lane {lane}");
    }
}

// A stage with two channels into one sink, only the first through the LIMIT. Only the
// first channel stops. The second one's source checks a flag of its own, which nothing
// sets, and runs to its end.
#[test]
fn only_the_limited_channel_stops() {
    const DOP: usize = 2;
    const LIMIT: u64 = 5;
    const OTHER_SCOPE: Scope = 1;
    let query = Arc::new(Query::new(2));
    let limited = Arc::new(StoppableSource::new(0, DOP, Some(LIMIT_SCOPE), 2)); // endless
    let other = Arc::new(StoppableSource::new(1, DOP, Some(OTHER_SCOPE), 2).with_num_batches(4));
    let limit = Arc::new(LimitPipe::new(LIMIT, LIMIT_SCOPE));
    let sink = Arc::new(CountingSink::default());
    let pipeline = Pipeline::<Types>::new(
        "TwoChannels",
        vec![
            PipelineChannel::new(limited.clone(), vec![limit]),
            PipelineChannel::new(other.clone(), vec![]),
        ],
        sink.clone(),
    );
    let exec = compile(&pipeline, DOP).expect("a valid pipeline");

    run_round_robin(&exec.pipelinexes()[0].pipe_exec(), &context(&query), |_| {});

    assert_eq!(sink.rows(0), LIMIT);
    assert_eq!(sink.rows(1), DOP as u64 * 4 * 2);
    assert!(query.input_stopped(LIMIT_SCOPE));
    assert!(!query.input_stopped(OTHER_SCOPE));
    for lane in 0..DOP {
        assert!(limited.stopped(lane), "lane {lane}");
        assert!(!other.stopped(lane), "lane {lane}");
        assert_eq!(other.batches(lane), 4, "lane {lane}");
    }
}

// Two channels share the LIMIT (fan-in, as from a UNION ALL). Both sources feed it, so
// both check its flag: a source that did not would run on without end. The pipe after
// the LIMIT is drained once per lane, after both channels, as usual.
#[test]
fn every_source_feeding_a_shared_pipe_checks_the_flag() {
    const DOP: usize = 2;
    const LIMIT: u64 = 7;
    let query = Arc::new(Query::new(1));
    let left = Arc::new(StoppableSource::new(0, DOP, Some(LIMIT_SCOPE), 2)); // endless
    let right = Arc::new(StoppableSource::new(1, DOP, Some(LIMIT_SCOPE), 3)); // endless
    let limit = Arc::new(LimitPipe::new(LIMIT, LIMIT_SCOPE));
    let probe = Arc::new(DrainProbePipe::new(DOP));
    let sink = Arc::new(CountingSink::default());
    let pipeline = Pipeline::<Types>::new(
        "SharedLimit",
        vec![
            PipelineChannel::new(left.clone(), vec![limit.clone(), probe.clone()]),
            PipelineChannel::new(right.clone(), vec![limit, probe.clone()]),
        ],
        sink.clone(),
    );
    let exec = compile(&pipeline, DOP).expect("a valid pipeline");

    run_round_robin(&exec.pipelinexes()[0].pipe_exec(), &context(&query), |_| {});

    assert_eq!(sink.rows(0) + sink.rows(1), LIMIT);
    for lane in 0..DOP {
        assert!(left.stopped(lane), "lane {lane}");
        assert!(right.stopped(lane), "lane {lane}");
        assert_eq!(probe.drains(lane), 1, "lane {lane}");
    }
}

// The LIMIT is satisfied while the pipe before it still has output pending
// (`SourcePipeHasMore`). The runtime delivers that output before it calls the source
// again, and the LIMIT drops it; the same goes for the pipe's drain output.
#[test]
fn upstream_output_in_flight_is_dropped() {
    const TAIL: usize = 1;
    let query = Arc::new(Query::new(1));
    let source = Arc::new(StoppableSource::new(0, 1, Some(LIMIT_SCOPE), 2)); // endless
    let explode = Arc::new(ExplodePipe::new(1, 3, TAIL));
    let limit = Arc::new(LimitPipe::new(3, LIMIT_SCOPE));
    let sink = Arc::new(CountingSink::default());
    let pipeline = Pipeline::<Types>::new(
        "InFlight",
        vec![PipelineChannel::new(
            source.clone(),
            vec![explode.clone(), limit.clone()],
        )],
        sink.clone(),
    );
    let exec = compile(&pipeline, 1).expect("a valid pipeline");

    run_round_robin(&exec.pipelinexes()[0].pipe_exec(), &context(&query), |_| {});

    // The first copy passes whole; the second is cut to the one row left and sets the
    // flag. The source is called once more, after the third copy, and stops.
    assert_eq!(sink.rows(0), 3);
    assert_eq!(source.batches(0), 1);
    assert!(source.stopped(0));
    // The third copy was in flight, and the drain's tail came after the flag: both
    // dropped.
    assert_eq!(explode.emitted(0), 3);
    assert_eq!(explode.drains(0), 1);
    assert_eq!(sink.rows(TAIL), 0);
    assert_eq!(limit.dropped_batches.load(Ordering::SeqCst), 2);
    assert_eq!(limit.dropped_rows.load(Ordering::SeqCst), 2 + 1);
}

// The LIMIT ends the first stage early. The stage after it, rooted at the implicit
// source of a pipe after the LIMIT, still runs to its end: that source does not feed
// the LIMIT, so it does not check the LIMIT's flag, which is set by then.
#[test]
fn a_later_stage_still_runs_to_its_end() {
    const DOP: usize = 2;
    const LIMIT: u64 = 7;
    let query = Arc::new(Query::new(1));
    let source = Arc::new(StoppableSource::new(0, DOP, Some(LIMIT_SCOPE), 2)); // endless
    let limit = Arc::new(LimitPipe::new(LIMIT, LIMIT_SCOPE));
    let stage_break = Arc::new(StageBreakPipe::new(DOP));
    let sink = Arc::new(CountingSink::default());
    let pipeline = Pipeline::<Types>::new(
        "TwoStages",
        vec![PipelineChannel::new(
            source.clone(),
            vec![limit, stage_break],
        )],
        sink.clone(),
    );
    let exec = compile(&pipeline, DOP).expect("a valid pipeline");
    assert_eq!(exec.pipelinexes().len(), 2);
    let ctx = context(&query);

    run_round_robin(&exec.pipelinexes()[0].pipe_exec(), &ctx, |_| {});
    assert!(query.input_stopped(LIMIT_SCOPE));
    assert_eq!(sink.rows(0), 0, "held back for the next stage");
    for lane in 0..DOP {
        assert!(source.stopped(lane), "lane {lane}");
    }

    run_round_robin(&exec.pipelinexes()[1].pipe_exec(), &ctx, |_| {});
    assert_eq!(sink.rows(0), LIMIT);
}

// Lane 1's source waits for IO when lane 0 satisfies the LIMIT. A blocked source cannot
// see the flag: lane 0 finishes while lane 1 still waits. Once the IO completes, lane
// 1's source is called again, sees the flag, and returns `Finished` without producing
// anything.
#[test]
fn a_blocked_source_sees_the_flag_once_resumed() {
    const DOP: usize = 2;
    const LIMIT: u64 = 4;
    let query = Arc::new(Query::new(1));
    // Endless; lane 1's first read waits for IO.
    let source = Arc::new(StoppableSource::new(0, DOP, Some(LIMIT_SCOPE), 1).with_io_lanes(&[1]));
    let limit = Arc::new(LimitPipe::new(LIMIT, LIMIT_SCOPE));
    let sink = Arc::new(CountingSink::default());
    let pipeline = Pipeline::<Types>::new(
        "Blocked",
        vec![PipelineChannel::new(source.clone(), vec![limit])],
        sink.clone(),
    );
    let exec = compile(&pipeline, DOP).expect("a valid pipeline");

    let mut waiting_when_lane_0_finished = false;
    run_round_robin(
        &exec.pipelinexes()[0].pipe_exec(),
        &context(&query),
        |finished| {
            if finished[0] && source.waiting_for_io(1) {
                waiting_when_lane_0_finished = query.input_stopped(LIMIT_SCOPE);
                source.complete_io(1);
            }
        },
    );

    assert!(waiting_when_lane_0_finished);
    assert_eq!(sink.rows(0), LIMIT);
    assert_eq!(source.batches(0), LIMIT);
    assert_eq!(source.batches(1), 0);
    assert!(source.stopped(0));
    assert!(source.stopped(1));
}
