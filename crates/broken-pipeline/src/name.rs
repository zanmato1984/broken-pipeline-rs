//! Names of stages and tasks, for pipelines compiled once per request.

use std::fmt;
use std::sync::{Arc, OnceLock};

#[derive(Clone)]
pub(crate) enum Name {
    Static(&'static str),
    Shared(Arc<str>),
    /// The name of a pipeline's stage, which is only formatted when someone reads it.
    Stage {
        pipeline: Arc<str>,
        stage: usize,
        text: OnceLock<Box<str>>,
    },
}

impl Name {
    /// `pipelinexe<stage>(<pipeline>)`.
    pub(crate) fn stage(pipeline: Arc<str>, stage: usize) -> Self {
        Self::Stage {
            pipeline,
            stage,
            text: OnceLock::new(),
        }
    }

    pub(crate) fn as_str(&self) -> &str {
        match self {
            Self::Static(name) => name,
            Self::Shared(name) => name,
            Self::Stage {
                pipeline,
                stage,
                text,
            } => text.get_or_init(|| format!("pipelinexe{stage}({pipeline})").into()),
        }
    }
}

impl From<String> for Name {
    fn from(name: String) -> Self {
        Self::Shared(name.into())
    }
}

impl fmt::Debug for Name {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self.as_str(), f)
    }
}
