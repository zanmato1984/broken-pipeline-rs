//! Behavioral guarantees of the schedulers, independent of Apache Arrow.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use broken_pipeline::{
    compile, BpResult, Continuation, OpOutput, PipeOperator, Pipeline, PipelineChannel,
    PipelineTypes, SharedAwaiter, SharedResumer, SharedSourceOp, SinkOperator, SourceOperator,
    Task, TaskContext, TaskGroup, TaskHint, TaskStatus, ThreadId,
};
use broken_pipeline_schedule::detail::{
    CallbackResumer, ConditionalAwaiter, CoroAwaiter, CoroResumer, FutureAwaiter,
    SingleThreadAwaiter, SingleThreadResumer,
};
use broken_pipeline_schedule::{
    run_pipeline, run_pipeline_with, AsyncDualPoolScheduler, CancellationToken,
    NaiveParallelScheduler, ParallelCoroScheduler, ScheduleError, ScheduleTypes, Scheduler,
    SequentialCoroScheduler, TaskGroupHandle,
};

struct Types;

impl PipelineTypes for Types {
    type Batch = i64;
    type Error = String;
    type Context = ();
}

impl ScheduleTypes for Types {
    fn from_schedule_error(error: ScheduleError) -> Self::Error {
        error.to_string()
    }
}

type Result<T> = BpResult<T, Types>;

/// Test harness over [`Scheduler`] that also says whether a scheduler is parallel.
trait Harness: Send + Sync + 'static {
    fn ctx(&self) -> TaskContext<Types>;
    fn schedule(&self, group: TaskGroup<Types>, ctx: TaskContext<Types>) -> TaskGroupHandle<Types>;
    /// Whether different task instances of a group can run at the same time.
    fn parallel(&self) -> bool;
    fn as_scheduler(&self) -> &dyn Scheduler<Types>;

    fn run(&self, group: TaskGroup<Types>) -> Result<TaskStatus> {
        let handle = self.schedule(group, self.ctx());
        handle.wait()
    }
}

macro_rules! impl_scheduler {
    ($ty:ty, $parallel:expr) => {
        impl Harness for $ty {
            fn ctx(&self) -> TaskContext<Types> {
                Scheduler::make_task_context(self, ())
            }
            fn schedule(
                &self,
                group: TaskGroup<Types>,
                ctx: TaskContext<Types>,
            ) -> TaskGroupHandle<Types> {
                self.schedule_task_group(group, ctx)
            }
            fn parallel(&self) -> bool {
                $parallel
            }
            fn as_scheduler(&self) -> &dyn Scheduler<Types> {
                self
            }
        }
    };
}

impl_scheduler!(NaiveParallelScheduler<Types>, true);
impl_scheduler!(AsyncDualPoolScheduler<Types>, true);
impl_scheduler!(ParallelCoroScheduler<Types>, true);
impl_scheduler!(SequentialCoroScheduler<Types>, false);

fn all_schedulers() -> Vec<(&'static str, Box<dyn Harness>)> {
    vec![
        (
            "naive",
            Box::new(NaiveParallelScheduler::<Types>::default()),
        ),
        (
            "async_dual_pool",
            Box::new(AsyncDualPoolScheduler::<Types>::new(4, 2)),
        ),
        (
            "parallel_coro",
            // Enough workers for the concurrency tests even on a single-core machine.
            Box::new(ParallelCoroScheduler::<Types>::with_max_workers(4)),
        ),
        (
            "sequential_coro",
            Box::new(SequentialCoroScheduler::<Types>::default()),
        ),
    ]
}

/// Runs `f` on another thread and fails the test instead of hanging forever.
fn with_timeout<R: Send + 'static>(name: &str, f: impl FnOnce() -> R + Send + 'static) -> R {
    let (tx, rx) = std::sync::mpsc::channel();
    let name = name.to_string();
    thread::spawn(move || {
        let _ = tx.send(f());
    });
    match rx.recv_timeout(Duration::from_secs(20)) {
        Ok(result) => result,
        Err(RecvTimeoutError::Timeout) => panic!("{name}: timed out (scheduler hang)"),
        Err(RecvTimeoutError::Disconnected) => panic!("{name}: panicked (see above)"),
    }
}

fn current_thread_name() -> String {
    thread::current().name().unwrap_or("<unnamed>").to_string()
}

/// Tracks how many task instances are inside a step at once.
#[derive(Default)]
struct Occupancy {
    inside: AtomicUsize,
    peak: AtomicUsize,
}

impl Occupancy {
    /// Enters, waits (bounded by `deadline`) until `target` instances are inside, then
    /// leaves.
    fn rendezvous(&self, target: usize, deadline: Instant) {
        let now = self.inside.fetch_add(1, Ordering::SeqCst) + 1;
        self.peak.fetch_max(now, Ordering::SeqCst);
        while self.peak.load(Ordering::SeqCst) < target && Instant::now() < deadline {
            thread::yield_now();
        }
        self.inside.fetch_sub(1, Ordering::SeqCst);
    }
}

#[test]
fn parallel_schedulers_run_task_instances_concurrently() {
    for (name, scheduler) in all_schedulers() {
        if !scheduler.parallel() {
            continue;
        }
        let occupancy = Arc::new(Occupancy::default());
        let deadline = Instant::now() + Duration::from_secs(5);
        let task_occupancy = Arc::clone(&occupancy);
        let task = Task::new("Rendezvous", move |_, _| {
            task_occupancy.rendezvous(2, deadline);
            Ok(TaskStatus::Finished)
        });
        let status = with_timeout(name, move || scheduler.run(TaskGroup::new("G", task, 2)));
        assert!(status.unwrap().is_finished(), "{name}");
        assert_eq!(occupancy.peak.load(Ordering::SeqCst), 2, "{name}");
    }
}

#[test]
fn sequential_scheduler_never_overlaps_steps_and_round_robins_continues() {
    let scheduler = SequentialCoroScheduler::<Types>::default();
    let occupancy = Arc::new(Occupancy::default());
    let released = Arc::new(AtomicBool::new(false));
    let task_occupancy = Arc::clone(&occupancy);
    let task_released = Arc::clone(&released);
    // Task 0 spins with `Continue` until task 1 runs: this only terminates if the
    // scheduler interleaves task instances on its single thread.
    let task = Task::new("Spin", move |_, task_id| {
        task_occupancy.rendezvous(1, Instant::now());
        if task_id == 1 {
            task_released.store(true, Ordering::SeqCst);
            return Ok(TaskStatus::Finished);
        }
        if task_released.load(Ordering::SeqCst) {
            Ok(TaskStatus::Finished)
        } else {
            Ok(TaskStatus::Continue)
        }
    });
    let status = with_timeout("sequential", move || {
        scheduler.run(TaskGroup::new("G", task, 2))
    });
    assert!(status.unwrap().is_finished());
    assert_eq!(occupancy.peak.load(Ordering::SeqCst), 1);
}

#[test]
fn async_dual_pool_routes_by_hint_and_yield() {
    let scheduler = AsyncDualPoolScheduler::<Types>::new(2, 1);
    assert_eq!(scheduler.cpu_threads(), 2);
    assert_eq!(scheduler.io_threads(), 1);

    // CPU-hinted task: step 0 yields, step 1 must run on IO, step 2 back on CPU.
    let threads = Arc::new(Mutex::new(Vec::new()));
    let steps = Arc::new(AtomicUsize::new(0));
    let task_threads = Arc::clone(&threads);
    let task_steps = Arc::clone(&steps);
    let task = Task::new("Yielding", move |_, _| {
        task_threads.lock().unwrap().push(current_thread_name());
        Ok(match task_steps.fetch_add(1, Ordering::SeqCst) {
            0 => TaskStatus::Yield,
            1 => TaskStatus::Continue,
            _ => TaskStatus::Finished,
        })
    });
    let status = scheduler
        .schedule_and_wait(TaskGroup::new("G", task, 1), ())
        .unwrap();
    assert!(status.is_finished());
    let threads = threads.lock().unwrap().clone();
    assert!(threads[0].starts_with("bp-cpu-"), "{threads:?}");
    assert!(threads[1].starts_with("bp-io-"), "{threads:?}");
    assert!(threads[2].starts_with("bp-cpu-"), "{threads:?}");

    // IO-hinted task runs on the IO pool, and so does an IO-hinted continuation.
    let names = Arc::new(Mutex::new(HashSet::new()));
    let task_names = Arc::clone(&names);
    let task = Task::with_hint(
        "Io",
        move |_, _| {
            task_names.lock().unwrap().insert(current_thread_name());
            Ok(TaskStatus::Finished)
        },
        TaskHint::io(),
    );
    let cont_names = Arc::clone(&names);
    let continuation = Continuation::with_hint(
        "IoCont",
        move |_| {
            cont_names.lock().unwrap().insert(current_thread_name());
            Ok(TaskStatus::Finished)
        },
        TaskHint::io(),
    );
    let group = TaskGroup::with_continuation("G", task, 4, continuation);
    assert!(scheduler
        .schedule_and_wait(group, ())
        .unwrap()
        .is_finished());
    let names = names.lock().unwrap().clone();
    assert!(
        names.iter().all(|name| name.starts_with("bp-io-")),
        "{names:?}"
    );
}

#[test]
fn async_dual_pool_bounds_concurrency_by_pool_size() {
    let scheduler = AsyncDualPoolScheduler::<Types>::new(2, 1);
    let occupancy = Arc::new(Occupancy::default());
    let task_occupancy = Arc::clone(&occupancy);
    let task = Task::new("Busy", move |_, _| {
        task_occupancy.rendezvous(usize::MAX, Instant::now() + Duration::from_millis(20));
        Ok(TaskStatus::Finished)
    });
    let status = with_timeout("async_dual_pool", move || {
        scheduler.schedule_and_wait(TaskGroup::new("G", task, 6), ())
    });
    assert!(status.unwrap().is_finished());
    assert_eq!(occupancy.peak.load(Ordering::SeqCst), 2);
}

