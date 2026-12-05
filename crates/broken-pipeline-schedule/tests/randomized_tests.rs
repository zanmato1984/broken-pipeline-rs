//! Randomized end-to-end tests of `compile`, `PipeExec`, the schedulers and
//! `run_pipeline_with`.
//!
//! - `random_pipelines_keep_the_operator_contract` builds random topologies (shared pipe
//!   tails, implicit sources, drains, several stages, dop 1-4) of operators that split
//!   batches, block, yield and hold rows back for their drain, with a sink that blocks.
//!   Every operator checks its per-lane contract on every call; the sink must receive
//!   every row; and nothing may run after `run_pipeline_with` returns. Each pipeline
//!   runs on every scheduler: plain, with an operator failing at a random call, and
//!   with the token cancelled at a random time.
//! - `run_pipeline_survives_random_failures_and_cancels` feeds sources from their
//!   backends, runs source and sink frontends, keeps the sink's backend running until
//!   the sink's frontend ends, and fails one of them (or cancels the token) at random.
//!
//! Set `BP_RANDOMIZED_SEEDS` to run more seeds than the default.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

use broken_pipeline::{
    compile, BpResult, OpOutput, PipeOperator, Pipeline, PipelineChannel, PipelineExec,
    PipelineTypes, SharedPipeOp, SharedResumer, SharedSourceOp, SinkOperator, SourceOperator, Task,
    TaskContext, TaskGroup, TaskHint, TaskStatus, ThreadId,
};
use broken_pipeline_schedule::{
    run_pipeline_with, AsyncDualPoolScheduler, CancellationToken, NaiveParallelScheduler,
    ParallelCoroScheduler, ScheduleError, ScheduleTypes, Scheduler, SequentialCoroScheduler,
};

struct Types;

impl PipelineTypes for Types {
    type Batch = i64;
    type Error = String;
    type Context = ();
}

impl ScheduleTypes for Types {
    fn from_schedule_error(error: ScheduleError) -> String {
        error.to_string()
    }
}

type Out = BpResult<OpOutput<i64>, Types>;
type SharedScheduler = Arc<dyn Scheduler<Types> + Send + Sync>;

/// The error injected failures return.
const BOOM: &str = "boom";

fn seeds(default: u64) -> u64 {
    std::env::var("BP_RANDOMIZED_SEEDS")
        .ok()
        .and_then(|seeds| seeds.parse().ok())
        .unwrap_or(default)
}

fn schedulers() -> Vec<(&'static str, SharedScheduler)> {
    vec![
        (
            "naive",
            Arc::new(NaiveParallelScheduler::<Types>::default()),
        ),
        (
            "async_dual_pool",
            Arc::new(AsyncDualPoolScheduler::<Types>::new(3, 2)),
        ),
        (
            "parallel_coro",
            Arc::new(ParallelCoroScheduler::<Types>::with_max_workers(3)),
        ),
        (
            "sequential_coro",
            Arc::new(SequentialCoroScheduler::<Types>::default()),
        ),
    ]
}

/// xorshift64*.
#[derive(Clone)]
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }

    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
}

/// Resumes resumers from another thread, in order, sometimes after a short pause.
struct Resumers {
    queue: Mutex<(VecDeque<SharedResumer>, bool)>,
    ready: Condvar,
}

impl Resumers {
    fn start() -> Arc<Self> {
        let resumers = Arc::new(Self {
            queue: Mutex::new((VecDeque::new(), false)),
            ready: Condvar::new(),
        });
        let worker = Arc::clone(&resumers);
        thread::spawn(move || {
            let mut rng = Rng::new(99);
            loop {
                let resumer = {
                    let mut queue = worker.queue.lock().unwrap();
                    loop {
                        if let Some(resumer) = queue.0.pop_front() {
                            break resumer;
                        }
                        if queue.1 {
                            return;
                        }
                        queue = worker.ready.wait(queue).unwrap();
                    }
                };
                if rng.below(3) == 0 {
                    thread::sleep(Duration::from_micros(rng.below(50)));
                }
                resumer.resume();
            }
        });
        resumers
    }

    /// Resumes `resumer` now (before the operator returns it) or later.
    fn resume(&self, resumer: &SharedResumer, rng: &mut Rng) {
        if rng.below(4) == 0 {
            resumer.resume();
        } else {
            self.queue.lock().unwrap().0.push_back(Arc::clone(resumer));
            self.ready.notify_one();
        }
    }

