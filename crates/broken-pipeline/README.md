# broken-pipeline

`broken-pipeline` is the Rust implementation of the Broken Pipeline protocol: a
protocol for batch-at-a-time execution pipelines that are driven without blocking
threads, designed so that any host can adopt it without reshaping its scheduler,
threading model or async model.

It contains:

- the task and task-group protocol between a runtime and a host's scheduler, with
  resumers and awaiters for non-blocking waits;
- the source, pipe and sink operator protocol;
- pipeline compilation with implicit-source stage splitting;
- `PipeExec`, the reference small-step runtime (per-task-instance state, fully
  parallel).

The crate is generic over `PipelineTypes` (batch, error and query-context types) and
ships an Apache Arrow `RecordBatch` binding in `broken_pipeline::traits::arrow` behind
the default `arrow` feature. Its `Send + Sync` bounds sit behind the default `send`
feature (`MaybeSend` / `MaybeSync`); turn it off for a host that runs every lane on one
thread. The feature is global to a build: if any crate in the graph enables it, the
bounds apply everywhere.

## Guides

The `guide` module holds the protocol guide, the adoption guide and the design guide;
the same text is in [docs/](docs). Their examples run as doc tests.

## Key modules

- `types`: task and thread identifiers, the `PipelineTypes` contract, and
  `MaybeSend` / `MaybeSync`
- `task`: task context, status, resumer/awaiter protocol, task groups
- `operator`: source/pipe/sink traits and `OpOutput`
- `pipeline`: logical pipeline/channel definition
- `compile`: stage splitting around implicit sources
- `pipeline_exec`: small-step reference runtime
- `traits::arrow`: Apache Arrow `RecordBatch` binding
- `guide`: the guides

## Commands

```bash
cargo test -p broken-pipeline
cargo test -p broken-pipeline --no-default-features  # without send and arrow
cargo doc --open -p broken-pipeline
```