#[test]
fn blocked_tasks_are_woken_by_resumers_without_polling() {
    for (name, scheduler) in all_schedulers() {
        const TASKS: usize = 8;
        let resumers = Arc::new(Mutex::new(Vec::<SharedResumer>::new()));
        let calls = Arc::new(AtomicUsize::new(0));
        let task_resumers = Arc::clone(&resumers);
        let task_calls = Arc::clone(&calls);
        let blocked = Arc::new(Mutex::new(vec![false; TASKS]));
        let task = Task::new("BlockOnce", move |ctx, task_id| {
            task_calls.fetch_add(1, Ordering::SeqCst);
            let mut blocked = blocked.lock().unwrap();
            if blocked[task_id] {
                return Ok(TaskStatus::Finished);
            }
            blocked[task_id] = true;
            let resumer = ctx.make_resumer()?;
            let awaiter = ctx.make_awaiter(vec![Arc::clone(&resumer)])?;
            task_resumers.lock().unwrap().push(resumer);
            Ok(TaskStatus::Blocked(awaiter))
        });
        let handle = scheduler.schedule(TaskGroup::new("G", task, TASKS), scheduler.ctx());

        let deadline = Instant::now() + Duration::from_secs(10);
        while resumers.lock().unwrap().len() < TASKS {
            assert!(Instant::now() < deadline, "{name}: tasks never blocked");
            thread::sleep(Duration::from_millis(1));
        }
        // Give a polling scheduler the chance to re-run blocked tasks.
        thread::sleep(Duration::from_millis(50));
        assert_eq!(
            calls.load(Ordering::SeqCst),
            TASKS,
            "{name}: blocked task re-run"
        );
        assert!(!handle.is_done(), "{name}");

        for resumer in resumers.lock().unwrap().iter() {
            resumer.resume();
        }
        let status = with_timeout(name, move || handle.wait());
        assert!(status.unwrap().is_finished(), "{name}");
        assert_eq!(calls.load(Ordering::SeqCst), 2 * TASKS, "{name}");
    }
}

#[test]
fn task_error_stops_siblings_and_is_reported() {
    for (name, scheduler) in all_schedulers() {
        let sibling_calls = Arc::new(AtomicUsize::new(0));
        let calls = Arc::clone(&sibling_calls);
        // Siblings would spin forever; the group only completes because the scheduler
        // stops invoking them after task 0 fails.
        let task = Task::new("FailFast", move |_, task_id| {
            if task_id == 0 {
                return Err("boom".to_string());
            }
            calls.fetch_add(1, Ordering::SeqCst);
            thread::yield_now();
            Ok(TaskStatus::Continue)
        });
        let error = with_timeout(name, move || scheduler.run(TaskGroup::new("G", task, 4)))
            .expect_err("error must surface");
        assert_eq!(error, "boom", "{name}");
    }
}

/// Task 1 blocks on a resumer that is never resumed; task 0 fails once it has.
/// `token` is captured so tests can check that the group was freed.
fn error_while_sibling_blocked(token: Arc<()>) -> Task<Types> {
    let sibling_blocked = Arc::new(AtomicBool::new(false));
    let held = Arc::new(Mutex::new(Vec::<SharedResumer>::new()));
    Task::new("ErrorWhileSiblingBlocked", move |ctx, task_id| {
        let _token = &token;
        if task_id == 1 {
            let resumer = ctx.make_resumer()?;
            let awaiter = ctx.make_awaiter(vec![Arc::clone(&resumer)])?;
            held.lock().unwrap().push(resumer);
            sibling_blocked.store(true, Ordering::SeqCst);
            return Ok(TaskStatus::Blocked(awaiter));
        }
        if !sibling_blocked.load(Ordering::SeqCst) {
            thread::yield_now();
            return Ok(TaskStatus::Continue);
        }
        Err("boom".to_string())
    })
}

/// Every task instance blocks on a resumer that is never resumed.
fn block_forever(token: Arc<()>, blocked: Arc<AtomicUsize>) -> Task<Types> {
    let held = Arc::new(Mutex::new(Vec::<SharedResumer>::new()));
    Task::new("BlockForever", move |ctx, _| {
        let _token = &token;
        let resumer = ctx.make_resumer()?;
        let awaiter = ctx.make_awaiter(vec![Arc::clone(&resumer)])?;
        held.lock().unwrap().push(resumer);
        blocked.fetch_add(1, Ordering::SeqCst);
        Ok(TaskStatus::Blocked(awaiter))
    })
}

fn wait_until(name: &str, what: &str, condition: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !condition() {
        assert!(Instant::now() < deadline, "{name}: {what}");
        thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn task_error_wakes_and_cancels_blocked_siblings() {
    for (name, scheduler) in all_schedulers() {
        let task = error_while_sibling_blocked(Arc::new(()));
        let error = with_timeout(name, move || scheduler.run(TaskGroup::new("G", task, 2)))
            .expect_err("error must surface");
        assert_eq!(error, "boom", "{name}");
    }
}

#[test]
fn cancel_wakes_blocked_tasks() {
    for (name, scheduler) in all_schedulers() {
        const TASKS: usize = 3;
        let blocked = Arc::new(AtomicUsize::new(0));
        let task = block_forever(Arc::new(()), Arc::clone(&blocked));
        let handle = scheduler.schedule(TaskGroup::new("G", task, TASKS), scheduler.ctx());
        wait_until(name, "tasks never blocked", || {
            blocked.load(Ordering::SeqCst) == TASKS
        });
        assert!(!handle.is_done(), "{name}");

        handle.cancel();
        let status = with_timeout(name, move || handle.wait());
        assert!(status.unwrap().is_cancelled(), "{name}");
        assert_eq!(blocked.load(Ordering::SeqCst), TASKS, "{name}: task re-run");
    }
}

#[test]
fn cancel_wakes_a_blocked_continuation() {
    for (name, scheduler) in all_schedulers() {
        let blocked = Arc::new(AtomicUsize::new(0));
        let cont_blocked = Arc::clone(&blocked);
        let held = Arc::new(Mutex::new(Vec::<SharedResumer>::new()));
        let continuation = Continuation::new("BlockedCont", move |ctx| {
            let resumer = ctx.make_resumer()?;
            let awaiter = ctx.make_awaiter(vec![Arc::clone(&resumer)])?;
            held.lock().unwrap().push(resumer);
            cont_blocked.fetch_add(1, Ordering::SeqCst);
            Ok(TaskStatus::Blocked(awaiter))
        });
        let task = Task::new("Done", |_, _| Ok(TaskStatus::Finished));
        let group = TaskGroup::with_continuation("G", task, 2, continuation);
        let handle = scheduler.schedule(group, scheduler.ctx());
        wait_until(name, "continuation never blocked", || {
            blocked.load(Ordering::SeqCst) == 1
        });

        handle.cancel();
        let status = with_timeout(name, move || handle.wait());
        assert!(status.unwrap().is_cancelled(), "{name}");
    }
}

// A cancel stops what comes next, not the steps already running. A group whose task
// instances all finish in the steps they were in when it was cancelled finishes, as
// with the C++ schedulers, unless it has a continuation: that is not run once the
// group is cancelled, and the group ends `Cancelled`.
#[test]
fn cancel_while_every_task_instance_finishes_its_running_step() {
    for (name, scheduler) in all_schedulers() {
        for with_continuation in [false, true] {
            // Steps of a sequential group never overlap: one task instance.
            let tasks = if scheduler.parallel() { 2 } else { 1 };
            let (inside, go) = (
                Arc::new(AtomicUsize::new(0)),
                Arc::new(AtomicBool::new(false)),
            );
            let task = {
                let (inside, go) = (Arc::clone(&inside), Arc::clone(&go));
                Task::new("Finishing", move |_, _| {
                    inside.fetch_add(1, Ordering::SeqCst);
                    let deadline = Instant::now() + Duration::from_secs(10);
                    while !go.load(Ordering::SeqCst) && Instant::now() < deadline {
                        thread::yield_now();
                    }
                    Ok(TaskStatus::Finished)
                })
            };
            let continued = Arc::new(AtomicBool::new(false));
            let group = if with_continuation {
                let continued = Arc::clone(&continued);
                let continuation = Continuation::new("Cont", move |_| {
                    continued.store(true, Ordering::SeqCst);
                    Ok(TaskStatus::Finished)
                });
                TaskGroup::with_continuation("G", task, tasks, continuation)
            } else {
                TaskGroup::new("G", task, tasks)
            };
            let handle = scheduler.schedule(group, scheduler.ctx());
            wait_until(name, "steps never started", || {
                inside.load(Ordering::SeqCst) == tasks
            });
            handle.cancel();
            go.store(true, Ordering::SeqCst);
            let status = with_timeout(name, move || handle.wait()).unwrap();
            if with_continuation {
                assert!(status.is_cancelled(), "{name}: {status:?}");
                assert!(
                    !continued.load(Ordering::SeqCst),
                    "{name}: continuation ran"
                );
            } else {
                assert!(status.is_finished(), "{name}: {status:?}");
            }
        }
    }
}

#[test]
fn cancelling_a_completed_group_changes_nothing() {
    for (name, scheduler) in all_schedulers() {
        let task = Task::new("Done", |_, _| Ok(TaskStatus::Finished));
        let handle = scheduler.schedule(TaskGroup::new("G", task, 2), scheduler.ctx());
        wait_until(name, "group never finished", || handle.is_done());
        handle.cancel();
        assert!(handle.wait().unwrap().is_finished(), "{name}");
    }
}

#[test]
fn finished_failed_and_cancelled_groups_are_freed() {
    for (name, scheduler) in all_schedulers() {
        with_timeout(name, move || {
            let token = Arc::new(());

            let task = Task::new("Done", {
                let token = Arc::clone(&token);
                move |_, _| {
                    let _token = &token;
                    Ok(TaskStatus::Finished)
                }
            });
            scheduler.run(TaskGroup::new("G", task, 2)).unwrap();

            let task = error_while_sibling_blocked(Arc::clone(&token));
            assert!(scheduler.run(TaskGroup::new("G", task, 2)).is_err());

            let blocked = Arc::new(AtomicUsize::new(0));
            let task = block_forever(Arc::clone(&token), Arc::clone(&blocked));
            let handle = scheduler.schedule(TaskGroup::new("G", task, 2), scheduler.ctx());
            wait_until(name, "tasks never blocked", || {
                blocked.load(Ordering::SeqCst) == 2
            });
            handle.cancel();
            assert!(handle.wait().unwrap().is_cancelled());

            // Workers may still be dropping their last reference right after completion.
            wait_until(name, "a group was never freed", || {
                Arc::strong_count(&token) == 1
            });
        });
    }
}

#[test]
fn task_panic_is_reported_as_error() {
    for (name, scheduler) in all_schedulers() {
        let task = Task::new("Panicky", |_, task_id| {
            if task_id == 1 {
                panic!("kaboom");
            }
            Ok(TaskStatus::Finished)
        });
        let error = with_timeout(name, move || scheduler.run(TaskGroup::new("G", task, 3)))
            .expect_err("panic must surface");
        assert!(
            error.contains("Panicky") && error.contains("kaboom"),
            "{name}: {error}"
        );
    }
}

/// Like `Types`, but its binding panics when asked to convert a task panic.
struct PanickyBinding;

impl PipelineTypes for PanickyBinding {
    type Batch = i64;
    type Error = String;
    type Context = ();
}

impl ScheduleTypes for PanickyBinding {
    fn from_schedule_error(error: ScheduleError) -> Self::Error {
        if let ScheduleError::TaskPanicked { .. } = error {
            panic!("cannot convert {error}");
        }
        error.to_string()
    }
}

// A panic in user code a scheduler runs outside any step, here the binding's
// conversion of a task panic it caught, escapes the scheduler's own code. The group
// must fail with `TaskGroupThreadPanicked`, not stay unfinished forever.
#[test]
fn a_panic_outside_any_step_fails_the_group() {
    fn run(name: &str, scheduler: impl Scheduler<PanickyBinding> + Send + 'static) {
        let task = Task::new("Panicky", |_, _| -> BpResult<TaskStatus, PanickyBinding> {
            panic!("kaboom")
        });
        let status = with_timeout(name, move || {
            scheduler.schedule_and_wait(TaskGroup::new("G", task, 2), ())
        });
        assert_eq!(
            status.err(),
            Some(ScheduleError::TaskGroupThreadPanicked.to_string()),
            "{name}"
        );
    }
    run("naive", NaiveParallelScheduler::default());
    run("async_dual_pool", AsyncDualPoolScheduler::new(4, 2));
    run("parallel_coro", ParallelCoroScheduler::with_max_workers(4));
    run("sequential_coro", SequentialCoroScheduler::default());
}

#[test]
fn continuation_runs_after_all_tasks_and_may_block() {
    for (name, scheduler) in all_schedulers() {
        let finished = Arc::new(AtomicUsize::new(0));
        let task_finished = Arc::clone(&finished);
        let task = Task::new("Count", move |_, _| {
            task_finished.fetch_add(1, Ordering::SeqCst);
            Ok(TaskStatus::Finished)
        });
        let cont_finished = Arc::clone(&finished);
        let blocked_once = Arc::new(AtomicBool::new(false));
        let continuation = Continuation::new("Cont", move |ctx| {
            assert_eq!(cont_finished.load(Ordering::SeqCst), 5);
            if blocked_once.swap(true, Ordering::SeqCst) {
                return Ok(TaskStatus::Finished);
            }
            let resumer = ctx.make_resumer()?;
            let awaiter = ctx.make_awaiter(vec![Arc::clone(&resumer)])?;
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(10));
                resumer.resume();
            });
            Ok(TaskStatus::Blocked(awaiter))
        });
        let group = TaskGroup::with_continuation("G", task, 5, continuation);
        let handle = scheduler.schedule(group, scheduler.ctx());
        let statuses_handle_done = with_timeout(name, move || {
            let status = handle.wait();
            status.map(|status| status.is_finished())
        });
        assert!(statuses_handle_done.unwrap(), "{name}");
    }
}