    fn stop(&self) {
        self.queue.lock().unwrap().1 = true;
        self.ready.notify_one();
    }
}

/// Runs a pipeline on another thread; `None` if it does not return in time.
fn run_with_timeout(
    scheduler: &SharedScheduler,
    exec: PipelineExec<Types>,
    token: &CancellationToken,
) -> Option<BpResult<TaskStatus, Types>> {
    let (tx, rx) = std::sync::mpsc::channel();
    let (scheduler, token) = (Arc::clone(scheduler), token.clone());
    thread::spawn(move || {
        let ctx = scheduler.make_task_context(());
        let _ = tx.send(run_pipeline_with(&*scheduler, &exec, &ctx, &token));
    });
    match rx.recv_timeout(Duration::from_secs(20)) {
        Ok(result) => Some(result),
        Err(RecvTimeoutError::Timeout) => None,
        Err(RecvTimeoutError::Disconnected) => panic!("run_pipeline_with panicked"),
    }
}

/// Cancels `token` after `delay` on another thread.
fn cancel_after(token: &CancellationToken, delay: Duration) -> thread::JoinHandle<()> {
    let token = token.clone();
    thread::spawn(move || {
        thread::sleep(delay);
        token.cancel();
    })
}

fn report(failures: &[String]) {
    assert!(
        failures.is_empty(),
        "{} failing runs; the first ones:\n{}",
        failures.len(),
        failures
            .iter()
            .take(10)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    );
}

// ---------------------------------------------------------------------------------
// Random topologies against the per-lane operator contract.
// ---------------------------------------------------------------------------------

/// What every operator of one run reports to.
struct Book {
    violations: Mutex<Vec<String>>,
    /// Sum of the rows the sources produced and the sink received.
    produced: AtomicI64,
    received: AtomicI64,
    returned: AtomicBool,
    /// The operator call that fails (counting down), or never if negative.
    countdown: AtomicI64,
    resumers: Arc<Resumers>,
}

impl Book {
    fn violate(&self, violation: String) {
        let mut violations = self.violations.lock().unwrap();
        if violations.len() < 20 {
            violations.push(violation);
        }
    }

    /// Called first by every operator call: checks the run is still on, and fails the
    /// call the countdown picked.
    fn enter(&self, who: &str) -> Result<(), String> {
        if self.returned.load(Ordering::SeqCst) {
            self.violate(format!("{who} called after run_pipeline_with returned"));
        }
        if self.countdown.fetch_sub(1, Ordering::SeqCst) == 1 {
            return Err(BOOM.to_string());
        }
        Ok(())
    }
}

/// Output a pipe owes on a lane: it is re-entered with `None` for it.
enum Pending {
    Emit(i64),
    Blocked(i64, SharedResumer),
    YieldBack(i64),
}

enum DrainPending {
    YieldBack,
    Blocked(SharedResumer),
}

struct PipeLane {
    pending: Option<Pending>,
    /// Rows held back for the drain.
    held: Vec<i64>,
    drained: bool,
    drain_pending: Option<DrainPending>,
    rng: Rng,
}

/// State of one pipe that outlives the run, for the checks after it.
struct PipeState {
    lanes: Vec<Mutex<PipeLane>>,
    has_drain: bool,
    implicit_started: AtomicBool,
    used: AtomicBool,
}

struct FuzzPipe {
    name: String,
    state: Arc<PipeState>,
    implicit: Option<SharedSourceOp<Types>>,
    book: Arc<Book>,
}

impl PipeOperator<Types> for FuzzPipe {
    fn name(&self) -> &str {
        &self.name
    }

