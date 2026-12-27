//! Broken Pipeline: a protocol for batch-at-a-time execution pipelines that are driven
//! without blocking threads.
//!
//! Broken Pipeline lets any host, a new engine or an existing one, adopt pipelined,
//! non-blocking execution without reshaping its scheduler, threading model or async
//! model. The protocol assumes as little about them as it can: the host provides its
//! types, drives task groups with its own scheduler, and wakes blocked tasks with its
//! own primitives. The price is a high level of abstraction, paid on purpose.
//!
//! This crate is the Rust implementation of the protocol; the C++ implementation lives
//! in the `broken-pipeline` repository. It contains:
//!
//! - [`task`]: the [`Task`] / [`TaskGroup`] / [`TaskStatus`] protocol between a
//!   runtime and a scheduler, plus [`Resumer`] / [`Awaiter`] for non-blocking waits.
//! - [`operator`]: the [`SourceOperator`] / [`PipeOperator`] / [`SinkOperator`]
//!   callbacks and the [`OpOutput`] signal they return.
//! - [`pipeline`] and [`compile()`]: the logical [`Pipeline`] and its split into
//!   stages at implicit sources.
//! - [`pipeline_exec`]: [`PipeExec`], the reference small-step runtime that runs a
//!   stage as `dop` parallel task instances.
//! - [`lane`]: that runtime's step rules for one channel, for a host that brings the
//!   batches itself.
//! - [`traits::arrow`] (feature `arrow`, on by default): an Apache Arrow binding.
//!
//! Schedulers are not part of this crate: a host drives task groups with its own. The
//! `broken-pipeline-schedule` crate runs the protocol under four very different host
//! models to validate it; it is not meant to be adopted.
//!
//! # Guides
//!
//! - [`guide::protocol`]: terms, the task and operator protocols, stages, the reference
//!   runtime and the contracts between operators, runtime and host.
//! - [`guide::adoption`]: how a host maps its types, scheduler, threads and wake-up
//!   primitives onto the protocol, with a complete host.
//! - [`guide::design`]: the tradeoffs made on purpose, including early termination.
//!
//! # Features
//!
//! - `send` (on by default): operators, resumers, awaiters, their factories, task and
//!   continuation functions and the query context must be `Send + Sync`. Without it
//!   they need not be, for a host that runs every lane on one thread; the bounds are
//!   spelled [`MaybeSend`] and [`MaybeSync`]. The feature is global to a build: if any
//!   crate in the dependency graph enables it (`broken-pipeline-schedule` does), the
//!   bounds apply everywhere.
//! - `arrow` (on by default): the Apache Arrow binding in [`traits::arrow`].
//!
//! # Example
//!
//! ```
//! use std::sync::atomic::{AtomicI64, Ordering};
//! use std::sync::Arc;
//!
//! use broken_pipeline::{
//!     compile, BpResult, OpOutput, PipeOperator, Pipeline, PipelineChannel, PipelineTypes,
//!     SinkOperator, SourceOperator, TaskContext, ThreadId,
//! };
//!
//! struct Types;
//! impl PipelineTypes for Types {
//!     type Batch = i64;
//!     type Error = String;
//!     type Context = ();
//! }
//!
//! /// Emits 1, 2, 3 (single lane for brevity).
//! struct Numbers(AtomicI64);
//! impl SourceOperator<Types> for Numbers {
//!     fn name(&self) -> &str { "Numbers" }
//!     fn source(&self, _: &TaskContext<Types>, _: ThreadId) -> BpResult<OpOutput<i64>, Types> {
//!         let next = self.0.fetch_add(1, Ordering::SeqCst) + 1;
//!         Ok(if next <= 3 { OpOutput::SourcePipeHasMore(next) } else { OpOutput::Finished(None) })
//!     }
//! }
//!
//! struct Square;
//! impl PipeOperator<Types> for Square {
//!     fn name(&self) -> &str { "Square" }
//!     fn pipe(&self, _: &TaskContext<Types>, _: ThreadId, input: Option<i64>)
//!         -> BpResult<OpOutput<i64>, Types> {
//!         Ok(match input {
//!             Some(v) => OpOutput::PipeEven(v * v),
//!             None => OpOutput::PipeSinkNeedsMore,
//!         })
//!     }
//! }
//!
//! #[derive(Default)]
//! struct Sum(AtomicI64);
//! impl SinkOperator<Types> for Sum {
//!     fn name(&self) -> &str { "Sum" }
//!     fn sink(&self, _: &TaskContext<Types>, _: ThreadId, input: Option<i64>)
//!         -> BpResult<OpOutput<i64>, Types> {
//!         self.0.fetch_add(input.unwrap_or(0), Ordering::SeqCst);
//!         Ok(OpOutput::PipeSinkNeedsMore)
//!     }
//! }
//!
//! let sink = Arc::new(Sum::default());
//! let pipeline = Pipeline::<Types>::new(
//!     "squares",
//!     vec![PipelineChannel::new(Arc::new(Numbers(AtomicI64::new(0))), vec![Arc::new(Square)])],
//!     sink.clone(),
//! );
//! let exec = compile(&pipeline, 1).expect("a valid pipeline");
//! let stage = exec.pipelinexes()[0].pipe_exec();
//!
//! // Nothing in this pipeline blocks, so the factories are never used.
//! let ctx = TaskContext::<Types>::new(
//!     (),
//!     Arc::new(|| Err("no blocking".to_string())),
//!     Arc::new(|_| Err("no blocking".to_string())),
//! );
//! // A scheduler would do this; see `broken-pipeline-schedule`.
//! while !stage.step(&ctx, 0).unwrap().is_finished() {}
//! assert_eq!(sink.0.load(Ordering::SeqCst), 1 + 4 + 9);
//! ```

#![warn(missing_docs)]
// Without the `arrow` feature there is no `traits::arrow` to link to; link to `traits`.
#![cfg_attr(not(feature = "arrow"), doc = "[`traits::arrow`]: traits")]

mod arc_map;
pub mod compile;
pub mod guide;
pub mod lane;
mod name;
pub mod operator;
pub mod pipeline;
pub mod pipeline_exec;
pub mod task;
pub mod traits;
pub mod types;

pub use compile::{compile, CompileError};
pub use lane::{ChannelLane, LaneProgress};
pub use operator::{
    OpOutput, PipeOperator, SharedPipeOp, SharedSinkOp, SharedSourceOp, SinkOperator,
    SourceOperator,
};
pub use pipeline::{Pipeline, PipelineChannel};
pub use pipeline_exec::{PipeExec, PipelineExec, Pipelinexe, SinkExec, SourceExec};
pub use task::{
    Awaiter, Continuation, Resumer, SharedAwaiter, SharedResumer, Task, TaskContext, TaskGroup,
    TaskHint, TaskHintType, TaskStatus,
};
pub use types::{BpResult, MaybeSend, MaybeSync, PipelineTypes, TaskId, ThreadId};