#[test]
fn empty_group_runs_only_the_continuation() {
    for (name, scheduler) in all_schedulers() {
        let ran = Arc::new(AtomicBool::new(false));
        let cont_ran = Arc::clone(&ran);
        let task = Task::new("Never", |_, _| -> Result<TaskStatus> {
            panic!("no task instance should run")
        });
        let continuation = Continuation::new("Cont", move |_| {
            cont_ran.store(true, Ordering::SeqCst);
            Ok(TaskStatus::Finished)
        });
        let group = TaskGroup::with_continuation("G", task, 0, continuation);
        let status = with_timeout(name, move || scheduler.run(group));
        assert!(status.unwrap().is_finished(), "{name}");
        assert!(ran.load(Ordering::SeqCst), "{name}");
    }
}

fn logging_schedulers() -> Vec<(&'static str, Box<dyn Harness>)> {
    vec![
        (
            "naive",
            Box::new(NaiveParallelScheduler::<Types>::default().with_status_log()),
        ),
        (
            "async_dual_pool",
            Box::new(AsyncDualPoolScheduler::<Types>::new(4, 2).with_status_log()),
        ),
        (
            "parallel_coro",
            Box::new(ParallelCoroScheduler::<Types>::default().with_status_log()),
        ),
        (
            "sequential_coro",
            Box::new(SequentialCoroScheduler::<Types>::default().with_status_log()),
        ),
    ]
}

#[test]
fn statuses_are_empty_unless_status_log_is_enabled() {
    for (name, scheduler) in all_schedulers() {
        let task = Task::new("Once", |_, _| Ok(TaskStatus::Finished));
        let handle = scheduler.schedule(TaskGroup::new("G", task, 2), scheduler.ctx());
        let handle = with_timeout(name, move || {
            while !handle.is_done() {
                thread::sleep(Duration::from_millis(1));
            }
            handle
        });
        assert!(handle.statuses().is_empty(), "{name}");
    }
}

#[test]
fn statuses_are_reported_in_task_order_then_continuation() {
    for (name, scheduler) in logging_schedulers() {
        let steps = Arc::new(Mutex::new(vec![0usize; 3]));
        let task = Task::new("TwoSteps", move |_, task_id| {
            let mut steps = steps.lock().unwrap();
            steps[task_id] += 1;
            Ok(if steps[task_id] == 1 {
                TaskStatus::Continue
            } else {
                TaskStatus::Finished
            })
        });
        let continuation = Continuation::new("Cont", |_| Ok(TaskStatus::Finished));
        let group = TaskGroup::with_continuation("G", task, 3, continuation);
        let handle = scheduler.schedule(group, scheduler.ctx());
        let handle = with_timeout(name, move || {
            while !handle.is_done() {
                thread::sleep(Duration::from_millis(1));
            }
            handle
        });
        let labels = handle
            .statuses()
            .iter()
            .map(TaskStatus::label)
            .collect::<Vec<_>>();
        assert_eq!(
            labels,
            ["CONTINUE", "FINISHED", "CONTINUE", "FINISHED", "CONTINUE", "FINISHED", "FINISHED"],
            "{name}"
        );
        assert!(handle.wait().unwrap().is_finished(), "{name}");
    }
}

#[test]
fn awaiter_from_another_scheduler_is_rejected() {
    let foreign = NaiveParallelScheduler::<Types>::default().make_task_context(());
    let scheduler = AsyncDualPoolScheduler::<Types>::new(1, 1);
    let task = Task::new("Foreign", move |_, _| {
        let resumer = foreign.make_resumer()?;
        let awaiter = foreign.make_awaiter(vec![resumer])?;
        Ok(TaskStatus::Blocked(awaiter))
    });
    let error = with_timeout("async_dual_pool", move || {
        scheduler.schedule_and_wait(TaskGroup::new("G", task, 1), ())
    })
    .expect_err("foreign awaiter must be rejected");
    assert!(error.contains("FutureAwaiter"), "{error}");
}

// ---------------------------------------------------------------------------------
// End to end: a compiled pipeline driven by every scheduler.

struct RangeSource {
    per_lane: i64,
    next: Vec<AtomicI64>,
}

impl SourceOperator<Types> for RangeSource {
    fn name(&self) -> &str {
        "RangeSource"
    }

    fn source(&self, _ctx: &TaskContext<Types>, thread_id: ThreadId) -> Result<OpOutput<i64>> {
        let value = self.next[thread_id].fetch_add(1, Ordering::SeqCst);
        if value < self.per_lane {
            Ok(OpOutput::SourcePipeHasMore(value))
        } else {
            Ok(OpOutput::Finished(None))
        }
    }
}

/// Doubles every batch. Batches divisible by 10 go through the yield handshake first
/// (as an operator about to spill would): `PipeYield`, then `PipeYieldBack` on the
/// next re-entry, then the doubled batch on the re-entry after that.
struct DoubleWithYield {
    lanes: Mutex<Vec<YieldState>>,
}

#[derive(Clone, Copy)]
enum YieldState {
    Idle,
    Yielded(i64),
    Ready(i64),
}

impl PipeOperator<Types> for DoubleWithYield {
    fn name(&self) -> &str {
        "DoubleWithYield"
    }

    fn pipe(
        &self,
        _ctx: &TaskContext<Types>,
        thread_id: ThreadId,
        input: Option<i64>,
    ) -> Result<OpOutput<i64>> {
        let mut lanes = self.lanes.lock().unwrap();
        let lane = &mut lanes[thread_id];
        Ok(match (input, *lane) {
            (Some(value), YieldState::Idle) if value % 10 == 0 => {
                *lane = YieldState::Yielded(value);
                OpOutput::PipeYield
            }
            (Some(value), YieldState::Idle) => OpOutput::PipeEven(value * 2),
            (None, YieldState::Yielded(value)) => {
                *lane = YieldState::Ready(value);
                OpOutput::PipeYieldBack
            }
            (None, YieldState::Ready(value)) => {
                *lane = YieldState::Idle;
                OpOutput::PipeEven(value * 2)
            }
            (None, YieldState::Idle) => OpOutput::PipeSinkNeedsMore,
            (Some(_), _) => return Err("input while a yield is pending".to_string()),
        })
    }
}

/// Sums batches; applies backpressure (Blocked) on every 7th batch.
struct SummingSink {
    sum: AtomicI64,
    count: AtomicUsize,
}

impl SinkOperator<Types> for SummingSink {
    fn name(&self) -> &str {
        "SummingSink"
    }

    fn sink(
        &self,
        ctx: &TaskContext<Types>,
        _thread_id: ThreadId,
        input: Option<i64>,
    ) -> Result<OpOutput<i64>> {
        let Some(value) = input else {
            return Ok(OpOutput::PipeSinkNeedsMore);
        };
        self.sum.fetch_add(value, Ordering::SeqCst);
        if self.count.fetch_add(1, Ordering::SeqCst) % 7 == 6 {
            let resumer = ctx.make_resumer()?;
            let wake = Arc::clone(&resumer);
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(1));
                wake.resume();
            });
            return Ok(OpOutput::Blocked(resumer));
        }
        Ok(OpOutput::PipeSinkNeedsMore)
    }
}