    fn pipe(&self, ctx: &TaskContext<Types>, lane: ThreadId, input: Option<i64>) -> Out {
        self.book.enter(&self.name)?;
        let name = &self.name;
        if self.state.implicit_started.load(Ordering::SeqCst) {
            self.book
                .violate(format!("{name}: pipe() after its implicit source started"));
        }
        let mut st = self.state.lanes[lane].lock().unwrap();
        if st.drained {
            self.book
                .violate(format!("{name} lane {lane}: pipe() after drain"));
        }
        match (input, st.pending.take()) {
            (Some(_), Some(pending)) => {
                self.book
                    .violate(format!("{name} lane {lane}: fed while output is pending"));
                st.pending = Some(pending);
                Ok(OpOutput::PipeSinkNeedsMore)
            }
            (None, None) => {
                self.book.violate(format!(
                    "{name} lane {lane}: re-entered without pending output"
                ));
                Ok(OpOutput::PipeSinkNeedsMore)
            }
            (None, Some(Pending::Emit(row))) => Ok(OpOutput::PipeEven(row)),
            (None, Some(Pending::YieldBack(row))) => {
                st.pending = Some(Pending::Emit(row));
                Ok(OpOutput::PipeYieldBack)
            }
            (None, Some(Pending::Blocked(row, resumer))) => {
                if !resumer.is_resumed() {
                    self.book
                        .violate(format!("{name} lane {lane}: re-entered before resume"));
                }
                Ok(OpOutput::PipeEven(row))
            }
            (Some(row), None) => match st.rng.below(10) {
                4 if self.state.has_drain => {
                    st.held.push(row);
                    Ok(OpOutput::PipeSinkNeedsMore)
                }
                5 => {
                    let half = row / 2;
                    st.pending = Some(Pending::Emit(row - half));
                    Ok(OpOutput::SourcePipeHasMore(half))
                }
                6 => {
                    let resumer = ctx.make_resumer()?;
                    self.book.resumers.resume(&resumer, &mut st.rng);
                    st.pending = Some(Pending::Blocked(row, Arc::clone(&resumer)));
                    Ok(OpOutput::Blocked(resumer))
                }
                7 => {
                    st.pending = Some(Pending::YieldBack(row));
                    Ok(OpOutput::PipeYield)
                }
                _ => Ok(OpOutput::PipeEven(row)),
            },
        }
    }

    fn has_drain(&self) -> bool {
        self.state.has_drain
    }

    fn drain(&self, ctx: &TaskContext<Types>, lane: ThreadId) -> Out {
        self.book.enter(&self.name)?;
        let name = &self.name;
        let mut st = self.state.lanes[lane].lock().unwrap();
        if st.drained {
            self.book
                .violate(format!("{name} lane {lane}: drained twice"));
            return Ok(OpOutput::Finished(None));
        }
        if st.pending.is_some() {
            self.book
                .violate(format!("{name} lane {lane}: drained with output pending"));
        }
        match st.drain_pending.take() {
            Some(DrainPending::YieldBack) => return Ok(OpOutput::PipeYieldBack),
            Some(DrainPending::Blocked(resumer)) if !resumer.is_resumed() => {
                self.book.violate(format!(
                    "{name} lane {lane}: drain re-entered before resume"
                ));
            }
            _ => {}
        }
        match st.rng.below(6) {
            0 => {
                st.drain_pending = Some(DrainPending::YieldBack);
                Ok(OpOutput::PipeYield)
            }
            1 => {
                let resumer = ctx.make_resumer()?;
                self.book.resumers.resume(&resumer, &mut st.rng);
                st.drain_pending = Some(DrainPending::Blocked(Arc::clone(&resumer)));
                Ok(OpOutput::Blocked(resumer))
            }
            _ => match st.held.pop() {
                Some(row) if st.held.is_empty() && st.rng.below(2) == 0 => {
                    st.drained = true;
                    Ok(OpOutput::Finished(Some(row)))
                }
                Some(row) => Ok(OpOutput::SourcePipeHasMore(row)),
                None => {
                    st.drained = true;
                    Ok(OpOutput::Finished(None))
                }
            },
        }
    }

    fn implicit_source(&self) -> Option<SharedSourceOp<Types>> {
        self.implicit.clone()
    }
}

struct SourceLane {
    produced: usize,
    finished: bool,
    blocked: Option<SharedResumer>,
    rng: Rng,
}

struct FuzzSource {
    name: String,
    rows: usize,
    lanes: Vec<Mutex<SourceLane>>,
    /// The pipe this source is the implicit source of, if any.
    parent: Option<Arc<PipeState>>,
    called: AtomicBool,
    book: Arc<Book>,
}

impl FuzzSource {
    /// An implicit source starts once its pipe has been drained on every lane.
    fn check_parent(&self) {
        let Some(parent) = &self.parent else { return };
        if self.called.swap(true, Ordering::SeqCst) {
            return;
        }
        parent.implicit_started.store(true, Ordering::SeqCst);
        for (lane, state) in parent.lanes.iter().enumerate() {
            let state = state.lock().unwrap();
            if parent.has_drain && !state.drained {
                self.book.violate(format!(
                    "{}: started before its pipe was drained on lane {lane}",
                    self.name
                ));
            }
            if state.pending.is_some() {
                self.book.violate(format!(
                    "{}: started while its pipe has output pending on lane {lane}",
                    self.name
                ));
            }
        }
    }
}

