//! Early termination by convention, through whole [`run_pipeline`] runs on every
//! bundled scheduler (no Apache Arrow).
//!
//! `broken-pipeline/tests/early_termination_tests.rs` explains the convention and tests
//! each case with the lanes driven by hand. This file adds what only a whole run has: a
//! source backend, which `run_pipeline` waits for, and stages and pipelines that run
//! after the one that stopped early. In short: a LIMIT-like pipe sets a "no more input
//! needed" flag in the query context once it has enough rows, and emits its last batch
//! normally; every source feeding it (and every backend feeding those) checks the flag
//! and stops. The run ends `Finished`, not `Cancelled`.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use broken_pipeline::{
    compile, BpResult, OpOutput, PipeOperator, Pipeline, PipelineChannel, PipelineTypes,
    SharedResumer, SharedSourceOp, SinkOperator, SourceOperator, Task, TaskContext, TaskGroup,
    TaskHint, TaskStatus, ThreadId,
};
use broken_pipeline_schedule::{
    run_pipeline, AsyncDualPoolScheduler, NaiveParallelScheduler, ParallelCoroScheduler,
    ScheduleError, ScheduleTypes, Scheduler, SequentialCoroScheduler,
};

/// A batch: its row count.
type Batch = u64;

struct Types;

impl PipelineTypes for Types {
    type Batch = Batch;
    type Error = String;
    type Context = Query;
}

impl ScheduleTypes for Types {
    fn from_schedule_error(error: ScheduleError) -> Self::Error {
        error.to_string()
    }
}

type Output = BpResult<OpOutput<Batch>, Types>;

// --- Every bundled scheduler ---------------------------------------------------------

type MakeScheduler = fn() -> Box<dyn Scheduler<Types>>;

fn schedulers() -> [(&'static str, MakeScheduler); 4] {
    [
        ("async_dual_pool", || {
            Box::new(AsyncDualPoolScheduler::<Types>::new(4, 2))
        }),
        ("naive_parallel", || {
            Box::new(NaiveParallelScheduler::<Types>::default())
        }),
        ("parallel_coro", || {
            Box::new(ParallelCoroScheduler::<Types>::with_max_workers(4))
        }),
        ("sequential_coro", || {
            Box::new(SequentialCoroScheduler::<Types>::default())
        }),
    ]
}

/// Runs `case` on every bundled scheduler, each on a thread of its own: a case that
/// hangs fails instead.
fn on_every_scheduler(case: fn(&dyn Scheduler<Types>)) {
    for (name, make) in schedulers() {
        let (tx, rx) = std::sync::mpsc::channel();
        thread::spawn(move || {
            case(&*make());
            let _ = tx.send(());
        });
        match rx.recv_timeout(Duration::from_secs(60)) {
            Ok(()) => {}
            Err(RecvTimeoutError::Timeout) => panic!("{name}: timed out"),
            Err(RecvTimeoutError::Disconnected) => panic!("{name}: failed (see above)"),
        }
    }
}

// --- The convention ------------------------------------------------------------------

/// Identifies one "no more input needed" flag in the [`Query`].
type Scope = usize;

/// The query context the host passes to every task ([`TaskContext::context`]): one "no
/// more input needed" flag per LIMIT-like pipe, each with a scope of its own, which the
/// host hands to the pipe and to every source feeding it.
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

    /// Checked by every source of `scope`, and every backend feeding one.
    fn input_stopped(&self, scope: Scope) -> bool {
        self.input_stopped[scope].load(Ordering::SeqCst)
    }
}

const LIMIT_SCOPE: Scope = 0;

/// A source that keeps the convention: every call first checks the flag of the pipe it
/// feeds, if any, and returns `Finished` once it is set. Otherwise each call produces a
/// batch of `batch_rows` rows: without end, or up to `num_batches` per lane.
struct StoppableSource {
    scope: Option<Scope>,
    batch_rows: u64,
    num_batches: Option<u64>,
    lanes: Vec<Mutex<SourceLane>>,
}

