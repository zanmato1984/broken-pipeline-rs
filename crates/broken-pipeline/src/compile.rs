//! Pipeline compilation: splitting a pipeline into stages at implicit sources.

use std::fmt;
use std::sync::Arc;

use crate::arc_map::{arc_id, ArcMap, ArcSet};
use crate::name::Name;
use crate::operator::{SharedPipeOp, SharedSinkOp};
use crate::pipeline::{Pipeline, PipelineChannel};
use crate::pipeline_exec::{ChannelRun, PipeRun, PipelineExec, Pipelinexe, SinkExec, Stage};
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
    let own = pipeline.channels();
    let mut channels = Vec::<PipelineChannel<T>>::with_capacity(own.len());
    let mut runs = Vec::<ChannelRun>::with_capacity(own.len());
    let mut sources = ArcSet::default();
    let mut pipe_infos = ArcMap::<PipeInfo>::with_capacity(count_pipes(own));
    for (index, channel) in own.iter().enumerate() {
        if own.len() > 1 && !sources.insert(arc_id(channel.source())) {
            return Err(CompileError::SharedSource {
                pipeline: pipeline.name().to_string(),
                source: channel.source().name().to_string(),
            });
        }
        let pipes = channel.pipes();
        for (position, pipe) in pipes.iter().enumerate() {
            let (first_channel, first_position) = pipe_infos
                .get_or_insert_with(arc_id(pipe), || PipeInfo::new((index, position)))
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
            let first_tail = &own[first_channel].pipes()[first_position + 1..];
            if !same_pipes(first_tail, &pipes[position + 1..]) {
                return Err(CompileError::SharedPipeDiverges {
                    pipeline: pipeline.name().to_string(),
                    pipe: pipe.name().to_string(),
                    channels: (first_channel, index),
                });
            }
        }
        channels.push(PipelineChannel::with_input_id(
            channel.input_id().unwrap_or(index),
            Arc::clone(channel.source()),
            channel.pipes().to_vec(),
        ));
        runs.push(ChannelRun::default());
    }

    // Walk every channel, derived ones included (they are appended as found). A pipe's
    // implicit source is asked for once; its channel is fed by every channel that runs
    // the pipe.
    let mut index = 0;
    while index < channels.len() {
        for position in 0..channels[index].pipes().len() {
            let channel = &channels[index];
            let pipe = &channel.pipes()[position];
            let info = pipe_infos.get_mut(arc_id(pipe)).expect(KNOWN_PIPE);
            if info.asked {
                continue;
            }
            info.asked = true;
            let Some(implicit_source) = pipe.implicit_source() else {
                continue;
            };
            let id = arc_id(&implicit_source);
            if channels.iter().any(|known| arc_id(known.source()) == id) {
                return Err(CompileError::SharedSource {
                    pipeline: pipeline.name().to_string(),
                    source: implicit_source.name().to_string(),
                });
            }
            info.implicit_channel = Some(channels.len());
            let derived = PipelineChannel::with_input_id(
                channel
                    .input_id()
                    .expect("compiled channels have explicit input ids"),
                implicit_source,
                channel.pipes()[position + 1..].to_vec(),
            );
            channels.push(derived);
            runs.push(ChannelRun {
                implicit: true,
                ..ChannelRun::default()
            });
        }
        index += 1;
    }

    if channels.len() > own.len() {
        assign_stages(pipeline.name(), &channels, &mut runs, &pipe_infos);
        if !runs.is_sorted_by_key(|run| run.stage) {
            let mut stages = channels.into_iter().zip(runs).collect::<Vec<_>>();
            stages.sort_by_key(|(_, run)| run.stage);
            (channels, runs) = stages.into_iter().unzip();
        }
        // A pipe that runs in several stages is drained in the last of them: draining it
        // earlier would end its stream while more input is still to come.
        for (channel, run) in channels.iter().zip(&runs) {
            for pipe in channel.pipes() {
                let info = pipe_infos.get_mut(arc_id(pipe)).expect(KNOWN_PIPE);
                info.last_stage = run.stage;
            }
        }
    }

    // Stage ids are dense: a stage past the first is one past the stage of a feeder.
    // Each stage owns its channels, so that running a late stage does not keep the
    // operators of the earlier ones alive.
    let num_stages = runs.last().map_or(0, |last| last.stage + 1);
    let mut pipelinexes = Vec::<Pipelinexe<T>>::with_capacity(num_stages);
    for stage_id in 0..num_stages {
        let len = runs.iter().take_while(|run| run.stage == stage_id).count();
        let (channels, runs) = if len == runs.len() {
            (std::mem::take(&mut channels), std::mem::take(&mut runs))
        } else {
            (channels.drain(..len).collect(), runs.drain(..len).collect())
        };
        pipelinexes.push(Pipelinexe::new(
            Name::stage(pipeline.shared_name(), stage_id),
            describe_stage(channels, runs, &mut pipe_infos, pipeline.sink()),
            dop,
        ));
    }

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

