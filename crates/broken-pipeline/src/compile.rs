//! Pipeline compilation: splitting a pipeline into stages at implicit sources.

use std::fmt;
use std::sync::Arc;

use crate::arc_map::{arc_id, ArcMap};
use crate::operator::{SharedPipeOp, SharedSourceOp};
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
/// The pipes after such a pipe therefore run in several stages. Each is drained once,
/// in the last stage it appears in, when all of its input has arrived
/// ([`Pipelinexe::drains`]).
///
/// Every channel reports an input id to its operators
/// ([`crate::TaskContext::input_id`]): its explicit one
/// ([`PipelineChannel::with_input_id`]), else its index in the pipeline. A channel
/// rooted at an implicit source reports the input id of the channel it was derived
/// from (the first channel that lists the pipe).
///
/// Channels may share a pipe operator (the same `Arc`) if they also share every pipe
/// after it: the pipe then has a single downstream path, and the runtime can keep its
/// per-lane contract (see [`crate::PipeExec`]).
///
/// # Errors
///
/// Returns a [`CompileError`] if `dop` is 0, if the same source operator (the same
/// `Arc`) feeds more than one channel (every channel needs its own source; this
/// includes implicit sources, which must differ from each other and from the
/// channels' sources), if a pipe appears twice in one channel, or if channels that
/// share a pipe list different pipes after it.
pub fn compile<T: PipelineTypes>(
    pipeline: &Pipeline<T>,
    dop: usize,
) -> Result<PipelineExec<T>, CompileError> {
    if dop == 0 {
        return Err(CompileError::ZeroDop {
            pipeline: pipeline.name().to_string(),
        });
    }

    // Every channel that will run: the pipeline's own, then one per implicit source.
    // Each gets an explicit input id, so that derived channels can inherit it.
    let mut channels = Vec::<CompiledChannel<T>>::with_capacity(pipeline.channels().len());
    let mut sources = ArcMap::<()>::default();
    let mut pipe_infos = ArcMap::<PipeInfo>::default();
    for (index, channel) in pipeline.channels().iter().enumerate() {
        if sources.insert(arc_id(channel.source()), ()).is_some() {
            return Err(CompileError::SharedSource {
                pipeline: pipeline.name().to_string(),
                source: channel.source().name().to_string(),
            });
        }
        let pipes = channel.pipes();
        for (position, pipe) in pipes.iter().enumerate() {
            let (first_channel, first_position) = pipe_infos
                .get_or_insert_with(arc_id(pipe), || PipeInfo {
                    first_use: (index, position),
                    implicit_channel: None,
                    last_stage: 0,
                })
                .first_use;
            if (first_channel, first_position) == (index, position) {
                continue;
            }
            if first_channel == index {
                return Err(CompileError::PipeRepeated {
                    pipeline: pipeline.name().to_string(),
                    pipe: pipe.name().to_string(),
                    channel: index,
                });
            }
            let first_tail = &pipeline.channels()[first_channel].pipes()[first_position + 1..];
            if !same_pipes(first_tail, &pipes[position + 1..]) {
                return Err(CompileError::SharedPipeDiverges {
                    pipeline: pipeline.name().to_string(),
                    pipe: pipe.name().to_string(),
                    channels: (first_channel, index),
                });
            }
        }
        channels.push(CompiledChannel {
            channel: PipelineChannel::with_input_id(
                channel.input_id().unwrap_or(index),
                Arc::clone(channel.source()),
                channel.pipes().to_vec(),
            ),
            implicit_source: None,
            feeders: Vec::new(),
        });
    }

    // Walk every channel, derived ones included (they are appended as found). A pipe's
    // implicit source is asked for once; its channel is fed by every channel that runs
    // the pipe.
    let mut index = 0;
    while index < channels.len() {
        let input_id = channels[index]
            .channel
            .input_id()
            .expect("compiled channels have explicit input ids");
        for position in 0..channels[index].channel.pipes().len() {
            let pipe = &channels[index].channel.pipes()[position];
            let info = pipe_infos.get_mut(arc_id(pipe)).expect(KNOWN_PIPE);
            let target = match info.implicit_channel {
                Some(target) => target,
                None => {
                    let target = match pipe.implicit_source() {
                        Some(implicit_source) => {
                            if sources.insert(arc_id(&implicit_source), ()).is_some() {
                                return Err(CompileError::SharedSource {
                                    pipeline: pipeline.name().to_string(),
                                    source: implicit_source.name().to_string(),
                                });
                            }
                            let tail = channels[index].channel.pipes()[position + 1..].to_vec();
                            let channel = PipelineChannel::with_input_id(
                                input_id,
                                Arc::clone(&implicit_source),
                                tail,
                            );
                            channels.push(CompiledChannel {
                                channel,
                                implicit_source: Some(implicit_source),
                                feeders: Vec::new(),
                            });
                            Some(channels.len() - 1)
                        }
                        None => None,
                    };
                    info.implicit_channel = Some(target);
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
    // channel unless the feeding relation has a cycle, which the checks above rule out:
    // every pipe has one tail, so a pipe never follows itself.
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
            "pipeline '{}': the implicit sources form a cycle",
            pipeline.name()
        );
    }

    // A pipe that runs in several stages is drained in the last of them: draining it
    // earlier would end its stream while more input is still to come.
    for (compiled, &stage_id) in channels.iter().zip(&stages) {
        for pipe in compiled.channel.pipes() {
            let info = pipe_infos.get_mut(arc_id(pipe)).expect(KNOWN_PIPE);
            info.last_stage = info.last_stage.max(stage_id);
        }
    }

    // Stage ids are dense: a stage past the first is one past the stage of a feeder.
    let num_stages = stages.iter().max().map_or(0, |last| last + 1);
    let mut pipelinexe_infos = (0..num_stages)
        .map(|_| StageInfo {
            implicit_sources: Vec::new(),
            channels: Vec::new(),
            drains: Vec::new(),
        })
        .collect::<Vec<StageInfo<T>>>();
    for (compiled, stage_id) in channels.into_iter().zip(stages) {
        let stage = &mut pipelinexe_infos[stage_id];
        stage.implicit_sources.extend(compiled.implicit_source);
        stage.drains.push(
            compiled
                .channel
                .pipes()
                .iter()
                .map(|pipe| pipe_infos.get(arc_id(pipe)).expect(KNOWN_PIPE).last_stage == stage_id)
                .collect(),
        );
        stage.channels.push(compiled.channel);
    }

    let pipelinexes = pipelinexe_infos
        .into_iter()
        .enumerate()
        .map(|(stage_id, stage)| {
            Pipelinexe::new(
                format!("pipelinexe{}({})", stage_id, pipeline.name()).into(),
                stage.channels,
                stage.implicit_sources,
                stage.drains,
                Arc::clone(pipeline.sink()),
                dop,
            )
        })
        .collect::<Vec<_>>();

    let sink = SinkExec {
        frontend: pipeline.sink().frontend(),
        backend: pipeline.sink().backend(),
    };

    Ok(PipelineExec::new(
        pipeline.shared_name(),
        sink,
        pipelinexes,
        dop,
    ))
}

/// Why [`compile()`] rejected a pipeline.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum CompileError {
    /// `dop` was 0: a stage needs at least one task instance.
    ZeroDop {
        /// Name of the rejected pipeline.
        pipeline: String,
    },
    /// The same source operator (the same `Arc`) feeds more than one channel. Every
    /// channel needs its own source.
    SharedSource {
        /// Name of the rejected pipeline.
        pipeline: String,
        /// Name of the shared source.
        source: String,
    },
    /// A pipe appears twice in one channel.
    PipeRepeated {
        /// Name of the rejected pipeline.
        pipeline: String,
        /// Name of the repeated pipe.
        pipe: String,
        /// Index of the channel in the pipeline.
        channel: usize,
    },
    /// Two channels share a pipe but list different pipes after it. Channels that share
    /// a pipe must share every pipe after it.
    SharedPipeDiverges {
        /// Name of the rejected pipeline.
        pipeline: String,
        /// Name of the shared pipe.
        pipe: String,
        /// Indices of the two channels in the pipeline.
        channels: (usize, usize),
    },
}

impl fmt::Display for CompileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CompileError::ZeroDop { pipeline } => {
                write!(f, "pipeline '{pipeline}': dop must be at least 1")
            }
            CompileError::SharedSource { pipeline, source } => write!(
                f,
                "pipeline '{pipeline}': source '{source}' feeds more than one channel; \
                 every channel needs its own source"
            ),
            CompileError::PipeRepeated {
                pipeline,
                pipe,
                channel,
            } => write!(
                f,
                "pipeline '{pipeline}': pipe '{pipe}' appears twice in channel {channel}"
            ),
            CompileError::SharedPipeDiverges {
                pipeline,
                pipe,
                channels: (first, second),
            } => write!(
                f,
                "pipeline '{pipeline}': pipe '{pipe}' is followed by different pipes in \
                 channel {first} and channel {second}; channels that share a pipe must \
                 share every pipe after it"
            ),
        }
    }
}