#[test]
fn compiled_pipeline_runs_to_completion_on_every_scheduler() {
    const DOP: usize = 4;
    const PER_LANE: i64 = 50;
    for (name, scheduler) in all_schedulers() {
        let source = Arc::new(RangeSource {
            per_lane: PER_LANE,
            next: (0..DOP).map(|_| AtomicI64::new(0)).collect(),
        });
        let pipe = Arc::new(DoubleWithYield {
            lanes: Mutex::new(vec![YieldState::Idle; DOP]),
        });
        let sink = Arc::new(SummingSink {
            sum: AtomicI64::new(0),
            count: AtomicUsize::new(0),
        });
        let pipeline = Pipeline::<Types>::new(
            "E2E",
            vec![PipelineChannel::new(source, vec![pipe])],
            sink.clone(),
        );
        let exec = compile(&pipeline, DOP).expect("valid pipeline");
        let group = exec.pipelinexes()[0].pipe_exec().task_group();
        let status = with_timeout(name, move || scheduler.run(group));
        assert!(status.unwrap().is_finished(), "{name}");
        let expected = DOP as i64 * (0..PER_LANE).map(|v| v * 2).sum::<i64>();
        assert_eq!(sink.sum.load(Ordering::SeqCst), expected, "{name}");
        assert_eq!(
            sink.count.load(Ordering::SeqCst),
            DOP * PER_LANE as usize,
            "{name}"
        );
    }
}

// ---------------------------------------------------------------------------------
// Stress: resumers racing with suspension, injected errors and cancellation, many
// times over, on every scheduler.

/// Emits `1..=n` per lane, blocking on every 3rd call on a resumer that a helper thread
/// resumes (so resumption races with the task suspending). Lane 1 fails at `fail_at`.
struct RacySource {
    n: i64,
    lanes: Vec<Mutex<(i64, Option<SharedResumer>)>>,
    helper: Mutex<std::sync::mpsc::Sender<SharedResumer>>,
    fail_at: Option<i64>,
}

impl SourceOperator<Types> for RacySource {
    fn name(&self) -> &str {
        "RacySource"
    }

    fn source(&self, ctx: &TaskContext<Types>, thread_id: ThreadId) -> Result<OpOutput<i64>> {
        let mut lane = self.lanes[thread_id].lock().unwrap();
        if let Some(resumer) = lane.1.take() {
            if !resumer.is_resumed() {
                return Err("source re-entered while its resumer is pending".to_string());
            }
        }
        lane.0 += 1;
        if thread_id == 1 && Some(lane.0) == self.fail_at {
            return Err("injected".to_string());
        }
        if lane.0 % 3 == 0 {
            let resumer = ctx.make_resumer()?;
            lane.1 = Some(Arc::clone(&resumer));
            self.helper
                .lock()
                .unwrap()
                .send(Arc::clone(&resumer))
                .unwrap();
            return Ok(OpOutput::Blocked(resumer));
        }
        if lane.0 > self.n {
            return Ok(OpOutput::Finished(None));
        }
        Ok(OpOutput::SourcePipeHasMore(lane.0))
    }
}

struct AddingSink(AtomicI64);

impl SinkOperator<Types> for AddingSink {
    fn name(&self) -> &str {
        "AddingSink"
    }

    fn sink(
        &self,
        _: &TaskContext<Types>,
        _: ThreadId,
        input: Option<i64>,
    ) -> Result<OpOutput<i64>> {
        self.0.fetch_add(input.unwrap_or(0), Ordering::SeqCst);
        Ok(OpOutput::PipeSinkNeedsMore)
    }
}

fn run_racy_pipeline(
    scheduler: &dyn Harness,
    n: i64,
    fail_at: Option<i64>,
    cancel_after: Option<Duration>,
) -> (Result<TaskStatus>, i64) {
    const DOP: usize = 4;
    let (tx, rx) = std::sync::mpsc::channel::<SharedResumer>();
    let helper = thread::spawn(move || {
        for (count, resumer) in rx.into_iter().enumerate() {
            if count % 5 == 0 {
                thread::sleep(Duration::from_micros(50));
            }
            resumer.resume();
        }
    });
    let source = Arc::new(RacySource {
        n,
        lanes: (0..DOP).map(|_| Mutex::new((0, None))).collect(),
        helper: Mutex::new(tx),
        fail_at,
    });
    let sink = Arc::new(AddingSink(AtomicI64::new(0)));
    let pipeline = Pipeline::<Types>::new(
        "Racy",
        vec![PipelineChannel::new(source, vec![])],
        sink.clone(),
    );
    let exec = compile(&pipeline, DOP).expect("valid pipeline");
    let handle = scheduler.schedule(
        exec.pipelinexes()[0].pipe_exec().task_group(),
        scheduler.ctx(),
    );
    if let Some(delay) = cancel_after {
        thread::sleep(delay);
        handle.cancel();
    }
    let result = handle.wait();
    drop(exec);
    drop(pipeline); // drops the source and with it the helper's channel
    helper.join().unwrap();
    (result, sink.0.load(Ordering::SeqCst))
}

#[test]
fn stress_racing_resumes_errors_and_cancels() {
    const N: i64 = 30;
    // Every lane emits 1..=N except the multiples of 3, where it blocks instead.
    let per_lane = (1..=N).filter(|value| value % 3 != 0).sum::<i64>();
    for (name, scheduler) in all_schedulers() {
        let scheduler: Arc<dyn Harness> = Arc::from(scheduler);
        with_timeout(name, move || {
            for iteration in 0..40 {
                let (result, sum) = run_racy_pipeline(&*scheduler, N, None, None);
                assert!(
                    result.unwrap().is_finished(),
                    "{name}, iteration {iteration}"
                );
                assert_eq!(sum, 4 * per_lane, "{name}, iteration {iteration}");

                let (result, _) = run_racy_pipeline(&*scheduler, N, Some(10), None);
                assert_eq!(
                    result.unwrap_err(),
                    "injected",
                    "{name}, iteration {iteration}"
                );

                let delay = Duration::from_micros((iteration % 7) * 30);
                let (result, _) = run_racy_pipeline(&*scheduler, 100_000, None, Some(delay));
                let status = result.unwrap();
                assert!(
                    status.is_cancelled() || status.is_finished(),
                    "{name}: {status:?}"
                );
            }
        });
    }
}

// ---------------------------------------------------------------------------------
// Regressions found in review.

/// Two channels feed one sink that applies backpressure with a single resumer per
/// lane, so in one step both channels block on the same resumer.
#[test]
fn channels_blocked_on_one_shared_resumer() {
    struct Emit(AtomicI64);
    impl SourceOperator<Types> for Emit {
        fn name(&self) -> &str {
            "Emit"
        }
        fn source(&self, _: &TaskContext<Types>, _: ThreadId) -> Result<OpOutput<i64>> {
            Ok(if self.0.fetch_add(1, Ordering::SeqCst) < 20 {
                OpOutput::SourcePipeHasMore(1)
            } else {
                OpOutput::Finished(None)
            })
        }
    }

    /// Accepts a batch, then is "full" until a helper thread resumes the lane's one
    /// resumer; batches arriving meanwhile are buffered and the channel blocked on it.
    #[derive(Default)]
    struct LaneBackpressureSink {
        lane: Mutex<(Option<SharedResumer>, Vec<i64>)>,
        total: AtomicI64,
    }
    impl SinkOperator<Types> for LaneBackpressureSink {
        fn name(&self) -> &str {
            "LaneBackpressureSink"
        }
        fn sink(
            &self,
            ctx: &TaskContext<Types>,
            _: ThreadId,
            input: Option<i64>,
        ) -> Result<OpOutput<i64>> {
            let mut lane = self.lane.lock().unwrap();
            if let Some(resumer) = lane.0.clone().filter(|resumer| !resumer.is_resumed()) {
                lane.1.extend(input);
                return Ok(OpOutput::Blocked(resumer));
            }
            let buffered: i64 = lane.1.drain(..).sum();
            self.total
                .fetch_add(buffered + input.unwrap_or(0), Ordering::SeqCst);
            if input.is_some() {
                let resumer = ctx.make_resumer()?;
                lane.0 = Some(Arc::clone(&resumer));
                thread::spawn(move || {
                    thread::sleep(Duration::from_millis(1));
                    resumer.resume();
                });
            }
            Ok(OpOutput::PipeSinkNeedsMore)
        }
    }

    for (name, scheduler) in all_schedulers() {
        let sink = Arc::new(LaneBackpressureSink::default());
        let pipeline = Pipeline::<Types>::new(
            "SharedResumer",
            vec![
                PipelineChannel::new(Arc::new(Emit(AtomicI64::new(0))), vec![]),
                PipelineChannel::new(Arc::new(Emit(AtomicI64::new(0))), vec![]),
            ],
            sink.clone(),
        );
        let group = compile(&pipeline, 1).expect("valid pipeline").pipelinexes()[0]
            .pipe_exec()
            .task_group();
        let status = with_timeout(name, move || scheduler.run(group));
        assert!(status.unwrap().is_finished(), "{name}");
        assert_eq!(sink.total.load(Ordering::SeqCst), 40, "{name}");
    }
}

