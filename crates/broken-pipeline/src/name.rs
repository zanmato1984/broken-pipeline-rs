//! Names of stages and tasks, for pipelines compiled once per request.

use std::fmt;
use std::sync::{Arc, OnceLock};

/// A shared name, or the name of a pipeline's stage, which is only formatted when
/// someone reads it.
#[derive(Clone)]
pub(crate) struct Name {
    shared: Arc<str>,
    stage: Option<usize>,
    text: OnceLock<Box<str>>,
}

impl Name {
    /// `pipelinexe<stage>(<pipeline>)`.
    pub(crate) fn stage(pipeline: Arc<str>, stage: usize) -> Self {
        Self {
            shared: pipeline,
            stage: Some(stage),
            text: OnceLock::new(),
        }
    }

    pub(crate) fn as_str(&self) -> &str {
        match self.stage {
            None => &self.shared,
            Some(stage) => self
                .text
                .get_or_init(|| format!("pipelinexe{stage}({})", self.shared).into()),
        }
    }
}

impl From<String> for Name {
    fn from(name: String) -> Self {
        Self {
            shared: name.into(),
            stage: None,
            text: OnceLock::new(),
        }
    }
}

impl fmt::Debug for Name {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self.as_str(), f)
    }
}