impl std::error::Error for CompileError {}

/// Implicit sources run the pipes after their own pipe, so the pipeline's channels list
/// every pipe there is.
const KNOWN_PIPE: &str = "every pipe is listed by a channel of the pipeline";

/// What compilation knows about one distinct pipe.
struct PipeInfo {
    /// The first channel listing the pipe, and its position there.
    first_use: (usize, usize),
    /// Once the pipe was asked for its implicit source: the channel rooted at it, if any.
    implicit_channel: Option<Option<usize>>,
    /// The last stage the pipe runs in.
    last_stage: usize,
}

struct StageInfo<T: PipelineTypes> {
    implicit_sources: Vec<SharedSourceOp<T>>,
    channels: Vec<PipelineChannel<T>>,
    /// Per channel and pipe position: whether this stage drains the pipe.
    drains: Vec<Vec<bool>>,
}

struct CompiledChannel<T: PipelineTypes> {
    channel: PipelineChannel<T>,
    /// The implicit source the channel is rooted at, for a derived channel.
    implicit_source: Option<SharedSourceOp<T>>,
    /// The channels that run the pipe whose implicit source this channel is rooted at.
    feeders: Vec<usize>,
}

/// Whether two channels list the same pipes (the same `Arc`s) in the same order.
fn same_pipes<T: PipelineTypes>(left: &[SharedPipeOp<T>], right: &[SharedPipeOp<T>]) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .all(|(left, right)| arc_id(left) == arc_id(right))
}
