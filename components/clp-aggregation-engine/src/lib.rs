//! Aggregating the tables of an archive in Rust: the interface for reading the tables, the
//! interface of an engine, and the engines.

mod accumulate;
mod condition;
mod datafusion;
mod engine;
mod raw_clock;
mod reader;
mod simple_loop;
#[cfg(test)]
mod tests;

pub use condition::Comparison;
pub use condition::Condition;
pub use datafusion::DataFusionEngine;
pub use engine::BoundAggregate;
pub use engine::Engine;
pub use engine::EngineError;
pub use engine::EngineOutput;
pub use engine::EngineStats;
pub use engine::GroupOutput;
pub use raw_clock::RawInstant;
pub use reader::ColumnType;
pub use reader::ReadError;
pub use reader::ReadErrorKind;
pub use reader::ReaderStats;
pub use reader::SharedTableReader;
pub use reader::TableBatch;
pub use reader::TableReader;
pub use simple_loop::LoopEngine;