// Two channels share a pipe, on every scheduler: on each of four lanes both channels
// feed the pipe while the sink applies backpressure, and the pipe is drained once.
#[test]
fn a_pipe_shared_by_two_channels_runs_on_every_scheduler() {
    const DOP: usize = 4;
    const N: i64 = 50;

    /// Emits 1..=N on every lane.
    struct Rows(Mutex<Vec<i64>>);
    impl SourceOperator<Types> for Rows {
        fn name(&self) -> &str {
            "Rows"
        }
        fn source(&self, _: &TaskContext<Types>, lane: ThreadId) -> Result<OpOutput<i64>> {
            let mut next = self.0.lock().unwrap();
            next[lane] += 1;
            Ok(if next[lane] <= N {
                OpOutput::SourcePipeHasMore(next[lane])
            } else {
                OpOutput::Finished(None)
            })
        }
    }

    /// Emits every batch twice; its drain emits 100. Counts breaches of its contract.
    struct Twice {
        lanes: Mutex<Vec<(Option<i64>, u32)>>,
        violations: AtomicUsize,
    }
    impl PipeOperator<Types> for Twice {
        fn name(&self) -> &str {
            "Twice"
        }
        fn pipe(
            &self,
            _: &TaskContext<Types>,
            lane: ThreadId,
            input: Option<i64>,
        ) -> Result<OpOutput<i64>> {
            let (pending, drains) = &mut self.lanes.lock().unwrap()[lane];
            Ok(match input {
                Some(batch) => {
                    if pending.is_some() || *drains > 0 {
                        self.violations.fetch_add(1, Ordering::SeqCst);
                    }
                    *pending = Some(batch);
                    OpOutput::SourcePipeHasMore(batch)
                }
                None => pending
                    .take()
                    .map_or(OpOutput::PipeSinkNeedsMore, OpOutput::PipeEven),
            })
        }
        fn has_drain(&self) -> bool {
            true
        }
        fn drain(&self, _: &TaskContext<Types>, lane: ThreadId) -> Result<OpOutput<i64>> {
            let (_, drains) = &mut self.lanes.lock().unwrap()[lane];
            *drains += 1;
            if *drains > 1 {
                self.violations.fetch_add(1, Ordering::SeqCst);
            }
            Ok(OpOutput::Finished(Some(100)))
        }
    }

    /// Sums batches; blocks after every seventh batch of a lane until a helper thread
    /// resumes it.
    struct BackpressureSum {
        batches: Mutex<Vec<usize>>,
        total: AtomicI64,
    }
    impl SinkOperator<Types> for BackpressureSum {
        fn name(&self) -> &str {
            "BackpressureSum"
        }
        fn sink(
            &self,
            ctx: &TaskContext<Types>,
            lane: ThreadId,
            input: Option<i64>,
        ) -> Result<OpOutput<i64>> {
            let Some(batch) = input else {
                return Ok(OpOutput::PipeSinkNeedsMore);
            };
            self.total.fetch_add(batch, Ordering::SeqCst);
            let mut batches = self.batches.lock().unwrap();
            batches[lane] += 1;
            if batches[lane].is_multiple_of(7) {
                let resumer = ctx.make_resumer()?;
                let waker = Arc::clone(&resumer);
                thread::spawn(move || {
                    thread::sleep(Duration::from_micros(200));
                    waker.resume();
                });
                return Ok(OpOutput::Blocked(resumer));
            }
            Ok(OpOutput::PipeSinkNeedsMore)
        }
    }

    for (name, scheduler) in all_schedulers() {
        let twice = Arc::new(Twice {
            lanes: Mutex::new(vec![(None, 0); DOP]),
            violations: AtomicUsize::new(0),
        });
        let sink = Arc::new(BackpressureSum {
            batches: Mutex::new(vec![0; DOP]),
            total: AtomicI64::new(0),
        });
        let pipeline = Pipeline::<Types>::new(
            "SharedPipe",
            vec![
                PipelineChannel::new(
                    Arc::new(Rows(Mutex::new(vec![0; DOP]))),
                    vec![twice.clone()],
                ),
                PipelineChannel::new(
                    Arc::new(Rows(Mutex::new(vec![0; DOP]))),
                    vec![twice.clone()],
                ),
            ],
            sink.clone(),
        );
        let exec = compile(&pipeline, DOP).expect("valid pipeline");
        assert_eq!(exec.pipelinexes().len(), 1, "{name}");
        let group = exec.pipelinexes()[0].pipe_exec().task_group();
        let status = with_timeout(name, move || scheduler.run(group));
        assert!(status.unwrap().is_finished(), "{name}");
        assert_eq!(twice.violations.load(Ordering::SeqCst), 0, "{name}");
        // Per lane: both channels' rows, each emitted twice, plus one drain.
        let per_lane = 2 * 2 * (N * (N + 1) / 2) + 100;
        assert_eq!(
            sink.total.load(Ordering::SeqCst),
            DOP as i64 * per_lane,
            "{name}"
        );
    }
}

#[test]
fn dropping_a_handle_cancels_and_frees_its_group() {
    for (name, scheduler) in all_schedulers() {
        const TASKS: usize = 2;
        let token = Arc::new(());
        let blocked = Arc::new(AtomicUsize::new(0));
        let task = block_forever(Arc::clone(&token), Arc::clone(&blocked));
        let handle = scheduler.schedule(TaskGroup::new("G", task, TASKS), scheduler.ctx());
        wait_until(name, "tasks never blocked", || {
            blocked.load(Ordering::SeqCst) == TASKS
        });
        drop(handle);
        wait_until(name, "a dropped group was never freed", || {
            Arc::strong_count(&token) == 1
        });
        assert_eq!(blocked.load(Ordering::SeqCst), TASKS, "{name}: task re-run");
    }
}

#[test]
fn a_detached_group_runs_to_completion() {
    for (name, scheduler) in all_schedulers() {
        let release = Arc::new(AtomicBool::new(false));
        let finished = Arc::new(AtomicUsize::new(0));
        let task = Task::new("Detached", {
            let release = Arc::clone(&release);
            let finished = Arc::clone(&finished);
            move |_, _| {
                if !release.load(Ordering::SeqCst) {
                    thread::yield_now();
                    return Ok(TaskStatus::Continue);
                }
                finished.fetch_add(1, Ordering::SeqCst);
                Ok(TaskStatus::Finished)
            }
        });
        scheduler
            .schedule(TaskGroup::new("G", task, 2), scheduler.ctx())
            .detach();
        release.store(true, Ordering::SeqCst);
        wait_until(name, "a detached group never finished", || {
            finished.load(Ordering::SeqCst) == 2
        });
    }
}

/// Task 1 fails; task 0, already mid-step, fails afterwards because of it. The group
/// reports the root cause, not the error with the lowest task id.
#[test]
fn the_first_error_to_occur_is_reported() {
    for (name, scheduler) in all_schedulers() {
        if !scheduler.parallel() {
            continue; // steps never overlap: task 0 cannot be mid-step
        }
        let root_failed = Arc::new(AtomicBool::new(false));
        let task = Task::new("Cascade", move |_, task_id| {
            if task_id == 1 {
                root_failed.store(true, Ordering::SeqCst);
                return Err("root cause".to_string());
            }
            let deadline = Instant::now() + Duration::from_secs(10);
            while !root_failed.load(Ordering::SeqCst) && Instant::now() < deadline {
                thread::yield_now();
            }
            // Give the scheduler time to record task 1's failure first.
            thread::sleep(Duration::from_millis(20));
            Err("secondary".to_string())
        });
        let error = with_timeout(name, move || scheduler.run(TaskGroup::new("G", task, 2)))
            .expect_err("error must surface");
        assert_eq!(error, "root cause", "{name}");
    }
}

type Log = Arc<Mutex<Vec<String>>>;

/// A one-task group that appends `entry` to `log`.
fn logging_group(entry: &str, log: &Log) -> TaskGroup<Types> {
    let (entry, log) = (entry.to_string(), Arc::clone(log));
    let task = Task::new(entry.clone(), move |_, _| {
        log.lock().unwrap().push(entry.clone());
        Ok(TaskStatus::Finished)
    });
    TaskGroup::new("Log", task, 1)
}

/// Emits `rows` once across all lanes, after logging `name` on its first call; or
/// fails if `rows` is empty. Has a frontend and a backend that log themselves.
struct LoggedSource {
    name: &'static str,
    rows: Mutex<Vec<i64>>,
    started: AtomicBool,
    log: Log,
}

impl SourceOperator<Types> for LoggedSource {
    fn name(&self) -> &str {
        self.name
    }
    fn source(&self, _: &TaskContext<Types>, _: ThreadId) -> Result<OpOutput<i64>> {
        if !self.started.swap(true, Ordering::SeqCst) {
            self.log.lock().unwrap().push(self.name.to_string());
        }
        let mut rows = self.rows.lock().unwrap();
        if rows.first() == Some(&-1) {
            return Err(format!("{} failed", self.name));
        }
        Ok(rows
            .pop()
            .map_or(OpOutput::Finished(None), OpOutput::SourcePipeHasMore))
    }
    fn frontend(&self) -> Vec<TaskGroup<Types>> {
        vec![logging_group(&format!("{} frontend", self.name), &self.log)]
    }
    fn backend(&self) -> Option<TaskGroup<Types>> {
        Some(logging_group(&format!("{} backend", self.name), &self.log))
    }
}

/// Passes batches through; its implicit source roots a second stage.
struct Join(SharedSourceOp<Types>);

impl PipeOperator<Types> for Join {
    fn name(&self) -> &str {
        "Join"
    }
    fn pipe(
        &self,
        _: &TaskContext<Types>,
        _: ThreadId,
        input: Option<i64>,
    ) -> Result<OpOutput<i64>> {
        Ok(input.map_or(OpOutput::PipeSinkNeedsMore, OpOutput::PipeEven))
    }
    fn implicit_source(&self) -> Option<SharedSourceOp<Types>> {
        Some(Arc::clone(&self.0))
    }
}

/// Sums rows; its frontend logs the sum it sees, its backend logs itself.
struct LoggedSum {
    sum: Arc<AtomicI64>,
    log: Log,
}

impl SinkOperator<Types> for LoggedSum {
    fn name(&self) -> &str {
        "LoggedSum"
    }
    fn sink(
        &self,
        _: &TaskContext<Types>,
        _: ThreadId,
        input: Option<i64>,
    ) -> Result<OpOutput<i64>> {
        self.sum.fetch_add(input.unwrap_or(0), Ordering::SeqCst);
        Ok(OpOutput::PipeSinkNeedsMore)
    }
    fn frontend(&self) -> Vec<TaskGroup<Types>> {
        let (sum, log) = (Arc::clone(&self.sum), Arc::clone(&self.log));
        let task = Task::new("SinkFrontend", move |_, _| {
            let entry = format!("sink frontend sum={}", sum.load(Ordering::SeqCst));
            log.lock().unwrap().push(entry);
            Ok(TaskStatus::Finished)
        });
        vec![TaskGroup::new("SinkFrontend", task, 1)]
    }
    fn backend(&self) -> Option<TaskGroup<Types>> {
        Some(logging_group("sink backend", &self.log))
    }
}

/// Source -> Join -> sink, where Join's implicit source feeds a second stage.
fn logged_pipeline(log: &Log, source_rows: Vec<i64>) -> Pipeline<Types> {
    let logged_source = |name, rows| {
        Arc::new(LoggedSource {
            name,
            rows: Mutex::new(rows),
            started: AtomicBool::new(false),
            log: Arc::clone(log),
        })
    };
    let join = Arc::new(Join(logged_source("implicit", vec![100])));
    Pipeline::<Types>::new(
        "Logged",
        vec![PipelineChannel::new(
            logged_source("source", source_rows),
            vec![join],
        )],
        Arc::new(LoggedSum {
            sum: Arc::new(AtomicI64::new(0)),
            log: Arc::clone(log),
        }),
    )
}

#[test]
fn run_pipeline_runs_every_group_in_order() {
    for (name, scheduler) in all_schedulers() {
        let log = Log::default();
        let exec = compile(&logged_pipeline(&log, (1..=10).collect()), 2).expect("valid pipeline");
        assert_eq!(exec.pipelinexes().len(), 2, "{name}");
        let status = with_timeout(name, move || {
            run_pipeline(scheduler.as_scheduler(), &exec, &scheduler.ctx())
        });
        assert!(status.unwrap().is_finished(), "{name}");

        let log = log.lock().unwrap().clone();
        // Backends run alongside; everything else is strictly ordered.
        let ordered: Vec<&str> = log
            .iter()
            .map(String::as_str)
            .filter(|entry| !entry.ends_with("backend"))
            .collect();
        assert_eq!(
            ordered,
            [
                "source frontend",
                "source",
                "implicit frontend",
                "implicit",
                "sink frontend sum=155",
            ],
            "{name}"
        );
        for backend in ["source backend", "implicit backend", "sink backend"] {
            assert_eq!(
                log.iter().filter(|entry| *entry == backend).count(),
                1,
                "{name}: {backend}"
            );
        }
    }
}