#[derive(Default)]
struct SourceLane {
    batches: u64,
    stopped: bool,
}

impl StoppableSource {
    fn new(dop: usize, scope: Option<Scope>, batch_rows: u64) -> Self {
        Self {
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

    fn batches(&self, lane: ThreadId) -> u64 {
        self.lanes[lane].lock().unwrap().batches
    }

    fn stopped(&self, lane: ThreadId) -> bool {
        self.lanes[lane].lock().unwrap().stopped
    }
}

impl SourceOperator<Types> for StoppableSource {
    fn name(&self) -> &str {
        "StoppableSource"
    }

    fn source(&self, ctx: &TaskContext<Types>, thread_id: ThreadId) -> Output {
        let mut lane = self.lanes[thread_id].lock().unwrap();
        if self
            .scope
            .is_some_and(|scope| ctx.context().input_stopped(scope))
        {
            lane.stopped = true;
            return Ok(OpOutput::Finished(None));
        }
        if self.num_batches == Some(lane.batches) {
            return Ok(OpOutput::Finished(None));
        }
        lane.batches += 1;
        Ok(OpOutput::SourcePipeHasMore(self.batch_rows))
    }
}

/// A source fed by its backend, as a scan reading ahead would be. The backend, an IO
/// task, reads batches of `batch_rows` rows into a queue, without end; the source hands
/// them out on every lane, and blocks a lane while the queue is empty.
///
/// Both keep the convention. The source checks the flag on every call. The backend
/// checks it before every read; once it is set, the backend stops and wakes the lanes
/// waiting for data, so that they see the flag too. It has to: `run_pipeline` waits for
/// every backend, so a backend that read on would keep the run from ever returning.
struct BackendFedSource {
    feed: Arc<Feed>,
}

struct Feed {
    scope: Scope,
    batch_rows: u64,
    state: Mutex<FeedState>,
}

#[derive(Default)]
struct FeedState {
    queue: VecDeque<Batch>,
    waiting: Vec<SharedResumer>,
    backend_stopped: bool,
    lanes_stopped: usize,
}

const READ_AHEAD: usize = 4;

impl BackendFedSource {
    fn new(scope: Scope, batch_rows: u64) -> Self {
        Self {
            feed: Arc::new(Feed {
                scope,
                batch_rows,
                state: Mutex::default(),
            }),
        }
    }

    fn backend_stopped(&self) -> bool {
        self.feed.state.lock().unwrap().backend_stopped
    }

    fn lanes_stopped(&self) -> usize {
        self.feed.state.lock().unwrap().lanes_stopped
    }
}

impl SourceOperator<Types> for BackendFedSource {
    fn name(&self) -> &str {
        "BackendFedSource"
    }

    fn source(&self, ctx: &TaskContext<Types>, _: ThreadId) -> Output {
        let mut state = self.feed.state.lock().unwrap();
        // Checked under the lock the backend stops under: a lane that blocks below is
        // woken by the backend, whether it reads more or stops.
        if ctx.context().input_stopped(self.feed.scope) {
            state.lanes_stopped += 1;
            return Ok(OpOutput::Finished(None));
        }
        if let Some(batch) = state.queue.pop_front() {
            return Ok(OpOutput::SourcePipeHasMore(batch));
        }
        let resumer = ctx.make_resumer()?;
        state.waiting.push(Arc::clone(&resumer));
        Ok(OpOutput::Blocked(resumer))
    }

    fn backend(&self) -> Option<TaskGroup<Types>> {
        let feed = Arc::clone(&self.feed);
        let task = Task::with_hint(
            "ReadAhead",
            move |ctx: &TaskContext<Types>, _| {
                let (stop, read, wake) = {
                    let mut state = feed.state.lock().unwrap();
                    let stop = ctx.context().input_stopped(feed.scope);
                    let read = !stop && state.queue.len() < READ_AHEAD;
                    if stop {
                        state.backend_stopped = true;
                    } else if read {
                        state.queue.push_back(feed.batch_rows);
                    }
                    (stop, read, std::mem::take(&mut state.waiting))
                };
                for resumer in wake {
                    resumer.resume();
                }
                if stop {
                    return Ok(TaskStatus::Finished);
                }
                if !read {
                    // The read-ahead is full.
                    thread::sleep(Duration::from_micros(100));
                }
                Ok(TaskStatus::Continue)
            },
            TaskHint::io(),
        );
        Some(TaskGroup::new("ReadAhead", task, 1))
    }
}

/// A LIMIT: passes on the first `limit` rows, counted across all lanes, then drops its
/// input. The call that takes the last row allowed sets the flag of its scope, and
/// emits its batch, cut to the rows still allowed, normally.
struct LimitPipe {
    limit: u64,
    scope: Scope,
    taken: AtomicU64,
}

impl LimitPipe {
    fn new(limit: u64, scope: Scope) -> Self {
        Self {
            limit,
            scope,
            taken: AtomicU64::new(0),
        }
    }
}

impl PipeOperator<Types> for LimitPipe {
    fn name(&self) -> &str {
        "LimitPipe"
    }

    fn pipe(&self, ctx: &TaskContext<Types>, _: ThreadId, input: Option<Batch>) -> Output {
        let Some(rows) = input else {
            return Ok(OpOutput::PipeSinkNeedsMore);
        };
        let Some((taken, take)) = reserve(&self.taken, self.limit, rows) else {
            return Ok(OpOutput::PipeSinkNeedsMore);
        };
        if taken + take == self.limit {
            ctx.context().stop_input(self.scope);
        }
        Ok(OpOutput::PipeEven(take))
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

/// Emits each input `copies` times, all but the last copy with `SourcePipeHasMore`; its
/// drain emits a tail of one row per lane. Before a LIMIT, the copies still pending and
/// the tail are input in flight once the flag is set, which the LIMIT drops.
struct ExplodePipe {
    copies: u32,
    lanes: Vec<Mutex<(Batch, u32)>>, // the input, and the copies left to emit
}

impl ExplodePipe {
    fn new(dop: usize, copies: u32) -> Self {
        Self {
            copies,
            lanes: (0..dop).map(|_| Mutex::default()).collect(),
        }
    }
}

impl PipeOperator<Types> for ExplodePipe {
    fn name(&self) -> &str {
        "ExplodePipe"
    }

    fn pipe(&self, _: &TaskContext<Types>, thread_id: ThreadId, input: Option<Batch>) -> Output {
        let mut lane = self.lanes[thread_id].lock().unwrap();
        let (pending, left) = &mut *lane;
        if let Some(batch) = input {
            *pending = batch;
            *left = self.copies;
        }
        if *left == 0 {
            return Ok(OpOutput::PipeSinkNeedsMore);
        }
        *left -= 1;
        Ok(if *left > 0 {
            OpOutput::SourcePipeHasMore(*pending)
        } else {
            OpOutput::PipeEven(*pending)
        })
    }

    fn has_drain(&self) -> bool {
        true
    }

    fn drain(&self, _: &TaskContext<Types>, _: ThreadId) -> Output {
        Ok(OpOutput::Finished(Some(1)))
    }
}

/// Batches held per lane.
type Held = Arc<Vec<Mutex<Vec<Batch>>>>;

fn held(dop: usize) -> Held {
    Arc::new((0..dop).map(|_| Mutex::default()).collect())
}

/// Emits the batches held on each lane, on that lane.
struct HeldSource {
    held: Held,
    next: Vec<AtomicUsize>,
}

impl HeldSource {
    fn shared(held: &Held) -> SharedSourceOp<Types> {
        Arc::new(Self {
            next: (0..held.len()).map(|_| AtomicUsize::new(0)).collect(),
            held: Arc::clone(held),
        })
    }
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

/// Holds back all of its input; its implicit source emits it in a later stage. After a
/// LIMIT it does not feed the LIMIT, so its implicit source does not check the LIMIT's
/// flag: the later stage runs to its end.
struct StageBreakPipe {
    held: Held,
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
        Some(HeldSource::shared(&self.held))
    }
}

/// Collects its input. Its frontend records the rows collected by then, and its
/// implicit source emits the batches collected, for a later pipeline.
struct CollectingSink {
    batches: Held,
    rows: Arc<AtomicU64>,
    rows_at_frontend: Arc<Mutex<Option<u64>>>,
}

impl CollectingSink {
    fn new(dop: usize) -> Self {
        Self {
            batches: held(dop),
            rows: Arc::default(),
            rows_at_frontend: Arc::default(),
        }
    }

    fn rows(&self) -> u64 {
        self.rows.load(Ordering::SeqCst)
    }

    fn rows_at_frontend(&self) -> Option<u64> {
        *self.rows_at_frontend.lock().unwrap()
    }
}

impl SinkOperator<Types> for CollectingSink {
    fn name(&self) -> &str {
        "CollectingSink"
    }

    fn sink(&self, _: &TaskContext<Types>, thread_id: ThreadId, input: Option<Batch>) -> Output {
        if let Some(rows) = input {
            self.rows.fetch_add(rows, Ordering::SeqCst);
            self.batches[thread_id].lock().unwrap().push(rows);
        }
        Ok(OpOutput::PipeSinkNeedsMore)
    }

    fn frontend(&self) -> Vec<TaskGroup<Types>> {
        let rows = Arc::clone(&self.rows);
        let rows_at_frontend = Arc::clone(&self.rows_at_frontend);
        let task = Task::new("Collected", move |_, _| {
            *rows_at_frontend.lock().unwrap() = Some(rows.load(Ordering::SeqCst));
            Ok(TaskStatus::Finished)
        });
        vec![TaskGroup::new("Collected", task, 1)]
    }

    fn implicit_source(&self) -> Option<SharedSourceOp<Types>> {
        Some(HeldSource::shared(&self.batches))
    }
}

// --- The cases -----------------------------------------------------------------------

// A whole run with the cases together: dop > 1; two channels sharing the LIMIT, each
// with a pipe before it that leaves output in flight; a third channel that does not
// feed the LIMIT and runs to its end; a later stage, rooted after the LIMIT; and the
// sink's frontend. The run ends `Finished`, with exactly the rows the LIMIT allows plus
// those of the third channel.
#[test]
fn run_pipeline_ends_finished_with_exactly_the_limit() {
    on_every_scheduler(|scheduler| {
        const DOP: usize = 4;
        const LIMIT: u64 = 25;
        let left = Arc::new(StoppableSource::new(DOP, Some(LIMIT_SCOPE), 2)); // endless
        let right = Arc::new(StoppableSource::new(DOP, Some(LIMIT_SCOPE), 3)); // endless
        let other = Arc::new(StoppableSource::new(DOP, None, 2).with_num_batches(5));
        let limit = Arc::new(LimitPipe::new(LIMIT, LIMIT_SCOPE));
        let stage_break = Arc::new(StageBreakPipe { held: held(DOP) });
        let sink = Arc::new(CollectingSink::new(DOP));
        let pipeline = Pipeline::<Types>::new(
            "Limit",
            vec![
                PipelineChannel::new(
                    left.clone(),
                    vec![
                        Arc::new(ExplodePipe::new(DOP, 3)),
                        limit.clone(),
                        stage_break.clone(),
                    ],
                ),
                PipelineChannel::new(
                    right.clone(),
                    vec![Arc::new(ExplodePipe::new(DOP, 3)), limit, stage_break],
                ),
                PipelineChannel::new(other.clone(), vec![]),
            ],
            sink.clone(),
        );
        let exec = compile(&pipeline, DOP).expect("a valid pipeline");
        assert_eq!(exec.pipelinexes().len(), 2);

        let ctx = scheduler.make_task_context(Query::new(1));
        let status = run_pipeline(scheduler, &exec, &ctx);
        assert!(matches!(status, Ok(TaskStatus::Finished)), "{status:?}");

        let other_rows = DOP as u64 * 5 * 2;
        assert_eq!(sink.rows(), LIMIT + other_rows);
        assert_eq!(sink.rows_at_frontend(), Some(LIMIT + other_rows));
        for lane in 0..DOP {
            assert!(left.stopped(lane), "lane {lane}");
            assert!(right.stopped(lane), "lane {lane}");
            assert!(!other.stopped(lane), "lane {lane}");
            assert_eq!(other.batches(lane), 5, "lane {lane}");
        }
    });
}

// A source fed by its backend. `run_pipeline` waits for the backend, so the backend
// checks the flag too; when it stops, it wakes the lanes waiting for data, which then
// see the flag. The run ends `Finished`, with exactly the rows the LIMIT allows.
#[test]
fn a_source_backend_checks_the_flag() {
    on_every_scheduler(|scheduler| {
        const DOP: usize = 4;
        const LIMIT: u64 = 9;
        let source = Arc::new(BackendFedSource::new(LIMIT_SCOPE, 2)); // endless
        let sink = Arc::new(CollectingSink::new(DOP));
        let pipeline = Pipeline::<Types>::new(
            "BackendFed",
            vec![PipelineChannel::new(
                source.clone(),
                vec![Arc::new(LimitPipe::new(LIMIT, LIMIT_SCOPE))],
            )],
            sink.clone(),
        );
        let exec = compile(&pipeline, DOP).expect("a valid pipeline");

        let ctx = scheduler.make_task_context(Query::new(1));
        let status = run_pipeline(scheduler, &exec, &ctx);
        assert!(matches!(status, Ok(TaskStatus::Finished)), "{status:?}");

        assert_eq!(sink.rows(), LIMIT);
        assert!(source.backend_stopped());
        assert_eq!(source.lanes_stopped(), DOP);
    });
}

// The LIMIT ends the first pipeline early. A second pipeline, reading the first one's
// sink through its implicit source, still runs to its end. Both runs share the query
// context, flag set and all: the second pipeline's source does not feed the LIMIT, so
// it does not check the flag.
#[test]
fn a_later_pipeline_still_runs_to_its_end() {
    on_every_scheduler(|scheduler| {
        const DOP: usize = 4;
        const LIMIT: u64 = 11;
        let source = Arc::new(StoppableSource::new(DOP, Some(LIMIT_SCOPE), 3)); // endless
        let first_sink = Arc::new(CollectingSink::new(DOP));
        let first = Pipeline::<Types>::new(
            "First",
            vec![PipelineChannel::new(
                source,
                vec![Arc::new(LimitPipe::new(LIMIT, LIMIT_SCOPE))],
            )],
            first_sink.clone(),
        );
        let first_exec = compile(&first, DOP).expect("a valid pipeline");

        let collected = first_sink.implicit_source().expect("an implicit source");
        let second_sink = Arc::new(CollectingSink::new(DOP));
        let second = Pipeline::<Types>::new(
            "Second",
            vec![PipelineChannel::new(collected, vec![])],
            second_sink.clone(),
        );
        let second_exec = compile(&second, DOP).expect("a valid pipeline");

        let ctx = scheduler.make_task_context(Query::new(1));
        let status = run_pipeline(scheduler, &first_exec, &ctx);
        assert!(matches!(status, Ok(TaskStatus::Finished)), "{status:?}");
        assert!(ctx.context().input_stopped(LIMIT_SCOPE));
        assert_eq!(first_sink.rows(), LIMIT);

        let status = run_pipeline(scheduler, &second_exec, &ctx);
        assert!(matches!(status, Ok(TaskStatus::Finished)), "{status:?}");
        assert_eq!(second_sink.rows(), LIMIT);
        assert_eq!(second_sink.rows_at_frontend(), Some(LIMIT));
    });
}