impl SourceOperator<Types> for FuzzSource {
    fn name(&self) -> &str {
        &self.name
    }

    fn source(&self, ctx: &TaskContext<Types>, lane: ThreadId) -> Out {
        self.book.enter(&self.name)?;
        self.check_parent();
        let name = &self.name;
        let mut st = self.lanes[lane].lock().unwrap();
        if st.finished {
            self.book
                .violate(format!("{name} lane {lane}: called after Finished"));
            return Ok(OpOutput::Finished(None));
        }
        if let Some(resumer) = st.blocked.take() {
            if !resumer.is_resumed() {
                self.book
                    .violate(format!("{name} lane {lane}: re-entered before resume"));
            }
        }
        if st.produced >= self.rows {
            st.finished = true;
            return Ok(OpOutput::Finished(None));
        }
        if st.rng.below(8) == 0 {
            let resumer = ctx.make_resumer()?;
            self.book.resumers.resume(&resumer, &mut st.rng);
            st.blocked = Some(Arc::clone(&resumer));
            return Ok(OpOutput::Blocked(resumer));
        }
        let row = 1 + st.rng.below(1000) as i64;
        self.book.produced.fetch_add(row, Ordering::SeqCst);
        st.produced += 1;
        if st.produced == self.rows && st.rng.below(2) == 0 {
            st.finished = true;
            return Ok(OpOutput::Finished(Some(row)));
        }
        Ok(OpOutput::SourcePipeHasMore(row))
    }
}

struct SinkLane {
    /// `Blocked` returned and not yet followed by the re-entry it calls for.
    owed_reentries: usize,
    rng: Rng,
}

struct FuzzSink {
    lanes: Vec<Mutex<SinkLane>>,
    book: Arc<Book>,
}

impl SinkOperator<Types> for FuzzSink {
    fn name(&self) -> &str {
        "FuzzSink"
    }

    fn sink(&self, ctx: &TaskContext<Types>, lane: ThreadId, input: Option<i64>) -> Out {
        self.book.enter("FuzzSink")?;
        let mut st = self.lanes[lane].lock().unwrap();
        match input {
            None if st.owed_reentries == 0 => {
                self.book.violate(format!(
                    "sink lane {lane}: re-entered without having blocked"
                ));
                Ok(OpOutput::PipeSinkNeedsMore)
            }
            None => {
                st.owed_reentries -= 1;
                Ok(OpOutput::PipeSinkNeedsMore)
            }
            Some(row) => {
                self.book.received.fetch_add(row, Ordering::SeqCst);
                if st.rng.below(8) == 0 {
                    let resumer = ctx.make_resumer()?;
                    self.book.resumers.resume(&resumer, &mut st.rng);
                    st.owed_reentries += 1;
                    Ok(OpOutput::Blocked(resumer))
                } else {
                    Ok(OpOutput::PipeSinkNeedsMore)
                }
            }
        }
    }
}

struct RandomPipeline {
    pipeline: Pipeline<Types>,
    book: Arc<Book>,
    pipes: Vec<Arc<PipeState>>,
    sources: Vec<Arc<FuzzSource>>,
    description: String,
}

