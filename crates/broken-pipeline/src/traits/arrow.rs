//! Apache Arrow binding (feature `arrow`, enabled by default).

use std::sync::Arc;

use arrow_array::RecordBatch;
use arrow_schema::ArrowError;

use crate::types::PipelineTypes;

/// Batches are shared Arrow record batches.
pub type Batch = Arc<RecordBatch>;
/// Errors are Arrow errors.
pub type Error = ArrowError;
/// `Result` with an Arrow error.
pub type Result<T> = std::result::Result<T, Error>;

/// [`PipelineTypes`] binding for Apache Arrow `RecordBatch` pipelines.
#[derive(Debug, Clone, Copy, Default)]
pub struct ArrowTypes;

impl PipelineTypes for ArrowTypes {
    type Batch = Batch;
    type Error = Error;
    type Context = ();

    /// Protocol violations fail the plan with [`ArrowError::InvalidArgumentError`].
    fn protocol_error(message: &str) -> Option<Self::Error> {
        Some(ArrowError::InvalidArgumentError(format!(
            "operator protocol violation: {message}"
        )))
    }
}
