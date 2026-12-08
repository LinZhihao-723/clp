//! The crate-level error type for query planning.

/// Errors returned by query planning.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("invalid job configuration: {0}")]
    InvalidJobConfig(String),

    #[error("sqlx error: {0}")]
    Sqlx(#[from] sqlx::Error),

    #[error("failed to build the job's task graph: {0}")]
    TaskGraph(#[from] spider_core::task::Error),

    #[error("failed to serialize a task input: {0}")]
    TaskInputSerialization(#[from] spider_core::types::io::TaskGraphInputError),
}
