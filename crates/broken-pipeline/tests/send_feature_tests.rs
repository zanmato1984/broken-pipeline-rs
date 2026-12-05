//! The `send` feature.
//!
//! Without it, operators, resumers, awaiters, their factories, task and continuation
//! functions and the query context may hold `Rc`s and `Cell`s, as long as the host
//! runs every lane on one thread. With it, the handles a scheduler moves between
//! threads are `Send + Sync`.
//!
//! `cargo test -p broken-pipeline --no-default-features` runs the tests without
//! `send`. A workspace build always has `send` on, because `broken-pipeline-schedule`
//! enables it and features are unified.

use std::sync::Arc;

use broken_pipeline::task::{AwaiterFactory, ResumerFactory};
use broken_pipeline::{PipelineTypes, SharedAwaiter, SharedResumer, TaskContext};

struct PlainTypes;

impl PipelineTypes for PlainTypes {
    type Batch = i64;
    type Error = String;
    type Context = ();
}

/// Closures coerce to the factory types, their parameter and return types inferred
/// from the factory's signature (a method is called on `resumers` before anything
/// else could pin down its type).
#[test]
fn factory_closures_infer_their_signatures() {
    let resumer_factory: ResumerFactory<PlainTypes> = Arc::new(|| Err("no resumers".to_string()));
    let awaiter_factory: AwaiterFactory<PlainTypes> =
        Arc::new(|resumers| Err(format!("{} resumers", resumers.len())));
    let ctx = TaskContext::<PlainTypes>::new((), resumer_factory, awaiter_factory);

    assert_eq!(ctx.make_resumer().err(), Some("no resumers".to_string()));
    assert_eq!(
        ctx.make_awaiter(Vec::new()).err(),
        Some("0 resumers".to_string())
    );

    // The same, inferred from `TaskContext::new`'s parameter types.
    let ctx = TaskContext::<PlainTypes>::new(
        (),
        Arc::new(|| Err("none".to_string())),
        Arc::new(|resumers| Err(format!("{}", resumers.is_empty()))),
    );
    assert_eq!(ctx.make_awaiter(Vec::new()).err(), Some("true".to_string()));
}

#[cfg(feature = "send")]
mod with_send {
    use super::*;

    use broken_pipeline::{
        Continuation, PipeExec, PipelineExec, SharedPipeOp, SharedSinkOp, SharedSourceOp, Task,
        TaskGroup, TaskStatus,
    };

    fn assert_send_sync<X: Send + Sync + ?Sized>() {}

    /// What the schedulers move between threads stays `Send + Sync`.
    #[test]
    fn handles_are_send_and_sync() {
        assert_send_sync::<SharedResumer>();
        assert_send_sync::<SharedAwaiter>();
        assert_send_sync::<ResumerFactory<PlainTypes>>();
        assert_send_sync::<AwaiterFactory<PlainTypes>>();
        assert_send_sync::<TaskContext<PlainTypes>>();
        assert_send_sync::<TaskStatus>();
        assert_send_sync::<Task<PlainTypes>>();
        assert_send_sync::<Continuation<PlainTypes>>();
        assert_send_sync::<TaskGroup<PlainTypes>>();
        assert_send_sync::<SharedSourceOp<PlainTypes>>();
        assert_send_sync::<SharedPipeOp<PlainTypes>>();
        assert_send_sync::<SharedSinkOp<PlainTypes>>();
        assert_send_sync::<PipeExec<PlainTypes>>();
        assert_send_sync::<PipelineExec<PlainTypes>>();
    }
}

// The handles (`SharedSourceOp`, `ResumerFactory`, ...) are `Arc`s whatever the
// feature, so values that are not `Send` go into an `Arc` here.
#[cfg(not(feature = "send"))]
#[allow(clippy::arc_with_non_send_sync)]
mod without_send {
    use super::*;

    use std::any::Any;
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    use broken_pipeline::{
        compile, Awaiter, BpResult, Continuation, OpOutput, PipeOperator, Pipeline,
        PipelineChannel, Resumer, SinkOperator, SourceOperator, Task, TaskGroup, TaskStatus,
        ThreadId,
    };

    struct LocalTypes;

    impl PipelineTypes for LocalTypes {
        type Batch = Rc<i64>;
        type Error = String;
        /// The query context is a log only this thread writes to.
        type Context = Rc<RefCell<Vec<String>>>;
    }

    /// Not `Sync`: a `Cell`.
    #[derive(Default)]
    struct LocalResumer {
        resumed: Cell<bool>,
    }

    impl Resumer for LocalResumer {
        fn resume(&self) {
            self.resumed.set(true);
        }

        fn is_resumed(&self) -> bool {
            self.resumed.get()
        }

        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    /// Not `Send`: an `Rc`.
    struct LocalAwaiter {
        resumers: Rc<Vec<SharedResumer>>,
    }

    impl Awaiter for LocalAwaiter {
        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    /// Emits 1..=end, shared by every lane through an `Rc`.
    struct Counter {
        next: Rc<Cell<i64>>,
        end: i64,
    }

    impl SourceOperator<LocalTypes> for Counter {
        fn name(&self) -> &str {
            "Counter"
        }

        fn source(
            &self,
            _: &TaskContext<LocalTypes>,
            _: ThreadId,
        ) -> BpResult<OpOutput<Rc<i64>>, LocalTypes> {
            let value = self.next.get();
            if value > self.end {
                return Ok(OpOutput::Finished(None));
            }
            self.next.set(value + 1);
            Ok(OpOutput::SourcePipeHasMore(Rc::new(value)))
        }
    }

    struct Double {
        calls: Rc<Cell<usize>>,
    }

    impl PipeOperator<LocalTypes> for Double {
        fn name(&self) -> &str {
            "Double"
        }

