# broken-pipeline

`broken-pipeline` is the Rust port of the Broken Pipeline core protocol.
It preserves the C++ layering around:

- task/task-group scheduling contracts
- source/pipe/sink operator protocols
- pipeline compilation with implicit-source stage splitting
- the reference `PipeExec` runtime (per-task-instance state, fully parallel)

The crate is generic over `PipelineTypes` (batch, error and query-context types) and
ships an Apache Arrow `RecordBatch` binding in `broken_pipeline::traits::arrow`
behind the default `arrow` feature.

## Key modules

- `types`: task and thread identifiers plus the `PipelineTypes` contract
- `task`: task context, status, resumer/awaiter protocol, task groups
- `operator`: source/pipe/sink traits and `OpOutput`
- `pipeline`: logical pipeline/channel definition
- `compile`: stage splitting around implicit sources
- `pipeline_exec`: small-step reference runtime
- `traits::arrow`: Apache Arrow `RecordBatch` binding

## Commands

```bash
cargo test -p broken-pipeline
cargo doc --open -p broken-pipeline
```