/// A random pipeline. Pipe `i` is followed by pipe `next[i] > i` or by the sink, so
/// channels that share a pipe share every pipe after it, as `compile` requires.
fn random_pipeline(
    seed: u64,
    dop: usize,
    countdown: i64,
    resumers: &Arc<Resumers>,
) -> RandomPipeline {
    let mut rng = Rng::new(seed);
    let book = Arc::new(Book {
        violations: Mutex::new(Vec::new()),
        produced: AtomicI64::new(0),
        received: AtomicI64::new(0),
        returned: AtomicBool::new(false),
        countdown: AtomicI64::new(countdown),
        resumers: Arc::clone(resumers),
    });
    let mut sources = Vec::new();
    let source = |name: String, parent: Option<Arc<PipeState>>, rng: &mut Rng| {
        let rows = rng.below(40) as usize;
        Arc::new(FuzzSource {
            name,
            rows,
            lanes: (0..dop)
                .map(|lane| {
                    Mutex::new(SourceLane {
                        produced: 0,
                        finished: false,
                        blocked: None,
                        rng: Rng::new(rng.next() ^ lane as u64),
                    })
                })
                .collect(),
            parent,
            called: AtomicBool::new(false),
            book: Arc::clone(&book),
        })
    };

    let num_pipes = rng.below(7) as usize;
    let next: Vec<Option<usize>> = (0..num_pipes)
        .map(|i| {
            (i + 1 < num_pipes && rng.below(3) != 0)
                .then(|| i + 1 + rng.below((num_pipes - i - 1) as u64) as usize)
        })
        .collect();
    let mut states = Vec::new();
    let mut pipes: Vec<SharedPipeOp<Types>> = Vec::new();
    let mut description = String::new();
    for (i, next) in next.iter().enumerate() {
        let state = Arc::new(PipeState {
            lanes: (0..dop)
                .map(|lane| {
                    Mutex::new(PipeLane {
                        pending: None,
                        held: Vec::new(),
                        drained: false,
                        drain_pending: None,
                        rng: Rng::new(rng.next() ^ ((lane as u64) << 8)),
                    })
                })
                .collect(),
            has_drain: rng.below(2) == 0,
            implicit_started: AtomicBool::new(false),
            used: AtomicBool::new(false),
        });
        let implicit = (rng.below(3) == 0).then(|| {
            let implicit = source(format!("I{i}"), Some(Arc::clone(&state)), &mut rng);
            sources.push(Arc::clone(&implicit));
            implicit as SharedSourceOp<Types>
        });
        description += &format!(
            "P{i}(next={next:?}, drain={}, implicit={}) ",
            state.has_drain,
            implicit.is_some()
        );
        pipes.push(Arc::new(FuzzPipe {
            name: format!("P{i}"),
            state: Arc::clone(&state),
            implicit,
            book: Arc::clone(&book),
        }));
        states.push(state);
    }

    let mut channels = Vec::new();
    for c in 0..1 + rng.below(4) as usize {
        let channel_source = source(format!("S{c}"), None, &mut rng);
        sources.push(Arc::clone(&channel_source));
        let mut path = Vec::new();
        if num_pipes > 0 && rng.below(5) != 0 {
            let mut at = Some(rng.below(num_pipes as u64) as usize);
            while let Some(i) = at {
                states[i].used.store(true, Ordering::SeqCst);
                path.push(Arc::clone(&pipes[i]));
                at = next[i];
            }
        }
        description += &format!(
            "C{c}=[{}] ",
            path.iter()
                .map(|pipe| pipe.name().to_string())
                .collect::<Vec<_>>()
                .join(",")
        );
        channels.push(PipelineChannel::new(channel_source, path));
    }
    let sink = Arc::new(FuzzSink {
        lanes: (0..dop)
            .map(|lane| {
                Mutex::new(SinkLane {
                    owed_reentries: 0,
                    rng: Rng::new(seed ^ 77 ^ lane as u64),
                })
            })
            .collect(),
        book: Arc::clone(&book),
    });
    RandomPipeline {
        pipeline: Pipeline::new("random", channels, sink),
        book,
        pipes: states,
        sources,
        description,
    }
}

#[derive(Clone, Copy, Debug)]
enum Mode {
    Plain,
    /// An operator call fails.
    Fail,
    /// The token is cancelled at a random time.
    Cancel,
}

/// Runs one random pipeline; returns what went wrong, if anything.
fn check_random_pipeline(
    scheduler: &SharedScheduler,
    seed: u64,
    mode: Mode,
    resumers: &Arc<Resumers>,
) -> Vec<String> {
    let mut rng = Rng::new(seed ^ 0xAB_CDEF);
    let dop = 1 + rng.below(4) as usize;
    let countdown = match mode {
        Mode::Fail => 1 + rng.below(400) as i64,
        _ => -1,
    };
    let random = random_pipeline(seed, dop, countdown, resumers);
    let exec = match compile(&random.pipeline, dop) {
        Ok(exec) => exec,
        Err(error) => return vec![format!("compile rejected a valid pipeline: {error}")],
    };
    let token = CancellationToken::new();
    let canceller = matches!(mode, Mode::Cancel)
        .then(|| cancel_after(&token, Duration::from_micros(rng.below(3000))));
    let Some(result) = run_with_timeout(scheduler, exec, &token) else {
        return vec!["run_pipeline_with hung".to_string()];
    };
    random.book.returned.store(true, Ordering::SeqCst);
    if let Some(canceller) = canceller {
        canceller.join().unwrap();
    }
    // Give a step that runs too late the time to show up.
    thread::sleep(Duration::from_millis(1));

    let mut problems = random.book.violations.lock().unwrap().clone();
    match (&result, mode) {
        (Ok(TaskStatus::Finished), _) => {
            let produced = random.book.produced.load(Ordering::SeqCst);
            let received = random.book.received.load(Ordering::SeqCst);
            if produced != received {
                problems.push(format!(
                    "the sources produced {produced}, the sink received {received}"
                ));
            }
            for (i, pipe) in random.pipes.iter().enumerate() {
                if pipe.used.load(Ordering::SeqCst) && pipe.has_drain {
                    for (lane, state) in pipe.lanes.iter().enumerate() {
                        if !state.lock().unwrap().drained {
                            problems.push(format!("P{i} lane {lane}: never drained"));
                        }
                    }
                }
            }
            for source in &random.sources {
                let used = source
                    .parent
                    .as_ref()
                    .is_none_or(|parent| parent.used.load(Ordering::SeqCst));
                for (lane, state) in source.lanes.iter().enumerate() {
                    if used && !state.lock().unwrap().finished {
                        problems.push(format!("{} lane {lane}: never finished", source.name));
                    }
                }
            }
        }
        (Err(error), Mode::Fail) if error == BOOM => {}
        (Ok(TaskStatus::Cancelled), Mode::Cancel) => {}
        (other, _) => problems.push(format!("unexpected result {other:?}")),
    }
    if !problems.is_empty() {
        problems.insert(0, format!("dop={dop} topology: {}", random.description));
    }
    problems
}

