//! Planning of search queries.

pub mod aggregation;
mod plan;
mod shared_table_archive_selector;
mod task_graph;

pub use self::plan::plan;