/// Stage of a channel: 0 for the pipeline's own, else one past the latest channel that
/// runs the pipe it is rooted at (the longest path). Relaxation reaches the fixed point
/// within one round per channel unless that relation has a cycle, which [`compile()`]'s
/// checks rule out: every pipe has one tail, so a pipe never follows itself.
fn assign_stages<T: PipelineTypes>(
    pipeline: &str,
    channels: &[PipelineChannel<T>],
    runs: &mut [ChannelRun],
    pipe_infos: &ArcMap<PipeInfo>,
) {
    let mut rounds = 0;
    loop {
        let mut changed = false;
        for (feeder, channel) in channels.iter().enumerate() {
            for pipe in channel.pipes() {
                let info = pipe_infos.get(arc_id(pipe)).expect(KNOWN_PIPE);
                if let Some(target) = info.implicit_channel {
                    if runs[target].stage <= runs[feeder].stage {
                        runs[target].stage = runs[feeder].stage + 1;
                        changed = true;
                    }
                }
            }
        }
        if !changed {
            return;
        }
        rounds += 1;
        assert!(
            rounds <= channels.len(),
            "pipeline '{pipeline}': the implicit sources form a cycle"
        );
    }
}

/// Describes how one stage's `channels` run their pipes.
///
/// A pipe's inputs are the channels that start with it and the distinct pipes before it.
/// Channels that share a pipe share every pipe after it, so the first channel to list a
/// pipe is also the one that counts it as an input of the next pipe.
fn describe_stage<T: PipelineTypes>(
    channels: Vec<PipelineChannel<T>>,
    mut runs: Vec<ChannelRun>,
    pipe_infos: &mut ArcMap<PipeInfo>,
    sink: &SharedSinkOp<T>,
) -> Stage<T> {
    let stage = runs[0].stage;
    for channel in &channels {
        let mut new_input = true;
        for pipe in channel.pipes() {
            let info = pipe_infos.get_mut(arc_id(pipe)).expect(KNOWN_PIPE);
            let first = info.uses.stage != Some(stage);
            if first {
                info.uses = PipeUses {
                    stage: Some(stage),
                    ..PipeUses::default()
                };
            }
            info.uses.channels += 1;
            info.uses.inputs += usize::from(new_input);
            new_input = first;
        }
    }
    let mut pipes = Vec::with_capacity(count_pipes(&channels));
    let mut num_shared = 0;
    for (channel, run) in channels.iter().zip(&mut runs) {
        run.first_pipe = pipes.len();
        for pipe in channel.pipes() {
            let info = pipe_infos.get_mut(arc_id(pipe)).expect(KNOWN_PIPE);
            if info.uses.channels > 1 {
                run.shares_pipes = true;
                info.uses.shared.get_or_insert_with(|| {
                    num_shared += 1;
                    num_shared - 1
                });
            }
            pipes.push(PipeRun {
                drained: info.last_stage == stage,
                shared: info.uses.shared,
                num_inputs: info.uses.inputs,
            });
        }
    }
    Stage {
        channels,
        runs,
        pipes,
        num_shared,
        sink: Arc::clone(sink),
    }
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
    /// Whether the pipe was asked for its implicit source.
    asked: bool,
    /// The channel rooted at the pipe's implicit source, if it has one.
    implicit_channel: Option<usize>,
    /// The last stage the pipe runs in.
    last_stage: usize,
    uses: PipeUses,
}

impl PipeInfo {
    fn new(first_use: (usize, usize)) -> Self {
        Self {
            first_use,
            asked: false,
            implicit_channel: None,
            last_stage: 0,
            uses: PipeUses::default(),
        }
    }
}

/// How the channels of the stage described last use one distinct pipe.
#[derive(Default)]
struct PipeUses {
    stage: Option<usize>,
    /// How many channels list the pipe.
    channels: usize,
    /// How many distinct inputs (a channel's source, or the pipe before it) feed it.
    inputs: usize,
    /// The pipe's index among the stage's shared pipes.
    shared: Option<usize>,
}

fn count_pipes<T: PipelineTypes>(channels: &[PipelineChannel<T>]) -> usize {
    channels.iter().map(|channel| channel.pipes().len()).sum()
}

/// Whether two channels list the same pipes (the same `Arc`s) in the same order.
fn same_pipes<T: PipelineTypes>(left: &[SharedPipeOp<T>], right: &[SharedPipeOp<T>]) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .all(|(left, right)| arc_id(left) == arc_id(right))
}