#[test]
fn random_pipelines_keep_the_operator_contract() {
    let resumers = Resumers::start();
    let schedulers = schedulers();
    let mut failures = Vec::new();
    for seed in 0..seeds(100) {
        for (name, scheduler) in &schedulers {
            for mode in [Mode::Plain, Mode::Fail, Mode::Cancel] {
                let problems = check_random_pipeline(scheduler, seed, mode, &resumers);
                if !problems.is_empty() {
                    failures.push(format!(
                        "{name} seed={seed} {mode:?}:\n  {}",
                        problems.join("\n  ")
                    ));
                }
            }
        }
    }
    resumers.stop();
    report(&failures);
}

// ---------------------------------------------------------------------------------
// run_pipeline_with: frontends, backends that feed their sources, failures, cancels.
// ---------------------------------------------------------------------------------

/// What every component of one run reports to.
struct Run {
    /// The component that fails (see `FAIL_POINTS`), or 0.
    fail_point: u64,
    returned: AtomicBool,
    late_calls: AtomicUsize,
    produced: AtomicI64,
    received: AtomicI64,
    sink_done: AtomicBool,
    sink_backend_waiter: Mutex<Option<SharedResumer>>,
}

/// 0: nothing fails. `10 * s + k`: source `s`'s `source()` (k = 1), frontend (2) or
/// backend (3); source 3 is the implicit source. 901: the pipe; 902: the sink;
/// 903: the sink's frontend; 904: the sink's backend.
const FAIL_POINTS: [u64; 14] = [0, 11, 12, 13, 21, 22, 23, 31, 32, 33, 901, 902, 903, 904];

impl Run {
    fn enter(&self, point: u64) -> Result<(), String> {
        if self.returned.load(Ordering::SeqCst) {
            self.late_calls.fetch_add(1, Ordering::SeqCst);
        }
        if self.fail_point == point {
            Err(BOOM.to_string())
        } else {
            Ok(())
        }
    }
}

struct Feed {
    rows: VecDeque<i64>,
    done: bool,
    waiters: Vec<SharedResumer>,
}

/// A source whose backend fetches its rows, three at a time, and whose frontend runs a
/// few steps on two task instances.
struct FedSource {
    name: &'static str,
    point: u64,
    feed: Arc<Mutex<Feed>>,
    to_fetch: Vec<i64>,
    run: Arc<Run>,
}

impl SourceOperator<Types> for FedSource {
    fn name(&self) -> &str {
        self.name
    }

    fn source(&self, ctx: &TaskContext<Types>, _: ThreadId) -> Out {
        self.run.enter(self.point * 10 + 1)?;
        let mut feed = self.feed.lock().unwrap();
        if let Some(row) = feed.rows.pop_front() {
            return Ok(OpOutput::SourcePipeHasMore(row));
        }
        if feed.done {
            return Ok(OpOutput::Finished(None));
        }
        let resumer = ctx.make_resumer()?;
        feed.waiters.push(Arc::clone(&resumer));
        Ok(OpOutput::Blocked(resumer))
    }