#[test]
fn run_pipeline_stops_at_the_first_failure() {
    for (name, scheduler) in all_schedulers() {
        let log = Log::default();
        let exec = compile(&logged_pipeline(&log, vec![-1]), 2).expect("valid pipeline");
        let status = with_timeout(name, move || {
            run_pipeline(scheduler.as_scheduler(), &exec, &scheduler.ctx())
        });
        assert_eq!(status.err().as_deref(), Some("source failed"), "{name}");
        let log = log.lock().unwrap();
        assert!(
            !log.iter().any(|entry| entry.starts_with("implicit")),
            "{name}: {log:?}"
        );
        assert!(
            !log.iter().any(|entry| entry.starts_with("sink frontend")),
            "{name}: {log:?}"
        );
    }
}

/// Blocks until the data its backend fetches has arrived; the backend fails instead of
/// fetching it.
struct StarvedSource {
    resumer: Mutex<Option<SharedResumer>>,
}

impl SourceOperator<Types> for StarvedSource {
    fn name(&self) -> &str {
        "StarvedSource"
    }
    fn source(&self, ctx: &TaskContext<Types>, _: ThreadId) -> Result<OpOutput<i64>> {
        let mut slot = self.resumer.lock().unwrap();
        if let Some(resumer) = slot.as_ref() {
            if resumer.is_resumed() {
                return Ok(OpOutput::Finished(None));
            }
            return Ok(OpOutput::Blocked(Arc::clone(resumer)));
        }
        let resumer = ctx.make_resumer()?;
        *slot = Some(Arc::clone(&resumer));
        Ok(OpOutput::Blocked(resumer))
    }
    fn backend(&self) -> Option<TaskGroup<Types>> {
        let task = Task::with_hint(
            "Fetch",
            |_, _| {
                thread::sleep(Duration::from_millis(20)); // the stage blocks first
                Err("fetch failed".to_string())
            },
            TaskHint::io(),
        );
        Some(TaskGroup::new("Fetch", task, 1))
    }
}

/// Discards batches; its backend blocks until cancelled.
struct DiscardSink;

impl SinkOperator<Types> for DiscardSink {
    fn name(&self) -> &str {
        "DiscardSink"
    }
    fn sink(&self, _: &TaskContext<Types>, _: ThreadId, _: Option<i64>) -> Result<OpOutput<i64>> {
        Ok(OpOutput::PipeSinkNeedsMore)
    }
    fn backend(&self) -> Option<TaskGroup<Types>> {
        let task = Task::with_hint(
            "Endless",
            |ctx: &TaskContext<Types>, _| {
                let resumer = ctx.make_resumer()?;
                Ok(TaskStatus::Blocked(ctx.make_awaiter(vec![resumer])?))
            },
            TaskHint::io(),
        );
        Some(TaskGroup::new("Endless", task, 1))
    }
}

// Without the backend's failure cancelling the stage, the stage waits forever for the
// data; without cancelling the sink's backend, run_pipeline never returns either.
#[test]
fn run_pipeline_reports_a_backend_that_fails_while_the_stage_waits_for_it() {
    for (name, scheduler) in all_schedulers() {
        let source: SharedSourceOp<Types> = Arc::new(StarvedSource {
            resumer: Mutex::new(None),
        });
        let pipeline = Pipeline::<Types>::new(
            "Starved",
            vec![PipelineChannel::new(source, vec![])],
            Arc::new(DiscardSink),
        );
        let exec = compile(&pipeline, 2).expect("valid pipeline");
        let status = with_timeout(name, move || {
            run_pipeline(scheduler.as_scheduler(), &exec, &scheduler.ctx())
        });
        assert_eq!(status.err().as_deref(), Some("fetch failed"), "{name}");
    }
}

/// Blocks forever on a resumer nothing resumes; counts its calls.
struct StuckSource {
    calls: Arc<AtomicUsize>,
}

impl SourceOperator<Types> for StuckSource {
    fn name(&self) -> &str {
        "StuckSource"
    }
    fn source(&self, ctx: &TaskContext<Types>, _: ThreadId) -> Result<OpOutput<i64>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(OpOutput::Blocked(ctx.make_resumer()?))
    }
}

fn stuck_pipeline(calls: &Arc<AtomicUsize>) -> Pipeline<Types> {
    let source: SharedSourceOp<Types> = Arc::new(StuckSource {
        calls: Arc::clone(calls),
    });
    Pipeline::<Types>::new(
        "Stuck",
        vec![PipelineChannel::new(source, vec![])],
        Arc::new(DiscardSink),
    )
}

#[test]
fn a_cancelled_token_stops_a_running_pipeline() {
    for (name, scheduler) in all_schedulers() {
        let calls = Arc::new(AtomicUsize::new(0));
        let exec = compile(&stuck_pipeline(&calls), 2).expect("valid pipeline");
        let token = CancellationToken::new();
        let canceller = {
            let (token, calls) = (token.clone(), Arc::clone(&calls));
            thread::spawn(move || {
                // Cancel once the stage is blocked (and the sink's backend runs).
                while calls.load(Ordering::SeqCst) < 2 {
                    thread::yield_now();
                }
                token.cancel();
            })
        };
        let status = with_timeout(name, move || {
            run_pipeline_with(scheduler.as_scheduler(), &exec, &scheduler.ctx(), &token)
        });
        canceller.join().unwrap();
        assert!(matches!(status, Ok(TaskStatus::Cancelled)), "{name}");
    }
}

#[test]
fn a_token_cancelled_before_the_run_starts_nothing() {
    for (name, scheduler) in all_schedulers() {
        let calls = Arc::new(AtomicUsize::new(0));
        let exec = compile(&stuck_pipeline(&calls), 2).expect("valid pipeline");
        let token = CancellationToken::new();
        token.cancel();
        let status = with_timeout(name, move || {
            run_pipeline_with(scheduler.as_scheduler(), &exec, &scheduler.ctx(), &token)
        });
        assert!(matches!(status, Ok(TaskStatus::Cancelled)), "{name}");
        assert_eq!(calls.load(Ordering::SeqCst), 0, "{name}");
    }
}

type BackendStep = dyn Fn(&TaskContext<Types>) -> Result<TaskStatus> + Send + Sync;

/// A source that emits nothing and has a backend running `backend`.
struct SourceWithBackend {
    name: &'static str,
    backend: Arc<BackendStep>,
}

impl SourceOperator<Types> for SourceWithBackend {
    fn name(&self) -> &str {
        self.name
    }
    fn source(&self, _: &TaskContext<Types>, _: ThreadId) -> Result<OpOutput<i64>> {
        Ok(OpOutput::Finished(None))
    }
    fn backend(&self) -> Option<TaskGroup<Types>> {
        let backend = Arc::clone(&self.backend);
        let task = Task::with_hint(self.name, move |ctx, _| backend(ctx), TaskHint::io());
        Some(TaskGroup::new(self.name, task, 1))
    }
}

/// Emits a batch every `step` until the plan is cancelled.
struct SlowEndlessSource {
    step: Duration,
}

impl SourceOperator<Types> for SlowEndlessSource {
    fn name(&self) -> &str {
        "SlowEndlessSource"
    }
    fn source(&self, _: &TaskContext<Types>, _: ThreadId) -> Result<OpOutput<i64>> {
        thread::sleep(self.step);
        Ok(OpOutput::SourcePipeHasMore(1))
    }
}

/// Discards batches; no frontend or backend.
struct PlainSink;

impl SinkOperator<Types> for PlainSink {
    fn name(&self) -> &str {
        "PlainSink"
    }
    fn sink(&self, _: &TaskContext<Types>, _: ThreadId, _: Option<i64>) -> Result<OpOutput<i64>> {
        Ok(OpOutput::PipeSinkNeedsMore)
    }
}

fn source_with_backend(
    name: &'static str,
    backend: impl Fn(&TaskContext<Types>) -> Result<TaskStatus> + Send + Sync + 'static,
) -> SharedSourceOp<Types> {
    Arc::new(SourceWithBackend {
        name,
        backend: Arc::new(backend),
    })
}

// B2 fails first; B1, started before it, fails right after (because of B2, say) while
// the stage is still finishing the step it was in when B2 cancelled it. The run must
// report B2's error, the first to occur, not B1's.
#[test]
fn run_pipeline_reports_the_backend_that_failed_first() {
    for (name, scheduler) in all_schedulers() {
        let b2_failed = Arc::new(AtomicBool::new(false));
        let b1 = {
            let b2_failed = Arc::clone(&b2_failed);
            source_with_backend("B1", move |_| {
                while !b2_failed.load(Ordering::SeqCst) {
                    thread::sleep(Duration::from_millis(1));
                }
                thread::sleep(Duration::from_millis(2)); // B2's failure is recorded first
                Err("B1 failed".to_string())
            })
        };
        let b2 = source_with_backend("B2", move |_| {
            thread::sleep(Duration::from_millis(10)); // the stage runs first
            b2_failed.store(true, Ordering::SeqCst);
            Err("B2 failed".to_string())
        });
        let slow: SharedSourceOp<Types> = Arc::new(SlowEndlessSource {
            step: Duration::from_millis(40),
        });
        let pipeline = Pipeline::<Types>::new(
            "TwoBackends",
            vec![
                PipelineChannel::new(b1, vec![]),
                PipelineChannel::new(b2, vec![]),
                PipelineChannel::new(slow, vec![]),
            ],
            Arc::new(PlainSink),
        );
        let exec = compile(&pipeline, 1).expect("valid pipeline");
        let status = with_timeout(name, move || {
            run_pipeline(scheduler.as_scheduler(), &exec, &scheduler.ctx())
        });
        assert_eq!(status.err().as_deref(), Some("B2 failed"), "{name}");
    }
}

