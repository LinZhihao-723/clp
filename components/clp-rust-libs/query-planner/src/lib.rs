//! Planning of CLP search queries into Spider task graphs.

mod archive;
mod archive_selector;
mod error;
mod plan;
mod task_graph;

pub use self::archive_selector::ArchiveSelectionOptions;
pub use self::error::Error;
pub use self::plan::SearchPlanningInput;
pub use self::plan::plan;