    fn frontend(&self) -> Vec<TaskGroup<Types>> {
        let run = Arc::clone(&self.run);
        let point = self.point * 10 + 2;
        let steps: Vec<AtomicUsize> = (0..2).map(|_| AtomicUsize::new(0)).collect();
        let task = Task::new("frontend", move |_, task_id| {
            run.enter(point)?;
            Ok(if steps[task_id].fetch_add(1, Ordering::SeqCst) < 5 {
                TaskStatus::Continue
            } else {
                TaskStatus::Finished
            })
        });
        vec![TaskGroup::new("frontend", task, 2)]
    }

    fn backend(&self) -> Option<TaskGroup<Types>> {
        let feed = Arc::clone(&self.feed);
        let to_fetch = Mutex::new(self.to_fetch.clone());
        let run = Arc::clone(&self.run);
        let point = self.point * 10 + 3;
        let task = Task::with_hint(
            "fetch",
            move |_, _| {
                run.enter(point)?;
                thread::sleep(Duration::from_micros(30));
                let mut to_fetch = to_fetch.lock().unwrap();
                let mut feed = feed.lock().unwrap();
                for _ in 0..3 {
                    if let Some(row) = to_fetch.pop() {
                        feed.rows.push_back(row);
                    }
                }
                feed.done = to_fetch.is_empty();
                let waiters = std::mem::take(&mut feed.waiters);
                drop(feed);
                for waiter in waiters {
                    waiter.resume();
                }
                Ok(if to_fetch.is_empty() {
                    TaskStatus::Finished
                } else {
                    TaskStatus::Continue
                })
            },
            TaskHint::io(),
        );
        Some(TaskGroup::new("fetch", task, 1))
    }
}

/// Passes odd rows on and holds even ones back for its drain; its implicit source has
/// a backend of its own.
struct Splitter {
    held: Vec<Mutex<Vec<i64>>>,
    implicit: SharedSourceOp<Types>,
    run: Arc<Run>,
}

impl PipeOperator<Types> for Splitter {
    fn name(&self) -> &str {
        "Splitter"
    }

    fn pipe(&self, _: &TaskContext<Types>, lane: ThreadId, input: Option<i64>) -> Out {
        self.run.enter(901)?;
        match input {
            Some(row) if row % 2 == 0 => {
                self.held[lane].lock().unwrap().push(row);
                Ok(OpOutput::PipeSinkNeedsMore)
            }
            Some(row) => Ok(OpOutput::PipeEven(row)),
            None => Ok(OpOutput::PipeSinkNeedsMore),
        }
    }

    fn has_drain(&self) -> bool {
        true
    }

    fn drain(&self, _: &TaskContext<Types>, lane: ThreadId) -> Out {
        Ok(match self.held[lane].lock().unwrap().pop() {
            Some(row) => OpOutput::SourcePipeHasMore(row),
            None => OpOutput::Finished(None),
        })
    }

    fn implicit_source(&self) -> Option<SharedSourceOp<Types>> {
        Some(Arc::clone(&self.implicit))
    }
}

/// Sums rows. Its backend runs until its frontend (which runs last) says the plan is
/// done.
struct SummingSink {
    run: Arc<Run>,
}

impl SinkOperator<Types> for SummingSink {
    fn name(&self) -> &str {
        "SummingSink"
    }

    fn sink(&self, _: &TaskContext<Types>, _: ThreadId, input: Option<i64>) -> Out {
        self.run.enter(902)?;
        self.run
            .received
            .fetch_add(input.unwrap_or(0), Ordering::SeqCst);
        Ok(OpOutput::PipeSinkNeedsMore)
    }

    fn frontend(&self) -> Vec<TaskGroup<Types>> {
        let run = Arc::clone(&self.run);
        let task = Task::new("sink frontend", move |_, _| {
            run.enter(903)?;
            run.sink_done.store(true, Ordering::SeqCst);
            if let Some(waiter) = run.sink_backend_waiter.lock().unwrap().take() {
                waiter.resume();
            }
            Ok(TaskStatus::Finished)
        });
        vec![TaskGroup::new("sink frontend", task, 1)]
    }

    fn backend(&self) -> Option<TaskGroup<Types>> {
        let run = Arc::clone(&self.run);
        let task = Task::with_hint(
            "sink backend",
            move |ctx: &TaskContext<Types>, _| {
                run.enter(904)?;
                let mut waiter = run.sink_backend_waiter.lock().unwrap();
                if run.sink_done.load(Ordering::SeqCst) {
                    return Ok(TaskStatus::Finished);
                }
                let resumer = ctx.make_resumer()?;
                *waiter = Some(Arc::clone(&resumer));
                Ok(TaskStatus::Blocked(ctx.make_awaiter(vec![resumer])?))
            },
            TaskHint::io(),
        );
        Some(TaskGroup::new("sink backend", task, 1))
    }
}

