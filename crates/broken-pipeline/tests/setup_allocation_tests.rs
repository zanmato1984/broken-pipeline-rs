//! How often a pipeline goes to the heap before its first batch.
//!
//! A host that compiles a pipeline per request pays for this once per request, whatever
//! the number of rows. The counts are exact on purpose: a change that adds one shows up
//! here, on any machine and under any load.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::Arc;

use broken_pipeline::{
    compile, BpResult, OpOutput, PipeOperator, Pipeline, PipelineChannel, PipelineTypes,
    SharedPipeOp, SinkOperator, SourceOperator, TaskContext, ThreadId,
};
use broken_pipeline::{Continuation, Task, TaskGroup, TaskStatus};

thread_local!(static ALLOCATIONS: Cell<usize> = const { Cell::new(0) });

struct Counting;

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCATIONS.with(|count| count.set(count.get() + 1));
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, at: *mut u8, layout: Layout) {
        unsafe { System.dealloc(at, layout) }
    }
    unsafe fn realloc(&self, at: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        ALLOCATIONS.with(|count| count.set(count.get() + 1));
        unsafe { System.realloc(at, layout, size) }
    }
}

#[global_allocator]
static COUNTING: Counting = Counting;

fn counted<R>(run: impl FnOnce() -> R) -> (R, usize) {
    let before = ALLOCATIONS.with(Cell::get);
    let result = run();
    (result, ALLOCATIONS.with(Cell::get) - before)
}

struct Types;

impl PipelineTypes for Types {
    type Batch = i64;
    type Error = String;
    type Context = ();
}

type Output = BpResult<OpOutput<i64>, Types>;

/// The operators are not zero-sized, as real ones are not.
struct Empty(#[allow(dead_code)] usize);

impl SourceOperator<Types> for Empty {
    fn name(&self) -> &str {
        "Empty"
    }
    fn source(&self, _: &TaskContext<Types>, _: ThreadId) -> Output {
        Ok(OpOutput::Finished(None))
    }
}

struct Forward(#[allow(dead_code)] usize);

impl PipeOperator<Types> for Forward {
    fn name(&self) -> &str {
        "Forward"
    }
    fn pipe(&self, _: &TaskContext<Types>, _: ThreadId, input: Option<i64>) -> Output {
        Ok(input.map_or(OpOutput::PipeSinkNeedsMore, OpOutput::PipeEven))
    }
}

struct Discard;

impl SinkOperator<Types> for Discard {
    fn name(&self) -> &str {
        "Discard"
    }
    fn sink(&self, _: &TaskContext<Types>, _: ThreadId, _: Option<i64>) -> Output {
        Ok(OpOutput::PipeSinkNeedsMore)
    }
}

/// Allocations of `compile`, of starting the only stage, and of running every lane to
/// its end, for `channels` channels that share two pipes.
fn allocations(channels: usize, lanes: usize) -> [usize; 3] {
    let shared: Vec<SharedPipeOp<Types>> = vec![Arc::new(Forward(0)), Arc::new(Forward(1))];
    let inputs = (0..channels)
        .map(|id| PipelineChannel::new(Arc::new(Empty(id)), shared.clone()))
        .collect();
    let pipeline = Pipeline::<Types>::new("setup", inputs, Arc::new(Discard));
    let ctx = TaskContext::<Types>::new(
        (),
        Arc::new(|| Err("no wait".into())),
        Arc::new(|_| Err("no wait".into())),
    );
    let (exec, compiled) = counted(|| compile(&pipeline, lanes).unwrap());
    let (group, started) = counted(|| exec.pipelinexes()[0].pipe_exec().task_group());
    let ((), run) = counted(|| {
        for lane in 0..lanes {
            while !group.task().run(&ctx, lane).unwrap().is_finished() {}
        }
    });
    [compiled, started, run]
}

/// Apple's standard mutex allocates when it is first locked, one per lane.
const LOCK: usize = if cfg!(target_vendor = "apple") { 1 } else { 0 };

#[test]
fn a_single_channel_costs_the_same_for_any_number_of_lanes() {
    for lanes in [1, 4, 64] {
        assert_eq!(allocations(1, lanes), [7, 2, LOCK * lanes], "{lanes} lanes");
    }
}

#[test]
fn each_further_channel_costs_its_own_pipe_list() {
    // Every lane keeps the state of its further channels and of the shared pipes apart.
    assert_eq!(allocations(3, 1), [10, 2, 2 + LOCK]);
    assert_eq!(allocations(3, 4), [10, 2, 4 * (2 + LOCK)]);
}

/// The query context stays a block of its own, because the host can share it.
#[test]
fn a_context_of_plain_functions_takes_two_blocks() {
    let (ctx, blocks) = counted(|| {
        TaskContext::<Types>::with_functions(
            (),
            || Err("no resumer".into()),
            |resumers| Err(format!("no awaiter for {}", resumers.len())),
        )
    });
    assert_eq!(blocks, 2);
    let (resumer, awaiter) = (ctx.make_resumer(), ctx.make_awaiter(vec![]));
    assert_eq!(resumer.err().as_deref(), Some("no resumer"));
    assert_eq!(awaiter.err().as_deref(), Some("no awaiter for 0"));
}

#[test]
fn a_static_name_is_not_copied() {
    // The functions are not zero-sized, as real ones are not.
    let steps = 1;
    let (group, blocks) = counted(|| {
        let task = Task::with_static_name("merge", move |_: &TaskContext<Types>, id| {
            assert!(id < steps);
            Ok(TaskStatus::Finished)
        });
        let last = Continuation::with_static_name("publish", move |_: &TaskContext<Types>| {
            assert_eq!(steps, 1);
            Ok(TaskStatus::Finished)
        });
        TaskGroup::with_static_name("finish", task, steps, Some(last))
    });
    // One for each function.
    assert_eq!(blocks, 2);
    let last = group.continuation().unwrap();
    let names = [group.name(), group.task().name(), last.name()];
    assert_eq!(names, ["finish", "merge", "publish"]);
    let ctx = TaskContext::with_functions((), || Err(String::new()), |_| Err(String::new()));
    assert!(group.task().run(&ctx, 0).unwrap().is_finished());
    assert!(last.run(&ctx).unwrap().is_finished());
}