// The run waits for backend B1 (blocked until cancelled) when B2 fails: B1 is cancelled
// because of B2, and B2's error is reported, not B1's `Cancelled`.
#[test]
fn run_pipeline_reports_a_backend_failure_over_the_backend_it_cancelled() {
    for (name, scheduler) in all_schedulers() {
        let b1 = source_with_backend("B1", |ctx| {
            let resumer = ctx.make_resumer()?;
            Ok(TaskStatus::Blocked(ctx.make_awaiter(vec![resumer])?))
        });
        let b2 = source_with_backend("B2", |_| {
            thread::sleep(Duration::from_millis(20)); // the run waits for B1 by now
            Err("B2 failed".to_string())
        });
        let pipeline = Pipeline::<Types>::new(
            "TwoBackends",
            vec![
                PipelineChannel::new(b1, vec![]),
                PipelineChannel::new(b2, vec![]),
            ],
            Arc::new(PlainSink),
        );
        let exec = compile(&pipeline, 2).expect("valid pipeline");
        let status = with_timeout(name, move || {
            run_pipeline(scheduler.as_scheduler(), &exec, &scheduler.ctx())
        });
        assert_eq!(status.err().as_deref(), Some("B2 failed"), "{name}");
    }
}

/// Lane 0 fails (the root cause) while lane 1 is in a long step.
struct FailsOnLaneZero {
    failing: Arc<AtomicBool>,
}

impl PipeOperator<Types> for FailsOnLaneZero {
    fn name(&self) -> &str {
        "FailsOnLaneZero"
    }
    fn pipe(
        &self,
        _: &TaskContext<Types>,
        lane: ThreadId,
        input: Option<i64>,
    ) -> Result<OpOutput<i64>> {
        if lane == 0 {
            thread::sleep(Duration::from_millis(20));
            self.failing.store(true, Ordering::SeqCst); // the query is failing
            return Err("root cause".to_string());
        }
        thread::sleep(Duration::from_millis(200));
        Ok(input.map_or(OpOutput::PipeSinkNeedsMore, OpOutput::PipeEven))
    }
}

/// Discards batches; its backend fails a moment after it sees the query failing.
struct WatchfulSink {
    failing: Arc<AtomicBool>,
}

impl SinkOperator<Types> for WatchfulSink {
    fn name(&self) -> &str {
        "WatchfulSink"
    }
    fn sink(&self, _: &TaskContext<Types>, _: ThreadId, _: Option<i64>) -> Result<OpOutput<i64>> {
        Ok(OpOutput::PipeSinkNeedsMore)
    }
    fn backend(&self) -> Option<TaskGroup<Types>> {
        let failing = Arc::clone(&self.failing);
        let task = Task::with_hint(
            "Watch",
            move |_, _| {
                if failing.load(Ordering::SeqCst) {
                    thread::sleep(Duration::from_millis(20));
                    return Err("caused by the root cause".to_string());
                }
                thread::sleep(Duration::from_millis(1));
                Ok(TaskStatus::Continue)
            },
            TaskHint::io(),
        );
        Some(TaskGroup::new("Watch", task, 1))
    }
}

// The stage fails first, but its group ends only once lane 1 is through its long
// step; the sink's backend fails because of it and its group ends long before. The run
// must report the stage's error, the first to occur, not the one it caused.
#[test]
fn run_pipeline_reports_the_root_cause_not_a_failure_it_caused() {
    for (name, scheduler) in all_schedulers() {
        let failing = Arc::new(AtomicBool::new(false));
        let source: SharedSourceOp<Types> = Arc::new(RangeSource {
            per_lane: 3,
            next: (0..2).map(|_| AtomicI64::new(0)).collect(),
        });
        let pipe = Arc::new(FailsOnLaneZero {
            failing: Arc::clone(&failing),
        });
        let pipeline = Pipeline::<Types>::new(
            "RootCause",
            vec![PipelineChannel::new(source, vec![pipe])],
            Arc::new(WatchfulSink { failing }),
        );
        let exec = compile(&pipeline, 2).expect("valid pipeline");
        let status = with_timeout(name, move || {
            run_pipeline(scheduler.as_scheduler(), &exec, &scheduler.ctx())
        });
        assert_eq!(status.err().as_deref(), Some("root cause"), "{name}");
    }
}

/// Registers `callback` on a resumer made by any of the schedulers.
fn add_callback(resumer: &SharedResumer, callback: impl Fn() + Send + Sync + 'static) {
    let resumer = resumer.as_any();
    if let Some(resumer) = resumer.downcast_ref::<CallbackResumer>() {
        resumer.add_callback(callback);
    } else if let Some(resumer) = resumer.downcast_ref::<CoroResumer>() {
        resumer.add_callback(callback);
    } else if let Some(resumer) = resumer.downcast_ref::<SingleThreadResumer>() {
        resumer.add_callback(callback);
    } else {
        panic!("a resumer of none of the schedulers");
    }
}

/// Registers `callback` on an awaiter made by any of the schedulers.
fn on_ready(awaiter: &SharedAwaiter, callback: impl FnOnce() + Send + 'static) {
    let awaiter = awaiter.as_any();
    if let Some(awaiter) = awaiter.downcast_ref::<ConditionalAwaiter>() {
        awaiter.on_ready(callback);
    } else if let Some(awaiter) = awaiter.downcast_ref::<FutureAwaiter>() {
        awaiter.on_ready(callback);
    } else if let Some(awaiter) = awaiter.downcast_ref::<CoroAwaiter>() {
        awaiter.on_ready(callback);
    } else if let Some(awaiter) = awaiter.downcast_ref::<SingleThreadAwaiter>() {
        awaiter.on_ready(callback);
    } else {
        panic!("an awaiter of none of the schedulers");
    }
}

// A callback that panics, on the resumer or on the awaiter (registered before the
// scheduler's, by the task that blocks), must not cost the blocked task its wake-up:
// the panic reaches the thread that resumed, and the task runs on.
#[test]
fn a_panicking_resume_callback_does_not_lose_the_wake_up() {
    for (name, scheduler) in all_schedulers() {
        for on_awaiter in [false, true] {
            let resumer = scheduler.ctx().make_resumer().unwrap();
            if !on_awaiter {
                add_callback(&resumer, || panic!("resumer callback panicked"));
            }
            let blocked = Arc::new(AtomicBool::new(false));
            let task = {
                let (resumer, blocked) = (Arc::clone(&resumer), Arc::clone(&blocked));
                Task::new("Blocked", move |ctx: &TaskContext<Types>, _| {
                    if blocked.load(Ordering::SeqCst) {
                        return Ok(TaskStatus::Finished);
                    }
                    let awaiter = ctx.make_awaiter(vec![Arc::clone(&resumer)])?;
                    if on_awaiter {
                        on_ready(&awaiter, || panic!("awaiter callback panicked"));
                    }
                    blocked.store(true, Ordering::SeqCst);
                    Ok(TaskStatus::Blocked(awaiter))
                })
            };
            let handle = scheduler.schedule(TaskGroup::new("G", task, 1), scheduler.ctx());
            wait_until(name, "task never blocked", || {
                blocked.load(Ordering::SeqCst)
            });
            // Time to park the task: resuming sooner would not need a wake-up.
            thread::sleep(Duration::from_millis(20));
            let resumed = thread::spawn(move || resumer.resume()).join();
            assert!(
                resumed.is_err(),
                "{name}: the panic did not reach the resumer"
            );
            let status = with_timeout(name, move || handle.wait());
            assert!(status.unwrap().is_finished(), "{name}, {on_awaiter}");
        }
    }
}

/// Emits nothing; its frontend fails, the root cause. Task 1 fails once task 0 is
/// blocked holding the sending end of a channel (the frontend's connection to the
/// sink's backend, say). The group lets go of it when it is cancelled because task 1
/// failed: then, and not before, the channel is hung up.
struct HangingUpSource {
    frontend_tasks: usize,
    sender: Arc<Mutex<Option<mpsc::Sender<()>>>>,
}

impl SourceOperator<Types> for HangingUpSource {
    fn name(&self) -> &str {
        "HangingUpSource"
    }
    fn source(&self, _: &TaskContext<Types>, _: ThreadId) -> Result<OpOutput<i64>> {
        Ok(OpOutput::Finished(None))
    }
    fn frontend(&self) -> Vec<TaskGroup<Types>> {
        let sender = Arc::clone(&self.sender);
        let blocked = Arc::new(AtomicBool::new(false));
        let task = Task::new("Frontend", move |ctx: &TaskContext<Types>, task_id| {
            match task_id {
                0 => {
                    // The resumer is never resumed: it, and the sender its callback
                    // holds, live as long as the group keeps the task's awaiter.
                    let resumer = ctx.make_resumer()?;
                    let sender = sender.lock().unwrap().take();
                    add_callback(&resumer, move || {
                        let _held = &sender;
                    });
                    blocked.store(true, Ordering::SeqCst);
                    Ok(TaskStatus::Blocked(ctx.make_awaiter(vec![resumer])?))
                }
                1 => {
                    let deadline = Instant::now() + Duration::from_secs(10);
                    while !blocked.load(Ordering::SeqCst) && Instant::now() < deadline {
                        thread::yield_now();
                    }
                    Err("frontend failed".to_string())
                }
                _ => Ok(TaskStatus::Finished),
            }
        });
        vec![TaskGroup::new("Frontend", task, self.frontend_tasks)]
    }
}

/// Discards batches; its backend fails once the channel it reads is hung up on.
struct HungUpSink {
    receiver: Arc<Mutex<mpsc::Receiver<()>>>,
}

impl SinkOperator<Types> for HungUpSink {
    fn name(&self) -> &str {
        "HungUpSink"
    }
    fn sink(&self, _: &TaskContext<Types>, _: ThreadId, _: Option<i64>) -> Result<OpOutput<i64>> {
        Ok(OpOutput::PipeSinkNeedsMore)
    }
    fn backend(&self) -> Option<TaskGroup<Types>> {
        let receiver = Arc::clone(&self.receiver);
        let task = Task::with_hint(
            "Receive",
            move |_, _| match receiver.lock().unwrap().try_recv() {
                Err(mpsc::TryRecvError::Disconnected) => {
                    Err("backend failed: the frontend hung up".to_string())
                }
                _ => {
                    thread::yield_now();
                    Ok(TaskStatus::Continue)
                }
            },
            TaskHint::io(),
        );
        Some(TaskGroup::new("Receive", task, 1))
    }
}

/// The source's frontend fails, then the sink's backend because of it.
fn hang_up_pipeline(frontend_tasks: usize) -> Pipeline<Types> {
    let (sender, receiver) = mpsc::channel();
    let source: SharedSourceOp<Types> = Arc::new(HangingUpSource {
        frontend_tasks,
        sender: Arc::new(Mutex::new(Some(sender))),
    });
    Pipeline::<Types>::new(
        "HangUp",
        vec![PipelineChannel::new(source, vec![])],
        Arc::new(HungUpSink {
            receiver: Arc::new(Mutex::new(receiver)),
        }),
    )
}