fn check_driver_run(scheduler: &SharedScheduler, seed: u64, cancel: bool) -> Vec<String> {
    let mut rng = Rng::new(seed * 7 + cancel as u64);
    let fail_point = FAIL_POINTS[rng.below(FAIL_POINTS.len() as u64) as usize];
    let run = Arc::new(Run {
        fail_point,
        returned: AtomicBool::new(false),
        late_calls: AtomicUsize::new(0),
        produced: AtomicI64::new(0),
        received: AtomicI64::new(0),
        sink_done: AtomicBool::new(false),
        sink_backend_waiter: Mutex::new(None),
    });
    let dop = 1 + rng.below(3) as usize;
    let mut fed_source = |name: &'static str, point: u64| {
        let to_fetch: Vec<i64> = (0..rng.below(30))
            .map(|_| {
                let row = 1 + rng.below(100) as i64;
                run.produced.fetch_add(row, Ordering::SeqCst);
                row
            })
            .collect();
        Arc::new(FedSource {
            name,
            point,
            feed: Arc::new(Mutex::new(Feed {
                rows: VecDeque::new(),
                done: false,
                waiters: Vec::new(),
            })),
            to_fetch,
            run: Arc::clone(&run),
        })
    };
    let implicit = fed_source("implicit", 3);
    let splitter: SharedPipeOp<Types> = Arc::new(Splitter {
        held: (0..dop).map(|_| Mutex::new(Vec::new())).collect(),
        implicit,
        run: Arc::clone(&run),
    });
    let pipeline = Pipeline::<Types>::new(
        "fed",
        vec![
            PipelineChannel::new(fed_source("s1", 1), vec![Arc::clone(&splitter)]),
            PipelineChannel::new(fed_source("s2", 2), vec![splitter]),
        ],
        Arc::new(SummingSink {
            run: Arc::clone(&run),
        }),
    );
    let exec = compile(&pipeline, dop).expect("valid pipeline");
    let token = CancellationToken::new();
    let canceller = cancel.then(|| cancel_after(&token, Duration::from_micros(rng.below(2000))));
    let Some(result) = run_with_timeout(scheduler, exec, &token) else {
        return vec![format!("run_pipeline_with hung (fail point {fail_point})")];
    };
    run.returned.store(true, Ordering::SeqCst);
    if let Some(canceller) = canceller {
        canceller.join().unwrap();
    }
    thread::sleep(Duration::from_micros(300));

    let mut problems = Vec::new();
    if run.late_calls.load(Ordering::SeqCst) > 0 {
        problems.push("a component ran after run_pipeline_with returned".to_string());
    }
    match &result {
        Ok(TaskStatus::Finished) => {
            // Every component but the pipe and the sink (which see rows only if there
            // are any) runs in a successful plan, so its failure cannot go unseen.
            if ![0, 901, 902].contains(&fail_point) {
                problems.push(format!("finished although fail point {fail_point} failed"));
            }
            let produced = run.produced.load(Ordering::SeqCst);
            let received = run.received.load(Ordering::SeqCst);
            if produced != received {
                problems.push(format!(
                    "the backends fetched {produced}, the sink received {received}"
                ));
            }
        }
        Err(error) if error == BOOM && fail_point != 0 => {}
        Ok(TaskStatus::Cancelled) if cancel => {}
        other => problems.push(format!(
            "unexpected result {other:?} (fail point {fail_point})"
        )),
    }
    if !problems.is_empty() {
        problems.insert(0, format!("dop={dop} fail point={fail_point}"));
    }
    problems
}

#[test]
fn run_pipeline_survives_random_failures_and_cancels() {
    let schedulers = schedulers();
    let mut failures = Vec::new();
    for seed in 0..seeds(100) {
        for (name, scheduler) in &schedulers {
            for cancel in [false, true] {
                let problems = check_driver_run(scheduler, seed, cancel);
                if !problems.is_empty() {
                    failures.push(format!(
                        "{name} seed={seed} cancel={cancel}:\n  {}",
                        problems.join("\n  ")
                    ));
                }
            }
        }
    }
    report(&failures);
}