        fn pipe(
            &self,
            _: &TaskContext<LocalTypes>,
            _: ThreadId,
            input: Option<Rc<i64>>,
        ) -> BpResult<OpOutput<Rc<i64>>, LocalTypes> {
            self.calls.set(self.calls.get() + 1);
            Ok(match input {
                Some(value) => OpOutput::PipeEven(Rc::new(*value * 2)),
                None => OpOutput::PipeSinkNeedsMore,
            })
        }
    }

    /// Sums its input; blocks once, on the first batch, until resumed.
    struct BlockOnceSum {
        sum: Rc<Cell<i64>>,
        blocked: Cell<bool>,
    }

    impl SinkOperator<LocalTypes> for BlockOnceSum {
        fn name(&self) -> &str {
            "BlockOnceSum"
        }

        fn sink(
            &self,
            ctx: &TaskContext<LocalTypes>,
            thread_id: ThreadId,
            input: Option<Rc<i64>>,
        ) -> BpResult<OpOutput<Rc<i64>>, LocalTypes> {
            if let Some(value) = input {
                self.sum.set(self.sum.get() + *value);
                if !self.blocked.replace(true) {
                    ctx.context()
                        .borrow_mut()
                        .push(format!("blocked on lane {thread_id}"));
                    return Ok(OpOutput::Blocked(ctx.make_resumer()?));
                }
            }
            Ok(OpOutput::PipeSinkNeedsMore)
        }
    }

    /// An operator holding an `Rc`, stepped through `PipeExec`'s task group on one
    /// thread, with a context, resumer, awaiter, factories, task and continuation that
    /// are not `Send` either.
    #[test]
    fn rc_operators_run_on_one_thread() {
        let next = Rc::new(Cell::new(1));
        let calls = Rc::new(Cell::new(0));
        let sum = Rc::new(Cell::new(0));
        let pipeline = Pipeline::<LocalTypes>::new(
            "local",
            vec![PipelineChannel::new(
                Arc::new(Counter {
                    next: Rc::clone(&next),
                    end: 6,
                }),
                vec![Arc::new(Double {
                    calls: Rc::clone(&calls),
                })],
            )],
            Arc::new(BlockOnceSum {
                sum: Rc::clone(&sum),
                blocked: Cell::new(false),
            }),
        );
        let dop = 2;
        let exec = compile(&pipeline, dop).expect("a valid pipeline");
        let stage = exec.pipelinexes()[0].pipe_exec();

        let made_resumers = Rc::new(Cell::new(0));
        let made_awaiters = Rc::new(Cell::new(0));
        let log = Rc::new(RefCell::new(Vec::new()));
        let ctx = TaskContext::<LocalTypes>::new(
            Rc::clone(&log),
            Arc::new({
                let made_resumers = Rc::clone(&made_resumers);
                move || {
                    made_resumers.set(made_resumers.get() + 1);
                    Ok(Arc::new(LocalResumer::default()) as SharedResumer)
                }
            }),
            Arc::new({
                let made_awaiters = Rc::clone(&made_awaiters);
                move |resumers| {
                    made_awaiters.set(made_awaiters.get() + 1);
                    Ok(Arc::new(LocalAwaiter {
                        resumers: Rc::new(resumers),
                    }) as SharedAwaiter)
                }
            }),
        );

        // A task and a continuation capturing an `Rc`, around the stage's task.
        let stage_task = stage.task_group().task().clone();
        let steps = Rc::new(Cell::new(0));
        let task = Task::<LocalTypes>::new("counted", {
            let steps = Rc::clone(&steps);
            move |ctx, lane| {
                steps.set(steps.get() + 1);
                stage_task.run(ctx, lane)
            }
        });
        let continued = Rc::new(Cell::new(false));
        let continuation = Continuation::<LocalTypes>::new("done", {
            let continued = Rc::clone(&continued);
            move |ctx| {
                ctx.context().borrow_mut().push("continued".to_string());
                continued.set(true);
                Ok(TaskStatus::Finished)
            }
        });
        let group = TaskGroup::with_continuation("local", task, dop, continuation);

        // A one-thread scheduler: step the lanes round-robin, resuming what blocks.
        let mut finished = vec![false; dop];
        let mut blocked = 0;
        while finished.iter().any(|done| !done) {
            for (lane, done) in finished.iter_mut().enumerate() {
                if *done {
                    continue;
                }
                match group.task().run(&ctx, lane).expect("no errors") {
                    TaskStatus::Continue => {}
                    TaskStatus::Finished => *done = true,
                    TaskStatus::Blocked(awaiter) => {
                        blocked += 1;
                        let awaiter = awaiter
                            .as_any()
                            .downcast_ref::<LocalAwaiter>()
                            .expect("our awaiter");
                        for resumer in awaiter.resumers.iter() {
                            resumer.resume();
                        }
                    }
                    other => panic!("unexpected status {other}"),
                }
            }
        }
        let status = group
            .continuation()
            .expect("a continuation")
            .run(&ctx)
            .expect("no errors");

        assert!(status.is_finished());
        assert_eq!(sum.get(), 2 * (1 + 2 + 3 + 4 + 5 + 6));
        assert_eq!(next.get(), 7);
        assert!(calls.get() >= 6);
        assert_eq!(blocked, 1);
        assert_eq!(made_resumers.get(), 1);
        assert_eq!(made_awaiters.get(), 1);
        assert!(steps.get() > 6);
        assert!(continued.get());
        let log = log.borrow();
        assert_eq!(log.len(), 2, "{log:?}");
        assert!(log[0].starts_with("blocked on lane "), "{log:?}");
        assert_eq!(log[1], "continued");
    }
}
