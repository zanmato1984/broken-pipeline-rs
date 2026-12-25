//! The logical pipeline graph: channels feeding one shared sink.

use std::fmt;
use std::sync::Arc;

use crate::operator::{SharedPipeOp, SharedSinkOp, SharedSourceOp};
use crate::types::PipelineTypes;

/// A source plus a linear chain of pipes.
pub struct PipelineChannel<T: PipelineTypes> {
    input_id: Option<usize>,
    source: SharedSourceOp<T>,
    pipes: Vec<SharedPipeOp<T>>,
}

impl<T: PipelineTypes> Clone for PipelineChannel<T> {
    fn clone(&self) -> Self {
        Self {
            input_id: self.input_id,
            source: Arc::clone(&self.source),
            pipes: self.pipes.to_vec(),
        }
    }
}

impl<T: PipelineTypes> PipelineChannel<T> {
    /// Creates a channel; its input id defaults to its index in the pipeline (see
    /// [`crate::compile()`]).
    pub fn new(source: SharedSourceOp<T>, pipes: Vec<SharedPipeOp<T>>) -> Self {
        Self {
            input_id: None,
            source,
            pipes,
        }
    }

    /// Creates a channel with an explicit input id, reported to its operators via
    /// [`crate::TaskContext::input_id`] (for example to tell the sides of a join apart).
    /// Channels derived from implicit sources inherit it.
    pub fn with_input_id(
        input_id: usize,
        source: SharedSourceOp<T>,
        pipes: Vec<SharedPipeOp<T>>,
    ) -> Self {
        Self {
            input_id: Some(input_id),
            source,
            pipes,
        }
    }

    /// The channel source.
    pub fn source(&self) -> &SharedSourceOp<T> {
        &self.source
    }

    /// The explicit input id, if any.
    pub fn input_id(&self) -> Option<usize> {
        self.input_id
    }

    /// The pipes, in data-flow order.
    pub fn pipes(&self) -> &[SharedPipeOp<T>] {
        &self.pipes
    }
}

/// One or more channels feeding a single shared sink.
///
/// Several channels into one sink model union-all-like fan-in. Operators are shared
/// (`Arc`), so the same pipe instance may appear in several channels, provided they
/// also share every pipe after it. The pipe then receives input from all of them, one
/// channel at a time on each lane, is drained once per lane after all of them (see
/// [`crate::PipeExec`]), and its implicit source (if any) runs in a stage after every
/// one of them (see [`crate::compile()`]). Each channel needs its own source.
pub struct Pipeline<T: PipelineTypes> {
    name: Arc<str>,
    channels: Vec<PipelineChannel<T>>,
    sink: SharedSinkOp<T>,
}

impl<T: PipelineTypes> Clone for Pipeline<T> {
    fn clone(&self) -> Self {
        Self {
            name: Arc::clone(&self.name),
            channels: self.channels.clone(),
            sink: Arc::clone(&self.sink),
        }
    }
}

impl<T: PipelineTypes> Pipeline<T> {
    /// Creates a pipeline.
    pub fn new(
        name: impl Into<String>,
        channels: Vec<PipelineChannel<T>>,
        sink: SharedSinkOp<T>,
    ) -> Self {
        Self {
            name: name.into().into(),
            channels,
            sink,
        }
    }

    /// Pipeline name.
    pub fn name(&self) -> &str {
        &self.name
    }

    pub(crate) fn shared_name(&self) -> Arc<str> {
        Arc::clone(&self.name)
    }

    /// The channels.
    pub fn channels(&self) -> &[PipelineChannel<T>] {
        &self.channels
    }

    /// The shared sink.
    pub fn sink(&self) -> &SharedSinkOp<T> {
        &self.sink
    }
}

/// Operators print as their names.
impl<T: PipelineTypes> fmt::Debug for PipelineChannel<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PipelineChannel")
            .field("input_id", &self.input_id)
            .field("source", &self.source.name())
            .field(
                "pipes",
                &self
                    .pipes
                    .iter()
                    .map(|pipe| pipe.name())
                    .collect::<Vec<_>>(),
            )
            .finish()
    }
}

/// Operators print as their names.
impl<T: PipelineTypes> fmt::Debug for Pipeline<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Pipeline")
            .field("name", &self.name)
            .field("channels", &self.channels)
            .field("sink", &self.sink.name())
            .finish()
    }
}
