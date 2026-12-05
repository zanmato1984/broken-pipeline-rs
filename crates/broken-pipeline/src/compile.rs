//! Pipeline compilation: splitting a pipeline into stages at implicit sources.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use crate::operator::SharedSourceOp;
use crate::pipeline::{Pipeline, PipelineChannel};
use crate::pipeline_exec::{PipelineExec, Pipelinexe, SinkExec};
use crate::types::PipelineTypes;

/// Compiles `pipeline` into ordered stages ([`Pipelinexe`]s) for `dop` task
/// instances each.
///
/// A pipe whose [`crate::PipeOperator::implicit_source`] returns a source splits the
/// pipeline: a new channel, rooted at the implicit source and continuing with the pipes
/// after that pipe (in the first channel that lists it), runs in a later stage. That
/// stage comes after every stage in which the pipe receives input, so the implicit
/// source runs only once the pipe has seen all of its input, even when several
/// channels share the pipe. Stage 0 holds the pipeline's own channels; each further
/// stage is one past the latest stage feeding any of its channels. Implicit sources
/// are owned by the stage that runs them.
///
/// # Panics
///
/// - if `dop` is 0;
/// - if the same source operator (the same `Arc`) feeds more than one channel: every
///   channel needs its own source;
/// - if a pipe appears twice on one path, so that it would feed its own implicit
///   source.
pub fn compile<T: PipelineTypes>(pipeline: &Pipeline<T>, dop: usize) -> PipelineExec<T> {
    assert!(
        dop > 0,
        "pipeline '{}': dop must be at least 1",
        pipeline.name()
    );

    // Every channel that will run: the pipeline's own, then one per implicit source.
    let mut channels = Vec::<CompiledChannel<T>>::new();
    let mut sources = HashSet::<usize>::new();
    for channel in pipeline.channels() {
        assert!(
            sources.insert(arc_id(channel.source())),
            "pipeline '{}': source '{}' feeds more than one channel",
            pipeline.name(),
            channel.source().name(),
        );
        channels.push(CompiledChannel {
            channel: channel.clone(),
            implicit_source: None,
            feeders: Vec::new(),
        });
    }

    // Walk every channel, derived ones included (they are appended as found). A pipe's
    // implicit source is asked for once; its channel is fed by every channel that runs
    // the pipe.
    let mut implicit_channel_of_pipe = HashMap::<usize, Option<usize>>::new();
    let mut index = 0;
    while index < channels.len() {
        let pipes = channels[index].channel.pipes().to_vec();
        let input_id = channels[index].channel.input_id();
        for (position, pipe) in pipes.iter().enumerate() {
            let target = match implicit_channel_of_pipe.get(&arc_id(pipe)) {
                Some(target) => *target,
                None => {
                    let target = pipe.implicit_source().map(|implicit_source| {
                        let tail = pipes[position + 1..].to_vec();
                        let channel = match input_id {
                            Some(input_id) => PipelineChannel::with_input_id(
                                input_id,
                                Arc::clone(&implicit_source),
                                tail,
                            ),
                            None => PipelineChannel::new(Arc::clone(&implicit_source), tail),
                        };
                        channels.push(CompiledChannel {
                            channel,
                            implicit_source: Some(implicit_source),
                            feeders: Vec::new(),
                        });
                        channels.len() - 1
                    });
                    implicit_channel_of_pipe.insert(arc_id(pipe), target);
                    target
                }
            };
            if let Some(target) = target {
                channels[target].feeders.push(index);
            }
        }
        index += 1;
    }

    // Stage of a channel: 0 for the pipeline's own, else one past its latest feeder
    // (the longest path). Relaxation reaches the fixed point within one round per
    // channel unless the feeding relation has a cycle.
    let mut stages = vec![0usize; channels.len()];
    let mut rounds = 0;
    loop {
        let mut changed = false;
        for target in 0..channels.len() {
            for &feeder in &channels[target].feeders {
                if stages[target] <= stages[feeder] {
                    stages[target] = stages[feeder] + 1;
                    changed = true;
                }
            }
        }
        if !changed {
            break;
        }
        rounds += 1;
        assert!(
            rounds <= channels.len(),
            "pipeline '{}': a pipe appears twice on one path and would feed its own \
             implicit source",
            pipeline.name(),
        );
    }

    let mut pipelinexe_infos =
        BTreeMap::<usize, (Vec<SharedSourceOp<T>>, Vec<PipelineChannel<T>>)>::new();
    for (compiled, stage_id) in channels.into_iter().zip(stages) {
        let stage = pipelinexe_infos.entry(stage_id).or_default();
        stage.0.extend(compiled.implicit_source);
        stage.1.push(compiled.channel);
    }

    let pipelinexes = pipelinexe_infos
        .into_iter()
        .map(|(stage_id, (implicit_sources, channels))| {
            Pipelinexe::new(
                format!("pipelinexe{}({})", stage_id, pipeline.name()),
                channels,
                implicit_sources,
                Arc::clone(pipeline.sink()),
                dop,
            )
        })
        .collect::<Vec<_>>();

    let sink = SinkExec {
        frontend: pipeline.sink().frontend(),
        backend: pipeline.sink().backend(),
    };

    PipelineExec::new(pipeline.name().to_string(), sink, pipelinexes, dop)
}

struct CompiledChannel<T: PipelineTypes> {
    channel: PipelineChannel<T>,
    /// The implicit source the channel is rooted at, for a derived channel.
    implicit_source: Option<SharedSourceOp<T>>,
    /// The channels that run the pipe whose implicit source this channel is rooted at.
    feeders: Vec<usize>,
}

fn arc_id<T: ?Sized>(value: &Arc<T>) -> usize {
    Arc::as_ptr(value) as *const () as usize
}
