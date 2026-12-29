//! Protocol types shared by the Spider tasks that run CLP search queries.

pub mod aggregation;
pub mod grouping;
pub mod top_n;

use serde::Deserialize;
use serde::Serialize;
use spider_core::task::ExecutionPolicy;
use spider_core::task::TimeoutPolicy;

use crate::archive::ArchiveUuid;
use crate::dataset::DatasetName;

/// An archive selected for a search, with the timeout policy of the task that searches it.
#[derive(Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SelectedArchive {
    /// The archive's dataset.
    pub dataset: DatasetName,

    /// The archive's UUID.
    pub uuid: ArchiveUuid,

    /// The archive's end timestamp in Unix epoch milliseconds.
    pub end_timestamp_millisecs: i64,

    /// The timeout policy of the task that searches the archive.
    pub timeout_policy: TimeoutPolicy,
}

impl SelectedArchive {
    /// # Returns
    ///
    /// The execution policy of a task that searches the archive.
    fn execution_policy(&self, max_num_retry: u32) -> ExecutionPolicy {
        ExecutionPolicy {
            max_num_retry,
            timeout_policy: self.timeout_policy.clone(),
            ..ExecutionPolicy::default()
        }
    }
}