// Starting a large group takes a while, and its task 0 fails (and its failure brings
// about the backend's) long before the scheduler returns its handle, the run's first
// chance to watch it. The run hears of the backend's failure first, but must report
// the frontend's, the first to occur.
#[test]
fn run_pipeline_reports_a_root_cause_that_failed_before_its_group_was_started() {
    for (name, scheduler) in all_schedulers() {
        // Starting this many task instances takes over a millisecond (a thread each
        // for the naive scheduler).
        let frontend_tasks = if name == "naive" { 256 } else { 10_000 };
        let statuses = with_timeout(name, move || {
            (0..3)
                .map(|_| {
                    let exec = compile(&hang_up_pipeline(frontend_tasks), 1).unwrap();
                    run_pipeline(scheduler.as_scheduler(), &exec, &scheduler.ctx())
                })
                .collect::<Vec<_>>()
        });
        for status in statuses {
            assert_eq!(status.err().as_deref(), Some("frontend failed"), "{name}");
        }
    }
}

/// Wraps a scheduler (as the `Scheduler` docs allow) and meters every group it
/// starts, which takes a while.
struct MeteringScheduler<'a>(&'a dyn Scheduler<Types>);

impl Scheduler<Types> for MeteringScheduler<'_> {
    fn make_task_context(&self, context: ()) -> TaskContext<Types> {
        self.0.make_task_context(context)
    }
    fn schedule_task_group(
        &self,
        group: TaskGroup<Types>,
        task_ctx: TaskContext<Types>,
    ) -> TaskGroupHandle<Types> {
        let handle = self.0.schedule_task_group(group, task_ctx);
        thread::sleep(Duration::from_millis(30)); // writing a metrics record, say
        handle
    }
    fn is_worker_thread(&self) -> bool {
        self.0.is_worker_thread()
    }
}

// The same with a small group, on a scheduler a wrapper slows down.
#[test]
fn run_pipeline_on_a_slow_wrapper_reports_the_root_cause() {
    for (name, scheduler) in all_schedulers() {
        let exec = compile(&hang_up_pipeline(2), 1).expect("valid pipeline");
        let status = with_timeout(name, move || {
            let metered = MeteringScheduler(scheduler.as_scheduler());
            run_pipeline(&metered, &exec, &metered.make_task_context(()))
        });
        assert_eq!(status.err().as_deref(), Some("frontend failed"), "{name}");
    }
}

// Both sides of a join, say: two runs on two threads share one token.
#[test]
fn one_token_cancels_every_run_using_it() {
    for (name, scheduler) in all_schedulers() {
        let scheduler: Arc<dyn Harness> = Arc::from(scheduler);
        let token = CancellationToken::new();
        let runs: Vec<_> = (0..2)
            .map(|_| {
                let calls = Arc::new(AtomicUsize::new(0));
                let exec = compile(&stuck_pipeline(&calls), 2).expect("valid pipeline");
                let (scheduler, token) = (Arc::clone(&scheduler), token.clone());
                let (tx, rx) = std::sync::mpsc::channel();
                thread::spawn(move || {
                    let ctx = scheduler.ctx();
                    let _ = tx.send(run_pipeline_with(
                        scheduler.as_scheduler(),
                        &exec,
                        &ctx,
                        &token,
                    ));
                });
                (calls, rx)
            })
            .collect();
        // Cancel once both stages are blocked.
        for (calls, _) in &runs {
            wait_until(name, "both runs block", || {
                calls.load(Ordering::SeqCst) >= 2
            });
        }
        token.cancel();
        for (_, rx) in runs {
            let status = rx
                .recv_timeout(Duration::from_secs(10))
                .unwrap_or_else(|_| panic!("{name}: a run sharing the token did not stop"));
            assert!(matches!(status, Ok(TaskStatus::Cancelled)), "{name}");
        }
    }
}

fn trivial_group(name: &str) -> TaskGroup<Types> {
    TaskGroup::new(name, Task::new(name, |_, _| Ok(TaskStatus::Finished)), 1)
}

// A task waiting for a group of its own pools would hold a worker that group needs:
// with every worker waiting, nothing runs it. The wait fails instead of deadlocking.
#[test]
fn a_pool_worker_waiting_for_its_own_pools_gets_an_error_not_a_deadlock() {
    let refused = ScheduleError::WaitFromPoolWorker.to_string();
    for cpu_threads in [1, 4] {
        let scheduler = Arc::new(AsyncDualPoolScheduler::<Types>::new(cpu_threads, 1));
        let inner = Arc::clone(&scheduler);
        let outer = TaskGroup::new(
            "Outer",
            Task::new("Outer", move |_, _| {
                inner.schedule_and_wait(trivial_group("Inner"), ())
            }),
            cpu_threads,
        );
        let status = with_timeout("async_dual_pool", move || {
            scheduler.schedule_and_wait(outer, ())
        });
        assert_eq!(
            status.err(),
            Some(refused.clone()),
            "{cpu_threads} CPU threads"
        );
    }

    // The same through run_pipeline, from the sink's frontend.
    let scheduler = Arc::new(AsyncDualPoolScheduler::<Types>::new(2, 1));
    let inner = Arc::clone(&scheduler);
    let outer = TaskGroup::new(
        "Outer",
        Task::new("Outer", move |_, _| {
            let calls = Arc::new(AtomicUsize::new(0));
            let exec = compile(&stuck_pipeline(&calls), 1).expect("valid pipeline");
            run_pipeline(&*inner, &exec, &inner.make_task_context(()))
        }),
        1,
    );
    let status = with_timeout("async_dual_pool", move || {
        scheduler.schedule_and_wait(outer, ())
    });
    assert_eq!(status.err(), Some(refused));
}

/// Wraps a scheduler (as the `Scheduler` docs allow) and counts the groups it starts.
struct CountingScheduler {
    inner: AsyncDualPoolScheduler<Types>,
    scheduled: AtomicUsize,
}

impl Scheduler<Types> for CountingScheduler {
    fn make_task_context(&self, context: ()) -> TaskContext<Types> {
        self.inner.make_task_context(context)
    }
    fn schedule_task_group(
        &self,
        group: TaskGroup<Types>,
        task_ctx: TaskContext<Types>,
    ) -> TaskGroupHandle<Types> {
        self.scheduled.fetch_add(1, Ordering::SeqCst);
        self.inner.schedule_task_group(group, task_ctx)
    }
    fn is_worker_thread(&self) -> bool {
        self.inner.is_worker_thread()
    }
}

/// Discards batches; its backend counts its steps.
struct CountedBackendSink {
    steps: Arc<AtomicUsize>,
}

impl SinkOperator<Types> for CountedBackendSink {
    fn name(&self) -> &str {
        "CountedBackendSink"
    }
    fn sink(&self, _: &TaskContext<Types>, _: ThreadId, _: Option<i64>) -> Result<OpOutput<i64>> {
        Ok(OpOutput::PipeSinkNeedsMore)
    }
    fn backend(&self) -> Option<TaskGroup<Types>> {
        let steps = Arc::clone(&self.steps);
        let task = Task::with_hint(
            "Counted",
            move |_, _| {
                steps.fetch_add(1, Ordering::SeqCst);
                Ok(TaskStatus::Finished)
            },
            TaskHint::io(),
        );
        Some(TaskGroup::new("Counted", task, 1))
    }
}

// run_pipeline on a worker of its own scheduler could only fail once it waits, and
// then could not wait for the backends it started either: one might still run after
// it returned. It refuses before starting anything instead.
#[test]
fn run_pipeline_on_a_worker_of_its_scheduler_starts_nothing() {
    let scheduler = Arc::new(CountingScheduler {
        inner: AsyncDualPoolScheduler::<Types>::new(2, 2),
        scheduled: AtomicUsize::new(0),
    });
    let (calls, steps) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let pipeline = Pipeline::<Types>::new(
        "Nested",
        vec![PipelineChannel::new(
            Arc::new(StuckSource {
                calls: Arc::clone(&calls),
            }),
            vec![],
        )],
        Arc::new(CountedBackendSink {
            steps: Arc::clone(&steps),
        }),
    );
    let exec = compile(&pipeline, 1).expect("valid pipeline");
    let inner = Arc::clone(&scheduler);
    let outer = TaskGroup::new(
        "Outer",
        Task::new("Outer", move |_, _| {
            run_pipeline(&*inner, &exec, &inner.make_task_context(()))
        }),
        1,
    );
    let (status, started) = with_timeout("async_dual_pool", move || {
        let status = scheduler.inner.schedule_and_wait(outer, ());
        (status, scheduler.scheduled.load(Ordering::SeqCst))
    });
    assert_eq!(
        status.err(),
        Some(ScheduleError::WaitFromPoolWorker.to_string())
    );
    assert_eq!(started, 0, "groups started");
    thread::sleep(Duration::from_millis(50)); // a stray backend step would show by now
    assert_eq!(steps.load(Ordering::SeqCst), 0, "backend steps");
    assert_eq!(calls.load(Ordering::SeqCst), 0, "source calls");
}

// Other waits from a worker are fine: on another scheduler's pools, and on a
// scheduler that gives every group workers of its own.
#[test]
fn a_task_may_wait_for_a_group_that_other_workers_run() {
    let other = Arc::new(AsyncDualPoolScheduler::<Types>::new(1, 1));
    let scheduler = AsyncDualPoolScheduler::<Types>::new(1, 1);
    let outer = TaskGroup::new(
        "Outer",
        Task::new("Outer", move |_, _| {
            other.schedule_and_wait(trivial_group("Inner"), ())
        }),
        1,
    );
    let status = with_timeout("async_dual_pool", move || {
        scheduler.schedule_and_wait(outer, ())
    });
    assert!(matches!(status, Ok(TaskStatus::Finished)), "{status:?}");

    for (name, scheduler) in [
        (
            "parallel_coro",
            Arc::new(ParallelCoroScheduler::<Types>::with_max_workers(1))
                as Arc<dyn Scheduler<Types> + Send + Sync>,
        ),
        (
            "sequential_coro",
            Arc::new(SequentialCoroScheduler::<Types>::default()),
        ),
        (
            "naive",
            Arc::new(NaiveParallelScheduler::<Types>::default()),
        ),
    ] {
        let inner = Arc::clone(&scheduler);
        let outer = TaskGroup::new(
            "Outer",
            Task::new("Outer", move |_, _| {
                inner.schedule_and_wait(trivial_group("Inner"), ())
            }),
            2,
        );
        let status = with_timeout(name, move || scheduler.schedule_and_wait(outer, ()));
        assert!(
            matches!(status, Ok(TaskStatus::Finished)),
            "{name}: {status:?}"
        );
    }
}
